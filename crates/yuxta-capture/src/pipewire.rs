//! Capture from a PipeWire stream, for desktops that hand out a virtual
//! monitor's frames that way (KDE Plasma, GNOME) instead of wlr-screencopy.
//!
//! PipeWire runs its own loop on a thread; each frame is copied into one
//! shared buffer and [`PipeWireCapture::next_frame`] waits for a new one.
//! shortcut: frames come through shared memory only; DMA-BUF zero-copy into
//! the encoder (as screencopy does) would need modifier negotiation, worth it
//! if CPU use on KDE or GNOME turns out high.

use std::sync::{Arc, Condvar, Mutex};

use anyhow::{Context as _, bail};
use pipewire as pw;
use pw::spa;
use pw::spa::param::video::VideoFormat;
use yuxta_core::{CaptureBackend, Frame, PixelFormat};

#[derive(Default)]
struct Latest {
    data: Vec<u8>,
    width: u32,
    height: u32,
    stride: u32,
    format: Option<PixelFormat>,
    presented_us: u64,
    fresh: bool,
    error: Option<String>,
}

type Shared = Arc<(Mutex<Latest>, Condvar)>;

pub struct PipeWireCapture {
    shared: Shared,
    quit: pw::channel::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// The Wayland name for a PipeWire video format, if yuxta can encode it.
fn pixel_format(format: VideoFormat) -> Option<PixelFormat> {
    match format {
        VideoFormat::BGRx => Some(PixelFormat::Xrgb8888),
        VideoFormat::BGRA => Some(PixelFormat::Argb8888),
        VideoFormat::RGBx => Some(PixelFormat::Xbgr8888),
        VideoFormat::RGBA => Some(PixelFormat::Abgr8888),
        _ => None,
    }
}

impl PipeWireCapture {
    /// Streams PipeWire node `node`, asking for `width`x`height` at `fps`.
    pub fn connect(node: u32, width: u32, height: u32, fps: u32) -> anyhow::Result<Self> {
        let shared: Shared = Arc::default();
        let (quit, quit_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready) = std::sync::mpsc::channel::<anyhow::Result<()>>();
        let own = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("yuxta-pipewire".into())
            .spawn(move || {
                let fail = Arc::clone(&own);
                if let Err(e) = run(node, width, height, fps, own, quit_rx, &ready_tx) {
                    let _ = ready_tx.send(Err(anyhow::anyhow!("{e:#}")));
                    let (lock, wake) = &*fail;
                    lock.lock().unwrap().error = Some(format!("{e:#}"));
                    wake.notify_all();
                }
            })
            .context("starting the PipeWire thread")?;
        ready.recv().context("the PipeWire thread stopped")??;
        Ok(Self { shared, quit, thread: Some(thread) })
    }
}

fn run(
    node: u32,
    width: u32,
    height: u32,
    fps: u32,
    shared: Shared,
    quit: pw::channel::Receiver<()>,
    ready: &std::sync::mpsc::Sender<anyhow::Result<()>>,
) -> anyhow::Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).context("creating the PipeWire loop")?;
    let context = pw::context::ContextRc::new(&mainloop, None).context("creating the PipeWire context")?;
    let core = context.connect_rc(None).context("connecting to PipeWire (is it running?)")?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "yuxta",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .context("creating the PipeWire stream")?;
    let on_format = Arc::clone(&shared);
    let on_error = Arc::clone(&shared);
    let _listener = stream
        .add_local_listener_with_user_data(spa::param::video::VideoInfoRaw::default())
        .state_changed(move |_, _, _, new| {
            if let pw::stream::StreamState::Error(e) = new {
                let (lock, wake) = &*on_error;
                lock.lock().unwrap().error = Some(format!("the PipeWire stream failed: {e}"));
                wake.notify_all();
            }
        })
        .param_changed(move |_, info, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() || info.parse(param).is_err() {
                return;
            }
            let mut latest = on_format.0.lock().unwrap();
            latest.format = pixel_format(info.format());
            (latest.width, latest.height) = (info.size().width, info.size().height);
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let Some(plane) = buffer.datas_mut().first_mut() else { return };
            let (offset, size, stride) = (plane.chunk().offset() as usize, plane.chunk().size() as usize, plane.chunk().stride());
            // An empty chunk is a cursor-only update or a frame the compositor dropped.
            if size == 0 || stride <= 0 {
                return;
            }
            let Some(bytes) = plane.data() else { return };
            let Some(pixels) = bytes.get(offset..offset + size) else { return };
            let (lock, wake) = &*shared;
            let mut latest = lock.lock().unwrap();
            latest.data.clear();
            latest.data.extend_from_slice(pixels);
            latest.stride = stride as u32;
            latest.presented_us = yuxta_core::now_us();
            latest.fresh = true;
            wake.notify_all();
        })
        .register()
        .context("listening to the PipeWire stream")?;

    let format = format_pod(width, height, fps)?;
    let mut params = [spa::pod::Pod::from_bytes(&format).context("building the stream format")?];
    stream
        .connect(spa::utils::Direction::Input, Some(node), pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS, &mut params)
        .with_context(|| format!("connecting to PipeWire node {node}"))?;
    let looper = mainloop.clone();
    let _quit = quit.attach(mainloop.loop_(), move |()| looper.quit());
    let _ = ready.send(Ok(()));
    mainloop.run();
    Ok(())
}

/// The formats yuxta takes: packed 32-bit RGB at the monitor's size, which
/// a desktop that sizes the monitor by the stream (GNOME) takes as is.
fn format_pod(width: u32, height: u32, fps: u32) -> anyhow::Result<Vec<u8>> {
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use spa::utils::{Fraction, Rectangle};
    let object = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle { width, height },
            Rectangle { width: 1, height: 1 },
            Rectangle { width: 8192, height: 8192 }
        ),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: fps, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 1000, denom: 1 }
        ),
    );
    let bytes = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(object))
        .map_err(|e| anyhow::anyhow!("building the stream format: {e:?}"))?
        .0
        .into_inner();
    Ok(bytes)
}

impl CaptureBackend for PipeWireCapture {
    fn next_frame(&mut self, sink: &mut dyn FnMut(Frame<'_>) -> anyhow::Result<()>) -> anyhow::Result<()> {
        let (lock, wake) = &*self.shared;
        // A still monitor sends nothing, as with screencopy: wait as long as it takes.
        let mut latest = wake.wait_while(lock.lock().unwrap(), |l| !l.fresh && l.error.is_none()).unwrap();
        if let Some(e) = &latest.error {
            bail!("{e}");
        }
        latest.fresh = false;
        let format = latest.format.context("PipeWire chose a pixel format yuxta cannot encode")?;
        if latest.data.len() < latest.stride as usize * latest.height as usize {
            bail!("PipeWire sent a frame smaller than {}x{}", latest.width, latest.height);
        }
        sink(Frame { width: latest.width, height: latest.height, stride: latest.stride, format, data: &latest.data, presented_us: latest.presented_us })
    }
}

impl Drop for PipeWireCapture {
    fn drop(&mut self) {
        let _ = self.quit.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_map_to_wayland_names() {
        assert_eq!(pixel_format(VideoFormat::BGRx), Some(PixelFormat::Xrgb8888));
        assert_eq!(pixel_format(VideoFormat::RGBA), Some(PixelFormat::Abgr8888));
        assert_eq!(pixel_format(VideoFormat::I420), None);
        assert!(format_pod(2000, 1200, 60).unwrap().len() > 64);
    }
}
