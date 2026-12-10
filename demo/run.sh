#!/usr/bin/env bash
# Runs stalldeck on stand-in agents (demo/agents/claude) in a throwaway home, so the README GIF
# never shows real sessions, paths or money. Extra arguments are passed to stalldeck.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/home" "$tmp/work/api" "$tmp/work/web" "$tmp/work/docs"
export DECK_DEMO_HOME="$tmp/home"
# Saved layouts (prefix w, and last.json at exit) stay in the throwaway home too.
export XDG_CONFIG_HOME="$tmp/config"
export PATH="$root/demo/agents:$PATH"
export SHELL="$root/demo/agents/demo-shell"

cargo build --quiet --release --manifest-path "$root/Cargo.toml"
cd "$tmp/work"
"$root/target/release/stalldeck" --home "$tmp/home" --no-notify --no-bell \
  "claude:$tmp/work/api" "claude:$tmp/work/web" "claude:$tmp/work/docs" "shell:$tmp/work" "$@"
