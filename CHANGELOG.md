# Changelog

All notable changes to this project are written down here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added

- Claude Code, Codex, Gemini CLI, opencode, agy and plain shells side by side, each in its own pane.
- A daemon that owns the agents, so they keep running when the terminal or the window closes, and
  clients that attach to it.
- A list of agents with their state (working, needs you, idle, exited), what each one is doing and
  how full its context is; cost, tokens and rate limits where the agent records them.
- `stalldeck-app`, a lightweight Wayland window with the same deck, and a launcher for the desktop.
- One-chord commands (`Alt+N`, `Alt+W`, `Alt+Z` and friends), a clickable footer, and a `Ctrl-]`
  prefix as a fallback.
- Layouts, restart and resume, scrollback and a log of alerts.
- The empty deck offers to reopen the panes of last time.
- Desktop notifications when an agent needs you or a rate limit is near.
