# Architecture

stalldeck is one Rust binary on top of a small library crate. A **daemon** owns the panes:
every program (Claude Code, Gemini CLI, Codex CLI, agy, opencode or a shell) runs on a pseudo-terminal of its
own, and the daemon emulates its screen. A **client** is what you see: it attaches over a local
socket, draws the panes next to a card with live numbers and sends what you type. Closing the
client leaves the daemon and the programs as they are.

```
 terminal A ── stalldeck (client) ──┐                        ┌── PTY ⇄ claude
 terminal B ── stalldeck (client) ──┼── Unix socket ── stalldeck __daemon ── PTY ⇄ gemini
                                    │                        │  stats thread (stalltop)
                     (detached:     │                        └── PTY ⇄ shell
                      nothing here) ┘
```

The design and the reasons behind it are in
[the v3 design](superpowers/specs/2026-12-11-stalldeck-v3-design.md); "spec §" below means a
section of it. This file says what the code does.

## Processes

| Process | Started by | What it is |
|---|---|---|
| `stalldeck` | the user | a client. Starts a daemon when there is none, then attaches |
| `stalldeck attach` | the user | a client that starts nothing |
| `stalldeck ls`, `kill-server` | the user | clients without a deck (`ctl.rs`): they ask one thing and leave. They start nothing |
| `stalldeck __daemon` | a client | the daemon. It has no terminal; stdin, stdout and stderr are on the null device, and it writes `daemon.log` in the state directory |
| `stalldeck __statusline` | Claude Code | the limits tap (see [Limits](#limits)) |

The daemon holds everything that has to outlive a terminal: the panes, the stats thread, the
limits collector, the ledger, the alert log, the context levels and the files it keeps. A client
holds what belongs to one terminal: theme, colour depth, prefix, focus, grid, zoom, sidebar,
mode, dialogs, the flash line and a copy of what the daemon last sent. The start-up options of
the daemon (`--home`, `--interval`, `--history`, `--no-notify`) come on its own command line
from the client that starts it; a later client only compares them with the daemon's `Options`
message and says which of its own were ignored. `--socket` goes on that command line too, but
it is not compared: it chooses which daemon is meant.

## Modules

| File | Job |
|---|---|
| `platform/` | the only code that names an operating system (see [Platforms](#platforms)) |
| `model.rs` | stalldeck's own `Agent`, `Status`, session fields, pane metadata and formatting helpers, so that the deck names no stalltop type |
| `runtime.rs` | where the socket is, the two lock files, and how a client reaches or starts a daemon |
| `transport.rs` | the local endpoint: listen, accept, connect, who is on the other end, interrupt |
| `proto/` | the messages: framing (`frame`), the first exchange (`handshake`), the rest, and the conversion to and from the model's types (`convert`) |
| `hub.rs` | the daemon's state: panes, the last poll, ledger, alert log, context warnings, limit readings, layouts, what has to be written |
| `daemon/` | the threads around the `Hub`: accept, one reader and one sender per client, the reaper, the keeper, the queues, requests, the audience (`audience`: who is attached, the whole states as last sent, the view the next client starts from, the hold on `last` during a load), the process (`process`) and its log |
| `claims.rs` | which client's size a pane has |
| `client/` | `link` (two threads and a socket), `remote` (the client's copy of the daemon), `attach` |
| `ctl.rs` | `ls` and `kill-server` |
| `kept.rs` | `panes.json` and `last`, for the case that the daemon dies |
| `pty.rs` | `Kind` and `Pane`: a program on a PTY, its emulator, reader and writer threads, resize |
| `program.rs` | a pane's program from start to reaped: hang up, kill after 2 s, exit code |
| `screen.rs` | an emulator as its reader and everybody else share it, with what is published beside it |
| `wake.rs` | how a thread waits for something to change |
| `emu.rs` | `Emulator`: the only module that uses `alacritty_terminal`; parses output, answers queries, builds `Frame`s |
| `frame.rs` | a screen as rows of styled runs |
| `keys.rs` | a key → the bytes a terminal sends; paste wrapping |
| `link.rs` | which session belongs to which pane |
| `context.rs` | context windows, the fraction in use, the warning level with its hysteresis |
| `stats.rs` | the polling thread around stalltop (`StatsSource`), or nothing where there is no process data |
| `layout.rs` | saved layouts: format, names, atomic save, load |
| `limits/` | the dock's data: `snapshot` (a reading and `merge`), `tap`, `launch`, `codex`, `banner`, `collect` |
| `app.rs` | `Deck`, the client's state machine: modes, keys, dialogs, requests, keys held while the panes change |
| `ui/` | drawing: `mod` (layout, header, footer), `sidebar`, `pane`, `overlay`, `limits`, `theme` |
| `front.rs` | what the terminal and the window share: how a client reaches its daemon, starts it and says why it cannot; the mouse |
| `main.rs` | flags, signals, terminal setup, the client's event loop, the panic hook |
| `palette.rs`, `usage/` | for later phases: a ranking of commands and a reader of token usage; nothing calls them yet |

`gui/` is a crate of its own in the same workspace, `stalldeck-app`: the same `Deck` and `ui/`, drawn in a Wayland
window. ratatui draws into a buffer, `screen.rs` compares it with the cells on the screen and paints those that
changed. `cargo build` in the root folder leaves it out; `--workspace` takes it in.

| File | Job |
|---|---|
| `window.rs` | the window and its events: keys, mouse, size, scale, when to draw next |
| `screen.rs`, `boxes.rs`, `colour.rs` | cells to pixels; lines, blocks and braille drawn by code; the colours |
| `fonts.rs` | which fonts (`fc-match`), their metrics, the glyphs already drawn |
| `keys.rs`, `select.rs`, `clipboard.rs` | winit's keys as the deck's, the selection, copy and paste |
| `path.rs` | the `PATH` of the user's shell |
| `notice.rs` | why the window is not connected |
| `snapshot.rs`, `install.rs` | `--snapshot`; `--install` and `--uninstall` |

## Threads and shared state

In the daemon:

| Thread | Does | Waits on |
|---|---|---|
| main | starts the daemon, carries out its end | the end |
| `accept` | takes connections and checks whose they are | `accept` |
| `client-N`, one per connection | the handshake, then carries out what the client sends | a read |
| `client-N-out`, one per client | writes the client's queue, then the pictures of the panes it shows | its outbox, or the time a pane may be looked at again |
| `reaper` | ends connections that were silent too long or have too much waiting; ends a daemon nobody came to | the next deadline |
| `keeper` | takes the polls, scans the screens, works out the limits, notices a title or an exit; at most one round each 100 ms | the panes, or the next scan |
| `stats` | polls the transcripts, links panes to sessions, raises alerts | its interval |
| `signals` | ends the daemon on `SIGTERM` and `SIGINT` | the signals |
| `log` | writes `daemon.log` | a channel |
| `files`, `endings` | only while there is something to write, or a program to end | the disk; the next time to look |
| `stats-end` | only at the end: waits for the stats thread, so that the wait has a limit | the stats thread |
| `pane-N`, `pane-N-read`, `pane-N-input`, per pane | parse the output; read the PTY; write to the PTY | a channel; the PTY; a channel |

In a client:

| Thread | Does |
|---|---|
| main | `Deck`, the terminal, input, drawing |
| `attach` | only while the client connects, also on `r`: reaches or starts the daemon and does the handshake, so that a daemon that hangs can be left alone |
| `link-in` | reads and decodes messages into an inbox of 16, raises `dirty` |
| `link-out` | writes what is queued; the queue has no limit |
| `daemon-end` | only if this client started the daemon: reaps it if it ends first |

**Hub locking.** The daemon's threads share the `Hub` and, beside it, the `Audience`
(`daemon/audience.rs`), each behind a `Mutex`. The order is the `Hub`, then the `Audience`
(the two are taken together, by `Shared::with_hub` only), then a client's view, then a pane's
emulator, then the short locks (what a screen publishes, a pane's sizes and watchers, an
outbox, the reaper's).

1. Every lock of the `Hub` goes through one helper that recovers a poisoned one. A panic while
   serving a client ends that connection only.
2. A pane's reader thread never takes the `Hub`.
3. Nothing slow runs under it. A pane starts in three steps, of which only the first and the
   last need the `Hub`: `Hub::prepare` (or `prepare_restart`, `prepare_saved`), `Launch::spawn`,
   `Hub::insert`. A pane that goes is handed out, for its drop to end the program, and so is
   what has to be written to disk.
4. Whoever changes the `Hub` queues the messages for all clients before it lets the lock go
   (`Shared::with_hub`), so that two threads cannot deliver the older picture last.
5. Nobody who holds the `Hub` waits for a client's view or an emulator: a flooding program has
   its emulator taken nearly all the time. What is needed of a screen without a wait (modes,
   title, history size) is published beside it (`screen.rs`).

## The protocol

A message is `u32` big-endian length followed by its `postcard` encoding. Until `Welcome` has
gone out a length over 64 KiB closes the connection; after it, over 16 MiB. A body is read in
pieces, never allocated whole up front.

The client sends `Hello { proto, minor, client, term }`; the daemon answers `Welcome { proto,
minor, daemon, pid }`, `Refused { reason }` (another major; the reason names both versions and
the daemon's pid) or `Leaving` (it is on its way out: start again).

**Frozen.** `Hello`, the answer (`Welcome | Refused | Leaving`) and `TermCaps` never change, in
any major: the daemon reads `proto` and `minor` on their own and answers `Refused` before it
decodes the rest, so a client of another version gets a message and not a closed connection.
postcard writes no field names, so within a major no field is added to, removed from or moved
in any message; what is new is a new variant at the **end** of an enum, sent only to a peer
whose minor has it. Paths and other strings of the system travel as lossy UTF-8.

| Client → daemon | |
|---|---|
| `View { panes: [(id, rows, cols)], ui }` | what this client shows and at which size; `ui` is focus, grid and sidebar |
| `Scroll { pane, by }` | a step up or down in this client's view of the pane |
| `Key`, `Paste` | input, encoded by the daemon with the pane's modes; the client's view goes back to the live screen |
| `Broadcast` | for phase 7; the daemon ignores it |
| `Resync { pane }` | send the next frame whole |
| `Req { id, request }` | new pane, close, restart, rename, save layout, load layout, kill-server, leftovers, end leftovers |
| `Detach` | goodbye |

| Daemon → client | |
|---|---|
| `Options`, `Attached` | once, after `Welcome`: the start-up options; the view to start from, the alert log, whether there is process data, where layouts go |
| `Panes`, `Stats`, `Limits`, `Bell` | whole state: a newer one replaces an unsent one |
| `Frame` | the rows of a pane that changed, its cursor, size, history, this client's offset, and whether another client set its size |
| `Alert`, `Reply` | queued in order; a client with more than 1,000 messages or 8 MiB waiting is disconnected |
| `Clipboard` | for phase 3; nothing sends it yet |
| `Bye { reason }` | the daemon is going away |

**Frames.** For each client and each pane it shows, the daemon keeps a hash of every row it
sent. When the pane changes, that client's sender builds the screen at that client's offset and
sends the rows whose hash differs, at most 60 times a second per pane. A client that reads
slowly skips frames; it never piles them up. A client that cannot use a frame (a `seq` out of
line, another size than the picture it has, a row that does not fit) keeps its picture and sends
`Resync`. A whole frame too large for the wire is tried again after a second.

The scroll offset of a client is kept by the daemon alone: the wire carries a step, because a
number worked out by the client would be about an older screen when it arrived. While output
comes, the daemon adds the rows pushed into the history to an offset that is not zero, so the
view stays on its text.

**Several clients.** Each has its own focus, mode and offsets. A pane has one size: that of the
client that last typed in it or attached showing it (`claims.rs`). Drawing a pane takes the size
from nobody. A client that leaves hands the size to the one, of those showing the pane, that had
it last or else came to show it last. The others draw the frame clipped or padded and their
border says `size set by another client`. A program that has exited gets no input, so the client
sends a jump to its last screen instead, and that claims the size.

## Lifecycle

### Autostart

The order is fixed so that no client can remove a live socket (`runtime.rs`). Two files lie
beside the socket, only ever locked, never read or written: `daemon.lock`, held by a client
while it starts a daemon, and `daemon.pid`, held by the daemon as long as it lives. For a
socket named other than `sock` they are `<name>.lock` and `<name>.pid`.

1. The client prepares the directory (its own runtime directory must be private; a directory
   named with `--socket` must be one where no other user can put a socket) and connects. "No
   such file" and "refused" mean there is no daemon yet; anything else is an error.
2. It takes `daemon.lock`, waiting at most 5 s.
3. It connects again, since another starter may have won. If `daemon.pid` is held but nothing
   listens, a daemon that is leaving gets 5 s to be gone; if the lock is still held the client
   stops with `a daemon is running but its socket is gone` and starts nothing.
4. It runs itself as `__daemon` with `setsid`, leaving it none of its own open files, and tries to
   connect every 25 ms, for at most 3 s.

The daemon takes `daemon.pid` (waiting up to 5 s for a leaving one), and only then removes a
left-over socket, and only if nothing answers there; then it listens. **A client removes
nothing.** The socket is born `0600`; the peer's user id is checked before anything is read or
sent, and another user is refused. Every program of the same user can connect: the endpoint
authenticates a user, not a process (spec §4.2). That includes the programs in the panes.

### Exit policy, detach, kill-server

- The daemon exits when it has no pane and no client, once a first client has attached or 10 s
  have passed since it started. A pane whose program has exited still counts.
- `Ctrl-] q` or `d`, or the client's terminal going away, ends the client only.
- `kill-server`, `SIGTERM` and `SIGINT` take one path: `Bye` to every client, `last` saved,
  every pane's program hung up, the stats thread stopped, the threads joined, the programs
  waited for (those still there 2 s after the hang-up are killed), `panes.json` written again,
  the writes waited for. Nothing is waited for without a limit. `SIGHUP` is ignored.

### Ending a pane's program

What is ended is the pane's program and its **process group** (`platform::ProcessTree`): closing
a running pane sends `SIGHUP` to the group and, from the `endings` thread, `SIGKILL` 2 s later if
something of it is left; dropping a `Pane` kills at once. Once the program has been reaped its
group gets no signal any more, since the system may have given the number to somebody else.

What has left the group is not followed: a job that an interactive shell put in a group of its
own, a `nohup`'d or `disown`ed one, a `setsid`, a server that went into the background. It gets
whatever the shell passes on when it is hung up, and lives on otherwise, as when a terminal is
closed. Nothing lists it, also when it was the daemon that died.

**The terminal closes with the pane**, once its program has been reaped, whoever else has it open: what
such a job prints after that fails. Until then the output is read, so a program that prints while it cleans
up does not wait. A read and a write that wait on a PTY are not woken by its other end being closed here, so
`platform::let_go_of_pty` wakes them; without it the pane's threads, its descriptors and its emulator would
stay in the daemon as long as the job.

### A daemon that dies

Its PTY masters close and the programs get `SIGHUP`. While it runs, the daemon keeps on disk
(`kept.rs`) the `last` layout, rewritten when the panes change, and `panes.json`: the pid, start
time and command (cut to 200 characters) of each program, with those still ending. The next
daemon reads it and lists, in the alert log, the programs that still run with the same start
time: they ignore hang-ups. `Ctrl-] K` shows them with what they run now; `y` ends the listed
ones at once, and with each one its group when it leads it, as in its pane. The start time is
checked again right before the signal, so a recycled pid is refused. Nothing is killed
unasked.

Only the pane's own program is recorded. Once that one is gone, what it started is not listed,
even if it still runs. When it goes between the list and `y`, the rest of its group is neither
ended nor listed.

### Private state and environment

The state directory is created `0700`, and one of the user's own that others could enter is closed
to them when a daemon starts (`platform::close_own_dir`). Where it cannot be used, a symlink or
another user's, there is no `daemon.log`, and an alert says why. `daemon.log`, `panes.json`,
`last`, layouts and the tap's files are written `0600` through `platform::write_private` or `create_private_file`
(no symlink following, temporary file, rename). `daemon.log` records ids, kinds, error kinds and
times, never a pane's bytes; the panic hook logs the thread and the place in the source, not the
message, which can hold pane text.

A pane inherits the daemon's environment, which is that of the client that started it. With
every request that starts a program the client sends a short list of variables (`PATH`,
`VIRTUAL_ENV`, `SSH_AUTH_SOCK`, `DISPLAY`, `WAYLAND_DISPLAY`, `DBUS_SESSION_BUS_ADDRESS`,
`LANG`, `LC_*`); the daemon filters it again and applies it to those panes only. The request
for a new pane also carries the folder chosen for it; a restart takes the pane's own folder,
and a layout the saved ones. A variable of the list that the client did not send is unset. The
program is looked up on the pane's `PATH`; `$SHELL` is the daemon's. `TERM=xterm-256color` and
`COLORTERM=truecolor` are set for every pane, whatever the client's terminal can show: `--color`
changes what the client draws of the deck, not what runs in the panes. `STALLDECK_PANE_OF` is the daemon's
socket as an absolute path: a deck started in a pane of the daemon it would attach to is refused
(`Place::is_around`), since it would be drawn in one of the panes it draws, and give them all the size left
inside that one. `ls`, `kill-server` and a deck with another daemon work there. Desktop notifications are
sent by the daemon; the bell is rung by each client.

## A pane

**Start.** `Launch::spawn` opens a PTY at the size the client asked for, starts the program in
the chosen folder and closes the parent's copy of the slave (without that the pane would never
see the program exit).

**Output.** Two threads. `pane-N-read` only reads, in chunks of 16 KiB, into a channel of 8, so
a flood is held back by the kernel. `pane-N` parses them into the emulator, publishes modes,
title and history size, and tells the watchers. A synchronized update (`CSI ?2026h` … `l`) is
held until it ends or 150 ms pass; the parser waits on the channel with that deadline, so a
program that opens an update and goes quiet still reaches the screen. A read of nothing or an
error (Linux reports `EIO` once the program is gone) ends the pane: the thread waits up to 1 s
for the exit code, so that a daemon with no client still has it, and marks the pane exited (a
program that closed its terminal and goes on is waited for after that). An exited pane stays,
with its code, until it is closed or restarted. `--history` sets the
scrollback of every pane (5000 lines by default).

**Terminal queries.** The emulator answers the cursor position, status, device attributes, the
size in cells and pixels and the colour queries (fixed colours), through the writer's queue, so
that they stay in order with what was typed; past 64 KiB of replies that the program has not read
it gets no more until it reads. The window title is kept, control characters
removed and cut to 256 characters.

**Input.** The writer thread exists because a PTY holds only a few kilobytes of input: past
that, `write(2)` waits until the program reads. A write on a thread that serves a client would
stop that client, and a reply from the parser thread would stop the pane's output from being
drained. A writer that waits on a program that died stays parked until the pane is closed; it
holds no lock and uses no CPU.

**Resize.** A client's `View` can change a pane's size (see Several clients). The resize, of the
PTY and of the emulated screen together under the emulator's lock, is done by the thread of the
client that asked, after the `Hub`'s lock is let go. The normal screen is re-wrapped; the
alternate screen is redrawn by its program on `SIGWINCH`.

**Restart.** `r` and `R` act only on a pane whose program has exited. The new pane takes the
slot, kind, folder and name of the old one under a new id; with `R` the arguments come from
`Kind::resume_args`: `claude --resume <id>` (`--continue` without an id), `codex resume <id>`
(`--last`), `gemini --resume latest`, `agy --continue`, `opencode --continue`, nothing for a shell. A restart is refused while the same
session is open in another pane, and when the folder is gone.

**Name.** What the user typed with `,` (or `=name` in a spec), trimmed and cut to 24
characters; without one the project is shown.

## Layouts

A `Layout` is `{ version: 1, panes: [{ kind, cwd, name, session }], focus, grid, sidebar }`, in
`$XDG_CONFIG_HOME/stalldeck/layouts`, else `~/.config/stalldeck/layouts`. A name is 1 to 64 of
`A-Z a-z 0-9 . _ -`, not starting with a dot and without `..`, so it cannot leave the folder; `last`, in any case of the letters, can be loaded but not saved by a client. A
save writes a temporary file and renames it, so a crash leaves the old file or the new one.

The daemon saves and loads them. Focus, grid and sidebar are a client's, so each client reports
them in its `View`; a layout saved with `w` takes those of the client that asks. `last` is
written by the daemon whenever the panes change and when it ends, with the last view reported.
It is written only while there is at least one pane, so closing them all leaves it as it was.

`-l` and `--last` become one `LoadLayout` request. It is refused while there are panes, or while
another client is loading. Each pane that opens starts afresh, or on its session with
`--resume`; one whose session is open elsewhere starts fresh with an alert. One that cannot open
(unknown kind, folder gone, program that will not start) is an alert `layout <name>`, and the
others open. `last` is held back while a load is under way, and stays as it was if the daemon
ends in the middle of it. **A load that goes through with a pane skipped writes `last` without
that pane**, its session id included.

## Linking panes to sessions

`link::assign(panes, sessions, procs)` returns `pane id → index into the sessions`. A session
goes to at most one pane. Shells never match.

1. **Exact.** The session's pid is the pane's pid or one of its descendants. If several sessions
   qualify, the newest start wins.
2. **Fallback**, for a pane that found nothing: same agent, same folder, started no earlier than
   two seconds before the pane was created, not dead, and not owned by the process tree of
   another pane. The newest start wins.

The second rule keeps two panes in one project apart.

## What the stats thread does each second

`collect` (stalltop) → `assign` → the `Alerter`, fed only with the sessions linked to a pane →
the limits `Collector` (on the same thread, a panic in it caught) → one
`Update { snapshot, links, alerts, limits }`. The `Alerter` raises each alert once per change of
state (a session needs you, hit a usage limit, can resume), and its first poll only records
state. stalltop's `Notifier` sends the desktop notification from this thread; agents running
outside the deck never notify from here.

stalltop's alerts name a project, not a pane. `pane_for(alert, mine)` picks the pane among the
linked sessions of that project, preferring the one whose status matches the alert. Each alert
travels as `AlertMsg { pane, level, title, body }`: needs you is `Warn`, a limit `Bad`, can
resume `Info`.

The keeper hands each `Update` to `Hub::absorb`, which:

1. puts every alert in the log (the last 100 are kept, `LOG_CAP`), sends it to the clients and
   asks them to ring;
2. keeps the `Update`;
3. checks every linked pane's context (below);
4. stores each linked pane's session id (for a later resume) and writes the session into the
   ledger.

Alerts raised while nobody is attached are in the log the next client is sent in `Attached`.
`unread` counts, per client, the alerts that reached it.

**Context warnings.** `context::fraction(kind, session)` is `context_tokens` over
`effective_window(kind, model, context_tokens)`: the window the model name implies, or 1M once
the context holds more than that. `context::level(prev, frac)` is pure: 2 from 95 %, 1 from
85 %, 0 below; a level holds while the fraction stays at 75 % or more, so a context that wobbles
around a threshold warns once. The `Hub` keeps the level of every session; a higher one raises
an alert titled `{n} {kind} · {name}` with `context about 92% — consider /compact` and a bell. A
drop under 75 % (a `/compact`) re-arms both.

**The ledger.** `Hub` maps `Session::key()` to kind, project, name, model, cost, tokens, first
and last seen. An entry is replaced on every poll, never added to, since a session's numbers
already count everything it did. Entries stay when their pane goes, which makes the header's
total the cost of the daemon's whole life. It travels in `Stats`. `--summary` prints it when a
client detaches, `kill-server` when the daemon ends.

**Why polling.** stalltop remembers how far it has read in each transcript, so a poll reads only
what was appended. inotify would add debouncing, replaced files and watch limits for no gain at
one-second granularity. The interval is `--interval` (200 ms or more).

## Drawing

Drawing is the client's, from its `Deck` and the copy of the daemon it keeps (`client::Remote`).

`ui::layout(area, deck)` returns `Frames`: the header row, the footer row, the sidebar (only
when the width is at least 84 columns and it is not hidden), the cards, and the rectangle of
every visible pane, and the header tabs. It is a pure function of the area and the deck, so
the mouse handler calls the same code to find what was clicked.

- **The header** is a bar on the `surface` tone: the brand, one tab per pane
  (` {n} {mark} {project} `, the project clipped to 12 characters), and on the right `▲ N`
  while some agents need you, then cost, tokens and the local time. The focused tab is a label
  in its agent's colour, a tab that needs you is amber and bold, the others are muted with a
  coloured mark. `tab_labels(tabs, width)` decides what fits: full labels, then without the
  project, then the number only, and after that tabs are hidden from the end behind a `+K`
  (the focused one never is). Every mark is one cell, so `layout` can run it with a
  placeholder mark and get the same widths `render` draws with; that is how a click finds its
  tab. With no pane the header says `0 panes`. While alerts are unread it shows `! N` in
  amber, before the rest of its right end; opening the log clears it.
- **The footer** lists the chords as chips, with no label; `ZOOM` in the focused agent's colour or
  `EXITED` in red (with the restart chords) comes first when that holds. A left click on one does it
  (`footer_key`), and so does one on the chip of the alert bar. After the prefix and while scrolling it starts with `PREFIX` in amber or `SCROLL`
  in green and lists the keys of that mode. Each hint carries a priority; `fit_hints` drops the
  lowest (the rightmost first) until the rest fit, keeping their order. An alert or error replaces
  the row for eight seconds as an amber
  bar, with a `Alt+J jump` chip while some pane waits and no dialog is open; in the prefix and scroll
  modes the keys win over the alert.
- **Cards** have a column of padding inside each side. An agent's card is seven rows (a border
  around five lines: status, project, doing now, context gauge, cost and sparkline; the model
  and the session's age sit in the top border), a shell's is four (running or exited with its
  code; project and window title or directory). While the full heights add up to more than
  the sidebar, every card is three rows (a border around one line: mark, project, context %).
  If some still do not fit, the last sidebar row says `+N more` and no card is drawn over it.
  The status line of an agent that needs you says for how long (`needs you · waiting 2m10s`),
  of a rate-limited one until when. The **doing now** line shows what a waiting agent asks
  for, in amber (losing its `permission:` label before it is cut); otherwise the text of the
  latest `Tool` event of the session (`last_tool` when there is none) after a glyph from
  `theme::tool_glyph`: `✎` edits, `$` shell, `◔` reads, `⌕` searches, `•` for every other
  name, which covers Gemini CLI and Codex; with no tool yet, `thinking…` while working and
  `idle since 3m` otherwise. Once the deck has warned about a context, its percentage is bold
  red with a `⚠` (`Info::context_alarm`: the deck's level, or what the fraction says before
  the first poll).
- **Panes** are one rectangle in the focused view, or `tile(area, n)` in the grid: columns
  are `ceil(sqrt(n))`, rows are `ceil(n / cols)`, and the last row holds the remainder
  (four panes make 2×2, three make 2+1, five make 3+2). `Deck::zoom` shows the focused pane
  alone while the grid stays on; as in the single view, the hidden panes keep their size
  until they are shown again.
- **The welcome screen** (no pane yet) lists the six kinds with a tick for the ones found on
  `PATH`, and the directory the deck started in.
- **A pane's cells** come from the picture the client keeps of the daemon's `Frame`s. A pane whose
  size another client set is clipped or padded, and its bottom border says so. `ui/pane.rs` copies each cell's text and style
  into the ratatui buffer; a wide character covers two columns, so later cells stay aligned,
  and one that would cross the pane's edge is drawn as a blank. Inverse and hidden become
  ratatui's `REVERSED` and `HIDDEN`, every kind of underline a plain one. It returns the
  cursor position for the focused pane.
- **The gauge** shows context used against the window: Claude 200k, Gemini 1M, Codex 272k,
  and 1M when the model name carries `[1m]` or `-1m`, or when the context is already larger
  than the window the name implies (`context::effective_window`: Claude Code writes the bare
  model id to its transcripts even for a 1M session). It fills in eighths of a cell
  (`▏`…`▉`), and every filled cell takes the colour of its place: green below 60 %, amber
  below 85 %, red above. The empty part is a faint line with a `┊` tick on each threshold.
  The percentage turns bold red at 85 %. A shell has no window and no gauge.
- **agy and opencode** have no `Agent`: none of their files is read, so they have no session,
  gauge, cost, limits or ledger row, and their card is a shell's. `PaneState::busy` says
  `working` until `pty::BUSY_FOR` after the last output (`Hub::quiet_due` wakes the keeper for
  the change), and `Hub::hear_rings` turns their bell into an alert, at most one per pane in ten
seconds.
- **Context size** is `Session::context_tokens`, a field added to stalltop for this: the
  input side (fresh input plus cache reads and writes) of the latest billed message. Total
  tokens cannot give this, because they keep growing after the context is compacted. For
  Codex, which writes cumulative counters, it comes from the difference between two
  snapshots.
- **The sparkline** is always as wide as its slot, aligned right, with a faint `▁` baseline
  for minutes without tokens; older minutes are the agent's colour dimmed, the current one
  bold.
- **Focus and alerts.** The focused pane and card carry their title as a coloured label and a
  border in the agent's colour; the others have a dim border and a muted title. A pane that
  needs you pulses its border amber and shows ` ▲ NEEDS YOU ` as a label on the right
  (` ◼ LIMITED ` in red when rate-limited); its card pulses with it. From 85 % of the context
  the bottom border carries ` ctx 92% ` on the left, as a label in the gauge's colour; the
  scrollback or exit note on the right wins when both do not fit.
- **Dialogs** fade everything under them but the footer (`dim_backdrop`): text turns faint,
  any background becomes `surface` and reverse video goes, so no coloured label stays a bright
  block behind the dialog. While a dialog is open the footer names it (`LOG`, `RENAME`,
  `NEW PANE`, ...) and lists its own keys without the prefix chip (`dialog_footer`), since the
  dialog takes every key. They then draw a rounded box with a
  padding of one cell and a one-cell shadow. The help lists its keys by section, with every
  key chip as wide as the widest, so the descriptions form one column; on a short screen its
  blank lines go first, then the keys of the scroll mode (the footer shows them while
  scrolling) and the mouse line. The costs dialog is a table with aligned columns (agent, name or project,
  model, tokens, cost) and a bold total; when it does not fit, the oldest rows give way to an
  `… N earlier` line.
- **The alert log** (`Mode::Log`) is a dialog at most 90×20: `HH:MM:SS ● title  body`, newest
  first, the dot in the level's colour and the selected row on `surface_hi`; it grows with the
  log and scrolls to keep the selection in view. With nothing logged it says `nothing yet`.
- **The inspector** (`Mode::Inspect`) is a dialog at most 100×30 titled with the pane's
  number, kind and name, in two columns when there are 70 cells for them: Session (id, model,
  start, last activity), Tokens (input, output, cache read, cache write 5m+1h, cost) and Recent
  (the last eight events) on the left; Tools (the eight most used, with `theme::hbar` bars
  scaled to the largest), Files (up to ten written files, relative to the session's directory)
  and Activity (`spark` of the sixty minutes with the peak) on the right. A pane without a
  session shows its pid and directory (and a shell its state and exit code). On a short
  screen the end of each column is cut.
- **An exited pane** says so in its bottom border, with the keys that deal with it:
  ` exited (code N) · r restart · R resume · x close ` (no `R` for a shell).

**Theme.** `ui::theme::Theme` holds every colour the deck draws with (ink, muted, faint,
surface, surface_hi, good, warn, bad, on_accent, brand, one accent per agent) and a `mono`
flag. `--theme` (or `$STALLDECK_THEME`) picks one of four palettes: ember, mocha, nord,
mono; `NO_COLOR` forces mono. crossterm also reads `NO_COLOR` and would then print every
colour change as an empty `ESC [ m`, which resets reverse video and bold as well, so `main`
switches that filter off: mono already chooses what to send. `main` works out the colour depth (`--color`, or
`detect_depth($COLORTERM, $TERM)`: truecolor, 256 or 16) and calls `theme::init` once,
before the terminal opens. `Theme::build` converts the palette right there: 24-bit colours
stay as they are, at 256 they become the nearest entry of the 6×6×6 cube or the grey ramp,
and at 16 every role gets a named colour, so the terminal's own palette decides. Drawing
code reads `theme::t()` and never thinks about depth. Without `init`, `t()` is ember in
24-bit colour whatever the environment says, which keeps the tests deterministic. In mono,
labels and key chips are reverse video and the gauge is drawn with `#`, `-` and `|`. The
content of the panes is never themed: `draw_frame` copies the program's own colours.

**When it redraws.** The client's loop takes what the link brought, then draws if something
came or 140 ms have passed (that tick moves the spinners and the pulse), tells the daemon what
it shows if that changed, rings the bell after the frame, and waits up to 25 ms for input. It
drains the events that are already queued, so a burst of keys or a paste draws once.

## Limits

The dock at the bottom of the sidebar (`ui/limits.rs`, placed by `ui/sidebar.rs`) draws a
`LimitsView`: for each agent kind that has a pane, the merged 5-hour, weekly and quota
readings. Everything is local and passive: no network, no credential file.

**Readings.** One figure is a `Reading { agent, window, used_pct, resets_at, source,
observed_at }`; `used_pct` is clamped to 0–100 and a non-finite value is rejected. Windows are
`FiveHour`, `Weekly` and `Quota` (a Codex or Gemini hit, which names no window). Sources:

| Source | Where it comes from | Runs on |
|---|---|---|
| `StatusLine` | Claude's status-line JSON, through the tap | stats thread |
| `Rollout` | the `rate_limits` of Codex's newest `token_count` event, `window_minutes` 300 = 5 h and 10080 = weekly (`limits/codex.rs`, only `cfg(stalltop)`) | stats thread |
| `Session` | a session stalltop reports as rate-limited (5-hour or session → `FiveHour`, weekly → `Weekly`, at 100 %) | stats thread |
| `Screen` | a limit message in a pane's text (`limits/banner.rs`; Claude's needs stalltop's parser) | keeper thread |

**The tap.** A Claude pane is started as `claude --settings <limits dir>/claude-settings.json …`
(`limits/launch.rs`, from `Launch::spawn`, outside the `Hub`'s lock, so new panes, restarts, resumes
and layouts are all tapped). That file's status line runs `stalldeck __statusline
<limits dir>`: `tap::run_statusline` reads at most 1 MiB of stdin, keeps the session id and the
two windows, writes `<limits dir>/claude/<session>.json` atomically with mode 0600 and prints
nothing, always exiting 0. One file per session, so an idle pane cannot overwrite a newer one;
files older than 24 h are swept, but nothing is read or deleted where the limits directory or its `claude` folder is
a link or open to others. `STALLDECK_CLAUDE_TAP` (`auto`, `always`, `never`; case does not matter, anything else
is `auto` with an alert), read from the daemon's environment, decides whether to tap; in `auto` a `statusLine` in Claude's root settings or the project's two files
(read as small regular files only; the Claude root's file is followed through a symlink, the project's never) leaves the pane untapped with one alert. A `--settings`
argument of the user's wins. Nor is a pane tapped when somebody else could have put the limits directory
there: the runtime directory it is in has to be private, one named with `STALLDECK_LIMITS_DIR` must be where no
other user can swap it. A status line set by an organization's managed settings outranks
the tap and cannot be seen from here.

**Where it runs.** `limits::Collector` runs on the stats thread right after `collect`, at the
same interval, and returns its readings in `Update.limits`; a panic in it is caught and costs
that update only. The screen scan runs on the keeper thread: `Hub::due_scans` picks the agent
panes whose output changed, at least a second after their last scan, the text is taken with
`try_lock` (a busy pane waits) and matched outside the `Hub`'s lock, and `Hub::end_scans`
keeps what was found (8 readings per agent kind). `Hub::limits_view` merges the last poll's
readings with those, with the daemon's clock, and the result goes to the clients as `Limits`.

**The merge rule** (`snapshot::merge`, pure, independent of arrival order), per agent and window:
1. A reading whose `resets_at` is not in the future, or lies further ahead than the window is
   long plus slack (5 h 10 min, 7 d 1 h), is dropped; so is one with no `resets_at` older than
   30 minutes.
2. Among reported readings (not `Screen`), the newest window wins (latest `resets_at`; those
   within 2 minutes are one window); inside it the higher `used_pct`, then source
   (`StatusLine`, `Rollout`, `Session`), then the newest `observed_at`.
3. **The no-reset rule:** a reading with no `resets_at` competes only when no other reported
   reading has one, and any reported reading, even without a reset, beats a screen reading
   that has one. A reported figure thus outranks a screen message by kind, whatever the screen
   says about the clock.
4. A `Screen` reading is used only when no reported one survives, or to raise the use of the
   chosen one when it is the same window (within 2 minutes): a hit on screen lifts the tap's
   95 % to 100 %.

A window with no surviving reading shows `–`, an agent with none `no data`. A reading older
than 5 minutes is drawn as stale. Estimates (`est.`) never appear in the dock.

**The dock's room.** Cards come first. The dock takes the rows under the last card in the
largest of three forms that fits (full, one line per agent, one line for all) and is hidden
with no free row, with `+N more`, with no sidebar or with no agent pane. It ignores the mouse.

**Unverified.**
- No real Claude, Codex or Gemini has been run against the tap, the Codex log reader or the
  screen matchers. The tap follows the documented status-line payload, the Codex reader a test
  fixture's shape and the screen matchers strings from transcripts and program bundles. What
  Claude does with an empty status line, whether workspace trust delays the status line, and
  whether Codex's snap directory (`~/snap/codex/current`) holds the log are all unchecked.
- macOS and Windows are untested for any of this; the Codex reader and Claude's screen parser
  exist only where stalltop is built.
- A message on screen with a clock time and no date (Codex's and Gemini's always, Claude's
  often) means that time's next occurrence, so reading the same old message again later gives
  a reset a whole number of days later. The `Hub` suppresses a screen reading whose reset is 1
  to 8 whole days (within 2 minutes) after one that pane already gave for the same agent and
  window; each pane remembers only its last 32 resets. A false hit is judged worse than a missed one, so a real new hit at the identical
  clock time on one of those days is missed.
- Codex's "less than 25% left" notice is not parsed.

## Keys, modes and the mouse

`Deck::on_key` is a state machine over `Mode`: `Normal`, `Prefix`, `Scroll`, `NewKind`,
`NewDir`, `Rename`, `SaveLayout`, `Costs`, `Log { sel }`, `Inspect`, `Help` and `Leftovers`.
`Rename` and `SaveLayout` edit a line: they take characters, Backspace and a paste, which loses
its line breaks, and `Ctrl-U`; neither has `Tab`, the arrows or `Ctrl-W`.
`Costs`, `Inspect` and `Help` close on any key. `!` opens `Log` with `sel` 0 (the newest) and sets `unread` to 0; an alert
that arrives while it is open moves `sel` down one, so the highlight stays on the same entry
(on the oldest, if that one fell off the full log); `↑` `↓`
(or `k` `j`) move, `Enter` focuses the pane whose id the entry carries if that pane is still
open (otherwise it flashes `that pane is closed`) and closes, `Esc` or `q` close. `i` opens
`Inspect` when there is a pane. In `Normal` every key goes to the focused pane, except
the prefix, which arms `Prefix`; the next key is a command (`on_command`). Pressing the
prefix twice sends the prefix byte itself.

A few commands also are one chord (`app::chord`), which in `Normal` and `Scroll` is handled before
the key is looked at: `Alt` with `n`, `↑`, `↓`, `w`, `z`, `j`, `r`, `⇧R`, `s`, `h`, `q` or a digit.
Every other key, Ctrl with Alt included, still reaches the program, and a dialog keeps them all.
After the prefix a chord is sent to the program, for the ones it uses itself.

`Alt+W` on a running program only asks (`Mode::Close`, for that pane's id): a terminal sends it as
`Esc` and `w`, which can be two keys typed at once, and a held key repeats. `y` closes, once the
question has been drawn; the chord again keeps asking; any other key, or a click, keeps the pane.
An `Alt+W` that was held while the panes changed is dropped. An exited pane closes at once, as
does `x` after the prefix.

A command that changes the panes (new, restart, load, close) is a request, and the answer takes
a moment. What is typed meanwhile is held, and goes to the panes as they are after it: a key
meant for the new pane never lands in the old one. After 2 s the footer says that it waits; if
the request fails, what was held is dropped with a message. A pane clicked before anything is
typed takes the focus and the typing. While the connection is lost only `r` and `q` do
anything.

`K` asks the daemon which programs a dead daemon left running and opens `Leftovers`; `y` ends
the ones listed on screen, any other key closes.

`Space` (or `a`) after the prefix calls `Deck::focus_waiting`: the candidates are the panes
whose session needs you (status rank 0) or is rate-limited (rank 1), ordered by rank, then by
how long they have waited, then by index. `next_waiting(cands, focus)` is a pure function:
from the focused candidate it moves to the next one, round again at the end; from anywhere
else to the first. With no candidate the footer says `nobody is waiting`. `Enter` toggles
`zoom` in the grid; `z` leaves the grid and the zoom together.

`NewDir { kind, input, cands, sel, recent }` is the new pane dialog. `Tab` calls the pure
`complete(input)`: it splits the input on its last `/` into a parent (`~` expanded to read it,
but kept in the input) and a prefix, reads the parent's folders (links to folders count,
files never; hidden ones only when the prefix starts with a dot), sorted, and returns the
whole path plus `/` for one match, the longest common prefix and the list for several, and
the input unchanged for none (which flashes `no folder matches`). With a list already there,
`Tab` steps `sel` through it and puts the chosen name in place of the last segment. `↑` and
`↓` fill `cands` with `Deck::recent_dirs()` instead (`recent` says which list it is): the
directories of the open panes and of every session in the last poll, each once, the most
recently active first (a pane counts from its session's last activity, or from its start),
existing ones only, at most eight; `↑` goes back in time. `Ctrl-U` clears the input and
`Ctrl-W` drops its last segment (`/a/b/c` → `/a/b/`); both are matched before the arm for
plain characters, which would take them as `u` and `w`. Any edit drops the list. The dialog
always has room for a heading (`matches · 3`, `recent · 4`, or `1–6 of 9` when they do not
fit) and six rows, so it keeps its size while it is used; before `Tab` or `↑`, those rows
preview the recent directories.

`Deck::new` reads `PATH` once and keeps `available: [bool; 4]`, one per `Kind::ALL`
(`on_path`: an existing file with an execute bit, in one of the directories); a shell is
always available. Picking a kind that is not there flashes `{kind} is not on PATH` instead of
asking for a directory.

The default prefix is `Ctrl-]` (byte `0x1d`). crossterm reports the bytes `0x1c`–`0x1f` as
`Ctrl+4` to `Ctrl+7`, which `Prefix::matches` knows. `--prefix` accepts `ctrl-b`, `C-a`,
`^a`.

`keys::encode` follows xterm: the modifier parameter is `1 + shift + 2·alt + 4·ctrl`, arrows
use `SS3` while the program has application cursor mode on, Alt prefixes `ESC`, and F1–F4 are
`SS3`. A paste turns newlines into `\r` and, when the program asked for bracketed paste,
wraps the text after removing any `ESC [ 2 0 1 ~` inside it, so pasted text cannot end the
paste early.

The mouse is the deck's: a click on a tab, a card or a pane focuses it, the wheel scrolls the pane
under the pointer by three lines. Mouse events are not forwarded to the programs, which is
why selecting text needs Shift.

## Leaving

A client leaves on `Ctrl-] q` or `d`, on a signal and when its terminal goes away, in this order: it switches
off bracketed paste and mouse capture and restores the terminal; prints the panics of its other threads; with
`--summary`, prints the ledger; sends `Detach`, behind what is still queued, and gives the daemon up to 1 s to
take it (`Link::detach`, which says whether it did); and prints `detached · N agents running`, where N counts
the panes whose program has not exited, shells included. That line comes last because it also says what is lost:
what was typed for a pane that is not there yet, or that the daemon did not take all it was sent. The panes and
the daemon stay. Without a daemon there is nobody to take leave of, and the last line is why it is gone.

If the connection is lost, the client does not quit: the footer shows `daemon gone — r reconnect
· q quit` with the reason. `r` connects again (and, for a client that may, starts a daemon, with the program
file the deck was started from: `Way.exe`, asked for once, since after an update the system names the old file).
Meanwhile the terminal is read: `q`, a signal and a hang-up end the deck, and all else that is typed is dropped,
so that none of it reaches a pane that nobody has seen yet. After a connection that ended without a goodbye
(`Deck::cut_off`) the deck says what became of the panes: on leaving, that they were hung up and that
`stalldeck --last --resume` opens them again, or that the daemon still runs, by whether it still listens
(`Way::what_became`); after an `r` that started a new daemon, that they are gone and how to have them back.

`ratatui::try_init` installs a panic hook that restores only raw mode and the alternate screen;
`main` adds one that first switches off bracketed paste and mouse capture. Signals are
registered once the client has attached and its first panes are open, right before the screen
is taken: until then there is no screen to restore, and they end the process at once. Raw mode hides Ctrl-C from the kernel, so `SIGTERM`, `SIGHUP` and `SIGINT`
come from `kill`, a closing terminal or a shutdown; `signal-hook` raises a flag and the loop
leaves by the normal way. A second signal ends the process at once, in case the loop is stuck on
a blocked terminal.

A terminal that goes away ends the client the same way. `SIGHUP` alone is not enough: once the
terminal hangs up, crossterm's event reader loops for ever on reads that return nothing. `main`
therefore opens `/dev/tty` once (`platform::TtyWatch`) and waits on it itself
(`platform::tty_state`, 25 ms): a hang-up ends the loop, and crossterm is never asked while
nothing is there. Leaving then writes with functions that do not panic on a terminal that is
gone.

Errors that need no screen (a bad `--prefix`, an unknown pane spec, no terminal, no daemon for
`attach`) are reported before the terminal is touched.

## Platforms

`src/platform/` is the only place that names a system: `mod.rs` declares the portable functions
and re-exports `unix.rs` (Linux and macOS, with `cfg(target_os = "macos")` inside where they
differ). A test in `platform/mod.rs` reads the sources and fails when `cfg(unix)`,
`cfg(windows)`, `cfg(target_os`, `libc::`, `signal_hook` or an OS-specific path appears anywhere
else. stalltop is an optional dependency for Unix only (the `stalltop` feature, `cfg(stalltop)`,
in the modules the same test lists); `--no-default-features` builds what a system without it
gets, with no process data: no tokens, cost, context or session status and no alerts.

**What has run:** Linux, both builds. Nothing has been compiled or run for macOS or Windows.
There is no `windows.rs` yet: the Windows column below is the design (phase 2W), and what the
table says about macOS is unverified. The table is copied from spec §4.6.1; its section
numbers are the spec's.

| Job | Linux | macOS | Windows |
|---|---|---|---|
| Directories: home, config, state, runtime | home `$HOME`; config `$XDG_CONFIG_HOME` else `~/.config`; state `$XDG_STATE_HOME` else `~/.local/state`, each plus `/stalldeck`; runtime: §4.2 | config and state the same, XDG style and not `~/Library` (call, Q21); runtime `<user cache dir>/stalldeck`, the directory `confstr(_CS_DARWIN_USER_CACHE_DIR)` gives, when it is absolute and the longest socket path fits in 103 bytes, else `/tmp/stalldeck-$UID` (call). Not `$TMPDIR`: files there "may be cleaned (removed) by the system if they are not accessed in 3 days", while the cache directory "will not be automatically cleaned" (confstr(3) **[docs]**), and a shell may override `TMPDIR` | home `%USERPROFILE%`; config `%APPDATA%\stalldeck`; state and runtime `%LOCALAPPDATA%\stalldeck` (call) |
| Socket path limit | `SOCKET_PATH_MAX` = 107 bytes (`sun_path` is 108 with its NUL) | 103 (104) | none |
| Private directory check | `lstat`: a directory, not a symlink, owner = uid, mode `0700` (§4.2) | the same | create under `%LOCALAPPDATA%`, whose default ACL keeps other users out (**unverified**); refuse a reparse point (symlink or junction); no owner check in v1, so weaker than Unix (call) |
| Private files (state, config, tap) | `platform::create_private_file` and `write_private`: `create_new`, `O_NOFOLLOW`, mode `0600`, then `rename` (§4.3) | the same | `create_new`, refuse a reparse point; the directory's ACL is the protection |
| Endpoint and same-user check | §4.6.2 | §4.6.2 | §4.6.2 |
| Detached start | `setsid` in `pre_exec`, stdio on `/dev/null` (§4.3) | the same | §4.6.5 |
| End a pane's program | `platform::ProcessTree`: `SIGHUP` to the process group, 2 s, `SIGKILL`; never after the child was reaped (§4.3) | the same | a Job Object per pane (§4.6.5) |
| Shutdown signals, client | `signal-hook` flag: `SIGTERM`, `SIGINT`, `SIGHUP` restore the terminal and end the client | the same | a console handler (§4.6.6) |
| Shutdown signals, daemon | a signal thread: `SIGTERM`, `SIGINT` → `Daemon::shutdown()`; `SIGHUP` ignored (§4.3) | the same | none: `kill-server` or the last pane and client gone (§4.6.6) |
| A process's start time (leftover pids, §4.3) | `/proc/<pid>/stat` field 22 | `proc_pidinfo` (**unverified**) | `GetProcessTimes` creation time (**unverified**) |
| Is the client's terminal gone? | `poll` on `/dev/tty` for `POLLHUP` (v2's `wait_tty`) | `select` on `/dev/tty`, not `poll` (§4.6.4) | not needed (§4.6.4) |
| Default shell | `$SHELL`, else `/bin/sh` | the same | `pwsh.exe`, else `powershell.exe`, else `%COMSPEC%` (call, Q22) |
| Environment allow-list | §4.3 | the Linux list; names that do not exist there are skipped | §4.6.7 |
| Process table for stalltop | `/proc` | none (§4.6.8) | stalltop not built (§4.6.8) |

## Why not tmux, and why `alacritty_terminal`

**Own PTYs instead of driving tmux.** tmux in control mode would keep the panes outside the
render loop, make tmux a dependency, and turn "draw a card next to a pane" into parsing a
protocol. With the PTYs in its own daemon, stalldeck sees every pane's pid, size and title
directly and keeps them when the terminal goes. The price is that it is the multiplexer, with
less than tmux has: no windows, no splits of the user's choosing, no copy mode.

**`alacritty_terminal`** (pinned to 0.26.0, Apache-2.0) is Alacritty's emulator as a library.
The daemon keeps its own PTYs and threads and only feeds bytes to it. It re-wraps the normal
screen on resize, keeps the history as rows that can be read by index, answers the terminal
queries through events and handles synchronized updates, with the flush the daemon adds.
`src/emu.rs` is the only module that names its types. Not handled yet: the kitty keyboard
protocol (turned off, so programs fall back to legacy keys), inline images and the clipboard
escape (OSC 52).

## Testing

- Unit tests next to the code: keys, linking, context levels, layouts, the emulator and its
  frames, the reader on a pipe, `pty.rs` with real programs (`/bin/sh`, `/bin/bash`), the
  protocol (round trips, frozen handshake bytes, size limits), the `Hub`, the daemon run inside
  the test process (`daemon/tests*`: several clients, slow and silent peers, sizes, frames, the
  end), the client's mirror and link, the deck's state machine against a daemon in the process,
  theme and drawing.
- `tests/daemon.rs` runs the real binary: autostart and its races, a stale or removed socket,
  `ls`, `kill-server`, the exit policy, signals to the daemon, the start-up flags, layouts, what
  a dead daemon left running, that the log holds no pane bytes.
- `tests/daemon_idle.rs` measures the idle CPU of a daemon, alone in its binary;
  `tests/daemon_slow_client.rs` checks that a client that does not read delays nobody.
- `tests/ui.rs` renders whole frames with a client `Deck` fed by a daemon in the test process.
  A pane's kind is only a label there: no test starts a real `claude`, `gemini` or `codex` (it
  would use the user's account).
- `tests/signals.rs` runs the real client on a pty: signals and a closed pty restore the
  terminal and leave the panes to the daemon.
- `tests/pane_env.rs` (what a pane's program gets), `tests/statusline.rs` (the tap command),
  `tests/tap_launch.rs` (the Claude launch arguments).
- `demo/run.sh` runs the real binary on stand-in agents with a daemon of its own;
  `demo/demo.tape` records the GIF in the README.

Not covered by tests: the stats source against real transcripts, mouse handling in a real
terminal, desktop notifications, and a live Claude Code, Gemini CLI or Codex CLI pane.

## Checked by hand

### The daemon and its clients

Run on 2026-12-24 on the release build of `bed41c9`, Linux, inside tmux 3.5a on a server of its
own, with a private socket, an empty `--home`, throwaway XDG folders, bash 5.2 as the shell and
stand-ins for the agents. Closing a tmux window stands for closing a terminal window.

| Scenario | Result |
|---|---|
| Three panes, window closed, `stalldeck` in a new one | pass: the three panes, their screens and history were there, the same pids |
| `Ctrl-] q`, `ls`, `attach` | pass: `detached · N agents running` (shells count), `ls` listed the panes, `attach` showed them; `attach` and `ls` started no daemon |
| Alert while nobody was attached (stand-in asking for a permission) | pass: the next client showed the card waiting and the alert in the log |
| `kill-server` | pass: asked, `n` ended nothing (exit 1), `--yes` ended all and printed the costs; without a daemon it says so (exit 0) |
| `SIGTERM`, `SIGINT`, `SIGHUP` to the daemon | pass: the first two ended it and its programs, `last` saved; `SIGHUP` did nothing |
| `kill -9` of the daemon, one program ignoring `SIGHUP` | pass: the client said the daemon was gone, `r` started a new one, the alert log listed the program, `Ctrl-] K` `y` ended it |
| Spec check L2: `sock` removed under a live daemon | pass: `stalldeck` and `ls` said it is running but its socket is gone; no second daemon. `kill-server` cannot reach it then either: `SIGTERM` ended it |
| Two clients of different sizes | pass: the size followed the one that typed or attached; the other said `size set by another client`, the smaller one saw the top left only |
| `--color 16` and `NO_COLOR` on a client | pass: the pane kept its 24-bit colour and its `COLORTERM` |
| Variables of a second client | pass: the listed ones were its own (or unset), others and `$SHELL` the daemon's |
| `-l`/`--last` with panes open; `--last` with a folder gone | pass: refused; the pane was skipped with an alert and `last` rewritten without it |
| Background jobs of a shell pane, `Ctrl-] x` and `kill-server` | `sleep &` ended; `nohup` and `disown` lived on, listed nowhere, as after `kill-pane` in tmux 3.5a; a `setsid` one outlived `kill-server` |
| Idle CPU, three shells, 20 s | daemon 23 ticks attached and 22 detached, client 23: about 1 % of one CPU each; daemon 9 MB resident |
| `demo/run.sh`, `Ctrl-] q` or window closed | pass: its daemon and stand-ins were gone |

Not run: spec check L1 (another user is refused: needs a second account), and every check for
macOS (M1 to M4).

### The panes (before the daemon)

These were run on the single-process deck; the emulator and the drawing they look at are the
same code, moved to the two sides of the socket. Run on the release build of `56740f8` (the emoji row again on `9b6de4e`), inside tmux 3.5a on
a server of its own (`TERM=xterm-256color`, a fresh `HOME` and `XDG_CONFIG_HOME`,
`SHELL=/bin/bash`), with keys and resizes sent by `tmux send-keys` and `resize-window` and the
screen read back with `capture-pane`. tmux is the outer terminal here, so what it shows is
what the deck drew.

| Scenario | How | Result | Date |
|---|---|---|---|
| Colours, box drawing, wide text | `ls --color=always`, 256-colour backgrounds 0–31, truecolor, bold, underline, reverse, a box around `中`, `中文字`, `😀😀x`, `é` with two combining marks; `capture-pane -e` | pass: indexed and RGB colours and the attributes reach the outer terminal, the box and the pane's right border line up on every row, wide characters take two cells | 2026-12-12 |
| Emoji with `U+FE0F` | `printf 'abcdefgh'`, then `⚠️` written over `ab`; also `⚠️\|after` after `clear` | pass on `9b6de4e`, **fail** on `56740f8`: the grid was right (the cursor reply after `⚠️` is column 3) but the outer screen showed `⚠️ cdefgh` and `⚠️\|afterh`, a row shifted one cell with a stale cell left behind. ratatui sizes the emoji as one cell, so it wrote the blank cell the emoji covers one column too far. The covered cell is now marked to be skipped; the same two lines show `⚠️cdefgh` and `⚠️\|after` | 2026-12-12 |
| `vim` with arrow keys | `vim -u NONE -N f.txt`; Down Down Right Right `i XX` Esc, Up `i YY` Esc, `:wq`, keys 150 ms apart | pass: the file reads `line one` / `linYYe two` / `liXXne three`, the screen matched it, and the shell screen came back after `:wq`. With Esc and Up sent in the same write, `vim` takes them as one key, as it would in any terminal | 2026-12-12 |
| `htop` | `htop`, 2.5 s, `q` | pass: CPU meters, memory, swap, process table and F-key bar at full width; `q` gave the prompt back | 2026-12-12 |
| Reflow of a 300-character line | `cat` of the line, `echo END`, `sleep 1000`; window 100 → 200 → 160 columns | pass: re-wrapped at 66 and 170 columns, then 126 + 48 at 160, with `END` under it. Rows pushed into the history by a narrower screen are not pulled back by a wider one (alacritty's resize) | 2026-12-12 |
| Scrollback, wheel, typing | `seq 300`; prefix `[`, `g`, `G`, `k` ×3, Esc; SGR wheel reports up ×3 and down ×1; type `z` | pass: `g` showed row `1` with `scrollback · 260 lines up`, `G` the live screen, `k` ×3 three lines up; the wheel went 9 then 6 lines up; `z` returned to the live screen and reached the shell | 2026-12-12 |
| Scrolled back while output comes | `seq 200`, then 40 lines 0.1 s apart; prefix `[`, `k` ×5, two screens 2 s apart | pass: the top row stayed on `165` while the note grew from 7 to 26 lines up | 2026-12-12 |
| Bracketed paste | `tmux load-buffer` of two `echo` lines, `paste-buffer -p` | pass: both lines sat in the shell's input, shown in reverse as a paste, and nothing ran | 2026-12-12 |
| Unfinished synchronized update | `clear; printf '\033[?2026hlate'; sleep 5` | pass: `late` on screen 0.16 s after Enter; the prompt and later commands came back normally | 2026-12-12 |
| Terminal replies | `CSI 6n` after `printf abc`, `OSC 11 ?`, `OSC 10 ?`, `CSI c`, `CSI 18t` read from bash | pass: position `1;4`, background `rgb:0000/0000/0000`, foreground `rgb:e6e6/e6e6/e6e6`, `?6c`, `8;41;126t` (the pane's inner size). The colours are fixed defaults, not the outer terminal's | 2026-12-12 |
| Panes, mosaic, zoom, resize while streaming | three shells, pane 3 printing the time every 0.2 s; prefix `z`, prefix Enter twice; window 120, 180, 100, 160 × 45, then 160 × 35 | pass: 2 + 1 mosaic, zoom and back, every pane re-laid out at each size, and the newest time on screen was always the current second | 2026-12-12 |
| Keys typed right after a resize | five rounds: resize, 0.4 s, type `echo R$((6*7))` Enter | pass: the answer was on screen in every round, and the deck used 4–7 ticks per 1.5 s | 2026-12-12 |
| CPU idle and under a flood | `/proc/<pid>/task/*/stat` over 5 s: three idle shells, then `yes` of a 150-character line ending in `中` | pass: idle 16 ticks per 5 s (about 3 %); under the flood the pane's reader used a full core, the main thread 23 ticks (about 5 %), the stats thread 7; Ctrl-C reached the shell and the prompt was back within 0.1 s | 2026-12-12 |
| `--history 200` | `seq 500` with an `h` before each number; prefix `[`, `g` | pass: `scrollback · 200 lines up` with `h261` on top | 2026-12-12 |
| Tiny sizes during output | 3 MB of CJK from `yes`, then `vim`; window 40×10, 10×4, 2×2, 1×1, 5×1, 1×8, 70×20, 160×45 | pass: no panic, empty stderr, the shell answered afterwards, exit code 0 | 2026-12-12 |
| Stand-in agents | `demo/agents` first on `PATH`, `DECK_DEMO_HOME` and `--home` in the scratch home, `LANG=C.UTF-8`; `claude:api claude:web shell:work`; also `demo/run.sh` | pass: cards show `opus-5-5` and `sonnet-5-5`, context gauges (31 % then 44 %), cost and tokens; the pane says `NEEDS YOU` and the permission box lines up; the summary printed at exit. Without a UTF-8 locale the stand-in pads its box by bytes and the `❯` row comes out two cells short; that is the script, not the deck | 2026-12-12 |

**Not checked yet.** These need the author, in a real terminal, with his own accounts; no
agent and no test may start the real programs:

- Claude Code: start, a permission prompt, `/compact`, a resize while it streams, a paste of
  200 lines — not checked.
- Gemini CLI to a first answer — not checked.
- Codex CLI to a first answer — not checked.
- A desktop notification raised by the daemon — not checked (every run with a daemon used
  `--no-notify`).
