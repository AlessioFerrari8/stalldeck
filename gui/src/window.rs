//! The window: it sleeps until there is a key, news from the daemon or a step of an animation, and then shows
//! what has changed.

use crate::fonts::{self, Fonts};
use crate::install::APP_ID;
use crate::keys::{self, Press, Shortcut};
use crate::screen::{Cursor, Grid, Mark, Paper, Screen};
use crate::select::Selection;
use crate::{clipboard, notice, path, snapshot};
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use crossterm::event::{KeyModifiers, MouseButton as Button, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::layout::{Position, Rect};
use stalldeck::app::{Action, Deck, Mode, Prefix};
use stalldeck::client::Link;
use stalldeck::front::{GOODBYE, Way, on_mouse};
use stalldeck::{platform, ui};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::ModifiersState;
use winit::platform::startup_notify::{self, EventLoopExtStartupNotify, WindowAttributesExtStartupNotify};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{CursorIcon, Theme, Window, WindowId};

/// How long the size of the window has to stay before the programs in the panes are given theirs: each new size
/// has them draw everything again, and a window that is pulled larger has a hundred.
const SETTLED: Duration = Duration::from_millis(120);
/// Clicks that follow each other within this time on one cell belong together.
const DOUBLE: Duration = Duration::from_millis(400);
/// Sizes of the text in points.
const POINTS: std::ops::RangeInclusive<f32> = 6.0..=40.0;
/// Names a PNG file that the window writes each frame to, for a look at it from a test.
const DUMP: &str = "STALLDECK_APP_DUMP";

/// What wakes the window beside its own events.
pub enum News {
    /// The daemon sent something.
    Daemon,
    /// The attempt to attach is over.
    Attached(Result<(Link, bool)>),
    /// Where the user's shell looks for programs.
    Path(path::Answer),
    /// What was asked of the clipboard.
    Paste(String),
    /// This process is to end.
    Quit,
}

/// Shows the deck of `setup` in a window until that is closed, and with no deck to show, why there is none: a
/// window that the desktop starts has nobody who reads stderr.
pub fn run(setup: Result<(Way, Deck)>) -> Result<()> {
    match setup {
        Ok((way, deck)) => show(Some(way), deck),
        Err(why) => {
            // Also where no window opens, what there was to say is what counts.
            let _ = show(None, never_attached(&why));
            Err(why)
        }
    }
}

/// A deck that has no daemon and is to get none.
fn never_attached(why: &anyhow::Error) -> Deck {
    let mut deck = Deck::new(Prefix(']'), "/".into());
    deck.lose(&format!("{why:#}"));
    deck
}

fn show(way: Option<Way>, deck: Deck) -> Result<()> {
    let event_loop = EventLoop::<News>::with_user_event().build();
    let event_loop = event_loop.context("cannot open a window: this needs a Wayland session")?;
    let news = event_loop.create_proxy();
    let quit = news.clone();
    platform::daemon_signals(move || drop(quit.send_event(News::Quit))).context("cannot listen for signals")?;

    let pending = Arc::new(AtomicBool::new(false));
    let wake = way.as_ref().map(|way| way.wake.clone()).unwrap_or_default();
    let (told, daemon) = (pending.clone(), news.clone());
    let bridge = move || {
        let mut seen = 0;
        loop {
            wake.wait(seen, None);
            seen = wake.count();
            // One is enough, however much comes before the window gets to it.
            if !told.swap(true, Ordering::SeqCst) && daemon.send_event(News::Daemon).is_err() {
                return;
            }
        }
    };
    std::thread::Builder::new()
        .name("news".into())
        .spawn(bridge)
        .context("cannot start a thread")?;

    let (family, points) = fonts::preferred();
    let paper = Paper::default();
    let cursor = paper.cursor.clone();
    let mut app = App {
        fonts: Fonts::open(&family, pixels(points, 1.0))?,
        usual: points,
        points,
        way,
        deck,
        link: None,
        news,
        pending,
        attaching: false,
        was_attached: false,
        became: None,
        view: None,
        terminal: Terminal::new(paper)?,
        cursor,
        screen: Screen::default(),
        clipboard: None,
        held: ModifiersState::empty(),
        active: false,
        mouse: PhysicalPosition::default(),
        wheel: 0.0,
        clicks: (0, None),
        held_left: false,
        pointer: Position::default(),
        selection: None,
        chosen: String::new(),
        next: None,
        resized: None,
        dump: std::env::var_os(DUMP).map(PathBuf::from),
        late: false,
        failed: None,
    };
    if app.way.is_some() {
        app.start()?;
    }
    event_loop.run_app(&mut app).context("the window ended")?;
    app.failed.map_or(Ok(()), Err)
}

/// Hands `store` what `deck` has to go to the clipboard, each with whether it is for the middle click only:
/// what a program asks for, where `--osc52` lets it (spec §3.3), and what the user has copied, which needs no
/// flag. Returns the latter, for `Ctrl+Shift+C`.
fn store_copy(deck: &mut Deck, mut store: impl FnMut(String, bool)) -> Option<String> {
    if let Some(text) = deck.pending_copy.take() {
        store(text, false);
    }
    let copied = deck.copied.take()?;
    store(copied.text.clone(), copied.by_mouse);
    Some(copied.text)
}

/// The size of letters of `points` on a screen that shows everything `scale` times as large.
fn pixels(points: f32, scale: f64) -> f32 {
    points * 96.0 / 72.0 * scale as f32
}

/// The window itself, once it is there.
struct View {
    window: Rc<Window>,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    grid: Grid,
}

struct App {
    /// `None` when none was found: there is a window only to say why.
    way: Option<Way>,
    deck: Deck,
    /// The connection to the daemon, also one that is over.
    link: Option<Link>,
    news: EventLoopProxy<News>,
    /// Whether there is news of the daemon that was not looked at yet.
    pending: Arc<AtomicBool>,
    attaching: bool,
    was_attached: bool,
    /// What became of the panes of a daemon that is gone.
    became: Option<&'static str>,
    view: Option<View>,
    fonts: Fonts,
    /// The size of the text in points, as the desktop has it and as it is now.
    usual: f32,
    points: f32,
    terminal: Terminal<Paper>,
    cursor: Rc<Cursor>,
    screen: Screen,
    clipboard: Option<clipboard::Clipboard>,
    held: ModifiersState,
    /// Whether the window has the keyboard.
    active: bool,
    mouse: PhysicalPosition<f64>,
    /// Turns of the wheel that are not a whole notch yet.
    wheel: f64,
    /// Whether the left button is down, and the cell the pointer was last at while it is.
    held_left: bool,
    pointer: Position,
    /// How many clicks came in a row, and when and where the last one was.
    clicks: (u32, Option<(Instant, Position)>),
    selection: Option<Selection>,
    /// The text selected last, which is copied also when the program has drawn over it since.
    chosen: String,
    /// When something that moves takes its next step.
    next: Option<Instant>,
    /// When the window got the size it has, while the programs do not know.
    resized: Option<Instant>,
    dump: Option<PathBuf>,
    /// The shell did not give its `PATH` in time, and the deck has yet to say so.
    late: bool,
    /// Why the window could not go on.
    failed: Option<anyhow::Error>,
}

impl App {
    fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<View> {
        let mut attributes = Window::default_attributes()
            .with_title("StallDeck")
            .with_name(APP_ID, "")
            .with_theme(Some(Theme::Dark))
            .with_inner_size(LogicalSize::new(1280, 800))
            .with_min_inner_size(LogicalSize::new(480, 320));
        if let Some(token) = event_loop.read_token_from_env() {
            startup_notify::reset_activation_token_env();
            attributes = attributes.with_activation_token(token);
        }
        let window = Rc::new(event_loop.create_window(attributes).context("cannot open a window")?);
        let failed = |e: softbuffer::SoftBufferError| anyhow!("cannot draw in the window: {e}");
        let context = softbuffer::Context::new(window.clone()).map_err(failed)?;
        let surface = softbuffer::Surface::new(&context, window.clone()).map_err(failed)?;
        self.fonts.resize(pixels(self.points, window.scale_factor()));
        self.clipboard = clipboard::Clipboard::of(&window, self.news.clone());
        let PhysicalSize { width, height } = window.inner_size();
        let grid = Grid::new(width.max(1), height.max(1), self.fonts.cell);
        Ok(View { window, surface, grid })
    }

    /// Asks the shell for its `PATH`, and goes for the daemon.
    fn start(&mut self) -> Result<()> {
        self.deck.lose("starting…");
        let (tell, path) = std::sync::mpsc::channel();
        let news = self.news.clone();
        let ask = move || {
            if let Some(answer) = path::of_shell() {
                // One who waits to start a daemon is let go when there is no `PATH` to come.
                if let path::Answer::Path(path) = &answer {
                    let _ = tell.send(path.clone());
                }
                drop(tell);
                let _ = news.send_event(News::Path(answer));
            }
        };
        std::thread::Builder::new()
            .name("shell".into())
            .spawn(ask)
            .context("cannot start a thread")?;
        self.attach(Some(path));
        Ok(())
    }

    /// Goes for the daemon on a thread of its own, which says with [`News::Attached`] what came of it. One that is
    /// to be started is started with the `PATH` that comes over `path`: it keeps it for as long as it runs.
    fn attach(&mut self, path: Option<Receiver<String>>) {
        let (Some(mut way), news) = (self.way.clone(), self.news.clone()) else {
            return;
        };
        self.attaching = true;
        self.became = None;
        let work = move || {
            let there = matches!(way.place.connect(), Ok(Some(_)));
            if !there && let Some(path) = path.and_then(|path| path.recv().ok()) {
                way.daemon_env = vec![("PATH".into(), path.into())];
            }
            let _ = news.send_event(News::Attached(way.reach()()));
        };
        if let Err(e) = std::thread::Builder::new().name("attach".into()).spawn(work) {
            self.attached(Err(e.into()));
        }
    }

    fn attached(&mut self, result: Result<(Link, bool)>) {
        self.attaching = false;
        let Some(way) = &self.way else { return };
        let settled = result.and_then(|(mut link, started)| {
            way.settle(&mut self.deck, &mut link, started)?;
            Ok(link)
        });
        match settled {
            Ok(link) => {
                self.link = Some(link);
                self.was_attached = true;
                path::say_late(&mut self.late, &mut self.deck);
                self.exchange();
            }
            Err(e) => self.deck.lose(&way.not_attached(&e)),
        }
        self.redraw();
    }

    /// Takes what the daemon has sent and sends what is for it.
    fn exchange(&mut self) {
        self.pending.store(false, Ordering::SeqCst);
        let Some(link) = &mut self.link else { return };
        if self.deck.lost.is_some() {
            return;
        }
        let more = self.deck.exchange(link);
        self.copy_out();
        let (Some(way), Some(link)) = (&self.way, &self.link) else {
            return;
        };
        if more {
            // There may be more, after what else is waiting.
            way.wake.raise();
        }
        if self.deck.lost.is_some() {
            self.became = way.what_became(&self.deck, link);
        }
    }

    /// Sees to what the user has copied or a program wants on the clipboard, which a message of the daemon
    /// brings, or under `--osc52 ask` the user's own input lets through.
    fn copy_out(&mut self) {
        let clipboard = &self.clipboard;
        let selected = store_copy(&mut self.deck, |text, primary| {
            if let Some(clipboard) = clipboard {
                clipboard.store(text, primary);
            }
        });
        if let Some(text) = selected {
            self.chosen = text;
        }
    }

    fn redraw(&self) {
        if let Some(view) = &self.view {
            view.window.request_redraw();
        }
    }

    /// The pane that text is being selected in, which stays as it was while the button is down. Not under a
    /// dialog that came up meanwhile, nor when the pane is elsewhere by now.
    fn holding(&self) -> Option<Rect> {
        let area = self.selection.as_ref().filter(|selection| selection.held)?.area;
        let shown = self.deck.lost.is_none() && matches!(self.deck.mode, Mode::Normal | Mode::Scroll);
        (shown && self.inside(area.as_position()) == Some(area)).then_some(area)
    }

    fn draw(&mut self) -> Result<()> {
        self.screen.hold = self.holding();
        let Some(view) = &mut self.view else { return Ok(()) };
        let now = Utc::now();
        self.terminal.backend_mut().size = view.grid.size();
        let (deck, attaching, became) = (&mut self.deck, self.attaching, self.became);
        let (was_attached, again) = (self.was_attached, self.way.is_some());
        let drawn = self.terminal.draw(|f| {
            if was_attached {
                ui::render(f, deck, now);
            }
            if let Some(why) = &deck.lost {
                notice::render(f, why, became, attaching, again);
            }
        })?;
        let frame = drawn.buffer;
        let cursor = self.cursor.get().filter(|_| self.deck.lost.is_none());
        let solid = self.active;
        let mark = |selection: Option<&Selection>, screen: &Screen| {
            let chosen = selection.and_then(|s| Some((s.area, s.ends(|at| screen.letter(at))?)));
            move |at: Position| match (chosen, cursor) {
                (Some((area, ends)), _) if Selection::covers(area, ends, at) => Mark::Selected,
                (_, Some(cursor)) if cursor == at => Mark::Cursor { solid },
                _ => Mark::None,
            }
        };
        let marks = mark(self.selection.as_ref(), &self.screen);
        let mut changed = self.screen.take(frame, marks);
        // The marks go with the text: once the program has drawn something else there, they mean nothing.
        let stale = self
            .selection
            .as_ref()
            .is_some_and(|s| !s.held && s.text != self.screen.chosen(s));
        if stale {
            self.selection = None;
            let marks = mark(None, &self.screen);
            changed |= self.screen.take(frame, marks);
        }

        let (width, height) = (view.grid.width, view.grid.height);
        if changed {
            let failed = |e: softbuffer::SoftBufferError| anyhow!("cannot draw in the window: {e}");
            let side = |pixels: u32| NonZeroU32::new(pixels).unwrap_or(NonZeroU32::MIN);
            view.surface.resize(side(width), side(height)).map_err(failed)?;
            let mut buffer = view.surface.buffer_mut().map_err(failed)?;
            let age = buffer.age();
            let damage = self.screen.paint(&mut buffer, &view.grid, &mut self.fonts, age);
            if let Some(file) = &self.dump {
                // Whole or not at all, for who looks at it meanwhile.
                let half = file.with_extension("half");
                snapshot::write_png(&half, &buffer, width, height)?;
                std::fs::rename(&half, file)?;
            }
            let rects = damage.into_iter().map(|[x, y, width, height]| softbuffer::Rect {
                x,
                y,
                width: side(width),
                height: side(height),
            });
            // The next redraw waits until this one was shown: none are drawn that nobody sees.
            view.window.pre_present_notify();
            buffer.present_with_damage(&rects.collect::<Vec<_>>()).map_err(failed)?;
        }

        if self.resized.is_none() {
            self.deck.report_view();
        }
        if let Some(link) = self.link.as_ref().filter(|_| self.deck.lost.is_none()) {
            self.deck.send(link);
        }
        self.next = Some(Instant::now() + ui::steady_for(&self.deck, Utc::now()));
        Ok(())
    }

    /// The window or its cells have another size.
    fn resize(&mut self) {
        let Some(view) = &mut self.view else { return };
        let PhysicalSize { width, height } = view.window.inner_size();
        view.grid = Grid::new(width.max(1), height.max(1), self.fonts.cell);
        self.screen.forget();
        self.selection = None;
        self.resized = Some(Instant::now());
        self.redraw();
    }

    fn resize_text(&mut self, points: f32) {
        self.points = points.clamp(*POINTS.start(), *POINTS.end());
        let scale = self.view.as_ref().map_or(1.0, |view| view.window.scale_factor());
        self.fonts.resize(pixels(self.points, scale));
        self.resize();
    }

    fn act(&mut self, action: Action, event_loop: &ActiveEventLoop) {
        match action {
            Action::None => {}
            Action::Detach => event_loop.exit(),
            Action::Reconnect if self.attaching || self.way.is_none() => {}
            Action::Reconnect => {
                let cut_off = self.deck.cut_off;
                self.deck.lose("reconnecting…");
                self.deck.cut_off = cut_off;
                self.attach(None);
            }
        }
        if self.deck.pending_detach {
            event_loop.exit();
        }
        self.copy_out();
        // At once, and not with the next frame: the program's answer is what is waited for.
        if let Some(link) = self.link.as_ref().filter(|_| self.deck.lost.is_none()) {
            self.deck.send(link);
        }
        self.redraw();
    }

    fn shortcut(&mut self, shortcut: Shortcut) {
        match shortcut {
            Shortcut::Copy if self.chosen.is_empty() => {}
            Shortcut::Copy => {
                if let Some(clipboard) = &self.clipboard {
                    clipboard.store(self.chosen.clone(), false);
                }
            }
            Shortcut::Paste => self.paste(false),
            Shortcut::Larger => self.resize_text(self.points + 1.0),
            Shortcut::Smaller => self.resize_text(self.points - 1.0),
            Shortcut::Usual => self.resize_text(self.usual),
        }
    }

    /// Asks for the clipboard, or for what was selected last anywhere. It comes as [`News::Paste`].
    fn paste(&self, primary: bool) {
        if let Some(clipboard) = &self.clipboard {
            clipboard.load(primary);
        }
    }

    /// The cell under the mouse.
    fn at(&self) -> Position {
        let grid = self.view.as_ref().map(|view| view.grid);
        grid.map_or(Position::default(), |grid| grid.at(self.mouse.x, self.mouse.y))
    }

    fn area(&self) -> Rect {
        let grid = self.view.as_ref().map(|view| view.grid);
        grid.map_or(Rect::default(), |grid| Rect::from((Position::default(), grid.size())))
    }

    /// The inside of the pane at `at`, when that is in one.
    fn inside(&self, at: Position) -> Option<Rect> {
        let frames = ui::layout(self.area(), &self.deck);
        let mut insides = frames.panes.iter().map(|(_, pane)| ui::inside(*pane));
        insides.find(|inside| inside.contains(at))
    }

    fn mouse(&mut self, kind: MouseEventKind, event_loop: &ActiveEventLoop) {
        let at = self.at();
        let event = MouseEvent {
            kind,
            column: at.x,
            row: at.y,
            modifiers: KeyModifiers::NONE,
        };
        let action = on_mouse(self.area(), &mut self.deck, event);
        self.act(action, event_loop);
    }

    fn button(&mut self, state: ElementState, button: MouseButton, event_loop: &ActiveEventLoop) {
        match (button, state) {
            (MouseButton::Left, ElementState::Pressed) => {
                let (at, now) = (self.at(), Instant::now());
                let (count, last) = self.clicks;
                let again = last.is_some_and(|(when, place)| place == at && now - when < DOUBLE);
                let count = if again { count + 1 } else { 1 };
                self.clicks = (count, Some((now, at)));
                // A click that takes a dialog away selects nothing: what was on screen there was the dialog.
                let plain = matches!(self.deck.mode, Mode::Normal | Mode::Scroll);
                self.mouse(MouseEventKind::Down(Button::Left), event_loop);
                (self.held_left, self.pointer) = (true, at);
                // A daemon that cannot select leaves the window to select in the cells it shows.
                let here = plain && self.deck.lost.is_none() && !self.deck.selects();
                let inside = self.inside(at).filter(|_| here);
                self.selection = inside.map(|area| Selection::new(area, at, count));
            }
            (MouseButton::Left, ElementState::Released) => {
                self.held_left = false;
                self.mouse(MouseEventKind::Up(Button::Left), event_loop);
                self.select();
            }
            (MouseButton::Middle, ElementState::Pressed) if self.inside(self.at()).is_some() => {
                // Into the pane under the mouse, which is no click for a selection.
                let frames = ui::layout(self.area(), &self.deck);
                if let Some(i) = frames.focus_at(self.at()) {
                    self.deck.click(i);
                    self.act(Action::None, event_loop);
                }
                self.paste(true);
            }
            _ => {}
        }
    }

    /// The button is up: what lies between is the selection, which others can paste from now on.
    fn select(&mut self) {
        let Some(selection) = &mut self.selection else { return };
        selection.held = false;
        selection.text = self.screen.chosen(selection);
        let text = selection.text.clone();
        if text.is_empty() {
            self.selection = None;
        } else {
            self.chosen = text;
            if let Some(clipboard) = &self.clipboard {
                clipboard.store(self.chosen.clone(), true);
            }
        }
        self.redraw();
    }

    fn wheel(&mut self, delta: MouseScrollDelta, event_loop: &ActiveEventLoop) {
        // A notch scrolls three lines, and a touchpad as far as the fingers go.
        self.wheel += match delta {
            MouseScrollDelta::LineDelta(_, y) => f64::from(y),
            MouseScrollDelta::PixelDelta(by) => by.y / f64::from(3 * self.fonts.cell.h),
        };
        let notches = self.wheel.trunc();
        self.wheel -= notches;
        let kind = if notches > 0.0 {
            MouseEventKind::ScrollUp
        } else {
            MouseEventKind::ScrollDown
        };
        for _ in 0..notches.abs() as u32 {
            self.mouse(kind, event_loop);
        }
    }

    /// Ends the program with `e`, which is said on the way out.
    fn fail(&mut self, e: anyhow::Error, event_loop: &ActiveEventLoop) {
        self.failed = Some(e);
        event_loop.exit();
    }
}

impl ApplicationHandler<News> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.view.is_some() {
            return;
        }
        match self.open(event_loop) {
            Ok(view) => {
                self.view = Some(view);
                self.redraw();
            }
            Err(e) => self.fail(e, event_loop),
        }
    }

    fn new_events(&mut self, _: &ActiveEventLoop, cause: StartCause) {
        if !matches!(cause, StartCause::ResumeTimeReached { .. }) {
            return;
        }
        let now = Instant::now();
        if self.resized.is_some_and(|at| at + SETTLED <= now) {
            self.resized = None;
            self.redraw();
        }
        // Set again by the redraw, so a window that is not shown, which gets none, sleeps on.
        if self.next.is_some_and(|at| at <= now) {
            self.next = None;
            self.redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let times = [self.next, self.resized.map(|at| at + SETTLED)];
        let first = times.into_iter().flatten().min();
        event_loop.set_control_flow(first.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, news: News) {
        match news {
            News::Daemon => {
                self.exchange();
                self.redraw();
            }
            News::Attached(result) => self.attached(result),
            News::Path(path::Answer::Path(path)) => {
                path::use_in(&mut self.deck, &path);
                if let Some(way) = &mut self.way {
                    way.daemon_env = vec![("PATH".into(), path.into())];
                }
                self.redraw();
            }
            News::Path(path::Answer::Late) => {
                self.late = true;
                path::say_late(&mut self.late, &mut self.deck);
                self.redraw();
            }
            News::Paste(text) => {
                self.deck.on_paste(&text);
                self.act(Action::None, event_loop);
            }
            News::Quit => event_loop.exit(),
        }
        if self.deck.pending_detach {
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.draw() {
                    self.fail(e, event_loop);
                }
            }
            WindowEvent::Resized(_) => self.resize(),
            WindowEvent::ScaleFactorChanged { .. } => self.resize_text(self.points),
            WindowEvent::Focused(active) => {
                self.active = active;
                self.deck.looking(active);
                self.redraw();
            }
            WindowEvent::ModifiersChanged(held) => self.held = held.state(),
            WindowEvent::KeyboardInput {
                event, is_synthetic, ..
            } => {
                if event.state != ElementState::Pressed || is_synthetic {
                    return;
                }
                let taken = |key: &_| self.deck.takes(key);
                match keys::press(&event.logical_key, event.text.as_deref(), self.held, taken) {
                    Press::Window(shortcut) => self.shortcut(shortcut),
                    Press::Deck(keys) => {
                        for key in keys {
                            let action = self.deck.on_key(key);
                            self.act(action, event_loop);
                        }
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.mouse = position;
                let at = self.at();
                if self.held_left && self.deck.gripped().is_some() {
                    if std::mem::replace(&mut self.pointer, at) != at {
                        self.mouse(MouseEventKind::Drag(Button::Left), event_loop);
                    }
                } else if let Some(selection) = self.selection.as_mut().filter(|s| s.held) {
                    if selection.drag(at) {
                        self.redraw();
                    }
                } else if let Some(view) = &self.view {
                    let text = self.deck.lost.is_none() && self.inside(at).is_some();
                    let selects = matches!(
                        self.deck.mode,
                        Mode::Normal | Mode::Scroll | Mode::Found { .. } | Mode::Copy { .. }
                    );
                    let over_text = text && selects;
                    let icon = if over_text {
                        CursorIcon::Text
                    } else {
                        CursorIcon::Default
                    };
                    view.window.set_cursor(icon);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => self.button(state, button, event_loop),
            WindowEvent::MouseWheel { delta, .. } => self.wheel(delta, event_loop),
            _ => {}
        }
    }

    /// The panes go on without the window, which says goodbye. All that talks to the display goes before the
    /// connection to it does.
    fn exiting(&mut self, _: &ActiveEventLoop) {
        let clipboard = self.clipboard.take();
        self.view = None;
        if let Some(link) = self.link.take()
            && self.deck.lost.is_none()
        {
            let empty = Deck::new(self.deck.prefix, "/".into());
            std::mem::replace(&mut self.deck, empty).detach(link, GOODBYE);
        }
        if clipboard.is_some_and(|clipboard| !clipboard.close()) {
            // It waits for a program that does not hand over its text, on a connection that is about to go.
            std::process::exit(i32::from(self.failed.is_some()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent};
    use stalldeck::app::Copied;

    #[test]
    fn what_stopped_the_window_from_starting_is_said_in_it() {
        let cause = anyhow!("No such file").context("cannot find the program stalldeck");
        let mut deck = never_attached(&cause);
        let why = deck.lost.clone().unwrap();
        assert!(why.contains("cannot find the program stalldeck: No such file"), "{why}");
        let key = |c| KeyEvent::from(KeyCode::Char(c));
        assert!(matches!(deck.on_key(key('q')), Action::Detach), "and it can be closed");
    }

    #[test]
    fn what_is_to_go_to_the_clipboard_is_put_there_once() {
        let mut deck = never_attached(&anyhow!("no daemon"));
        let mut stored = Vec::new();
        deck.pending_copy = Some("hello".into());
        for _ in 0..2 {
            assert_eq!(
                store_copy(&mut deck, |text, primary| stored.push((text, primary))),
                None
            );
        }
        assert_eq!(
            (stored, deck.pending_copy.take()),
            (vec![("hello".to_string(), false)], None)
        );
        // What the mouse selected is for the middle click; what the keys copied is for the clipboard.
        for by_mouse in [true, false] {
            let mut stored = Vec::new();
            deck.copied = Some(Copied {
                text: "mine".into(),
                by_mouse,
            });
            let chosen = store_copy(&mut deck, |text, primary| stored.push((text, primary)));
            assert_eq!(
                (chosen.as_deref(), stored),
                (Some("mine"), vec![("mine".to_string(), by_mouse)])
            );
        }
    }
}
