//! Matches panes to the sessions stalltop found in the transcripts.
//!
//! A pane runs one agent process; that agent writes a transcript that stalltop turns into a
//! `Session`. The link is what lets the sidebar show context, tokens and cost for each pane.

use crate::model::Agent;
use chrono::{DateTime, Duration, Utc};
use stalltop::model::{Session, Status};
use stalltop::procfs::ProcessTable;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// What the matcher needs to know about a pane.
#[derive(Debug, Clone)]
pub struct PaneKey {
    pub id: u64,
    pub agent: Option<Agent>,
    pub pid: Option<u32>,
    pub cwd: PathBuf,
    pub spawned_at: DateTime<Utc>,
}

/// `pane id -> index into sessions`.
pub fn assign(panes: &[PaneKey], sessions: &[Session], procs: &dyn ProcessTable) -> HashMap<u64, usize> {
    let mut out: HashMap<u64, usize> = HashMap::new();
    let mut taken: HashSet<usize> = HashSet::new();
    let all = procs.all();

    // 1. Exact: the session's process is the pane's process or one of its descendants.
    for pane in panes {
        let (Some(agent), Some(root)) = (pane.agent, pane.pid) else {
            continue;
        };
        let family = descendants(root, &all);
        let hit = sessions
            .iter()
            .enumerate()
            .filter(|(i, s)| {
                Agent::try_from(s.agent) == Ok(agent)
                    && !taken.contains(i)
                    && s.pid.is_some_and(|p| family.contains(&p))
            })
            .max_by_key(|(_, s)| s.started_at)
            .map(|(i, _)| i);
        if let Some(i) = hit {
            taken.insert(i);
            out.insert(pane.id, i);
        }
    }

    // 2. Fallback for agents whose process cannot be tied to the pane: same agent and
    //    directory, started after the pane (the agent takes a moment to write anything).
    for pane in panes {
        let Some(agent) = pane.agent else { continue };
        if out.contains_key(&pane.id) {
            continue;
        }
        let earliest = pane.spawned_at - Duration::seconds(2);
        let hit = sessions
            .iter()
            .enumerate()
            .filter(|(i, s)| {
                Agent::try_from(s.agent) == Ok(agent)
                    && !taken.contains(i)
                    && s.pid.is_none_or(|p| !is_foreign(p, &all, panes))
                    && s.cwd == pane.cwd
                    && s.started_at >= earliest
                    && !matches!(s.status, Status::Dead { .. })
            })
            .max_by_key(|(_, s)| s.started_at)
            .map(|(i, _)| i);
        if let Some(i) = hit {
            taken.insert(i);
            out.insert(pane.id, i);
        }
    }
    out
}

/// `pid` plus every process below it.
pub fn descendants(root: u32, all: &[stalltop::procfs::ProcInfo]) -> HashSet<u32> {
    let mut family = HashSet::from([root]);
    // The table is small; repeat until no new child shows up.
    loop {
        let before = family.len();
        for p in all {
            if family.contains(&p.ppid) {
                family.insert(p.pid);
            }
        }
        if family.len() == before {
            return family;
        }
    }
}

/// True when the process belongs to some other pane than the one being matched
/// (so a fallback match must not steal it).
fn is_foreign(pid: u32, all: &[stalltop::procfs::ProcInfo], panes: &[PaneKey]) -> bool {
    panes
        .iter()
        .filter_map(|p| p.pid)
        .any(|root| descendants(root, all).contains(&pid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use stalltop::model::Agent as St;
    use stalltop::procfs::ProcInfo;

    struct Procs(Vec<ProcInfo>);
    impl ProcessTable for Procs {
        fn get(&self, pid: u32) -> Option<ProcInfo> {
            self.0.iter().find(|p| p.pid == pid).cloned()
        }
        fn all(&self) -> Vec<ProcInfo> {
            self.0.clone()
        }
    }

    fn proc(pid: u32, ppid: u32) -> ProcInfo {
        ProcInfo {
            pid,
            ppid,
            start_time: 0,
            argv: vec![],
            cwd: None,
        }
    }

    fn t(sec: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + sec, 0).unwrap()
    }

    fn session(agent: St, id: &str, pid: Option<u32>, cwd: &str, started: i64) -> Session {
        stalltop::model::into_session(
            agent,
            id,
            pid,
            std::path::Path::new(cwd),
            t(started),
            Status::Idle,
            &Default::default(),
            t(started + 5),
        )
    }

    fn pane(id: u64, agent: Option<Agent>, pid: u32, cwd: &str, spawned: i64) -> PaneKey {
        PaneKey {
            id,
            agent,
            pid: Some(pid),
            cwd: PathBuf::from(cwd),
            spawned_at: t(spawned),
        }
    }

    #[test]
    fn matches_by_process_tree() {
        // pane shell 100 -> node 101 -> claude 102
        let procs = Procs(vec![proc(100, 1), proc(101, 100), proc(102, 101), proc(200, 1)]);
        let sessions = vec![
            session(St::Claude, "outside", Some(200), "/p", 10),
            session(St::Claude, "inside", Some(102), "/p", 10),
        ];
        let panes = [pane(1, Some(Agent::Claude), 100, "/p", 0)];
        assert_eq!(assign(&panes, &sessions, &procs).get(&1), Some(&1));
    }

    #[test]
    fn two_panes_in_the_same_directory_get_their_own_session() {
        let procs = Procs(vec![proc(100, 1), proc(102, 100), proc(110, 1), proc(112, 110)]);
        let sessions = vec![
            session(St::Claude, "a", Some(102), "/p", 10),
            session(St::Claude, "b", Some(112), "/p", 12),
        ];
        let panes = [
            pane(1, Some(Agent::Claude), 100, "/p", 0),
            pane(2, Some(Agent::Claude), 110, "/p", 1),
        ];
        let m = assign(&panes, &sessions, &procs);
        assert_eq!((m.get(&1), m.get(&2)), (Some(&0), Some(&1)));
    }

    #[test]
    fn falls_back_to_directory_and_start_time() {
        let procs = Procs(vec![proc(100, 1)]);
        let sessions = vec![
            session(St::Gemini, "old", None, "/p", -500),
            session(St::Gemini, "new", None, "/p", 4),
            session(St::Gemini, "elsewhere", None, "/q", 4),
        ];
        let panes = [pane(1, Some(Agent::Gemini), 100, "/p", 0)];
        assert_eq!(assign(&panes, &sessions, &procs).get(&1), Some(&1));
    }

    #[test]
    fn fallback_does_not_steal_a_session_of_another_pane() {
        let procs = Procs(vec![proc(100, 1), proc(110, 1), proc(112, 110)]);
        let sessions = vec![session(St::Claude, "b", Some(112), "/p", 5)];
        // Pane 1 has no process-tree match; the only session lives under pane 2.
        let panes = [
            pane(1, Some(Agent::Claude), 100, "/p", 0),
            pane(2, Some(Agent::Claude), 110, "/p", 0),
        ];
        let m = assign(&panes, &sessions, &procs);
        assert_eq!(m.get(&2), Some(&0));
        assert_eq!(m.get(&1), None);
    }

    #[test]
    fn shells_and_other_agents_never_match() {
        let procs = Procs(vec![proc(100, 1), proc(101, 100)]);
        let sessions = vec![session(St::Codex, "x", Some(101), "/p", 1)];
        let panes = [pane(1, None, 100, "/p", 0), pane(2, Some(Agent::Claude), 100, "/p", 0)];
        assert!(assign(&panes, &sessions, &procs).is_empty());
    }
}
