# Contributing

Bug reports, ideas and pull requests are welcome.

## Build and test

You need Rust 1.89 or newer and Linux.

```sh
cargo build                                    # the terminal program
cargo build -p stalldeck-app                   # the window
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test --no-default-features               # the build without stalltop
```

Tests never start a real agent, never use your running daemon (always a `--socket` in a temporary
folder) and never read your real `~/.claude`. Use stand-in scripts, as `tests/` and `demo/` do.

## Where things live

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) describes the pieces. Two rules that the tests enforce:

- Code that differs between operating systems lives in `src/platform/` and nowhere else.
- Only `src/emu.rs` uses `alacritty_terminal`.

`crates/stalltop` is the library half of [stalltop](https://github.com/AlessioFerrari8/StallTop),
copied here so that the repository builds on its own.

## Style

- Keep changes small and focused, with a test that fails without them.
- Comments say why, not what.
- Commit messages: `Feat:`, `Fix:`, `Docs:` or `Chore:` and a short line.
