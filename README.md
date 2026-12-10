# stalldeck

**tmux for your AI coding agents, with a live card for each one.**

![stalldeck: three Claude Code panes and a shell; the first one asks for a permission and its card turns amber](demo/stalldeck.gif)

You run Claude Code in one terminal, Gemini CLI in another, Codex in a third, and every few
minutes you go round them to see who is waiting for you, whose context is nearly full and what
it has all cost. `stalldeck` runs them **in one terminal**, one at a time or tiled, and keeps a
card next to them: status, model, project, a context gauge, tokens, cost and a sparkline of
activity. **When an agent asks for a permission its card turns amber, the header counts it and
the footer names it, whichever pane you are looking at.**

- **Real terminals.** Each pane is a full terminal: colours, cursor and function keys, paste,
  window title, scrollback. The agents' own interfaces work as they do anywhere.
- **Needs you.** Permission prompts and questions turn the card amber, with a desktop
  notification (and the terminal bell) the moment it happens.
- **Context at a glance.** A gauge per agent: how much of its context window the prompt fills,
  green, amber, red.
- **Tokens and cost** per agent and for the whole deck.
- **Two layouts.** One pane at full size, or all of them tiled; the programs get the new size
  on every switch.
- **Any program.** `shell` panes sit next to the agents (tests, logs, `git`).

It reads the files the agents already write on your disk, through stalltop (my monitor for
the same agents, used here as a library). Nothing to configure, nothing to install in your
agents, no network access.

## Install

From source (Rust 1.89 or newer), on Linux. stalldeck uses stalltop as a library, so the two
repositories sit side by side, and `Cargo.toml` points at `../stalltop` (change that path if
your stalltop folder has another name):

```sh
ls
# stalldeck  stalltop
cd stalldeck
cargo install --path .
```

The agents you want to run (`claude`, `gemini`, `codex`) must be on your `PATH`.

## Use

```sh
stalldeck                                  # an empty deck: Ctrl-] then n opens a pane
stalldeck claude gemini                    # two panes in the current directory
stalldeck claude:~/api claude:~/web shell  # a directory per pane
```

Everything you type goes to the focused pane. Deck commands start with the **prefix**,
`Ctrl-]`, then one key:

| Key after the prefix | Action |
|---|---|
| `n` / `c` | new pane: `c` Claude, `g` Gemini, `x` Codex, `s` shell, then the directory (Enter starts it) |
| `1`-`9` | focus that pane |
| `Tab` `→` `↓` `l` `j` | next pane |
| `⇧Tab` `←` `↑` `h` `k` | previous pane |
| `z` | one pane ↔ all panes tiled |
| `s` | sidebar on / off |
| `[` or `PgUp` | scroll mode: `↑` `↓` / `k` `j`, `PgUp` `PgDn`, `g` top, `G` bottom, `Esc` back |
| `x` | close the focused pane (stops its program) |
| `?` | help |
| `q` | quit (asks first while anything is still running) |
| `Ctrl-]` again | send `Ctrl-]` itself to the program |

The mouse works too: a click on a pane or a card focuses it, the wheel scrolls the history of
the pane under the pointer.

| Flag | |
|---|---|
| `[SPEC]...` | panes to open at start: `claude`, `gemini`, `codex`, `shell`, each optionally `:directory` |
| `--prefix <key>` | the prefix key, default `ctrl-]`; also `ctrl-b`, `C-a`, `^a` |
| `--interval <ms>` | refresh interval of the stats, default 1000, at least 200 |
| `--no-notify` | no desktop notifications |
| `--no-bell` | no terminal bell on alerts |
| `--home <dir>` | read agent data from another home directory |
| `--theme <name>` | colours: `ember` (default), `mocha` (Catppuccin), `nord`, `mono`; also `$STALLDECK_THEME` |
| `--color <depth>` | `truecolor`, `256` or `16`; detected from `$COLORTERM` and `$TERM` when left out |

`NO_COLOR` (set and not empty) forces `mono`: no colour at all, the focus and the alerts are
drawn with bold, dim and reverse video. The themes colour the deck only; what runs inside a
pane keeps its own colours.

The sidebar needs a terminal at least 84 columns wide; below that it hides itself and the
panes get the whole width (the header and footer still show who needs you).

### Try it without any agent

```sh
./demo/run.sh
```

starts the deck on three stand-in agents (`demo/agents/claude`, a script that writes real
session files into a throwaway home) and a shell. Press `Ctrl-]` then `2` and wait a few
seconds: the first agent stops to ask for a permission and its card turns amber. This is also
what the GIF above records.

## How it knows

stalldeck starts every program on its own pseudo-terminal, so it knows which process lives in
which pane. Every second it reads the transcripts the agents write (through stalltop), and
matches each session to a pane:

1. **By process.** The session's process is the pane's program or one of its children. This is
   exact, and it is what makes two panes in the same directory work.
2. **Otherwise** by agent, directory and start time: the newest session of that agent in that
   directory, started after the pane, that belongs to no other pane.

What the card shows comes from the session:

| | |
|---|---|
| Border | the model and the session's age |
| Status | working, idle, **needs you** (what it waits for), rate-limited, exited |
| Context | the size of the latest prompt (input plus cache reads and writes) divided by the model's window: 200k for Claude, 1M for Gemini, 272k for Codex, 1M for models marked `[1m]`; ticks at 60 % and 85 %, where it turns amber and red |
| Tokens, cost | summed over the session; cost is API-equivalent |
| Sparkline | tokens per minute over the last 12 minutes, the current minute in bold |

A shell has a smaller card: running or exited (with the exit code), the project and the
window title or directory.

Only agents running in this deck raise alerts. The design is in
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Limits, honestly

- **Linux only.** stalltop reads `/proc` to know which agents are alive.
- **Selecting text needs Shift.** The deck captures the mouse for clicks and the wheel, so
  hold Shift to select and copy with your terminal's own selection.
- **Cost is API-equivalent.** It is what the tokens would cost at API list prices. On a
  subscription it is not money you actually spent. Models without a known price are left out.
- **The context percentage is an estimate.** The windows are constants per agent (plus the
  `[1m]` hint); a model with another window shows a wrong percentage.
- **Claude Code is the tested path.** Gemini CLI and Codex run in panes and stalltop reads
  their files, but I have not seen a live Gemini or Codex pane linked yet (Gemini CLI was only
  run up to its folder-trust prompt). Neither exposes a permission state, so their cards are
  never amber for "needs you".
- **A subset of the terminal protocol.** No kitty keyboard protocol (Shift+Enter arrives as
  Enter; in Claude Code type `\` then Enter for a new line), no inline images, no clipboard
  escape (OSC 52), and the mouse is not passed on to the programs.
- **No reflow on resize.** A pane that shrinks cuts its lines until the program redraws. The
  agents redraw at once; a plain `cat` of a long line stays cut.
- **It is not tmux.** There is no detach. Run stalldeck inside tmux if you need that.
- **The GIF uses stand-in agents**, so it shows no real sessions, paths or money. The cards in
  it are real output of the deck.
- **stalldeck needs the `context_tokens` field** that was added to stalltop for it. Until
  stalltop is published with it, build both from the same checkout pair.

## Roadmap

- macOS (once stalltop can inspect processes without `/proc`).
- Saving and restoring a layout: which agents, in which directories.
- A visible warning when a context gauge turns red.
- The kitty keyboard protocol, for Shift+Enter and friends.

## Built for Hack Club Stardance

stalldeck is my project for [Hack Club](https://hackclub.com) Stardance.

## License

MIT
