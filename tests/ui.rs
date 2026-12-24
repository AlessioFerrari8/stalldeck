//! Renders whole frames on a test backend with panes that really run, in a daemon in this process that the
//! deck is attached to.

mod common;

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use common::{Endpoint, SOON, TempDir, endpoint};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::{Position, Rect};
use stalldeck::app::{Deck, Mode, Prefix};
use stalldeck::client::{Link, Opened};
use stalldeck::daemon::{Config, Daemon, Deadlines};
use stalldeck::hub::{Hub, LogLevel};
use stalldeck::limits::{LimitAgent, Reading, Source, Window};
use stalldeck::model::{Agent, Session, Snapshot, Status, TokenUsage};
use stalldeck::platform;
use stalldeck::proto::DaemonOpts;
use stalldeck::pty::{ClientEnv, Kind, Pane};
use stalldeck::stats::{NullStats, Options, PaneInfo, StatsSource, Update, default_source, start_with};
use stalldeck::transport::Conn;
use stalldeck::ui;
use stalldeck::wake::Wake;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

/// A deck and the daemon it is attached to, both in this process. It is used as the [`Deck`] it holds.
struct Attached {
    deck: Deck,
    link: Link,
    hub: Handle,
    _at: Endpoint,
}

/// The way to the daemon's Hub.
struct Handle(Daemon);

impl Handle {
    /// Reads the Hub or changes it. After a change comes [`Attached::settle`].
    fn with<T>(&self, step: impl FnOnce(&mut Hub) -> T) -> T {
        self.0.change(step)
    }
}

impl Deref for Attached {
    type Target = Deck;

    fn deref(&self) -> &Deck {
        &self.deck
    }
}

impl DerefMut for Attached {
    fn deref_mut(&mut self) -> &mut Deck {
        &mut self.deck
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        // With all its panes.
        self.hub.0.shutdown();
    }
}

impl Attached {
    /// A deck on a daemon whose polls come from `source`, with a Hub that `edit` has changed.
    fn to(source: Box<dyn StatsSource>, edit: impl FnOnce(&mut Hub)) -> Attached {
        let wake = Arc::new(Wake::default());
        let mut hub = Hub::new(start_with(source, options(), wake.clone()), wake);
        edit(&mut hub);
        let at = endpoint();
        let config = Config {
            socket: at.path().to_path_buf(),
            hub,
            opts: DaemonOpts {
                home: None,
                interval_ms: 3_600_000,
                history: 5000,
                notify: false,
            },
            deadlines: Deadlines {
                first_client: SOON,
                ..Deadlines::default()
            },
            // Nobody reads them.
            reports: channel().0,
        };
        let hub = Handle(Daemon::start(config).unwrap());
        let conn = Conn::connect(at.path()).unwrap();
        let Opened::Attached(mut link) = Link::open(conn, at.path(), common::TERM, SOON, Arc::default()).unwrap()
        else {
            panic!("not welcomed: it is leaving");
        };
        let mut deck = Deck::new(Prefix(']'), std::env::temp_dir());
        deck.env = platform::client_env().0;
        deck.attach(&mut link, SOON, false).unwrap();
        let mut d = Attached {
            deck,
            link,
            hub,
            _at: at,
        };
        // The first poll takes the place of whatever a test has put there. The next one is an hour away.
        common::wait_for("the first poll", || d.hub.with(|h| h.update.is_some()));
        d.settle();
        d
    }

    /// Waits until the deck shows what the Hub has. Fails after 5 seconds, and says what differs.
    fn settle(&mut self) {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            self.deck.exchange(&mut self.link);
            assert_eq!(self.deck.lost, None, "the daemon is gone");
            let deck = &self.deck;
            let Some(difference) = self.hub.with(|hub| difference(deck, hub)) else {
                return;
            };
            assert!(Instant::now() < until, "the deck does not follow the Hub: {difference}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Opens a pane, which is focused, and returns when it is there.
    fn add_pane(&mut self, kind: Kind, cwd: &Path) -> Result<(), String> {
        self.deck
            .open_pane(kind, cwd, None, true)
            .map_err(|e| format!("{e:#}"))?;
        let refused = self.deck.wait_for_answers(&mut self.link, SOON).unwrap();
        self.settle();
        refused.map_or(Ok(()), Err)
    }

    /// Opens a pane whose shell gets `args`.
    fn add_scripted(&mut self, args: &[String]) {
        self.hub
            .with(|h| h.add_pane_with_args(Kind::Shell, &std::env::temp_dir(), args, (24, 80)))
            .unwrap();
        self.settle();
    }

    /// Types `code`, and returns when what it asked for is done.
    fn types(&mut self, code: KeyCode) {
        self.deck.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        self.settle();
    }

    /// Types the prefix and then `code`.
    fn command(&mut self, code: KeyCode) {
        self.deck.on_key(Prefix(']').key());
        self.types(code);
    }

    fn ids(&self) -> Vec<u64> {
        self.remote.panes.iter().map(|p| p.state.id).collect()
    }
}

/// The first thing in which the deck's copy is not as the Hub is, if there is one.
fn difference(deck: &Deck, hub: &mut Hub) -> Option<String> {
    let differ = |what: &str, ours: &dyn std::fmt::Debug, theirs: &dyn std::fmt::Debug| {
        let (ours, theirs) = (format!("{ours:?}"), format!("{theirs:?}"));
        (ours != theirs).then(|| format!("{what} is {ours} and should be {theirs}"))
    };
    if deck.is_waiting() {
        return Some("a request has no answer".into());
    }
    let mut ours: Vec<_> = deck.remote.panes.iter().map(|p| p.state.clone()).collect();
    let mut theirs = hub.pane_states();
    // It comes with a pane's picture, and only of those that are shown.
    for pane in ours.iter_mut().chain(&mut theirs) {
        pane.history = 0;
    }
    // In no order of their own.
    let links = |update: &Update| {
        let mut links: Vec<_> = update.links.iter().map(|(&pane, &i)| (pane, i)).collect();
        links.sort_unstable();
        links
    };
    let polled = |update: &Option<Update>| update.as_ref().map(|u| (u.snapshot.sessions.clone(), links(u)));
    let levels = |levels: &HashMap<String, u8>| {
        let mut levels: Vec<_> = levels.iter().map(|(key, &level)| (key.clone(), level)).collect();
        levels.sort_unstable();
        levels
    };
    differ("the list of panes", &ours, &theirs)
        .or_else(|| differ("the last poll", &polled(&deck.remote.update), &polled(&hub.update)))
        .or_else(|| differ("the ledger", &deck.remote.ledger, &hub.ledger))
        .or_else(|| {
            let (ours, theirs) = (levels(&deck.remote.ctx_levels), levels(&hub.ctx_levels));
            differ("the warning levels", &ours, &theirs)
        })
        .or_else(|| {
            // The Hub's are in local time, those of the wire in UTC.
            let ours: Vec<_> = deck.remote.log.iter().map(|e| (&e.title, &e.body, e.pane)).collect();
            let theirs: Vec<_> = hub.log.iter().map(|e| (&e.title, &e.body, e.pane)).collect();
            differ("the log", &ours, &theirs)
        })
        .or_else(|| differ("the limits", &deck.remote.limits, &hub.limits_view(Utc::now())))
        .or_else(|| differ("the process data", &deck.remote.process_data, &hub.has_process_data()))
        .or_else(|| deck.shown.iter().find_map(|&shown| picture_differs(deck, hub, shown)))
}

/// What is not as it should be in the picture of a pane that the last draw gave `rows` and `cols`.
fn picture_differs(deck: &Deck, hub: &Hub, (id, rows, cols): (u64, u16, u16)) -> Option<String> {
    // One that was closed since that draw has none.
    let (ours, theirs) = (deck.remote.pane(id)?, hub.pane(id)?);
    let Some(picture) = &ours.picture else {
        return Some(format!("pane {id} has no picture"));
    };
    let size = (picture.frame.rows, picture.frame.cols);
    // No program has a smaller screen than this.
    let given = (rows.max(2), cols.max(2));
    if size != given {
        return Some(format!("the picture of pane {id} is {size:?} and should be {given:?}"));
    }
    let frame = theirs.screen().read(|emu| emu.frame(picture.offset as usize))?;
    (frame.lines != picture.frame.lines).then(|| format!("pane {id} shows another text"))
}

/// No home to read, no notification, and one poll at the start.
fn options() -> Options {
    Options {
        home: Some(PathBuf::from("/nonexistent")),
        desktop: false,
        interval: Duration::from_secs(3600),
        limits_dir: None,
    }
}

fn deck() -> Attached {
    Attached::to(default_source(&options()), |_| {})
}

/// The project name of a pane in the temporary directory: `tmp`, `T` or `Temp` by system.
fn project() -> String {
    let dir = std::env::temp_dir();
    dir.file_name()
        .expect("a named directory")
        .to_string_lossy()
        .into_owned()
}

/// What the deck shows at this size, when its panes have taken it.
fn screen(d: &mut Attached, w: u16, h: u16) -> String {
    draw(d, w, h);
    d.report_view();
    d.settle();
    draw(d, w, h)
}

fn draw(d: &mut Attached, w: u16, h: u16) -> String {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| ui::render(f, d, Utc::now())).unwrap();
    t.backend().to_string()
}

fn session_update(pane_id: u64, status: Status, now: DateTime<Utc>) -> Update {
    // One message priced at $1.25, just now, with 100k tokens in the prompt.
    let mut s = Session::new(Agent::Claude, "abc", Path::new("/work/api"), now, status);
    s.model = Some("claude-opus-4-6".into());
    s.tokens = TokenUsage {
        input: 20_000,
        cache_read: 80_000,
        output: 500,
        ..Default::default()
    };
    s.cost_usd = Some(1.25);
    s.context_tokens = 100_000;
    s.tokens_per_minute[59] = 100_500;
    Update {
        snapshot: Snapshot {
            at: now,
            sessions: vec![s],
        },
        links: HashMap::from([(pane_id, 0)]),
        alerts: vec![],
        limits: vec![],
    }
}

#[test]
fn empty_deck_shows_the_welcome() {
    let mut d = deck();
    // Only shown here, and short: a system's temporary directory can be too long to fit.
    d.launch_cwd = PathBuf::from("/work");
    let text = screen(&mut d, 120, 30);
    assert!(text.contains("Several agents, one window"), "{text}");
    assert!(text.contains("+ New agent"), "the list offers one as well: {text}");
    assert!(!text.contains('$'), "nothing has cost anything yet: {text}");
    assert!(
        text.contains("shell") && text.contains("✓"),
        "a shell is always found: {text}"
    );
    assert!(text.contains("in /work"), "{text}");
}

#[test]
fn a_running_shell_is_drawn_in_its_pane() {
    let mut d = deck();
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    // The deck draws a `$` of its own only once there is a cost.
    common::wait_for("the prompt", || screen(&mut d, 120, 30).contains('$'));
    let text = screen(&mut d, 120, 30);
    assert!(text.contains(&format!("• 1 {} · shell · running", project())), "{text}");
}

#[test]
fn stats_show_context_cost_and_status_for_a_linked_pane() {
    let mut d = deck();
    // A shell stands in for the agent: a test must never start a real `claude`.
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    let id = d.ids()[0];
    d.hub.with(|h| h.panes[0].kind = Kind::Claude);
    let what = Status::NeedsYou {
        what: "Bash: rm -rf build".into(),
        since: Utc::now(),
    };
    d.hub.with(|h| h.absorb(session_update(id, what, Utc::now())));
    d.settle();
    let text = screen(&mut d, 120, 30);
    assert!(text.contains("needs you"), "{text}");
    assert!(text.contains("opus-4-6"), "{text}");
    let (list, title) = text.lines().next().unwrap().split_once('│').expect("a list and a pane");
    assert!(
        list.contains("StallDeck") && list.contains("$1.25"),
        "the total: {text}"
    );
    for part in ["! ", "needs you", "50% context", "$1.25"] {
        assert!(title.contains(part), "`{part}` is in the title: {text}");
    }
    let entry = text.lines().nth(3).unwrap().split('│').next().unwrap();
    assert!(
        entry.contains("needs you") && entry.trim_end().ends_with("50%"),
        "{text}"
    );
}

#[test]
fn the_first_row_is_the_name_and_the_title_and_no_tabs() {
    let mut d = deck();
    for _ in 0..3 {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    }
    let text = screen(&mut d, 120, 30);
    let first = text.lines().next().unwrap_or_default();
    let (list, title) = first.split_once('│').expect("a list and a pane");
    assert!(
        !list.contains(&project()) && title.contains("shell · running"),
        "{first}"
    );
    let corners = text.chars().filter(|c| "╭╮╰╯┌┐└┘".contains(*c)).count();
    assert_eq!(corners, 0, "no boxes: {text}");
}

#[test]
fn at_80x24_the_list_shows_who_waits() {
    let mut d = deck();
    for _ in 0..3 {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    }
    let id = d.ids()[1];
    let what = Status::NeedsYou {
        what: "Bash: ls".into(),
        since: Utc::now(),
    };
    d.hub.with(|h| h.update = Some(session_update(id, what, Utc::now())));
    d.settle();
    let frames = ui::layout(Rect::new(0, 0, 80, 24), &d);
    assert_eq!(frames.entries.len(), 3);
    let text = screen(&mut d, 80, 24);
    let row = |y: u16| text.lines().nth(y.into()).unwrap().trim_start_matches('"');
    let (_, entry) = frames.entries[1];
    assert!(row(entry.y).starts_with(" ! "), "{text}");
    assert!(row(entry.y + 1).starts_with("   needs you"), "{text}");
    // Without the list the title says it.
    d.sidebar = false;
    let text = screen(&mut d, 80, 24);
    let title = text.lines().next().unwrap();
    assert!(title.contains("! 1 needs you") && title.contains("3/3"), "{text}");
}

/// What a pane's title says when another client gave it a size that is not the one it has here.
const OTHERS_SIZE: &str = "size set by another client";

/// A second deck on the daemon of an [`Attached`].
struct Beside {
    deck: Deck,
    link: Link,
}

impl Beside {
    fn to(first: &Attached) -> Beside {
        let conn = Conn::connect(first._at.path()).unwrap();
        let at = first._at.path();
        let Opened::Attached(mut link) = Link::open(conn, at, common::TERM, SOON, Arc::default()).unwrap() else {
            panic!("not welcomed: it is leaving");
        };
        let mut deck = Deck::new(Prefix(']'), std::env::temp_dir());
        deck.attach(&mut link, SOON, false).unwrap();
        Beside { deck, link }
    }
}

/// Draws `deck` at this size and tells the daemon of it, again and again until the screen is as `done`
/// wants it. Returns that screen.
fn draws_until(
    deck: &mut Deck,
    link: &mut Link,
    (w, h): (u16, u16),
    what: &str,
    mut done: impl FnMut(&Deck, &str) -> bool,
) -> String {
    let until = Instant::now() + SOON;
    loop {
        deck.exchange(link);
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| ui::render(f, deck, Utc::now())).unwrap();
        let text = t.backend().to_string();
        // Judged before anything else is heard: `done` sees the deck that was drawn.
        let ready = done(deck, &text);
        deck.report_view();
        deck.exchange(link);
        if ready {
            return text;
        }
        assert!(Instant::now() < until, "timed out waiting for {what}: {text}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether the picture of the first pane on the screen is of the size the pane has there.
fn fits(deck: &Deck) -> bool {
    deck.shown.first().is_some_and(|&(id, rows, cols)| {
        let picture = deck.remote.pane(id).and_then(|p| p.picture.as_ref());
        picture.is_some_and(|p| (p.frame.rows, p.frame.cols) == (rows, cols))
    })
}

#[test]
fn a_pane_sized_by_another_client_says_so() {
    let mut a = deck();
    a.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    assert!(!screen(&mut a, 120, 30).contains(OTHERS_SIZE));
    let mut b = Beside::to(&a);
    let text = draws_until(&mut b.deck, &mut b.link, (100, 24), "its size", |d, _| fits(d));
    assert!(!text.contains(OTHERS_SIZE), "it gave the pane that size: {text}");
    let text = draws_until(&mut a.deck, &mut a.link, (120, 30), "the note", |_, text| {
        text.contains(OTHERS_SIZE)
    });
    assert!(
        text.lines().next().unwrap().contains(OTHERS_SIZE),
        "in the title: {text}"
    );

    a.deck.on_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    let text = draws_until(&mut a.deck, &mut a.link, (120, 30), "its own size", |d, _| fits(d));
    assert!(!text.contains(OTHERS_SIZE), "it has typed: {text}");
    draws_until(&mut b.deck, &mut b.link, (100, 24), "the note", |_, text| {
        text.contains(OTHERS_SIZE)
    });
}

/// Whether the daemon says of the first pane on the screen that its size is another client's.
fn others_size(deck: &Deck) -> bool {
    deck.shown.first().is_some_and(|&(id, ..)| {
        let picture = deck.remote.pane(id).and_then(|p| p.picture.as_ref());
        picture.is_some_and(|p| p.others_size)
    })
}

#[test]
fn a_pane_of_this_size_needs_no_note_whoever_gave_it() {
    let mut a = deck();
    a.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    screen(&mut a, 120, 30);
    let mut b = Beside::to(&a);
    draws_until(&mut b.deck, &mut b.link, (120, 30), "its size", |d, _| fits(d));
    // The pane has not changed with its owner: what the other one types brings a picture that says it.
    b.deck.on_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    b.deck.exchange(&mut b.link);
    let text = draws_until(&mut a.deck, &mut a.link, (120, 30), "another's picture", |d, _| {
        others_size(d) && fits(d)
    });
    assert!(!text.contains(OTHERS_SIZE), "{text}");
}

#[test]
fn resizing_my_own_window_never_shows_the_note() {
    let mut a = deck();
    a.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    screen(&mut a, 120, 30);
    let mut b = Beside::to(&a);
    draws_until(&mut b.deck, &mut b.link, (100, 24), "its size", |d, _| fits(d));
    // Seen here before it types: until then the picture from before the other one came would fit too.
    draws_until(&mut a.deck, &mut a.link, (120, 30), "the note", |_, text| {
        text.contains(OTHERS_SIZE)
    });
    a.deck.on_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    draws_until(&mut a.deck, &mut a.link, (120, 30), "its own size", |d, text| {
        fits(d) && !text.contains(OTHERS_SIZE)
    });
    for size in [(110, 28), (132, 34), (90, 24)] {
        let mut draws = 0;
        draws_until(&mut a.deck, &mut a.link, size, "the new size", |d, text| {
            assert!(!text.contains(OTHERS_SIZE), "at {size:?}: {text}");
            draws += 1;
            // The first one is drawn before the daemon has heard of the size.
            draws > 1 && fits(d)
        });
    }
}

#[test]
fn a_click_on_an_entry_lands_on_its_pane() {
    let mut d = deck();
    for name in ["one", "two", "three"] {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.hub.with(|h| h.panes.last_mut().unwrap().name = Some(name.into()));
    }
    d.settle();
    for (w, h) in [(120, 30), (80, 24), (80, 12), (72, 9), (80, 8)] {
        let text = draw(&mut d, w, h);
        let frames = ui::layout(Rect::new(0, 0, w, h), &d);
        assert!(!frames.entries.is_empty(), "{w}x{h}");
        for (i, r) in &frames.entries {
            let row = text.lines().nth(r.y.into()).unwrap().trim_start_matches('"');
            let name = ["one", "two", "three"][*i];
            assert_eq!(
                row.chars().skip(3).take(name.len() + 2).collect::<String>(),
                format!("{} {name}", i + 1),
                "{w}x{h}: {text}"
            );
            for y in r.y..r.bottom() {
                assert_eq!(frames.focus_at(Position::new(r.x + 9, y)), Some(*i));
            }
        }
        let new = text.lines().position(|row| row.contains("+ New agent"));
        assert_eq!(new, frames.new.map(|r| usize::from(r.y)), "{w}x{h}: {text}");
    }
}

#[test]
fn narrow_terminals_drop_the_sidebar() {
    let mut d = deck();
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    let text = screen(&mut d, 70, 20);
    assert!(!text.contains("StallDeck"), "{text}");
    assert!(text.contains(&format!("{} · shell", project())), "{text}");
    assert!(ui::layout(Rect::new(0, 0, 70, 20), &d).sidebar.is_none());
}

#[test]
fn what_is_not_in_the_list_is_counted_under_it() {
    let mut d = deck();
    for _ in 0..5 {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    }
    let id = d.ids()[0];
    let what = Status::NeedsYou {
        what: "Bash: ls".into(),
        since: Utc::now(),
    };
    d.hub.with(|h| h.update = Some(session_update(id, what, Utc::now())));
    d.settle();
    // The name, the footer, `+ New agent`, and four rows for the five of them; one more for the note of a
    // build that has no process data.
    let height = 7 + u16::from(ui::layout(Rect::new(0, 0, 120, 30), &d).note.is_some());
    let text = screen(&mut d, 120, height);
    let frames = ui::layout(Rect::new(0, 0, 120, height), &d);
    assert_eq!(
        frames.entries.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        [2, 3, 4],
        "with the focused one"
    );
    assert!(text.contains("2 more  ! 1 needs you"), "{text}");
}

#[test]
fn grid_mode_gives_every_pane_a_rect_and_resizes_it() {
    let mut d = deck();
    for _ in 0..4 {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    }
    d.grid = true;
    let frames = ui::layout(ratatui::layout::Rect::new(0, 0, 120, 30), &d);
    assert_eq!(frames.panes.len(), 4);
    let _ = screen(&mut d, 120, 30);
    let sizes: Vec<_> = frames.panes.iter().map(|(_, r)| ui::inside(*r)).collect();
    let sizes: Vec<_> = sizes.iter().map(|r| (r.height, r.width)).collect();
    let theirs: Vec<_> = d.hub.with(|h| h.pane_states().iter().map(|p| p.size).collect());
    assert_eq!(theirs, sizes, "each has the size of its rect");
}

#[test]
fn a_renamed_pane_shows_its_name_in_the_title_and_the_list() {
    let mut d = deck();
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    d.hub.with(|h| h.panes[0].name = Some("logs".into()));
    d.settle();
    let text = screen(&mut d, 120, 30);
    assert!(text.contains("• 1 logs · shell · running"), "{text}");
    assert!(text.contains("▌• 1 logs"), "{text}");
}

#[test]
fn the_focused_tile_is_marked() {
    let mut d = deck();
    for name in ["one", "two"] {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.hub.with(|h| h.panes.last_mut().unwrap().name = Some(name.into()));
    }
    d.settle();
    (d.grid, d.sidebar) = (true, false);
    let title = |d: &mut Attached| screen(d, 100, 30).lines().next().unwrap().to_string();
    let first = title(&mut d);
    assert!(first.contains(" • 1 one") && first.contains("▌• 2 two"), "{first}");
    d.focus_index(0);
    let first = title(&mut d);
    assert!(first.contains("▌• 1 one") && first.contains(" • 2 two"), "{first}");
}

#[test]
fn the_costs_overlay_totals_every_session() {
    let mut d = deck();
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    let id = d.ids()[0];
    d.hub.with(|h| h.panes[0].kind = Kind::Claude);
    d.hub.with(|h| h.absorb(session_update(id, Status::Idle, Utc::now())));
    d.close_focused();
    d.settle();
    assert!(d.ids().is_empty());
    d.mode = Mode::Costs;
    let text = screen(&mut d, 120, 30);
    let total = text
        .lines()
        .find(|l| l.contains("total"))
        .unwrap_or_else(|| panic!("no total row: {text}"));
    assert!(total.contains("$1.25") && total.contains("1 session"), "{total}");
    assert!(text.contains("api"), "the closed pane's session is listed: {text}");
    assert!(text.contains("API-equivalent"), "{text}");
}

#[test]
fn an_exited_pane_says_how_to_restart_it() {
    let mut d = deck();
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    d.hub.with(|h| h.panes[0].write(b"exit 3\r"));
    exits(&mut d, 0);
    let text = screen(&mut d, 120, 30);
    let title = text.lines().next().unwrap_or_default();
    assert!(
        title.contains("exited (3)") && title.contains("Alt+R restart  Alt+W close"),
        "{text}"
    );
    let footer = text.lines().last().unwrap_or_default();
    assert!(footer.contains("Exited") && footer.contains("restart"), "{footer}");
}

/// Waits until the program in pane `i` has ended, and its exit code is known. The user's interactive
/// `$SHELL` can take seconds to start on a loaded machine.
fn exits(d: &mut Attached, i: usize) {
    // Either can be known before the other.
    common::wait_for("the program to end", || {
        d.hub.with(|h| h.panes[i].exited() && h.panes[i].exit_code().is_some())
    });
    d.settle();
}

/// A shell labelled as Claude (a test must never start the real one), linked to a session in
/// /work/api that `edit` can change.
fn linked_pane(edit: impl FnOnce(&mut Session)) -> Attached {
    let mut d = deck();
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    let mut u = session_update(d.ids()[0], Status::Idle, Utc::now());
    edit(&mut u.snapshot.sessions[0]);
    d.hub.with(|h| {
        h.panes[0].kind = Kind::Claude;
        h.absorb(u);
    });
    d.settle();
    d
}

#[test]
fn a_nearly_full_context_is_in_the_title_and_the_log() {
    let mut d = linked_pane(|s| s.context_tokens = 190_000);
    let text = screen(&mut d, 120, 30);
    assert!(text.contains("95% context"), "{text}");
    assert_eq!(d.remote.log.len(), 1, "and the log has the warning");
    let footer = text.lines().last().unwrap_or_default();
    assert!(footer.contains("95%"), "for a moment the footer says it: {text}");
}

#[test]
fn inspector_shows_tools_and_files() {
    let mut d = linked_pane(|s| {
        s.tool_counts = [("Edit".to_string(), 3), ("Bash".to_string(), 1)].into();
        s.files_touched = [PathBuf::from("/work/api/src/a.rs")].into();
    });
    d.mode = Mode::Inspect;
    let text = screen(&mut d, 160, 45);
    let title = format!("{} · claude", project());
    for needle in [title.as_str(), "Edit", "███", "src/a.rs", "cache read", "peak"] {
        assert!(text.contains(needle), "`{needle}` missing:\n{text}");
    }
    assert!(!text.contains("/work/api/src"), "files are relative: {text}");
    // At 80x24 it still opens, cut to the screen.
    assert!(screen(&mut d, 80, 24).contains("Session"));
}

#[test]
fn doing_now_shows_the_request() {
    let mut d = deck();
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    let id = d.ids()[0];
    d.hub.with(|h| h.panes[0].kind = Kind::Claude);
    let what = Status::NeedsYou {
        what: "Bash: rm -rf build".into(),
        since: Utc::now(),
    };
    d.hub.with(|h| h.absorb(session_update(id, what, Utc::now())));
    d.settle();
    let text = screen(&mut d, 120, 30);
    let list: String = text
        .lines()
        .map(|l| l.chars().take(ui::list_width(120).into()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(list.contains("needs you  Bash: rm"), "{list}");
}

#[test]
fn the_log_lists_alerts_newest_first() {
    let mut d = deck();
    d.mode = Mode::Log { sel: 0 };
    assert!(screen(&mut d, 120, 30).contains("nothing yet"));
    d.hub.with(|h| {
        h.alert(None, LogLevel::Info, "first".into(), "one".into());
        h.alert(None, LogLevel::Bad, "second".into(), "two".into());
    });
    d.settle();
    let text = screen(&mut d, 80, 24);
    let row = |s: &str| {
        text.lines()
            .position(|l| l.contains(s))
            .unwrap_or_else(|| panic!("{s}: {text}"))
    };
    assert!(row("second  two") < row("first  one"), "{text}");
}

#[test]
fn the_new_pane_dialog_lists_the_completions() {
    let mut d = deck();
    d.mode = Mode::NewDir {
        runs: None,
        kind: Kind::Shell,
        input: "/work/al".into(),
        cands: vec!["alpha".into(), "alps".into()],
        sel: Some(1),
        recent: false,
    };
    let text = screen(&mut d, 80, 24);
    assert!(text.contains("alpha"), "{text}");
    assert!(text.contains("› alps"), "the selection is marked: {text}");
    assert!(text.contains("Tab") && text.contains("complete"), "{text}");
}

#[test]
fn the_new_pane_dialog_offers_recent_directories() {
    let mut d = deck();
    d.add_pane(Kind::Shell, Path::new("/")).unwrap();
    d.mode = Mode::NewDir {
        runs: None,
        kind: Kind::Shell,
        input: "/x".into(),
        cands: vec![],
        sel: None,
        recent: false,
    };
    let text = screen(&mut d, 80, 24);
    let mut below = text.lines().skip_while(|l| !l.contains("start in")).skip(1);
    let heading = below.next().unwrap();
    assert!(heading.contains("recent · 1"), "{text}");
    assert!(below.next().unwrap().contains("│    /   "), "{text}");
}

#[test]
fn the_save_dialog_says_how_to_reopen() {
    let config = TempDir::new("layouts");
    let dir = config.path().join("layouts");
    let mut d = Attached::to(Box::new(NullStats), |h| h.layouts_dir = Some(dir.clone()));
    d.mode = Mode::SaveLayout { input: "work".into() };
    let text = screen(&mut d, 80, 24);
    assert!(
        text.contains("Save layout") && text.contains("stalldeck -l work"),
        "{text}"
    );
}

#[test]
fn w_saves_the_layout_with_the_view() {
    let config = TempDir::new("layouts");
    let dir = config.path().join("layouts");
    let mut d = Attached::to(Box::new(NullStats), |h| h.layouts_dir = Some(dir.clone()));
    for _ in 0..3 {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    }
    screen(&mut d, 120, 30);
    // Changed since the daemon was last told of it.
    d.focus_index(1);
    d.grid = true;
    d.sidebar = false;
    d.mode = Mode::SaveLayout { input: "work".into() };
    d.types(KeyCode::Enter);
    assert_eq!(d.current_flash(), Some("layout saved as work"));
    let l = stalldeck::layout::load(&dir, "work").unwrap();
    assert_eq!((l.panes.len(), l.focus, l.grid, l.sidebar), (3, 1, true, false));
}

#[test]
fn a_pane_that_cannot_start_says_why() {
    let mut d = deck();
    let refused = d.add_pane(Kind::Shell, Path::new("no-such-folder")).unwrap_err();
    assert!(refused.ends_with("is not a directory"), "{refused}");
    assert!(screen(&mut d, 120, 30).contains("is not a directory"));
    assert!(d.ids().is_empty());
}

#[test]
fn r_restarts_an_exited_pane_in_its_place() {
    let mut d = deck();
    for _ in 0..2 {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    }
    d.focus_index(0);
    let before = d.ids();
    d.command(KeyCode::Char('r'));
    assert_eq!(d.ids(), before, "one that runs is left alone");
    d.hub.with(|h| h.panes[0].write(b"exit 3\r"));
    exits(&mut d, 0);
    d.command(KeyCode::Char('r'));
    let after = d.ids();
    assert!(after[0] != before[0] && after[1] == before[1], "{after:?}");
    assert_eq!(d.focus, 0);
    assert!(d.focused_pane().is_some_and(|p| !p.exited));
}

#[test]
fn what_is_typed_and_pasted_reaches_the_program() {
    let script = "stty raw -echo; printf 'ready '; head -c 4 | cat -v; sleep 30";
    let Some((_, args)) = common::script(script, None) else {
        return;
    };
    let mut d = deck();
    d.add_scripted(&args);
    screen_once(&mut d, 120, 30, |_, text| text.contains("ready"));
    let twice = Prefix(']').key();
    d.on_key(twice);
    d.on_key(twice);
    d.on_paste("a\nb");
    let text = screen_once(&mut d, 120, 30, |_, text| text.contains("ready ^]a^Mb"));
    assert!(text.contains("ready ^]a^Mb"), "{text}");
}

#[test]
fn scrollback_note_shows_lines_up() {
    let script = "i=0; while [ $i -lt 200 ]; do echo line $i; i=$((i+1)); done; cat";
    let Some((_, args)) = common::script(script, None) else {
        return;
    };
    let mut d = deck();
    d.add_scripted(&args);
    // The first frame sizes the pane; the history is read once the output has settled at it.
    let text = screen_once(&mut d, 120, 30, |_, text| text.contains("line 199"));
    assert!(text.contains("line 199"), "the output never arrived: {text}");
    let h = d.hub.with(|h| h.panes[0].screen().history());
    assert!(h > 100, "{h}");
    let scrolled = |d: &mut Attached, code: Option<KeyCode>, lines: usize| -> String {
        if let Some(code) = code {
            d.types(code);
        }
        let note = format!("scrollback · {lines} lines up");
        let there = |text: &str| match lines {
            0 => !text.contains("scrollback"),
            _ => text.contains(&note),
        };
        let text = screen_once(d, 120, 30, |_, text| there(text));
        assert!(there(&text), "{lines} lines up after {code:?}: {text}");
        text
    };
    d.command(KeyCode::Char('['));
    let text = scrolled(&mut d, Some(KeyCode::Char('g')), h);
    assert!(text.contains("line 0 "), "the oldest row is on top: {text}");
    // No further than the history.
    d.types(KeyCode::Char('k'));
    d.types(KeyCode::PageUp);
    scrolled(&mut d, Some(KeyCode::Char('j')), h - 1);
    scrolled(&mut d, Some(KeyCode::Char('G')), 0);
    // A page is the pane's own rows but one.
    scrolled(&mut d, Some(KeyCode::PageUp), 25);
    scrolled(&mut d, Some(KeyCode::Esc), 0);
    assert_eq!(d.mode, Mode::Normal);
    d.scroll_pane(0, true, (0, 0));
    scrolled(&mut d, None, 3);
    scrolled(&mut d, Some(KeyCode::Char('x')), 0);
}

/// A deck on `NullStats`, as on a system without stalltop or without a process table.
fn deck_without_process_data() -> Attached {
    Attached::to(Box::new(NullStats), |_| {})
}

#[test]
fn the_footer_and_the_help_say_how_to_leave() {
    let mut d = deck();
    d.on_key(Prefix(']').key());
    let footer = draw(&mut d, 240, 30);
    assert!(footer.contains("q detach"), "{footer}");
    d.on_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
    let help = draw(&mut d, 120, 40);
    let row = help.lines().find(|row| row.contains("Alt+Q"));
    assert!(
        row.is_some_and(|row| row.contains("detach: every pane goes on running")),
        "{help}"
    );
}

/// Draws `d` until `ready` holds for the screen, for up to 15 seconds: the user's
/// interactive `$SHELL` can take that long to start on a loaded machine.
fn screen_once(d: &mut Attached, w: u16, h: u16, ready: impl Fn(&Deck, &str) -> bool) -> String {
    let end = Instant::now() + SOON;
    loop {
        let text = screen(d, w, h);
        if ready(d, &text) || Instant::now() >= end {
            return text;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn without_process_data_the_sidebar_says_so() {
    let mut d = deck_without_process_data();
    assert!(!d.remote.process_data);
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    let sidebar = |text: &str| -> String {
        text.lines()
            .map(|l| l.chars().take(32).collect::<String>() + "\n")
            .collect()
    };
    let text = screen_once(&mut d, 120, 30, |d, _| d.remote.update.is_some());
    assert!(d.remote.update.is_some(), "NullStats still sends its empty polls");
    let side = sidebar(&text);
    assert!(side.contains("no process data on this system"), "{text}");
    // Not "running": an interactive shell may name its window, and the name is shown in that place.
    assert!(side.contains("shell") && !side.contains("exited"), "{side}");
    assert!(side.contains(&project()), "where it runs: {side}");
    // The first frame gave the pane its rect.
    let frames = ui::layout(ratatui::layout::Rect::new(0, 0, 120, 30), &d);
    let inside = ui::inside(frames.panes[0].1);
    let size = format!("{} {}", inside.height, inside.width);
    d.hub.with(|h| h.panes[0].write(b"stty size; exit 3\r"));
    exits(&mut d, 0);
    let text = screen(&mut d, 120, 30);
    let side = sidebar(&text);
    assert!(text.contains(&size), "the pane has the size of its rect: {text}");
    assert!(side.contains("exited (3)"), "{side}");
    assert!(side.contains("no process data on this system"), "{side}");
    d.mode = Mode::Inspect;
    let text = screen(&mut d, 160, 45);
    assert!(text.contains("cwd") && text.contains("exited, code 3"), "{text}");
}

/// A source that can tie panes to sessions but finds none, so the sidebar has no note row
/// whatever source the build has.
struct Linked;

impl StatsSource for Linked {
    fn collect(&mut self, panes: &[PaneInfo]) -> Update {
        NullStats.collect(panes)
    }

    fn has_process_data(&self) -> bool {
        true
    }
}

/// A deck on `Linked` whose panes are plain shells labelled as `kinds`: a test never starts a
/// real agent.
fn labelled_deck(kinds: &[Kind]) -> Attached {
    let mut d = Attached::to(Box::new(Linked), |_| {});
    for &kind in kinds {
        add_labelled(&mut d, kind);
    }
    d
}

/// One more pane running the test shell, labelled as `kind`.
fn add_labelled(d: &mut Attached, kind: Kind) {
    let id = 10_000 + d.ids().len() as u64;
    let pane = Pane::spawn_command(
        id,
        kind,
        common::shell().into(),
        &[],
        &ClientEnv::default(),
        None,
        &std::env::temp_dir(),
        (24, 80),
        100,
        Arc::default(),
    )
    .expect("the test shell starts");
    d.hub.with(|h| h.panes.push(pane));
    d.settle();
}

fn frames(d: &Deck, w: u16, h: u16) -> ui::Frames {
    ui::layout(Rect::new(0, 0, w, h), d)
}

const THREE: [Kind; 3] = [Kind::Claude, Kind::Codex, Kind::Gemini];

/// A Tuesday, 08:00 UTC: the dock's tests draw at this instant, in `zone()`.
fn dock_now() -> DateTime<Utc> {
    "2026-12-15T08:00:00Z".parse().unwrap()
}

fn zone() -> FixedOffset {
    FixedOffset::east_opt(3600).unwrap()
}

fn mins(m: i64) -> TimeDelta {
    TimeDelta::minutes(m)
}

/// A reading of `agent` for `window`, `used` %, resetting `resets_in` after `dock_now()`,
/// observed `ago` before it.
fn reading(
    agent: LimitAgent,
    window: Window,
    used: f64,
    resets_in: TimeDelta,
    source: Source,
    ago: TimeDelta,
) -> Reading {
    let now = dock_now();
    Reading::new(agent, window, used, Some(now + resets_in), source, now - ago).expect("a finite figure")
}

/// The spec's example (§6.5.9): Claude at 62 % and 41 %, Codex at 12 % and 3 %, a Gemini hit.
fn example_readings() -> Vec<Reading> {
    // Wednesday 09:00 and Sunday 18:00 at +01:00.
    let wed = TimeDelta::hours(24);
    let sun = TimeDelta::days(5) + TimeDelta::hours(9);
    vec![
        reading(
            LimitAgent::Claude,
            Window::FiveHour,
            62.0,
            mins(100),
            Source::StatusLine,
            mins(1),
        ),
        reading(
            LimitAgent::Claude,
            Window::Weekly,
            41.0,
            wed,
            Source::StatusLine,
            mins(1),
        ),
        reading(
            LimitAgent::Codex,
            Window::FiveHour,
            12.0,
            mins(185),
            Source::Rollout,
            mins(1),
        ),
        reading(LimitAgent::Codex, Window::Weekly, 3.0, sun, Source::Rollout, mins(1)),
        reading(
            LimitAgent::Gemini,
            Window::Quota,
            100.0,
            mins(127),
            Source::Screen,
            mins(0),
        ),
    ]
}

/// A deck of `kinds` that was told of `limits` 40 minutes before `dock_now()`. The daemon goes by its own
/// clock, so for these tests the figures are worked out here as it does it.
fn deck_with_limits(kinds: &[Kind], limits: Vec<Reading>) -> Attached {
    let mut d = labelled_deck(kinds);
    let mut present: Vec<LimitAgent> = kinds.iter().filter_map(|&k| LimitAgent::of(k)).collect();
    present.sort();
    d.remote.limits = stalldeck::limits::view(&limits, &present, dock_now() - mins(40));
    d
}

/// The list on a `w`×`h` screen at `dock_now()`, row by row without the blanks around them.
fn list_rows(d: &mut Deck, w: u16, h: u16) -> Vec<String> {
    let list = frames(d, w, h).sidebar.expect("a list");
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| ui::render_at(f, d, dock_now(), zone())).unwrap();
    let buf = t.backend().buffer();
    let row = |y| (list.x..list.right()).map(|x| buf[(x, y)].symbol()).collect::<String>();
    (list.y..list.bottom()).map(|y| row(y).trim().to_string()).collect()
}

#[test]
fn the_limits_are_the_last_rows_of_the_list() {
    let mut d = deck_with_limits(&THREE, example_readings());
    let rows = list_rows(&mut d, 120, 30);
    let limits = [
        "claude  5h 62% · wk 41%",
        "codex   5h 12% · wk 3%",
        "gemini  at its limit · 2h07m",
    ];
    assert_eq!(rows[rows.len() - 3..], limits);
    assert_eq!(rows[rows.len() - 4], "", "apart from the entries");
}

#[test]
fn the_limits_shrink_and_go_before_an_entry_does() {
    let mut d = deck_with_limits(&THREE, example_readings());
    let new = |rows: &[String]| {
        rows.iter()
            .position(|row| row == "+ New agent")
            .expect("the way to a new one")
    };
    // Three entries take 8 rows: with the name, the way to a new one and the blanks between that is 12.
    for (height, last) in [
        (18, "gemini  at its limit · 2h07m"),
        (17, "cl 62% · cx 12% · ge 100%"),
        (16, "cl 62% · cx 12% · ge 100%"),
    ] {
        let rows = list_rows(&mut d, 120, height);
        assert_eq!(frames(&d, 120, height).entries.len(), 3);
        assert_eq!(rows.last().unwrap(), last, "{height}: {rows:?}");
    }
    // The entries take one row each before the limits go, so that these do not come back with another pane.
    let rows = list_rows(&mut d, 120, 9);
    assert!(frames(&d, 120, 9).entries.iter().all(|(_, r)| r.height == 1));
    assert_eq!(rows.last().unwrap(), "cl 62% · cx 12% · ge 100%", "{rows:?}");
    let rows = list_rows(&mut d, 120, 6);
    assert_eq!(frames(&d, 120, 6).entries.len(), 3);
    assert_eq!(new(&rows), rows.len() - 1, "no room is left: {rows:?}");
    for height in 1..9 {
        // Nothing panics, however short it is.
        list_rows(&mut d, 120, height);
    }
}

#[test]
fn an_agent_with_no_figure_says_no_data() {
    let expired = |window| reading(LimitAgent::Claude, window, 62.0, mins(-1), Source::StatusLine, mins(10));
    for readings in [vec![], vec![expired(Window::FiveHour), expired(Window::Weekly)]] {
        let mut d = deck_with_limits(&[Kind::Claude, Kind::Gemini, Kind::Agy, Kind::Shell], readings);
        let rows = list_rows(&mut d, 120, 30);
        let limits = ["claude  no data", "gemini  no data", "agy     no data"];
        assert_eq!(rows[rows.len() - 3..], limits);
    }
    // Shells have no limits.
    let mut d = deck_with_limits(&[Kind::Shell], vec![]);
    let rows = list_rows(&mut d, 120, 30);
    let new = rows.iter().position(|row| row == "+ New agent").unwrap();
    assert!(rows[new + 1..].iter().all(String::is_empty), "{rows:?}");
}

#[test]
fn the_limits_are_those_that_the_daemons_poll_found() {
    let mut d = labelled_deck(&[Kind::Claude]);
    let now = Utc::now();
    let resets = Some(now + mins(100));
    let used = Reading::new(
        LimitAgent::Claude,
        Window::FiveHour,
        62.0,
        resets,
        Source::StatusLine,
        now,
    );
    d.hub.with(|h| {
        let update = h.update.as_mut().expect("the first poll");
        update.limits = used.into_iter().collect();
    });
    d.settle();
    let text = screen(&mut d, 120, 30);
    assert!(text.contains("claude  5h 62%"), "{text}");
}

#[test]
fn a_click_on_the_limits_does_nothing() {
    let d = labelled_deck(&[Kind::Claude, Kind::Codex]);
    let f = frames(&d, 120, 30);
    let dock = f.dock.expect("a dock");
    assert!(dock.height > 3);
    for at in dock.positions() {
        assert_eq!(f.focus_at(at), None, "{at}");
        assert!(!f.new.unwrap().contains(at));
    }
}
