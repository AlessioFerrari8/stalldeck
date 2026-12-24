# StallDeck

**Run several AI coding agents side by side, and see which one is waiting for you.**

[![CI](https://github.com/AlessioFerrari8/stalldeck/actions/workflows/ci.yml/badge.svg)](https://github.com/AlessioFerrari8/stalldeck/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](Cargo.toml)

![The StallDeck window: a list of four panes on the left, and a Claude pane that asks for a permission](docs/img/app.png)

StallDeck is a terminal multiplexer made for coding agents. Claude Code, Codex, Gemini CLI, opencode, agy
and plain shells each get a pane, and a list beside them says what every one is doing, how full its context is
and what it has cost. A daemon owns the panes, so closing the window does not stop the agents.

It runs in your terminal (`stalldeck`) or in a window of its own on Wayland (`stalldeck-app`). It is written in
Rust and runs on Linux.

![Recording of a session with stand-in agents](demo/stalldeck.gif)

## What it does

- **Shows who needs you.** When an agent asks for a permission or a question, its entry turns amber, you
  get a desktop notification, and `Alt+J` takes you to it. Claude Code is read from its files; recent Claude
  Code, Codex and opencode also say it themselves, with the `OSC 7501` program status sequence, as any program
  can. A program's own notifications (`OSC 9`, `777`, `99`) show up as alerts of its pane.
- **Shows who has finished.** An agent that is done in a pane you were not looking at keeps a `✓` until you do,
  and you are notified.
- **Keeps agents running.** Close the terminal, come back later, run `stalldeck`: same panes, same screens, same
  history.
- **Tracks context and cost.** You see the context percentage and API-equivalent cost of each session, and a
  warning at 85 % and 95 % of the context window.
- **Shows usage limits.** What each agent says of its own limits, at the bottom of the list: a percentage where
  the agent gives one, a hit where it only says that, and `no data` otherwise. You are warned at 80 % and 95 %.
- **Runs your other programs too.** A dev server, a test watcher or an agent StallDeck does not know gets a
  pane of its own, with its exit code and a restart: `stalldeck -- npm run dev`, or `r` in the new pane dialog.
- **Brings your panes back.** After a reboot, press `r` on the empty deck to reopen the last panes, with their
  sessions resumed. You can also save layouts by name.
- **Runs real terminals.** Colours, scrollback, paste and full-screen programs work. Look at one pane at a time
  or at all of them tiled.

There is nothing to set up in your agents. StallDeck reads the files they already write on your disk and what
they print to their terminal, and makes no network connections itself.

## What works with which agent

Agents differ in what they leave on disk, so StallDeck cannot show the same things for all of them.

| | State | Needs you | Context | Tokens and cost | Limits | Resume |
|---|---|---|---|---|---|---|
| **Claude Code** | working, idle, limited | yes | yes | yes | 5-hour and weekly | its own session |
| **Codex** | working, idle, limited | recent versions | yes | yes | 5-hour and weekly | its own session |
| **Gemini CLI** | working, idle | no | yes | yes | daily, and once reached | the latest session |
| **agy** | working while it prints, else idle | bell only | no | no | 5-hour and weekly | the latest session |
| **opencode** | said by 2.x, else by its printing | 2.x | no | no | only once reached | the latest session |
| **shell** | running or ended | no | no | no | no | |

The limit figures are not all equally good. Claude's, Codex's and agy's are figures the agent writes out for
programs; Gemini's and opencode's are read off the screen, from text that a new version may word otherwise. So far
they are tested against stand-ins, not against the real agents: [where each comes from](docs/guide.md#limits).

- Gemini CLI does not record that it is waiting for a permission, so its entries never turn amber. Codex's do
  from a version that reports its status (0.163 does, 0.114 does not).
- For agy, and for an opencode that reports nothing, a terminal bell becomes an entry in the alert log.
- Cost is what the tokens would cost at API prices. On a subscription it is not money you spent.

## Install

Linux only.

### From a release

Download `stalldeck-<version>-x86_64-linux.tar.gz` from
[Releases](https://github.com/AlessioFerrari8/stalldeck/releases) (built for x86_64 with glibc 2.35 or newer),
then:

```sh
tar xzf stalldeck-*-x86_64-linux.tar.gz
install -m 755 stalldeck-*-x86_64-linux/stalldeck stalldeck-*-x86_64-linux/stalldeck-app ~/.local/bin/
stalldeck-app --install                # an entry in your app menu (optional)
```

### From source

You need [Rust](https://rustup.rs) 1.89 or newer.

```sh
git clone https://github.com/AlessioFerrari8/stalldeck
cd stalldeck
cargo install --locked --path .        # stalldeck, for the terminal
cargo install --locked --path gui      # stalldeck-app, the window (optional)
```

The agents you want to use must be on your `PATH`. The welcome screen shows which ones it found.

To look around without any agent, run `./demo/run.sh`. It builds StallDeck and opens it on stand-in agents, in a
temporary home with a daemon of its own.

## First minute

```sh
stalldeck                                  # an empty deck; Alt+N opens a pane
stalldeck claude codex                     # two panes in the current folder
stalldeck claude:~/api claude:~/web shell  # a folder for each pane
stalldeck claude:~/api=review              # and a name
stalldeck -- npm run dev                   # any program, in a pane of its own
```

1. Press `Alt+N`, choose an agent, confirm the folder with `Enter`.
2. Open a second one, and move between them with `Alt+↑` and `Alt+↓`.
3. Press `Alt+Z` to see them all at once, and again to go back.
4. Press `Alt+Q` to leave. The agents go on. `stalldeck` takes you back to them.

```sh
stalldeck ls            # list the panes
stalldeck attach        # attach, but never start a daemon
stalldeck kill-server   # end the daemon and everything in its panes
```

## Keys

| Key | Action |
|---|---|
| `Alt+N` | new pane |
| `Alt+↑` `Alt+↓` | previous, next pane |
| `Alt+1` to `Alt+9` | go to that pane |
| `Alt+Shift+↑` `Alt+Shift+↓` | move the pane up or down the list |
| `Alt+J` | go to the pane that waits for you |
| `Alt+Z` | one pane, or all of them tiled |
| `Alt+W` | close the pane (asks first while its program runs) |
| `Alt+R` | restart a pane that has ended |
| `Alt+Shift+R` | the same, and resume its session |
| `Alt+S` | show or hide the list |
| `Alt+H` | help |
| `Alt+Q` | leave; the panes go on running |

Less common commands take a prefix: press `Ctrl-]`, then the key.

| After `Ctrl-]` | Action |
|---|---|
| `p` | next layout of the grid: grid, main pane and stack, columns, rows |
| `m`, `M` | mark the pane; show only the marked ones |
| `[` | scroll through the pane's history |
| `/` | search it: `n` goes to the older match, `N` to the newer one |
| `v` | copy mode: move a cursor with the arrows or `hjkl`, select with `v`, copy with `y` |
| `!` | alert log |
| `$` | cost of every session |
| `i` | details of the focused pane: tokens, tools, files written |
| `,` | rename the pane |
| `w` | save the layout |

You can click panes, list entries and the keys in the footer. Everything else you type goes to the focused pane.
The [guide](docs/guide.md#keys) has the full list.

## The window

`stalldeck-app` shows the same deck without a terminal around it. It needs a Wayland session, fontconfig, and
`stalldeck` installed beside it or on your `PATH`.

```sh
stalldeck-app --install      # adds StallDeck to your applications (--uninstall removes it)
```

It uses the same daemon as the terminal program, and both can be open at once. Select text with the mouse, copy it
with `Ctrl+Shift+C`, paste with `Ctrl+Shift+V`, and change the text size with `Ctrl` `+`, `-` and `0`.

## Configuration

Nothing has to be configured. What you want changed goes in `~/.config/stalldeck/config.toml`, every line of it
optional:

```toml
theme = "nord"
history = 20000

[limits]
warn_at = [70, 90]

[[agents]]             # offered in the new pane dialog
name = "aider"
command = "aider"

[chords]
new = "alt+t"
close = false          # switched off
```

`stalldeck config` says where the file is and writes out everything that applies, so its output is a file to start
from. The [guide](docs/guide.md#configuration-file) has every setting. The flags you are most likely to want, which
beat the file:

| Flag | |
|---|---|
| `-l`, `--layout <name>` | open a saved layout |
| `--last` | open the panes that were open last |
| `--resume` | with either of those, continue each agent's session |
| `--prefix <key>` | another prefix, such as `ctrl-b` |
| `--theme <name>` | `ember`, `mocha`, `nord` or `mono` |
| `--no-notify`, `--no-bell` | no desktop notifications, no terminal bell |
| `--osc52 off\|ask\|on` | may a program in a pane set the clipboard; default `off` |
| `--summary` | print what each session cost when you leave |

| Variable | |
|---|---|
| `STALLDECK_THEME` | same as `--theme` |
| `STALLDECK_SOCKET` | same as `--socket`: which daemon to use |
| `STALLDECK_CLAUDE_TAP` | `never` turns off the reading of Claude's limits, `always` forces it ([why](docs/guide.md#limits)) |
| `STALLDECK_AGY_TAP` | the same for agy |
| `NO_COLOR` | the terminal program draws the deck without colour |

| StallDeck reads | |
|---|---|
| `~/.claude`, or `$CLAUDE_CONFIG_DIR` | Claude Code sessions, and whether you have a status line |
| `~/.codex`, or `$CODEX_HOME` | Codex sessions |
| `~/.gemini` | Gemini CLI sessions, and whether you have a status line in agy |
| `~/.config/stalldeck/config.toml` | your settings; never a file from a project's folder |

| StallDeck writes | |
|---|---|
| `~/.config/stalldeck/layouts` | layouts |
| `~/.local/state/stalldeck` | the daemon's log and the list of running programs |
| `$XDG_RUNTIME_DIR/stalldeck` | the socket, lock files and the limit figures of Claude and agy |

It does not change the agents' own files. Screens and history stay in the daemon's memory. All flags and paths are
in the [guide](docs/guide.md#flags).

## How it works

```
 stalldeck      ──┐                               ┌── terminal ── claude
 (terminal)       ├── Unix socket ── daemon ──────┼── terminal ── codex
 stalldeck-app  ──┘                  │            └── terminal ── shell
 (window)                            │
                                     └── reads ~/.claude, ~/.codex, ~/.gemini
```

The daemon starts each program in a pseudo-terminal and keeps its screen in memory. A client attaches over a Unix
socket, receives the rows that changed and sends what you type. Once a second the daemon reads what the agents
appended to their session logs and matches each session to its pane by process id.

The socket is open only to your user. Any program running as you can use it, **including the agents in the panes**:
one could read another pane or type into it. tmux has the same model.
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) has the details.

## Platforms and limits

| | |
|---|---|
| Linux | supported |
| macOS | not yet: it compiles, but process handling is not finished |
| Windows | not yet |

- **The window needs Wayland.** It has been tried on GNOME. It has no X11 support and no input methods for Chinese,
  Japanese and Korean.
- **If the daemon dies, so do the panes.** You can reopen them and resume their sessions, but screens and history
  are gone. The same goes for a reboot.
- **`Shift+Enter` is a new line where your terminal can tell it from `Enter`.** It can in the window and in kitty,
  foot, WezTerm, Ghostty and Alacritty. GNOME's terminals (Ptyxis, GNOME Terminal) send a plain `Enter` for it: use
  `Alt+Enter` or `Ctrl+J` there.
- **No images.** Programs in a pane get the mouse wheel, but no clicks.
- **Programs cannot set your clipboard** unless you let them: `--osc52 ask` asks for each request and `--osc52 on`
  takes them all (`OSC 52`).
- **Copying in GNOME's terminals needs `wl-clipboard`.** Drag over a pane, or use copy mode: the text goes to the
  terminal (`OSC 52`, which GNOME's ignore) and on Wayland to `wl-copy` too.
- **Agents change their file formats.** The tests use stand-in agents, so a new release of an agent can break its
  figures before a test notices. Compare the limits with `/usage` or `/status` before you rely on them.

## Documentation

- [Guide](docs/guide.md): every key and flag, layouts, limits, troubleshooting
- [Architecture](docs/ARCHITECTURE.md): how the code is organised
- [Design record](docs/design.md): the reasons behind it
- [Changelog](CHANGELOG.md)

## Contributing

Bug reports and pull requests are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) says how to build and test. Please
report security problems as [SECURITY.md](SECURITY.md) describes.

StallDeck reads the agents' logs with [stalltop](https://github.com/AlessioFerrari8/StallTop), a monitor for the
same agents.

## License

[MIT](LICENSE)
