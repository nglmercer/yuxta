//! Hyprland: the virtual monitor through `hyprctl`.

use std::process::Command;

use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use yuxta_core::{DisplayBackend, Monitor, MonitorSpec};

/// How this Hyprland takes config changes at runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigApi {
    /// `hyprland.lua`: `hyprctl eval 'hl.monitor({...})'`.
    Lua,
    /// `hyprland.conf`: `hyprctl keyword monitor ...`.
    Keyword,
}

/// Whether this process runs inside a Hyprland session.
pub fn in_session() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
}

/// Runs `hyprctl` and returns its standard output, trimmed.
pub fn hyprctl(args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("hyprctl").args(args).output().context("running hyprctl (is Hyprland installed?)")?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || text.starts_with("Couldn't connect") {
        bail!("hyprctl {}: {}{}", args.join(" "), text, String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(text)
}

/// The running Hyprland's version, such as `0.57.2`.
pub fn version() -> anyhow::Result<String> {
    let json: serde_json::Value = serde_json::from_str(&hyprctl(&["-j", "version"])?).context("reading hyprctl's version")?;
    json["version"].as_str().or_else(|| json["tag"].as_str()).map(|v| v.trim_start_matches('v').to_string()).context("hyprctl reported no version")
}

/// Asks Hyprland which config API it runs. `eval` only exists with a Lua
/// config, and running `return 1` changes nothing.
pub fn config_api() -> anyhow::Result<ConfigApi> {
    Ok(match hyprctl(&["eval", "return 1"]) {
        Ok(reply) if reply == "ok" => ConfigApi::Lua,
        _ => ConfigApi::Keyword,
    })
}

/// `major.minor` of a version string, for comparisons.
pub fn major_minor(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.trim_start_matches('v').split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// How long Hyprland may take to show a change in `hyprctl monitors`.
const SETTLE: Duration = Duration::from_secs(10);
/// How often to look while waiting for it.
const POLL: Duration = Duration::from_millis(50);

/// The virtual monitor on Hyprland: `hyprctl output create headless NAME`,
/// then a monitor rule for its mode and position.
pub struct Hyprland {
    api: ConfigApi,
}

impl Hyprland {
    pub fn connect() -> anyhow::Result<Self> {
        if !in_session() {
            bail!("not running in a Hyprland session; start yuxta from a terminal inside Hyprland");
        }
        Ok(Self { api: config_api()? })
    }

    fn apply_rule(&self, spec: &MonitorSpec) -> anyhow::Result<()> {
        let mode = format!("{}x{}@{}", spec.width, spec.height, spec.refresh_hz);
        match self.api {
            ConfigApi::Lua => {
                let code = format!("hl.monitor({{ output = \"{}\", mode = \"{mode}\", position = \"{}\", scale = \"1\" }})", spec.name, spec.position);
                hyprctl(&["eval", &code])?
            }
            ConfigApi::Keyword => hyprctl(&["keyword", "monitor", &format!("{},{mode},{},1", spec.name, spec.position)])?,
        };
        Ok(())
    }

    /// Waits until `done` holds for the monitor list, or gives up.
    fn wait_for(&self, what: &str, done: impl Fn(&[Monitor]) -> bool) -> anyhow::Result<Vec<Monitor>> {
        let start = Instant::now();
        loop {
            let monitors = self.monitors()?;
            if done(&monitors) {
                return Ok(monitors);
            }
            if start.elapsed() > SETTLE {
                bail!("Hyprland did not {what} within {} s", SETTLE.as_secs());
            }
            std::thread::sleep(POLL);
        }
    }
}

impl DisplayBackend for Hyprland {
    fn create(&self, spec: &MonitorSpec) -> anyhow::Result<Monitor> {
        if self.monitors()?.iter().any(|m| m.name == spec.name) {
            // Left over from a session that did not end cleanly.
            self.remove(&spec.name)?;
        }
        hyprctl(&["output", "create", "headless", &spec.name])?;
        let created = self.wait_for("create the virtual monitor", |ms| ms.iter().any(|m| m.name == spec.name));
        let result = created.and_then(|_| self.apply_rule(spec)).and_then(|_| {
            self.wait_for("apply the virtual monitor's mode", |ms| ms.iter().any(|m| m.name == spec.name && m.width == spec.width && m.height == spec.height))
        });
        match result {
            Ok(ms) => ms.into_iter().find(|m| m.name == spec.name).context("the virtual monitor vanished"),
            Err(e) => {
                let _ = self.remove(&spec.name);
                Err(e)
            }
        }
    }

    fn remove(&self, name: &str) -> anyhow::Result<()> {
        if !self.monitors()?.iter().any(|m| m.name == name) {
            return Ok(());
        }
        hyprctl(&["output", "remove", name])?;
        self.wait_for("remove the virtual monitor", |ms| !ms.iter().any(|m| m.name == name))?;
        Ok(())
    }

    fn monitors(&self) -> anyhow::Result<Vec<Monitor>> {
        parse_monitors(&hyprctl(&["-j", "monitors", "all"])?)
    }
}

/// `hyprctl -j monitors` as [`Monitor`]s. Sizes are in pixels of the mode.
pub fn parse_monitors(json: &str) -> anyhow::Result<Vec<Monitor>> {
    let list: Vec<serde_json::Value> = serde_json::from_str(json).context("reading hyprctl's monitor list")?;
    list.iter()
        .map(|m| {
            let int = |k: &str| m[k].as_i64().with_context(|| format!("monitor without {k}"));
            Ok(Monitor {
                name: m["name"].as_str().context("monitor without a name")?.to_string(),
                x: int("x")? as i32,
                y: int("y")? as i32,
                width: int("width")? as u32,
                height: int("height")? as u32,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_major_and_minor() {
        assert_eq!(major_minor("0.57.2"), Some((0, 57)));
        assert_eq!(major_minor("v0.41.0"), Some((0, 41)));
        assert_eq!(major_minor("dirty"), None);
    }

    #[test]
    fn monitor_list_is_read() {
        let json = r#"[{"id":0,"name":"HDMI-A-2","x":0,"y":0,"width":1920,"height":1080,"scale":1.0},{"id":1,"name":"YUXTA","x":1920,"y":0,"width":2000,"height":1200}]"#;
        let ms = parse_monitors(json).unwrap();
        assert_eq!(ms[1], Monitor { name: "YUXTA".into(), x: 1920, y: 0, width: 2000, height: 1200 });
        assert!(parse_monitors("[{\"name\":\"X\"}]").is_err());
    }
}
