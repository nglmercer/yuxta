//! Capture through `wlr-screencopy`: one output, shared-memory buffers, no
//! permission dialog. `copy_with_damage` waits until the output changes, so
//! an idle monitor costs nothing and every frame is a new one.

use std::fs::File;
use std::os::fd::AsFd as _;

use anyhow::{Context as _, bail};
use memmap2::MmapMut;
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols_wlr::screencopy::v1::client::{zwlr_screencopy_frame_v1 as frame_v1, zwlr_screencopy_manager_v1 as manager_v1};
use yuxta_core::{CaptureBackend, Frame, PixelFormat};

/// `wl_output` version with the `name` event.
const OUTPUT_VERSION: u32 = 4;
/// `zwlr_screencopy_manager_v1` version with `buffer_done`.
const SCREENCOPY_VERSION: u32 = 3;

#[derive(Default)]
struct FrameState {
    buffer: Option<(wl_shm::Format, u32, u32, u32)>,
    buffer_done: bool,
    y_invert: bool,
    ready_us: Option<u64>,
    failed: bool,
}

#[derive(Default)]
struct State {
    outputs: Vec<(wl_output::WlOutput, Option<String>)>,
    shm: Option<wl_shm::WlShm>,
    manager: Option<manager_v1::ZwlrScreencopyManagerV1>,
    manager_version: u32,
    frame: FrameState,
}

struct Buffer {
    key: (wl_shm::Format, u32, u32, u32),
    map: MmapMut,
    wl: wl_buffer::WlBuffer,
    pool: wl_shm_pool::WlShmPool,
    _file: File,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.wl.destroy();
        self.pool.destroy();
    }
}

/// Captures the output named `output` (as `wl_output.name` gives it, which
/// is the name `hyprctl monitors` shows).
pub struct Screencopy {
    queue: EventQueue<State>,
    state: State,
    output: wl_output::WlOutput,
    buffer: Option<Buffer>,
    /// Copy the next frame right away instead of waiting for a change.
    now: bool,
    _connection: Connection,
}

impl Screencopy {
    /// Makes the next frame come at once, even if nothing changed: after a
    /// pause, the last frame seen may be out of date.
    pub fn refresh(&mut self) {
        self.now = true;
    }

    pub fn connect(output: &str) -> anyhow::Result<Self> {
        let connection = Connection::connect_to_env().context("connecting to the Wayland display (is WAYLAND_DISPLAY set?)")?;
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        connection.display().get_registry(&qh, ());
        let mut state = State::default();
        // Globals first, then the outputs' names.
        queue.roundtrip(&mut state)?;
        queue.roundtrip(&mut state)?;
        if state.manager.is_none() {
            bail!("the compositor offers no wlr-screencopy; yuxta needs it to capture the virtual monitor");
        }
        if state.shm.is_none() {
            bail!("the compositor offers no wl_shm");
        }
        let found = state.outputs.iter().find(|(_, name)| name.as_deref() == Some(output)).map(|(o, _)| o.clone());
        let Some(output) = found else {
            let names: Vec<&str> = state.outputs.iter().filter_map(|(_, n)| n.as_deref()).collect();
            bail!("no output named {output} (found: {})", names.join(", "));
        };
        Ok(Self { queue, state, output, buffer: None, now: true, _connection: connection })
    }

    fn dispatch_until(&mut self, done: impl Fn(&FrameState) -> bool) -> anyhow::Result<()> {
        while !done(&self.state.frame) {
            if self.state.frame.failed {
                bail!("the compositor could not copy the frame");
            }
            self.queue.blocking_dispatch(&mut self.state).context("reading from the Wayland display")?;
        }
        if self.state.frame.failed {
            bail!("the compositor could not copy the frame");
        }
        Ok(())
    }

    fn buffer_for(&mut self, key: (wl_shm::Format, u32, u32, u32)) -> anyhow::Result<&Buffer> {
        if self.buffer.as_ref().is_none_or(|b| b.key != key) {
            self.buffer = None;
            let (format, width, height, stride) = key;
            let size = stride as usize * height as usize;
            let fd = rustix::fs::memfd_create("yuxta-frame", rustix::fs::MemfdFlags::CLOEXEC).context("allocating a frame buffer")?;
            let file = File::from(fd);
            file.set_len(size as u64)?;
            // SAFETY: the file is ours alone; the compositor only writes into it while we wait for `ready`.
            let map = unsafe { MmapMut::map_mut(&file)? };
            let qh = self.queue.handle();
            let shm = self.state.shm.as_ref().context("no wl_shm")?;
            let pool = shm.create_pool(file.as_fd(), i32::try_from(size)?, &qh, ());
            let wl = pool.create_buffer(0, width as i32, height as i32, stride as i32, format, &qh, ());
            self.buffer = Some(Buffer { key, map, wl, pool, _file: file });
        }
        self.buffer.as_ref().context("no frame buffer")
    }
}

fn pixel_format(format: wl_shm::Format) -> Option<PixelFormat> {
    match format {
        wl_shm::Format::Xrgb8888 => Some(PixelFormat::Xrgb8888),
        wl_shm::Format::Argb8888 => Some(PixelFormat::Argb8888),
        wl_shm::Format::Xbgr8888 => Some(PixelFormat::Xbgr8888),
        wl_shm::Format::Abgr8888 => Some(PixelFormat::Abgr8888),
        _ => None,
    }
}

impl CaptureBackend for Screencopy {
    fn next_frame(&mut self, sink: &mut dyn FnMut(Frame<'_>) -> anyhow::Result<()>) -> anyhow::Result<()> {
        let qh = self.queue.handle();
        let manager = self.state.manager.clone().context("no screencopy manager")?;
        self.state.frame = FrameState::default();
        let frame = manager.capture_output(1, &self.output, &qh, ());
        let v3 = self.state.manager_version >= SCREENCOPY_VERSION;
        let result = (|| {
            self.dispatch_until(|f| if v3 { f.buffer_done } else { f.buffer.is_some() })?;
            let key = self.state.frame.buffer.context("the compositor offered no shared-memory buffer")?;
            let format = pixel_format(key.0).with_context(|| format!("unsupported pixel format {:?}", key.0))?;
            let wl = self.buffer_for(key)?.wl.clone();
            if std::mem::take(&mut self.now) {
                frame.copy(&wl);
            } else {
                frame.copy_with_damage(&wl);
            }
            self.dispatch_until(|f| f.ready_us.is_some())?;
            if self.state.frame.y_invert {
                bail!("upside-down frames are not supported yet");
            }
            let presented_us = self.state.frame.ready_us.unwrap_or_default();
            let (_, width, height, stride) = key;
            let map = &self.buffer.as_ref().context("no frame buffer")?.map;
            sink(Frame { width, height, stride, format, data: &map[..], presented_us })
        })();
        frame.destroy();
        result
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(state: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_registry::Event::Global { name, interface, version } = event else { return };
        match interface.as_str() {
            "wl_output" if version >= OUTPUT_VERSION => state.outputs.push((registry.bind(name, OUTPUT_VERSION, qh, ()), None)),
            "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
            "zwlr_screencopy_manager_v1" => {
                state.manager_version = version.min(SCREENCOPY_VERSION);
                state.manager = Some(registry.bind(name, state.manager_version, qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(state: &mut Self, output: &wl_output::WlOutput, event: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Name { name } = event
            && let Some(entry) = state.outputs.iter_mut().find(|(o, _)| o == output)
        {
            entry.1 = Some(name);
        }
    }
}

impl Dispatch<frame_v1::ZwlrScreencopyFrameV1, ()> for State {
    fn event(state: &mut Self, _: &frame_v1::ZwlrScreencopyFrameV1, event: frame_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let f = &mut state.frame;
        match event {
            frame_v1::Event::Buffer { format: WEnum::Value(format), width, height, stride } => {
                if f.buffer.is_none() || pixel_format(format).is_some() {
                    f.buffer = Some((format, width, height, stride));
                }
            }
            frame_v1::Event::Flags { flags: WEnum::Value(flags) } => f.y_invert = flags.contains(frame_v1::Flags::YInvert),
            frame_v1::Event::BufferDone => f.buffer_done = true,
            frame_v1::Event::Ready { tv_sec_hi, tv_sec_lo, tv_nsec } => {
                let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                f.ready_us = Some(secs * 1_000_000 + u64::from(tv_nsec) / 1_000);
            }
            frame_v1::Event::Failed => f.failed = true,
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(State: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(State: ignore manager_v1::ZwlrScreencopyManagerV1);
