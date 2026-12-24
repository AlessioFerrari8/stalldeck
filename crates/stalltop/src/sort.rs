//! Table ordering.

use crate::model::Session;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    Status,
    Cost,
    Tokens,
    Age,
}

impl SortMode {
    pub fn next(self) -> Self {
        match self {
            SortMode::Status => SortMode::Cost,
            SortMode::Cost => SortMode::Tokens,
            SortMode::Tokens => SortMode::Age,
            SortMode::Age => SortMode::Status,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortMode::Status => "status",
            SortMode::Cost => "cost",
            SortMode::Tokens => "tokens",
            SortMode::Age => "age",
        }
    }
}

/// Status: stuck sessions first, then most recently active. The others: largest first
/// (Age: oldest first). Ties fall back to the session key so rows never jump around.
pub fn sort_sessions(sessions: &mut [Session], mode: SortMode) {
    sessions.sort_by(|a, b| {
        let primary = match mode {
            SortMode::Status => a
                .status
                .rank()
                .cmp(&b.status.rank())
                .then(b.last_activity.cmp(&a.last_activity)),
            SortMode::Cost => b.cost_usd.unwrap_or(-1.0).total_cmp(&a.cost_usd.unwrap_or(-1.0)),
            SortMode::Tokens => b.tokens.total().cmp(&a.tokens.total()),
            SortMode::Age => a.started_at.cmp(&b.started_at),
        };
        primary.then_with(|| a.key().cmp(&b.key()))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Activity, Agent, Session, Status, TokenUsage, into_session};
    use chrono::{DateTime, Utc};

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn s(id: &str, status: Status, last: &str, tokens: u64) -> Session {
        let mut a = Activity::default();
        a.add_usage(
            utc(last),
            &TokenUsage {
                input: tokens,
                ..Default::default()
            },
            Some(tokens as f64),
        );
        into_session(
            Agent::Claude,
            id,
            None,
            id.as_ref(),
            utc("2026-09-26T10:00:00Z"),
            status,
            &a,
            utc("2026-09-26T12:00:00Z"),
        )
    }

    #[test]
    fn stuck_first_then_recent() {
        let mut v = vec![
            s("idle", Status::Idle, "2026-09-26T11:59:00Z", 1),
            s("work-old", Status::Working { quiet_secs: 0 }, "2026-09-26T11:00:00Z", 1),
            s("work-new", Status::Working { quiet_secs: 0 }, "2026-09-26T11:58:00Z", 1),
            s(
                "needs",
                Status::NeedsYou {
                    what: "x".into(),
                    since: utc("2026-09-26T11:00:00Z"),
                },
                "2026-09-26T11:00:00Z",
                1,
            ),
        ];
        sort_sessions(&mut v, SortMode::Status);
        let ids: Vec<_> = v.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["needs", "work-new", "work-old", "idle"]);
    }

    #[test]
    fn tokens_descending() {
        let mut v = vec![
            s("a", Status::Idle, "2026-09-26T11:00:00Z", 5),
            s("b", Status::Idle, "2026-09-26T11:00:00Z", 50),
        ];
        sort_sessions(&mut v, SortMode::Tokens);
        assert_eq!(v[0].id, "b");
    }

    #[test]
    fn modes_cycle() {
        assert_eq!(SortMode::Status.next().next().next().next(), SortMode::Status);
    }
}
