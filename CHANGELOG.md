# Changelog

All notable changes to this project are written down here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.1.0] - 2026-12-25

The first release: the terminal program `stalldeck` and the window `stalldeck-app`, for Linux.

### Agents

- Claude Code, Codex, Gemini CLI, opencode, agy, shells and any other command (`stalldeck -- npm run dev`),
  side by side, plus agents of your own from the configuration file.
- A list with each agent's state, what it is doing, how full its context is, and its cost and tokens where the
  agent records them. Agents that report their state (`OSC 7501`) are believed first, so Codex and opencode can
  turn amber when they wait for you.
- A mark and a notification when an agent finishes while you are not looking.
- Usage limits: Claude Code and Codex, agy (5 hours and week), Gemini CLI's daily figure and opencode's free
  limit, with `no data` where there is no figure, and a warning at 80 % and 95 %.

### The deck

- A daemon owns the panes, so they keep running when the terminal or the window closes. An empty deck offers to
  reopen the panes of last time.
- One-chord keys (`Alt+N`, `Alt+W`, `Alt+J` and friends), a clickable footer and a `Ctrl-]` prefix.
- Grid, main pane, columns and rows; marked panes alone; moving panes in the list; saved layouts.
- Search in a pane's history, copy with the mouse or the keys, and programs may set the clipboard if you allow it.
- `Shift+Enter` and the kitty keyboard protocol, where the terminal supports it (the window does).
- A configuration file for keys, theme, scrollback, notifications and warnings.
- Desktop notifications, a log of alerts, restart and resume.
