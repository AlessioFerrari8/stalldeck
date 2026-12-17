//! What differs between systems, so that nothing else in the crate has to know which one it
//! runs on.

use std::ffi::OsString;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

/// Looks up an environment variable. The process's own is [`process_env`]; tests pass a fake
/// one, so none of them has to change the real environment.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// The environment of this process.
pub fn process_env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// What the terminal has for the deck.
#[derive(Debug, PartialEq)]
pub enum Tty {
    /// Bytes to read.
    Input,
    /// Nothing within the timeout.
    Quiet,
    /// Hung up: the window was closed or the multiplexer killed.
    Gone,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    /// A fake environment holding only `vars`.
    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let map: HashMap<String, OsString> = vars.iter().map(|&(k, v)| (k.into(), v.into())).collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn config_dir_prefers_xdg_config_home() {
        let e = env(&[("XDG_CONFIG_HOME", "/c"), ("HOME", "/h")]);
        assert_eq!(config_dir(&e), Some(PathBuf::from("/c/stalldeck")));
    }

    #[test]
    fn config_dir_falls_back_to_home_dot_config() {
        let e = env(&[("HOME", "/h")]);
        assert_eq!(config_dir(&e), Some(PathBuf::from("/h/.config/stalldeck")));
    }

    #[test]
    fn empty_and_relative_values_are_ignored() {
        let fallback = Some(PathBuf::from("/h/.config/stalldeck"));
        for bad in ["", "rel/path"] {
            let e = env(&[("XDG_CONFIG_HOME", bad), ("HOME", "/h")]);
            assert_eq!(config_dir(&e), fallback, "XDG_CONFIG_HOME={bad:?}");
            let e = env(&[("HOME", bad)]);
            assert_eq!(home_dir(&e), None, "HOME={bad:?}");
            assert_eq!(config_dir(&e), None, "HOME={bad:?}");
            assert_eq!(state_dir(&e), None, "HOME={bad:?}");
        }
    }

    #[test]
    fn state_dir_uses_xdg_state_home_then_local_state() {
        let e = env(&[("XDG_STATE_HOME", "/s"), ("HOME", "/h")]);
        assert_eq!(state_dir(&e), Some(PathBuf::from("/s/stalldeck")));
        let e = env(&[("HOME", "/h")]);
        assert_eq!(state_dir(&e), Some(PathBuf::from("/h/.local/state/stalldeck")));
    }

    #[test]
    fn no_home_means_no_directories() {
        let e = env(&[]);
        assert_eq!(home_dir(&e), None);
        assert_eq!(config_dir(&e), None);
        assert_eq!(state_dir(&e), None);
    }
}
