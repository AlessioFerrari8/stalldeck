//! The limits dock's data (spec §6.5): what the agents report about their own limits.

pub mod agy;
pub mod banner;
#[cfg(stalltop)]
pub mod codex;
pub mod collect;
pub mod launch;
pub mod snapshot;
pub mod tap;
pub mod warn;

pub use snapshot::{
    AgentLimits, LimitAgent, LimitsView, Reading, Shown, Source, Window, age_label, merge, reset_label, view,
};
