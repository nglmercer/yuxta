# Architecture

Yuxta is a pipeline of five pieces, each behind a trait in `yuxta-core`, so adding a compositor or an encoder means adding one implementation and nothing else.

```
DisplayBackend  creates and removes the virtual monitor
      |
CaptureBackend  captures that monitor only
      |
EncoderBackend  low-latency H.264
      |
Transport       to the browser
      |
InputBackend    touch from the browser, mapped to the virtual monitor only
```

| Crate | Role | In 0.1 |
|---|---|---|
| `yuxta-core` | Shared types, the traits and the configuration | Done |
| `yuxta-hyprland` | `DisplayBackend` for Hyprland through `hyprctl` | Version and config API detection |
| `yuxta-capture` | `CaptureBackend` | Not started |
| `yuxta-encode` | `EncoderBackend` | Not started |
| `yuxta-transport` | Web server and stream to the browser | Not started |
| `yuxta-input` | `InputBackend` | Not started |
| `yuxta-cli` | The `yuxta` command | `doctor` |

## Hyprland config APIs

Hyprland 0.57 can run a Lua config (`hyprland.lua`). There, `hyprctl keyword` is not available and monitor rules go through `hyprctl eval 'hl.monitor({...})'`. With a classic `hyprland.conf` they go through `hyprctl keyword monitor`. `yuxta-hyprland` asks the running Hyprland which one it uses (`hyprctl eval 'return 1'` answers `ok` only under Lua, and changes nothing).
