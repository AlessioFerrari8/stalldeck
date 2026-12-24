#!/usr/bin/env bash
# Runs stalldeck on stand-in agents (demo/agents/claude) in a throwaway home, so the README GIF
# never shows real sessions, paths or money. Extra arguments are passed to stalldeck.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d /tmp/stalldeck-demo.XXXXXX)"
# The daemon of these stand-ins must never be the one you use. It is ended before its folder goes.
export STALLDECK_SOCKET="$tmp/run/sock"
finish() {
  if [ -S "$STALLDECK_SOCKET" ]; then
    "$root/target/release/stalldeck" kill-server --yes >/dev/null 2>&1 || true
  fi
  rm -rf "$tmp"
}
trap finish EXIT
mkdir -m 700 "$tmp/run"
mkdir -p "$tmp/home" "$tmp/work/api" "$tmp/work/web" "$tmp/work/docs"
export DECK_DEMO_HOME="$tmp/home"
# Saved layouts (prefix w, and last.json), the log and the limits stay in the throwaway folder too.
export XDG_CONFIG_HOME="$tmp/config"
export XDG_STATE_HOME="$tmp/state"
export STALLDECK_LIMITS_DIR="$tmp/run/limits"
export PATH="$root/demo/agents:$PATH"
export SHELL="$root/demo/agents/demo-shell"

cargo build --quiet --release --manifest-path "$root/Cargo.toml"
cd "$tmp/work"
"$root/target/release/stalldeck" --home "$tmp/home" --no-notify --no-bell \
  "claude:$tmp/work/api" "claude:$tmp/work/web" "opencode:$tmp/work/docs" "shell:$tmp/work" "$@"
