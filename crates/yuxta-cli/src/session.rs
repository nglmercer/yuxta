//! The running session: `yuxta up` writes its pid and monitor name to
//! `$XDG_RUNTIME_DIR/yuxta/session`, so `yuxta down` and `yuxta status` find
//! it from another terminal.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use rustix::process::{Pid, Signal};
use yuxta_core::{Config, DisplayBackend};
use yuxta_hyprland::Hyprland;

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
    let display = Hyprland::connect()?;
    let spec = config.monitor();
    let monitor = display.create(&spec)?;
    let _guard = MonitorGuard { display: &display, name: monitor.name.clone() };
    Session { pid: std::process::id() as i32, monitor: monitor.name.clone() }.write()?;
    println!("Virtual monitor {} ready: {}x{} at {},{}.", monitor.name, monitor.width, monitor.height, monitor.x, monitor.y);
    println!("Press Ctrl+C or run `yuxta down` to stop.");
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(TICK);
    }
    Ok(())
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
