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
use yuxta_core::{Config, DisplayBackend, EncoderBackend, InputBackend};
use yuxta_encode::{H264, Settings};
use yuxta_hyprland::Hyprland;
use yuxta_transport::Server;

use crate::pipeline;

/// How long `yuxta down` waits for a running `yuxta up` to clean up.
const STOP_WAIT: Duration = Duration::from_secs(10);
/// How often `yuxta up` checks whether it was asked to stop.
const TICK: Duration = Duration::from_millis(100);

#[derive(Debug, PartialEq, Eq)]
pub struct Session {
    pub pid: i32,
    pub monitor: String,
}

fn path() -> anyhow::Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(dir).join("yuxta").join("session"))
}

impl Session {
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let pid = lines.next()?.trim().parse().ok()?;
        let monitor = lines.next()?.trim().to_string();
        (!monitor.is_empty()).then_some(Self { pid, monitor })
    }

    /// The session on record, if its process is still alive.
    pub fn current() -> anyhow::Result<Option<Self>> {
        let Ok(text) = std::fs::read_to_string(path()?) else { return Ok(None) };
        Ok(Self::parse(&text).filter(|s| alive(s.pid)))
    }

    fn write(&self) -> anyhow::Result<()> {
        let path = path()?;
        std::fs::create_dir_all(path.parent().context("session path has no parent")?)?;
        std::fs::write(&path, format!("{}\n{}\n", self.pid, self.monitor)).with_context(|| format!("writing {}", path.display()))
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
                eprintln!("yuxta: could not remove the virtual monitor {}: {e:#}\n       remove it by hand: hyprctl output remove {}", self.name, self.name)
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
    let display = Hyprland::connect()?;
    let monitor = display.create(&config.monitor())?;
    let _guard = MonitorGuard { display: &display, name: monitor.name.clone() };
    Session { pid: std::process::id() as i32, monitor: monitor.name.clone() }.write()?;
    let (server, input) = Server::start(SocketAddr::new(ip, config.port), token.clone(), tls, (monitor.width, monitor.height))?;
    let mut pointer = yuxta_input::VirtualPointer::connect(&monitor, &display.monitors()?)?;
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
    let capture = pipeline::start(&monitor.name)?;
    let url = format!("https://{}/?t={token}", server.addr);
    println!("Virtual monitor {} ready: {}x{} at {},{} ({:?} encoding).", monitor.name, monitor.width, monitor.height, monitor.x, monitor.y, encoder.kind());
    println!("\nOpen this on your tablet, or scan the code:\n\n  {url}\n");
    print_qr(&url);
    println!("The first time, the browser warns about the certificate: it is yuxta's own, made on this PC. Accept it to continue.");
    println!("Press Ctrl+C or run `yuxta down` to stop.");
    let mut last: Option<pipeline::OwnedFrame> = None;
    let mut alone_since: Option<Instant> = None;
    let mut connected = false;
    while !stop.load(Ordering::Relaxed) {
        match (server.has_client(), connected) {
            (true, false) => {
                println!("Device connected.");
                (connected, alone_since) = (true, None);
            }
            (false, true) => {
                println!("Device disconnected; waiting for it to come back.");
                (connected, alone_since) = (false, Some(Instant::now()));
            }
            _ => {}
        }
        if let Some(since) = alone_since
            && config.disconnect_timeout_s > 0
            && since.elapsed() >= Duration::from_secs(u64::from(config.disconnect_timeout_s))
        {
            println!("No device for {} s: stopping.", config.disconnect_timeout_s);
            break;
        }
        let frame = match capture.frames.recv_timeout(TICK) {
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
                    && let Some(packet) = encoder.encode(frame.view())?
                {
                    server.send_video(&packet);
                }
                if let Some(old) = last.replace(frame) {
                    let _ = capture.recycle.send(old.data);
                }
            }
            // A still monitor sends nothing new: answer a keyframe request with the last frame.
            None if wants_key => {
                if let Some(frame) = last.as_mut() {
                    frame.presented_us = pipeline::now_us();
                    if let Some(packet) = encoder.encode(frame.view())? {
                        server.send_video(&packet);
                    }
                }
            }
            None => {}
        }
    }
    Ok(())
}

fn print_qr(text: &str) {
    match qrcode::QrCode::new(text) {
        Ok(code) => println!("{}", code.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build()),
        Err(e) => eprintln!("yuxta: cannot draw the QR code ({e}); type the address instead"),
    }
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
    Hyprland::connect()?.remove(&monitor)?;
    Session::clear();
    println!("No virtual monitor {monitor} left.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_file_round_trips_and_rejects_junk() {
        assert_eq!(Session::parse("123\nYUXTA\n"), Some(Session { pid: 123, monitor: "YUXTA".into() }));
        assert_eq!(Session::parse("abc\nYUXTA\n"), None);
        assert_eq!(Session::parse("123\n"), None);
    }

    #[test]
    fn only_live_processes_count() {
        assert!(alive(std::process::id() as i32));
        assert!(!alive(i32::MAX));
    }
}
