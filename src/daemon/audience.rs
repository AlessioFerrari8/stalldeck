//! What every client is told, and the view the next one starts from.

use super::client::Client;
use crate::hub::{Hub, HubEvent, View};
use crate::model::pane_status;
use crate::proto::{
    COMMAND_MINOR, DaemonMsg, DaemonOpts, LIMITS_MINOR, LogEntryView, PaneCommandView, PaneId, PaneMeta,
    PaneReportView, REPORT_MINOR, SessionView, StatsView, UiState, WireKind,
};
use chrono::Utc;
use std::collections::HashSet;
use std::sync::{Arc, Weak};

/// The clients that are attached, and the whole states as they were last sent.
///
/// It is only used with the Hub locked, by whoever just changed the Hub or looked at it: every
/// client then gets the same messages in the same order, and nobody can tell them about an older
/// Hub after a newer one. **Each client has, or has waiting for it, exactly the states kept here.**
/// One that attaches is given these, not newer ones that the others do not have: what is compared
/// with what was sent would not tell it when such a state goes back to the older one.
pub struct Audience {
    members: Vec<Member>,
    /// Every client that attached and whose thread has not let go of it yet: one that is not told
    /// anything any more may still have a request that is being carried out.
    attached: HashSet<u64>,
    /// Whether any client has ever attached.
    had_client: bool,
    /// The view the next client starts from: the last one any client reported, or a layout brought.
    ui: UiState,
    panes: Arc<DaemonMsg>,
    /// `None` before the first poll.
    stats: Option<Arc<DaemonMsg>>,
    limits: Arc<DaemonMsg>,
    reports: Arc<DaemonMsg>,
    commands: Arc<DaemonMsg>,
    /// Alive while a client loads a layout.
    load: Weak<LoadUnderWay>,
}

struct Member {
    client: Arc<Client>,
    /// The minor of the protocol it speaks: what was added after that one is not sent to it.
    minor: u16,
    /// What it last reported of its own.
    ui: Option<UiState>,
    /// Whether it is before its user, as far as it has said.
    looking: bool,
}

/// Held by the thread that loads a layout, so that the load is over however it ends.
pub struct LoadUnderWay;

impl Audience {
    pub fn new(hub: &mut Hub) -> Audience {
        // Whoever attaches finds these in the log.
        hub.take_events();
        Audience {
            members: Vec::new(),
            attached: HashSet::new(),
            had_client: false,
            ui: UiState {
                focus: hub.panes.first().map(|p| p.id),
                grid: false,
                sidebar: true,
            },
            panes: Arc::new(panes(hub)),
            stats: stats(hub).map(Arc::new),
            limits: Arc::new(limits(hub)),
            reports: Arc::new(reports(hub)),
            commands: Arc::new(commands(hub)),
            load: Weak::new(),
        }
    }

    /// Takes `client` in, with its first messages already queued.
    pub fn join(&mut self, hub: &mut Hub, client: &Arc<Client>, minor: u16, opts: &DaemonOpts) {
        // What a thread that panicked had left to tell is in the log by now, and no news to this one.
        self.tell(hub);
        self.count_history(hub);
        let attached = DaemonMsg::Attached {
            ui: self.ui,
            log: hub.log.iter().map(LogEntryView::from).collect(),
            process_data: hub.has_process_data(),
            layouts_dir: hub.layouts_dir.as_ref().map(|d| d.to_string_lossy().into_owned()),
        };
        let first = [Arc::new(DaemonMsg::Options(opts.clone())), Arc::new(attached)];
        // The limits come last: whoever only lists the panes reads up to them. That no program says anything is
        // what a client takes for granted.
        let reports = Some(&self.reports).filter(|r| !matches!(&***r, DaemonMsg::Reports(all) if all.is_empty()));
        // Before the panes, so that none of them is ever drawn without the name of what it runs.
        let commands = Some(&self.commands).filter(|c| !matches!(&***c, DaemonMsg::Commands(all) if all.is_empty()));
        let states = [
            commands,
            Some(&self.panes),
            self.stats.as_ref(),
            reports,
            Some(&self.limits),
        ];
        for msg in first.into_iter().chain(states.into_iter().flatten().cloned()) {
            if let Some(msg) = fitted(&msg, minor) {
                client.send(msg);
            }
        }
        self.members.push(Member {
            client: client.clone(),
            minor,
            ui: None,
            looking: true,
        });
        self.attached.insert(client.id);
        self.had_client = true;
    }

    /// Has the panes that are sent to the next client say how much history there is by now. The others
    /// are not told, as that comes with the frames, but one that only lists the panes gets none.
    fn count_history(&mut self, hub: &mut Hub) {
        let mut told = self.told_panes().to_vec();
        for state in hub.pane_states() {
            if let Some(pane) = told.iter_mut().find(|p| p.id == state.id) {
                pane.history = PaneMeta::from(&state).history;
            }
        }
        self.panes = Arc::new(DaemonMsg::Panes(told));
    }

    /// The panes as every client has them by now, but for how much history each has.
    pub fn told_panes(&self) -> &[PaneMeta] {
        match &*self.panes {
            DaemonMsg::Panes(panes) => panes,
            _ => &[],
        }
    }

    #[cfg(test)]
    pub fn members(&self) -> usize {
        self.members.len()
    }

    #[cfg(test)]
    pub fn member(&self, client: u64) -> Option<Arc<Client>> {
        let member = self.members.iter().find(|m| m.client.id == client);
        member.map(|m| m.client.clone())
    }

    /// The thread that served `client` is done with it, whether it ever attached or not.
    pub fn leave(&mut self, client: u64) {
        self.members.retain(|m| m.client.id != client);
        self.attached.remove(&client);
    }

    /// How many clients are attached.
    pub fn clients(&self) -> usize {
        self.attached.len()
    }

    pub fn had_client(&self) -> bool {
        self.had_client
    }

    /// Tells every client what happened in the Hub since the last time.
    pub fn tell(&mut self, hub: &mut Hub) {
        for event in hub.take_events() {
            match event {
                HubEvent::Alert(entry) => self.send(&Arc::new(DaemonMsg::Alert((&entry).into()))),
                HubEvent::Bell => self.send(&Arc::new(DaemonMsg::Bell)),
                HubEvent::PanesChanged => self.refresh(hub),
                // Each client decides for itself whether it does that (spec §3.3).
                HubEvent::Clipboard { pane, text } => self.send(&Arc::new(DaemonMsg::Clipboard { pane, text })),
                HubEvent::Notify { title, body } => {
                    if hub.desktop {
                        crate::stats::notify_desktop(&title, &body);
                    }
                }
            }
        }
    }

    /// Sends the panes, the reports and the limits if they are not what was last sent. This is also how a change
    /// that is no event is noticed: a title, an exit, a limit that is over.
    pub fn refresh(&mut self, hub: &mut Hub) {
        // Before the panes, as for one that attaches.
        let commands = commands(hub);
        if !same(&self.commands, &commands) {
            let commands = Arc::new(commands);
            self.send(&commands);
            self.commands = commands;
        }
        let panes = panes(hub);
        if !same(&self.panes, &panes) {
            self.move_focus(&panes);
            let panes = Arc::new(panes);
            self.send(&panes);
            self.panes = panes;
        }
        let reports = reports(hub);
        if !same(&self.reports, &reports) {
            let reports = Arc::new(reports);
            self.send(&reports);
            self.reports = reports;
            // The sessions carry what is reported too, also for a client that knows nothing of reports.
            self.refresh_stats(hub);
        }
        let limits = limits(hub);
        if !same(&self.limits, &limits) {
            let limits = Arc::new(limits);
            self.send(&limits);
            self.limits = limits;
        }
    }

    /// Sends what the last poll found, if it is not what was last sent. For after a poll: nothing
    /// else changes it.
    pub fn refresh_stats(&mut self, hub: &Hub) {
        if let Some(stats) = stats(hub)
            && !self.stats.as_ref().is_some_and(|sent| same(sent, &stats))
        {
            let stats = Arc::new(stats);
            self.send(&stats);
            self.stats = Some(stats);
        }
    }

    /// Queues `msg` for every client. One that is gone, or too slow, is not a member any more.
    pub fn send(&mut self, msg: &Arc<DaemonMsg>) {
        self.members
            .retain(|m| fitted(msg, m.minor).is_none_or(|msg| m.client.send(msg)));
    }

    /// Has the sender of `client` look at its panes.
    pub fn look_again(&self, client: u64) {
        let members = self.members.iter().filter(|m| m.client.id == client);
        members.for_each(|m| m.client.look_again());
    }

    /// Keeps the view `client` reported, as its own and for the next one that attaches. A pane that
    /// was closed or restarted while the report was on its way is not focused again: the client's
    /// own focus, which followed the panes, stays. Returns what was kept.
    pub fn viewed(&mut self, hub: &Hub, client: u64, ui: UiState) -> UiState {
        let gone = ui.focus.is_some_and(|id| hub.pane(id).is_none());
        let focus = if gone { self.view_of(client).focus } else { ui.focus };
        self.ui = UiState { focus, ..ui };
        if let Some(member) = self.members.iter_mut().find(|m| m.client.id == client) {
            member.ui = Some(self.ui);
        }
        self.ui
    }

    /// Takes what `client` says of being before its user.
    pub fn looking(&mut self, client: u64, looking: bool) {
        if let Some(member) = self.members.iter_mut().find(|m| m.client.id == client) {
            member.looking = looking;
        }
    }

    /// Tells the Hub which panes somebody has before them: the focused one of each client that has said what it
    /// shows and is being looked at. The clients are told when that takes a mark off a pane.
    pub fn look(&mut self, hub: &mut Hub) {
        let looking = self.members.iter().filter(|m| m.looking);
        if hub.looked_at(looking.filter_map(|m| m.ui?.focus).collect()) {
            self.refresh(hub);
        }
    }

    /// The view that is kept with the panes, for the next daemon: the one that the next client gets.
    pub fn kept_view(&self) -> View {
        self.ui.into()
    }

    /// What `client` shows, as far as it has said.
    pub fn view_of(&self, client: u64) -> UiState {
        let member = self.members.iter().find(|m| m.client.id == client);
        member.and_then(|m| m.ui).unwrap_or(self.ui)
    }

    /// The minor of the protocol that `client` speaks; 0 for one that is not a member.
    pub fn minor_of(&self, client: u64) -> u16 {
        let member = self.members.iter().find(|m| m.client.id == client);
        member.map_or(0, |m| m.minor)
    }

    /// Lets a layout be loaded while the answer is alive, or `None` while another one is.
    pub fn begin_load(&mut self) -> Option<Arc<LoadUnderWay>> {
        if self.load.strong_count() > 0 {
            return None;
        }
        let load = Arc::new(LoadUnderWay);
        self.load = Arc::downgrade(&load);
        Some(load)
    }

    /// Moves each focus that is on a pane that has gone to the one now in its place, which is the new
    /// one after a restart, or else to the last.
    fn move_focus(&mut self, panes: &DaemonMsg) {
        let (DaemonMsg::Panes(before), DaemonMsg::Panes(now)) = (&*self.panes, panes) else {
            return;
        };
        let place = |panes: &[PaneMeta], id: PaneId| panes.iter().position(|p| p.id == id);
        let members = self.members.iter_mut().filter_map(|m| m.ui.as_mut());
        for ui in members.chain([&mut self.ui]) {
            if let Some(id) = ui.focus
                && place(now, id).is_none()
            {
                let there = place(before, id).and_then(|i| now.get(i));
                ui.focus = there.or(now.last()).map(|p| p.id);
            }
        }
    }
}

/// `msg` as a client of protocol 2.`minor` can read it.
fn fitted(msg: &Arc<DaemonMsg>, minor: u16) -> Option<Arc<DaemonMsg>> {
    match &**msg {
        DaemonMsg::Limits(view) if minor < LIMITS_MINOR => Some(Arc::new(DaemonMsg::Limits(view.for_minor(minor)))),
        DaemonMsg::Reports(_) if minor < REPORT_MINOR => None,
        DaemonMsg::Commands(_) if minor < COMMAND_MINOR => None,
        // A kind it cannot read would cost it the whole list.
        DaemonMsg::Panes(panes) if minor < COMMAND_MINOR => {
            let known = |p: &PaneMeta| match p.kind {
                WireKind::Command => PaneMeta {
                    kind: WireKind::Shell,
                    ..p.clone()
                },
                _ => p.clone(),
            };
            Some(Arc::new(DaemonMsg::Panes(panes.iter().map(known).collect())))
        }
        _ => Some(msg.clone()),
    }
}

/// Whether two states of one kind say the same to a client. How much history a pane has is left out,
/// as it grows with every line and comes with the pane's frames, and so is when a poll ran.
fn same(sent: &DaemonMsg, new: &DaemonMsg) -> bool {
    match (sent, new) {
        (DaemonMsg::Panes(sent), DaemonMsg::Panes(new)) => {
            let same = |(sent, new): (&PaneMeta, &PaneMeta)| {
                let history = sent.history;
                *sent == PaneMeta { history, ..new.clone() }
            };
            sent.len() == new.len() && sent.iter().zip(new).all(same)
        }
        (DaemonMsg::Stats(sent), DaemonMsg::Stats(new)) => {
            // Named one by one: what is added to the message has to be added here to compile.
            let StatsView {
                at: _,
                sessions,
                links,
                ledger,
                levels,
            } = new;
            (&sent.sessions, &sent.links, &sent.ledger, &sent.levels) == (sessions, links, ledger, levels)
        }
        _ => sent == new,
    }
}

fn panes(hub: &mut Hub) -> DaemonMsg {
    DaemonMsg::Panes(hub.pane_states().iter().map(PaneMeta::from).collect())
}

fn limits(hub: &Hub) -> DaemonMsg {
    DaemonMsg::Limits((&hub.limits_view(Utc::now())).into())
}

fn commands(hub: &Hub) -> DaemonMsg {
    let all = hub.commands().map(|(pane, runs)| PaneCommandView {
        pane,
        argv: runs.argv.clone(),
        agent: runs.agent.clone(),
    });
    DaemonMsg::Commands(all.collect())
}

fn reports(hub: &Hub) -> DaemonMsg {
    DaemonMsg::Reports(hub.reports().iter().map(PaneReportView::from).collect())
}

/// The last poll and what the Hub has worked out from all of them. What the Hub keeps in no order is
/// sorted, or the same poll twice would not look the same.
fn stats(hub: &Hub) -> Option<DaemonMsg> {
    let update = hub.update.as_ref()?;
    let index = |i: usize| u32::try_from(i).unwrap_or(u32::MAX);
    let mut links: Vec<(PaneId, u32)> = update.links.iter().map(|(&id, &i)| (id, index(i))).collect();
    links.sort_unstable();
    let mut levels: Vec<(String, u8)> = hub.ctx_levels.iter().map(|(k, &level)| (k.clone(), level)).collect();
    levels.sort_unstable();
    let mut sessions: Vec<SessionView> = update.snapshot.sessions.iter().map(Into::into).collect();
    for report in hub.reports() {
        let linked = update
            .links
            .get(&report.pane)
            .and_then(|&i| Some((i, sessions.get_mut(i)?)));
        if let Some((i, view)) = linked {
            let read = &update.snapshot.sessions[i].status;
            if let Some(status) = pane_status(report.status.as_ref(), Some(read), None, false) {
                view.status = status.into();
            }
        }
    }
    Some(DaemonMsg::Stats(StatsView {
        at: update.snapshot.at,
        sessions,
        links,
        ledger: hub.ledger.iter().map(|(k, entry)| (k.clone(), entry.into())).collect(),
        levels,
    }))
}
