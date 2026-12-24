//! What a client can ask for, on the thread that reads from it. The Hub is locked only for the
//! short steps in between: starting and ending programs, and files, take a while.
//!
//! What a client sends is checked here, before anything is done with it (spec §4.2).

use super::Shared;
use super::audience::Audience;
use super::client::Client;
use super::sender::BUSY_PAUSE;
use crate::command::CommandLine;
use crate::hub::{GONE, Hub, Launch, LogLevel, clean_name, plain};
use crate::kept::{self, Known, LeftoverEnd};
use crate::keys;
use crate::layout::{self, SavedPane};
use crate::platform;
use crate::proto::{
    COMMAND_MINOR, ClientMsg, LayoutCommandView, Leftover, MarkOp, PaneId, ReplyBody, Request, UiState, WireKind,
    WireLeftoverEnd,
};
use crate::pty::{ClientEnv, Kind, Pane, Resize};
use anyhow::{Context, Result, bail, ensure};
use crossterm::event::{KeyEvent, KeyEventKind};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

/// The most arguments a client can give a program, and the most bytes in all of them: more than a
/// person types, and far less than fits a message.
const ARGS_MAX: usize = 1000;
const ARGS_BYTES_MAX: usize = 128 << 10;

/// The longest reason for a refusal, in characters. Some of it can be text of others: names of folders, the
/// `PATH` a program was looked for on.
const REFUSAL_MAX: usize = 2000;

/// What a client is answered whose pane comes too late.
const ENDING: &str = "the daemon is ending";

/// The size a client asks for, within what a pane can have.
fn clamp((rows, cols): (u16, u16)) -> (u16, u16) {
    (rows.clamp(2, 1000), cols.clamp(2, 1000))
}

/// Makes the size of `pane` that of `client`, and asks for the one the client shows it at. Returns
/// what is to be carried out for that.
fn claim(hub: &mut Hub, audience: &mut Audience, client: u64, pane: PaneId) -> Option<Resize> {
    let claimed = hub.panes.iter_mut().find(|p| p.id == pane)?;
    let (rows, cols) = claimed.claims.claim(client)?;
    let resize = claimed.ask_size(rows, cols)?;
    audience.refresh(hub);
    Some(resize)
}

/// Gives the panes their new sizes, with no lock of the Hub held. `first_done` runs when those that
/// could have it at once have theirs.
///
/// A resize needs the pane's emulator. Those that can have it get it before the panes are looked at,
/// which mostly saves a picture of the old size. The others hold up nobody but the thread that asked,
/// and not each other: a pane can be busy for a moment, because another client is just being sent its
/// picture, or for long.
pub fn carry_out_resizes(resizes: Vec<Resize>, first_done: impl FnOnce()) {
    let mut busy: Vec<Resize> = resizes.into_iter().filter_map(Resize::try_carry_out).collect();
    first_done();
    while busy.len() > 1 {
        thread::sleep(BUSY_PAUSE);
        busy = busy.into_iter().filter_map(Resize::try_carry_out).collect();
    }
    busy.into_iter().for_each(Resize::carry_out);
}

/// A layout opens only where no pane is (spec §4.1).
fn no_panes(hub: &Hub) -> Result<()> {
    let n = hub.panes.len();
    let panes = if n == 1 { "pane" } else { "panes" };
    ensure!(
        n == 0,
        "a daemon is running with {n} {panes}: attach with stalldeck, or kill-server first"
    );
    Ok(())
}

fn lossy(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// What the user is to read of a pane of a layout before it is run.
fn command_of(saved: &SavedPane) -> Option<LayoutCommandView> {
    let runs = saved.runs()?;
    Some(LayoutCommandView {
        cwd: lossy(&saved.cwd),
        argv: runs.argv,
        agent: runs.agent,
        name: saved.name.clone(),
    })
}

impl Shared {
    /// Does what `client` asks for. Of all messages only a request gets an answer.
    pub fn carry_out(&self, client: &Client, msg: ClientMsg) {
        match msg {
            ClientMsg::View { panes, ui } => self.show(client, panes, ui),
            ClientMsg::Scroll { pane, by } => self.scroll(client, pane, by),
            ClientMsg::Key { pane, key } => {
                let key = KeyEvent::from(key);
                // The key was typed when it went down.
                if key.kind != KeyEventKind::Release {
                    self.input(client, pane, |hub| hub.key(pane, key));
                }
            }
            ClientMsg::Paste { pane, text } => {
                self.input(client, pane, |hub| hub.paste(pane, &text));
            }
            ClientMsg::Wheel { pane, up, row, col } => {
                if !self.input(client, pane, |hub| hub.wheel(pane, up, (row, col))) {
                    let by = i32::from(keys::WHEEL_ROWS);
                    self.scroll(client, pane, if up { by } else { -by });
                }
            }
            ClientMsg::Resync { pane } => {
                client.view().resync(pane);
                client.look_again();
            }
            ClientMsg::Req { id, req } => {
                let ends = req == Request::KillServer;
                let done = self
                    .request(client, req)
                    .map_err(|e| plain(&format!("{e:#}"), REFUSAL_MAX));
                client.reply(id, done);
                if ends {
                    self.begin_end("the daemon was told to end");
                }
            }
            ClientMsg::Looking(looking) => self.with_hub(|hub, audience| {
                audience.looking(client.id, looking);
                audience.look(hub);
            }),
            ClientMsg::Mark { pane, op } => self.mark(client, pane, op),
            // A broadcast reaches no pane, and `Detach` ends the reading before it gets here.
            ClientMsg::Broadcast { .. } | ClientMsg::Detach => {}
        }
    }

    /// Has `client` be sent the pictures of `panes`, and of no others, and gives each whose size is
    /// its to set the size it has there (see [`crate::claims`]). Of a pane that is listed twice the
    /// last one counts, and one that is not there is left out.
    fn show(&self, client: &Client, panes: Vec<(PaneId, u16, u16)>, ui: UiState) {
        let sizes = panes.into_iter().map(|(pane, rows, cols)| (pane, clamp((rows, cols))));
        let sizes: HashMap<PaneId, (u16, u16)> = sizes.collect();
        let attaching = client.attaches_showing();
        let resizes: Vec<Resize> = self.with_hub(|hub, audience| {
            audience.viewed(hub, client.id, ui);
            audience.look(hub);
            let resized = hub.panes.iter_mut().filter_map(|pane| {
                let Some(&(rows, cols)) = sizes.get(&pane.id) else {
                    pane.unwatch(client.id);
                    pane.claims.hide(client.id);
                    return None;
                };
                pane.watch(client.id, client.watcher());
                let (rows, cols) = pane.claims.show(client.id, (rows, cols), attaching)?;
                pane.ask_size(rows, cols)
            });
            let resized: Vec<Resize> = resized.collect();
            if !resized.is_empty() {
                audience.refresh(hub);
            }
            resized
        });
        carry_out_resizes(resizes, || client.look_again());
    }

    /// Moves the client's own view of `pane`. A program that has exited takes no input, and what a
    /// client sends for a key or a paste there is the jump to its last screen: that gives the pane its
    /// size, or a smaller window could not get at those lines before the owner of the size leaves.
    /// Scroll mode ends with the same jump, and takes the size too.
    fn scroll(&self, client: &Client, pane: PaneId, by: i32) {
        let (there, resize) = self.with_hub(|hub, audience| {
            let Some(exited) = hub.pane(pane).map(Pane::exited) else {
                return (false, None);
            };
            let typed = exited && by == i32::MIN;
            let resize = typed.then(|| claim(hub, audience, client.id, pane));
            (true, resize.flatten())
        });
        if there {
            client.view().scroll(pane, by);
            carry_out_resizes(resize.into_iter().collect(), || client.look_again());
        }
    }

    /// Does what `client` asks of its marks in `pane`. The emulator is waited for without the Hub.
    fn mark(&self, client: &Client, pane: PaneId, op: MarkOp) {
        let Some(screen) = self.with_hub(|hub, _| hub.pane(pane).map(|p| p.screen().clone())) else {
            return;
        };
        let (gone, said) = {
            let mut view = client.view();
            let said = screen.read(|emu| view.mark(pane, op, emu));
            (view.unmarked(pane), said.flatten())
        };
        for msg in gone.into_iter().chain(said) {
            client.send(Arc::new(msg));
        }
        client.look_again();
    }

    /// Does `typed` with the Hub, and when there was a program to type to takes the client's own view
    /// of `pane` to the live screen and gives the pane the size the client shows it at. Returns whether
    /// there was.
    fn input(&self, client: &Client, pane: PaneId, typed: impl FnOnce(&mut Hub) -> bool) -> bool {
        let (there, resize) = self.with_hub(|hub, audience| {
            if !typed(hub) {
                return (false, None);
            }
            // Typing into a pane is looking at it.
            audience.looking(client.id, true);
            audience.look(hub);
            (true, claim(hub, audience, client.id, pane))
        });
        if there {
            client.view().to_live(pane);
            carry_out_resizes(resize.into_iter().collect(), || client.look_again());
        }
        there
    }

    fn request(&self, client: &Client, req: Request) -> Result<ReplyBody> {
        match req {
            Request::NewPane {
                kind,
                cwd,
                name,
                args,
                env,
                size,
            } => self.new_pane(client, kind, &cwd, name.as_deref(), &args, ClientEnv::new(env), size),
            Request::Close { pane } => {
                let closed = self.with_hub(|hub, _| hub.close(pane));
                drop(closed.context(GONE)?);
                Ok(ReplyBody::Done)
            }
            Request::Restart { pane, resume, env } => {
                let launch = self.with_hub(|hub, _| {
                    let old = hub.pane(pane).context(GONE)?;
                    // The pane is to be this client's: what the program prints as it starts is laid out
                    // for the size that one shows it at.
                    let size = old.claims.shown(client.id).unwrap_or_else(|| old.size());
                    hub.prepare_restart(pane, resume, size)
                })?;
                self.start(client, launch, ClientEnv::new(env)).map(ReplyBody::Pane)
            }
            Request::Rename { pane, name } => {
                self.with_hub(|hub, _| {
                    #[cfg(test)]
                    assert_ne!(name.as_deref(), Some(super::tests::PANIC), "asked for by a test");
                    hub.rename(pane, name.as_deref())
                })?;
                Ok(ReplyBody::Done)
            }
            Request::Move { pane, up } => {
                self.with_hub(|hub, _| hub.move_pane(pane, up))?;
                Ok(ReplyBody::Done)
            }
            Request::SaveLayout { name } => self.save_layout(client, &name),
            Request::LoadLayout {
                name,
                resume,
                env,
                size,
            } => self.load_layout(client, &name, resume, &ClientEnv::new(env), clamp(size), None),
            Request::LoadConfirmed {
                name,
                resume,
                env,
                size,
                commands,
            } => self.load_layout(
                client,
                &name,
                resume,
                &ClientEnv::new(env),
                clamp(size),
                Some(&commands),
            ),
            Request::NewCommand {
                cwd,
                argv,
                agent,
                name,
                env,
                size,
            } => {
                let runs = CommandLine {
                    argv,
                    agent: agent.as_deref().and_then(clean_name),
                };
                let launch = self.with_hub(|hub, _| hub.prepare_command(runs, Path::new(&cwd), clamp(size)));
                let mut launch = launch?;
                launch.name = name.as_deref().and_then(clean_name);
                self.start(client, launch, ClientEnv::new(env)).map(ReplyBody::Pane)
            }
            Request::KillServer => Ok(ReplyBody::Done),
            Request::Leftovers => {
                let left = self.with_hub(|hub, _| hub.leftovers().to_vec());
                let running = kept::still_running(&left, &platform::process_start).into_iter();
                let running = running.map(|Known { pid, command, .. }| Leftover { pid, command });
                Ok(ReplyBody::Leftovers(running.collect()))
            }
            Request::EndLeftovers { pids } => Ok(ReplyBody::LeftoversEnded(self.end_leftovers(&pids))),
        }
    }

    /// Ends those of `pids` that a daemon which died has left running, each with what is in its group, and
    /// nobody else: the list is the daemon's own, and whether each is still the same process is looked at
    /// right before. One that is over is still known by it, so that whoever else asks is not told that it was
    /// not ended.
    fn end_leftovers(&self, pids: &[u32]) -> Vec<(u32, WireLeftoverEnd)> {
        let left = self.with_hub(|hub, _| [hub.leftovers(), hub.settled_leftovers()].concat());
        let end = |&pid: &u32| (pid, kept::end_leftover(&left, pid, &platform::process_start));
        let ended: Vec<(u32, LeftoverEnd)> = pids.iter().map(end).collect();
        // One that could not be ended is still there to be listed.
        let over = ended.iter().filter(|(_, end)| *end != LeftoverEnd::Refused);
        let over: Vec<u32> = over.map(|&(pid, _)| pid).collect();
        self.with_hub(|hub, _| hub.forget_leftovers(&over));
        ended.into_iter().map(|(pid, end)| (pid, end.into())).collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn new_pane(
        &self,
        client: &Client,
        kind: WireKind,
        cwd: &str,
        name: Option<&str>,
        args: &[String],
        env: ClientEnv,
        size: (u16, u16),
    ) -> Result<ReplyBody> {
        ensure!(
            args.len() <= ARGS_MAX && args.iter().map(String::len).sum::<usize>() <= ARGS_BYTES_MAX,
            "too many arguments: at most {ARGS_MAX}, and {ARGS_BYTES_MAX} bytes in all"
        );
        let launch = self.with_hub(|hub, _| hub.prepare(kind.into(), Path::new(cwd), args, clamp(size)));
        let mut launch = launch?;
        launch.name = name.and_then(clean_name);
        self.start(client, launch, env).map(ReplyBody::Pane)
    }

    /// The slow step of a start and then the last one. The pane's size is that of `client`, which
    /// asked for it, and the program gets its variables, `env`. By the time this returns every client
    /// has been told of the pane, so an answer that names it comes after the list that has it.
    ///
    /// Once the end has begun no pane goes in: the panes are ended only once, and one that came after
    /// that would have a program nobody ends. It is ended here, by its drop.
    fn start(&self, client: &Client, mut launch: Launch, env: ClientEnv) -> Result<PaneId> {
        launch.env = env;
        let mut started = Some(launch.spawn());
        let inserted = self.with_hub(|hub, _| {
            let in_time = started.take_if(|_| !self.is_ending());
            in_time.map(|started| {
                let (id, left_over) = hub.insert(started);
                if let Ok(id) = &id
                    && let Some(pane) = hub.panes.iter_mut().find(|p| p.id == *id)
                {
                    // It was started at the size the client has for it, so there is nothing to resize.
                    pane.claims.claim(client.id);
                }
                (id, left_over)
            })
        });
        let Some((id, left_over)) = inserted else {
            bail!(ENDING);
        };
        drop(left_over);
        id
    }

    /// Where the layout `name` is or goes.
    fn layouts_dir(&self, name: &str) -> Result<PathBuf> {
        let max = layout::NAME_MAX;
        ensure!(
            layout::valid_name(name),
            "that is not a layout name: use up to {max} letters, digits, . _ -"
        );
        self.with_hub(|hub, _| hub.layouts_dir.clone())
            .with_context(|| format!("no place for layouts: {}", platform::config_dir_missing()))
    }

    fn save_layout(&self, client: &Client, name: &str) -> Result<ReplyBody> {
        ensure!(!layout::is_kept(name), layout::KEPT_BY_DAEMON);
        let dir = self.layouts_dir(name)?;
        let layout = self.with_hub(|hub, audience| hub.snapshot(audience.view_of(client.id).into()));
        let file = layout::save(&dir, name, &layout)?;
        Ok(ReplyBody::Saved(lossy(&file)))
    }

    /// Opens the panes of a layout one after the other. One that cannot start is an alert, and the
    /// others still open. A layout that runs commands of its own is only opened when `confirmed` has exactly
    /// those, which its user has read; without it the client is answered with them.
    fn load_layout(
        &self,
        client: &Client,
        name: &str,
        resume: bool,
        env: &ClientEnv,
        size: (u16, u16),
        confirmed: Option<&[LayoutCommandView]>,
    ) -> Result<ReplyBody> {
        let dir = self.layouts_dir(name)?;
        // One step: of two clients that find no panes only one goes on. And before the file is looked for:
        // with panes open it does not matter whether there is one. When there is none, both are let go.
        let (_under_way, hold) = self.with_hub(|hub, audience| {
            no_panes(hub)?;
            let under_way = audience.begin_load().context("another client is loading a layout")?;
            anyhow::Ok((under_way, hub.hold_last()))
        })?;
        #[cfg(test)]
        if let Some(on_load) = self.with_hub(|hub, _| hub.on_load.clone()) {
            on_load();
        }
        // What another client opened meanwhile was not written, for the hold.
        let let_go = |hold| {
            self.with_hub(|hub, _| {
                drop(hold);
                hub.save_again();
            })
        };
        let layout = match layout::load(&dir, name) {
            Ok(layout) => layout,
            Err(e) => {
                let_go(hold);
                return Err(e);
            }
        };
        let commands: Vec<LayoutCommandView> = layout.panes.iter().filter_map(command_of).collect();
        if confirmed.unwrap_or_default() != commands {
            let_go(hold);
            ensure!(
                confirmed.is_none(),
                "the layout has changed since it was shown: load it again"
            );
            ensure!(
                self.with_hub(|_, audience| audience.minor_of(client.id)) >= COMMAND_MINOR,
                "this layout runs commands of its own, which this stalldeck cannot show: use a newer one"
            );
            return Ok(ReplyBody::Confirm(commands));
        }
        // The saved focus, or the nearest pane before it that did open.
        let mut focus = None;
        let mut skipped = false;
        for (at, saved) in layout.panes.iter().enumerate() {
            if self.is_ending() {
                // Half a deck: `last` stays as it was, also for what is saved at the end.
                std::mem::forget(hold);
                bail!(ENDING);
            }
            match self.start_saved(client, name, saved, resume, env, size) {
                Ok(id) if at <= layout.focus || focus.is_none() => focus = Some(id),
                Ok(_) => {}
                Err(e) => {
                    skipped = true;
                    let pane = Kind::parse(&saved.kind).map_or(format!("pane {}", at + 1), |k| k.label().into());
                    let (title, body) = (format!("layout {name}"), format!("{pane} skipped: {e:#}"));
                    self.with_hub(|hub, _| hub.alert(None, LogLevel::Warn, title, body));
                }
            }
        }
        let ui = UiState {
            focus,
            grid: layout.grid,
            sidebar: layout.sidebar,
        };
        let ui = self.with_hub(|hub, audience| {
            // The end may have begun while the last pane was started, and then that one did not go in.
            if self.is_ending() {
                std::mem::forget(hold);
            } else if skipped {
                hub.keep_last_until_changed(hold);
            } else {
                drop(hold);
                hub.save_again();
            }
            audience.viewed(hub, client.id, ui)
        });
        Ok(ReplyBody::Loaded { ui })
    }

    fn start_saved(
        &self,
        client: &Client,
        layout: &str,
        saved: &SavedPane,
        resume: bool,
        env: &ClientEnv,
        size: (u16, u16),
    ) -> Result<PaneId> {
        let launch = self.with_hub(|hub, _| hub.prepare_saved(layout, saved, resume, size))?;
        self.start(client, launch, env.clone())
    }
}
