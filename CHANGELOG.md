# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/).

## Unreleased

### Added

- Workspace with one crate per pipeline piece and the interfaces each backend implements.
- `yuxta doctor`: checks Hyprland and its config API, PipeWire, the screen-sharing portal, the GPU render node, VA-API H.264 encoding, uinput, the firewall, the port and the local network address, with a fix for each problem.
- Optional configuration in `~/.config/yuxta/config.toml`.
- `yuxta up` creates the virtual monitor (Hyprland, with Lua or classic config) and removes it on Ctrl+C, SIGTERM, SIGHUP or `yuxta down`; flags override the config for one session. A monitor left behind by a killed session is cleaned up by the next `yuxta up` or `yuxta down`.
- Capture of the virtual monitor alone through wlr-screencopy, with no permission dialog; frames arrive only when the monitor changes.
- Low-latency H.264 encoding through FFmpeg: VA-API on the GPU, x264 as the fallback. No B-frames, a keyframe every second or on request, one packet per frame. Capture and encoding run on separate threads, and only the newest frame waits when the encoder is busy.
