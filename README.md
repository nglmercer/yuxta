# Yuxta

**Your tablet, to one side.**

Yuxta turns any device with a browser (a tablet, a phone, another computer) into a real extended monitor for a Linux PC. Run one command on the PC, open the link or scan the QR code on the device, and you see and control the virtual monitor by touch. Nothing is installed on the device.

> **Status: early development.** Version 0.1 is being built milestone by milestone. Every command works; latency is still to be measured end to end.

## Requirements (0.1)

- Linux with **Hyprland** (Wayland). Sway, X11, KDE Plasma and GNOME are planned.
- PipeWire, and `xdg-desktop-portal-hyprland` for PipeWire capture.
- A GPU with VA-API H.264 encoding (AMD or Intel). Software encoding is the fallback.
- The PC and the device on the same local network.
- On the device: a modern browser.

## Install

From source:

```sh
cargo build --release
install -Dm755 target/release/yuxta ~/.local/bin/yuxta
```

On Arch Linux, `packaging/PKGBUILD` builds a package:

```sh
cd packaging && makepkg -si
```

## Usage

| Command | What it does |
|---|---|
| `yuxta up` | Creates the virtual monitor, starts streaming and shows the URL and QR code |
| `yuxta down` | Stops everything and removes the virtual monitor |
| `yuxta pair` | Shows the running session's address and QR code again |
| `yuxta doctor` | Checks the compositor, dependencies, GPU, firewall and network, with a fix for each problem |
| `yuxta status` | Shows the active session, connected devices and latency |

## Configuration

Every key is optional; command-line flags win over the file. `~/.config/yuxta/config.toml`:

```toml
monitor_name = "YUXTA"
width = 2000
height = 1200
refresh_hz = 60
position = "auto-right"
bitrate_kbps = 20000
port = 7420
disconnect_timeout_s = 300
```

## Security

- A new random token for every session; connections without it are refused.
- Listens only on the local network address, never on the internet.
- One device at a time by default.
- Always over TLS, with a self-signed certificate made for your local address on first use and kept, with its private key readable only by you, in `~/.local/share/yuxta/`. Browsers need a secure page for the video decoder and the app install, so there is no plain-HTTP mode. The first time, the browser warns about the certificate; accept it once.

See [SECURITY.md](SECURITY.md) to report a vulnerability.

## Known limitations

- Only Hyprland in 0.1.
- On Hyprland, a drag on the tablet does not move tiled windows: Hyprland moves them with Super and drag, and the tablet has no Super key yet.
- No pen pressure, audio, USB connection or shared clipboard yet (planned for 0.4).
- Latency, CPU and GPU figures will be published here once they are measured on real hardware. None are claimed before that.

## Documentation

- [Architecture](docs/architecture.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Adding a backend](docs/adding-a-backend.md)

## License

[Apache-2.0](LICENSE).
