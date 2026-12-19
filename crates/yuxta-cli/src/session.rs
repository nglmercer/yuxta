//! The running session: `yuxta up` writes its pid and monitor name to
//! `$XDG_RUNTIME_DIR/yuxta/session`, so `yuxta down` and `yuxta status` find
//! it from another terminal.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use rustix::process::{Pid, Signal};
use yuxta_core::{Config, DisplayBackend, EncoderBackend, Transport};
use yuxta_encode::{H264, Settings};
use yuxta_transport::Server;

use crate::pipeline;

/// How long `yuxta down` waits for a running `yuxta up` to clean up.
const STOP_WAIT: Duration = Duration::from_secs(10);
/// How often `yuxta up` checks whether it was asked to stop.
const TICK: Duration = Duration::from_millis(100);
/// How long the monitor stays still before its last picture is sharpened.
const REFINE_AFTER: Duration = Duration::from_millis(50);
/// Times the last picture is encoded again once the monitor is still: each
/// pass spends a frame's bits on what the previous one got wrong. Measured
/// on a terminal screenshot at 2000x1200 and 20 Mbit/s, a keyframe of a
/// still monitor came out at 30.6 dB and reached 43.8 dB after 20 passes,
/// with little left to gain beyond that.
const REFINE_FRAMES: u32 = 20;

/// What `yuxta up` publishes for `yuxta down`, `pair` and `status`. The
/// address holds the session token, so the file is readable only by you.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Session {
    pub pid: i32,
    pub monitor: String,
    pub url: String,
    pub device: String,
    pub stats: String,
}

fn path() -> anyhow::Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(dir).join("yuxta").join("session"))
}

impl Session {
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines().map(str::trim);
        let pid = lines.next()?.parse().ok()?;
        let monitor = lines.next()?.to_string();
        let mut rest = || lines.next().unwrap_or_default().to_string();
        let (url, device, stats) = (rest(), rest(), rest());
        (!monitor.is_empty()).then_some(Self { pid, monitor, url, device, stats })
    }

    /// The session on record, if its process is still alive.
    pub fn current() -> anyhow::Result<Option<Self>> {
        let Ok(text) = std::fs::read_to_string(path()?) else { return Ok(None) };
        Ok(Self::parse(&text).filter(|s| alive(s.pid)))
    }

    /// Replaces the file in one step, so a reader never sees half of it.
    fn write(&self) -> anyhow::Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let path = path()?;
        let dir = path.parent().context("session path has no parent")?;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("session.tmp");
        let mut file =
            std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        write!(file, "{}\n{}\n{}\n{}\n{}\n", self.pid, self.monitor, self.url, self.device, self.stats)?;
        std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))
    }

    fn clear() {
        if let Ok(path) = path() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn alive(pid: i32) -> bool {
    Pid::from_raw(pid).is_some_and(|p| rustix::process::test_kill_process(p).is_ok())
}

/// Removes the virtual monitor when dropped, so an error or a panic on the
/// way out still leaves nothing behind.
struct MonitorGuard<'a> {
    display: &'a dyn DisplayBackend,
    name: String,
}

impl Drop for MonitorGuard<'_> {
    fn drop(&mut self) {
        match self.display.remove(&self.name) {
            Ok(()) => println!("Removed the virtual monitor {}.", self.name),
            Err(e) => {
                eprintln!("yuxta: could not remove the virtual monitor {}: {e:#}\n       run `yuxta down` to try again", self.name)
            }
        }
        Session::clear();
    }
}

/// `yuxta up` until Ctrl+C, `yuxta down`, SIGTERM or SIGHUP.
pub fn up(config: &Config) -> anyhow::Result<()> {
    if let Some(s) = Session::current()? {
        bail!("yuxta is already running (pid {}, monitor {}); stop it with `yuxta down`", s.pid, s.monitor);
    }
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM, signal_hook::consts::SIGHUP] {
        signal_hook::flag::register(signal, Arc::clone(&stop)).context("installing the signal handler")?;
    }
    let ip = match crate::doctor::local_address() {
        Some(ip @ IpAddr::V4(v4)) if v4.is_private() => ip,
        Some(ip) => bail!("the local address {ip} is not a private network address; yuxta only listens on a home network"),
        None => bail!("no local network address; connect the PC to your network"),
    };
    let token = yuxta_transport::new_token()?;
    let tls = yuxta_transport::cert::server_config(ip)?;
    let display = crate::desktop::connect()?;
    let monitor = display.create(&config.monitor())?;
    let _guard = MonitorGuard { display: &*display, name: monitor.name.clone() };
    let mut session = Session { pid: std::process::id() as i32, monitor: monitor.name.clone(), device: "none".into(), ..Default::default() };
    session.write()?;
    let (server, input) = Server::start(SocketAddr::new(ip, config.port), token.clone(), tls, (monitor.width, monitor.height))?;
    let mut pointer = match display.input(&monitor) {
        Some(input) => input?,
        None => Box::new(yuxta_input::VirtualPointer::connect(&monitor, &display.monitors()?)?),
    };
    std::thread::Builder::new()
        .name("yuxta-input".into())
        .spawn(move || {
            for event in input {
                if let Err(e) = pointer.send(event) {
                    eprintln!("yuxta: touch input stopped: {e:#}");
                    return;
                }
            }
        })
        .context("starting the input thread")?;
    let settings = Settings {
        width: monitor.width,
        height: monitor.height,
        fps: config.refresh_hz,
        bitrate_kbps: config.bitrate_kbps,
        device: yuxta_encode::DEFAULT_DEVICE.into(),
    };
    let mut encoder = H264::open_best(&settings)?;
    let capture = pipeline::start(&*display, &monitor, config.refresh_hz, &mut encoder, true)?;
    let url = format!("https://{}/?t={token}", server.addr);
    session.url.clone_from(&url);
    session.write()?;
    println!(
        "Virtual monitor {} ready: {}x{} at {},{} ({:?} encoding, {}).",
        monitor.name,
        monitor.width,
        monitor.height,
        monitor.x,
        monitor.y,
        encoder.kind(),
        if capture.gpu { "frames stay on the GPU" } else { "frames through memory" }
    );
    println!("\nOpen this on your tablet, or scan the code:\n\n  {url}\n");
    print_qr(&url);
    println!("The first time, the browser warns about the certificate: it is yuxta's own, made on this PC. Accept it to continue.");
    println!("Press Ctrl+C or run `yuxta down` to stop.");
    let mut last: Option<pipeline::Captured> = None;
    let mut alone_since: Option<Instant> = None;
    let mut connected = false;
    let frame_time = Duration::from_secs(1) / config.refresh_hz.max(1);
    let (mut refine_left, mut refine_at) = (0, Instant::now());
    while !stop.load(Ordering::Relaxed) {
        match (server.has_client(), connected) {
            (true, false) => {
                println!("Device connected.");
                (connected, alone_since) = (true, None);
                if let Some(old) = last.take() {
                    let _ = capture.recycle.send(old.pixels);
                }
                capture.active.store(true, Ordering::Relaxed);
                session.device = "connected".into();
                session.write()?;
            }
            (false, true) => {
                println!("Device disconnected; waiting for it to come back.");
                (connected, alone_since) = (false, Some(Instant::now()));
                capture.active.store(false, Ordering::Relaxed);
                session.device = "none".into();
                session.write()?;
            }
            _ => {}
        }
        if let Some(report) = server.take_latency() {
            session.stats = report;
            session.write()?;
        }
        if let Some(since) = alone_since
            && config.disconnect_timeout_s > 0
            && since.elapsed() >= Duration::from_secs(u64::from(config.disconnect_timeout_s))
        {
            println!("No device for {} s: stopping.", config.disconnect_timeout_s);
            break;
        }
        let wait = if refine_left > 0 { refine_at.saturating_duration_since(Instant::now()).min(TICK) } else { TICK };
        let frame = match capture.frames.recv_timeout(wait) {
            Ok(frame) => Some(frame?),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => bail!("the capture thread stopped"),
        };
        let wants_key = server.has_client() && server.take_keyframe_request();
        if wants_key {
            encoder.request_keyframe();
        }
        match frame {
            Some(frame) => {
                if server.has_client()
                    && let Some(packet) = frame.encode(&mut encoder)?
                {
                    server.send_video(&packet);
                    if packet.keyframe || encoder.changed_a_lot() {
                        (refine_left, refine_at) = (REFINE_FRAMES, Instant::now() + REFINE_AFTER);
                    } else {
                        refine_at = refine_at.max(Instant::now() + REFINE_AFTER);
                    }
                }
                if let Some(old) = last.replace(frame) {
                    let _ = capture.recycle.send(old.pixels);
                }
            }
            // A still monitor sends nothing new: answer a keyframe request with the last frame.
            None if wants_key => {
                if let Some(frame) = last.as_mut() {
                    frame.presented_us = yuxta_core::now_us();
                    if let Some(packet) = frame.encode(&mut encoder)? {
                        server.send_video(&packet);
                        (refine_left, refine_at) = (REFINE_FRAMES, Instant::now() + REFINE_AFTER);
                    }
                }
            }
            None if refine_left > 0 && Instant::now() >= refine_at && server.has_client() => {
                if let Some(frame) = last.as_mut() {
                    frame.presented_us = yuxta_core::now_us();
                    if let Some(mut packet) = frame.encode(&mut encoder)? {
                        packet.refine = true;
                        server.send_video(&packet);
                        refine_left = if packet.keyframe { REFINE_FRAMES } else { refine_left - 1 };
                    }
                }
                refine_at = Instant::now() + frame_time;
            }
            None => {}
        }
    }
    Ok(())
}

fn qr(text: &str) -> String {
    match qrcode::QrCode::new(text) {
        Ok(code) => code.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build(),
        Err(e) => format!("(cannot draw the QR code: {e}; type the address instead)"),
    }
}

fn print_qr(text: &str) {
    println!("{}", qr(text));
}

/// Writes `text` to standard output, ending quietly when the reader went away
/// (`yuxta status | head`) instead of failing.
fn emit(text: &str) {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

/// Stops a running `yuxta up`, then makes sure no virtual monitor is left.
pub fn down(config: &Config) -> anyhow::Result<()> {
    let monitor = match Session::current()? {
        Some(s) => {
            let pid = Pid::from_raw(s.pid).context("bad pid in the session file")?;
            rustix::process::kill_process(pid, Signal::TERM).context("stopping yuxta")?;
            let start = Instant::now();
            while alive(s.pid) && start.elapsed() < STOP_WAIT {
                std::thread::sleep(TICK);
            }
            if alive(s.pid) {
                bail!("yuxta (pid {}) did not stop within {} s", s.pid, STOP_WAIT.as_secs());
            }
            println!("Stopped yuxta (pid {}).", s.pid);
            s.monitor
        }
        None => config.monitor_name.clone(),
    };
    crate::desktop::connect()?.remove(&monitor)?;
    Session::clear();
    println!("No virtual monitor {monitor} left.");
    Ok(())
}

/// `yuxta pair`: the running session's address and QR code again.
pub fn pair() -> anyhow::Result<()> {
    let Some(s) = Session::current()? else { bail!("yuxta is not running; start it with `yuxta up`") };
    anyhow::ensure!(!s.url.is_empty(), "the session is still starting; try again in a moment");
    emit(&format!(
        "Open this on the device, or scan the code:\n\n  {}\n\n{}\nOne device at a time: a new one takes over from the one connected now.\n",
        s.url,
        qr(&s.url)
    ));
    Ok(())
}

/// `yuxta status`: the running session, its device and its measurements.
pub fn status() -> anyhow::Result<()> {
    let Some(s) = Session::current()? else {
        emit("yuxta is not running.\n");
        return Ok(());
    };
    let mut text = format!("Running: pid {}, virtual monitor {}.\n", s.pid, s.monitor);
    text += &format!("Device: {}.\n", if s.device == "connected" { "connected" } else { "none" });
    if !s.stats.is_empty() {
        text += &format!("Measured: {}.\n", s.stats);
    }
    if !s.url.is_empty() {
        text += &format!("Address: {} (run `yuxta pair` for the QR code).\n", s.url.split('?').next().unwrap_or_default());
    }
    emit(&text);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_file_round_trips_and_rejects_junk() {
        assert_eq!(Session::parse("123\nYUXTA\n"), Some(Session { pid: 123, monitor: "YUXTA".into(), ..Default::default() }));
        let full = Session::parse("7\nYUXTA\nhttps://h/?t=x\nconnected\nrtt 9 ms\n").unwrap();
        assert_eq!((full.url.as_str(), full.device.as_str(), full.stats.as_str()), ("https://h/?t=x", "connected", "rtt 9 ms"));
        assert_eq!(Session::parse("abc\nYUXTA\n"), None);
        assert_eq!(Session::parse("123\n"), None);
    }

    #[test]
    fn only_live_processes_count() {
        assert!(alive(std::process::id() as i32));
        assert!(!alive(i32::MAX));
    }
}
