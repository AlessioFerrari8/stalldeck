# stalldeck

**tmux for your AI coding agents, with a live card for each one.**

![stalldeck: three Claude Code panes and a shell; the first one asks for a permission and its card turns amber](demo/stalldeck.gif)

You run Claude Code in one terminal, Gemini CLI in another, Codex in a third, and every few
minutes you go round them to see who is waiting for you, whose context is nearly full and what
it has all cost. `stalldeck` runs them **in one terminal**, one at a time or tiled, and keeps a
card next to them: status, model, project, a context gauge, tokens, cost and a sparkline of
activity. **When an agent asks for a permission its card and its tab turn amber, the header
counts it and the footer names it, whichever pane you are looking at; `Ctrl-]` then `Space`
takes you to it.**

- **Real terminals.** Each pane is a full terminal: colours, cursor and function keys, paste,
  window title, scrollback. The agents' own interfaces work as they do anywhere.
- **Needs you.** Permission prompts and questions turn the card amber, with a desktop
  notification (and the terminal bell) the moment it happens.
- **Context at a glance.** A gauge per agent: how much of its context window the prompt fills,
  green, amber, red. At 85 % and again at 95 % the deck warns once: the footer says so, the
  bell rings, the alert goes to the log, and the pane's border carries a ` ctx 92% ` badge.
  The warning re-arms once the context drops under 75 % (after `/compact`).
- **What each agent is doing.** A line on every card: the request it waits on, or its latest
  tool call (`✎ Edit server.rs`, `$ Bash cargo test`), or how long it has been idle.
- **Alert log.** `Ctrl-]` `!` lists every alert of the run with its time; `Enter` takes you to
  the pane it was about. The header counts the ones you have not seen (`! 2`).
- **Inspector.** `Ctrl-]` `i` opens everything stalltop knows about the focused agent: tokens
  by kind, its tools as bars, the files it wrote, its latest events and an hour of activity.
- **Tokens and cost** per agent and for the whole deck, closed panes included: `Ctrl-]` `$`
  lists every session of the run, and with `--summary` the deck prints that list when you leave it.
- **Restart and resume.** When an agent exits, `Ctrl-]` `r` starts it again in the same slot
  and directory; `Ctrl-]` `R` resumes the session it had (`claude --resume`, `codex resume`,
  `gemini --resume latest`).
- **Layouts.** The deck remembers what was open when it ended: `stalldeck --last` opens the
  same agents in the same directories, with their names. `Ctrl-]` `w` saves the deck under a
  name for `stalldeck -l <name>`, and `--resume` asks each agent to continue its session.
- **Quick directories.** In the new pane dialog `Tab` completes the folder, `↑` `↓` go
  through the directories the deck's agents work in.
- **Names.** `Ctrl-]` `,` names a pane (`review`, `logs`); the name replaces the project in
  its tab, card and border.
- **Jump to whoever waits.** `Ctrl-]` `Space` focuses the agent that has been waiting longest,
  then the next one, then the rate-limited ones.
- **Two layouts.** One pane at full size, or all of them tiled, with `Enter` to zoom one tile
  and back; the programs get the new size on every switch.
- **A tab per pane** in the header, with its status, and the totals and the time on the right.
  The footer says which mode the deck is in and shows the keys that fit.
- **Limits dock.** At the bottom of the sidebar, for each agent kind that has a pane open: how
  much of its 5-hour and weekly limits is used and when each resets (see
  [The limits dock](#the-limits-dock)).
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

The agents you want to run (`claude`, `gemini`, `codex`) must be on your `PATH`. The deck
looks for them once, at start: the welcome screen ticks the ones it found, and the new pane
dialog greys out the others.

## Use

```sh
stalldeck                                  # an empty deck: Ctrl-] then n opens a pane
stalldeck claude gemini                    # two panes in the current directory
stalldeck claude:~/api claude:~/web shell  # a directory per pane
stalldeck claude:~/api=review shell=logs   # and a name
```

Everything you type goes to the focused pane. Deck commands start with the **prefix**,
`Ctrl-]`, then one key:

| Key after the prefix | Action |
|---|---|
| `n` / `c` | new pane: `c` Claude, `g` Gemini, `x` Codex, `s` shell, then the directory (Enter starts it); agents not on `PATH` cannot be picked. In the directory: `Tab` completes (the common part first, then once more for each folder that matches), `↑` `↓` the recent directories, `Ctrl-U` clears, `Ctrl-W` drops the last folder |
| `1`-`9` | focus that pane |
| `Space` / `a` | focus the pane that waits: the one that has needed you longest first, then the next, then the rate-limited ones, round again |
| `Tab` `→` `↓` `l` `j` | next pane |
| `⇧Tab` `←` `↑` `h` `k` | previous pane |
| `z` | one pane ↔ all panes tiled |
| `Enter` | in the grid: zoom the focused pane, and back to the tiles |
| `s` | sidebar on / off |
| `w` | save the layout under a name (`last` is offered; letters, digits, `.` `_` `-`) |
| `[` or `PgUp` | scroll mode: `↑` `↓` / `k` `j`, `PgUp` `PgDn`, `g` top, `G` bottom, `Esc` back |
| `x` | close the focused pane (stops its program) |
| `r` | restart the focused pane once its program has exited: same slot, kind and directory (a pane that still runs is left alone) |
| `R` | the same, resuming the agent's last session: `claude --resume <id>` (or `--continue` when no session was linked), `codex resume <id>` (or `--last`), `gemini --resume latest`; a shell just restarts |
| `,` | rename the focused pane (24 characters at most; empty brings the project back) |
| `$` | cost of every session the deck has run, closed panes included |
| `!` | alert log, newest first: `↑` `↓` to choose (the choice stays put when a new alert arrives), `Enter` focuses the pane it was about, `Esc` closes |
| `i` | inspect the focused pane: session, tokens by kind, tools, files written, recent events, the last hour of activity (any key closes) |
| `?` | help |
| `q` / `d` | detach: leaves the deck and lets every pane go on running; `stalldeck` brings it back, `stalldeck kill-server` ends it all |
| `Ctrl-]` again | send `Ctrl-]` itself to the program |

The mouse works too: a click on a tab, a pane or a card focuses it, the wheel scrolls the
history of the pane under the pointer.

The header has a tab per pane (` 1 ▲ api `: number, status, project), amber when that agent
needs you, and on the right the unread alerts (`! N`), how many agents need you, the deck's
cost and tokens, and the time. When
the tabs do not fit, they lose the project, then the status, then the last tabs make way for a
`+N`; the focused one always stays. The footer starts with the mode (`NORMAL`, `PREFIX`,
`SCROLL`, `ZOOM`, and `EXITED` while the focused program has ended) and shows the keys of
that mode, dropping the least useful ones on a narrow terminal. While a dialog is open it
names the dialog (`LOG`, `RENAME`, `NEW PANE`, ...) and lists the dialog's own keys instead.

The deck keeps a ledger of every agent session it has linked to a pane, with its latest
tokens and cost, and it survives closing the pane; the header totals it. With `--summary` the
ledger is printed on the normal screen when you leave the deck:

```
stalldeck · cost by session (API-equivalent)
  claude  review (api)  opus-5-5    320k tok  $0.20
  claude  web           sonnet-5-5  1.5M tok  $0.55
  total   2 sessions                1.8M tok  $0.75
```

| Flag | |
|---|---|
| `[SPEC]...` | panes to open at start: `claude`, `gemini`, `codex`, `shell`, each optionally `:directory`, then optionally `=name` (a name holds no `/`, so `shell:/a=b/c` is a directory) |
| `--prefix <key>` | the prefix key, default `ctrl-]`; also `ctrl-b`, `C-a`, `^a` |
| `--interval <ms>` | refresh interval of the stats, default 1000, at least 200 |
| `--history <N>` | lines of scrollback per pane, default 5000, from 100 to 100000; a full 5000 lines at 200 columns take about 24 MB per pane |
| `--no-notify` | no desktop notifications |
| `--no-bell` | no terminal bell on alerts, context warnings included |
| `--home <dir>` | read agent data from another home directory |
| `--theme <name>` | colours: `ember` (default), `mocha` (Catppuccin), `nord`, `mono`; also `$STALLDECK_THEME` |
| `--color <depth>` | `truecolor`, `256` or `16`; detected from `$COLORTERM` and `$TERM` when left out |
| `-l`, `--layout <name>` | open the panes of a saved layout; the `SPEC`s, if any, open after them |
| `--last` | open the panes the deck had when it last ended |
| `--summary` | print what each session cost on leaving the deck |
| `--resume` | with `-l` or `--last` only: ask each agent to continue the session it had |

`NO_COLOR` (set and not empty) forces `mono`: no colour but one grey for faint text; the
focus, the alerts and the key chips are drawn with bold, dim and reverse video. The themes colour the deck only; what runs inside a
pane keeps its own colours.

The sidebar needs a terminal at least 84 columns wide; below that it hides itself and the
panes get the whole width (the tabs and the footer still show who needs you).

### Layouts

A layout is the deck's panes (kind, absolute directory, name, the id of the agent's last session), the
focused one, and the view (grid, sidebar). They live in `$XDG_CONFIG_HOME/stalldeck/layouts`
(`~/.config/stalldeck/layouts` without it), one `<name>.json` each. `Ctrl-]` `w` saves one;
what is open is also kept in `last.json`, which `--last` opens. Both open only while no
pane is.

```sh
stalldeck --last                    # what was open last time, every agent starting afresh
stalldeck -l work --resume          # the `work` layout, each agent on its last session
stalldeck -l work shell:~/logs      # the layout, plus one more pane
```

Resuming is never automatic: without `--resume` every agent starts a new session in its
directory. With it, a pane that had a session starts with `claude --resume <id>`,
`codex resume <id>` or `gemini --resume latest` (Gemini resumes by position only, so it
takes the latest one of that directory); a shell, or an agent whose session was never seen,
just starts. A pane whose directory is gone, or whose kind this stalldeck does not know, is
skipped with an entry in the alert log; the others open.

### The limits dock

At the bottom of the sidebar, one entry per agent kind with a pane open (Claude, Codex,
Gemini):

```
 ─ limits ──────────────────
 claude  5h ███░ 62% 1h40m
         wk ██░░ 41% Wed 09:00
 codex   5h █░░░ 12% 3h05m
         wk ░░░░  3% Sun 18:00
 gemini  limit reached · 2h07m
```

Each row is the share of the window used and when it resets: a countdown under 24 hours, later
the weekday and time on a 24-hour local clock. A window nobody reported shows `–`, an agent
with nothing at all shows `no data`; the dock never invents a number. A figure older than five
minutes is marked stale (the full form says how old). The dock is drawn only in the room the
cards leave free: the full form above, else one line per agent, else one line for all
(`cl 62% · cx 12% · ge –`), else nothing. It also disappears with the sidebar (under 84
columns, or `Ctrl-]` `s`).

The numbers are the agents' own, read locally; stalldeck calls no network service and reads no
login file:

- **Claude: a status-line tap.** A Claude pane starts as `claude --settings <file> …`, where
  the file (in stalldeck's private runtime directory) makes Claude run `stalldeck __statusline`
  as its status line. Claude pipes that command the JSON it keeps for its status line; the
  command keeps only the session id and the two rate-limit windows, writes them to a private
  file, prints nothing and exits 0. Claude sends rate limits only on Pro, Max and Ultra
  accounts, and only after the first reply of a session. Claude runs the command when it redraws its
  status line (not confirmed against a real Claude), so an idle pane's figure may age.
- **Codex: its session log**, where stalltop is built: the `rate_limits` of the latest
  `token_count` event in today's and yesterday's `rollout-*.jsonl`.
- **A session stalltop reports as rate-limited** (Claude's 5-hour or weekly limit), shown as
  a hit at 100 %.
- **A limit message on a pane's screen, for all three agents**: Claude's and Codex's
  "You've hit your … limit" and Claude's "You've used N% of your … limit" banner, Gemini's
  "Usage limit reached" dialog (a hit is shown as 100 %; Codex's and Gemini's as
  `limit reached` for the agent, since their messages name no window). This is the only source for
  Gemini. A message without a reset time is ignored.

When several sources know the same window the newest window wins, and a screen message only
raises a reported figure or fills a gap; see "Limits" in
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

**`STALLDECK_CLAUDE_TAP`** (set in the environment of the first `stalldeck`, the one that
starts the daemon; case does not matter):

| Value | Effect |
|---|---|
| `auto` (default, also unset or empty) | tap, unless you have a `statusLine` of your own in Claude's `settings.json` (`$CLAUDE_CONFIG_DIR`, else `~/.claude`; with `--home <dir>`, `<dir>/.claude`) or in the project's `.claude/settings.json` or `.claude/settings.local.json`: then that pane is left alone and the alert log gets one entry titled `limits`: `your Claude status line is set, tap skipped` |
| `always` | tap anyway, replacing your status line in stalldeck's panes only |
| `never` | never tap |

Any other value is treated as `auto`, with an alert. A `--settings` you pass to `claude`
yourself always wins and nothing is added. A status line set by an organization's managed
settings outranks the tap and cannot be seen from here: the dock then says `no data`.
`STALLDECK_LIMITS_DIR` moves the directory the tap's files live in.

`stalldeck __statusline` is internal: Claude runs it, you do not. It is not in `--help`, and
its arguments and the files it writes may change.

### Try it without any agent

```sh
./demo/run.sh
```

starts the deck on three stand-in agents (`demo/agents/claude`, a script that writes real
session files into a throwaway home) and a shell. Press `Ctrl-]` then `2` and wait a few
seconds: the first agent stops to ask for a permission and its card turns amber. This is also
what the GIF above records. Layouts it saves go to the throwaway home too.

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
| Status | working, idle, **needs you** (for how long), rate-limited (until when), exited |
| Doing now | the request it waits on, in amber; otherwise its latest tool call with a glyph (`✎` edits, `$` shell, `◔` reads, `⌕` searches, `•` anything else); otherwise `idle since 3m` |
| Context | the size of the latest prompt (input plus cache reads and writes) divided by the model's window: 200k for Claude, 1M for Gemini, 272k for Codex, 1M for models marked `[1m]` or for a context already past the named window (Claude Code does not record the 1M window in its transcripts); ticks at 60 % and 85 %, where it turns amber and red; `⚠` once the deck has warned about it |
| Tokens, cost | summed over the session; cost is API-equivalent. A resumed session counts what it cost before the deck too |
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
  `[1m]` hint); a model with another window shows a wrong percentage. A Claude session on
  the 1M window is only recognised once its context passes 200k, since its transcript
  carries the bare model id: until then it is measured against 200k, so it can warn early.
- **Claude Code is the tested path.** Gemini CLI and Codex run in panes and stalltop reads
  their files, but I have not seen a live Gemini or Codex pane linked yet (Gemini CLI was only
  run up to its folder-trust prompt). Neither exposes a permission state, so their cards are
  never amber for "needs you".
- **A subset of the terminal protocol.** No kitty keyboard protocol (Shift+Enter arrives as
  Enter; in Claude Code type `\` then Enter for a new line), no inline images, no clipboard
  escape (OSC 52), and the mouse is not passed on to the programs.
- **Reflow on the normal screen only.** A resized pane re-wraps what was printed, so a long
  line from `cat` is whole again once the pane is wide enough. Full-screen programs on the
  alternate screen are not re-wrapped; they redraw on resize, as the agents do.
- **A layout keeps panes, not screens.** It saves which programs ran where; the scrollback
  and what a shell was doing are not saved, and a shell always starts fresh.
- **It is not tmux.** There is no detach. Run stalldeck inside tmux if you need that.
- **The GIF uses stand-in agents**, so it shows no real sessions, paths or money. The cards in
  it are real output of the deck.
- **The limits dock is unverified against real agents.** The tests never start a real Claude,
  Codex or Gemini, so the tap, the Codex log and the screen messages are built from the
  documented payload, test fixtures and strings found in the programs. Check Claude's row
  against `/usage` and Codex's against `/status` before you trust it. Codex's and Gemini's
  rows are the least tested; macOS and Windows are untested.
- **stalldeck needs the `context_tokens` field** that was added to stalltop for it. Until
  stalltop is published with it, build both from the same checkout pair.

## Roadmap

- macOS (once stalltop can inspect processes without `/proc`).
- The kitty keyboard protocol, for Shift+Enter and friends.

## Built for Hack Club Stardance

stalldeck is my project for [Hack Club](https://hackclub.com) Stardance.

## License

MIT
