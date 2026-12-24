//! Between the types of the wire and stalldeck's own.
//!
//! The daemon keeps what it sends, so its values are borrowed; a client keeps only what it makes
//! of a message, so the message is consumed. Every conversion has an answer for every value.
//! What does not cross whole is a path that is not UTF-8, whose odd bytes become `U+FFFD`, and
//! the keys named at [`WireCode`]'s conversion.

use super::{
    AgentLimitsView, EventView, LedgerView, LimitsView, LogEntryView, PaneMeta, PaneReportView, SessionView, ShownView,
    StatusView, TokensView, UiState, WireAgent, WireCode, WireEventKind, WireKey, WireKeyKind, WireKind,
    WireLeftoverEnd, WireLevel, WireSource, WireWindow,
};
use crate::hub::{LedgerEntry, LogEntry, LogLevel, View};
use crate::kept::LeftoverEnd;
use crate::limits::{self, AgentLimits, LimitAgent, Shown, Source, Window};
use crate::model::{Event, EventKind, PaneReport, PaneState, Session, Status, TokenUsage};
use crate::pty::Kind;
use chrono::{Local, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::path::{Path, PathBuf};

/// `From` both ways between an enum of the wire and one of stalldeck's with the same cases. A
/// case that only one of them has does not compile.
macro_rules! same_cases {
    ($wire:ident, $own:ident, [$($case:ident),+]) => {
        impl From<$own> for $wire {
            fn from(own: $own) -> $wire {
                match own {
                    $($own::$case => $wire::$case,)+
                }
            }
        }

        impl From<$wire> for $own {
            fn from(wire: $wire) -> $own {
                match wire {
                    $($wire::$case => $own::$case,)+
                }
            }
        }
    };
}

same_cases!(WireKind, Kind, [Claude, Gemini, Codex, Agy, Opencode, Shell, Command]);
same_cases!(WireAgent, LimitAgent, [Claude, Codex, Gemini, Agy, Opencode]);
same_cases!(WireEventKind, EventKind, [Prompt, Tool, Reply, Error]);
same_cases!(WireLevel, LogLevel, [Info, Warn, Bad]);
same_cases!(WireWindow, Window, [FiveHour, Weekly, Quota, Daily]);
same_cases!(WireSource, Source, [StatusLine, Rollout, Session, Screen]);
same_cases!(WireKeyKind, KeyEventKind, [Press, Repeat, Release]);
same_cases!(WireLeftoverEnd, LeftoverEnd, [Ended, Gone, Recycled, Refused]);

impl From<View> for UiState {
    fn from(View { focus, grid, sidebar }: View) -> UiState {
        UiState { focus, grid, sidebar }
    }
}

impl From<UiState> for View {
    fn from(UiState { focus, grid, sidebar }: UiState) -> View {
        View { focus, grid, sidebar }
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl From<&PaneState> for PaneMeta {
    fn from(p: &PaneState) -> PaneMeta {
        PaneMeta {
            id: p.id,
            kind: p.kind.into(),
            cwd: text(&p.cwd),
            name: p.name.clone(),
            title: p.title.clone(),
            pid: p.pid,
            exited: p.exited,
            exit_code: p.exit_code,
            rows: p.size.0,
            cols: p.size.1,
            history: p.history,
            last_session: p.last_session.clone(),
            spawned_at: p.spawned_at,
            workspace: p.workspace.clone(),
            busy: p.busy,
        }
    }
}

impl From<PaneMeta> for PaneState {
    fn from(p: PaneMeta) -> PaneState {
        PaneState {
            id: p.id,
            kind: p.kind.into(),
            cwd: p.cwd.into(),
            name: p.name,
            title: p.title,
            pid: p.pid,
            exited: p.exited,
            exit_code: p.exit_code,
            size: (p.rows, p.cols),
            history: p.history,
            last_session: p.last_session,
            spawned_at: p.spawned_at,
            workspace: p.workspace,
            busy: p.busy,
        }
    }
}

impl From<&Session> for SessionView {
    fn from(s: &Session) -> SessionView {
        SessionView {
            key: s.key.clone(),
            id: s.id.clone(),
            project: s.project.clone(),
            cwd: text(&s.cwd),
            model: s.model.clone(),
            status: StatusView::from(&s.status),
            started_at: s.started_at,
            last_activity: s.last_activity,
            tokens: s.tokens.into(),
            cost_usd: s.cost_usd,
            last_tool: s.last_tool.clone(),
            context_tokens: s.context_tokens,
            tool_counts: s.tool_counts.clone(),
            files_touched: s.files_touched.iter().map(|f| text(f)).collect(),
            recent_events: s.recent_events.iter().map(EventView::from).collect(),
            tokens_per_minute: s.tokens_per_minute.clone(),
        }
    }
}

impl From<SessionView> for Session {
    fn from(s: SessionView) -> Session {
        Session {
            key: s.key,
            id: s.id,
            project: s.project,
            cwd: s.cwd.into(),
            model: s.model,
            status: s.status.into(),
            started_at: s.started_at,
            last_activity: s.last_activity,
            tokens: s.tokens.into(),
            cost_usd: s.cost_usd,
            last_tool: s.last_tool,
            context_tokens: s.context_tokens,
            tool_counts: s.tool_counts,
            files_touched: s.files_touched.into_iter().map(PathBuf::from).collect(),
            recent_events: s.recent_events.into_iter().map(Event::from).collect(),
            tokens_per_minute: s.tokens_per_minute,
            by_silence: false,
        }
    }
}

impl From<&PaneReport> for PaneReportView {
    fn from(report: &PaneReport) -> PaneReportView {
        PaneReportView {
            pane: report.pane,
            status: report.status.as_ref().map(StatusView::from),
            failed: report.failed,
            finished: report.finished,
        }
    }
}

impl From<PaneReportView> for PaneReport {
    fn from(view: PaneReportView) -> PaneReport {
        PaneReport {
            pane: view.pane,
            status: view.status.map(Status::from),
            failed: view.failed,
            finished: view.finished,
        }
    }
}

impl From<&Status> for StatusView {
    fn from(s: &Status) -> StatusView {
        match s {
            Status::NeedsYou { what, since } => StatusView::NeedsYou {
                what: what.clone(),
                since: *since,
            },
            Status::RateLimited { kind, reset_at } => StatusView::RateLimited {
                kind: kind.clone(),
                reset_at: *reset_at,
            },
            Status::Working { quiet_secs } => StatusView::Working {
                quiet_secs: *quiet_secs,
            },
            Status::Idle => StatusView::Idle,
            Status::Dead { since } => StatusView::Dead { since: *since },
        }
    }
}

impl From<StatusView> for Status {
    fn from(s: StatusView) -> Status {
        match s {
            StatusView::NeedsYou { what, since } => Status::NeedsYou { what, since },
            StatusView::RateLimited { kind, reset_at } => Status::RateLimited { kind, reset_at },
            StatusView::Working { quiet_secs } => Status::Working { quiet_secs },
            StatusView::Idle => Status::Idle,
            StatusView::Dead { since } => Status::Dead { since },
        }
    }
}

impl From<TokenUsage> for TokensView {
    fn from(t: TokenUsage) -> TokensView {
        TokensView {
            input: t.input,
            output: t.output,
            cache_write_5m: t.cache_write_5m,
            cache_write_1h: t.cache_write_1h,
            cache_read: t.cache_read,
        }
    }
}

impl From<TokensView> for TokenUsage {
    fn from(t: TokensView) -> TokenUsage {
        TokenUsage {
            input: t.input,
            output: t.output,
            cache_write_5m: t.cache_write_5m,
            cache_write_1h: t.cache_write_1h,
            cache_read: t.cache_read,
        }
    }
}

impl From<&Event> for EventView {
    fn from(e: &Event) -> EventView {
        EventView {
            at: e.at,
            kind: e.kind.into(),
            text: e.text.clone(),
        }
    }
}

impl From<EventView> for Event {
    fn from(e: EventView) -> Event {
        Event {
            at: e.at,
            kind: e.kind.into(),
            text: e.text,
        }
    }
}

impl From<&LedgerEntry> for LedgerView {
    fn from(e: &LedgerEntry) -> LedgerView {
        LedgerView {
            kind: e.kind.into(),
            project: e.project.clone(),
            name: e.name.clone(),
            model: e.model.clone(),
            cost: e.cost,
            tokens: e.tokens,
            first_seen: e.first_seen,
            last_seen: e.last_seen,
        }
    }
}

impl From<LedgerView> for LedgerEntry {
    fn from(e: LedgerView) -> LedgerEntry {
        LedgerEntry {
            kind: e.kind.into(),
            project: e.project,
            name: e.name,
            model: e.model,
            cost: e.cost,
            tokens: e.tokens,
            first_seen: e.first_seen,
            last_seen: e.last_seen,
        }
    }
}

impl From<&LogEntry> for LogEntryView {
    fn from(e: &LogEntry) -> LogEntryView {
        LogEntryView {
            at: e.at.with_timezone(&Utc),
            pane: e.pane,
            level: e.level.into(),
            title: e.title.clone(),
            body: e.body.clone(),
        }
    }
}

impl From<LogEntryView> for LogEntry {
    fn from(e: LogEntryView) -> LogEntry {
        LogEntry {
            at: e.at.with_timezone(&Local),
            pane: e.pane,
            level: e.level.into(),
            title: e.title,
            body: e.body,
        }
    }
}

impl From<&limits::LimitsView> for LimitsView {
    fn from(v: &limits::LimitsView) -> LimitsView {
        LimitsView {
            agents: v.agents.iter().map(AgentLimitsView::from).collect(),
        }
    }
}

impl From<LimitsView> for limits::LimitsView {
    fn from(v: LimitsView) -> limits::LimitsView {
        limits::LimitsView {
            agents: v.agents.into_iter().map(AgentLimits::from).collect(),
        }
    }
}

impl From<&AgentLimits> for AgentLimitsView {
    fn from(a: &AgentLimits) -> AgentLimitsView {
        let windows = [
            (Window::FiveHour, a.five_hour),
            (Window::Weekly, a.weekly),
            (Window::Quota, a.quota),
            (Window::Daily, a.daily),
        ];
        AgentLimitsView {
            agent: a.agent.into(),
            windows: windows
                .into_iter()
                .filter_map(|(window, shown)| Some((window.into(), shown?.into())))
                .collect(),
        }
    }
}

impl From<AgentLimitsView> for AgentLimits {
    fn from(a: AgentLimitsView) -> AgentLimits {
        let mut limits = AgentLimits {
            agent: a.agent.into(),
            five_hour: None,
            weekly: None,
            quota: None,
            daily: None,
        };
        for (window, shown) in a.windows {
            let place = match window {
                WireWindow::FiveHour => &mut limits.five_hour,
                WireWindow::Weekly => &mut limits.weekly,
                WireWindow::Quota => &mut limits.quota,
                WireWindow::Daily => &mut limits.daily,
            };
            *place = Some(shown.into());
        }
        limits
    }
}

impl From<Shown> for ShownView {
    fn from(s: Shown) -> ShownView {
        ShownView {
            used_pct: s.used_pct,
            resets_at: s.resets_at,
            source: s.source.into(),
            observed_at: s.observed_at,
        }
    }
}

impl From<ShownView> for Shown {
    fn from(s: ShownView) -> Shown {
        Shown {
            used_pct: s.used_pct,
            resets_at: s.resets_at,
            source: s.source.into(),
            observed_at: s.observed_at,
        }
    }
}

impl From<KeyEvent> for WireKey {
    fn from(key: KeyEvent) -> WireKey {
        WireKey {
            code: key.code.into(),
            modifiers: key.modifiers.bits(),
            kind: key.kind.into(),
        }
    }
}

impl From<WireKey> for KeyEvent {
    /// Bits that name no modifier are dropped.
    fn from(key: WireKey) -> KeyEvent {
        let modifiers = KeyModifiers::from_bits_truncate(key.modifiers);
        KeyEvent::new_with_kind(key.code.into(), modifiers, key.kind.into())
    }
}

impl From<KeyCode> for WireCode {
    /// A media key and a modifier pressed on its own become `Null`, which types nothing: a deck
    /// has no use for them, and no program in a pane is told about them.
    fn from(code: KeyCode) -> WireCode {
        match code {
            KeyCode::Null | KeyCode::Media(_) | KeyCode::Modifier(_) => WireCode::Null,
            KeyCode::Char(c) => WireCode::Char(c),
            KeyCode::F(n) => WireCode::F(n),
            KeyCode::Enter => WireCode::Enter,
            KeyCode::Tab => WireCode::Tab,
            KeyCode::BackTab => WireCode::BackTab,
            KeyCode::Backspace => WireCode::Backspace,
            KeyCode::Esc => WireCode::Esc,
            KeyCode::Up => WireCode::Up,
            KeyCode::Down => WireCode::Down,
            KeyCode::Left => WireCode::Left,
            KeyCode::Right => WireCode::Right,
            KeyCode::Home => WireCode::Home,
            KeyCode::End => WireCode::End,
            KeyCode::PageUp => WireCode::PageUp,
            KeyCode::PageDown => WireCode::PageDown,
            KeyCode::Insert => WireCode::Insert,
            KeyCode::Delete => WireCode::Delete,
            KeyCode::CapsLock => WireCode::CapsLock,
            KeyCode::ScrollLock => WireCode::ScrollLock,
            KeyCode::NumLock => WireCode::NumLock,
            KeyCode::PrintScreen => WireCode::PrintScreen,
            KeyCode::Pause => WireCode::Pause,
            KeyCode::Menu => WireCode::Menu,
            KeyCode::KeypadBegin => WireCode::KeypadBegin,
        }
    }
}

impl From<WireCode> for KeyCode {
    fn from(code: WireCode) -> KeyCode {
        match code {
            WireCode::Null => KeyCode::Null,
            WireCode::Char(c) => KeyCode::Char(c),
            WireCode::F(n) => KeyCode::F(n),
            WireCode::Enter => KeyCode::Enter,
            WireCode::Tab => KeyCode::Tab,
            WireCode::BackTab => KeyCode::BackTab,
            WireCode::Backspace => KeyCode::Backspace,
            WireCode::Esc => KeyCode::Esc,
            WireCode::Up => KeyCode::Up,
            WireCode::Down => KeyCode::Down,
            WireCode::Left => KeyCode::Left,
            WireCode::Right => KeyCode::Right,
            WireCode::Home => KeyCode::Home,
            WireCode::End => KeyCode::End,
            WireCode::PageUp => KeyCode::PageUp,
            WireCode::PageDown => KeyCode::PageDown,
            WireCode::Insert => KeyCode::Insert,
            WireCode::Delete => KeyCode::Delete,
            WireCode::CapsLock => KeyCode::CapsLock,
            WireCode::ScrollLock => KeyCode::ScrollLock,
            WireCode::NumLock => KeyCode::NumLock,
            WireCode::PrintScreen => KeyCode::PrintScreen,
            WireCode::Pause => KeyCode::Pause,
            WireCode::Menu => KeyCode::Menu,
            WireCode::KeypadBegin => KeyCode::KeypadBegin,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::Emulator;
    use crate::keys;
    use crate::platform::testing;
    use crate::proto::tests::{self as wire, at, every_variant_roundtrips};
    use crate::proto::{DaemonMsg, FRAME_MAX, StatsView, decode, read_frame, write_frame};
    use crossterm::event::{MediaKeyCode, ModifierKeyCode};
    use std::path::Path;

    fn session(status: Status) -> Session {
        Session {
            key: "claude:abc".into(),
            id: "abc".into(),
            project: "api".into(),
            cwd: "/work/api".into(),
            model: Some("claude-opus-5-5".into()),
            status,
            started_at: at(1),
            last_activity: at(2),
            tokens: TokenUsage {
                input: 1,
                output: 2,
                cache_write_5m: 3,
                cache_write_1h: 4,
                cache_read: 5,
            },
            cost_usd: Some(1.25),
            last_tool: Some("Bash".into()),
            context_tokens: 150_000,
            tool_counts: [("Bash".into(), 6), ("Edit".into(), 7)].into(),
            files_touched: ["/work/api/a.rs".into(), "/work/api/b.rs".into()].into(),
            recent_events: vec![Event {
                at: at(3),
                kind: EventKind::Tool,
                text: "cargo test".into(),
            }],
            tokens_per_minute: vec![0, 8, 9],
            by_silence: false,
        }
    }

    /// The twins of `wire::statuses()`.
    fn statuses() -> Vec<Status> {
        vec![
            Status::NeedsYou {
                what: "permission: Bash".into(),
                since: at(4),
            },
            Status::RateLimited {
                kind: "session".into(),
                reset_at: Some(at(5)),
            },
            Status::Working { quiet_secs: 10 },
            Status::Idle,
            Status::Dead { since: at(6) },
        ]
    }

    fn pane() -> PaneState {
        PaneState {
            id: 7,
            kind: Kind::Codex,
            cwd: "/work/api".into(),
            name: Some("review".into()),
            title: "✳ thinking".into(),
            pid: Some(4242),
            exited: true,
            exit_code: Some(3),
            size: (24, 80),
            history: 5000,
            last_session: Some("abc".into()),
            spawned_at: at(7),
            workspace: Some("work".into()),
            busy: Some(true),
        }
    }

    fn limits() -> limits::LimitsView {
        let shown = |used_pct, resets_at, source, observed_at| Shown {
            used_pct,
            resets_at,
            source,
            observed_at,
        };
        limits::LimitsView {
            agents: vec![
                AgentLimits {
                    agent: LimitAgent::Claude,
                    five_hour: Some(shown(62.5, Some(at(11)), Source::StatusLine, at(12))),
                    weekly: Some(shown(31.0, None, Source::Session, at(13))),
                    quota: None,
                    daily: None,
                },
                AgentLimits {
                    agent: LimitAgent::Gemini,
                    five_hour: None,
                    weekly: None,
                    quota: Some(shown(100.0, Some(at(14)), Source::Screen, at(15))),
                    daily: None,
                },
            ],
        }
    }

    #[test]
    fn wire_and_model_convert_both_ways() {
        assert_eq!(statuses().len(), wire::statuses().len());
        for (model, wire) in statuses().into_iter().zip(wire::statuses()) {
            let (model, wire) = (session(model), wire::session(wire));
            assert_eq!(SessionView::from(&model), wire);
            assert_eq!(Session::from(wire), model);
        }
        assert_eq!(PaneMeta::from(&pane()), wire::pane());
        assert_eq!(PaneState::from(wire::pane()), pane());
        assert_eq!(LimitsView::from(&limits()), wire::limits());
        assert_eq!(limits::LimitsView::from(wire::limits()), limits());

        let entry = LogEntry {
            at: at(8).with_timezone(&Local),
            pane: Some(7),
            level: LogLevel::Bad,
            title: "api".into(),
            body: "hit the session limit".into(),
        };
        assert_eq!(LogEntryView::from(&entry), wire::log_entry());
        assert_eq!(LogEntry::from(wire::log_entry()), entry);
        let entry = LedgerEntry {
            kind: Kind::Gemini,
            project: "web".into(),
            name: Some("docs".into()),
            model: Some("gemini-2.5-pro".into()),
            cost: Some(0.5),
            tokens: 1_930_000,
            first_seen: at(9),
            last_seen: at(10),
        };
        assert_eq!(LedgerView::from(&entry), wire::ledger_entry());
        assert_eq!(LedgerEntry::from(wire::ledger_entry()), entry);

        // One of the two that say yes or no at a time, so that they cannot be mixed up.
        for (grid, sidebar) in [(true, false), (false, true)] {
            let focus = Some(7);
            let (model, wire) = (View { focus, grid, sidebar }, UiState { focus, grid, sidebar });
            assert_eq!(UiState::from(model), wire);
            assert_eq!(View::from(wire), model);
        }
    }

    #[test]
    fn a_title_longer_than_a_frame_does_not_stop_the_pane_list() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed(format!("\x1b]2;{}\x07", "a".repeat(FRAME_MAX)).as_bytes());
        let pane = PaneState {
            title: emu.title().into(),
            ..pane()
        };
        assert!(!pane.title.is_empty());
        let list = DaemonMsg::Panes(vec![PaneMeta::from(&pane)]);
        write_frame(&mut Vec::new(), &list).unwrap();
    }

    #[test]
    fn plain_enums_convert_both_ways_and_cross() {
        macro_rules! check {
            ($wire:ident, $model:ident, [$($case:ident),+]) => {
                $(
                    assert_eq!($wire::from($model::$case), $wire::$case);
                    assert_eq!($model::from($wire::$case), $model::$case);
                )+
                every_variant_roundtrips(vec![$($wire::$case),+]);
            };
        }
        check!(WireKind, Kind, [Claude, Gemini, Codex, Agy, Opencode, Shell, Command]);
        check!(WireAgent, LimitAgent, [Claude, Codex, Gemini, Agy, Opencode]);
        check!(WireEventKind, EventKind, [Prompt, Tool, Reply, Error]);
        check!(WireLevel, LogLevel, [Info, Warn, Bad]);
        check!(WireWindow, Window, [FiveHour, Weekly, Quota, Daily]);
        check!(WireSource, Source, [StatusLine, Rollout, Session, Screen]);
        check!(WireKeyKind, KeyEventKind, [Press, Repeat, Release]);
    }

    /// Every key the wire has a code for.
    const CODES: [KeyCode; 26] = [
        KeyCode::Backspace,
        KeyCode::Enter,
        KeyCode::Left,
        KeyCode::Right,
        KeyCode::Up,
        KeyCode::Down,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Tab,
        KeyCode::BackTab,
        KeyCode::Delete,
        KeyCode::Insert,
        KeyCode::F(12),
        KeyCode::Char('É'),
        KeyCode::Char('漢'),
        KeyCode::Null,
        KeyCode::Esc,
        KeyCode::CapsLock,
        KeyCode::ScrollLock,
        KeyCode::NumLock,
        KeyCode::PrintScreen,
        KeyCode::Pause,
        KeyCode::Menu,
        KeyCode::KeypadBegin,
    ];

    #[test]
    fn a_key_keeps_its_code_modifiers_and_kind() {
        for code in CODES {
            // The same key, not one that comes back by two wrong turns.
            assert_eq!(format!("{:?}", WireCode::from(code)), format!("{code:?}"));
            for modifiers in [KeyModifiers::NONE, KeyModifiers::CONTROL | KeyModifiers::ALT] {
                for kind in [KeyEventKind::Press, KeyEventKind::Repeat, KeyEventKind::Release] {
                    let key = KeyEvent::new_with_kind(code, modifiers, kind);
                    let back = KeyEvent::from(WireKey::from(key));
                    // Field by field: crossterm's `==` on two events overlooks the case of a letter.
                    assert_eq!((back.code, back.modifiers, back.kind), (code, modifiers, kind));
                }
            }
        }
        every_variant_roundtrips(CODES.map(WireCode::from).to_vec());
    }

    #[test]
    fn a_key_a_deck_never_forwards_types_nothing() {
        for code in [
            KeyCode::Media(MediaKeyCode::Play),
            KeyCode::Modifier(ModifierKeyCode::LeftShift),
        ] {
            let key = KeyEvent::from(WireKey::from(KeyEvent::from(code)));
            assert_eq!(key.code, KeyCode::Null);
            assert_eq!(keys::encode(key, false), b"");
        }
    }

    #[test]
    fn the_modifier_bits_are_the_wires() {
        // The wire carries crossterm's bits: a crossterm that moves one needs a conversion here.
        let bits = [
            (KeyModifiers::SHIFT, 1),
            (KeyModifiers::CONTROL, 2),
            (KeyModifiers::ALT, 4),
            (KeyModifiers::SUPER, 8),
            (KeyModifiers::HYPER, 16),
            (KeyModifiers::META, 32),
        ];
        for (modifier, bit) in bits {
            assert_eq!(WireKey::from(KeyEvent::new(KeyCode::Tab, modifier)).modifiers, bit);
        }
        // A bit that means nothing is dropped, not an error.
        let odd = WireKey {
            code: WireCode::Tab,
            modifiers: 0xff,
            kind: WireKeyKind::Press,
        };
        assert_eq!(KeyEvent::from(odd).modifiers, KeyModifiers::all());
    }

    #[test]
    fn a_path_that_is_not_utf8_still_encodes() {
        let odd = testing::path_not_utf8();
        assert!(odd.to_str().is_none());
        let shown = odd.to_string_lossy().into_owned();
        let pane = PaneState {
            cwd: odd.clone(),
            ..pane()
        };
        let session = Session {
            cwd: odd.clone(),
            files_touched: [odd].into(),
            ..session(Status::Idle)
        };
        let sent = [
            DaemonMsg::Panes(vec![PaneMeta::from(&pane)]),
            DaemonMsg::Stats(StatsView {
                at: at(0),
                sessions: vec![SessionView::from(&session)],
                links: Vec::new(),
                ledger: Vec::new(),
                levels: Vec::new(),
            }),
        ];
        let mut wire = Vec::new();
        for msg in &sent {
            write_frame(&mut wire, msg).unwrap();
        }
        let mut wire = &wire[..];
        let mut next = || decode::<DaemonMsg>(&read_frame(&mut wire, FRAME_MAX).unwrap()).unwrap();
        let DaemonMsg::Panes(panes) = next() else {
            panic!("not the panes")
        };
        assert_eq!(PaneState::from(panes[0].clone()).cwd, Path::new(&shown));
        let DaemonMsg::Stats(stats) = next() else {
            panic!("not the stats")
        };
        assert_eq!(stats.sessions[0].cwd, shown);
        assert_eq!(stats.sessions[0].files_touched, [shown].into());
    }
}
