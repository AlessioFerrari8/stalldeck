//! stalldeck: run several AI coding agents in one terminal, with live stats for each.

pub mod app;
pub mod claims;
pub mod client;
pub mod clip;
pub mod command;
pub mod config;
pub mod context;
pub mod ctl;
pub mod daemon;
pub mod emu;
pub mod frame;
pub mod front;
pub mod hub;
pub mod kept;
pub mod keymap;
pub mod keys;
pub mod layout;
pub mod limits;
#[cfg(stalltop)]
pub mod link;
pub mod marks;
pub mod model;
pub mod notices;
pub mod osc;
pub mod palette;
pub mod platform;
pub mod program;
pub mod proto;
pub mod pty;
pub mod reported;
pub mod runtime;
pub mod screen;
pub mod stats;
pub mod transport;
pub mod ui;
#[cfg(stalltop)]
pub mod usage;
pub mod wake;
pub mod watch;
