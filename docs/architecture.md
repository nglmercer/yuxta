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
| `yuxta-hyprland` | `DisplayBackend` for Hyprland through `hyprctl` | Creates, lays out and removes the monitor |
| `yuxta-capture` | `CaptureBackend` through wlr-screencopy (shared memory) | Done; measured 59.5 fps at 2000x1200 on Hyprland 0.57 |
| `yuxta-encode` | `EncoderBackend`: `h264_vaapi`, `libx264` fallback | Done |
| `yuxta-transport` | Web server and stream to the browser | Not started |
| `yuxta-input` | `InputBackend` | Not started |
| `yuxta-cli` | The `yuxta` command | `doctor`, `up` (monitor only), `down` |

## Hyprland config APIs

Hyprland 0.57 can run a Lua config (`hyprland.lua`). There, `hyprctl keyword` is not available and monitor rules go through `hyprctl eval 'hl.monitor({...})'`. With a classic `hyprland.conf` they go through `hyprctl keyword monitor`. `yuxta-hyprland` asks the running Hyprland which one it uses (`hyprctl eval 'return 1'` answers `ok` only under Lua, and changes nothing).

## Cleaning up

`yuxta up` writes its pid and monitor name to `$XDG_RUNTIME_DIR/yuxta/session`. Ctrl+C, SIGTERM, SIGHUP and `yuxta down` remove the monitor, and Hyprland moves its workspaces and windows back to a real monitor. A session killed with SIGKILL cannot clean up; the next `yuxta up` or `yuxta down` removes the monitor it left.

## Measured capture and encoding (milestone 3)

`yuxta record FILE --seconds 10` (a hidden development command) on Hyprland 0.57.2, AMD Radeon Vega (Renoir) with Mesa 26.3, 2000x1200 at 60 Hz, a terminal scrolling text as fast as it can:

| Encoder | Frames per second | Convert, upload and encode, p50 / p95 | Presented to encoded, p50 / p95 | CPU (one core = 100 %) |
|---|---|---|---|---|
| VA-API (`h264_vaapi`) | 60.0 | 9.5 / 11.0 ms | 16.6 / 21.6 ms | 35 % |
| x264 (`ultrafast`, `zerolatency`) | 59.9 | 6.7 / 8.6 ms | 13.9 / 17.9 ms | 103 % |

Most of the VA-API time is the colour conversion to NV12 on the CPU and the upload; moving the conversion to the GPU is a known next step. These numbers stop at the encoder: network and browser decoding come on top and are measured in milestone 8.
