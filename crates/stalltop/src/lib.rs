//! The library half of [stalltop](https://github.com/AlessioFerrari8/StallTop): it reads what AI coding
//! agents leave on disk (sessions, status, cost, limits). Copied here so that stalldeck builds on its own.

pub mod alerts;
pub mod limits;
pub mod model;
pub mod notify;
pub mod pricing;
pub mod procfs;
pub mod providers;
pub mod sort;
pub mod status;
pub mod tail;
