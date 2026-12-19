//! Capture on its own thread, encoding on the caller's: while one frame is
//! encoded the next is already being captured. When the encoder falls
//! behind, older frames are dropped and only the newest waits.

use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;

use anyhow::Context as _;
use yuxta_capture::Screencopy;
use yuxta_core::{CaptureBackend, Frame, PixelFormat};

/// A captured frame copied out of the compositor's buffer.
pub struct OwnedFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub presented_us: u64,
    pub data: Vec<u8>,
}

impl OwnedFrame {
    pub fn view(&self) -> Frame<'_> {
        Frame { width: self.width, height: self.height, stride: self.stride, format: self.format, data: &self.data, presented_us: self.presented_us }
    }
}

/// How often a paused capture checks whether to start again.
const PAUSED_POLL: std::time::Duration = std::time::Duration::from_millis(20);
/// Frames waiting for the encoder: one, the newest.
const QUEUE: usize = 1;
/// Buffers in circulation: one being filled, one queued, one being encoded
/// and the last one kept to answer a keyframe request on a still monitor.
const BUFFERS: usize = 4;

pub struct Capture {
    pub frames: Receiver<anyhow::Result<OwnedFrame>>,
    /// Give buffers back here once encoded, so no frame allocates.
    pub recycle: SyncSender<Vec<u8>>,
    pub dropped: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Capture only while true: nobody watching costs the compositor and
    /// us nothing. Off at the start.
    pub active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _thread: JoinHandle<()>,
}

pub fn start(output: &str) -> anyhow::Result<Capture> {
    let mut screencopy = Screencopy::connect(output)?;
    let (tx, frames) = sync_channel(QUEUE);
    let (recycle, spare) = sync_channel::<Vec<u8>>(BUFFERS);
    for _ in 0..BUFFERS {
        recycle.send(Vec::new()).context("preparing frame buffers")?;
    }
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dropped_count = std::sync::Arc::clone(&dropped);
    let recycle_own = recycle.clone();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let active_own = std::sync::Arc::clone(&active);
    let thread = std::thread::Builder::new()
        .name("yuxta-capture".into())
        .spawn(move || run(&mut screencopy, &tx, &spare, &recycle_own, &dropped_count, &active_own))
        .context("starting the capture thread")?;
    Ok(Capture { frames, recycle, dropped, active, _thread: thread })
}

fn run(
    screencopy: &mut Screencopy,
    tx: &SyncSender<anyhow::Result<OwnedFrame>>,
    spare: &Receiver<Vec<u8>>,
    recycle: &SyncSender<Vec<u8>>,
    dropped: &std::sync::atomic::AtomicUsize,
    active: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    loop {
        if !active.load(std::sync::atomic::Ordering::Relaxed) {
            while !active.load(std::sync::atomic::Ordering::Relaxed) {
                if std::sync::Arc::strong_count(active) == 1 {
                    return;
                }
                std::thread::sleep(PAUSED_POLL);
            }
            screencopy.refresh();
        }
        let Ok(mut data) = spare.recv() else { return };
        let mut owned = None;
        let got = screencopy.next_frame(&mut |f| {
            data.clear();
            data.extend_from_slice(&f.data[..f.stride as usize * f.height as usize]);
            owned = Some((f.width, f.height, f.stride, f.format, f.presented_us));
            Ok(())
        });
        let item = match (got, owned) {
            (Ok(()), Some((width, height, stride, format, presented_us))) => Ok(OwnedFrame { width, height, stride, format, presented_us, data }),
            (Err(e), _) => Err(e),
            (Ok(()), None) => Err(anyhow::anyhow!("capture returned no frame")),
        };
        let failed = item.is_err();
        match tx.try_send(item) {
            Ok(()) => {}
            Err(TrySendError::Full(Ok(frame))) => {
                dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let _ = recycle.send(frame.data);
            }
            Err(TrySendError::Full(Err(e))) => {
                let _ = tx.send(Err(e));
                return;
            }
            Err(TrySendError::Disconnected(_)) => return,
        }
        if failed {
            return;
        }
    }
}
