//! What a client can ask for, on the thread that reads from it. The Hub is locked only for the
//! short steps in between: starting and ending programs, and files, take a while.
//!
//! What a client sends is checked here, before anything is done with it (spec §4.2).

use super::Shared;
use super::client::Client;
use crate::hub::{GONE, Launch, LogLevel, View, clean_name, existing_dirs};
use crate::layout::{self, SavedPane};
use crate::platform;
use crate::proto::{ClientMsg, PaneId, ReplyBody, Request, UiState, WireKind};
use crate::pty::Kind;
use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};

/// The most arguments a client can give a program, and the most bytes in all of them: more than a
/// person types, and far less than fits a message.
const ARGS_MAX: usize = 1000;
const ARGS_BYTES_MAX: usize = 128 << 10;

/// The size a client asks for, within what a pane can have.
fn clamp((rows, cols): (u16, u16)) -> (u16, u16) {
    (rows.clamp(2, 1000), cols.clamp(2, 1000))
}

fn lossy(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl Shared {
    /// Does what `client` asks for. Of all messages only a request gets an answer.
    pub fn carry_out(&self, client: &Client, msg: ClientMsg) {
        match msg {
            ClientMsg::View { panes: _, ui } => {
                self.with_hub(|hub, audience| audience.viewed(hub, client.id, ui));
            }
            ClientMsg::Req { id, req } => {
                let ends = req == Request::KillServer;
                let done = self.request(client, req).map_err(|e| format!("{e:#}"));
                client.reply(id, done);
                if ends {
                    self.begin_end("the daemon was told to end");
                }
            }
            // Screens and input are not served, and a broadcast reaches no pane.
            ClientMsg::Scroll { .. }
            | ClientMsg::Key { .. }
            | ClientMsg::Paste { .. }
            | ClientMsg::Broadcast { .. }
            | ClientMsg::Resync { .. }
            | ClientMsg::Detach => {}
        }
    }

    fn request(&self, client: &Client, req: Request) -> Result<ReplyBody> {
        match req {
            // `env` is not applied, here and below: a client can send anything, and only the variables
            // the spec lists may reach a program (§4.3).
            Request::NewPane {
                kind,
                cwd,
                name,
                args,
                env: _,
                size,
            } => self.new_pane(kind, &cwd, name.as_deref(), &args, size),
            Request::Close { pane } => {
                let closed = self.with_hub(|hub, _| hub.close(pane));
                drop(closed.context(GONE)?);
                Ok(ReplyBody::Done)
            }
            Request::Restart { pane, resume, env: _ } => {
                let launch = self.with_hub(|hub, _| {
                    let size = hub.pane(pane).context(GONE)?.size();
                    hub.prepare_restart(pane, resume, size)
                })?;
                self.start(launch).map(ReplyBody::Pane)
            }
            Request::Rename { pane, name } => {
                self.with_hub(|hub, _| {
                    #[cfg(test)]
                    assert_ne!(name.as_deref(), Some(super::tests::PANIC), "asked for by a test");
                    hub.rename(pane, name.as_deref())
                })?;
                Ok(ReplyBody::Done)
            }
            Request::SaveLayout { name } => self.save_layout(client, &name),
            Request::LoadLayout {
                name,
                resume,
                env: _,
                size,
            } => self.load_layout(client, &name, resume, clamp(size)),
            Request::RecentDirs => {
                let dirs = self.with_hub(|hub, _| hub.recent_dirs());
                Ok(ReplyBody::Dirs(existing_dirs(dirs).iter().map(|d| lossy(d)).collect()))
            }
            Request::KillServer => Ok(ReplyBody::Done),
        }
    }

    fn new_pane(
        &self,
        kind: WireKind,
        cwd: &str,
        name: Option<&str>,
        args: &[String],
        size: (u16, u16),
    ) -> Result<ReplyBody> {
        ensure!(
            args.len() <= ARGS_MAX && args.iter().map(String::len).sum::<usize>() <= ARGS_BYTES_MAX,
            "too many arguments: at most {ARGS_MAX}, and {ARGS_BYTES_MAX} bytes in all"
        );
        let launch = self.with_hub(|hub, _| hub.prepare(kind.into(), Path::new(cwd), args, clamp(size)));
        let mut launch = launch?;
        launch.name = name.and_then(clean_name);
        self.start(launch).map(ReplyBody::Pane)
    }

    /// The slow step of a start and then the last one. By the time it returns every client has been
    /// told of the pane, so an answer that names it comes after the list that has it.
    fn start(&self, launch: Launch) -> Result<PaneId> {
        let started = launch.spawn();
        let (id, left_over) = self.with_hub(|hub, _| hub.insert(started));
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
        let dir = self.layouts_dir(name)?;
        let layout = self.with_hub(|hub, audience| {
            let UiState { focus, grid, sidebar } = audience.view_of(client.id);
            hub.snapshot(View { focus, grid, sidebar })
        });
        let file = layout::save(&dir, name, &layout)?;
        Ok(ReplyBody::Saved(lossy(&file)))
    }

    /// Opens the panes of a layout one after the other. One that cannot start is an alert, and the
    /// others still open.
    fn load_layout(&self, client: &Client, name: &str, resume: bool, size: (u16, u16)) -> Result<ReplyBody> {
        let layout = layout::load(&self.layouts_dir(name)?, name)?;
        // One step: of two clients that find no panes only one goes on.
        let _under_way = self.with_hub(|hub, audience| {
            let n = hub.panes.len();
            let panes = if n == 1 { "pane" } else { "panes" };
            ensure!(
                n == 0,
                "a daemon is running with {n} {panes}: attach with stalldeck, or kill-server first"
            );
            audience.begin_load().context("another client is loading a layout")
        })?;
        // The saved focus, or the nearest pane before it that did open.
        let mut focus = None;
        for (at, saved) in layout.panes.iter().enumerate() {
            if self.is_ending() {
                bail!("the daemon is ending");
            }
            match self.start_saved(name, saved, resume, size) {
                Ok(id) if at <= layout.focus || focus.is_none() => focus = Some(id),
                Ok(_) => {}
                Err(e) => {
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
        let ui = self.with_hub(|hub, audience| audience.viewed(hub, client.id, ui));
        Ok(ReplyBody::Loaded { ui })
    }

    fn start_saved(&self, layout: &str, saved: &SavedPane, resume: bool, size: (u16, u16)) -> Result<PaneId> {
        let launch = self.with_hub(|hub, _| hub.prepare_saved(layout, saved, resume, size))?;
        self.start(launch)
    }
}
