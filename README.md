# stalldeck

**tmux for your AI coding agents, with what each one is doing beside them.**

![stalldeck: three Claude Code panes and a shell; the first one asks for a permission](demo/stalldeck.gif)

You run Claude Code in one terminal, Gemini CLI in another, Codex, agy or opencode in more, and every few
minutes you go round them to see who is waiting for you, whose context is nearly full and what
it has all cost. `stalldeck` runs them **in one terminal**, one at a time or tiled, with a
list beside them: the state of each, the tool it is using, how full its context is, and what
it has all cost. **When an agent asks for a permission the list says `needs you` in amber and the
footer names it, whichever pane you are looking at; `Alt+J`
takes you to it.**

The panes belong to a daemon that stalldeck starts for you, not to your terminal. Close the
window, run `stalldeck` again, and they are all still there.

- **Real terminals.** Each pane is a full terminal: colours, cursor and function keys, paste,
  window title, scrollback.
- **Needs you.** Permission prompts and questions turn the entry amber, with a desktop
  notification and the terminal bell.
- **Context at a glance.** A percentage per agent says how much of its context window the prompt
  fills. At 85 % and again at 95 % the deck warns once.
- **Tokens and cost** per agent and for every session since the daemon started, closed panes
  included (`Ctrl-]` `$`).
- **Alert log** (`Ctrl-]` `!`), **inspector** (`Ctrl-]` `i`), **limits**, **restart and
  resume**, **layouts**, one pane at full size or all of them tiled.
- **Any program.** `shell` panes sit next to the agents (tests, logs, `git`).

It reads the files the agents already write on your disk, through stalltop (my monitor for
the same agents, used here as a library). Nothing to configure, nothing to install in your
agents, and stalldeck itself uses no network.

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

The agents you want to run (`claude`, `gemini`, `codex`, `agy`, `opencode`) must be on your `PATH`. The welcome
screen ticks the ones it found, and the new pane dialog greys out the others.

**End a running daemon before you install or rebuild**: it stays the old program. Finish what the
panes are doing, run `stalldeck kill-server`, install, and `stalldeck --last --resume` opens the
panes again, as new programs. An update that changes the protocol between the two leaves the new
`stalldeck` refused by the old daemon, `ls`, `attach` and `kill-server` included: then only the old
binary, or `kill <pid>` with the pid the refusal names, can end it, and its panes with it.

## First minute

```sh
stalldeck                                  # an empty deck: Alt+N opens a pane
stalldeck claude gemini                    # two panes in the current directory
stalldeck claude:~/api claude:~/web shell  # a directory per pane
stalldeck claude:~/api=review shell=logs   # and a name
```

Press `Alt+Q` to leave. The panes go on running; `stalldeck` brings them back.

```sh
stalldeck               # start the daemon if none runs, and attach
stalldeck attach        # attach only; never starts a daemon
stalldeck ls            # the panes: number, kind, name, directory, state, pid, size, history
stalldeck kill-server   # end the daemon and every pane; asks first if programs still run (--yes: do not ask)
```

With a daemon already running, `stalldeck claude:~/api` opens that pane in it and attaches.

## The app

`stalldeck-app` is the same deck in a window of its own, without a terminal around it. For now it runs on
Wayland only (GNOME is where it was tried).

```sh
cargo install --path .        # stalldeck: the app starts the daemon through it, so install both
cargo install --path gui      # stalldeck-app
stalldeck-app --install       # puts StallDeck among your applications (--uninstall takes it away)
```

It attaches to the daemon you already have, or starts it, and the two can be open together: the panes are the
same. Closing the window detaches, like `Alt+Q`. Every key in [Keys](#keys) works, and the window adds these:

| Key | Action |
|---|---|
| drag, double click, triple click | select text in a pane, a word, a line |
| `Ctrl+Shift+C` / `Ctrl+Shift+V` | copy the selection / paste |
| middle click | paste what is selected |
| `Ctrl` `+` / `-` / `0` | larger, smaller, usual text |

A pane stands still while you drag over it, and a line that was wrapped is copied as one.

It uses the monospace font of your GNOME settings, and asks your shell for its `PATH` once at the start, so
agents installed in a folder that only `.bashrc` or `.zshrc` names are found from the application grid too.
`--socket`, `--home`, `--no-notify`, `--prefix` and `--theme` are those of [Flags](#flags);
`--snapshot deck.png --size 1280x800` writes a picture of the running deck and opens no window.

It draws only what changed, on the processor, and does nothing while nothing changes. Measured on one laptop at
1440x833: 23 to 27 MB of memory, no processor time in 30 s with an idle shell, about 3 % of one core with an agent
working in view. Input methods for Chinese, Japanese and Korean are not supported yet, and the terminal bell is
not played.

## Keys

The common commands are one chord:

| Chord | Action |
|---|---|
| `Alt+N` | new pane: `c` Claude, `g` Gemini, `x` Codex, `a` agy, `o` opencode, `s` shell, then the directory (Enter starts it; `Tab` completes, `↑` `↓` recent directories, `Ctrl-U` clears, `Ctrl-W` drops the last folder) |
| `Alt+↑` `Alt+↓` | previous / next pane |
| `Alt+1`-`9` | focus that pane (many terminals keep these for their own tabs) |
| `Alt+J` | focus the pane that waits: the one that has needed you longest first, then the next, then the rate-limited ones |
| `Alt+W` | close the focused pane. While its program runs it asks first: `y` ends it, any other key keeps it |
| `Alt+Z` | one pane ↔ all panes tiled |
| `Alt+R` | restart an exited pane: same slot, kind and directory |
| `Alt+Shift+R` | the same, resuming the agent's last session |
| `Alt+S` | list on / off |
| `Alt+H` | help |
| `Alt+Q` | detach: leave the deck, every pane goes on running |

Everything else you type goes to the focused pane, every other Alt chord included. The chords are
not taken while a dialog is open. For a program that uses one of them itself (nano's `Alt+W`, an
agent's `Alt+↑`), press the prefix and then the chord: the program gets it.

`Ctrl-]`, the **prefix**, still works: press it, then one key. The commands without a chord need it.

| Key after the prefix | Action |
|---|---|
| `n` / `c`, `1`-`9`, `x`, `z`, `r`, `R`, `s`, `?`, `q` / `d` | as the chords above (`x` closes without asking, `?` is the help) |
| `Space` / `a` | focus the pane that waits |
| `Tab` `→` `↓` `l` `j` | next pane |
| `⇧Tab` `←` `↑` `h` `k` | previous pane |
| `Enter` | in the grid: zoom the focused pane, and back to the tiles |
| `w` | save the layout under a name |
| `[` or `PgUp` | scroll mode: `↑` `↓` / `k` `j`, `PgUp` `PgDn`, `g` top, `G` bottom, `Esc` back |
| `,` | rename the focused pane (empty brings the project back) |
| `$` | cost of every session since the daemon started |
| `!` | alert log, newest first; `Enter` focuses the pane |
| `i` | inspect the focused pane: session, tokens by kind, tools, files written, recent events |
| `K` | list the programs a daemon that died left running; `y` ends them |
| `Ctrl-]` again | send `Ctrl-]` itself to the program |
| any of the chords above | send that chord to the program |

A click on a pane or on its entry in the list focuses it; one on `+ New agent` opens the dialog,
where the kinds can be clicked too; one on a chord in the footer does it.

The wheel is for the pane under the pointer. A program that asked for the mouse (opencode does) is
told of it at that cell, another that has the whole screen (a pager, an editor) gets arrow keys,
and for the rest, and in scroll mode, it moves through the pane's history. A daemon that an
earlier stalldeck started knows only the history: end it once with `stalldeck kill-server`.

## What survives what

| What happens | The programs in the panes |
|---|---|
| `Alt+Q`, or the terminal window closes | go on. The next `stalldeck` shows their screens and history, the alert log (with what was raised meanwhile) and the costs |
| `Alt+W` then `y`, or `Ctrl-]` `x` | that pane's program is hung up, and killed if it is still there 2 s later |
| `stalldeck kill-server`, or `SIGTERM` to the daemon | the same, for every pane |
| the daemon dies (crash, `kill -9`) | their terminals close, which hangs them up. A pane's program that ignores that goes on: the next daemon lists it, and `Ctrl-] K` ends it. `stalldeck --last --resume` opens the panes again |
| reboot | everything ends; `stalldeck --last` opens new programs in the same directories |

A program that ends leaves its pane there, with its exit code, until you close or restart it.
The daemon ends by itself when it has no pane and no terminal attached, and the costs and the
alert log end with it.

**A shell's background jobs can outlive their pane, `kill-server` and a daemon that dies, and
nothing lists them.** What is ended is the pane's program and its process group. Tried with
bash 5.2 in a shell pane, both for `Alt+W` and for `kill-server`: a plain `sleep &` ended,
one started with `nohup` or followed by `disown` went on. A closed tmux 3.5a pane left the
same two. One started with `setsid` also outlived `kill-server`, and a `nohup`'d one a
`kill -9` of the daemon. The terminal closes with the pane: what such a job prints after that fails,
as in any closed terminal, and a program that does not expect it may end; start it with `nohup` or
send its output to a file.

Logging out has not been tried. A system set to end your processes at logout ends the daemon
with them.

**Several terminals** can attach at once. Each has its own focus, zoom and scroll position. A
pane has one size, that of the terminal that last typed into it or attached showing it; the
others say `size set by another client` in its title, and a smaller one sees only the top left
of it until you type there. Inside a pane `stalldeck` does not attach to the deck it is in; `ls`,
`kill-server` and a deck with another `--socket` work there.

## Who can reach the daemon

The daemon listens on a Unix socket (mode `0600`) in a directory only you can enter (`0700`),
and checks the user id of whoever connects (the refusal of another user has not been tried
with a second account).

**Every program running as you can reach it, the agents in the panes included.** Such a program
can list the panes, read their screens and history, type into them, open new ones and end them
all. stalldeck does not protect one pane, or itself, from your own programs.

## Layouts

A layout is the deck's panes (kind, directory, name, the id of the agent's last session), the
focused one and the view. `Ctrl-]` `w` saves one. `last` is kept up to date on its own, so it
cannot be chosen as a name, and closing every pane leaves it as it was with the last one.

```sh
stalldeck --last                    # what was open last, every agent starting afresh
stalldeck -l work --resume          # the `work` layout, each agent on its last session
stalldeck -l work shell:~/logs      # the layout, plus one more pane
```

`-l` and `--last` are refused while the daemon has panes. Without `--resume` every agent starts
a new session; with it, `claude --resume <id>`, `codex resume <id>` or
`gemini --resume latest`; `agy` and `opencode` have no id to keep, so `Alt+Shift+R` on their pane runs
`--continue` and `-l` starts them fresh. `--continue` takes up the conversation the program used
last, which with two such panes can be the other one's. A pane whose directory is gone is skipped with an entry in the alert
log, **and `last` is then written without it**, session id included; a layout saved with `w`
is not rewritten. For the same reason `Alt+R` is refused when the pane's directory no
longer exists.

## Flags

| Flag | |
|---|---|
| `[SPEC]...` | panes to open: `claude`, `gemini`, `codex`, `agy`, `opencode`, `shell`, each optionally `:directory`, then `=name` |
| `--socket <path>` | the daemon's socket, in place of the usual one; `$STALLDECK_SOCKET` does the same. A directory where another user could put a socket of their own is refused |
| `-l`, `--layout <name>` | open a saved layout |
| `--last` | open the panes that were open last |
| `--resume` | with `-l` or `--last`: each agent continues its session |
| `--interval <ms>` | refresh of the stats, default 1000, at least 200 (daemon) |
| `--history <N>` | lines of scrollback per pane, default 5000, from 100 to 100000; 5000 lines at 200 columns take about 24 MB (daemon) |
| `--home <dir>` | read agent data from another home directory (daemon) |
| `--no-notify` | no desktop notifications (daemon) |
| `--no-bell` | no terminal bell |
| `--prefix <key>` | default `ctrl-]`; also `ctrl-b`, `C-a`, `^a` |
| `--theme <name>` | `ember` (default), `mocha`, `nord`, `mono`; also `$STALLDECK_THEME` |
| `--color <depth>` | `truecolor`, `256` or `16`; detected when left out |
| `--summary` | print what each session cost when you detach |

Flags marked "daemon" count when the daemon starts. A later `stalldeck` that gives other
values is told they are ignored. The other flags are each terminal's own.

`--color`, `--theme` and `NO_COLOR` change how that terminal draws the deck. They do not
change the panes: what a program prints there keeps its colours. `NO_COLOR` (set and not
empty) forces `mono`.

A new pane's program is looked up on the `PATH` of the terminal that asks for it, and takes
from that terminal `PATH`, `VIRTUAL_ENV`, `SSH_AUTH_SOCK`, `DISPLAY`, `WAYLAND_DISPLAY`,
`DBUS_SESSION_BUS_ADDRESS`, `LANG` and `LC_*`. Every other variable, `SHELL` included, is the
daemon's, which is that of the `stalldeck` that started it, except `TERM`, `COLORTERM` and
`STALLDECK_PANE_OF` (the daemon's socket, by which a `stalldeck` knows that it is in a pane),
which stalldeck sets itself.

```
stalldeck · cost by session (API-equivalent)
  claude  api         opus-5-5    1.0M tok  $0.61
  claude  web         sonnet-5-5  1.5M tok  $0.55
  claude  docs        haiku-4-5   284k tok  $0.08
  total   3 sessions              2.8M tok  $1.24
```

That is what `--summary` and `kill-server` print.

## The list

```
 StallDeck                $0.05

▌● 1 api                 claude
▌  Read server.rs           22%

 ! 2 web                 claude
   needs you  Bash(npm t…   31%

 ○ 3 docs                   agy
   idle

 + New agent
```

| | |
|---|---|
| Top | the cost of every session so far, API-equivalent |
| Mark | `●` working, `◐` working but quiet, `!` **needs you**, `■` rate-limited, `○` idle, `×` ended, `•` a shell that runs |
| Number | on the first nine: `Alt+1`-`9`, or the prefix and the digit, goes there |
| Second line | the request it waits with; otherwise its latest tool call while it works; otherwise its state, or for a program of which only `running` is known the window title it set |
| Percentage | the latest prompt over the model's window; amber at 60 %, red at 85 % |

The list needs 72 columns. The title line of a pane has its number, name, kind, model and state, then
context, cost, tokens and folder as far as there is room; a pane that is scrolled back says so there,
as `↑7` where that is all that fits. How a
session is matched to its pane is in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## The limits

At the bottom of the list, per agent kind with a pane open, how much of the 5-hour and
weekly limits is used, and when a window that is nearly full resets:

```
 claude  5h 62% · wk 41%
 codex   5h 91% · resets 1h40m
 gemini  at its limit · 2h07m
```

Where there is no row for each, the agents share one, and the least used are left out of it if it
is too narrow for all. A window nobody reported is not shown, nor is an agent with nothing. The numbers are
read locally: Codex's session log, a rate-limited session, a limit message on a pane's screen,
and for Claude a **status-line tap**. A Claude pane starts as `claude --settings <file>`, which
makes Claude run `stalldeck __statusline` as its status line; that command keeps the session id
and the two rate-limit windows, and prints nothing. `STALLDECK_CLAUDE_TAP`, read from the
environment of the daemon:

| Value | Effect |
|---|---|
| `auto` (default) | tap, unless Claude's settings (yours or the project's) already set a `statusLine`; then the alert log says the tap was skipped |
| `always` | tap anyway, replacing your status line in stalldeck's panes only |
| `never` | never tap |

## Where files live

On Linux:

| What | Where |
|---|---|
| socket, lock files, the tap's files | `$XDG_RUNTIME_DIR/stalldeck`, else `/run/user/<uid>/stalldeck`, else `/tmp/stalldeck-<uid>` |
| layouts | `$XDG_CONFIG_HOME/stalldeck/layouts`, else `~/.config/stalldeck/layouts` |
| `daemon.log` (no pane content), `panes.json` (the pid and command of each running program) | `$XDG_STATE_HOME/stalldeck`, else `~/.local/state/stalldeck` |

With `--socket` the lock files sit beside the socket you name. `STALLDECK_LIMITS_DIR` moves the
tap's files; where another user could swap them, Claude is started without the tap and the alert log
says so. Screens and history are held in the daemon's memory only.

If something removes the socket while the daemon runs, `stalldeck` says so and starts no second
one. `kill-server` cannot reach it then: end its process with `kill`, which ends its panes too.
`pgrep -f 'stalldeck __daemon'` finds it, and the message names the command for that one alone.

## Platforms

| System | State |
|---|---|
| Linux | built and tested; the only system it has run on |
| macOS | not run: no CI yet (the workflow file is written, the repository has no remote), and none of the hand checks M1 to M4 of the design has been done |
| Windows | not yet: after phase 2W |

## Limits, honestly

- **`Esc` and a key typed at once can be read as a chord.** A terminal sends `Alt+J` as `Esc` and `j`,
  so over ssh, or in a tmux with a long `escape-time`, `Esc` then `j` in vim may run the deck's
  command. In tmux, `set -sg escape-time 10` helps.
- **In a terminal, selecting text needs Shift.** The deck captures the mouse, so hold Shift to
  select with your terminal's own selection. The app selects without it.
- **Cost is API-equivalent.** It is what the tokens would cost at API list prices; on a
  subscription it is not money you spent. Models without a known price are left out.
- **The context percentage is an estimate.** The windows are constants per agent: a Claude
  session on the 1M window is measured against 200k until its context passes 200k.
- **No real agent has been run on this version.** The tests and the runs by hand use
  stand-ins. Claude Code, Gemini CLI, Codex, agy and opencode in a pane, and desktop
  notifications, are still to be checked. Gemini and Codex expose no permission state, so their entries are never amber
  for "needs you". Nothing of agy's or opencode's files is read: their entries say `working`
  while they print and `idle` otherwise, their bell goes to the alert log, and they have no
  context, cost or limits.
- **A subset of the terminal protocol.** No kitty keyboard protocol (Shift+Enter arrives as
  Enter; in Claude Code type `\` then Enter), no inline images, no clipboard escape (OSC 52),
  and of the mouse only the wheel is passed on to the programs.
- **Reflow on the normal screen only.** Full-screen programs redraw on resize, as the agents do.
- **Nothing survives the daemon.** Screens and history are not saved to disk; a layout keeps
  which programs ran where.
- **The limits are unverified against real agents.** The tests never start a real Claude,
  Codex or Gemini. Check Claude's row against `/usage` and Codex's against `/status` before you
  trust it.
- **The GIF is of an earlier look and uses stand-in agents**, so it shows no real sessions or money.
- **stalldeck needs the `context_tokens` field** that was added to stalltop for it. Until
  stalltop is published with it, build both from the same checkout pair.

## Try it without any agent

```sh
./demo/run.sh
```

starts the deck on three stand-in agents and a shell, in a throwaway home with a daemon of its
own. Press `Alt+↓` and wait a few seconds: the first agent asks for a permission and
its entry turns amber. `Alt+Q` leaves and ends the demo's daemon. It builds with
`cargo build --release` and runs `target/release/stalldeck`, so leave `CARGO_TARGET_DIR` unset.

## Roadmap

- macOS, then Windows.
- The kitty keyboard protocol, for Shift+Enter and friends.

## Built for Hack Club Stardance

stalldeck is my project for [Hack Club](https://hackclub.com) Stardance.

## License

MIT
