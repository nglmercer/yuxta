# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/).

## Unreleased

### Added

- Workspace with one crate per pipeline piece and the interfaces each backend implements.
- `yuxta doctor`: checks Hyprland and its config API, PipeWire, the screen-sharing portal, the GPU render node, VA-API H.264 encoding, uinput, the firewall, the port and the local network address, with a fix for each problem.
- Optional configuration in `~/.config/yuxta/config.toml`.
