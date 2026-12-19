# Adding a backend

Each piece of the pipeline is a trait in `crates/yuxta-core/src/lib.rs`:

| Trait | Implement it to support |
|---|---|
| `DisplayBackend` | A new compositor (Hyprland, Sway, KDE Plasma and GNOME exist; see `yuxta-kde` for one that also brings its own capture node and input) |
| `CaptureBackend` | A new way to capture a monitor |
| `EncoderBackend` | A new encoder (NVENC, x264, AV1) |
| `InputBackend` | A new way to drive the pointer |
| `Transport` | A new way to reach the device (another protocol than HTTPS and a WebSocket) |

## Steps

1. Put the implementation in the crate for its piece, or in a new crate named after the environment (`yuxta-kde`).
2. Keep everything specific to that environment inside the implementation: the rest of the pipeline only sees the trait.
3. Add the checks your backend needs to `yuxta doctor`, each with a clear fix.
4. Add tests that run without the environment. Tests that need it must skip themselves when it is missing.
5. Document it in the README's requirements and in `docs/architecture.md`.
6. Detect it in `crates/yuxta-cli/src/desktop.rs`, from a variable only that desktop sets.
