# Contributing to Yuxta

Thank you for helping. Issues and pull requests are welcome.

## Before you start

- For anything bigger than a small fix, open an issue first so we can agree on the approach.
- New compositors, capture methods, encoders and input methods are backends: read [docs/adding-a-backend.md](docs/adding-a-backend.md).

## Building and checking

```sh
cargo build
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

CI runs the same checks on every pull request.

## Rules

- Keep a pull request to one topic and say how you tested it.
- Never claim a latency, CPU or memory figure you did not measure on real hardware; say what you measured and how.
- No emojis in code, docs or messages.
- No `#` comments in scripts, configuration files or generated code.
- Use [Conventional Commits](https://www.conventionalcommits.org): `feat:`, `fix:`, `docs:`, `refactor:`, `perf:`, `test:`, `ci:`.
- Update `CHANGELOG.md` under `## Unreleased` for anything a user will notice.

## License

By contributing you agree that your work is licensed under the [Apache License 2.0](LICENSE).
