//! Hyprland: the virtual monitor through `hyprctl`.

use std::process::Command;

use anyhow::{Context as _, bail};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_major_and_minor() {
        assert_eq!(major_minor("0.57.2"), Some((0, 57)));
        assert_eq!(major_minor("v0.41.0"), Some((0, 41)));
        assert_eq!(major_minor("dirty"), None);
    }
}
