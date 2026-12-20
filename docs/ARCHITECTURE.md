# Architecture

stalldeck is one Rust binary on top of a small library crate. Every pane is a program
(Claude Code, Gemini CLI, Codex CLI or a shell) running on a pseudo-terminal of its own.
The deck emulates each pane's screen and draws it next to a card with live numbers. Once a
second a background thread asks stalltop which agent sessions exist, decides which pane each
one belongs to, and hands the result to the UI.

```
                        ┌───────────────────────────────────────────────────────┐
                        │ main thread                                           │
  keys, paste, mouse ──►│ Deck ──► ui::render ──► terminal                      │
                        └─────▲───────────────────┬───────────────────▲─────────┘
                      Update  │           bytes   │                   │ screen
                     (channel)│           (queue) │                   │ (mutex)
      ┌───────────────────────┴─────────┐  ┌──────▼─────────┐  ┌──────┴─────────┐
      │ stats thread                    │  │ writer thread  │  │ reader thread  │
      │ collect · link · alerts · limits│  │                │  │                │
      └─────────────────────────────────┘  └──────┬─────────┘  └──────▲─────────┘
                                                  │                   │
                                                  │                   │
                                           ┌──────▼───────────────────┴─────────┐
                                           │ PTY  ⇄  the program                │
                                           └────────────────────────────────────┘
                                           a writer, a reader and a PTY per pane
```

The stats thread also reads the panes it has to match (`PaneKey`s) from a shared `Vec` that
the main thread keeps current, and reads transcripts and `/proc` through stalltop. Besides
what the arrows show, the threads share a `dirty` flag, which tells the main loop to redraw,
and each pane's `exited` flag.

## Modules

| File | Job | Pure? |
|---|---|---|
| `keys.rs` | a crossterm `KeyEvent` → the bytes a terminal sends; paste wrapping | yes |
| `emu.rs` | `Emulator`: the only module that uses `alacritty_terminal`; parses output, answers queries, flushes synchronized updates, builds `Frame`s | yes |
| `frame.rs` | `Frame`: a screen as rows of styled runs, free of any emulator type | yes |
| `pty.rs` | `Kind` and `Pane`: a program on a PTY, its `Emulator`, a reader and a writer thread, resize, kill | processes, threads |
| `link.rs` | which session belongs to which pane | yes (reads a `ProcessTable`) |
| `context.rs` | context windows, the fraction in use, the warning level with its hysteresis | yes |
| `stats.rs` | the polling thread around stalltop; produces `Update`s, finds the pane of each alert | thread (`pane_for` is pure) |
| `layout.rs` | saved layouts: `Layout` and `SavedPane` (serde), where they live, name check, atomic save, load | files only |
| `app.rs` | `Deck`: panes, focus, layout flags, modes, command keys, restart, the cost ledger, the alert log, context warnings, the snapshot for a layout, folder completion | state, spawns panes |
| `ui/theme.rs` | `Theme` and the palettes, colour depth, gauge, sparkline, bars, status marks, tool glyphs | yes (one `OnceLock`) |
| `ui/mod.rs` | layout (`Frames`), card heights, tiling, header, footer, `Info` | draws |
| `ui/sidebar.rs` | the cards | draws |
| `ui/limits.rs` | the limits dock's lines, built by a pure function of the view, the clock, the zone, the width and a `Theme` | yes |
| `limits/` | the dock's data: `snapshot` (a reading and `merge`), `tap` (the `__statusline` command and its state files), `launch` (the Claude launch arguments), `codex` (Codex's log), `banner` (messages on a screen), `collect` (the stats-thread collector) | `snapshot`, `banner`: yes |
| `ui/pane.rs` | a `Frame` → a ratatui buffer, inside a titled border | draws |
| `ui/overlay.rs` | new pane (with its completions and recent directories), rename, save layout, costs, alert log, inspector, quit, help, the empty state; dimmed backdrop and shadow | draws |
| `main.rs` | flags, signals, terminal setup, opening a layout, event loop, mouse, panic hook, `last.json` at exit | — |
| `lib.rs` | module list, so that `tests/` can reach everything | — |

`keys`, `link`, `context` and `ui/theme` interpret data and are pure functions with unit tests
next to them. `link` knows nothing about drawing; the UI knows nothing about processes.

## Threads and shared state

| Thread | How many | Owns | Shares with the main thread |
|---|---|---|---|
| main | 1 | `Deck`, the terminal | — |
| reader (`pane-<id>`) | 1 per pane | the read end of the PTY | the `Emulator` behind a mutex, the writer's queue (replies), the `exited` flag, `dirty` |
| writer (`pane-<id>-input`) | 1 per pane | the write end of the PTY | an `mpsc` queue of byte chunks |
| stats | 1 | stalltop's providers | the pane list (mutex), an `mpsc` channel of `Update`s, `dirty` |

The emulator mutex is held only while the reader parses one chunk, while a pane is resized
and while the main thread builds a `Frame`; the frame is drawn after the lock is released. The stats thread builds its providers itself, because they are
not `Send`.

## A pane

**Start.** `Pane::spawn_command` opens a PTY at `Deck::pane_size` (the inner size the
last frame gave the first pane; before the first frame, an estimate from the terminal size),
starts the program with `TERM=xterm-256color` and `COLORTERM=truecolor` in the chosen
directory, and closes the parent's copy of the slave. Without that last step the pane would never see the
program exit. The `Pane` is built before its threads, so a thread that fails to start drops
it, and `Drop` kills the program.

**Output.** The reader thread waits on the PTY master with `poll(2)` (on a descriptor of its
own, duplicated from the master, so a dropped pane never leaves it polling a reused number),
reads 16 KiB chunks through the cloned reader, feeds them to the pane's `Emulator` and
raises `dirty`. The emulator keeps `Deck::history` lines of scrollback, set from `--history`
(5000 by default, 100 to 100000); every pane gets it from `Deck`, whether it is new, from a
saved layout, restarted or resumed. A synchronized update (`CSI ?2026h` … `l`) is held
by the parser until it ends or 150 ms pass, but that timeout is only checked when more bytes
arrive; the poll therefore uses the update's deadline as its timeout and calls `flush_sync`
when it passes, so a program that opens an update and goes quiet still reaches the screen.
Without an update in progress the poll has no timeout. A signal that interrupts the poll or
the read is retried; a hang-up or an error is read, and that read reports the end. When a
read returns 0 bytes or an error (Linux reports `EIO` on the master once the program is gone)
the thread flushes any update left open and marks the pane exited; the exit code is read
later with `try_wait` (`ui::infos` asks while the pane is exited, and `Pane` keeps the code
once the program has been reaped). A pane that has exited stays on screen, with its exit code in the
border, until it is closed or restarted.

**Restart.** `Deck::respawn(i, resume)` starts a new `Pane` with the old one's kind and
directory under a new id, in the same slot of `Deck::panes`. The old pane is dropped by the
assignment, which kills whatever is left of its program. The new pane keeps the old one's
`name` and `last_session`, and `publish_panes` gives the stats thread the new id, so the
next poll links the new process. With `resume`, the arguments come from
`Kind::resume_args(last_session)`: `claude --resume <id>` (`--continue` without an id),
`codex resume <id>` (`resume --last`), `gemini --resume latest` (Gemini resumes by index or
`latest` only), nothing for a shell. `r` and `R` act only on a pane whose program has exited;
on a running one they flash `still running · Ctrl-] x closes it`, so nothing is ever killed by
a restart key.

**Name.** `Pane::name` is what the user typed with `,` (or `=name` in a spec), trimmed and
cut to 24 characters; `None` shows the project. `ui::Info::display_name` is the name or the
project, used by the tab, the card (with the project in faint next to a name) and the pane's
border, where a name wins over the window title.

**Terminal queries.** Programs ask the terminal questions and wait for the answer. The
emulator answers the cursor position (`CSI 6n`), status (`CSI 5n`), device attributes
(`CSI c`, `CSI > c`), the size in cells and in pixels (`CSI 18t`, `CSI 14t`, 0×0 pixels per
cell) and the colour queries (`OSC 10/11/4 ?`). After each chunk the reader takes the replies
and puts them on the writer's queue. The OSC window title is kept, control characters
removed and cut to 256 characters, and shown in the pane's border.

**Input.** `keys::encode` turns a key into bytes; `Pane::write` puts them on the queue and
returns. The writer thread delivers them. The queue exists because a PTY holds only a few
kilobytes of input: past that, `write(2)` waits until the program reads, and a program that
is busy (a shell running `sleep`, an agent that is thinking) may not read for minutes. A
write from the UI thread would freeze every pane, and a reply from the reader thread would
stop that pane's output from being drained, which can deadlock both sides. The replies to
terminal queries use the same queue, so they stay in order behind what was typed.

One consequence is documented in the code: if the program dies while a write is already
waiting, Linux does not wake it, so that writer thread stays parked until the deck exits. It
holds no lock and uses no CPU.

**Resize.** Every frame, `ui::render` resizes each visible pane to the inside of its
rectangle. `Pane::resize` does nothing when the size is unchanged; otherwise, under the
emulator lock, it resizes the PTY (the program gets `SIGWINCH`) and the emulated screen, so
no chunk is parsed and no frame built while the two disagree. The normal screen is re-wrapped
to the new width: a 70-column line printed at 40 columns is one line again at 80. The
alternate screen, where full-screen programs draw, is not re-wrapped; those programs redraw
on `SIGWINCH`.

**Scroll.** `Pane::scroll` counts history rows above the live screen: the emulator reads
those rows by index, so the offset is the pane's own and the emulator's view never moves.
The scroll keys and the wheel stop at `Pane::history()` (`g` goes straight to it, `G` back to
zero). While the program keeps printing, a fixed offset would slide the text away under the
reader, so the emulator counts the rows pushed into the history (`Emulator::pushed`, also
through a full history) and `Pane::frame`, when the pane is scrolled back, first adds the rows
pushed since the last frame: the view stays on the text the user was reading, and the
`scrollback · N lines up` note grows. The history can still shrink under an offset (a resize
pulls rows back onto a taller screen, the alternate screen has none), so `Pane::frame` then
clamps it, stores the result back and builds the frame that many rows up; the pane is drawn
from that frame before its note is written, so the note shows the clamped number. Typing
resets it to zero.

## Layouts

`layout.rs` knows files, not panes. A `Layout` is `{ version: 1, panes: [SavedPane], focus,
grid, sidebar }` and a `SavedPane` is `{ kind, cwd, name, session }`, with `kind` written as
`Kind::label` so the file reads as text. `layout::dir(XDG_CONFIG_HOME, HOME)` is
`$XDG_CONFIG_HOME/stalldeck/layouts`, else `$HOME/.config/stalldeck/layouts` (a relative or
empty value counts as unset, as the XDG spec asks); `main` gives the result to
`Deck::layouts_dir`, and `None` there means nothing is saved. `valid_name` allows 1 to 64 of
`A-Z a-z 0-9 . _ -`, not starting with a dot and without `..`, so a name can never leave the
directory or hide a file. `save` creates the directory, writes `<name>.json.<pid>-<n>.tmp`
and renames it over `<name>.json`, so a crash leaves the old file or the new one, never half
of one; the pid and the counter keep decks that end together (a killed tmux server) from
renaming each other's file. A failed write or rename removes the temporary file.
`load` says plainly when the name does not exist and refuses any version other than 1.

`Deck::add_pane_with_args` joins a relative directory (from a `SPEC` or the new pane
dialog) to `launch_cwd` and makes it absolute, so `Pane::cwd` is always absolute and a layout
opens the same folders wherever it is restored from. `Deck::snapshot` copies each pane's kind, directory, name and `last_session` (the id the last
poll linked to it), with the focus, `grid` and `sidebar`. `w` opens `Mode::SaveLayout` with
`last` typed in; Enter checks the name first (a bad one flashes `use letters, digits, . _ -`
and leaves the dialog open), then saves and flashes `layout saved as {name}` or the error.

At start, `main` reads the layout before the terminal is touched, so `-l nope` is an ordinary
error. `restore_plan(layout, resume)` is pure: one `(Kind, dir, name, args)` per pane whose
kind parses, with `Kind::resume_args(Some(session))` as the arguments only when `--resume` was
given and the pane had a session. `restore` opens them with `Deck::add_pane_with_args` (what
`add_pane` calls with no arguments), gives back each name and
`last_session` (so `R` can still resume later, even without `--resume`), and sets `grid`,
`sidebar` and the focus: the saved one, or the nearest pane before it that opened. A pane
that cannot open (unknown kind, a directory that is gone, a program that will not start)
goes to the alert log as `layout {name}` and the next one is tried. The `SPEC`s open after
the layout's panes. `--resume` requires `--layout` or `--last` (a clap `ArgGroup`), and the
two of those conflict.

When `run` returns `Ok` (after `q`, and after a signal, which also ends `run`) and panes are
open, `main` saves the snapshot as `last`. That happens after the terminal is restored; an
error goes to stderr with `writeln!` (never `eprintln!`, which panics when that terminal has
hung up) and does not change the exit code. The quit dialog says `the layout is kept`, not
that it was saved: nothing is written until the answer is `y`. Nothing is written from the signal
handler, and an empty deck never overwrites the last real one.

## Linking panes to sessions

`link::assign(panes, sessions, procs)` returns `pane id → index into the sessions`. A
session goes to at most one pane. Shells never match.

1. **Exact.** The session's pid is the pane's pid or one of its descendants (the process
   table is read once and walked until no new child appears). If several sessions qualify,
   the newest start wins.
2. **Fallback**, for a pane that found nothing: same agent, same directory, started no
   earlier than two seconds before the pane was created, not dead, and not owned by the
   process tree of *another* pane. The newest start wins.

The second rule is what keeps two panes in one project apart: each takes its own session,
and a session that belongs to one pane's process tree is never lent to its neighbour.

## What the stats thread does each second

`collect` (stalltop) → `assign` → the `Alerter`, fed only with the sessions linked to a pane
→ the limits `Collector` (on the same thread, a panic in it caught) → one `Update { snapshot, links, alerts, limits }` over the channel → `dirty`. The `Alerter` raises
each alert once per change of state (a session needs you, hit a usage limit, can resume),
and its first poll only records state, so a session that is already stuck when the deck
starts stays quiet. Because only linked sessions reach it, agents running outside the deck
never notify from here (stalltop's `Notifier` sends the desktop notification and rings the
bell for these, from this thread).

stalltop's alerts name a project, not a pane. The thread keeps the linked sessions as
`(pane id, session)` pairs, sorted by pane id, and `pane_for(alert, mine)` picks the pane: the
sessions of that project, preferring the one whose status matches the alert (needs you for a
needs-you alert, rate-limited for a limit), else the first. Each alert travels as an
`AlertMsg { pane, level, title, body }`: needs you is `Warn`, a limit `Bad`, can resume `Info`.

The main thread hands each `Update` to `Deck::absorb`, which:

1. passes every `AlertMsg` of the poll to `Deck::alert` (not just the last one): a `LogEntry`
   with the local time goes into `Deck::log`, `unread` grows (unless the log is open), and the
   footer shows `title: body` for eight seconds, so the last alert of a poll is the one shown;
2. keeps the `Update`;
3. checks every linked pane's context (below);
4. for every linked pane, stores the session id in `Pane::last_session` (for a later resume)
   and writes the session into the ledger.

The log keeps the last 100 alerts (`LOG_CAP`). Flashes that are not alerts (a pane that could
not start, `nobody is waiting`, `still running`) stay out of it.

**Context warnings.** `context::fraction(kind, session)` is `context_tokens` over
`effective_window(kind, model, context_tokens)`: the window the model name implies, or 1M
once the context holds more than that, since a session cannot hold more than its window. `context::level(prev, frac)` is pure: 2 from 95 %, 1 from 85 %,
0 below; a level that was reached holds while the fraction stays at 75 % or more and never
steps down above that line, so a context that wobbles around a threshold warns once. The deck
keeps the level of every session in `ctx_levels` (by `Session::key()`); when a poll's level is
higher than the stored one it raises an alert (`Warn` at 1, `Bad` at 2) titled
`{n} {kind} · {name}` with `context about 92% — consider /compact`, and sets `pending_bell`
when `bell` is on (`--no-bell` turns it off). The new level is stored every time, so a drop
under 75 % (a `/compact`) re-arms both warnings. The main loop rings `BEL` after the frame in
which `pending_bell` was set, and clears it. stalltop's own alerts never set it: its
`Notifier` has already rung for them.

**The ledger.** `Deck::ledger` maps `Session::key()` to a `LedgerEntry` (kind, project,
name, model, cost, tokens, first and last seen). An entry is replaced on every poll, never
added to: a session's numbers already count everything it did, so a growing session is not
counted twice. Entries stay when their pane is closed or restarted, which is what makes
`Deck::totals` (the header) the cost of the whole run. `Ctrl-] $` shows it as a table
(`Mode::Costs`), and `Deck::summary` turns it into aligned text lines that `main` prints
after `ratatui::restore`. A resumed session starts from its old transcript, so its cost
includes what it cost before this deck; the costs dialog says so.

**Why polling.** stalltop remembers how far it has read in each transcript, so a poll reads
only what was appended since the last one. inotify would add debouncing, replaced files and
watch limits for no gain at one-second granularity. The interval is `--interval` (200 ms or
more).

## Drawing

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
- **The footer** starts with the mode as a label (`NORMAL`, `PREFIX` in amber, `SCROLL` in
  green, `ZOOM` in the focused agent's colour, `EXITED` in red with the restart keys while
  the focused program has ended) and lists the keys of that mode as chips. Each
  hint carries a priority; `fit_hints` drops the lowest (the rightmost first) until the rest
  fit, keeping their order. An alert or error replaces the row for eight seconds as an amber
  bar, with a `Ctrl-] ␣ jump` chip while some pane waits; in the prefix and scroll modes the
  keys win over the alert.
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
- **The welcome screen** (no pane yet) lists the four kinds with a tick for the ones found on
  `PATH`, and the directory the deck started in.
- **A pane's cells** come from a `Frame`. `ui/pane.rs` copies each cell's text and style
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
  block behind the dialog. While a dialog is open the footer names it (`LOG`, `QUIT`,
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
content of the panes is never themed: `draw_screen` copies the program's own colours.

**When it redraws.** The loop in `main.rs` drains the stats channel, then draws if `dirty`
was raised or 140 ms have passed (that tick moves the spinners and the pulse), then waits up
to 25 ms for input and drains the events that are already queued, so a burst of keys or a
paste draws once.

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
| `Screen` | a limit message in a pane's text (`limits/banner.rs`; Claude's needs stalltop's parser) | UI thread |

**The tap.** A Claude pane is started as `claude --settings <limits dir>/claude-settings.json …`
(`limits/launch.rs`, from the two places the deck spawns a pane, so restart and resume are tapped
too; `Pane::spawn_command` is untouched). That file's status line runs `stalldeck __statusline
<limits dir>`: `tap::run_statusline` reads at most 1 MiB of stdin, keeps the session id and the
two windows, writes `<limits dir>/claude/<session>.json` atomically with mode 0600 and prints
nothing, always exiting 0. One file per session, so an idle pane cannot overwrite a newer one;
files older than 24 h are swept. `STALLDECK_CLAUDE_TAP` (`auto`, `always`, `never`) decides
whether to tap; in `auto` a `statusLine` in Claude's root settings or the project's two files
(read as small regular files only; the Claude root's file is followed through a symlink, the project's never) leaves the pane untapped with one alert. A `--settings`
argument of the user's wins.

**Where it runs.** `limits::Collector` runs on the stats thread right after `collect`, at the
same interval, and returns its readings in `Update.limits`; a panic in it is caught and costs
that update only. No new thread or timer. The screen scan runs on the UI thread in
`Deck::scan_screens`, after `poll_stats`: a pane of an agent is scanned when its output changed
(`Pane::rev`) and at least a second after its last scan, with `try_lock` (a busy or exited pane
waits), and the match happens after the lock is released. Found readings live on the `Deck`
(8 per agent kind). `Deck::limits_view` merges the last poll's readings with them, and
`merge` runs at draw time with the machine's clock.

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
  a reset a whole number of days later. The deck suppresses a screen reading whose reset is 1
  to 8 whole days (within 2 minutes) after one that pane already gave for the same agent and
  window; each pane remembers only its last 32 resets. A false hit is judged worse than a missed one, so a real new hit at the identical
  clock time on one of those days is missed.
- Codex's "less than 25% left" notice is not parsed.

## Keys, modes and the mouse

`Deck::on_key` is a state machine over `Mode`: `Normal`, `Prefix`, `Scroll`, `NewKind`,
`NewDir`, `Rename`, `SaveLayout`, `Costs`, `Log { sel }`, `Inspect`, `ConfirmQuit` and
`Help`. `Rename` and `SaveLayout` edit a line like `NewDir` (a paste loses its line breaks); `Costs`, `Inspect` and `Help`
close on any key. `!` opens `Log` with `sel` 0 (the newest) and sets `unread` to 0; an alert
that arrives while it is open moves `sel` down one, so the highlight stays on the same entry
(on the oldest, if that one fell off the full log); `↑` `↓`
(or `k` `j`) move, `Enter` focuses the pane whose id the entry carries if that pane is still
open (otherwise it flashes `that pane is closed`) and closes, `Esc` or `q` close. `i` opens
`Inspect` when there is a pane. In `Normal` every key goes to the focused pane, except
the prefix, which arms `Prefix`; the next key is a command (`on_command`). Pressing the
prefix twice sends the prefix byte itself.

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

On a normal exit `main` switches off bracketed paste and mouse capture, calls
`ratatui::restore`, prints `Deck::summary` when the ledger is not empty, saves the `last`
layout when panes are open (see Layouts), and returns; dropping the `Deck` drops every `Pane`, which kills its
program. `ratatui::try_init` also installs a panic hook, but that hook restores only raw mode
and the alternate screen. `main` adds a hook that first switches off bracketed paste and
mouse capture, so a panic does not leave the user's shell printing mouse reports.

A signal takes the same road out. Raw mode hides Ctrl-C from the kernel (it is just a byte for
the focused pane), so `SIGTERM`, `SIGHUP` and `SIGINT` come from `kill`, a closing terminal or
a shutdown, and by default they would end the process with the terminal still in raw mode, on
the alternate screen and reporting the mouse. `main` registers them first (`signal-hook`
raises a flag) and the loop returns when it sees the flag, so the normal exit above runs. A
second signal ends the process at once, in case the first finds the loop stuck on a blocked
terminal; that one does not restore anything.

A terminal that goes away (the window closed, `tmux kill-server`) ends the deck the same
way. `SIGHUP` alone is not enough: once the terminal hangs up, crossterm's event reader
loops for ever on reads that return nothing, so the loop would never get back to the flag
and the deck would spin at full CPU. `main` therefore opens `/dev/tty` once and waits on it
with `poll(2)` itself (`wait_tty`, 25 ms): `POLLHUP` (or an error) returns from `run`,
`POLLIN` lets crossterm read, and crossterm is never asked while nothing is there. The drain
loop and a failed frame check for the hang-up too. Leaving then restores with
`ratatui::try_restore` and writes the summary with `writeln!`, never `println!` or
`ratatui::restore` (which calls `eprintln!`): those panic on a terminal that is gone; the
`last` layout is still saved.

Errors that need no screen (a bad `--prefix`, an unknown pane spec, no terminal) are
reported before the terminal is touched.

## Why not tmux, and why `alacritty_terminal`

**Own PTYs instead of driving tmux.** tmux in control mode would keep the panes outside the
render loop, make tmux a dependency, and turn "draw a card next to a pane" into parsing a
protocol. With the PTYs in-process, the deck sees every pane's pid, size and title directly.
The price is that the deck is the multiplexer: no detach, no session that outlives the
window.

**`alacritty_terminal`** (pinned to 0.26.0, Apache-2.0) is Alacritty's emulator as a
library. The deck keeps its own PTY and reader thread and only feeds bytes to it; Alacritty's
event loop is not used. It re-wraps the normal screen on resize, keeps the history as rows
that can be read by index, answers the terminal queries through events, and handles
synchronized updates, with the flush the deck adds. `src/emu.rs` is the only module that
names its types, so swapping it touches one file. Not handled yet: the kitty keyboard
protocol (turned off, so the query gets no reply and programs fall back to legacy keys),
inline images, and the clipboard escape (OSC 52), which arrives as an event the deck
ignores.

## Testing

- Unit tests next to the code: key encoding, matching, the deck's state machine (including the
  jump to waiting panes, the zoom, the agents on `PATH`, restart, rename, scrolling through a
  real shell's history, the history size of new and restarted panes, the ledger, the
  alert log and the context warnings, fed through `Deck::absorb` with hand-made `Update`s,
  the snapshot, saving a layout, folder completion and the recent directories),
  the context levels, `pane_for`, the layout files (roundtrip, names, where they live, save
  and load in a directory of their own under `temp_dir()`), the spec parser, `restore_plan`,
  `restore`, the `--resume` rules and the `--history` bounds in `main.rs`, layout and card heights, the
  header tabs and the footer hints, theme (depth detection, the 256-colour fallback, gauge,
  sparkline, bars, tool glyphs), the cards and their doing-now line, the context badge, the
  help's alignment and the dimmed backdrop; the emulator (query, colour and size replies,
  synchronized updates, modes, tiny sizes) and its frames (runs, wide characters, colours,
  attributes, history offsets, the cursor); the reader loop on a pipe (a hang-up ends it,
  replies go to the writer's queue in order, an open update is flushed at its deadline).
- `pty.rs` tests run real programs (`/bin/sh`, `/bin/bash`): output, echo, exit code, resize,
  reflow, terminal queries, a synchronized update that never ends (also when the program
  exits inside it), a missing program, and a 240 KB write into a program that is not reading,
  which has to return at once and arrive intact once the program reads.
- `tests/ui.rs` renders whole frames into ratatui's `TestBackend` with real shell panes and a
  hand-made `Update`, and checks the text on screen (among it the scrollback note at the
  oldest history row). A pane's kind is only a label there: no
  test may start a real `claude`, `gemini` or `codex` (it would use the user's account).
- `tests/signals.rs` runs the real binary on a pty, sends it `SIGTERM`, `SIGHUP` and `SIGINT`,
  and checks that it exits and switches off the alternate screen, the mouse and bracketed
  paste. It also closes the pty under a deck with a shell open and checks that the deck ends
  and writes `last.json`. It also checks that under `NO_COLOR` the output keeps reverse video and never
  contains an empty SGR.
- `demo/run.sh` runs the real binary on stand-in agents that write real session files, so
  the sidebar is exercised end to end; `demo/demo.tape` records the GIF in the README.

Not covered by tests: the stats thread itself (it needs real transcripts), mouse handling in
a real terminal, and a live Gemini CLI or Codex CLI pane.

## Checked by hand

Run on the release build of `56740f8` (the emoji row again on `9b6de4e`), inside tmux 3.5a on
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
| Quit leaves no children | shells with `sleep 777 &` and a foreground `sleep 778`; prefix `q` `y`; again with the stand-in agents | pass: the deck, the shells, both sleeps and the stand-ins were gone, the stand-ins' session files removed, `last.json` written, exit code 0 | 2026-12-12 |

**Not checked yet.** These need the author, in a real terminal, with his own accounts; no
agent and no test may start the real programs:

- Claude Code: start, a permission prompt, `/compact`, a resize while it streams, a paste of
  200 lines — not checked.
- Gemini CLI to a first answer — not checked.
- Codex CLI to a first answer — not checked.
