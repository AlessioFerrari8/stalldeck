# StallDeck guide

The [README](../README.md) gets you started. This is the rest: every key and flag, what the numbers mean, and what
to do when something goes wrong.

- [Panes](#panes)
- [Keys](#keys)
- [The mouse](#the-mouse)
- [The list](#the-list)
- [Alerts](#alerts)
- [Context, tokens and cost](#context-tokens-and-cost)
- [Limits](#limits)
- [What survives what](#what-survives-what)
- [Layouts and resuming](#layouts-and-resuming)
- [Several clients](#several-clients)
- [The window](#the-window)
- [Flags](#flags)
- [Environment](#environment)
- [Files](#files)
- [Security](#security)
- [Updating](#updating)
- [Troubleshooting](#troubleshooting)

## Panes

A pane is one program in a terminal of its own. On the command line you name it with a spec:

```
kind[:folder][=name]
```

The kinds are `claude`, `codex`, `gemini`, `opencode`, `agy` and `shell`. The folder defaults to the current one,
and the name to the name of the folder.

```sh
stalldeck claude:~/api=review shell:~/api=logs
```

If a daemon is already running, the panes are added to its deck.

`Alt+N` does the same from inside. Choose a kind, then a folder:

| Key in the folder dialog | Action |
|---|---|
| `Enter` | start the program |
| `Tab` | complete the path; press it again to step through the matches |
| `↑` `↓` | recent folders |
| `Ctrl+U` | clear |
| `Ctrl+W` | remove the last folder of the path |

When a program ends, its pane stays with its last screen and exit code until you close it (`Alt+W`) or start it
again (`Alt+R`).

### Any command

A pane can run any program: a dev server, a test watcher, an agent that StallDeck has no kind for. On the
command line it goes after `--`, and runs in the current folder:

```sh
stalldeck -- npm run dev
stalldeck claude shell -- cargo watch -x test
```

Inside, press `Alt+N` then `r`, type the program and its arguments, and choose the folder. The line is split into
words as a shell would split it, with quotes and `\`, and nothing else is done with it: no variables, `~`, `*`,
pipes or `;`. StallDeck starts the program with exactly those words. For what only a shell can do, say so
yourself: `sh -c 'npm run build && npm start'`.

The pane is named after the program, shows its exit code when it ends and runs the same words again with
`Alt+R`. It has no session to resume and no state to read: it says running or exited, and what the program
reports of itself (`OSC 7501`, notifications, the bell). A daemon from an older version cannot run a command:
end it with `stalldeck kill-server`.

### Agents of your own

An agent you use often can have a name. In the [configuration file](#configuration-file):

```toml
[[agents]]
name = "aider"
command = "aider"
args = ["--model", "sonnet"]   # optional, each word on its own
```

The new pane dialog then offers it beside the built-in ones, under a digit, and `stalldeck aider:~/api=fix` works
on the command line. A name has up to 24 letters, digits, `.`, `_` and `-`, and is not that of a built-in kind, one
of its short forms (`c`, `g`, `x`, `a`, `o`, `s`, `sh`, ...) or a subcommand (`attach`, `ls`, `config`,
`kill-server`, `help`); there can be nine.

It is a [command](#any-command) with a name: no shell, no session to resume, no figures. Like agy, it counts as
working while it prints, and its bell is an alert. A saved layout keeps its name and its words, so loading one
asks first, as for any command.

## Keys

These work at any time, except while a dialog is open:

| Key | Action |
|---|---|
| `Alt+N` | new pane: `c` Claude, `g` Gemini, `x` Codex, `a` agy, `o` opencode, `s` shell, `r` a command |
| `Alt+↑` `Alt+↓` | previous, next pane |
| `Alt+1` to `Alt+9` | go to that pane |
| `Alt+J` | go to the pane that has needed you longest, then to the next one, then to those at a limit |
| `Alt+W` | close the pane. While its program runs it asks: `y` ends it, any other key keeps it |
| `Alt+Z` | one pane, or all panes tiled |
| `Alt+R` | restart an ended pane in the same place and folder |
| `Alt+Shift+R` | the same, and resume the agent's session |
| `Alt+S` | show or hide the list |
| `Alt+H` | help |
| `Alt+Q` | leave the deck; every pane goes on running |

The rest need the prefix. Press `Ctrl-]`, then one key:

| Key after the prefix | Action |
|---|---|
| `[` or `PgUp` | scroll mode |
| `/` | search the focused pane |
| `v` | copy mode: select and copy with the keys |
| `!` | alert log, newest first; `Enter` goes to the pane |
| `$` | cost of every session since the daemon started |
| `i` | inspector: session, tokens by kind, tools, files written, recent events |
| `,` | rename the pane; an empty name brings the folder's name back |
| `w` | save the layout under a name |
| `Enter` | while tiled, show the focused pane alone, and back |
| `K` | programs that a daemon which died left running; `y` ends them |
| `Tab` `→` `↓` `l` `j` | next pane |
| `Shift+Tab` `←` `↑` `h` `k` | previous pane |
| `Space` or `a` | same as `Alt+J` |
| `n` or `c`, `1` to `9`, `z`, `r`, `R`, `s`, `?`, `q` or `d` | same as the `Alt` keys above |
| `x` | close the pane without asking |
| `Ctrl-]` | send `Ctrl-]` itself to the program |
| any `Alt` key above | send that key to the program |

The last row is for programs that use one of these keys themselves, such as nano with `Alt+W`.

In scroll mode, `↑` `↓` or `k` `j` move by a line, `PgUp` `PgDn` by a page, `g` and `G` go to the top and the bottom,
and `Esc` returns to the live screen. So does typing in the pane.

## The order of the panes

`Alt+Shift+↑` and `Alt+Shift+↓`, or `Ctrl-]` `{` and `}`, move the focused pane up and down the list. `Alt+1` to
`Alt+9` count in that order, the grid follows it, and layouts keep it. A daemon from an older version cannot move
panes: end it with `stalldeck kill-server`.

## Layouts of the grid, and marked panes

`Alt+Z` shows all the panes at once. `Ctrl-]` `p` changes how they are placed, round these four:

| Layout | |
|---|---|
| `grid` | rows and columns, as even as they come |
| `main` | the first pane large on the left, the others one above the other beside it |
| `columns` | side by side |
| `rows` | one above the other |

"The first" is the first in the order of the list. The layout a deck starts with is `preset` in the
[configuration file](#configuration-file).

To watch some of the panes, mark them with `Ctrl-]` `m` (they get a `▪` beside their number) and press `Ctrl-]` `M`:
the grid then has the marked ones only, and next and previous go among them. Going to another pane, by its number or
with a click, shows all of them again until a marked one has the focus. `Ctrl-]` `M` ends it. A restarted pane keeps
its mark.

Marks, and the layout picked with `p`, are those of the terminal or window you are at: they are not saved in a
layout, and detaching forgets them.

## Searching a pane

`Ctrl-] /`, or `/` in scroll mode, opens a search line in the footer. Type what you look for and press `Enter`: the
pane goes to the newest match above the bottom of what you see, and marks it. The footer says which match it is,
counted from the newest.

| | |
|---|---|
| `n` or `↑` | the older match |
| `N` or `↓` | the newer one |
| `/` | another search |
| `Esc`, `q` or `Enter` | back to the live screen |

The text is looked for as you type it, with no special characters, also across a line that wraps. Case counts only
when you type a capital. While you are at a match the pane stands still for you, whatever its program prints, and no
key reaches the program. Other clients see no difference.

`--prefix` changes the prefix. It accepts forms such as `ctrl-b`, `C-a` and `^a`.

## A new line in an agent

`Shift+Enter` starts a new line in the message you are writing, where the key arrives as itself: in `stalldeck-app`,
and in terminals that have the kitty keyboard protocol (kitty, foot, WezTerm, Ghostty, Alacritty), which
`stalldeck` asks for it. `Alt+Enter` and `Ctrl+J` do the same everywhere.

A program in a pane that asked for the kitty keyboard protocol gets the key as that protocol writes it
(`ESC [ 13 ; 2 u`). One that did not gets a line feed, which is `Ctrl+J`; a full-screen program in a shell pane gets
a plain `Enter`, since to some (`nano`) `Ctrl+J` is a command of its own.

## The mouse

- Click a pane or its entry in the list to focus it.
- Click `+ New agent`, a kind in its dialog, or a key in the footer to use it.
- Drag over a pane to copy text; see [Copying text](#copying-text).
- The wheel acts on the pane under the pointer. A program that asked for the mouse receives it, another full-screen
  program (a pager, an editor) gets arrow keys, and anywhere else it scrolls the history.

Clicks and drags are not passed to programs.

## Copying text

**With the mouse.** Drag over a pane's text and let go: it is copied, and stays marked until your next key or click.
A double click takes a word, a path or an address; a triple click a line. A wrapped line is copied as one line, and
blanks at the end of a line are left out. Drag above or below the pane and its history scrolls as you move the
pointer, the further out the faster. Holding `Shift` still selects the way your terminal does, across panes and
borders.

**With the keys.** `Ctrl-] v`, or `v` in scroll mode or at a search match, puts a cursor in the pane's text. The
pane stands still and no key reaches its program.

| | |
|---|---|
| arrows or `h` `j` `k` `l` | move |
| `w` `b` | next and previous word |
| `0` `$` or `Home` `End` | start and end of the line |
| `PgUp` `PgDn`, `g` `G` | a page, the oldest line and the last |
| `v` or `Space` | select from here; again to stop |
| `V` | select whole lines |
| `y` or `Enter` | copy what is selected, or else the cursor's line, and leave |
| `/`, then `n` `N` | search, and put the cursor on the older or newer match |
| `Esc` | stop selecting; again to leave. `q` leaves at once |

**Where it goes.** In `stalldeck-app`, what you select with the mouse is the selection that the middle button
pastes, and `Ctrl+Shift+C` puts it on the clipboard; what you copy with the keys goes to the clipboard at once. In a
terminal, both go to the clipboard: `stalldeck` asks the terminal with `OSC 52`, and on a Wayland session of your
own (not over SSH) gives the text to `wl-copy` too, when it is installed. GNOME's terminals ignore `OSC 52`, so
there you need `wl-clipboard`; the footer says when the text went nowhere. This needs no `--osc52`, which is only
about programs. At most 1 MiB is copied at once.

Search and copy need a daemon of this version. One that an older version started has to be ended first
(`stalldeck kill-server`, which ends its panes).

## Copying from a program

Some programs copy for you, with the sequence `OSC 52`: an agent's "copy" command, or an editor over `ssh`. It is off
by default, as anything that is printed can carry it, a file you `cat` too. `--osc52` says what happens:

- `off` (default): nothing is copied.
- `ask`: the footer shows `pane N wants to set the clipboard (n bytes)`. `Alt+Y`, or a click on it, copies that one.
  Anything else drops it, and still does what it does.
- `on`: every request is copied.

`stalldeck` sends the text to the terminal it runs in, which has to allow `OSC 52` itself (some ask, some have it
off, and `tmux` wants `set-clipboard on`). `stalldeck-app` puts it on the Wayland clipboard. A request is at most
64 KiB and each pane gets one a second; what is more is dropped and counted in the alert log. A program can never
read the clipboard this way.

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

The top line has the cost of every session so far. Each entry has a mark, a number, the pane's name and its kind.
Below that is what the agent waits for, the tool it is using, or its state, and how full its context is.

| Mark | State |
|---|---|
| `●` | working |
| `◐` | working, but nothing was written for a while |
| `!` | needs you |
| `■` | at a usage limit |
| `○` | idle |
| `✓` | done: it has finished and you have not looked yet |
| `▲` | failed, and you have not looked yet |
| `×` | ended |
| `•` | a shell that runs |

The list needs a terminal at least 72 columns wide.

**Finished.** When an agent goes from working to done in a pane you are not looking at, the list marks it until you
do, and StallDeck raises an alert. You look at a pane when it has the focus in a client whose window (or terminal) has
the focus too; typing into it counts. It takes an agent's word for it: a report (below), Claude Code's status file,
or the turns in Codex's log. That a program has printed nothing for a while never counts, so Gemini CLI, agy and an
opencode that reports nothing are not marked. A terminal that does not say when it loses the focus (inside `tmux`
without `focus-events`, for one) is taken to have it.

How the state is known depends on the agent. A program that **says itself** what it does is believed before
anything else. It does so with `OSC 7501`, the
[Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status): StallDeck answers the
question whether it understands it, and the program then reports that it is working, waiting for you (with what
for), idle, done or failed. Recent Claude Code, Codex (0.163 does, 0.114 does not) and opencode (2.x) report this
way, and so can any script:

```sh
printf '\033]7501;state=blocked:kind=question\033\\'
```

What is under way is dropped when the program ends, or when a shell with prompt marks (`OSC 133`) shows its
prompt again. Without a report:

- **Claude Code** keeps a small file per running session that says whether it is busy, idle or waiting, and for what.
- **Codex** and **Gemini CLI** show as working or idle, and Codex also as at a limit. Neither records that it waits
  for a permission.
- **opencode** and **agy** count as working while they print, and as idle two seconds after they stop. StallDeck
  reads none of their files.

In a `tmux` or `screen` inside a pane, a report reaches StallDeck only if that program passes it on.

## Alerts

An alert appears in the footer, goes into the alert log (`Ctrl-]` `!`), and rings the terminal bell. These raise one:

| Alert | Agents | Desktop notification |
|---|---|---|
| needs you | Claude Code, and any program that reports it | yes |
| finished or failed, in a pane you are not looking at | Claude Code, Codex, and any program that reports it | yes |
| a notification the program sends (`OSC 9`, `OSC 777`, `OSC 99`) | any program | yes |
| hit a limit, can resume | Claude Code, Codex | yes |
| context at 85 %, and again at 95 % | Claude Code, Codex, Gemini CLI | no |
| a usage limit at 80 %, and again at 95 % | wherever the [limits](#limits) have a figure | yes |
| rang the bell | opencode, agy, while they report nothing | no |

`Enter` on an entry of the log goes to the pane that raised it. The context warnings start over once the context has
fallen below 75 %, for example after `/compact`.

A usage limit is warned of once for each window and share, and only from a figure that is less than five minutes old:
an old percentage says nothing of now. The next window is warned of anew. A daemon that is started again may repeat a
warning of the window it is in.

The daemon sends the notifications, so you get them with no client attached. The log keeps the last 100 alerts.
What a program prints can cause only so many: three at once and then one every ten seconds, for each pane, both of
"needs you" and of its own notifications. Their text is cut short and stripped of control characters.
`--no-notify` turns off the notifications, and `--no-bell` the bell of that terminal.

## Context, tokens and cost

**Context** is the size of the latest prompt as a share of the model's context window. It turns amber at 60 % and red
at 85 %. For Claude, each model is measured against its own window.

**Cost** is API-equivalent: the tokens times the list price of the model, from a table in the source
(`crates/stalltop/src/pricing.rs`). On a subscription it is not money you spent. Prices change, so treat it as an
estimate. A model that is not in the table shows no cost.

`Ctrl-]` `$` lists every session since the daemon started, closed panes included. `--summary` prints the same list
when you leave, and `stalldeck kill-server` when the daemon ends:

```
stalldeck · cost by session (API-equivalent)
  claude  api         opus-5-5    1.0M tok  $0.61
  claude  web         sonnet-5-5  1.5M tok  $0.55
  claude  docs        haiku-4-5   284k tok  $0.08
  total   3 sessions              2.8M tok  $1.24
```

## Limits

Below the list, each agent that has a pane shows how much of its limits is used. When one of them is nearly full, it
shows when that resets:

```
 claude    5h 62% · wk 41%
 codex     5h 91% · 1h40m
 gemini    day 12%
 agy       no data
 opencode  limit · 2h07m
```

A figure more than 5 minutes old is dimmed and says its age (`wk 40% · 6d ago`), in place of the other window
or the reset time where there is no room for both.

These are the agents' own figures, read on your machine: StallDeck asks no server and reads no login. `no data`
means that the agent has said nothing that StallDeck can read, not that nothing is used.

| Agent | Source | How good it is |
|---|---|---|
| Claude Code | the figures it gives to its status line, and limit messages on the screen | 5-hour and weekly, with reset times. Only Pro, Max and Ultra accounts have them, after the first answer of a session |
| Codex | its session log, of the last 8 days, and limit messages on the screen | 5-hour and weekly, with reset times, as old as the last turn. The shape of the log has not been checked against a real turn |
| Gemini CLI | the `quota` item of its footer, and the limit message on the screen | the day's percentage, with no reset time, as old as Gemini's last reply; with several panes, the most used one. The weakest: it needs the footer on screen with its `quota` item, in a pane wide enough for it, and goes away 30 minutes after the last reply or change |
| agy | the figures it gives to its status line | 5-hour and weekly of the model group in use (Gemini, or Claude and GPT); with panes on both, the more used one. As old as the last time a pane's figures changed. Not yet tried with a real agy |
| opencode | the "free messages" message on the screen | only the hit, of its free tier, with about the time it ends, while its message is the last thing in the session. It concerns the model in use: another one may still answer |

A figure read off a screen is only as good as the agent's wording: after an update that changes it, the row says
`no data`. A time that opencode gives without a date is taken as today's.

### The status line of Claude and agy

Claude Code and agy give their limits to a status-line command. So StallDeck starts them in its panes with
`--settings <file>`, where the file names `stalldeck __statusline` as the status line for that run; your own settings
files are not changed. For Claude the command stores the session id and the two limits, and prints nothing. For agy
it stores the limits of the two model groups, which group the pane is using and a hash of the conversation's id,
and nothing else of what agy tells it (which includes your account's address), and asks agy to go on showing its
own line with it.

If you have a status line of your own (for Claude in your settings or the project's, for agy in
`~/.gemini/antigravity-cli/settings.json`), StallDeck leaves it alone. The alert log then says that the tap was
skipped, and the row has only what the screen says (for agy, `no data`). `STALLDECK_CLAUDE_TAP` and
`STALLDECK_AGY_TAP` decide:

| Value | Effect |
|---|---|
| `auto` (default) | use the tap unless you have a status line |
| `always` | use it anyway, in place of your status line, in StallDeck's panes only |
| `never` | never use it |

The daemon reads the variables, so set them before the daemon starts. An agy too old to know `--settings` would not
start in a pane: set `STALLDECK_AGY_TAP=never` for it.

## What survives what

| What happens | The programs in the panes |
|---|---|
| you leave with `Alt+Q`, or the terminal closes | go on |
| you close a pane | that program gets a hang-up, and is killed if it is still there 2 seconds later |
| `stalldeck kill-server`, or `SIGTERM` to the daemon | the same, for every pane |
| the daemon crashes or is killed | their terminals close, which ends most programs. The next daemon lists those that went on, and `Ctrl-]` `K` ends them |
| the machine restarts | end |

The daemon ends by itself when it has no pane and no client. The costs and the alert log end with it.

A shell's background jobs can outlive their pane. StallDeck ends the pane's program and its process group, so a job
started with `nohup`, `setsid` or followed by `disown` goes on, and nothing lists it.

What happens at logout depends on your system. One that ends your processes then also ends the daemon.

## Layouts and resuming

A layout is the set of open panes: kind, folder, name and session of each (of a command, its words), and how you
were looking at them.
`Ctrl-]` `w` saves one under a name. The daemon keeps two by itself:

- `last` always holds the panes that are open now, or were open last.
- `previous` holds what `last` was before the current daemon started to change it.

```sh
stalldeck --last                  # the last panes, each agent starting afresh
stalldeck --last --resume         # the same, each agent on its session
stalldeck -l work --resume        # a saved layout
stalldeck -l previous             # the panes from before the current ones
stalldeck -l work shell:~/logs    # a layout and one more pane
```

On an empty deck the welcome screen offers the last panes too: `r` reopens them with their sessions resumed.

A layout opens only while the deck is empty. With panes open, close them or run `stalldeck kill-server` first. A pane
whose folder is gone or whose program cannot start is skipped, and the alert log says so.

A layout with commands runs programs that somebody chose when it was saved, and a layout is a file that anyone
who can write to your home folder can change. So StallDeck lists each command, with its folder, and runs none
until you press `y`; it takes the `y` once the end of the list has been on the screen. Any other key opens
nothing of that layout. If the file changes between the question and your answer, you are asked to load it again.
This holds for `last` too, so `r` on the empty deck asks the same.

How each agent resumes:

| Agent | Command |
|---|---|
| Claude Code | `claude --resume <id>`; with no known id, `Alt+Shift+R` uses `claude --continue` |
| Codex | `codex resume <id>`; with no known id, `Alt+Shift+R` uses `codex resume --last` |
| Gemini CLI | `gemini --resume latest` |
| opencode, agy | `--continue` with `Alt+Shift+R`; they start afresh from a layout |

Gemini, opencode and agy can only continue the latest session, which with two such panes may be the other one's.

A session id is used only if it looks like one, so a layout file cannot pass other options to an agent.

## Several clients

You can attach from several terminals and windows at once. Each has its own focus, view and scroll position. A pane
has one size, that of the client that last typed in it or attached showing it. The others see
`size set by another client` in its title, and may see only part of it until you type there.

Inside a pane, `stalldeck` does not attach to the deck it is in. `stalldeck ls` and `stalldeck kill-server` work.

## The window

`stalldeck-app` attaches to the same daemon as the terminal program, or starts it. Closing the window leaves the panes
running. All the keys above work, and these are added:

| | |
|---|---|
| drag, double click, triple click | select text, a word, a line |
| `Ctrl+Shift+C` `Ctrl+Shift+V` | copy, paste |
| middle click | paste the selection |
| `Ctrl` `+`, `-`, `0` | larger, smaller, usual text |

A pane stands still while you select in it, and a wrapped line is copied as one.

The window uses the monospace font of your GNOME settings, else the one fontconfig gives. At the start it asks your
login shell for its `PATH`, so agents that only your `.bashrc` or `.zshrc` knows are found when you open it from the
application menu. It does not ring the bell.

Besides `--install` and `--uninstall` it takes `--socket`, `--home`, `--interval`, `--history`, `--no-notify`,
`--prefix`, `--theme` and `--osc52`. `stalldeck-app --snapshot deck.png --size 1280x800` writes a picture of the running deck and
opens no window.

## Configuration file

`$XDG_CONFIG_HOME/stalldeck/config.toml`, else `~/.config/stalldeck/config.toml`. It is read from there and nowhere
else: a file in a project's folder changes nothing. Every setting is optional.

```toml
theme = "ember"          # ember, mocha, nord, mono
preset = "grid"          # grid, main, columns, rows: how the grid places its panes
prefix = "ctrl-]"
history = 5000           # lines of scrollback per pane, 100 to 100000 (daemon)
osc52 = "off"            # off, ask, on: may a program set the clipboard

[notifications]
desktop = true           # (daemon)
bell = true              # the terminal's bell

[limits]
warn_at = [80, 95]       # percentages of a usage limit, at most four, rising; [] for none (daemon)

[chords]                 # act at once
new = "alt+n"
waiting = ["alt+j", "f2"]
close = false            # no chord; the key after the prefix still closes

[commands]               # typed after the prefix
detach = ["q", "d"]
```

A flag or a variable beats the file. The settings marked "daemon" count when the daemon starts: after a change, end
it with `stalldeck kill-server`. If something in the file is wrong, nothing of it applies, and StallDeck starts with
the defaults and says which line is wrong: before the screen, in the alert log, and with `stalldeck config`.

`stalldeck config` writes out everything that applies, with the flags you give it (`stalldeck --theme nord config`),
as a file that says just that. It ends with status 1 if the file is wrong.

### Changing keys

The names are `new`, `next`, `previous`, `move-up`, `move-down`, `pane1` to `pane9`, `waiting`, `close`, `restart`, `resume`, `grid`,
`zoom`, `sidebar`, `layout`, `mark`, `marked`, `scroll`, `search`, `copy`, `rename`, `save`, `costs`, `log`,
`inspect`, `leftovers`, `help` and `detach`, in both tables. A value is a key, a list of keys, or `false`; it replaces the usual keys of that name. A
key you give to one name is taken from whatever had it by default; giving one key to two names is an error. So is a
file that takes the last key of `detach` this way: `detach = false` says that no key is meant to leave.

A key is a character (`n`, `R`, `?`) or `up`, `down`, `left`, `right`, `enter`, `tab`, `backtab`, `space`, `pageup`,
`pagedown`, `home`, `end`, `insert`, `delete`, `backspace`, `f1` to `f12`, with `alt+`, `ctrl+` and `shift+` before
it (`alt+shift+r` is `alt+R`). A chord needs `alt` or `ctrl`, or is a function key: anything else is typed to the
pane. `alt+y` cannot be one: it answers a [program that asks for the clipboard](#copying-from-a-program). After the
prefix a chord is typed to the pane, and so is the prefix: a key in `[commands]` can be neither, and a `--prefix` that
is a key of the file is refused. The terminal, or the desktop, may keep some keys for itself: `stalldeck-app` keeps
`ctrl+shift+c`, `ctrl+shift+v`, `ctrl++`, `ctrl+=`, `ctrl+-` and `ctrl+0` for copying, pasting and the size of the
text, but for those that the file gives to something.

The footer and the help show the keys as you have them. The keys inside dialogs, scroll mode, search and copy mode
are fixed.

## Flags

| Flag | |
|---|---|
| `-l`, `--layout <name>` | open a saved layout |
| `--last` | open the panes that were open last |
| `--resume` | with `-l` or `--last`, continue each agent's session |
| `--prefix <key>` | the prefix key; default `ctrl-]` |
| `--theme <name>` | `ember` (default), `mocha`, `nord` or `mono` |
| `--color <depth>` | `truecolor`, `256` or `16`; detected if left out |
| `--no-bell` | no terminal bell |
| `--osc52 <mode>` | `off` (default), `ask` or `on`: may a program set the [clipboard](#copying-from-a-program) |
| `--summary` | print what each session cost when you leave |
| `--socket <path>` | the socket of the daemon to use |
| `--interval <ms>` | how often the figures are read; default 1000, at least 200 (daemon) |
| `--history <n>` | lines of scrollback per pane; default 5000, from 100 to 100000 (daemon) |
| `--home <dir>` | read the agents' files from another home folder (daemon) |
| `--no-notify` | no desktop notifications (daemon) |

The flags marked "daemon" count when the daemon starts. If one is already running with other values, StallDeck tells
you that yours are ignored. A full history of 5000 lines at 200 columns takes about 24 MB per pane.

`--theme` and `--color` change how the deck itself is drawn, not the colours of the programs in it.

| Command | |
|---|---|
| `stalldeck attach` | attach to the running daemon, and never start one |
| `stalldeck ls` | list the panes: number, kind, name, folder, state, pid, size, lines of history |
| `stalldeck config` | say where the [configuration file](#configuration-file) is and what applies |
| `stalldeck kill-server` | end the daemon and its panes; asks first if programs are running, unless you add `--yes` |

## Environment

| Variable | |
|---|---|
| `STALLDECK_SOCKET` | same as `--socket` |
| `STALLDECK_THEME` | same as `--theme` |
| `STALLDECK_CLAUDE_TAP`, `STALLDECK_AGY_TAP` | `auto`, `always` or `never`, see [Limits](#limits) (daemon) |
| `STALLDECK_LIMITS_DIR` | another folder for the limit figures of Claude and agy (daemon) |
| `NO_COLOR` | if set and not empty, the terminal program uses the `mono` theme |
| `CLAUDE_CONFIG_DIR`, `CODEX_HOME` | where those agents keep their files (daemon) |
| `SHELL` | the program of a `shell` pane (daemon) |

The ones marked "daemon" are read from the environment the daemon was started with.

A new pane gets the daemon's environment, with these taken from the terminal that opened it: `PATH`, `VIRTUAL_ENV`,
`SSH_AUTH_SOCK`, `DISPLAY`, `WAYLAND_DISPLAY`, `DBUS_SESSION_BUS_ADDRESS`, `LANG` and `LC_*`. So a virtual environment
that is active where you run `stalldeck` is active in the panes you open from there. StallDeck itself sets `TERM`,
`COLORTERM` and `STALLDECK_PANE_OF`, which tells a `stalldeck` that it runs in a pane.

## Files

| What | Where |
|---|---|
| your settings, which StallDeck never writes | `config.toml` beside the `layouts` folder below |
| layouts | `$XDG_CONFIG_HOME/stalldeck/layouts`, else `~/.config/stalldeck/layouts` |
| `daemon.log`, `panes.json` | `$XDG_STATE_HOME/stalldeck`, else `~/.local/state/stalldeck` |
| socket, lock files, limit figures of Claude and agy | `$XDG_RUNTIME_DIR/stalldeck`, else `/run/user/<uid>/stalldeck`, else `/tmp/stalldeck-<uid>` |

`daemon.log` holds no pane content. `panes.json` lists the pid and command of each running program, so that the next
daemon can find those a crash left behind. With `--socket`, the lock files are beside the socket.

`stalldeck-app --install` writes a `.desktop` file and an icon below `$XDG_DATA_HOME`, else `~/.local/share`.

## Security

The daemon listens on a Unix socket (mode `0600`) in a folder only you can enter (`0700`), and refuses connections
from other users. It has no network port.

Every program that runs as you can connect to it, and that includes the agents in the panes. Such a program can read
the other panes, type into them, open new ones and end them all. If you need to keep an agent away from the others,
run it in a sandbox that cannot reach the socket.

## Updating

A running daemon stays the old program after you install a new version. When your agents are at a point where they can
stop:

```sh
stalldeck kill-server
git pull
cargo install --locked --path .
cargo install --locked --path gui      # if you use the window
stalldeck --last --resume
```

If you updated first and the versions no longer understand each other, the new `stalldeck` is refused and the message
names the daemon's process id. End it with `kill <pid>`, which also ends its panes, then use `--last --resume`.

## Troubleshooting

**An agent is "not found".** It is not on the `PATH` of the terminal you started `stalldeck` from. Check with
`command -v claude`. The window asks your login shell instead, so check there too.

**A pane shows no context or cost.** The figures appear after the agent's first answer. If they never do, check that
the agent keeps its files where StallDeck looks: `CLAUDE_CONFIG_DIR` and `CODEX_HOME` must be set for the daemon too.
opencode and agy never have figures.

**Codex or Gemini waits for me and nothing turns amber.** They do not record it. See the
[table in the README](../README.md#what-works-with-which-agent).

**A row says `no data` and you expected a figure.** See the table under [Limits](#limits) for what each agent has to
do first: Codex has to have answered a turn in the last 8 days, Gemini's footer has to show its `quota`. After an
upgrade, the daemon that was already running is still the old one and reads less; `stalldeck kill-server` ends it,
with its panes.

**Claude's limits are missing.** They arrive after the first answer of a session, and only on accounts that have such
limits. Look in the alert log (`Ctrl-]` `!`) for a note that the tap was skipped, which means that you have a status
line of your own.

**No desktop notifications.** They go through D-Bus, so they need a notification service, and a daemon that was
started inside your desktop session and without `--no-notify`. StallDeck says if your flag was ignored.

**`Alt` keys do something else.** Your terminal or desktop takes them first; many terminals use `Alt+1` to `Alt+9` for
their tabs. Change that in its settings, or use the prefix.

**`Esc` followed by a letter runs a command.** A terminal sends `Alt+J` as `Esc` and `j`, so over a slow connection
the two look the same. In tmux, `set -sg escape-time 10` helps.

**`Shift+Enter` sends the message.** Your terminal sends a plain `Enter` for it, which nothing behind it can tell
apart: GNOME's terminals (Ptyxis, GNOME Terminal and other VTE ones) do, whatever a program asks of them. Use
`Alt+Enter` or `Ctrl+J`, which every agent takes for a new line, or `stalldeck-app`.

**What I copy is not on my clipboard.** GNOME's terminals ignore the way a program in a terminal asks for that
(`OSC 52`): install `wl-clipboard`. Over SSH, only `OSC 52` can reach your machine, so your terminal has to take it
(`tmux` wants `set-clipboard on`). Holding `Shift` while you drag always selects the terminal's own way.

**"daemon gone — r reconnect · q quit".** The daemon ended, or the connection to it broke. `r` connects again, and
starts a daemon if there is none. If the panes are gone, `stalldeck --last --resume` opens them again.

**"a daemon is running but its socket is gone".** Something deleted the socket, so nothing can reach the daemon. The
message gives the command that finds its process. End it with `kill`, which ends its panes too.

**"this is a pane of the running deck".** You ran `stalldeck` inside one of its panes. Use `Alt+N` for a new pane, or
`--socket` for a second deck.

**"a daemon is running with N panes".** `--last` and `-l` need an empty deck. Attach with `stalldeck`, or run
`stalldeck kill-server` first.

**The window does not open.** It needs Wayland and the `fc-match` command from fontconfig. Start `stalldeck-app` from
a terminal to see its message. On X11, use `stalldeck`.

**The daemon does not start.** Look at `daemon.log` in `~/.local/state/stalldeck`.

When you report a bug, please include your terminal, the version from `stalldeck --version`, and which agent was in
the pane.
