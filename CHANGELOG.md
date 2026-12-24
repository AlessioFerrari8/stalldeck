# Changelog

All notable changes to this project are written down here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added

- Any command as a pane: `r` in the new pane dialog, or `stalldeck -- program args`, with its exit code and a
  restart. It is kept in layouts as a list of words, and a layout that would run commands lists them and asks
  first. A daemon from before this version has to be restarted for it.
- A configuration file, `~/.config/stalldeck/config.toml`: every chord and every key after the prefix can be
  changed or switched off, and theme, scrollback, notifications, the shares of a limit that are warned of and the
  default of `--osc52` can be set. Flags beat it. `stalldeck config` says where it is and what applies.
- Agents of your own in the configuration file (`[[agents]]`: name, command, arguments), offered in the new pane
  dialog and on the command line like the built-in ones.
- Layouts of the grid (`Ctrl-] p`): grid, one main pane with the others stacked, columns, rows. Panes can be
  marked (`Ctrl-] m`) and shown alone (`Ctrl-] M`), in the terminal and in the window.
- Panes can be moved up and down the list (`Alt+Shift+↑`, `Alt+Shift+↓`, or `Ctrl-] {` and `}`); layouts keep the
  order. `Alt+Shift+↑` and `↓` no longer reach the program in the pane: switch them off in the configuration file
  if a program needs them. A daemon from before this version has to be restarted for it.
- Copy from a pane: drag with the mouse, without `Shift` (double click for a word, triple for a line), or
  `Ctrl-] v` for a copy mode with the keys. Wrapped lines are joined. In a terminal the text goes to the terminal
  (`OSC 52`) and, on a Wayland session, to `wl-copy`, which GNOME's terminals need.
- Search in a pane's history: `Ctrl-] /`, or `/` in scroll mode, then `n` and `N` for the older and the newer
  match. In the terminal and in the window. A daemon from before this version has to be restarted for it.
- `Shift+Enter` starts a new line in the agents: in the window, and in terminals with the kitty keyboard
  protocol, which the deck now asks them for. Programs in a pane that ask for that protocol get it. GNOME's
  terminals send a plain `Enter` for `Shift+Enter`: `Alt+Enter` and `Ctrl+J` do the same there.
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
- A warning at 80 % and at 95 % of a usage limit, once for each window, and never from an old figure.
- Programs can say themselves what they are doing, with `OSC 7501` (the Program Status Protocol): recent Claude
  Code, Codex and opencode do, so that a Codex or opencode pane turns amber when it waits for you. A reported
  state goes before what is read from files or guessed from output.
- A program's notifications (`OSC 9`, `OSC 777`, `OSC 99`) are alerts of its pane.
- An agent that finishes in a pane you are not looking at is marked in the list until you look, and you are
  notified.
- A program can set the clipboard (`OSC 52`), if you allow it with `--osc52 ask` or `--osc52 on`.
- The limits panel reads more agents: agy's 5-hour and weekly quota (through a status line named for
  the session, `STALLDECK_AGY_TAP`), the daily percentage in Gemini CLI's footer, and opencode's free
  limit with the time it ends. It names every agent that has a pane, with `no data` where there is no
  figure.
- Protocol 2.3. A client and a daemon of 2.1, 2.2 and 2.3 work together: the older side is not sent what it
  does not know.

### Fixed

- A Codex session begun before yesterday showed no limits: the last 8 days of session logs are read.
