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
use stalldeck::limits::{Reading, Source, Window};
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
    s.model = Some("claude-opus-5-5".into());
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
    assert!(text.contains("Several agents, one terminal"), "{text}");
    assert!(text.contains("0 panes"), "{text}");
    assert!(
        text.contains("shell") && text.contains("✓"),
        "a shell is always found: {text}"
    );
    assert!(text.contains("started in /work"), "{text}");
}

#[test]
fn a_running_shell_is_drawn_in_its_pane() {
    let mut d = deck();
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    let text = screen(&mut d, 120, 30);
    assert!(text.contains("1 shell"), "{text}");
    assert!(text.contains(&project()), "{text}");
    assert!(text.contains("$"), "the prompt should be visible: {text}");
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
    assert!(text.contains("opus-5-5"), "{text}");
    assert!(
        text.contains("50%") && text.contains("100k"),
        "context 100k of 200k: {text}"
    );
    assert!(text.contains("$1.25"), "{text}");
    let header = text.lines().next().unwrap_or_default();
    assert!(header.contains("▲ 1"), "the header counts it: {text}");
    assert!(header.contains("$1.25"), "the header totals the ledger: {header}");
    let pane_title = text.lines().nth(1).unwrap_or_default();
    assert!(pane_title.contains("NEEDS YOU"), "the pane's border says it: {text}");
}

#[test]
fn an_empty_header_says_0_panes() {
    let mut d = deck();
    let text = screen(&mut d, 120, 30);
    let header = text.lines().next().unwrap_or_default();
    assert!(header.contains("stalldeck") && header.contains("0 panes"), "{text}");
}

#[test]
fn header_has_a_tab_per_pane() {
    let mut d = deck();
    for _ in 0..3 {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    }
    let text = screen(&mut d, 120, 30);
    let header = text.lines().next().unwrap_or_default();
    for tab in [" 1 ", " 2 ", " 3 ", &project()] {
        assert!(header.contains(tab), "`{tab}` missing: {header}");
    }
}

#[test]
fn at_80x24_tabs_show_who_waits() {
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
    let frames = ui::layout(ratatui::layout::Rect::new(0, 0, 80, 24), &d);
    assert!(frames.sidebar.is_none());
    let text = screen(&mut d, 80, 24);
    let header = text.lines().next().unwrap_or_default();
    assert!(header.contains('▲'), "{header}");
    assert_eq!(frames.tabs.len(), 3, "three tabs fit in 80 columns: {header}");
}

/// What a pane's border says when another client gave it a size that is not the one it has here.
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
    let border = text.lines().find(|line| line.contains(OTHERS_SIZE)).unwrap_or_default();
    assert!(
        border.contains('╰') && border.contains('╯'),
        "on the bottom border: {text}"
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
fn a_click_on_a_tab_lands_on_its_number() {
    let mut d = deck();
    for _ in 0..3 {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    }
    let frames = ui::layout(ratatui::layout::Rect::new(0, 0, 120, 30), &d);
    let (index, r) = frames.tabs[1];
    assert_eq!(index, 1);
    let mut t = Terminal::new(TestBackend::new(120, 30)).unwrap();
    t.draw(|f| ui::render(f, &mut d, Utc::now())).unwrap();
    let buf = t.backend().buffer();
    assert_eq!(buf[(r.x + 1, r.y)].symbol(), "2", "the tab rect starts at ` 2 `");
    assert!(r.contains(ratatui::layout::Position::new(r.x + 1, 0)));
}

#[test]
fn narrow_terminals_drop_the_sidebar() {
    let mut d = deck();
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    let text = screen(&mut d, 70, 20);
    assert!(!text.contains("no session data"), "{text}");
    assert!(text.contains("1 shell"), "{text}");
}

#[test]
fn many_panes_switch_the_sidebar_to_compact_cards() {
    let mut d = deck();
    // Shells stand in for agents: seven shell cards of four rows would still fit.
    for i in 0..7 {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.hub.with(|h| h.panes[i].kind = Kind::Claude);
    }
    d.settle();
    let frames = ui::layout(ratatui::layout::Rect::new(0, 0, 120, 30), &d);
    assert!(frames.cards.iter().all(|(_, r, compact)| *compact && r.height == 3));
    assert_eq!(frames.cards.len(), 7);
}

#[test]
fn the_more_line_does_not_cover_a_card() {
    let mut d = deck();
    for _ in 0..5 {
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    }
    // 12 rows of sidebar: four compact cards would fill it, leaving no row for "+N more".
    let frames = ui::layout(ratatui::layout::Rect::new(0, 0, 120, 14), &d);
    let sidebar = frames.sidebar.expect("sidebar");
    assert!(frames.cards.len() < 5);
    assert!(
        frames
            .cards
            .iter()
            .all(|(_, r, _)| r.y + r.height < sidebar.y + sidebar.height),
        "a card reaches the last sidebar row: {:?}",
        frames.cards
    );
    let text = screen(&mut d, 120, 14);
    assert!(text.contains("+2 more"), "screen:\n{text}");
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
    let sizes: Vec<_> = frames.panes.iter().map(|(_, r)| (r.height - 2, r.width - 2)).collect();
    let theirs: Vec<_> = d.hub.with(|h| h.pane_states().iter().map(|p| p.size).collect());
    assert_eq!(theirs, sizes, "each has the size of its rect");
}

#[test]
fn a_renamed_pane_shows_its_name_in_the_title_and_the_card() {
    let mut d = deck();
    d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
    d.hub.with(|h| h.panes[0].name = Some("logs".into()));
    d.settle();
    let text = screen(&mut d, 120, 30);
    let title = text.lines().nth(1).unwrap_or_default();
    assert!(title.contains("logs"), "the pane's border: {text}");
    assert!(
        text.contains(&format!("logs {}", project())),
        "the card has the name, then the project: {text}"
    );
    let header = text.lines().next().unwrap_or_default();
    assert!(header.contains("logs"), "the tab: {header}");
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
    assert!(text.contains("exited (code 3) · Alt+R restart · Alt+W close"), "{text}");
    let footer = text.lines().last().unwrap_or_default();
    assert!(footer.contains("EXITED") && footer.contains("restart"), "{footer}");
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
fn context_badge_on_pane_title() {
    let mut d = linked_pane(|s| s.context_tokens = 190_000);
    let text = screen(&mut d, 120, 30);
    assert!(text.contains("ctx 95%"), "{text}");
    assert_eq!(d.remote.log.len(), 1, "and the log has the warning");
    let header = text.lines().next().unwrap_or_default();
    assert!(header.contains("! 1"), "the header counts it as unread: {header}");
}

#[test]
fn inspector_shows_tools_and_files() {
    let mut d = linked_pane(|s| {
        s.tool_counts = [("Edit".to_string(), 3), ("Bash".to_string(), 1)].into();
        s.files_touched = [PathBuf::from("/work/api/src/a.rs")].into();
    });
    d.mode = Mode::Inspect;
    let text = screen(&mut d, 160, 45);
    let title = format!("1 claude · {}", project());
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
    let card: String = text
        .lines()
        .map(|l| l.chars().take(ui::SIDEBAR_W as usize).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(card.contains("rm -rf build"), "{card}");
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
    assert!(below.next().unwrap().contains("│   /   "), "{text}");
}

#[test]
fn the_save_dialog_says_how_to_reopen() {
    let config = TempDir::new("layouts");
    let dir = config.path().join("layouts");
    let mut d = Attached::to(Box::new(NullStats), |h| h.layouts_dir = Some(dir.clone()));
    d.mode = Mode::SaveLayout { input: "work".into() };
    let text = screen(&mut d, 80, 24);
    assert!(
        text.contains("save layout") && text.contains("stalldeck -l work"),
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
    d.scroll_pane(0, true);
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
    assert!(footer.contains(" q  detach"), "{footer}");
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
    assert!(side.contains("1 shell") && side.contains("running"), "{side}");
    assert!(side.contains(&project()), "the card shows where it runs: {side}");
    // The first frame gave the pane its rect. The title is set last: the user's prompt could
    // set its own, but there is no prompt after `exit`.
    let frames = ui::layout(ratatui::layout::Rect::new(0, 0, 120, 30), &d);
    let pane = frames.panes[0].1;
    let size = format!("{} {}", pane.height - 2, pane.width - 2);
    d.hub
        .with(|h| h.panes[0].write(b"stty size; printf '\\033]2;degraded-title\\007'; exit 3\r"));
    exits(&mut d, 0);
    let text = screen(&mut d, 120, 30);
    let side = sidebar(&text);
    assert!(text.contains(&size), "the pane has the size of its rect: {text}");
    assert!(side.contains("exited (code 3)"), "{side}");
    assert!(side.contains("degraded-title"), "the card shows the title: {side}");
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

/// The bottom row of the last card, plus one.
fn cards_end(f: &ui::Frames) -> u16 {
    f.cards.last().map_or(0, |(_, r, _)| r.y + r.height)
}

const THREE: [Kind; 3] = [Kind::Claude, Kind::Codex, Kind::Gemini];

#[test]
fn dock_sits_at_the_bottom_of_the_sidebar() {
    let mut d = labelled_deck(&[Kind::Claude, Kind::Shell]);
    let f = frames(&d, 120, 30);
    let s = f.sidebar.expect("sidebar");
    let dock = f.dock.expect("a claude card and a shell card leave 17 rows");
    assert_eq!(dock.y + dock.height, s.y + s.height, "{dock:?} in {s:?}");
    assert_eq!((dock.x, dock.width), (s.x, s.width));
    assert_eq!(dock.height, 3, "the full form: a title and claude's two rows");
    assert!(dock.y >= cards_end(&f), "{dock:?} under {:?}", f.cards);
    // The dock is blank for now; drawing the frame must still work.
    let _ = screen(&mut d, 120, 30);

    // With the note on the last row, the dock sits just above it.
    let mut d = deck_without_process_data();
    add_labelled(&mut d, Kind::Claude);
    let f = frames(&d, 120, 30);
    let (dock, note) = (f.dock.expect("dock"), f.note.expect("note"));
    assert_eq!(dock.y + dock.height, note.y);
}

#[test]
fn dock_degrades_with_the_free_rows() {
    // Three agent cards take 21 rows; the full form needs 6 more, one per kind 3, one line 1.
    let d = labelled_deck(&THREE);
    for (sidebar, height) in [(28, 6), (27, 6), (26, 3), (24, 3), (23, 1), (22, 1)] {
        let f = frames(&d, 120, sidebar + 2);
        assert_eq!(f.sidebar.unwrap().height, sidebar);
        let dock = f.dock.unwrap_or_else(|| panic!("no dock in {sidebar} rows"));
        assert_eq!(dock.height, height, "sidebar of {sidebar} rows");
        assert!(dock.y >= cards_end(&f), "sidebar of {sidebar} rows");
    }
}

#[test]
fn dock_is_hidden_without_free_rows() {
    let d = labelled_deck(&THREE);
    let f = frames(&d, 120, 23);
    assert_eq!(f.cards.len(), 3);
    assert!(f.cards.iter().all(|c| !c.2), "the cards fill 21 rows in full");
    assert_eq!(f.dock, None);
}

#[test]
fn dock_is_hidden_when_the_cards_overflow() {
    let mut d = labelled_deck(&[Kind::Claude; 5]);
    // 14 rows of sidebar: four compact cards and the "+1 more" line leave one row blank.
    let f = frames(&d, 120, 16);
    assert_eq!(f.cards.len(), 4);
    assert_eq!(f.dock, None);
    assert!(screen(&mut d, 120, 16).contains("+1 more"));
}

#[test]
fn dock_is_hidden_without_a_sidebar() {
    let mut d = labelled_deck(&[Kind::Claude]);
    assert!(frames(&d, 120, 30).dock.is_some());
    let f = frames(&d, 83, 30);
    assert!(f.sidebar.is_none());
    assert_eq!(f.dock, None, "below 84 columns");
    d.sidebar = false;
    assert_eq!(frames(&d, 120, 30).dock, None, "toggled off");
}

#[test]
fn dock_is_hidden_with_only_shell_panes() {
    let d = labelled_deck(&[Kind::Shell, Kind::Shell]);
    assert_eq!(frames(&d, 120, 30).dock, None);
    let d = labelled_deck(&[]);
    assert_eq!(frames(&d, 120, 30).dock, None, "nor with no pane at all");
}

#[test]
fn a_click_in_the_dock_does_nothing() {
    let d = labelled_deck(&[Kind::Claude, Kind::Codex]);
    let f = frames(&d, 120, 30);
    let dock = f.dock.expect("dock");
    for y in dock.y..dock.y + dock.height {
        for x in dock.x..dock.x + dock.width {
            assert_eq!(f.focus_at(Position::new(x, y)), None, "({x}, {y})");
        }
    }
    let (_, card, _) = f.cards[1];
    assert_eq!(
        f.focus_at(Position::new(card.x + 2, card.y + 1)),
        Some(1),
        "cards still focus"
    );
}

#[test]
fn the_dock_follows_the_cards_compact_switch() {
    // A sidebar of 22 rows: three agent cards leave one row, so the dock is one line.
    let mut d = labelled_deck(&THREE);
    let f = frames(&d, 120, 24);
    assert_eq!(f.sidebar.unwrap().height, 22);
    assert_eq!(f.dock.map(|r| r.height), Some(1));
    // A fourth card turns them all compact, which frees ten rows: the full form.
    add_labelled(&mut d, Kind::Claude);
    let f = frames(&d, 120, 24);
    assert!(f.cards.iter().all(|c| c.2));
    assert_eq!(f.dock.map(|r| r.height), Some(6));
}

#[test]
fn a_tiny_sidebar_has_no_dock() {
    // The middle row keeps three rows while the screen has them: screens of 1 to 7 rows give
    // sidebars of 1, 2, 3, 3, 3, 4 and 5 rows.
    let mut d = labelled_deck(&THREE);
    let mut seen = Vec::new();
    for h in 1..=7 {
        let f = frames(&d, 120, h);
        let sidebar = f.sidebar.expect("sidebar").height;
        seen.push(sidebar);
        assert_eq!(f.dock, None, "sidebar of {sidebar} rows");
        let _ = screen(&mut d, 120, h);
    }
    assert!(seen.contains(&5) && seen.contains(&1), "{seen:?}");
}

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
fn reading(agent: Agent, window: Window, used: f64, resets_in: TimeDelta, source: Source, ago: TimeDelta) -> Reading {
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
            Agent::Claude,
            Window::FiveHour,
            62.0,
            mins(100),
            Source::StatusLine,
            mins(1),
        ),
        reading(Agent::Claude, Window::Weekly, 41.0, wed, Source::StatusLine, mins(1)),
        reading(
            Agent::Codex,
            Window::FiveHour,
            12.0,
            mins(185),
            Source::Rollout,
            mins(1),
        ),
        reading(Agent::Codex, Window::Weekly, 3.0, sun, Source::Rollout, mins(1)),
        reading(Agent::Gemini, Window::Quota, 100.0, mins(127), Source::Screen, mins(0)),
    ]
}

/// A deck of `kinds` that was told of `limits` 40 minutes before `dock_now()`. The daemon goes by its own
/// clock, so for these tests the figures are worked out here as it does it.
fn deck_with_limits(kinds: &[Kind], limits: Vec<Reading>) -> Attached {
    let mut d = labelled_deck(kinds);
    let mut present: Vec<Agent> = kinds.iter().filter_map(|k| k.agent()).collect();
    present.sort();
    d.remote.limits = stalldeck::limits::view(&limits, &present, dock_now() - mins(40));
    d
}

/// The dock's rows as drawn on a `w`×`h` screen at `dock_now()`, one per line.
fn dock_text(d: &mut Deck, w: u16, h: u16) -> String {
    let dock = frames(d, w, h).dock.expect("a dock");
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| ui::render_at(f, d, dock_now(), zone())).unwrap();
    let buf = t.backend().buffer();
    (dock.y..dock.y + dock.height)
        .map(|y| {
            let row: String = (dock.x..dock.x + dock.width).map(|x| buf[(x, y)].symbol()).collect();
            row.trim_end().to_string() + "\n"
        })
        .collect()
}

#[test]
fn the_dock_shows_what_the_daemons_poll_found() {
    let mut d = labelled_deck(&[Kind::Claude]);
    let now = Utc::now();
    let resets = Some(now + mins(100));
    let used = Reading::new(Agent::Claude, Window::FiveHour, 62.0, resets, Source::StatusLine, now);
    d.hub.with(|h| {
        let update = h.update.as_mut().expect("the first poll");
        update.limits = used.into_iter().collect();
    });
    d.settle();
    let text = screen(&mut d, 120, 30);
    assert!(text.contains("claude  5h") && text.contains("62%"), "{text}");
}

#[test]
fn dock_full_form_shows_both_windows() {
    let mut d = deck_with_limits(&THREE, example_readings());
    let text = dock_text(&mut d, 120, 30);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 6, "{text}");
    assert!(lines[0].contains("limits"), "{text}");
    for (line, words) in [
        (1, &["claude", "5h", "62%", "1h40m"][..]),
        (2, &["wk", "41%", "Wed 09:00"]),
        (3, &["codex", "5h", "12%", "3h05m"]),
        (4, &["wk", " 3%", "Sun 18:00"]),
        (5, &["gemini", "limit reached · 2h07m"]),
    ] {
        for word in words {
            assert!(lines[line].contains(word), "{word:?} on row {line}: {text}");
        }
    }
}

#[test]
fn dock_says_no_data_when_nothing_is_known() {
    let mut d = deck_with_limits(&[Kind::Claude, Kind::Gemini], vec![]);
    let text = dock_text(&mut d, 120, 30);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    assert!(lines[1].contains("claude") && lines[1].contains("no data"), "{text}");
    assert!(lines[2].trim().is_empty(), "claude's second row stays empty: {text}");
    assert!(lines[3].contains("gemini") && lines[3].contains("no data"), "{text}");
}

#[test]
fn a_missing_window_shows_a_dash() {
    let only_weekly = vec![reading(
        Agent::Claude,
        Window::Weekly,
        41.0,
        TimeDelta::hours(24),
        Source::StatusLine,
        mins(1),
    )];
    let mut d = deck_with_limits(&[Kind::Claude], only_weekly);
    let text = dock_text(&mut d, 120, 30);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[1].contains("5h –"), "{text}");
    assert!(lines[2].contains("wk") && lines[2].contains("41%"), "{text}");
    assert!(!text.contains("no data"), "{text}");
}

#[test]
fn a_quota_hit_replaces_the_first_row() {
    let readings = vec![
        reading(
            Agent::Codex,
            Window::FiveHour,
            12.0,
            mins(185),
            Source::Rollout,
            mins(1),
        ),
        reading(
            Agent::Codex,
            Window::Weekly,
            3.0,
            TimeDelta::days(2),
            Source::Rollout,
            mins(1),
        ),
        reading(Agent::Codex, Window::Quota, 100.0, mins(127), Source::Screen, mins(0)),
    ];
    let mut d = deck_with_limits(&[Kind::Codex], readings);
    let text = dock_text(&mut d, 120, 30);
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[1].contains("codex") && lines[1].contains("limit reached · 2h07m"),
        "{text}"
    );
    assert!(!text.contains("5h"), "the hit takes the five-hour row: {text}");
    assert!(
        lines[2].contains("wk") && lines[2].contains("3%"),
        "the log's weekly row stays: {text}"
    );
}

#[test]
fn a_stale_figure_shows_its_age() {
    let readings = vec![
        reading(
            Agent::Claude,
            Window::FiveHour,
            62.0,
            mins(100),
            Source::StatusLine,
            mins(14),
        ),
        reading(
            Agent::Claude,
            Window::Weekly,
            41.0,
            TimeDelta::hours(24),
            Source::StatusLine,
            mins(14),
        ),
    ];
    let mut d = deck_with_limits(&[Kind::Claude], readings);
    let text = dock_text(&mut d, 120, 30);
    assert!(text.contains("14m ago"), "{text}");
    assert!(text.contains("62%") && text.contains("41%"), "{text}");

    let fresh = vec![reading(
        Agent::Claude,
        Window::FiveHour,
        62.0,
        mins(100),
        Source::StatusLine,
        mins(4),
    )];
    let mut d = deck_with_limits(&[Kind::Claude], fresh);
    assert!(!dock_text(&mut d, 120, 30).contains("ago"));
}

#[test]
fn reported_figures_are_not_labelled_est() {
    let mut d = deck_with_limits(&THREE, example_readings());
    let text = dock_text(&mut d, 120, 30);
    assert!(text.contains("62%"), "{text}");
    assert!(!text.contains("est"), "{text}");
}

#[test]
fn expired_readings_are_not_drawn() {
    let readings = vec![
        reading(
            Agent::Claude,
            Window::FiveHour,
            62.0,
            mins(-1),
            Source::StatusLine,
            mins(10),
        ),
        reading(
            Agent::Claude,
            Window::Weekly,
            41.0,
            mins(-30),
            Source::StatusLine,
            mins(40),
        ),
    ];
    let mut d = deck_with_limits(&[Kind::Claude], readings);
    let text = dock_text(&mut d, 120, 30);
    assert!(!text.contains("62%") && !text.contains("41%"), "{text}");
    assert!(text.contains("no data"), "{text}");
}

#[test]
fn dock_per_agent_form_shows_the_most_used_window() {
    let mut d = deck_with_limits(&THREE, example_readings());
    // A sidebar of 26 rows: three agent cards leave five, one per kind.
    let text = dock_text(&mut d, 120, 28);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(lines[0].contains("claude  5h 62% 1h40m"), "{text}");
    assert!(lines[1].contains("codex   5h 12% 3h05m"), "{text}");
    assert!(lines[2].contains("gemini  limit reached · 2h07m"), "{text}");
}

#[test]
fn dock_one_line_form_shows_the_highest_of_each() {
    let mut d = deck_with_limits(&THREE, example_readings());
    // A sidebar of 22 rows: three agent cards leave one.
    let text = dock_text(&mut d, 120, 24);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("cl 62% · cx 12% · ge !"), "{text}");

    let mut d = deck_with_limits(&THREE, vec![]);
    let text = dock_text(&mut d, 120, 24);
    assert!(text.contains("cl – · cx – · ge –"), "{text}");
}
