# stalldeck: design record

*This is the design stalldeck was built from, kept for its reasons; it may lag the code, and parts of it were never
built (§15). [ARCHITECTURE.md](ARCHITECTURE.md) says what the code does.*

Comments in the code cite sections of this file as "spec §x", so the section numbers do not change. "v2" is the
earlier stalldeck, a single process on the `vt100` emulator; "v3" is the one described here. It keeps the terminal
app drawn with ratatui and changes two foundations:

1. the terminal emulator: `vt100` → `alacritty_terminal`;
2. the process model: one process → a **daemon** that owns the agents and a **client** that draws them, so agents
   survive a closed terminal and a client can re-attach.

On top of them come usage and limits, git per pane, broadcast and search, workspaces and a command palette, and,
optionally, phone notifications, a prompt queue per agent and an end-of-day summary.

Linux is the reference. What differs between systems is collected in one module, `src/platform/`, so that nothing
else in the crate knows which system it runs on (§4.6).

Technical claims are marked with where they were checked: **[src]** in the source of the crate or the standard
library, **[spike]** in a throwaway program (§11), **[cargo]** against crates.io, **[web]** on the web, **[docs]** in
a vendor's reference page, **[bin]** in the installed Claude Code binary (2.1.346), **[local]** in the files of an
installed agent. What could not be checked is called **unverified** where it appears. Everything about macOS and
Windows in §4.6 is read from sources, not run.

## 1. Purpose and success criteria

v2 answered "which of my agents needs me, and what has it cost". What v2 users still lose:

- closing the terminal window (or the laptop lid ending an SSH session) kills every agent;
- a resized pane cuts its old output instead of re-wrapping it; the kitty keyboard protocol is
  ignored; scrollback cannot be searched;
- cost is per run only; nothing says how close the Claude 5-hour window or the weekly cap is;
- nothing says on which branch an agent works or what it has changed;
- typing the same thing into several agents, or finding a line one of them printed an hour ago,
  is manual.

### Success criteria

- `stalldeck` with no daemon running starts one and attaches; closing the terminal window leaves
  every agent running; `stalldeck` (or `stalldeck attach`) in a new window shows the same panes,
  screens, scrollback, cards, alert log and cost ledger.
- Resizing re-wraps a pane's normal-screen output (`cat` of a long line stays whole). On
  Windows only if the ConPTY spike shows it (W0, §4.6.3); otherwise Windows is exempt from this
  line and says so.
- The daemon uses no measurable CPU while nothing happens, with or without a client, and never
  spins after a client's terminal hangs up (the v2 bug fixed in `ec3b13e` must not come back in
  another shape).
- The daemon's endpoint accepts only the same user: on Unix a directory `0700`, a socket `0600`
  and the peer's uid checked; on Windows a named pipe whose access list names only that user
  (§4.6.2). No TCP listener exists. Nothing goes over the network unless the user configures
  ntfy.
- Usage shows real tokens and API-equivalent cost per day, project and model. Limit figures an
  agent reports (Claude's and agy's status line, Codex's session log, a message or the footer on a pane's screen)
  are shown as reported, with their source and age. Figures stalldeck computes itself (the
  Claude 5-hour window and weekly cap from transcripts, budgets) are **estimates**, labelled
  `est.` wherever they appear (§6.1, §6.5.4).
- A limits dock at the bottom of the sidebar shows, for each agent kind that has a pane open,
  what that agent says of its limits (how much is used, when it resets) or `no data`, from local,
  passive sources only (§6.5).
- It runs on Linux, macOS and Windows 10 1809 or later (§4.6), with the same keys and screens.
  The differences are the ones §4.6 lists; one of them is a **degraded mode** on macOS and
  Windows (cards without tokens, cost, context, session status and alerts; on Windows also
  fewer limit sources), because stalltop reads the process table only from `/proc` and is not
  built on Windows at all (§4.6.8). A system counts as supported once it has a green CI job
  and a hand-check list that someone with that system has run (§4.6.9, §12); until then the docs say so.
- Each pane shows its git branch and a change summary; a worktree is created only after an
  explicit key and a confirmation that shows the exact command.
- Broadcast types only into panes the user marked, behind a confirmation and a red banner that
  stays while it is on. Search finds a regex in the scrollback of every pane and jumps to it.
- Every change leaves `cargo test`, `cargo clippy --all-targets -- -D warnings` and
  `cargo fmt --check` green and the binary usable.

### Non-goals (v3)

- Other systems (the BSDs, Android, 32-bit targets) and Windows before 10 1809. They may
  build; nothing tests or documents them.
- A GUI or a web UI as part of v3, or any network listener. The daemon/client split keeps a
  tray or window client possible later (§10.4); nothing in v3 depends on one.
- Inline images (sixel, kitty graphics). *Maybe* later; `alacritty_terminal` does not model
  them (no image type in its `term` module **[src]**), so it would mean a second parser.
- Hot upgrade of a running daemon to a new binary with its agents kept (see §5.6, open question Q3).
- Automatic actions on the user's behalf other than the opt-in prompt queue (§9.2).
- Remote attach (over SSH or otherwise). Run the client on the machine where the daemon runs.

## 2. Decisions

| Question | Chosen | Rejected, and why |
|---|---|---|
| UI toolkit | ratatui 0.30 + crossterm 0.29, as v2 | Rewriting the UI buys nothing: the limits users hit are in the emulator and the process model |
| Terminal emulator | `alacritty_terminal = "=0.26.0"` (Apache-2.0, MSRV 1.85) **[cargo]**, behind one module `emu.rs` | `vt100` 0.18: no reflow, no kitty keyboard, no search. `termwiz` 0.23.3: its `Surface` applies `Change`s, not parsed escape sequences, so it is a toolkit, not an emulator **[src]**. `wezterm-term` (the emulator on top of termwiz) is not on crates.io under that name, only as third-party forks (`zeughaus-wezterm-term`, `tattoy-wezterm-term`) **[cargo]** |
| Pin | Exact version, `=0.26.0`; only `emu.rs` names its types | Zed pins its own fork by git rev (`zed-industries/alacritty`, rev `4c129667…`) **[web]**: the crate is 0.x and its API moves; one module keeps an upgrade to one file |
| Process model | A daemon per user owns PTYs, emulators, stats, ledger; clients attach over a local socket (a Unix socket, or a named pipe on Windows, §4.6.2) | tmux as a backend: rejected in v1 for the same reasons. A client per pane: no shared state |
| What travels | **Screen state**: the daemon emulates; a client gets rows of styled runs, only the rows that changed, and asks for a full frame to resync | Raw PTY bytes to each client: every client would emulate, replay all history on attach, and a slow client could only be caught up by replay. With reflow the screen depends on size, so there must be one authoritative emulator per pane anyway |
| Wire format | `u32` big-endian length + `postcard` 1.2 body (MIT/Apache, MSRV 1.88 **[cargo]**), max 16 MiB per frame | JSON: ~10× bigger. `bincode` 3.0.0 is a tombstone release whose `lib.rs` is `compile_error!` **[src]**. `postcard` 2.0 is still an RC **[cargo]** |
| Keys over the wire | The client sends **key events**; the daemon encodes them with the pane's current modes | Sending bytes: application-cursor and kitty keyboard modes live in the daemon's emulator; encoding in the client races with mode changes |
| Pane size with several clients | The client that last sent input (or attached) sets each pane's size; others draw that frame clipped or padded | Smallest client (tmux's old default): one small phone-sized window shrinks everyone |
| Scrollback position | Per client, not per pane: the daemon renders a client's frame at that client's offset | `Term::scroll_display` moves one offset per pane: one client scrolling would scroll every other one |
| Git | The `git` CLI with `GIT_OPTIONAL_LOCKS=0`, porcelain v2 | `git2` (libgit2, C build) or `gix`: big dependencies for four commands; the CLI also follows the user's own git config. `GIT_OPTIONAL_LOCKS=0` keeps status from taking the index lock under an agent that is committing (documented in `git(1)`, checked on git 2.51.0 **[src: man page]**) |
| Fuzzy matching | `nucleo-matcher` 0.3.1 (MPL-2.0, file-level copyleft, used unmodified) **[cargo]** | Writing a matcher: scoring is the hard part |
| Config | `$XDG_CONFIG_HOME/stalldeck/config.toml` (`toml` 1.1 **[cargo]**), every key optional (§4.8) | Flags only (v2): budgets, thresholds and ntfy need persistent settings |
| HTTP for ntfy | Run `curl` (present on the machine, `/usr/bin/curl`) with a timeout, arguments as an argv, never through a shell | `ureq` 3.6: its default `rustls` feature pulls `aws-lc-rs` **[cargo: feature list]**, a C/assembly crypto build, for one POST |
| Where limit figures come from | What the agents themselves report, read locally: the status-line JSON of Claude and agy through a tap (`--settings`), Codex's session log, limit messages and Gemini's footer on a pane's screen (§6.5) | Anthropic's usage endpoint with the login stored on disk: a credential read and a network call. Transcripts alone: they hold no window and no cap, so every figure would be a guess (§6.1) |
| Platforms | Linux is the reference; macOS and Windows follow. One module, `src/platform/`, holds every `cfg(unix)`, `cfg(windows)`, `libc` and `windows-sys` use, and a test fails when one appears elsewhere | `cfg` blocks scattered through the code: each feature would add Unix-only code that the Windows port must then undo. A fork per system: three code bases |
| stalltop | An optional dependency, declared for Unix targets only and on by default there; stalldeck's own model types (`src/model.rs`) sit between it and everything else, so the UI, the wire and the limits dock never name a stalltop type (§4.6.8) | Making stalltop itself portable: work in another project for two systems that are not supported yet. stalltop as a plain dependency: no Windows build |
| Local IPC | `interprocess` 2.4.11 `local_socket` (0BSD OR Apache-2.0, MSRV 1.75) **[cargo]**: a Unix socket on Unix, a named pipe on Windows, behind a small transport trait of ours; the name is always a path (`GenericFilePath`) | `AF_UNIX` on Windows: `std::os::unix::net` exists only on Unix, so it would need a third-party crate, and its peer check is **unverified**. Loopback TCP: any local process could connect, and v3 has no network listener |

## 3. The emulator swap

### 3.1 What `alacritty_terminal` 0.26 gives, and how stalldeck drives it

Checked in the crate source and in the spike (§11):

- **Embedding.** `Term::new(Config, &impl Dimensions, impl EventListener)`; bytes go in through
  `vte::ansi::Processor::advance(&mut term, bytes)` (re-exported as `alacritty_terminal::vte`)
  **[src]**. stalldeck keeps its own PTY (`portable-pty`) and reader thread; it does **not** use
  `alacritty_terminal::event_loop` or `tty` (those own the PTY and a `polling` loop). The
  spike fed real `portable-pty` output into a `Term` **[spike]**. `Term<L>` and `Processor` are
  `Send` for a `Send` listener **[spike: compile-time assert]**.
- **Reflow.** `Term::resize` re-wraps the normal screen: 70 `A`s written at 40 columns become
  one line at 80 and go 3 lines into history at 20 **[spike]**.
- **Terminal queries** become `Event::PtyWrite(String)` for the listener to write back:
  `CSI 6n` → `ESC[3;1R`, `CSI c` → `ESC[?6c`, `CSI >c` → `ESC[>0;2600;1c`, `CSI 5n` → `ESC[0n`,
  `CSI ?u` → `ESC[?0u` when `Config::kitty_keyboard` is on **[spike]**. This replaces v2's
  `unhandled_csi` callback.
- **Colour queries** (`OSC 10/11/4 ?`) arrive as `Event::ColorRequest(index, formatter)`
  (`OSC 11 ?` gave index 257) **[spike]**; the listener must answer with a colour, or a
  program that waits for the answer waits. Every pane answers with a fixed dark default (ink
  `e6e6e6` on `000000`), whatever the client's terminal has (open question Q8). `CSI 18t`
  (size in cells) is answered by `Term` itself through `PtyWrite`; `CSI 14t` (size in pixels)
  arrives as `Event::TextAreaSizeRequest(formatter)` **[src]** and is answered with a cell size
  of 0×0 pixels.
- **Synchronized updates** (`CSI ?2026h` … `l`): `Processor` buffers the bytes until the end
  mark or a 150 ms timeout (`SYNC_UPDATE_TIMEOUT` **[src]**). The timeout is only *checked*
  when more bytes arrive; a program that opens an update and goes quiet leaves the text
  invisible until someone calls `Processor::stop_sync` **[spike: text appeared only after
  `stop_sync`]**. Alacritty's own loop polls with that deadline (`event_loop.rs` lines 229–246
  **[src]**). stalldeck's reader does the same. A reading
  thread and a bounded channel, whose consumer waits with the deadline, do it on every system (§4.6.3).
  Whether Claude Code, Gemini CLI or Codex use mode 2026 is **unverified**; the handling is
  needed either way.
- **Kitty keyboard**: `Config::kitty_keyboard` gates it; when on, `CSI > flags u` sets
  `TermMode::DISAMBIGUATE_ESC_CODES` and friends **[spike]**. When off, the query gets no
  reply **[src: `report_keyboard_mode` returns early]**, so programs fall back. It is on, with
  an encoder in `keys.rs`. `emu.rs` keeps the stacks of flags itself, 16 to a screen: in 0.26.0 a
  push onto `Term`'s full stack panics, and `CSI = flags u` reaches neither the reply to the query
  nor the other side of a screen switch **[src, tests]**. Flag 2 (repeats and releases) is not
  granted, since no client sends releases.
- **Shift+Enter** (`keys::to_program`): a program that set flag 1 or 8 gets `CSI 13;2u`. Without,
  legacy bytes have no such key: an agent's pane gets a line feed (`Ctrl+J`, which Claude Code,
  Codex, Gemini CLI, opencode and agy take for a new line), and so does a shell pane on the normal
  screen, where it is Enter to the shell and a new line to an agent started in it; a full-screen
  program of a shell pane gets `\r`. The client asks its own terminal for flags 1 and 4 (Q12).
  VTE 0.80 (Ptyxis, GNOME Terminal) sends `\r` for Shift+Enter whatever it is asked, measured by
  synthetic key events on a headless display: there the key cannot be told apart, and `Alt+Enter`
  and `Ctrl+J` do the same.
- **Scrollback**: `Config::scrolling_history` (default 10 000 **[src]**); rows grow lazily
  (`Storage::initialize` grows by at least 1 000 rows **[src]**). A cell is 24 bytes
  (`EXPECTED_CELL_SIZE` test **[src]**): a full 5 000-line history at 200 columns is ~24 MB per
  pane. v3 keeps v2's 5 000 lines as the default (`--history`, config `history`).
- **History rows by index**: `grid[Line(-n)]` reads a history row; search returned a match at
  `Line(-197)` with 1 197 lines of history **[spike]**. This is what makes per-client scroll
  offsets possible without `scroll_display`.
- **Search**: `RegexSearch::new(pattern)` and `Term::search_next(…)` over the whole grid; all
  111 matches of `line 5` in 1 200 lines in ~1 ms **[spike]**.
- **Throughput**: 70 MB/s for coloured lines at 200×60, against 21 MB/s for `vt100` 0.18 on the
  same input (release build) **[spike]**.
- **Synchronized-update buffer**: every `Processor` reserves `SYNC_BUFFER_SIZE` = 2 MiB with
  `Vec::with_capacity` **[src]**. That is virtual memory touched only when used; a cost per
  pane worth knowing, not a problem (RSS effect **unverified**).
- **License**: Apache-2.0, `LICENSE-APACHE` in the crate, no `NOTICE` file **[src]**; fine
  inside an MIT binary with the license text shipped.
- **Users**: 105 crates on crates.io depend on it (`iced_term`, `egui_term`, `xmux`,
  `micromux`, `zellij-terminal` as a dev-dependency, …) **[web: crates.io API]**.

What it does **not** do, for the record: inline images; mouse reporting is a mode flag only (the
host encodes mouse events, as with keys); the clipboard (`OSC 52`) arrives as
`Event::ClipboardStore/ClipboardLoad` for the host to act on (default `Osc52::OnlyCopy`
**[src]**). `ClipboardStore` carries the decoded text with no length limit
(`term/mod.rs` 1704–1720 **[src]**); what stalldeck does with it is §3.3.

### 3.2 `emu.rs` and the frame model

Only `src/emu.rs` imports `alacritty_terminal`. It exposes:

```rust
pub struct Emulator { /* Term<Listener>, Processor, replies, title, bell */ }
impl Emulator {
    pub fn new(rows: u16, cols: u16, history: usize) -> Emulator;
    pub fn feed(&mut self, bytes: &[u8]);               // parse; queues replies, title, bell
    pub fn take_replies(&mut self) -> Vec<Vec<u8>>;     // PtyWrite, colour and size answers
    pub fn sync_deadline(&self) -> Option<Instant>;
    pub fn flush_sync(&mut self);                        // Processor::stop_sync
    pub fn resize(&mut self, rows: u16, cols: u16);
    pub fn frame(&self, offset: usize) -> Frame;         // the viewport `offset` lines up
    pub fn history(&self) -> usize;
    pub fn modes(&self) -> Modes;                        // app cursor, bracketed paste, kitty flags, mouse
    pub fn title(&self) -> &str;
    pub fn search(&self, re: &str, limit: usize) -> Result<Vec<Hit>>;
}
```

`frame.rs` holds the emulator-free picture of a screen, shared by the UI and the wire:

```rust
pub struct Frame { pub rows: u16, pub cols: u16, pub lines: Vec<Row>, pub cursor: Option<(u16, u16)> }
pub struct Row { pub runs: Vec<Run> }                    // a row as runs of equal style
pub struct Run { pub text: String, pub fg: Rgbish, pub bg: Rgbish, pub attrs: Attrs, pub width: u16 }
pub enum Rgbish { Default, Indexed(u8), Rgb(u8, u8, u8) }
```

`Run::width` is the run's cells, so a wide character (two cells; its spacer cell is skipped
when the run is built **[src: `Flags::WIDE_CHAR_SPACER`]**) keeps what follows aligned — the
v2 review point 5 carries over. Named colours map to `Indexed(0..=15)`, foreground/background
defaults to `Default`, unless the program has redefined them (`term.colors()`), in which case
the redefined RGB is used. `ui/pane.rs` draws a `Frame`; it no longer knows any emulator.



**Colour depth.** `--color truecolor|256|16` sets the depth of the deck's own chrome only; every pane is started
with `COLORTERM=truecolor` and its cells are drawn as `Color::Rgb` whatever the outer terminal can show. A later step
is for the client to map a frame's `Rgb` colours to the 256-colour palette (`theme::to_256`) when its depth is below
truecolor, and for the daemon to set a pane's `COLORTERM` from the depth the client that opens it reports in
`TermCaps` (§4.4).

### 3.3 Clipboard (OSC 52)

A program in a pane can ask to set the clipboard; `cat` of a hostile file is enough to send
that request. Forwarding it to the outer terminal therefore follows four rules:
- off by default; `--osc52 off|ask|on` on the client (there is no configuration file yet, so no
  `[clipboard] osc52`). In `ask` the footer shows `pane N wants to set the clipboard (n bytes)`, the key, and the
  start of the text, cleaned. One key (`Alt+Y`) accepts that request; anything else drops it. The key counts only
  once the question has been drawn, and a later request is refused while one waits, so that none takes its place
  as the key goes down;
- the daemon sends the decoded text in a `Clipboard { pane, text }` message (§4.4) and the client
  encodes it again, so a pane's raw bytes never reach the outer terminal;
- at most 64 KiB of decoded text and one request per second per pane; more is dropped and
  counted in the alert log;
- only the clipboard selection (`c`); a load request (`OSC 52 ; ?`) is never answered.

These are about what programs ask. What the user selects and copies themself goes to the clipboard without the
flag (§8.3).

### 3.4 What a program says of itself

A program can say what it does, instead of leaving it to be guessed from its files or its output. Two families of
sequences are read, neither of which the emulator passes on, so `src/osc.rs` scans the output beside it, in step:
each sequence is handled when the parser has got to it, so that the one answer goes out in its place among the
parser's own. A program that asks and then asks for device attributes takes an earlier answer to the second to
mean that none is coming to the first.

**`OSC 7501`, the Program Status Protocol** (<https://www.superlogical.com/rex/docs/build/program-status>, revision
0.4). Claude Code asks `OSC 7501 ; ?` and reports only when answered; opencode (through opentui) does the same;
Codex reports without asking. The answer is the long form, `?:states=…:kinds=…`, and only a bare `?` is a query:
the short answer is the query itself, and a tty that echoes input raw (`stty -echoctl`, a serial line) would have
it answered without end. `src/reported.rs` keeps a record per id, 64 at most (the protocol's minimum), and shows one state of a
pane: whoever is blocked, else whoever works, else the root record. The protocol's limits hold, and a report that
breaks one is dropped whole. A new prompt (`OSC 133 ; A`) and the end of the program drop what was under way, a
full reset drops all. `done` and `error` stay until they are seen: in a shell pane they go with the next command
(`OSC 133 ; C`), or with the next key typed once the finish has been looked at, so that an old result is not shown
as the pane's state.

A reported state beats every other source: the files of the session and the output. Two exceptions: a session that
is idle by its program's word but has hit a limit by its files stays limited, which the protocol has no state for;
and one that is working by both keeps what the files say of how long nothing was written, since a report has no
heartbeat and a hung agent would stay "working" for good. While a pane reports, no "needs you" is raised from its session's files, and its bell is only a bell.

**Notifications** (`src/notices.rs`): `OSC 9` (not ConEmu's numbered commands, progress among them), `OSC 777 ;
notify` and kitty's `OSC 99`, whose pieces are put together. The question `OSC 99 ; p=?` is **not** answered:
opencode asks it, and a program that hears an answer sends notifications besides its status, so that each question
of an agent would be told twice. For the same reason a notification of a pane that reports, arriving within two
seconds of a "needs you" or "finished" alert of that pane, is logged without bell or desktop notification.

**Finished.** A pane is marked when its agent goes from working to done while nobody looks at it, by a reported
state or else by the session's files where they record it (Claude's status file, the turns of Codex's log). Never by
silence: the statuses stalltop guesses from the age of a log (`by_silence`) are left out. A finish is told once
until the agent is seen to work again: `idle` and then `done` are one, and so is a `done` that comes back after a
question. "Looking" is the focused
pane of a client that has said what it shows and has not said `Looking(false)` since; typing is looking. The mark
goes when somebody looks or the agent works again, and is out of sight while it asks. The daemon keeps it, so that it holds with no client.

All of it comes from untrusted output, which `cat` of a file is: every sequence read here is at most 4096 bytes, the
emulator's parser is given at most 128 KiB of any `OSC` (it keeps all of one until it ends), texts are
cut and stripped of controls and of characters that turn text around, alerts are limited per pane (3 at once, then
one in 10 s, for questions and for notifications each), and nothing but the answer to the query is written back. A
question that the limit held back is raised when it allows one again, if the pane still asks it: who has left by then
has no other way to learn of it.

## 4. Daemon and client

### 4.1 Processes

```
 terminal A ── stalldeck (client) ──┐                     ┌── PTY ⇄ claude
 terminal B ── stalldeck (client) ──┼── local socket ─ stalldeck daemon ── PTY ⇄ gemini
                                    │   (Unix socket or   │  stats thread (stalltop)
                     (detached:     │   named pipe,       │  git thread, usage index
                      nothing here) ┘   §4.2, §4.6.2)     └── PTY ⇄ shell
```

- **Daemon** (`stalldeck __daemon`, never typed by users): owns every `Pane` (PTY, reader and
  writer threads, `Emulator`), the stats thread, the limits collector (§6.5), the ledger, the alert log,
  context levels, layouts/workspaces, usage, git. It has no terminal: it starts detached with
  stdin, stdout and stderr on the null device (`setsid` on Unix, a detached process on Windows,
  §4.6.5) and writes `daemon.log` in the state directory (§4.6.1; on Linux
  `$XDG_STATE_HOME/stalldeck/`). The log records ids, kinds, error kinds and times, never a
  pane's bytes, a command's arguments, an environment value or screen text. The
  start-up options it needs (`--home`, `--interval`, `--history`, `--no-notify`, `--socket`)
  come on its own command line from the client that starts it (§4.3); it reads no client's
  flags after that.
- **Client** (`stalldeck`, `stalldeck attach`): owns the terminal, the theme, the per-client UI
  state (focus, grid, zoom, sidebar, mode, dialogs, flash) and nothing else. It draws what the
  daemon sends, which also keeps how far up each client has scrolled each pane (§4.4).

What moves where (from v2's `Deck`):

| v2 `Deck` field / job | v3 |
|---|---|
| `panes`, `next_id`, spawning, restart, rename, close | daemon `Hub` |
| `update` (stats), `ledger`, `log`, `unread`, `ctx_levels`, `pending_bell`, alerts | daemon `Hub`; `unread` per client |
| `layouts_dir`, `snapshot`, `save_layout`, `last` at exit | daemon (it knows the panes); `last` saved on every pane change |
| `focus`, `grid`, `zoom`, `sidebar`, `mode`, `flash`, `pane_size`, `prefix` | client `Deck`; the daemon also keeps the last `focus`, `grid` and `sidebar` a client reported, per workspace, for `last` and the workspace files (below) |
| `recent_dirs`, `complete` | `complete` client (it reads the client's filesystem view, same machine); recent dirs from the daemon's state |
| `summary` printed at exit | client prints the daemon's ledger at **detach** only if asked (`--summary`); `kill-server` prints it |

**Who owns the view that is saved.** v2's `last` and layout files hold `focus`, `grid`
and `sidebar` (`layout.rs` 35–42 **[src]**), which are client state in v3. Each client reports
them in every `View` (§4.4, `ui: UiState`); the daemon keeps the last one reported per
workspace (last writer wins), writes it into `last` and the workspace files, and a client that
attaches starts from it. `zoom` (the client's) and the scroll offsets (kept by the daemon for
each client, §4.4) are not saved.

**Commands under a running daemon.** What v2's process flags and `q` mean once a daemon
already holds panes:

| v2 | v3 |
|---|---|
| `Ctrl-] q` | **detach**, with no question: nothing is killed. The client prints `detached · N agents running` on the way out. Ending the daemon is `stalldeck kill-server` (and, later, a palette entry behind a confirmation); there is no prefix key for it |
| `SPEC`s | open panes in the running daemon, then attach |
| `-l NAME`, `--last` (with or without `--resume`) | refused with a message when the daemon has open panes (`a daemon is running with N panes: attach with stalldeck, or kill-server first`); with no panes they load as in v2. A session id that a live pane already has is never resumed a second time |
| `--history`, `--interval`, `--home`, `--no-notify` | daemon start-up options: passed on the `__daemon` command line when this client starts the daemon (§4.3); when a daemon already runs, the client compares them with the daemon's `Options` message (§4.4) and prints one line naming each that differs and is ignored |
| `--prefix`, `--theme`, `--color`, `--no-bell`, `--summary`, `--osc52` | client only: the client rings the bell when a `Bell` message arrives |
| `--socket` / `STALLDECK_SOCKET` | both: the client looks there and passes it on |

**Hub locking.** The daemon's shared state is one `Hub` behind a mutex.
1. Every lock goes through one helper that recovers a poisoned mutex
   (`PoisonError::into_inner`) and logs it. A panic while serving a connection is logged and ends
   that connection only; the other clients go on being served. (v2's pattern, `.lock().ok()?`,
   would leave a daemon that accepts connections and shows nothing.)
2. Lock order: the `Hub`, then a pane's emulator. A pane's reader thread never takes the `Hub`
   lock. A sender clones a pane's `Arc<Mutex<Emulator>>` under the `Hub` lock and builds frames
   after releasing it.
3. Nothing slow runs under the `Hub` lock: spawning a pane, ending one (§4.3), the waits of
   `kill-server` and file writes (`last`, `panes.json`) happen after the guard is dropped. A
   pane to close is moved out of the `Hub` first and dropped outside it.

### 4.2 Socket, security

*This section is the Unix text for Linux. macOS differs in three places (the runtime directory,
the peer check, the socket mode) and Windows has a named pipe instead: §4.6.2.*

- Directory: `$XDG_RUNTIME_DIR/stalldeck/`; without `XDG_RUNTIME_DIR`, `/run/user/$UID/stalldeck/`
  when `/run/user/$UID` exists and passes the same checks (a shell without the variable,
  such as `su`, then still finds the daemon its login session started), else
  `/tmp/stalldeck-$UID/`. Created `0700`. On every start (daemon and client) `lstat` checks: a
  directory, not a symlink, owned by the current uid, mode exactly `0700`; otherwise refuse with
  a message naming the path. (`/tmp` is shared, so the checks matter there.) Every message that
  says no daemon was found, or that a connection failed, and `stalldeck ls`, print the
  directory they looked in, so two clients that disagree about it show why.
- Socket: `sock` in that directory, born `0600`: on Linux through
  `ListenerOptionsExt::mode(0o600)`, an `fchmod` before `bind` with no umask change; on macOS by
  a `chmod` right after `bind`, inside the `0700` directory, which is the real protection
  (§4.6.2) **[spike: `srw-------`, Linux]**. Overridable with `--socket PATH` /
  `STALLDECK_SOCKET` (tests always use this, never the user's daemon).
- Peer check: `getsockopt(SO_PEERCRED)` (Linux; the other systems in §4.6.2), decided by one pure
  function `accept_peer(peer_euid: Option<u32>, my_euid: u32) -> bool`: credentials that cannot
  be read and another uid both mean no. A refused peer is closed before anything is read or
  sent, so it learns nothing: it reads end-of-file, or on Linux `ECONNRESET` when something it had
  sent was still unread; `Refused` is only the answer to a
  protocol mismatch (§4.4) **[spike: implemented and exercised with the same uid; the refusal
  path itself was not exercised, needs a second user — unverified, hand check L1]**.
- Every message is validated: pane ids must exist, sizes are clamped to 2..=1000, strings are
  capped (names 24 chars as v2, paths 4 KiB, paste 16 MiB by the frame limit), unknown enum
  tags close the connection.
- No TCP, no abstract-namespace socket (abstract sockets have no file permissions).

**Trust boundary (R26).** The endpoint authenticates a **user**, not a process. Every
program that runs as that user can open it, and that includes the agents inside the panes: an
agent can attach, read the other panes' screens, type into another agent's pane (and so answer
its permission prompt), open panes or end the daemon. This is the model of `tmux` and `screen`.
v3 keeps it and says so in the README; it does not try to tell a pane's process from the user's
own shell, because the ways to do that (walking a peer's parent processes, a token in the
environment) are defeated by a double `fork` or by reading the socket path, which is
predictable. An agent sandbox that must not reach other panes has to deny `connect` to the
runtime directory. A token handed only to clients started from a terminal is a possible later
step (Q26).

### 4.3 Lifecycle

- **Autostart (the order is fixed so that no client can remove a live socket).**
  1. The client connects. "Not there yet" is `ENOENT` or `ECONNREFUSED` (Windows:
     `ERROR_FILE_NOT_FOUND`); anything else is an error with the directory in it.
  2. It takes `daemon.lock` (an exclusive lock on `$DIR/daemon.lock`) with `File::try_lock` in a
     loop, 25 ms apart, for at most 5 s, then gives up with a message that names the file; it
     never blocks in `File::lock`, which has no timeout.
  3. Holding it, the client connects again (another starter may have won), then checks
     `daemon.pid` with `try_lock`: if that lock is **held** and nothing listens, it is given 5 s
     to be let go, since a daemon that is leaving holds it to the last. If it is still held, a
     daemon is alive whose endpoint is gone (a cleaner removed `sock`), and the
     client stops with `a daemon is running but its socket is gone (<dir>)` instead of starting
     a second one. If it is free, the client releases it at once.
  4. It runs `current_exe() __daemon` with the start-up options of §4.1 through
     `platform::spawn_detached` (Unix: `setsid` in `pre_exec`, stdio on `/dev/null`, every other
     descriptor closed on `exec`; Windows:
     §4.6.5), then retries `connect` every 25 ms for up to 3 s, the same "not there yet" errors
     meaning wait, and releases `daemon.lock` once connected or out of time.

  The daemon: takes `daemon.pid` with `File::try_lock`, retrying for up to 5 s (a daemon that is
  leaving may still hold it, see the exit policy), and exits if it cannot; then, and only then,
  removes a leftover `sock` itself; then binds (`reclaim_name(false)`) and listens. It holds the
  pid lock for its whole life. **The client never unlinks anything.** The lock files are only
  ever locked, never read or written (on Windows a lock is mandatory and would make a read
  fail **[src: std `LockFileEx` over the whole range]**); the daemon's pid travels in `Welcome`.
  That spike started a detached daemon this way; it ran in its own session (`sid` = its pid)
  **[spike]**. `File::lock` and `try_lock` are stable since Rust 1.89, the project's
  `rust-version`: `flock` on Unix, `LockFileEx` on Windows **[src]**, so no locking crate is
  needed. The locks themselves, and a race between two autostarting clients, were not in the
  spike.
- **Stale socket.** A `sock` whose daemon died answers `ECONNREFUSED`; the pid lock is then
  free, and the new daemon removes the file in its own start-up (above). A `sock` that a cleaner
  removed under a live daemon is step 3 above: reported, not replaced (a daemon that binds
  its endpoint again when it notices is a possible later addition).
- **Detach.** `Ctrl-] d`, `Ctrl-] q` (§4.1) or the client's terminal going away (`POLLHUP`, kept from v2's
  `wait_tty`, which moves behind `platform::`, §4.6.4) ends the client only. In the spike, closing the PTY of
  a client killed it with `SIGHUP` while the daemon and its agent kept running, and a new client re-attached
  and saw the screen **[spike]**.
- **Exit policy.** The daemon exits when it has no pane and no client (after `linger`, default
  0 s). A pane whose program has exited still counts as a pane: its last screen and exit code
  stay readable until it is closed. The test is made only on a transition (the last
  client left, the last pane was closed, or the 10 s after start-up are over) and only once a
  first client has attached or 10 s have passed since start-up, so a daemon is never gone
  before the client that started it arrives, and one whose starter died on the way does not
  stay for ever. A connection that is open when the 10 s are over decides when it closes. The
  decision is taken under the same lock that registers a new connection; from then on a new
  connection gets `Leaving` in place of `Welcome` (§4.4) and its client starts again from step
  1 of autostart. Order on the way out: stop accepting, remove `sock`, drop the listener, exit
  (which releases the pid lock). It never exits while a pane is open, whatever the clients do.
- **`kill-server`.** `stalldeck kill-server` asks for `y` when programs still run (`--yes` skips
  that), then the daemon: saves `last`, sends `SIGHUP` to each pane's process group (each pane's
  program is a session leader on its PTY: portable-pty runs `setsid` + `TIOCSCTTY` **[src]**),
  waits up to 2 s outside the `Hub` lock, `SIGKILL`s what is left, removes the socket. In the
  spike, ending the daemon closed the PTY master and the agent (with a background child) died
  with it **[spike]**.
- **Ending one pane.** v2 only calls portable-pty's `kill`, which signals the child's pid,
  not its group, and waits about 250 ms (`lib.rs` 340–372 **[src]**). v3 ends a pane's process
  group through `platform::ProcessTree`: closing a running pane sends
  `SIGHUP` to it and, on a background thread outside the `Hub` lock, `SIGKILL` 2 s later
  if anything is left; dropping a `Pane` sends `SIGKILL` to the group at once and never waits
  (the v2 test `writing_to_a_program_that_does_not_read_never_blocks` needs `Drop` under 1 s).
  A `Pane` remembers when its child has been reaped, and a reaped group is never signalled
  again, so a recycled pid is never hit. The group is not the pane's whole session, nor its
  process tree: an interactive shell puts each job in a group of its own, and what has left the
  program's group is not signalled. It gets what the shell passes on when it is hung up and
  otherwise lives on, as when a terminal is closed (`nohup`, `disown`, `setsid`); nothing lists
  it. The terminal itself closes with the pane, once the pane's program is reaped:
  what such a job prints after that fails, and the pane's threads, descriptors and emulator are gone
  from the daemon however long the job lives (`platform::let_go_of_pty`; on macOS not run).
- **Exit codes without a client.** v2 reaps a pane's child and reads its code from the
  UI's draw, because the pty hangs up a moment before the program can be reaped. A daemon may
  have no client to draw. So the pane's reader thread, on end-of-file, calls `exit_code()`
  every 20 ms for up to 1 s until it reports (the reap happens there), marks the pane exited
  with the code, and the daemon sends `Panes`.
- **Windows.** Each pane has a Job Object and the daemon ends it with `TerminateJobObject`
  (§4.6.5). There is no grace phase there: an agent is ended at once, mid-write or not (closing each
  pseudoconsole first and waiting is a possible later step, and it needs the closer thread of §4.6.3).
- **Signals to the daemon.** `SIGTERM`/`SIGINT` → the graceful `kill-server` path. `SIGHUP` is
  ignored (it has no terminal). A flag alone cannot do this, because the daemon blocks in
  `accept` and on condvars and signal-hook restarts interrupted calls (`SA_RESTART`,
  `signal-hook-registry` **[src]**): a dedicated thread waits on the signals
  (`platform::daemon_signals`) and calls `Daemon::shutdown()`, which sets `closing`,
  wakes the Reaper and every sender, and wakes the accept thread by connecting to its own
  endpoint. The client keeps v2's flag, which its main loop reads. `SIGPIPE` is
  already ignored by the Rust runtime (`std/src/sys/pal/unix/mod.rs` sets it at start-up
  **[src]**), so a client that vanishes mid-write is an `EPIPE` error on that client only.
  Windows has none of these signals: the `kill-server` request and the pipe closing take their
  place, and a console handler covers the client (§4.6.6).
- **Idle CPU.** The daemon blocks only on sockets, PTY reads with a deadline, condvars and the
  stats interval: 0 ticks in 3 s with no client in the spike **[spike, no stats thread]**. A test
  pins it (`< 5 %` of one CPU over 3 s in a release build, `< 10 %` in a debug one) with the stats
  thread running on an empty `--home`, measured on a real `stalldeck __daemon` child by its pid,
  alone in its own test binary, so no other test's work counts. With no client
  attached the stats interval stays at
  `--interval` (alerts, ntfy and usage need it); the git thread stops polling.
- **The old orphan bug.** v2 spun at 100 % when crossterm read a hung-up terminal. In v3 the
  daemon has no terminal and the client keeps v2's guard (`wait_tty`, `POLLHUP` ends the
  client). The v2 test that closes the PTY under a running deck stays, with a new assertion:
  the client exits and the daemon's CPU stays low.
- **Crash.** If the daemon dies, the PTY masters close and the agents get `SIGHUP`: **a daemon
  crash loses the running agents**. Mitigations: per-connection panics are caught
  (`catch_unwind` around each client thread, and a poisoned `Hub` lock is recovered, §4.1) so a
  bad message cannot take the daemon down;
  `last` is written on every pane change (atomic save, as v2), and after a crash `stalldeck
  --last --resume` brings every agent back on its session. The ledger is in the daemon's memory
  only: the agents that come back have their costs from their transcripts, and those of the panes
  that were closed before are lost. On start, the daemon reads `panes.json` (the pid, the process
  start time and the command of each of the previous daemon's programs; the start time from
  `platform::process_start`); any that is still alive with the same start time (a
  program that ignores `SIGHUP`) is listed in the alert log with its pid and command, and
  `Ctrl-] K` offers to kill them: each listed program and, when it leads its own group as it did
  in its pane, what else is in that group, as closing its pane would. Before it
  kills, it checks the start time again and shows the
  command the pid runs now; a pid whose start time differs is a recycled pid and is refused. Nothing is killed
  silently.
- **Private state.** The state directory (`daemon.log`, `panes.json`, later
  the usage cache) is created `0700` and every file stalldeck writes there or in the config
  directory (`last`, layouts, workspaces) is written `0600` through one helper,
  `platform::write_private` (temporary file, no symlink following, `rename`). An existing config
  directory is left as the user made it (it may be a symlink into a dotfiles repository); one
  that stalldeck creates is `0700`. An existing state directory of the user's own is made `0700`;
  a symlink or another user's is refused, and an alert says that there is no `daemon.log`.
- **Environment.** Panes inherit the daemon's environment, which is the first client's.
  A client sends its `cwd` and a short allow-list of variables (`PATH`, `VIRTUAL_ENV`,
  `SSH_AUTH_SOCK`, `DISPLAY`, `WAYLAND_DISPLAY`, `DBUS_SESSION_BUS_ADDRESS`, `LANG`, `LC_*`) with
  every request that starts panes (a new pane, a restart, a layout); the daemon applies them to
  those panes only (open question Q5). It filters them again with the same function: a value with
  a NUL or longer than 64 KiB is dropped, and at most 64 count. A variable of the list that the
  client does not send is unset in the pane, so that the daemon's `VIRTUAL_ENV` does not go with
  the client's `PATH`; only a client that sends no variable at all gets the daemon's. The pane's
  program is looked up on the pane's `PATH`. The list above is the Linux one; macOS and Windows
  have their own (§4.6.7). Beside `TERM` and `COLORTERM` the daemon sets `STALLDECK_PANE_OF`, its
  socket as an absolute path: `stalldeck` and `stalldeck attach` refuse to attach to the daemon
  whose pane they run in, since that deck would be drawn in one of the panes it draws.

### 4.4 Protocol

Framing: `len: u32 BE` + `postcard` body; `len > 16 MiB` closes the connection **[spike: same
framing, 200 round trips, median 43 µs, p99 270 µs from input bytes sent to the echoed frame
received]**.

Handshake, first message each way:

```rust
C→D Hello { proto: u16 /* major */, minor: u16, client: String /* CARGO_PKG_VERSION */, term: TermCaps }
D→C Welcome { proto: u16, minor: u16, daemon: String, pid: u32 } | Refused { reason: String } | Leaving
TermCaps { depth: Depth /* Mono, C16, C256, True */, ink: (u8, u8, u8), background: (u8, u8, u8) }
```

A different major is refused with a message that names both versions and the daemon's pid, and
says what to do: use the matching binary, or end the daemon with the old binary's
`stalldeck kill-server`, or end that process when the old binary is gone (an update replaced it,
the usual way to meet another major). A newer minor on either side is accepted; messages unknown
to the peer are only sent when `minor` says the peer knows them. `proto` starts at 1. `Leaving`
is the answer of a daemon that has decided to exit (§4.3).

**What may change, and how.** postcard has no field tags: it decodes by position and
ignores trailing bytes, so a newer reader of an older struct runs out of input
(`postcard` `de/mod.rs` **[src]**). Therefore:
- `Hello`, the handshake answer (`Welcome | Refused | Leaving`) and `TermCaps` are frozen for
  every major, now and later. The daemon decodes `proto` and `minor` first, on their own, and
  answers `Refused` before it decodes the rest of `Hello`, so a client of another major always
  gets the message with the instructions instead of a closed connection.
- Within a major, no field is added to, removed from or moved in an existing message or struct.
  A change is a new variant at the **end** of an enum, or a new message, sent only to a peer
  whose `minor` knows it.
- Everything planned for the wire is in the first message set, even where nothing sends
  it yet (`Limits`, `Clipboard`, `Options`, `ui` in `View`, `others_size` in
  `Frame`), as was already done for `Limits` (§6.5.8).

**Frame sizes.** Until `Welcome` has gone out, a frame longer than 64 KiB closes the connection
(an unauthenticated or silent peer cannot make the daemon hold big buffers); after it, 16 MiB.
The body is read in pieces up to the announced length, never allocated whole up front. A message
that would encode to more than 16 MiB is never written: the writer returns `TooLarge`, and a
`Reply` becomes an error reply. The program in a pane chooses the length of its window title, so
the emulator keeps 256 characters of it: a title of 16 MiB would otherwise stop `Panes` for every
client.

The two tables are the design; `docs/ARCHITECTURE.md` describes the messages as they are built.

Client → daemon (after the handshake):

| Message | Meaning |
|---|---|
| `View { panes: Vec<(PaneId, u16, u16)>, ui: UiState }` | what this client shows, at which size, and its `UiState { focus: Option<PaneId>, grid: bool, sidebar: bool }` (§4.1); sent only when one of these differs from what this client sent last |
| `Scroll { pane, by: i32 }` | moves this client's view of the pane by `by` rows, up into the history when positive, down towards the live screen when negative; the sum saturates and is cut to `0..=history`, so `i32::MAX` is the oldest row and `i32::MIN` the live screen (below) |
| `Key { pane, key: WireKey }` / `Paste { pane, text }` | input; encoded by the daemon with the pane's modes; takes this client's view of the pane back to the live screen |
| `Broadcast { panes: Vec<PaneId>, input: Input, confirm: u64 }` | §8.1; `confirm` is the token from `BroadcastArmed` |
| `Resync { pane }` | send the full frame again |
| `Req { id: u32, req: Request }` | commands: new pane, close, restart, resume, rename, save layout, load layout, the leftovers of a daemon that died (list them, end some of them), search, git, worktree, workspace, usage, palette items, kill-server… A new pane carries its `name`, the `args` of its program, the client's `env` (§4.3) and its first `size` |
| `Detach` | polite goodbye |
| `Looking(bool)` | since 2.3: the client's window has or has lost the focus (§3.4) |
| `Mark { pane, op }` | since 2.4: what this client does with its marks in a pane: a search (§8.2), a cursor or the mouse that selects (§8.3) |

Daemon → client:

| Message | Meaning |
|---|---|
| `Panes(Vec<PaneMeta>)` | id, kind, cwd, name, title, pid, exited/code, size, workspace; on every change |
| `Frame { pane, seq, size, others_size: bool, full: bool, rows: Vec<(u16, Row)>, cursor, history, offset: u32 }` | screen state at this client's offset; `others_size` says that another client gave the pane its size ("Several clients", below); `offset` is how many rows back the picture is |
| `Options(DaemonOpts)` | the daemon's effective start-up options (`home`, `interval_ms`, `history`, `notify`), once, right after `Welcome` (§4.1) |
| `Attached { ui, log, process_data, layouts_dir }` | once, right after `Options`: the view to start from, the alert log so far, whether panes can be tied to sessions at all, and where the daemon saves layouts |
| `Stats(StatsView)` | the stalltop poll, as stalldeck's own DTOs (below), with the ledger and how loud each session's context warning is |
| `Alert(LogEntryView)`, `Bell` | as v2's alert log and bell |
| `Limits(LimitsView)` | the merged limit readings of §6.5, latest-wins like `Stats`; in the first message set, so the dock needs no protocol bump |
| `Clipboard { pane, text }` | a pane's OSC 52 store, decoded, capped and rate-limited (§3.3); in the first message set, so every client can read it |
| `Usage(UsageView)`, `Git(Vec<(PaneId, GitView)>)` | §6 and §7; not built |
| `Reply { id, result: Result<ReplyBody, String> }` | answer to a `Req` |
| `Bye { reason }` | daemon going away |
| `Reports(Vec<PaneReport>)` | since 2.3: each pane whose program says what it does or has finished unseen (§3.4), the whole list; a reported state also stands in the linked session of `Stats`, which is all that an older client sees of it |
| `Found { pane, at, of }` | since 2.4: which match a search is at, counted from the newest, of how many (§8.2) |
| `Copied { pane, text, cut }` | since 2.4: the text of a selection, at most 1 MiB, to the client that asked for it (§8.3) |
| `Unmarked { pane }` | since 2.5: the marks that held this client's view went with the screen they were made on (§8.2) |
| `Commands(Vec<PaneCommand>)` | since 2.6: the words of each pane that runs a command of its own (§4.7), the whole list, sent before the `Panes` it belongs to |

**Frames.** For each client and each pane it shows, the daemon keeps the hash of every row it
last sent. When a pane changes (the reader raises its `dirty` seq), the client's sender builds
the viewport at that client's offset, hashes each row and sends only the rows whose hash
changed. A frame, possibly with no rows, is also sent when only the cursor, the size, the history
size, the offset or `others_size` differs from what the client has: the rows of a pane full of
equal lines look the same at offset 5 and at 8, and the note on the border must still say 8.
Measured: a full coloured 200×60 frame is 14.4 KB and takes 161 µs to build and
encode; typing `hello` at a prompt damaged 2 rows and encoded to 443 bytes **[spike]**. Frames
are **latest-wins**: a client that reads slowly skips intermediate frames, never accumulates
them. Control messages (`Reply`, `Alert`, `Panes`) are queued; a client whose control queue
passes 1 000 messages **or 8 MiB** is disconnected (it can re-attach): a count alone would let
a client that sends requests and never reads pin a thousand large replies. Frames per
client are capped at 60 per second per pane. `alacritty_terminal`'s own damage tracking is per
`Term`, not per client, so it is not used for this; row hashes are.

**A scrolled view stays on its text.** v2 adds the rows pushed into history since the last
frame to a scrolled pane's offset (`Pane::frame`, using the emulator's `pushed()` counter, which
keeps counting when the history is full **[src]**; test
`a_scrolled_back_view_stays_on_its_text_while_output_comes`). In v3 the offset is per client,
so the daemon does it per client, and is the only side that keeps the number: `ClientView` keeps
`(offset, last_pushed)` per pane, adds `pushed() − last_pushed` to an offset that is not 0 at each
look at the pane, clamps it to the history, and sends the result in `Frame.offset`. The client
uses that for the note on the pane's border and for nothing else. A `Key` or `Paste` sets the
offset of the client that sent it to 0, as typing does in v2.
- *`last_pushed` is brought up to date at every look*, also when the look finds nothing to send. The
  picture the client has is then right for the new count too (a program that prints blank lines,
  or the same line again and again, moves the counter and changes no row), and a step that
  arrives later starts from it.
- *The wire has a step, not an offset.* An offset counts back from a screen that moves, so a
  number the client worked out is about an older screen when it arrives, and two sides that
  keep it have to agree on who is right. The daemon adds `Scroll.by` to the offset it has.

**Resync.** A client sends `Resync` when it cannot use a frame, and keeps the picture it has:
- after an error decoding it;
- when a frame that is not `full` has a `seq` other than the one after the last, or is for another
  size than the picture the client has: the picture it builds on is missing;
- when a row lies outside the screen, or does not fit it (its runs are not as wide as the screen, or
  one has not a character for each of its cells), or a `full` frame has a row missing.

A `full` frame is taken whatever its `seq`. One `Resync` for a pane is enough until a `full` frame has
been taken: the frames that were on their way build on the missing one too, and are dropped. The
daemon then drops that client's hashes for the pane and sends `full: true`. A `full` frame that
arrives and cannot be used — broken, short a row, or with a row that does not fit — and a message
that cannot be read at all are each answered with another `Resync`, since the ask that was waiting
may have been spent on it. Nothing else needs one: the daemon has no hashes yet for a client that
attaches, so its first frames are full; a new size makes the daemon send a full frame by itself;
and an offset that moved is sent with the rows that differ, even when none does.

A `full` frame that is too large for the wire never reaches the client, which waits for it and does
not ask again by itself. The daemon therefore drops the hashes again when it cannot write a `full`
frame, and tries another whole one after a second until one fits; while it waits it sends nothing
of that pane, since a part of a picture the client does not have is of no use to it. A `Resync`
from the client skips the wait. The pause keeps a picture too large to send from being copied at
every look.

**Stats over the wire.** stalltop's `Session` derives `Serialize` but not `Deserialize`
(`#[derive(Debug, Clone, PartialEq, Serialize)]` in `crates/stalltop/src/model.rs` **[src]**).
stalldeck therefore defines its own `SessionView` (the fields the cards, inspector and costs
dialog read) in `proto.rs`. This also keeps the wire stable when stalltop changes. The wire
types mirror the types of stalldeck's own model (`src/model.rs`, §4.6.8), with `From`
conversions both ways; the UI draws from the model types, never from the wire ones.

**Several clients.** Each has its own focus, mode and scroll offsets. A pane's PTY size follows the
client that last sent input to it or attached showing it: a `View` sets a pane's size only if its
client is that one; other clients' sizes are kept for when they become it. Input is a `Key` or a
`Paste`; scrolling, focus and a `View` alone are not. For a program that has exited the client sends
the jump to its last screen in their place, and that counts, so that the last lines of a program
that died can be had in a smaller window. A client attaches showing what its first `View` lists. One
that asks for a pane (new, restarted or of a layout) has its size from the start, and a pane that
nobody has takes the size of the first client that shows it. A client that stops showing a pane
keeps its size until another types in it or attaches, or it leaves. A client that leaves hands the
size to the one, of those that show the pane, that had it last, or else came to show it last; with
none the pane stays as it is. A client never resizes a pane by drawing: it records the size each
pane's rectangle has and sends a `View` when that list changes. When two clients show one pane at
different sizes, the other draws the frame clipped or padded, and the pane's bottom border carries a
faint `size set by another client` title. It is left out, not cut, where the border has no
room for it beside the scrollback, exit and context notes. The daemon knows whose size the
pane has and says it in `Frame.others_size`; the client draws the note when that is set and the
frame's size is not the one its own rectangle has. A client that only compared sizes would show the
note for a moment at each resize of its own. Alerts go to every client; `unread` is per client.

### 4.5 Client loop

As v2's `run`, with the PTY and stats channels replaced by one socket reader thread that turns
messages into an `mpsc` for the main loop and raises `dirty`, and one writer thread with a queue, so
that a large paste or a slow daemon never blocks the loop. The queue has no limit; the `mpsc` holds 16
messages: a client that does not get to them, because its terminal is stopped, is then a slow
reader to the daemon, which skips frames for it, and does not pile them up itself. The main loop keeps
`wait_tty`.
A dropped connection shows `daemon gone — r reconnect · q quit` instead of quitting, so a
`kill-server` from another window is understood.

**Tests of the client.** `tests/ui.rs` reaches into v2's `Deck` (a pane's `kind`, `name`,
`absorb`, `update`, `write`, `exited`, `layouts_dir`, `history`). In v3 that state is the
daemon's. Its `deck()` helper therefore returns a harness: the client `Deck`, a handle to the
in-process daemon's `Hub` through which a test changes state, and `settle()`, which waits until
the client's mirror shows the `Hub`'s state (or fails after 5 s, saying what differs). The
`Hub` methods only tests need (setting a pane's kind, for one) are `pub` and `#[doc(hidden)]`,
because integration tests do not see the library's `#[cfg(test)]` items.

### 4.6 Platforms

*WSL runs the Linux build and needs nothing from this section. Everything below was read from sources on a Linux
machine, so what it says about macOS and Windows is **unverified** unless a mark says otherwise. §4.6.9 lists where
each point gets checked.*

**What is already portable.** `ratatui`; `crossterm`, which has a Windows backend
(`terminal/sys/windows.rs` **[src]**); `alacritty_terminal`'s `Term` and `Processor` (the crate
declares its `tty` module on every system and has Windows-only dependencies that stalldeck never
calls **[src]**; that the crate compiles for Windows is **unverified** until the first Windows
CI run); `portable-pty`, which uses ConPTY on Windows **[src]**; `serde`, `postcard`,
`chrono`, `unicode-width`. The frame, protocol, usage, git-parser, palette and limits-merge
logic is plain Rust over data. What is not portable is a short, known list, found in the v2 code
and in this design (§4.6.1).

#### 4.6.1 The seam

`src/platform/` is the only place that names a system: `mod.rs` declares the portable
functions and re-exports `unix.rs` (Linux and macOS, with `cfg(target_os = "macos")` inside where
they differ) or `windows.rs`. Nothing else under `src/` may contain `cfg(unix)`, `cfg(windows)`,
`cfg(target_os`, the same three inside `cfg_attr(` (so `#[cfg_attr(windows, ignore)]`
cannot slip a system into a unit test), `libc::`, `signal_hook`, `windows_sys`,
`interprocess::os` or a path starting `std::os::` (`std::os::fd` is as Unix-only as
`std::os::unix`); a unit test in `platform/mod.rs` reads the sources and fails when one appears
outside it. A unit test that needs a POSIX shell gets its command from
`platform::testing::script`, which answers `None` where there is no twin, and the test then
returns early. A whole-file `#![cfg(unix)]` on an integration test that checks Unix behaviour
(`tests/signals.rs`) is allowed: it says what the file tests. `cfg(stalltop)` is not a system
and is allowed, but only in the modules §4.6.8 names.

What goes through it, and how each system does it:

| Job | Linux | macOS | Windows |
|---|---|---|---|
| Directories: home, config, state, runtime | home `$HOME`; config `$XDG_CONFIG_HOME` else `~/.config`; state `$XDG_STATE_HOME` else `~/.local/state`, each plus `/stalldeck`; runtime: §4.2 | config and state the same, XDG style and not `~/Library`; runtime `<user cache dir>/stalldeck`, the directory `confstr(_CS_DARWIN_USER_CACHE_DIR)` gives, when it is absolute and the longest socket path fits in 103 bytes, else `/tmp/stalldeck-$UID`. Not `$TMPDIR`: files there "may be cleaned (removed) by the system if they are not accessed in 3 days", while the cache directory "will not be automatically cleaned" (confstr(3) **[docs]**), and a shell may override `TMPDIR` | home `%USERPROFILE%`; config `%APPDATA%\stalldeck`; state and runtime `%LOCALAPPDATA%\stalldeck` |
| Socket path limit | `SOCKET_PATH_MAX` = 107 bytes (`sun_path` is 108 with its NUL) | 103 (104) | none |
| Private directory check | `lstat`: a directory, not a symlink, owner = uid, mode `0700` (§4.2) | the same | create under `%LOCALAPPDATA%`, whose default ACL keeps other users out (**unverified**); refuse a reparse point (symlink or junction); no owner check in v1, so weaker than Unix |
| Private files (state, config, tap) | `platform::create_private_file` and `write_private`: `create_new`, `O_NOFOLLOW`, mode `0600`, then `rename` (§4.3) | the same | `create_new`, refuse a reparse point; the directory's ACL is the protection |
| Endpoint and same-user check | §4.6.2 | §4.6.2 | §4.6.2 |
| Detached start | `setsid` in `pre_exec`, stdio on `/dev/null` (§4.3) | the same | §4.6.5 |
| End a pane's program | `platform::ProcessTree`: `SIGHUP` to the process group, 2 s, `SIGKILL`; never after the child was reaped (§4.3) | the same | a Job Object per pane (§4.6.5) |
| Shutdown signals, client | `signal-hook` flag: `SIGTERM`, `SIGINT`, `SIGHUP` restore the terminal and end the client | the same | a console handler (§4.6.6) |
| Shutdown signals, daemon | a signal thread: `SIGTERM`, `SIGINT` → `Daemon::shutdown()`; `SIGHUP` ignored (§4.3) | the same | none: `kill-server` or the last pane and client gone (§4.6.6) |
| A process's start time (leftover pids, §4.3) | `/proc/<pid>/stat` field 22 | `proc_pidinfo` (**unverified**) | `GetProcessTimes` creation time (**unverified**) |
| Is the client's terminal gone? | `poll` on `/dev/tty` for `POLLHUP` (v2's `wait_tty`) | `select` on `/dev/tty`, not `poll` (§4.6.4) | not needed (§4.6.4) |
| Default shell | `$SHELL`, else `/bin/sh` | the same | `pwsh.exe`, else `powershell.exe`, else `%COMSPEC%` |
| Environment allow-list | §4.3 | the Linux list; names that do not exist there are skipped | §4.6.7 |
| Process table for stalltop | `/proc` | none (§4.6.8) | stalltop not built (§4.6.8) |

#### 4.6.2 The local endpoint

The transport is written once, against `interprocess::local_socket`, behind a small trait of
ours: a listener that accepts, a connect, a stream the reader and the sender share, `peer_is_me`
and `interrupt`. Names are always paths (`GenericFilePath`): the socket file in the
runtime directory on Unix, `\\.\pipe\stalldeck-<current user's SID>` on Windows, the one path
form that maps to a pipe **[src]**. `GenericNamespaced` is not used: it is the abstract
namespace on Linux, which has no file permissions and is forbidden by §4.2, and `/tmp/<name>`
on other Unix systems **[src]**.

| | Linux | macOS | Windows |
|---|---|---|---|
| Endpoint | `<runtime dir>/sock` | `<runtime dir>/sock` | `\\.\pipe\stalldeck-<SID>` |
| Born private | `ListenerOptionsExt::mode(0o600)`: an `fchmod` before `bind` and `listen`, no umask change **[src]** | that option returns `Unsupported` on every system but Linux, FreeBSD 14.3+ and OpenBSD **[src]** (`interprocess` dropped its own umask fallback in 2.3.0 as racy), so the daemon binds, then `chmod`s the socket to `0600` and checks the mode again. The `0700` directory is the real protection, so the moment between the two is harmless. Not a umask guard: `umask` is process-wide, and the in-process daemons of the tests bind on many threads at once, so a guard would leak `0o177` into unrelated tests or let a socket be born wide | a security descriptor with one entry, the current user's SID read from the process token; `SecurityDescriptor::deserialize` takes the SDDL string form **[src]**; first candidate `D:P(A;;GA;;;<user SID>)` (a protected DACL, one entry, generic-all, which includes the right to create further instances), **unverified** |
| Same-user check | `SO_PEERCRED`, the uid (§4.2) | `LOCAL_PEERCRED` (`xucred`), the uid; `interprocess`'s `peer_creds()` does it on Apple systems and `getpeereid` on the other BSDs **[src]** | the descriptor above is the guarantee: `peer_creds()` returns the **pid only** (the other side's: on a client's stream, the server's) and the crate warns that looking a process up by pid races **[src]**, so "the pid's owner is me" is a second line, not the first |
| Remote clients | none | none | rejected: `accept_remote` is `false` by default and sets `PIPE_REJECT_REMOTE_CLIENTS` **[src]** |
| Length limit | `sun_path` is 108 bytes **[src]**; `platform::SOCKET_PATH_MAX` = 107 | 104 bytes **[src]**; `SOCKET_PATH_MAX` = 103. The runtime path is measured before the first bind and the error names the limit, for `--socket PATH` too; `runtime_dir`, the `--socket` override and `bind_listener` all use the one constant | none |

**What the transport must not assume** (`interprocess` 2.4.11, all **[src]**). A pipe takes no
I/O timeouts: `set_recv_timeout` and `set_send_timeout` return `Unsupported` there, so no
deadline is ever put on a stream. Pipes are opened in overlapped mode and a blocking call waits
in an alertable wait, so one thread may read while another writes on the same stream, and
`&Stream` implements `Read` and `Write`: the reader and the sender of a connection share an
`Arc<Stream>` and nothing is cloned. A blocked call is ended from another thread by the seam's
`interrupt(&Stream)`. Two things use it, on every system: the handshake deadline (5 s to send
`Hello`, cancelled when `Hello` arrives; a daemon-wide `Reaper` thread holds the deadlines, so
an idle daemon still wakes for nothing, and it holds each stream by `Arc` until the connection
ends, so it never interrupts a reused handle) and the disconnect of a client whose control
queue passed its bound (§4.4). Without it, a client that stays alive and never reads would
hold two daemon threads until its process exits. The two systems' calls are not alike:
- Unix: `shutdown(SHUT_RDWR)`, which is sticky: what had already arrived may still be read,
  then every read returns 0 and every write fails, so a thread between two calls is ended by its next one.
- Windows: `CancelIoEx` cancels only the I/O pending at that instant and leaves the handle as it
  was **[docs: CancelIoEx]**; a thread between two calls would block for good on its next one.
  So `interrupt` there first sets the connection's `dead` flag, which both threads check before
  every read and write, then calls `CancelIoEx(handle, NULL)`, and the `Reaper` repeats the
  cancel every 50 ms until both threads have reported their exit. **Unverified**.

The accept thread is not a stream: `interrupt` does not reach a blocked `accept` on any system.
`Daemon::shutdown()` sets `closing` and connects to its own endpoint once; the accept thread
sees `closing` after that `accept` returns and ends. On
Linux and macOS `peer_is_me` is `accept_peer(peer_creds().euid(), geteuid())` (§4.2).

Windows has one risk Unix does not (R21): pipe names live in **one machine-wide namespace**, so
another user could create the name first. The daemon creates the first instance with
`FILE_FLAG_FIRST_PIPE_INSTANCE`, which `interprocess` sets for a listener's first instance
**[src]**, and refuses to start when that fails, with `pipe name taken or access denied` (a
squatter and a second daemon look the same from there). A client checks that the server's
process belongs to the current user before it sends anything: the pid from `peer_creds()` on
its own stream, then the owner of that process's token (not written, **unverified**).
**Any error in that check means refuse and disconnect**: `OpenProcess` or
`OpenProcessToken` failing, a pid that no longer exists, another SID. `Hello` is written only
after it passes, so a squatting server reads nothing it could act on. (`interprocess` opens the
client end without a security quality of service **[src: `c_wrappers.rs` 151–171]**; the
no-send-before-check rule is the control, not the impersonation level.)
`--socket PATH` and `STALLDECK_SOCKET` take a `\\.\pipe\…` name there; tests use a random one.

#### 4.6.3 The PTY

`portable-pty` 0.9.0 opens a pty with `openpty` on Unix (§4.3) and a ConPTY
(`CreatePseudoConsole`) on Windows, which needs Windows 10 October 2018 or later; the crate's
own error says so **[src]**. Three things differ.

1. **The reader.** v2's reader thread `poll`s a duplicate of the master descriptor so that it
   can wake at a synchronized-update deadline (`CSI ?2026h`). That descriptor does not exist in
   that form on Windows, and `poll` cannot be trusted on a pty or a tty on macOS (§4.6.4).
   The reader becomes portable: one thread per pane does blocking reads and sends
   the chunks into a **bounded** `sync_channel`; the consumer feeds the emulator and waits with
   `recv_timeout` until the deadline. The bound keeps v2's back-pressure (a flood fills the
   kernel's buffer, not memory). The price is one more thread per pane and one allocation per
   chunk. `pty::tests::sync_update_shows_after_the_deadline` guards it.
   **The end of a pane on Windows.** On Unix a pane ends when its output reaches
   end-of-file. Before Windows build 26100 a ConPTY's output pipe does not end when the child
   exits: only `ClosePseudoConsole` releases the console, and the program that is first started
   having exited is not enough to tell that the session is over **[docs:
   ReleasePseudoConsole]** (whether the pipe never reaches EOF there is **unverified**, W0).
   So on Windows a thread waits on the child's handle; when it ends, the reader is given about
   200 ms without new bytes to drain, then the pseudoconsole is closed on the closer thread of
   item 3, end-of-file follows, and the pane is marked exited. A Windows pane ends when its first
   process ends, not when the last holder of the console lets go. `ReleasePseudoConsole` is used
   where `GetProcAddress` finds it (build 26100 and later).
2. **Pass-through.** `portable-pty` creates the pseudoconsole with
   `PSUEDOCONSOLE_INHERIT_CURSOR`, `PSEUDOCONSOLE_RESIZE_QUIRK` and
   `PSEUDOCONSOLE_WIN32_INPUT_MODE`; `PSEUDOCONSOLE_PASSTHROUGH_MODE` is defined in the crate and
   not used **[src]**. ConPTY therefore runs in its normal mode, where the Windows console parses
   the program's output and draws it again. Sequences it does not model, such as OSC 52
   (clipboard) and the kitty keyboard protocol, and perhaps the OSC 10/11 colour replies, **may
   be dropped or rewritten** (**unverified**). That decides what terminal features can be promised on
   Windows (R19) and is the first thing to check there (W0). The same redraw may also undo
   the emulator's reflow after a resize (R28, **unverified**): the success criterion of §1 holds
   on Windows only if W0 shows it, and otherwise `long_line_reflows_on_resize` has no Windows
   twin and the README says why.
3. **Closing.** `ClosePseudoConsole` runs in the crate's `Drop` for the pseudoconsole **[src]**.
   Microsoft documents that before build 26100 it waits until the output pipe is drained or
   closed, indefinitely, and that it must not be called on the thread that reads that pipe;
   from Windows 11 24H2 (build 26100) it returns at once **[docs: ClosePseudoConsole]**.
   On Windows a pane's master is dropped on a dedicated closer thread, never under
   the `Hub` lock or a pane's emulator lock, while the reader keeps reading and discarding
   until end-of-file. Whether `ResizePseudoConsole` can also wait on a full output pipe, and so
   deadlock with `Pane::resize`, which holds the emulator lock across `master.resize`, is
   **unverified** (W0); only if it hangs does the Windows resize move outside that
   lock.

   **The 24H2 behaviour is the exception.** The stated minimum, Windows 10 1809, and every
   Windows 11 before 24H2 have the older behaviour, while a current CI image may not
   (`windows-latest` moved to Server 2025, build 26100, in September 2025 **[web: GitHub
   changelog]**). A green job on build 26100 or later therefore says nothing about items 1 and
   3; the Windows CI job also runs on `windows-2022` while that image exists, logs the build
   number, and the spike W0 is run once on a machine below build 26100 (§4.6.9).

Programs. `portable-pty` finds a bare program name through `PATH`, but it tries the exact name
**before** any `PATHEXT` extension, and reads `PATHEXT` with an `expect` on UTF-8
(`cmdbuilder.rs` 581–607 **[src]**). An npm global install puts `gemini`, `gemini.cmd` and
`gemini.ps1` side by side; the extensionless one is a POSIX shell script, so `portable-pty`
would pick it and `CreateProcessW` would fail with a bad-executable error. On Windows
stalldeck resolves the program itself (`platform::resolve_program`): for each `PATH`
directory, each `PATHEXT` extension in order, read lossily; an extensionless file is never
chosen. It passes the absolute path to `portable-pty`. `portable-pty` quotes the command line
for `CreateProcessW` only **[src]**. A `.cmd` or `.bat` runs through `cmd.exe`, whose parsing
is not `CreateProcessW`'s (the "BatBadBut" class of injection), and the arguments stalldeck
builds include `--resume <id>` and the tap's `--settings <path>`. When the resolved
file's extension, with trailing dots and spaces removed, is `.cmd` or `.bat` (any case), every
argument must consist only of ASCII letters, digits, `.`, `_`, `:`, `\`, `/`, space and `-`
(an allow-list, so `" % ^ & | < > ( ) !`, CR, LF and NUL are all out); one that does not stops the spawn with
an error naming the character, and nothing is escaped (`platform::cmd_safe_args`).
A profile path with `&` or `(x86)` in it therefore cannot be passed to a shim; the tap is off on
Windows anyway (§4.6.7). Claude Code, Gemini CLI and Codex may be `.exe` files or npm
`.cmd` shims on Windows (**unverified**, W0).

#### 4.6.4 Terminal input and hang-up (the client)

- **Windows.** `crossterm`'s raw mode clears `ENABLE_LINE_INPUT`, `ENABLE_ECHO_INPUT` and
  `ENABLE_PROCESSED_INPUT` **[src]**, so `Ctrl-C` is a key event, as in Unix raw mode, and the
  deck forwards it to the focused pane. v2's `wait_tty` exists because crossterm spins on a
  terminal whose pty hung up; a console window that closes ends the process instead (§4.6.6),
  so no such check is planned there (**unverified**, hand check W3).
- **Windows, what crossterm 0.29 does not do there.** `terminal::supports_keyboard_enhancement()`
  returns `false`, and `PushKeyboardEnhancementFlags` fails with `Unsupported`; the Windows event
  reader has no paste event, and nothing in the crate turns on `ENABLE_VIRTUAL_TERMINAL_INPUT`
  **[src]**. So the outer terminal gives legacy keys only (Q12 already falls back to them), and
  a paste may reach the deck as a stream of key events instead of one `Paste`: pasted lines
  could land in an agent as separate `Enter` presses (R25, **unverified** in practice).
  The deck never aborts on an `Unsupported` answer to these start-up commands, on any
  system: it logs it and goes on. Whether to read the console input itself (`windows-sys`, VT
  input on) to get pastes and richer keys back is decided after hand check W4 (Q25).
- **macOS.** `wait_tty` calls `libc::poll` on `/dev/tty` and reads `POLLNVAL` as "gone". The
  `filedescriptor` crate's source says macOS has a broken `poll(2)` and goes through `select`
  there **[src]**. If macOS answers `POLLNVAL` for a tty, the deck would quit at start-up
  (R18, **unverified**, hand check M1). `platform::tty_state` uses `select` for
  readability on macOS and tells input from a hang-up with `ioctl(FIONREAD)`: readable with
  nothing waiting means the terminal is gone. `poll` on a tty or a pty stays only in the Linux
  code.

#### 4.6.5 Starting and ending programs

- **Detached start.** Unix: §4.3. Windows: `CommandExt::creation_flags` (stable **[src]**), with
  `CREATE_NEW_PROCESS_GROUP` and either `DETACHED_PROCESS` or `CREATE_NO_WINDOW`, stdio on the
  null device. They differ for what the daemon starts later: a detached process has no console,
  so each console program it runs (`git`, `curl`) may open a window of its own, while
  `CREATE_NO_WINDOW` gives it a hidden console that its children share (**unverified**).
  `CREATE_NO_WINDOW`; every helper process the daemon starts also goes through
  `platform::quiet(&mut Command)`; W0 confirms that no window flashes.
- **Leaving the client's job.** A child joins its parent's Job Object by default, and a
  job with `KILL_ON_JOB_CLOSE` ends all its processes when it closes **[docs: Job Objects]**. A
  client run from a host that puts it in such a job (for example an SSH session, a task runner
  or an IDE's terminal; which hosts do is **unverified**) would take the daemon and every agent
  with it when the host closes. So the daemon is first started with `CREATE_BREAKAWAY_FROM_JOB`
  as well; on `ERROR_ACCESS_DENIED` (the job does not allow breaking away) it is started again
  without it, and the client checks `IsProcessInJob` and logs a warning that closing the host
  will end the daemon. W0 tests it.
- **Ending a pane.** `portable-pty`'s Windows `kill` is `TerminateProcess` on the child only, so
  its grandchildren live on **[src]**. Each pane gets a Job Object with
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, the child assigned right after the spawn, through
  `windows-sys` with its `Win32_System_JobObjects` feature, the crate the named pipe needs
  anyway (`win32job` 2.1.0 was the other option, but it brings the `windows` 0.62 crate and
  `thiserror` 1.0, a third set of Windows bindings, **[src]**). Closing a pane, `kill-server`
  and a daemon crash then all end the whole tree, which is more than the Unix process group
  reaches (§4.3). A grandchild started before the assignment escapes it (R20); whether the assignment
  works when the daemon itself runs inside another job is **unverified** (W0).

#### 4.6.6 Signals and the console

- Unix: §4.3 for the daemon, v2 for the client.
- Windows, daemon: no signals. It leaves through `kill-server` (§4.3) or when its last pane
  and client are gone. It registers no console handler: `CTRL_LOGOFF_EVENT` and
  `CTRL_SHUTDOWN_EVENT` reach only services, and interactive applications are simply
  terminated at logoff **[docs: HandlerRoutine]**. **Logging off ends the daemon and its
  agents** without the graceful path; the README says so.
- Windows, client: a console handler sets the `stop` flag that `signal_hook::flag` sets on Unix,
  so the terminal is restored. `Ctrl-C` is a key event (§4.6.4). `CTRL_CLOSE_EVENT`, the
  window's close button, gives the handler 5 s, after which the process is ended **[docs:
  HandlerRoutine]**, enough for the restore; the daemon keeps the agents.

#### 4.6.7 Shell, environment, the tap command

- **Environment allow-list.** Windows: `PATH` (the name is case-insensitive there),
  `PATHEXT`, `VIRTUAL_ENV`, `LANG`. A pane also needs `SystemRoot`, `COMSPEC`, `USERPROFILE`,
  `APPDATA`, `LOCALAPPDATA`, `TEMP` and `TMP`; those are the same for every client of one user,
  so the daemon's own are kept. macOS: the Linux list.
- **The tap (§6.5.5).** Its settings file holds `'<exe>' __statusline '<limits dir>'`, quoted for
  `sh`. Which shell Claude Code runs a status-line command with on Windows is **unverified**:
  Git Bash, `cmd.exe` and PowerShell quote differently, and a path with a space or an `&`
  breaks the wrong one. Until that is settled (W2), `auto` means *off* on
  Windows: the Claude rows of the dock say `no data`, and Codex, the session status and the
  screen still work. On macOS the tap is as on Linux (**unverified** there, hand check M4).

#### 4.6.8 stalltop, and the degraded mode

stalltop (`crates/stalltop`) reads the process table from
`/proc` behind the `ProcessTable` trait (`LinuxProcs`, and `FakeProcs` for tests; `procfs.rs`
**[src]**). It also uses `std::os::unix::fs::MetadataExt::ino` (`tail.rs:5`) and `$HOME` for its
default roots (`providers/mod.rs:47`) **[src]**. So **on Windows stalltop does not compile**, and
on macOS it compiles and sees no processes (there is no `/proc`) (R22). `ProcInfo.start_time` is only
compared for equality (`claude.rs:449` and the `proc_start` fields) **[src]**, so any stable
per-process token will do on another system.

**stalltop stays as it is.** Making it portable would mean a `ProcessTable` over `sysinfo`, a fallback for `ino` and
`USERPROFILE` home resolution. Instead stalldeck owns its model and stalltop is optional. stalltop's types were not
confined to the stats thread: `model::{Agent, Status, Session, EventKind}`, `ui::format` and `providers::clip` were
named in ten files, the Codex reader is built on its `providers` and `tail::JsonlTail` (the module that does not
compile on Windows), and the Claude screen parser on `limits::parse_limit`.

1. **stalldeck's own model** (`src/model.rs`): `Agent`, `Status`, `EventKind`, the
   session fields the cards, inspector and costs dialog read, and the formatting helpers the UI
   uses (`format`, `clip`, `project_name`), copied as small functions. Everything in stalldeck
   names these, never stalltop's. One module, `src/stats.rs`'s stalltop source, converts
   stalltop's values into them.
2. **stalltop is optional and Unix-only**: in `Cargo.toml` it is declared under
   `[target.'cfg(unix)'.dependencies]` with `optional = true`, and a default feature `stalltop`
   turns it on. A `build.rs` emits `cfg(stalltop)` only when the feature is on **and** the
   target is Unix (and declares it with `cargo::rustc-check-cfg`), so a plain `cargo build`
   works on Windows without flags. Code that names stalltop is behind `#[cfg(stalltop)]` in
   these modules only: the stats source in `stats.rs`, `link.rs` (it needs stalltop's process
   table), `limits/codex.rs`, the Claude part of `limits/banner.rs`, the Codex field of
   `limits/collect.rs`, `usage/`, and the `mod` lines that declare them (`lib.rs`,
   `limits/mod.rs`). The seam test checks that list.
3. **A `StatsSource` trait** in `stats.rs`: `StalltopStats` (behind `cfg(stalltop)`) and
   `NullStats`, which returns no sessions and says it has no process data. The stats thread,
   and the limits collector that runs on it, exist in both builds.
4. **Checked here.** `cargo test --no-default-features` on Linux builds exactly the
   configuration Windows gets for this crate (no stalltop), so the degraded build is compiled
   and tested on Linux.

**The degraded mode, per system.** Without a process table a pane cannot be linked to its
session, and alerts, desktop notifications and the bell are raised only for linked sessions
(`stats.rs` 92–140; without `/proc` stalltop marks every live session dead and `link.rs` skips
dead ones **[src]**).
- **macOS** (stalltop built, no `/proc`): panes, the daemon, search, broadcast and git work;
  the cards lose tokens, cost, context and session status; alerts, desktop notifications and
  the bell do not fire; the sidebar says `no process data on this system`. The limits dock has
  the tap, the Codex log and every screen message; it has no `Session` readings. Usage (§6) works, from transcripts.
- **Windows** (stalltop not built): the same, and also no Codex-log reader, no Claude screen
  message (it needs `parse_limit`) and no usage, budgets or estimates (§6 prices through
  stalltop). The dock has Codex's and Gemini's screen messages, and, once its quoting is settled, the Claude
  tap; until then the Claude row says `no data`.

Full support on macOS needs a process table that stalltop does not have there.

#### 4.6.9 What is checked where

| ID | System | Check | Settled by |
|---|---|---|---|
| L1 | Linux | the peer check refuses another user: with a throwaway daemon on `--socket` in a directory opened to that user for the check (the `0700` rule would otherwise stop them first), `sudo -u other stalldeck ls --socket …` is refused (end-of-file, or a reset connection) | by hand; not run |
| L2 | Linux and macOS | remove `sock` under a live daemon, then run `stalldeck`: it says the daemon is running but its socket is gone, and starts no second daemon | by hand on Linux, and a test |
| M1 | macOS | the deck starts and stays up in Terminal.app and one other terminal; closing the window ends the client and not the daemon (§4.6.4) | by hand |
| M2 | macOS | the socket path under the user cache directory fits in 103 bytes; the same user is accepted; the socket is `0600` after the `chmod` | tests and by hand |
| M3 | macOS | which colour depth and keyboard protocol Terminal.app supports (24-bit colour from macOS 26, not before **[web]**, to be seen); `--color 256` and `--color 16` exist for the chrome, not yet for the panes (§3.2) | by hand |
| M4 | macOS | the tap works as §6.5.11 G1–G7 say (no desktop notification is expected: alerts need process data, §4.6.8) | by hand |
| W0 | Windows | ConPTY with the three agents: output, resize, reflow after a resize, `Ctrl-C`, truecolor, OSC 52, kitty keys, OSC 10/11; npm shims (a directory with `name`, `name.cmd` and `name.ps1`); closing a pane under heavy output; a resize under heavy output; whether output reaches end-of-file after the child exits; tree kill; no console window flashing; the daemon started from a process inside a kill-on-close job survives that job closing. At least one run on a build below 26100 (§4.6.3), with the build number recorded | by hand, with the real agents |
| W1 | Windows | the pipe refuses another user (needs a second account) and a remote client; a squatter that creates the pipe name first is refused by the client before it sends anything | by hand |
| W2 | Windows | the tap command's quoting under the shell Claude uses | by hand |
| W3 | Windows | closing the console ends the client and leaves the daemon | by hand |
| W4 | Windows | a three-line paste into each agent arrives as one paste, not as three `Enter` presses; `Shift+Enter`, `Ctrl+Arrow` and `Alt+key` reach the agent as they would in a plain terminal (§4.6.4, R25) | by hand |

M1 to M4 and W0 to W4 have not been run. On Linux alone, `--no-default-features` builds the stalltop-less
configuration that Windows would use (§4.6.8).

### 4.7 Commands of one's own

A pane can run any program, given as a list of words (`command::CommandLine`: the words, and for a pane of an
agent from the configuration that agent's name). The words go to the system as they are: StallDeck builds no shell
line, and the daemon takes none. The dialog splits what is typed (`command::split`, the quoting of a shell and
nothing more) before it is sent, and the command line has its words already (`stalldeck -- program args`).
A list is at most 100 words and 16 KiB.

- The pane's kind is `Kind::Command`, which no spec names. It has no session, so nothing is read for it and there
  is nothing to resume. A pane of a configured agent is judged busy by its output, like agy's, and its bell is an
  alert; another command is neither.
- **Wire (2.6).** `Request::NewCommand { cwd, argv, agent, name, env, size }`, `DaemonMsg::Commands` and
  `WireKind::Command`. A client of an older minor is sent no `Commands` and sees the pane as a shell, which is
  what the protocol's rule for unknown messages allows: it can watch and type, not restart it into anything else.
- **Layouts.** A saved pane has `command: [..]` and `agent`, both left out when empty, so a layout without commands
  is byte for byte what it was, and the file stays version 1. An older StallDeck skips a pane of the kind
  `command` as unknown.
- **A layout asks first.** Its file says which programs run, and anything that runs as the user can write it. So
  `LoadLayout` of a layout with commands opens nothing and answers `Confirm(commands)`. The client shows every word
  of every command, and `LoadConfirmed { .., commands }` opens the layout only if the file still asks for exactly
  those: what runs is what was read. A client too old to show them is refused. `y` counts only once every
  line of the list has been drawn: a page goes no further than what has been, and a new width starts over. What was
  typed while the question was on its way is dropped.
  A command opened by name (`Alt+N r`, `stalldeck --`) is not asked about: the user has just typed it.

### 4.8 The configuration file

One TOML file in the user's configuration directory (`config.rs`), with the keys (`keymap.rs`), the theme, the
prefix, the scrollback, the default of `--osc52`, notifications and the shares of a limit that are warned of.

- **Only the user's.** A folder that is worked in is not the user's to the same degree: a repository that could
  bind keys or switch `osc52` on would be able to act for the user.
- **All or nothing.** A file with anything wrong in it counts for nothing, so that no half of a key map applies.
  The line is told: before the screen, in the alert log (by the client and by a daemon that starts), and by
  `stalldeck config`. An unknown name is wrong, which catches the misspelt one.
- **Who reads it.** The client, for what it does itself and for what a daemon is started with: it passes that as
  flags, so a flag beats the file by the usual path. The daemon reads only the limit shares. A file changed
  while a daemon runs counts for the daemon when the next one starts.
- **Agents of one's own.** `[[agents]]` names a program and its arguments. It is a command (§4.7) that carries
  its name, so the daemon needs to know nothing of the file, and a layout that holds one asks like any other. A
  name that a spec already reads as a built-in kind is refused, and so is the name of a subcommand.
- **Keys.** A name in `[chords]` or `[commands]` gets the keys given and no others; `false` is none. The footer,
  the help, the hints on a pane and the clicks on them are made from the same map. A chord must have Alt or Ctrl,
  or be a function key, and cannot be the prefix, nor `Alt+Y`, the fixed yes to the clipboard question. A key in
  `[commands]` can be neither the prefix nor a chord in force, which after the prefix go to the program, and a file
  that takes the last key of `detach` without saying so is wrong. The keys of dialogs and of the modes of a pane are not in it.

### 4.9 Presets and marked panes

`Deck::preset` says how the grid places its cells (`ui::arrange`): grid, main and stack, columns, rows. A client
can mark panes and have the grid show only those. The filter holds while the focused pane is a marked one
(`Deck::filtering`): that way nothing that moves the focus (a new pane, a click in the list, `Alt+J`) has to
know of it, and the focused pane is always on the screen. Both are the client's own and go with it: the daemon
is told only which panes are shown and at which size, as before.

### 4.10 The order of the panes

The order of the list is the daemon's (`Hub::panes`): `Request::Move` (2.6) changes a pane's place with its
neighbour. Every client sees the new list, the focus stays on the pane it was on, `Alt+1` to `Alt+9` count in the
new order, and since a layout lists the panes in that order, layouts and `last` keep it without a new field.

## 5. Migration of v2 modules

| v2 | v3 |
|---|---|
| `keys.rs` | unchanged API; moves to the daemon side of input; a kitty encoder would go here |
| `pty.rs` | `Pane` keeps spawn, writer queue, kill; the parser becomes `Emulator`; the reader waits for sync deadlines (a reader thread and a bounded channel, §4.6.3); ending a pane goes through `platform::ProcessTree` (a process group on Unix, a Job Object on Windows, §4.3, §4.6.5). `rev()` and `try_scan_text()` serve the screen scan (§6.5.7); `spawn_command` itself stays free of the limits tap, so a test that spawns through it never writes to the runtime directory (§6.5.5) |
| `link.rs`, `context.rs`, `stats.rs` | run in the daemon; `stats.rs` also runs the limits collector (§6.5.8). `context.rs` and the UI read stalldeck's own model; `stats.rs` gets the `StatsSource` trait; `link.rs` and the stalltop source go behind `cfg(stalltop)` (§4.6.8) |
| `model.rs` | new: stalldeck's own `Agent`, `Status`, `EventKind`, session fields and formatting helpers (§4.6.8) |
| `layout.rs` | unchanged format v1 still readable; workspace files (§9.1) would be `version: 2` |
| `app.rs` | split: `hub.rs` (daemon state: panes, ledger, log, ctx levels, layouts) and `app.rs` (client `Deck`: modes, keys, dialogs, now sending `Request`s). `Hub` also has the screen readings and the dock's data |
| `ui/*` | unchanged look; `ui/pane.rs` draws `Frame`; `ui::infos` reads `PaneMeta` + `SessionView` instead of `Pane` + `Session` |
| `ui/theme.rs` | unchanged, client only |
| `limits/*`, `ui/limits.rs` | new (§6.5): snapshot and merge, tap, Codex reader, screen messages, collector; the dock is drawn from `Limits(LimitsView)` in the client |
| `main.rs` | subcommands: (none) attach-or-start, `attach`, `ls`, `kill-server`, `__daemon`, and `__statusline` (hidden, §6.5.5); v2 flags kept, with the meanings of §4.1 "Commands under a running daemon" (SPECs open panes in the daemon, then attach; `-l` and `--last` refused while the daemon has panes; start-up options forwarded to `__daemon`). `wait_tty`, the signal set-up and the `HOME`/`XDG_*` lookups are behind `platform::` (§4.6.1) |
| `platform/{mod,unix,windows}.rs` | new (`windows` is not written): directories, private-directory and peer checks, detached start, ending a pane's program, shutdown signals, the terminal hang-up check, the default shell, the environment allow-list (§4.6.1); the only module that names a system |
| `tests/ui.rs` | renders a client `Deck` fed by an in-process daemon on a temp socket, real shells as before; state is changed through the harness of §4.5 ("Tests of the client"); the shell comes from one test helper, `/bin/sh` on Unix and `cmd.exe` on Windows, and temp paths from `std::env::temp_dir()` (§12) |
| `tests/signals.rs` | the client restores the terminal on signals; closing the client's PTY leaves the daemon and its panes running; `kill-server` ends them. Unix only (`#![cfg(unix)]`); Windows would need its own (§4.6.9) |

### 5.6 Upgrades

A daemon started by an old binary keeps running after `cargo install`. The new client sees a
different `proto` major and refuses with the instructions above; with the same major it
attaches. Keeping agents alive across a daemon upgrade would mean passing PTY master fds to a
new process (`SCM_RIGHTS`) and serializing every emulator: out of scope (Q3).

## 6. Usage, limits, budget

### 6.1 What is known and what is estimated

- Known: tokens by kind and API-equivalent cost of every billed message, with its time, model
  and project — the agents write them in their transcripts, stalltop already prices them
  (`stalltop::pricing::cost_usd`) and buckets them per local day (`Activity::days`) **[src]**.
- **Not known from transcripts**: Anthropic's 5-hour window and weekly cap. They are not in the
  transcripts. The only ground truth that reaches the disk there is the limit message, which
  stalltop already parses: `You've hit your session limit · resets 2:40am (Europe/Rome)` →
  `LimitHit { kind, reset_at }` (`crates/stalltop/src/limits.rs`) **[src]**.
- **Reported by the agents** (§6.5): Claude Code hands its status-line command
  `rate_limits.five_hour` and `.seven_day` (`used_percentage`, `resets_at`) **[web]** **[bin]**;
  Codex writes `rate_limits` (`used_percent`, `window_minutes`, `resets_at`) into its session
  log (shape from stalltop's fixture **[src]**, never seen in a real log); every agent prints a
  message on screen when a limit is hit. These are the agent's own figures, not stalldeck's
  estimates, and they are shown as such (§6.5.4). Only what stalldeck works out from transcripts
  (§6.2) stays an estimate.
- stalltop reads only transcripts touched **today** plus live sessions (`scan_today`,
  `crates/stalltop/src/providers/claude.rs`) **[src]**, and `Session` exposes only cumulative
  totals and the last 60 minutes per minute. A weekly view needs seven days of per-message
  records, so stalldeck has a reader of its own for Claude's JSONL `message.usage` (`src/usage/claude_reader.rs`, Q6).

### 6.2 Model

```rust
pub struct UsageRecord { at: DateTime<Utc>, agent: Agent, project: String, model: String,
                         tokens: TokenUsage, cost_usd: Option<f64>, session: String }
```

A message counts once over all of Claude's transcripts, by its `(message.id, requestId)` and as
its first line has it: it stands on several lines, and in several files after a resume. The file
that changed longest ago is read first, and a subagent's messages count in its parent's session.

The daemon keeps an in-memory index of the last 35 days (scan at start, then incremental on
each poll), persisted nowhere except as a cache file it can always rebuild
(`$XDG_STATE_HOME/stalldeck/usage-cache.postcard`). From it, pure functions:

- `by_day(records, tz) / by_project / by_model` — real numbers, no estimate.
- `block_5h(records, now, hint)` — the current Claude window **estimate**: a window starts at the
  first Claude message after the previous window ended, floored to the hour, and lasts 5 h. This
  is the heuristic popularized by `ccusage`; that Anthropic computes it that way is
  **unverified**. A `LimitHit` with `reset_at` re-anchors it: the window that ends at `reset_at`
  started 5 h before. Shown only when no reported reading covers the same window (§6.5.4).
- `week(records, now, anchor)` — rolling 7 days, or from `weekly_reset = "mon 09:00"` in the
  config when set (the account's real reset time is not on disk); a reported weekly `resets_at`
  (§6.5) anchors it when there is one.
- `fraction(used, threshold)` — only when the user configured a threshold.

Thresholds are what the user believes the plan allows, expressed as API-equivalent dollars or
tokens (`[limits] window_5h_usd = 35.0`, `weekly_usd = 300.0`). With none set, the UI shows the
used amount with no percentage. **Calibration**: when a `LimitHit` arrives, the daemon records
how much the window or week had used at that moment and the usage dialog offers it as the
threshold (`press t to use $41.20 as the 5h threshold`). Nothing is changed without that key.

Everywhere an estimate shows, it says so: the header chip reads `5h 62% est`, the dialog
column is titled `estimate`, the README says why. `est.` marks only what stalldeck computes: a
figure an agent reported is never labelled `est.`; it carries its source and age (§6.5.4).

### 6.3 Budgets and alerts

`[budget] daily_usd`, `weekly_usd`, `monthly_usd`, and per project `[budget.project."api"]`.
At 80 % and 100 % of a budget or a threshold the daemon raises one alert (alert log, bell when
enabled, ntfy when configured), with v2's hysteresis idea: re-armed when the period resets.
No budget blocks anything.

The usage limits of the agents themselves (§6.5) are warned of at 80 % and 95 %, built in `src/limits/warn.rs`: once
for each window and share, from a figure that is not stale (§6.5.4), with the hysteresis above for a window whose end
is not known. That a session has hit its limit is stalltop's alert and is not said again.

### 6.4 UI

- Header: `5h 62% est · wk 41% est` (amber from 80 %, red from 100 %), or `5h $12.30` without
  thresholds; hidden below 100 columns. A figure an agent reported reads `5h 62% · wk 41%`
  without `est` (its source and age are in the dialog), and replaces the estimate for that
  window.
- `Ctrl-] u` (and the palette) opens **Usage**: today / 7 days / 30 days; tables by project and
  by model (tokens, cost), a sparkline per day; the 5h and weekly estimates with their window
  start and end, and the last `LimitHit` seen.

### 6.5 Limits dock

#### 6.5.1 Intent, goals, non-goals

**Intent.** With several agents running, the user wants to see, in a corner of the screen, how
much of each account's usage limit is gone and when it comes back, without opening a dialog or
leaving the pane. The header chips and the Usage dialog (§6.4) answer "what did it cost"; the
dock answers "how long can I keep going".

The dock has one entry per agent kind (Claude, Codex, Gemini, agy, opencode), not one per model: limits belong to an
account, and Claude Code's status-line data has no per-model figure **[web]**.

**Goals**
- For every agent kind with a pane open, show what it says of its limits: how much is used and
  when that resets, at the bottom of the sidebar, whenever the sidebar shows.
- Use only local, passive sources: what the agents write to their own files, what Claude Code
  hands to a status-line command, what a pane's screen shows. No network, no credential file.
- Show an agent's own figure as reported, with its source and age; never label it an estimate.
- When nothing is known, say `no data`; never invent a number.
- Cost nothing while idle: no new timer or thread, no wait on an emulator lock.

**Non-goals**
- Per-model quota tables, spend limits and credits, "time to limit" prediction.
- Showing, restyling or replacing the user's own Claude status line (§6.5.5).
- The header chips and the Usage dialog: unchanged here; they read the same data (§6.4).
- Gemini's quota as its server tells it: that needs its login and the network (Q17). What its own
  footer shows is read off the screen (§6.5.15).
- Accounts that no pane or session on this machine uses.

**Anti-goals** (a failure even if it runs)
- A wrong number shown with authority: a stale figure, a quoted message, a mis-read date.
- Changing how the user's Claude looks or behaves without saying so.
- The UI or an agent stalling because of the tap or the screen scan.
- Writing outside the private runtime directory, or reading any credential file.

#### 6.5.2 Approaches

| | What it does | What it gives | Trade-offs | Outcome |
|---|---|---|---|---|
| **A** Read what the agents already leave locally | Codex's session log, the session status stalltop already derives, limit messages on a pane's screen | Codex: both windows with a percentage (shape unverified live, G8). All three: a hit with its reset time. Gemini: the dialog only | Claude shows nothing before it is hit (or near its limit); the screen is a weak source | **Chosen** |
| **B** Tap Claude's status line | Launch `claude` with `--settings` naming a status-line command, our own binary, which keeps the `rate_limits` Claude hands it | Claude's real `used_percentage` and `resets_at` for both windows, the numbers `/usage` shows, while it runs | Changes how `claude` is launched; a managed or higher-precedence `statusLine` wins; the workspace-trust dialog may hide it; the user's own `statusLine` conflicts | **Chosen**, without chaining the user's own line in v1 |
| **C** Ask the provider | Anthropic's usage endpoint with the stored login; Gemini's quota call | Everything, even for an idle account | Reads a credential file and uses the network; private endpoints that can change | **Rejected**: no credential file is read and no network used, not even as a fallback |

**The user's own status line.** The tap could also run the user's `statusLine` and show its output. v1 does not: it
looks for a user or project `statusLine` and, if there is one, leaves that pane untapped with one alert (§6.5.5),
because running two status-line commands means parsing, re-printing and timing someone else's output inside Claude's
redraw (Q15).

#### 6.5.3 What each agent offers

| Agent | Source | What it gives | Checked |
|---|---|---|---|
| Claude | **Tap** (B): the JSON Claude Code pipes to its status-line command | `rate_limits.five_hour` and `.seven_day`, each with `used_percentage` (0–100) and `resets_at` (Unix seconds). Only on Pro, Max and Ultra accounts, only after the first reply of a session; each window can be missing on its own | **[web]** (status-line docs), **[bin]** (field names in 2.1.346); never run against a real Claude (G1) |
| Claude | **Session status**: stalltop's `Status::RateLimited { kind, reset_at }` on the account's sessions, already in every `Update` | A hit: `kind` "5-hour" or "session" → the 5-hour window, "weekly" → the weekly window, at 100 %; other kinds ("monthly spend", …) are not shown in the dock | **[src]** `crates/stalltop/src/model.rs`; the cards already use it |
| Claude | **Screen**: the hit line `You've hit your 5-hour limit · resets 9:10pm (Europe/Rome)`; the banner `You've used 96% of your 5-hour limit · resets 3:10pm (Europe/Rome) · /upgrade to keep using Claude Code` | A hit; the percentage when near the limit | hit line **[local]** (transcripts); banner: seen on screen |
| Codex | **Session log** (`rollout-*.jsonl`): an `event_msg` with `payload.type = "token_count"` and `rate_limits.primary` / `.secondary` = `{used_percent, window_minutes, resets_at}` | Both windows with a percentage, told apart by `window_minutes` (300 = 5 h, 10080 = weekly) | shape from stalltop's test fixture **[src]**; never seen in a real log (G8). The snap package keeps its sessions in `~/snap/codex/current/sessions` **[local]** |
| Codex | Session status (as Claude) and **Screen**: `You've hit your usage limit. … or try again at 3:45 PM.` | A hit with its time | **[src]** fixtures; never seen live |
| agy | **Tap** (§6.5.14): the JSON agy pipes to its status-line command | `quota.<group>-…-5h` and `-weekly`, each with `remaining_fraction` and `reset_time` | field names from third-party status lines **[web]**; `--settings` in `agy --help` **[local]**; never run against a real agy (G10) |
| opencode | **Screen** only (§6.5.16): `You've used today's free messages. They reset at 9:44 PM.` | A hit of the free tier, with its time | text in the installed opencode 2.5.0 binary **[local]**; never seen on screen (G12) |
| Gemini | **Screen**, its footer (§6.5.15): the `quota` column, `12% used` or `limit reached` | The day's percentage, no reset time | layout in the installed Gemini CLI 0.73.0 bundle **[local]**; never seen on screen (G11) |
| Gemini | **Screen**: the dialog `Usage limit reached for all Pro models.` and `Access resets at 3:42 PM PST.` | One fact: limit reached, until a time | strings in the installed Gemini CLI 0.73.0 bundle **[local]**; never seen on screen (G9). Nothing on disk: its quota is fetched live **[local]** |

#### 6.5.4 What a figure is, and which one wins

**A reading** is one figure from one source: `{window, used_pct, resets_at, source, observed_at}`.
The window is `FiveHour`, `Weekly`, `Daily` (Gemini's footer) or `Quota` (a hit whose message names
no window). The source is `StatusLine` (a tap), `Rollout` (Codex's log), `Session` (stalltop's status) or
`Screen` (a message on a pane). `observed_at` is when stalldeck last saw the figure; `resets_at`
can be missing.

**`est.` marks only what stalldeck computes.** The earlier rule, "`est.` on every limit
figure" (§6.1, R8), is narrowed. `block_5h`, `week` and the budgets are stalldeck's own
arithmetic over transcripts and keep `est.`; a reading from any of the four sources is the
agent's own figure: shown without `est.`, with its source and age. A reported reading replaces
the estimate for the same window, and a reported weekly `resets_at` anchors the `week` estimate.
The dock never shows an estimate (with no reading it says `no data`); estimates appear only in
the header chip and the Usage dialog (§6.4), for a window with no surviving reading. A reading
older than 5 minutes is marked stale (its figure is dimmed, and its age, e.g. `14m ago`, takes the
place of the second window and of the reset time where there is no room for all; a hit, which holds
until it ends, keeps the reset time; the one line for all agents only dims): Claude hands over its
numbers only when it redraws its status line, so an idle pane's figure ages.

**Merging is a pure function** `merge(readings, now)`, independent of the order the readings
arrive in, run at draw time with the machine's clock. For each agent and window:
1. Drop a reading whose `resets_at` is not after `now` (that window is over), and one with no
   `resets_at` that is more than 30 minutes old.
2. Drop an implausible one: a `resets_at` further ahead than the window is long plus slack,
   5 h 10 min for `FiveHour`, 1 d 1 h for `Daily`, 7 d 1 h for `Weekly` and `Quota`. This bounds a
   mis-read date.
3. Among the rest that are not from the screen, keep the reading with the latest `resets_at`
   (the newest window). Readings whose `resets_at` are within 2 minutes of each other are the
   same window (messages print minutes only); of those the higher `used_pct` wins (use only
   grows inside a window). Remaining ties go by source (`StatusLine`, `Rollout`, `Session`), then
   by the newest `observed_at`. A reading with no `resets_at` ranks below any with one.
4. A `Screen` reading never wins on its own. It is used when nothing else survives for that
   window, or when it is the same window as the chosen reading (within 2 minutes) and reports
   more use: a Claude hit on screen for the 5-hour window lifts the tap's last 95 % for that
   window to 100 %.
5. `used_pct` is clamped to 0–100; a NaN or infinite value is rejected when the reading is made.

Nothing is remembered about a window that ended: a window with no surviving reading shows `–`,
an agent with a pane and none at all shows `no data`. There is no "reset" state to get wrong; a
limit that has come back simply leaves the dock. A screen reading without a reset (Gemini's footer)
is replaced by the next one found, whose `observed_at` is new, and so lasts 30 minutes past the last
time the pane's output changed with the footer on it. agy's tap has one file for all panes, because
its quota is the account's and its figures can go down: there the newest word wins, not the higher.

#### 6.5.5 The Claude tap (B)

**Mechanism.** Claude Code runs the `command` of its `statusLine` setting, writes a JSON object
to its stdin, and shows what it prints **[web]**. It runs on a new assistant message, `/compact`,
a permission-mode change, a window reaching its reset and similar events, after a 300 ms
debounce; a new trigger cancels a run still going **[web]**. stalldeck points that command at
itself. How Claude runs it (shell, environment, timeout) is only partly documented, so the tap
relies on nothing but stdin, an absolute quoted path and a prompt exit.

**Launch.** For a pane of kind `Claude` only, stalldeck adds `--settings <file>` before the other
arguments. It does so in the two places where the deck starts a pane, `Deck::add_pane_with_args`
and `Deck::respawn`, through one helper they share: the CLI specs, the n/c dialog, `r`, `R`,
resume and `--last` all end in one of them. `Pane::spawn_command` is not changed, so no test that
spawns through it can write into the runtime directory. This is the first argument stalldeck adds
to an agent apart from the resume ones (`Kind::resume_args`). The file is
`<limits dir>/claude-settings.json`, mode 0600, rewritten at each launch because the
executable's path can change after `cargo install`, and holds only
`{"statusLine":{"type":"command","command":"'<exe>' __statusline '<limits dir>'"}}` with `<exe>` =
`std::env::current_exe()` and `<limits dir>` both quoted for `sh` (single quotes, `'` as `'\''`).
The directory travels in the command, so the pane's environment is not touched. A `--settings`
already in the arguments (`--settings X` or `--settings=X`) wins: stalldeck adds nothing.

**The user's own status line.** Before launching, stalldeck looks, read-only, for the
key `statusLine`, and nothing else, in the Claude root's `settings.json` (`CLAUDE_CONFIG_DIR`, else
`~/.claude`; stalldeck resolves this itself, by the same rule as stalltop, so the tap does not
need stalltop), `<pane cwd>/.claude/settings.json` and `<pane cwd>/.claude/settings.local.json`.
The pane's directory may be a hostile repository, so each of these files is read only if
`symlink_metadata` says it is a regular file of at most 1 MiB, opened without following a
symlink and without blocking (a FIFO), and read through a 1 MiB cap
(`platform::read_regular_capped`); anything else counts as absent. This runs in the
daemon, where a blocked open would stall every client. If one has it, that pane is not tapped and the deck
raises one alert ("limits: your Claude status line is set, tap skipped") in the alert log.
`STALLDECK_CLAUDE_TAP=always` taps anyway (replacing the user's line in stalldeck panes only, because
`--settings` outranks the user and project files **[web]**); `never` never taps; the default is `auto` (a
later `[limits] claude_tap` would take the same three values). A managed (enterprise) `statusLine` outranks
`--settings` **[web]** and cannot be detected from here: the dock then says `no data`.

**The command** `stalldeck __statusline [LIMITS_DIR]` is a hidden entry of the same binary,
handled from the raw arguments before clap and before the "stdout is a terminal" refusal. It:
- reads stdin, at most 1 MiB;
- keeps only `session_id` (restricted to `[A-Za-z0-9-]`, 64 characters at most; otherwise it
  writes nothing) and, from `rate_limits`, `five_hour` and `seven_day` with `used_percentage` and
  `resets_at`; everything else (the transcript path, the directory, the model) is dropped and
  never stored or printed;
- writes `<limits dir>/claude/<session_id>.json`:
  `{"v":1,"session":…,"observed_at":…,"five_hour":{"used_pct":…,"resets_at":…},"seven_day":{…}}`,
  a window being `null` when absent. The file is written even when both are, so that "the tap
  runs" can be checked (G1). The write is atomic: a temporary `.<session_id>.tmp` created with
  `create_new`, no symlink following, mode 0600 (on `AlreadyExists` a temporary older than about
  10 s is removed once and the creation retried), then `rename`;
- prints nothing and always exits 0 (a failing status-line command would blank Claude's row, G3);
  it never touches the network, a credential file or the transcript.

`<limits dir>` is the argument the settings file passes; without one (a hand-run command) it is
`STALLDECK_LIMITS_DIR`, else `<runtime dir>/limits` (§4.2), and that same rule is what
the deck uses when it writes the settings file. It is created 0700 with the owner/mode/
not-a-symlink checks of `runtime::ensure_dir`; a directory that fails them is not used and the
tap does nothing (the deck, which checks it first, skips the tap with an alert instead). The deck checks the
directory above it too, since whoever can write there can put another limits directory in its place, with a
settings file that names the program Claude runs: stalldeck's own runtime directory has to pass the same
checks, one the user chose has to be one where no other user can swap a file (as for `--socket`, §4.2). There
is one file per Claude session, so an idle pane's older numbers cannot overwrite a newer pane's; the collector
reads them all and `merge` chooses. The collector deletes files whose `observed_at` is more than 24 hours old
(regular files inside its own directory only, symlinks never followed, that directory and the limits directory
included: either one that is not private is left alone) and ignores names that start with a dot.

The tap is our own binary, started by Claude with the user's privileges: it starts nothing, reads
no transcript and keeps nothing but percentages and times. **No `refreshInterval`**: it
would wake Claude and the tap every N seconds while idle (§4.3, idle CPU); a figure is as fresh as Claude's
last redraw and the age label says so. No `STALLDECK_PANE` either: limits are per account,
not per pane.

**Daemon.** The daemon spawns the agents, so `Hub` makes the launch decision; `STALLDECK_*` stays out
of the client's environment allow-list (Q5), so what the daemon reads is the daemon's own
environment.

#### 6.5.6 The Codex reader (A)

stalltop reports a Codex limit only at 100 % (`limit_hit` **[src]** `providers/codex.rs`), so
stalldeck reads the percentages itself, with stalltop's public pieces and no change to stalltop
(so the reader exists only where stalltop is built, `cfg(stalltop)`, §4.6.8: not on Windows):
`providers::Roots::resolve` for the Codex home (with `--home H` that is `H/.codex` and
`CODEX_HOME` is ignored, so tests with `--home /nonexistent` see nothing), one extra root,
`<home>/snap/codex/current` (the home of Codex's snap package **[local]**), `providers::local_day`
and `providers::codex::day_dir` for the `rollout-*.jsonl` of the last 8 days (a
session is logged under the day it began, and the weekly window is 7 days long), and
`tail::JsonlTail` to read each file incrementally (a half-written last line waits for the next
poll).

Per file the last `token_count` event with `rate_limits` counts. Each of `primary` and
`secondary` becomes a reading by its `window_minutes` (300 → `FiveHour`, 10080 → `Weekly`; any
other value is ignored in v1, not guessed from the name); `observed_at` is the event's
`timestamp`, else the file's mtime. Both windows `null` (API-key login) → no reading. An event whose
`rate_limits.limit_id` is set and is not `codex` counts another limit and is ignored. Codex's
"Heads up, you have less than 25% of your 5h limit left" notice is not parsed in v1.

#### 6.5.7 Messages on the screen (A, secondary)

The weakest source, and the only one for Gemini and opencode. Gemini's footer is §6.5.15 and
opencode's message §6.5.16.

**Where.** On the UI thread after `poll_stats`, for panes of kind Claude, Codex, Gemini or opencode
(never agy or a shell). A pane is scanned only if its screen changed (`Pane::rev()`, a counter the reader bumps
next to `dirty` and a resize bumps too, since it re-wraps and cuts rows; read without any lock)
and at least 1 s after its last scan.
`Pane::try_scan_text(rows)` takes the emulator's lock with `try_lock` (busy lock or exited pane:
skip this round), copies the text out with `Emulator::scan_text` (the last ~200 history rows and
the screen; wide-character spacers skipped, control characters as spaces, trailing blanks
trimmed, a newline after each row unless it is soft-wrapped, so wrapped messages come back
joined), drops the lock, and only then matches. (An existing hazard, not a new one: `ui/mod.rs`
already waits for every pane's lock on each draw, so a pane flooded with output can already stall
the UI; the scan must not add to it.)

**What counts.**
- The pane's own agent decides which messages are read: "You've hit your" opens both Claude's
  and Codex's text.
- The last occurrence in the scanned text, after removing the `│` of bordered dialogs.
- A match is rejected when the character before it is a quote (`"`, `'`, `` ` ``) or its row
  starts with `>` (a quote or an echoed prompt). `> the CLI prints "You've hit your 5-hour limit"
  when the quota ends` must not match.
- If `Usage limit reset` appears after a hit in the same text, the hit is ignored (the limit is
  over).
- Claude: `You've hit your {5-hour|weekly} limit · resets <time> (<IANA zone>)`, read with
  stalltop's `limits::parse_limit(text, seen_at)` (so only where stalltop is built,
  `cfg(stalltop)`, §4.6.8). The near-limit banner
  `You've used N% of your {5-hour|weekly} limit · resets …` becomes a reading of N %: the
  sentence `You've hit your … limit · resets …` is rebuilt from the banner's own words and only
  the instant is read back.
- Codex: `You've hit your usage limit.` with `or try again at <time>.`; Gemini:
  `Usage limit reached for …` with `Access resets at <time>.`. Both are `Quota` readings: neither message says
  which window ended (and Gemini has no 5-hour or weekly window), so each is shown as a hit on the agent, not
  on a row (§6.5.9). A time without a zone is the machine's local time, a time without a date means its next
  occurrence (opencode's is the exception, §6.5.16), and Gemini's zone abbreviation is ignored.
- A message without a reset time is ignored (the card already says `limited`), and so is a reset
  time in the past.
- A hit is a reading of 100 %. A later scan that finds the same reading keeps its first
  `observed_at`. The deck keeps what it found (at most 8 per agent kind), because Gemini's dialog
  goes away once answered while the limit stays; `merge` drops each when its window is over.

No new crate: matching is plain string search, as in stalltop.

#### 6.5.8 Where it runs

- **First, in one process.** `limits::Collector` runs on the existing stats
  thread right after `collect`, at the existing interval (1 s by default): it reads the tap
  files that changed, the Codex logs (incrementally) and derives `Session` readings from
  `Update.sessions`, and returns them as `Update.limits`. A panic in it is caught
  (`catch_unwind`) and costs only that update. No new thread or timer. The screen scan runs on
  the UI thread (§6.5.7) and its readings live on the `Deck`; `merge` runs at draw time.
- **With the daemon.** The collector and the scan move into the daemon's hub, which owns the stats
  thread and the emulators. It sends the merged `Limits(LimitsView)` (latest-wins like `Stats`,
  in the first message set); a client only draws. The tap files and the launch change stay as they
  are. Protocol 2.2 added agy, opencode and the daily window. A peer of 2.1 is sent the message
  without them, since postcard cannot skip a variant it does not know; a client that cannot decode a
  `Limits` message shows nothing from it and keeps its connection.

#### 6.5.9 What it looks like

At the bottom of the sidebar (32 columns, 30 inside), one entry per agent kind that has a pane
open, in the order of their panes' kinds (Claude, Codex, Gemini, agy, opencode), with `no data` where
nothing is known. The dock uses all 30 inner columns, the first of them
a blank margin as below; no line it builds is wider than 30 (the cards use 28 because of
their own padding):

```
 ─ limits ──────────────────
 claude  5h ███░ 62% 1h40m
         wk ██░░ 41% Wed 09:00
 codex   5h █░░░ 12% 3h05m
         wk ░░░░  3% Sun 18:00
 gemini  limit reached · 2h07m
```

- The number of rows for a kind is fixed (Claude 2, Codex 2, Gemini 1), so the dock's height
  depends on which kinds are present, never on the data. A window with no reading shows `–`; an
  agent with none at all shows `no data` on its first row.
- A `Quota` reading (a Codex or Gemini hit) replaces the agent's first row with
  `limit reached · <reset>`; Codex's second row stays as the log reports it.
- Colour by value: a row's colour is the theme's fill colour (good below 60 %, warn
  below 85 %, else bad, the `theme::fill` rule) for the **rounded percentage it prints**, so
  `85%` is never drawn in the warn colour; a hit is a 100 % reading in `bad`. The bar has its own
  glyphs, `█` filled and `░` empty, at least 3 cells (`GAUGE_MIN_DOCK`; the cards' minimum is
  4), and not the cards' `theme::gauge`, which colours each cell by its position and draws empty
  cells as `─`. The lines are built by a pure function that takes the `&Theme` to use, so a test
  can build them in any palette. Without colour (`Mono`, `NO_COLOR`): bold from 85 % and `!` at
  100 %.
- Reset text: under 24 h a countdown (`1h40m`, `35m`), later the weekday and time (`Wed 09:00`),
  on a 24-hour local clock (Claude prints 12-hour times).
- The dock ignores the mouse.

**Cards first.** The dock takes the rows the cards leave free, in three forms:

| Free rows under the last card | Dock |
|---|---|
| at least 1 + the rows of the kinds present (6 at most) | the full form above |
| at least the number of kinds present | one line per kind, its most-used window: `claude  5h 62% 1h40m` |
| at least 1 | one line: `cl 62% · cx 12% · ge –` (highest window of each agent, `!` at a hit) |
| none, or the cards overflow ("+N more"), or the sidebar is hidden (below 84 columns or toggled off), or no agent pane | hidden |

Free rows are scarce: on a 24-row terminal three agent cards leave one row, so the dock is its
one-line form; with Claude, Codex and Gemini panes the full form needs about 29 rows.
Shrinking the cards to make room would change a design that works, so it is not done. "Free
rows" are the sidebar's height minus the bottom of the last card, counted after the cards have
chosen between their full and compact forms, and 0 when the `+N more` line is drawn. That makes
the ladder jump: at 22 sidebar rows, three agent cards in full form leave 1 row (one line), and
a fourth pane turns every card compact and leaves about 10 (the full dock). The jump is
accepted: it follows the cards, which keep their own rule.

#### 6.5.10 Tests

None starts a real agent, touches the network or reads the real `~/.claude`.
- Pure, in `limits/*`: `merge` (later window wins; same window, higher use; order independence
  over every ordering of a small set; expired; no-reset expiry; implausible; clamping;
  non-finite; screen alone, screen lifting, screen never winning), `age_label`, `reset_label`;
  the tap's payload parser (the docs' example payload, missing or partial `rate_limits`,
  garbage, over 1 MiB, session-id sanitising) and its state files (modes 0600 and 0700, symlink
  not followed, torn temporary ignored, old files swept); the Codex reader on the fixture shape in
  a temporary `--home` (classification by minutes, null windows, last event only, snap root, torn
  line, yesterday's file); the screen matchers (the verbatim lines of §6.5.3, the quoted
  negative, stale, wrapped, boxed and wrong-agent cases).
- `emu.rs`: `scan_text` through `Emulator::new` and `feed` (joined wrapped lines, wide
  characters, an overwritten row, history).
- `pty.rs`: `rev` changes when a real `/bin/sh` prints; `try_scan_text` while the lock is held,
  on an exited pane, and on a normal one.
- The launch decision, pure and given its directories as arguments (no process-wide
  environment in the tests): `--settings` first, resume arguments kept, a user's `--settings`
  wins, a user's `statusLine` disables the tap and says why, the three `STALLDECK_CLAUDE_TAP`
  modes, an unusable limits directory, other kinds untouched. `Deck`'s helper turns the reason
  into one alert.
- `tests/tap_launch.rs` runs the real binary in a pty with a fake `claude` shell script on a
  `PATH` set for that child only (it records its arguments and exits), a temporary runtime
  directory and `--home /nonexistent`; it then runs the command found in the settings file the
  fake received, with a sample payload on stdin, and finds the state file.
- `tests/statusline.rs` runs the real binary (`__statusline`) with a limits directory in a
  temporary directory: stdin to file; garbage in → exit 0, no file, empty stdout.
- Stats thread: the update carries limits from fixtures; a panicking collector does not kill the
  thread; the scan runs at most once a second per pane and never on a shell pane or an unchanged
  one.
- `tests/ui.rs`: dock geometry (bottom of the sidebar; the three forms; hidden without free
  rows, with overflowing cards, without a sidebar, with only shells; the existing geometry tests
  unchanged) and drawn text (rows, `no data`, `–`, a hit, age, no `est` on a reported figure,
  expired readings not drawn).
- `ui::limits::tests`, on the pure line builder with `Theme::build` (the theme in `tests/ui.rs`
  is one per process, so a Mono test there would decide it for every other test): Mono
  severity, the colour at 59, 60, 84, 84.6 and 85 %, and the width of every line at 30 and 28
  columns, with CJK and combining characters (on screen the sidebar would clip an overflow, so
  only the builder can show one).

#### 6.5.11 Unverified: to check by hand

None of this has been run against a real Claude Code, Codex or Gemini CLI: the tests never start
them (§12). This is what to look at by hand.
- **G1** The tap runs: start a Claude pane on a Pro or Max account and send one message; a file
  appears in `<limits dir>/claude/` with both windows. If not, the dock says `no data` and
  nothing else is wrong.
- **G2** The numbers match: Claude's row against `/usage` and the near-limit banner; Codex's
  against `/status`.
- **G3** No change in the Claude pane: the tap prints nothing, and what Claude does with an empty
  status line (a blank row kept, or the row removed) is not documented; check that the prompt
  does not move and no stray row appears.
- **G4** Workspace trust: the status line may not run until the folder is trusted, and a
  `--settings` exemption is not documented **[web]**. Before that the dock says `no data`;
  check on a new folder.
- **G5** Restarted and resumed panes (`r`, `R`, `--last`) are tapped too.
- **G6** Precedence: with a throwaway `CLAUDE_CONFIG_DIR` that has a `statusLine`, stalldeck
  skips the tap and alerts once; with `STALLDECK_CLAUDE_TAP=always` the tap replaces it in that
  pane only (inference from the precedence list **[web]**).
- **G7** With Claude's vim mode, its indicator still shows with the tap on
  (inference).
- **G8** Codex: the first real `token_count` carries `rate_limits` shaped as the fixture says
  (`window_minutes` 300 and 10080, `resets_at` in seconds), and the snap directory is read.
- **G9** Gemini: on a real quota stop, the dialog's words, the time and its zone are as the
  bundle says.
- **G10** agy: a pane starts with `--settings`, its own status line still shows, `<limits
  dir>/agy/quota.json` appears after an answer and its figures match `/usage`.
- **G11** Gemini: with a pane wide enough for the footer's `quota` item, the row shows the same
  figure.
- **G12** opencode: at the free limit, the row says so, with the time on the screen.

#### 6.5.12 Details left open

Glyphs and exact strings (gauge cells, separators, the hit row: `claude  LIMIT HIT · back 15:10`
would be 31 columns, so cut at 30); the gauge width (it shrinks, to a minimum of 3 cells, to fit
30 columns); where the age shows in the full form (for example the empty left cell of an agent's
second row); percent rounding (proposal: round down, so `100%` always means reached); how much of
a large Codex log the first read takes (for example its last 256 KiB); the number of scanned
history rows (about 200 proposed); file names inside the limits directory; the exact stale (5
min) and expiry (30 min) constants.

#### 6.5.13 In short

1. One entry per agent, not per model.
2. The user's own `statusLine` is skipped with an alert, not chained (Q15).
3. `est.` marks only what stalldeck computes; reported figures carry source and age.
4. Merge: the newest window wins; within 2 minutes the higher use wins; a screen reading never
   wins alone; plausibility bounds of 5 h 10 min and 7 d 1 h.
5. From stalltop's status: "5-hour" and "session" mean the 5-hour window, "weekly" the weekly
   one; other kinds are not shown.
6. Screen messages without a reset time are ignored; Codex's and Gemini's hits are `Quota`
   readings (shown as a hit on the agent, not on a row); Codex's "heads up" notice is not parsed.
7. Cards first, the dock takes what is left, in three forms, and ignores the mouse (Q16).
8. A 24-hour local clock for reset times.
9. No `refreshInterval`, no `STALLDECK_PANE`.
10. Stale after 5 minutes; a reading without a reset expires after 30; tap files are swept after
    24 hours.

#### 6.5.14 The agy tap

`agy` panes are started as `agy --settings <limits dir>/agy-settings.json …`, by the same rules as
Claude's (§6.5.5): a `--settings` (or `-settings`) of the user's wins; a `statusLine` in
`~/.gemini/antigravity-cli/settings.json` (under `--home` when given) leaves the pane untapped with one
alert; `STALLDECK_AGY_TAP` is `auto`, `always` or `never`; the limits directory must be private. The
file is `{"statusLine":{"type":"command","command":"'<exe>' __statusline --agy '<dir>'",
"stack_with_default":true}}`: the last key keeps agy's own line on screen, and the command prints
nothing.

The command takes `quota`, `model` and `session_id` from the payload and nothing else (it also names the
account's address, the conversation and paths). Buckets are named after the model group that counts them:
`3p` for Claude and GPT, `gemini` for Gemini. Of each group the most used bucket of each window is taken;
a disabled bucket, one without `remaining_fraction` in 0 to 1 or with an unreadable `reset_time` gives no
figure. A payload with no quota leaves everything as it was.

agy runs the command on any change of a pane and may send the quota it had cached, and use can go down,
so neither the last writer nor the higher figure is right. Each conversation has its own file,
`<limits dir>/agy/c<hash of its id>.json`, replaced atomically, mode 0600:
`{"v":1,"in_use":…,"groups":[{"observed_at":…,"figures":…},…]}`, where `in_use` is the group of the
pane's model (null when that cannot be told). A group's `observed_at` moves only when that
conversation's figures or reset times for it change. A conversation seen for the first time takes the time
at which the same figures were already told, and before its first conversation (an empty `session_id`) a
file is named by its figures. Reading takes, of each group that some file has in use, the figure that
changed last, and of the two groups the more used one; the row does not say which group it is. A file not
written for 8 days is removed.

#### 6.5.15 Gemini's footer

The footer is columns, each a header over a value, at least two blanks apart; `quota` is among the
default items and says `N% used` or `limit reached` of the daily quota. It is read from the last two
rows of the pane's text: the header row must have `quota` and also `/model` or `workspace
(/directory)`; the value must begin in the screen column where `quota` begins, or, when `quota` is the
last column (which Gemini aligns right), be the last value and end where the header ends. The column
decides because `context` beside it is worded alike. The last two rows only, so that a table in an
answer, further up, is never read; anything Gemini draws under the footer hides it until it is gone.
The reading is `Daily`, has no reset time (the footer shows none) and does not take part in the
"seen before" rule below.

Gemini asks for its quota at start-up and after a reply, and the footer is drawn again on any change of
the screen, so a figure read again says nothing new. The hub keeps one per pane and moves its
`observed_at` only when the figure changes, or to the time of the last reply of the pane's session
(not when a second Gemini pane is in the same folder, whose chat may be the one linked). The quota is per
model, so the list shows the most used of the panes' figures that are still under 30 minutes old.

#### 6.5.16 opencode's message

At the free tier's limit opencode 2.5.0 draws in the session `You've used today's free messages.
They reset at <time>.` and under it `Upgrade to OpenCode Go → /connect · Switch model → /models`. All three
parts are required, the last in whole (a narrow pane wraps it), the first with only blanks before it on its
row (the user's own words are drawn behind a border). An answer can quote all of it with the same indent, so
what follows is checked too: nothing, or a blank row and the row with the agent's and model's names (` · `,
in the message's column), which opencode draws with a blank row under an error and none under an answer
(read in the installed binary, never seen on screen). An answer that ends with the quote is refused by that
blank row alone. A later such names row means the session has gone on: the message is not read, and the
reading that pane's screen gave before is dropped (unless another pane gave it too). Rows that begin far to
the right are the sidebar's.

The time is what the machine's locale writes, `9:44 PM` or `21:44`, alone when it is the same day and
with ` · <date>` otherwise; a date is read as D/M/Y, M/D/Y or Y-M-D, whichever lands within the next
week. A time without a date that has passed is over, not tomorrow's: it is remembered with the other
readings already seen, so that the same words the next day are not taken for a new hit. The reading
is `Quota` at 100 %. The free limit is per model, which the dock does not tell.

## 7. Git per pane, worktrees

- The daemon's git thread, every 5 s while a client is attached (and right after a session's
  `Edit`/`Write` tool event), for each distinct pane directory: `git -C DIR rev-parse
  --show-toplevel`, then `git status --porcelain=v2 --branch -z` and `git diff --shortstat HEAD`,
  with `GIT_OPTIONAL_LOCKS=0`, a 2 s timeout, and `kill` on timeout. Output on the format
  checked on git 2.51.0 (`# branch.oid`, `# branch.head`) **[src: ran it]**.
- **A repository's own config runs nothing (R27).** git honours the repository's
  `.git/config`, and `core.fsmonitor` there names a command that `status` and `diff` run
  (githooks(5) **[web]**). A planted or copied `.git`, or a config an agent wrote, would then run
  a program in the daemon every 5 s, outside every agent's permission prompts. So `run_git`
  always passes `-c core.fsmonitor=false -c core.pager=cat -c diff.external=` before the
  subcommand, `--no-optional-locks` as well as the variable, `--no-ext-diff --no-textconv` on
  `diff`, and sets `GIT_TERMINAL_PROMPT=0`.
- `GitView { branch, upstream_ahead_behind, staged, modified, untracked, conflicted, insertions,
  deletions, worktree: bool }` per pane. The card shows `⎇ feat/x · 3M 1? +40 −12`; the
  inspector lists the changed files.
- **Worktree, only on request**: `Ctrl-] W` (or the palette) on a pane in a repository opens a
  dialog with a branch name (`deck/<project>-<n>` typed in) and a path (`../<repo>-<branch>`),
  then a confirmation that shows the exact command `git -C <top> worktree add -b <branch>
  <path>` and says that the repository's hooks (`post-checkout`) run with it; `y` runs it and
  opens a new pane of the same kind in the new directory. Never
  `--force`. Removing a worktree is a palette action with the same confirmation and
  `git worktree remove <path>` (no `--force`; a dirty tree makes git refuse, and the error is
  shown). Nothing else in stalldeck ever creates or removes a worktree.

## 8. Broadcast and search

### 8.1 Broadcast

- Marking: `Ctrl-] m` toggles a mark on the focused pane (a `●` in its tab and border); the
  palette can mark by name. There is no "all panes" shortcut.
- `Ctrl-] B` with at least two marked panes opens a confirmation listing each target
  (`2 claude · api`, `4 shell · logs`); `y` arms broadcast and the daemon answers
  `BroadcastArmed { token }`.
- While armed: a red header bar `BROADCAST → 2 claude·api, 4 shell·logs   Esc stops`, red
  borders on the targets, footer mode `BROADCAST` in red. Every key goes to every target. A
  paste asks again, showing its size and first line. `Esc` (or the prefix then anything) ends
  it; so does a target exiting (the bar says which) or detaching.
- The daemon refuses a `Broadcast` whose token is unknown or whose targets differ from the
  armed set, so a client bug cannot widen it.

### 8.2 Search

Built for the focused pane (2.4). Search over all panes, with a dialog of hits, is not.

- `Ctrl-] /`, or `/` in scroll mode, opens a search line in the footer; `Enter` sends
  `Mark { pane, op: Find { pattern, older } }` and the answer is `Found { pane, at, of }`. `n` or `↑` asks for the
  older match and `N` or `↓` for the newer one, round at the ends; `/` searches anew; `Esc`, `q` or `Enter` sends
  `Clear` and the view goes back to the live screen. A new pattern starts from the bottom of what the view shows.
- The daemon runs `RegexSearch` over the history and the screen with every special character escaped, so the text
  is looked for as typed, also across a wrapped line; case counts once a capital is typed. At most 10,000 matches,
  the newest, and 1 KiB of pattern. The emulator is held for one whole search (5,000 lines by
  default), which a step to the next match through unchanged text does not repeat.
- The match is marked by inverting its cells in that client's frames: no client has to know of marks, and the
  others see none. While there is one the view is pinned to its line and does not move with new output; a match
  outside the view comes to its middle. A resize, or the program changing screens, drops the marks; a
  client whose view they held is told (`Unmarked`), starts them anew where its mode still needs them, and keeps the
  keys meanwhile.

### 8.3 Selection and copy

Built for the focused pane (2.4).

- The daemon selects, as it searches: it has the text of the history, and it knows which lines are wrapped. A
  selection is a cursor and an anchor among the marks of one client (`Mark { pane, op }`), painted inverted into
  that client's frames. `Copy` returns `Copied { pane, text, cut }`: wrapped lines joined, blanks at the end of a
  line left out, no control character but tab and line feed, at most 1 MiB.
- **Keys.** `Ctrl-] v`, or `v` in scroll mode or at a match, is copy mode: `Cursor` puts a cursor on the match, else
  on the program's cursor, else at the bottom of the view; arrows and `hjkl`, `w b`, `0 $`, `PgUp PgDn`, `g G` move
  it (`Move`); `v` or `Space` selects by cells and `V` by lines (`Select`); `y` or `Enter` copies the selection, or
  the cursor's line, and leaves; `Esc` stops selecting and then leaves; `/`, `n`, `N` search from the cursor. The
  view is held while the mode lasts, and leaving it goes back to the live screen.
- **Mouse.** A drag on a pane's screen is `Press { row, col, unit }`, `Drag { row, col }` for each cell and `Copy`
  on release; two clicks on a cell within 500 ms take a word, three a line; one click selects nothing. A row above or
  below the view moves it that far. The view is held only while the button is down: afterwards it follows as
  before, or stays where the drag brought it, and the mark stays on its text until the next key or click.
  `Shift` leaves the mouse to the terminal. No click reaches a program.
- **Clipboard.** The window stores a mouse selection as the primary selection, for the middle button, and
  `Ctrl+Shift+C` puts it on the clipboard; what the keys copy goes to the clipboard at once. A terminal client
  writes `OSC 52`, and where `WAYLAND_DISPLAY` is set, `wl-copy` is on the `PATH` and the session is not SSH's, it
  runs `wl-copy` as well: VTE (measured: 0.80.3) ignores `OSC 52`. Where neither can work, the footer says so.
- A daemon from before 2.4 is never sent `Mark`: the footer says that it is too old, and the window selects in the
  cells it shows, as before.

## 9. Workspaces and command palette

### 9.1 Workspaces

A workspace is a named set of panes, usually one project: `{ version: 2, name, panes: [...],
focus, grid, sidebar }`, files in `$XDG_CONFIG_HOME/stalldeck/workspaces/`. The daemon can hold
several; a client shows one at a time; tabs list the current workspace's panes, with the other
workspaces as a count (`+2 ws`) that the palette switches between. Alerts from another
workspace still reach the header (`▲ 1` with the workspace name in the footer). v2 layout files
(`version: 1`) load as a workspace named after the file. `stalldeck -w NAME` attaches showing
that workspace, creating it from the file if the daemon does not have it.

### 9.2 Command palette

`Ctrl-K` (outside the prefix: a key the agents do not use? **unverified** for every agent —
Q2) or `Ctrl-] :` opens a fuzzy list of every action, pane, workspace, recent directory and
search: `nucleo-matcher` scores, the dialog shows the best 12 with the matched characters
bold. Every action of the prefix map is in it, with its key shown, so the palette also teaches
the keys. Actions that change things (close, kill-server, worktree, broadcast) still go
through their confirmation.

## 10. Optional, later

### 10.1 ntfy

Off unless `[notify.ntfy] url = "https://ntfy.sh/<topic>"` is set (token, when needed, read
from an environment variable named in the config, never stored in it). When an agent needs the
user or hits a limit, and no client is attached or the user has been idle for `idle_after`
(default 120 s), the daemon runs `curl` (no shell) with only `-fsS -K -` and the
`--max-time 10 --proto =https --max-redirs 0` options on its command line, and writes the URL,
the `Title` header, the `Authorization` header when there is a token, and the body as
`data-raw` into curl's standard input as a config. Nothing secret and no user text is
then in the process list, where another local user could read a token for up to 10 s, and a
text that starts with `@` is never read as a file name (which `-d` would do). An `http://` or
other non-`https` URL in the config is refused with a message. Control characters are stripped
from the title and the body, and both are capped (title 200 bytes, body 2 KiB). The text is the
alert's title and project only; the agent's question is not sent unless
`include_detail = true`, and the project is left out with `include_project = false`. At most one
message per pane per minute. This is the only network traffic stalldeck can make, and the
README says so, adding that an ntfy topic is public to anyone who knows its name.

### 10.2 Prompt queue

Per pane, a list of prompts the user typed into a dialog (`Ctrl-] Q`). Off by default; enabled
per pane. The daemon types the next one, followed by Enter, only when: the pane is a Claude
pane, its linked session's status is idle (not working, not needs-you, not rate-limited) for
at least 10 s, and the screen has not changed for 5 s. Gemini and Codex do not expose a
needs-you state through stalltop (v2 risk list), so they are excluded until they do. The card
shows `queue 2`; the alert log records each delivery.

### 10.3 End-of-day summary

`Ctrl-] E` or `stalldeck summary [--date D]`: per project, sessions, active time, tokens, cost,
files written (from stalltop's `files_touched`), commits made that day (`git log --since`),
budgets and estimate peaks. Shown in a dialog; `--markdown` prints it for pasting elsewhere.
Nothing is written to disk unless `--out FILE` is given.

### 10.4 Tray client and an «app»

A terminal program stays a terminal program: it is a tool for people who live in a terminal, it
works over SSH, and it is the same thing on three systems. A GUI terminal of its own would need
its own font rendering, input methods, selection, clipboard and accessibility, which is a
project as large as the rest of v3, and it would give up the "any terminal, any SSH session"
property. So the ladder is:

1. **Packaging and a launcher (cheap, useful now).** A `.desktop` entry on Linux, a Windows
   Terminal profile on Windows and a `.command` file on macOS, each opening the user's terminal
   with `stalldeck`; release binaries built by CI per system. Binaries are unsigned (signing
   needs paid developer accounts and is out of scope), so macOS Gatekeeper and Windows
   SmartScreen warn on first run, and the README says how to get past it.
2. **A read-only tray or menu-bar client, after the daemon exists.** The daemon already streams
   `Stats`, `Limits` and `Alert` over the endpoint of §4.2/§4.6.2; a small second binary shows
   the dock's figures, a badge for "needs you" and a click that opens the terminal. It sends
   nothing but `Hello` and `Attach` as a read-only client. Linux caveat: GNOME hides tray icons
   unless an AppIndicator extension is installed.
3. **A full GUI client.** The wire protocol sends structured rows,
   not ANSI (§4.4), so such a client is possible without changing the core. This is what was built, as
   `stalldeck-app` (`gui/`): the same deck and drawing code, with its own letters, keyboard, mouse and clipboard.

## 11. Spike results (de-risking)

All three ran on Linux (rustc 1.99.1, release builds); nothing from them is committed.

1. **alacritty_terminal as a library** (`alacritty_terminal 0.26.0` + `portable-pty 0.9.0`):
   real PTY output fed through `Processor::advance`; reflow 40→80→20 columns re-wrapped a
   70-character line; `Term`/`Processor` are `Send`; queries answered through `PtyWrite`
   (exact replies in §3.1); `OSC 11 ?` arrives as `ColorRequest(257)`; kitty flags pushed;
   regex search over history found the hit at `Line(-197)` and 111 matches in ~1 ms;
   a `CSI ?2026h` update stayed invisible until `stop_sync`; 70 MB/s versus 21 MB/s for vt100.
   A full grid with 10 000 history lines serialized with serde to 174 MB of JSON: the grid
   itself must never be the wire format.
2. **Daemon round trip** (`postcard` 1.2 framing over a Unix socket, a daemon started with
   `setsid` + `/dev/null` stdio, an alacritty `Term` per PTY): key → PTY echo → frame received,
   200 round trips, median 43 µs, p99 270 µs, max 1.07 ms; socket `0600`, directory `0700`;
   a client on its own PTY was killed by `SIGHUP` when that PTY closed while the daemon and
   the agent stayed alive; a second client re-attached and saw the previous output; daemon CPU
   with no client over 3 s: 0 ticks; a shutdown message ended the daemon and its agent.
3. **Frame cost**: a 200×60 coloured screen as style runs, postcard-encoded: 14.4 KB, 161 µs
   to build and encode; after typing 5 characters only 2 rows changed (443 bytes).

Not spiked, and therefore unverified: a real Claude Code, Gemini CLI or Codex session inside
`alacritty_terminal` (tests must not start them, §13 R2);
`File::lock` races between two autostarting clients; the `SO_PEERCRED` refusal of another uid;
scanning seven days of real transcripts (time and memory). Nothing at all ran on macOS or
Windows (§4.6): ConPTY with the three agents, the named pipe's access list and the client's
check of its server, the Job Object kill, the console handler, `select` on a macOS tty, the
104-byte macOS socket path, the `.cmd` shims and the tap command's quoting. §4.6.9 lists who
checks what.

## 12. Testing

- Unit tests next to the code, as v2. New pure modules (`frame`, `proto` codec, `usage`
  windows and budgets, `git` porcelain parser, `palette` ranking, broadcast arming) are tested
  without processes.
- `emu.rs` tests feed bytes directly (no PTY): queries, colour requests, reflow, wide
  characters, sync flush, search, kitty flags.
- `pty.rs` keeps its real-`/bin/sh` tests and adds `long_line_reflows_on_resize`.
- Daemon tests start an in-process daemon on a socket in a fresh temp dir
  (`--socket`/`STALLDECK_SOCKET`), never the user's, with real shells: attach, frames, detach
  and re-attach, two clients, resize policy, bad frames closing the connection, wrong proto
  major refused, shutdown ending every thread. Every in-process daemon is stopped by
  `Daemon::shutdown()` at the end of its test. The two tests that measure a process (idle CPU,
  memory of a slow client) run the real `stalldeck __daemon` as a child and measure it by pid
  (CPU time as a `Duration`, the current resident size in bytes), each alone in its own test
  binary, because a libtest binary runs its tests on parallel threads and a peak resident size
  never goes down.
- `tests/ui.rs` keeps rendering whole frames into `TestBackend`, now from a client `Deck`
  attached to an in-process daemon, through the harness of §4.5. Style (colour, bold) is tested
  on pure line builders with `Theme::build`, not through `tests/ui.rs`, whose theme is one per
  process.
- `tests/signals.rs` runs the real binary: signals restore the terminal; closing the client's
  PTY leaves the daemon and its shell alive; `kill-server` ends them; no orphan spins.
- No test starts a real `claude`, `gemini` or `codex`, or touches the network, or the user's
  real `~/.claude` (usage tests use fixtures; the stalltop `home` override, as v2). The limits
  dock (§6.5.10) follows the same rule: its tests use a fake `claude` shell script on a `PATH` set
  for a child process only, fixture payloads and the project's own binary
  (`stalldeck __statusline`, §6.5.5), never the real agents and never the process-wide
  environment.
- **Platforms (§4.6).** CI runs `cargo fmt --check`, `cargo clippy --all-targets -- -D
  warnings` and `cargo test` on Linux, there also with
  `--no-default-features`; macOS and Windows join when they work.
  The test helpers do not name a system: the shell comes from one `shell()`
  (`platform::testing::shell()` for unit tests, `common::shell()` for `tests/`: `/bin/sh` on
  Unix, `cmd.exe` on Windows) and a script from `script(unix, windows)`, which answers `None`
  where a test has no Windows twin; paths from `std::env::temp_dir()`; and a socket or pipe
  name is random per test (`endpoint()`, whose whole path stays under 90 bytes so that macOS's
  long temporary directory cannot push it over the limit). Tests that check Unix behaviour (process groups,
  `SIGHUP`, `0700`/`0600` modes, `SO_PEERCRED`) are `#[cfg(unix)]`, each to get a Windows twin where the
  behaviour has an equivalent (a Job Object kills the tree; the pipe refuses a second instance of its name). A
  unit test fails when `cfg(unix)`, `cfg(windows)`, `cfg(target_os` (also inside `cfg_attr(`), `libc::`,
  `signal_hook`, `windows_sys`, `interprocess::os` or a path starting `std::os::` appears under `src/` outside
  `src/platform/`, or `cfg(stalltop)` outside the modules of §4.6.8 (§4.6.1). CI proves that a system builds
  and that the tests pass; it proves nothing about real agents: that is the hand-check list of §4.6.9.

## 13. Risks

| # | Risk | Likelihood / impact | Mitigation |
|---|---|---|---|
| R1 | `alacritty_terminal` is 0.x; its API changes between minors (Zed carries a fork) | high / medium | exact pin `=0.26.0`; only `emu.rs` imports it; upgrade = one file + its tests |
| R2 | The agents' TUIs behave differently under the new emulator (sync updates, colour queries, kitty keys) — not testable automatically | medium / high | checks by hand on the real Claude Code, Gemini CLI and Codex; kitty stays off; `--emulator vt100` is **not** kept (two code paths) |
| R3 | A daemon crash loses every running agent (PTY masters close); a panic under the `Hub` lock leaves a daemon that is up but serves nothing | low / high | `catch_unwind` per client; a poisoned `Hub` lock recovered and logged, nothing slow under it (§4.1); no `unwrap` on socket input; `last` saved on every change (the costs of closed panes are lost); `--last --resume`; leftover pids reported, checked by start time |
| R4 | Old daemon, new client after an upgrade | certain over time / low | proto major check with a clear message; minor-compatible additions |
| R5 | Daemon environment differs from the shell the user is in (PATH, venv, agent auth) | medium / medium | client sends cwd + allow-listed env with each new pane (Q5) |
| R6 | Memory: 24 B per cell, history grows to `history × cols` per pane | medium / low | default 5 000 lines; configurable; `ls` shows each pane's history size |
| R7 | Search or frame building holding an emulator lock starves the reader | medium / medium | searches bounded to ~1 000 lines per lock; frames built from one lock per pane per send |
| R8 | Limit estimates are wrong and users trust them | high / medium | `est.` on every figure stalldeck computes (a figure an agent reported is not an estimate and is shown with its source and age, §6.5.4); thresholds only from the user; calibration from real `LimitHit`s; README explains |
| R9 | Broadcast sends something to the wrong agent | low / high | explicit marks, confirmation token checked by the daemon, red banner, paste re-confirmation, never "all" |
| R10 | Prompt queue types into a permission prompt | medium / high | off by default, Claude only, idle-for-10 s + quiet screen; optional |
| R11 | Git status interferes with an agent's own git commands | low / medium | `GIT_OPTIONAL_LOCKS=0` and `--no-optional-locks`, read-only commands, timeouts (and R27) |
| R13 | Two clients at different sizes make a pane reflow back and forth | medium / low | "last input wins" size policy; no resize on mere focus |
| R14 | Licences: Apache-2.0 (`alacritty_terminal`), MPL-2.0 (`nucleo-matcher`) in an MIT project | low / low | both permit it; ship their licence texts; no modification of MPL files |
| R15 | The Claude tap (`--settings` with a `statusLine`) changes how `claude` starts: a managed or higher-precedence `statusLine` overrides it, the workspace-trust dialog may hide it, a user's own `statusLine` could be replaced | medium / medium | the tap is skipped, with one alert, when a user or project `statusLine` is found; `STALLDECK_CLAUDE_TAP=never` turns it off; the dock says `no data` instead of guessing; the by-hand checks G1–G7 of §6.5.11 |
| R16 | A limit message on screen is a false positive (quoted in a diff, a log, a chat) or is mis-parsed (wrong date) and lights the dock | medium / medium | only non-shell panes; the last occurrence; the parsed reset must be in the future and within the window's length; ignored when a "limit reset" line follows; quoted lines and `>` rows rejected; negative fixtures; the screen is the weakest source and never beats another one on its own (§6.5.4) |
| R17 | Claude Code changes the status-line JSON (`rate_limits`) or Codex changes its log shape | medium / low | tolerant parsers (unknown fields ignored, each window optional); the tap file is written even with no windows so a silent break shows as `no data` and fails gate G1; the format is versioned (`"v": 1`) |
| R18 | On macOS `poll(2)` on a tty or a pty is unreliable: `wait_tty` could read `POLLNVAL` as "terminal gone" and quit at start-up, or miss a hang-up (§4.6.4) | medium / high on macOS | `select` plus `FIONREAD` on macOS, `poll` only in the Linux code; the PTY reader no longer polls (§4.6.3); hand check M1 before macOS is called supported |
| R19 | ConPTY in normal mode re-renders the program's output and may drop or rewrite OSC 52 (clipboard), the kitty keyboard protocol and the OSC 10/11 colour replies; `portable-pty` does not expose pass-through mode (§4.6.3) | high / medium on Windows | W0 tests each; the docs state per system what works; if it matters, patch `portable-pty` or call ConPTY through `windows-sys` ourselves; nothing in v3 requires these on Windows |
| R20 | A grandchild started before the Job Object assignment escapes it; nesting inside another job may fail (§4.6.5) | low / medium on Windows | assign right after the spawn; W0 measures both cases and decides whether anything more is needed |
| R21 | The Windows pipe namespace is machine-wide: another user could create the pipe name first, or connect to it if the access list is wrong (§4.6.2) | low / high on Windows | current-user-only descriptor, first-instance flag, `accept_remote = false`, the client checks the server's process owner before it sends; hand check W1 with a second account |
| R22 | stalltop does not compile on Windows and sees no processes on macOS (`/proc`, `MetadataExt::ino`, `$HOME`) (§4.6.8); and parts of the limits dock (the Codex log, Claude's screen message) are built on stalltop | certain / medium | stalldeck's own model and stalltop as an optional, Unix-only dependency; the degraded mode of §4.6.8, which lists what each system loses, the dock's sources included; the stalltop-less build is compiled and tested on Linux with `--no-default-features` |
| R24 | Windows runs agents as `.cmd` shims, whose arguments `cmd.exe` parses differently from `CreateProcessW` (§4.6.3); `portable-pty` picks an npm package's extensionless script over its `.cmd`; and the tap command is quoted for a shell that may not be the one Claude uses (§4.6.7) | medium / medium on Windows | stalldeck resolves the program itself, never the extensionless file; arguments to a `.cmd` or `.bat` pass an allow-list or the spawn is refused (`platform::windows::tests::cmd_safe_args_*`); the tap is off on Windows until the quoting is settled (W2) |
| R25 | On Windows crossterm cannot enable the kitty keyboard protocol or read a bracketed paste (§4.6.4), so a multi-line paste may reach an agent as separate `Enter` presses and modified keys stay legacy | medium / medium on Windows | start-up commands that answer `Unsupported` are logged, not fatal; hand check W4 pastes three lines into each agent; Q25 is whether to read the console input ourselves |
| R26 | Any process of the user, an agent in a pane included, can open the endpoint and read or type into every pane (§4.2, trust boundary) | medium / high | stated in the README; the same model as `tmux`; an agent sandbox must deny `connect` to the runtime directory; a per-client token is Q26 |
| R27 | The daemon's git status runs a command a repository's own config names (`core.fsmonitor`) in every pane directory (§7) | low / high | `run_git` overrides `core.fsmonitor`, the pager, external diff and textconv on every call; test `git::tests::a_repo_with_core_fsmonitor_runs_nothing` |
| R28 | On Windows the panes' behaviour depends on the build: before 26100 `ClosePseudoConsole` blocks and output may not end when the child exits; ConPTY's redraw may undo reflow (§4.6.3). A CI image on 26100 or later shows none of it (**unverified**: the reflow part could not be judged from here) | high / medium on Windows | closer thread, child-wait exit path; CI on `windows-2022` as well; W0 run once below 26100; the reflow criterion holds on Windows only if W0 shows it |
| R29 | A program in a pane overwrites the user's clipboard through OSC 52 (§3.3) | medium / medium | off by default; `ask` shows each request; 64 KiB and one per second per pane; the client re-encodes the text |
| R30 | Two daemons for one user: a client that looks in another runtime directory (no `XDG_RUNTIME_DIR`, an overridden `TMPDIR`), or a socket removed by a cleaner (§4.2, §4.3) | medium / medium | `/run/user/$UID` before `/tmp` on Linux; the macOS cache directory, which is not cleaned, instead of `$TMPDIR`; a held pid lock stops a second start; every "no daemon" message prints the directory |

## 14. Open questions, with the proposed default

| # | Question | Proposed default |
|---|---|---|
| Q1 | One daemon per user, or one per "server name" (`-L name` like tmux)? | One per user, plus `--socket` for tests and special cases |
| Q2 | Is `Ctrl-K` safe as a global palette key? Claude Code and shells use it (readline kill-line) | Palette on `Ctrl-] :` and `Ctrl-] Ctrl-K`; a bare `Ctrl-K` only with `palette_key = "ctrl-k"` in the config |
| Q3 | Hot daemon upgrade keeping agents (fd passing + emulator state)? | No. Refuse on major mismatch; document `kill-server` + `--last --resume` |
| Q4 | Should the daemon outlive the last client when panes are open? | Yes, always (that is the point); exits only with no panes and no clients, an exited pane still counting as a pane (§4.3) |
| Q5 | Which environment does a new pane get? | Daemon env + client's cwd + allow-list (`PATH`, `VIRTUAL_ENV`, `SSH_AUTH_SOCK`, `DISPLAY`, `WAYLAND_DISPLAY`, `DBUS_SESSION_BUS_ADDRESS`, `LANG`, `LC_*`); that is the Linux list, macOS uses it, and Windows has its own (§4.6.7) |
| Q6 | A history API in stalltop, or a Claude reader in stalldeck? | A reader in stalldeck (§6.1) |
| Q7 | Default thresholds for the 5 h window and the weekly cap? | None for the estimates: show used amounts until the user sets them or calibrates from a `LimitHit`. Reported percentages (§6.5) need no threshold |
| Q8 | What to answer to colour queries (`OSC 10/11`)? | A fixed dark default (ink `e6e6e6` on `000000`) in every pane. The two colours in `Hello` (`TermCaps`) are placeholders at minor 0, and the daemon does not use them. The theme's would be no better: every theme is dark, and a pane's default background is the terminal's own. The cure is that the deck asks its own terminal (`OSC 10/11`) before its input reader starts and sends the answer with a raised minor; the daemon believes it only from that minor on |
| Q9 | Mouse forwarding to programs (now possible: the daemon knows the mouse mode)? | Off; `Ctrl-] M` toggles per pane; the deck keeps the wheel when the program has no mouse mode |
| Q10 | ntfy over `curl` or an HTTP crate? | `curl`; revisit if `curl` is missing on a target system |
| Q11 | Where does the end-of-day summary go? | Dialog and stdout only; no file unless `--out` |
| Q12 | Kitty keyboard to the outer terminal (client) when it supports it? | Yes, with crossterm 0.29's `PushKeyboardEnhancementFlags`, asked for without asking first: a terminal that does not know it ignores the request, and asking whether it does waits on one that never answers. Otherwise legacy keys (the protocol to the panes still works from what legacy keys can express) |
| Q13 | Keep `vt100` behind a flag during the transition? | No; one emulator, merged after the manual checklist |
| Q15 | When the user has their own Claude `statusLine`, skip the tap or chain it (run the user's command too and show its output)? | Skip and say so once (§6.5.5) |
| Q16 | Dock or cards when the sidebar is short? | Cards first; the dock takes what is left, in three steps (§6.5.9) |
| Q17 | Show Gemini's quota figures (needs its login and the network, option C of §6.5.2)? | No login and no network: only what Gemini's own footer and dialog put on the screen (§6.5.15) |
| Q18 | How do macOS and Windows get stalltop's process data (§4.6.8)? | They do not: stalltop is optional and Unix-only, and both systems run in the degraded mode |
| Q21 | macOS config and state directories: XDG style (`~/.config/stalldeck`) or `~/Library/Application Support/stalldeck`? | XDG style: one documented path for Linux and macOS, and the layouts the user keeps by hand are in a dotfile-friendly place |
| Q22 | Windows default shell for a plain pane? | `pwsh.exe` if on `PATH`, else `powershell.exe`, else `%COMSPEC%`; `--shell` or the config overrides |
| Q24 | Which step of §10.4's ladder? | The launcher and the window were built; the tray client was not |
| Q25 | If hand check W4 fails (a three-line paste arrives as three `Enter`s, or modified keys are lost on Windows, R25), does Windows get its own console reader (`ENABLE_VIRTUAL_TERMINAL_INPUT` and a parser of our own, several hundred lines with tests), or does it ship with the keys crossterm gives and the limit documented? | Decide after W4 has a result. Until then the second: crossterm's keys, the limit written in the README. The reader is written only if Windows becomes a full target |
| Q26 | Should only clients started from a terminal reach the daemon (a per-session token the daemon hands to clients, so an agent in a pane cannot attach, R26)? | No for v3: the same-user model of `tmux`, stated in the README (§4.2). Revisit if an agent sandbox needs it |

## 15. What was built

| Part | Sections | State |
|---|---|---|
| Emulator swap | §3.1, §3.2 | built |
| Platform seam, stalldeck's own model, stalltop optional | §4.6.1, §4.6.8 | built for Linux |
| Limits dock | §6.5 | built, with another look than §6.5.9 |
| Warnings near a usage limit | §6.3 | built |
| Daemon and client | §4 | built |
| Reported state and notifications of programs | §3.4 | built; tested against stand-ins, not the real agents |
| Window client | §10.4 | built, for Wayland |
| Usage, estimates, budgets | §6.1 to §6.4 | the reader and the arithmetic exist (`src/usage/`); nothing calls them |
| Command palette | §9.2 | the ranking exists (`src/palette.rs`); nothing calls it |
| OSC 52 clipboard | §3.3 | built |
| Kitty keyboard | §3.1 | built, to the panes and from the client's terminal; checked with stand-ins, not the real agents |
| Pane colours by depth | §3.2 | not built; of the mouse, the wheel is forwarded |
| Configuration file, workspaces | §9.1 | not built; layouts are |
| Git per pane, worktrees | §7 | not built |
| Broadcast and search | §8 | search and copy in the focused pane built (2.4); broadcast and search over all panes not |
| Phone notifications, prompt queue, end-of-day summary | §10.1 to §10.3 | not built |
| macOS | §4.6 | compiles; not finished |
| Windows | §4.6 | not built |
