//! Linux and macOS. macOS keeps the XDG style too.

use super::Env;
use std::path::PathBuf;

/// The variable `name` as a path. Empty or relative values count as unset, as the XDG spec
/// asks.
fn absolute(env: Env, name: &str) -> Option<PathBuf> {
    env(name).map(PathBuf::from).filter(|p| p.is_absolute())
}

pub fn home_dir(env: Env) -> Option<PathBuf> {
    absolute(env, "HOME")
}

/// Where configuration lives: `$XDG_CONFIG_HOME/stalldeck`, else `$HOME/.config/stalldeck`.
pub fn config_dir(env: Env) -> Option<PathBuf> {
    let base = absolute(env, "XDG_CONFIG_HOME").or_else(|| home_dir(env).map(|h| h.join(".config")))?;
    Some(base.join("stalldeck"))
}

/// Where state lives: `$XDG_STATE_HOME/stalldeck`, else `$HOME/.local/state/stalldeck`.
pub fn state_dir(env: Env) -> Option<PathBuf> {
    let base = absolute(env, "XDG_STATE_HOME").or_else(|| home_dir(env).map(|h| h.join(".local/state")))?;
    Some(base.join("stalldeck"))
}

/// Why [`config_dir`] found nothing, to finish an error sentence.
pub fn config_dir_missing() -> &'static str {
    "neither XDG_CONFIG_HOME nor HOME is set"
}
