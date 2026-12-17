//! The runtime directory: where the daemon's socket and the limits files live (spec §4.2).

use crate::platform::{self, Env, SOCKET_PATH_MAX};
use anyhow::{Result, bail};
use std::io;
use std::path::{Path, PathBuf};

/// The daemon's socket, in the runtime directory.
pub const SOCKET: &str = "sock";
/// The limits tap's directory, in the runtime directory (spec §6.5).
pub const LIMITS: &str = "limits";

/// Creates the private directory `path` or checks the one there (spec §4.2).
pub fn ensure_dir(path: &Path) -> io::Result<()> {
    platform::ensure_private_dir(path)
}

/// Where the daemon's socket is: `flag` (`--socket`), else `STALLDECK_SOCKET`, else `sock` in
/// the runtime directory. A path the system cannot bind is an error that names the limit.
pub fn socket_path(env: Env, flag: Option<&Path>) -> Result<PathBuf> {
    let path = match flag {
        Some(flag) if flag.as_os_str().is_empty() => bail!("--socket was given an empty path"),
        Some(flag) => flag.to_path_buf(),
        None => match env("STALLDECK_SOCKET").filter(|v| !v.is_empty()) {
            Some(value) => PathBuf::from(value),
            None => match platform::runtime_dir(env) {
                Some(dir) => dir.join(SOCKET),
                None => bail!("no runtime directory: {}", platform::config_dir_missing()),
            },
        },
    };
    let len = path.as_os_str().len();
    if len > SOCKET_PATH_MAX {
        bail!(
            "socket path {} is {len} bytes, longer than the {SOCKET_PATH_MAX} this system allows",
            path.display()
        );
    }
    Ok(path)
}

/// The directory a client looked in for `socket`, for `stalldeck ls` and every "not found"
/// message, so that two clients that disagree about it show why.
pub fn looked_in(socket: &Path) -> String {
    let dir = socket
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    format!("looked in {}", dir.display())
}

/// The message for a socket with no daemon behind it.
pub fn no_daemon(socket: &Path) -> String {
    format!("no daemon is running ({})", looked_in(socket))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::SOCKET_PATH_MAX;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let vars: Vec<(String, String)> = vars.iter().map(|&(k, v)| (k.into(), v.into())).collect();
        move |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.into())
    }

    #[test]
    fn socket_path_honours_the_override() {
        let e = env(&[("STALLDECK_SOCKET", "/from/env/sock")]);
        assert_eq!(socket_path(&e, None).unwrap(), PathBuf::from("/from/env/sock"));
        // The flag comes before the variable.
        let flag = Path::new("/from/flag/sock");
        assert_eq!(socket_path(&e, Some(flag)).unwrap(), flag);
        assert_eq!(socket_path(&env(&[]), Some(flag)).unwrap(), flag);

        // Exactly at the limit is fine; one byte more names the limit and the path.
        let at_limit = format!("/{}", "s".repeat(SOCKET_PATH_MAX - 1));
        assert_eq!(
            socket_path(&env(&[]), Some(Path::new(&at_limit))).unwrap(),
            PathBuf::from(&at_limit)
        );
        let long = format!("{at_limit}s");
        for err in [
            socket_path(&env(&[]), Some(Path::new(&long))).unwrap_err(),
            socket_path(&env(&[("STALLDECK_SOCKET", &long)]), None).unwrap_err(),
        ] {
            let msg = format!("{err:#}");
            assert!(msg.contains(&SOCKET_PATH_MAX.to_string()), "{msg}");
            assert!(msg.contains(&long), "{msg}");
        }

        // An empty variable counts as unset; an empty flag is a mistake.
        // `XDG_RUNTIME_DIR` is set so that Linux looks at nothing on disk.
        let unset = socket_path(&env(&[("XDG_RUNTIME_DIR", "/x")]), None).unwrap();
        let empty = socket_path(&env(&[("XDG_RUNTIME_DIR", "/x"), ("STALLDECK_SOCKET", "")]), None).unwrap();
        assert_eq!(empty, unset);
        assert_eq!(unset.file_name().unwrap(), SOCKET);
        assert!(socket_path(&env(&[]), Some(Path::new(""))).is_err());
    }

    #[test]
    fn not_found_messages_name_the_directory() {
        let socket = Path::new("/run/user/1000/stalldeck/sock");
        for msg in [no_daemon(socket), looked_in(socket)] {
            assert!(msg.contains("/run/user/1000/stalldeck"), "{msg}");
        }
        assert!(no_daemon(socket).contains("no daemon"));
    }

    #[test]
    fn ensure_dir_is_the_private_check() {
        let base = crate::platform::testing::TempDir::new("runtime-ensure");
        let dir = base.path().join("run");
        ensure_dir(&dir).unwrap();
        assert_eq!(crate::platform::testing::mode_of(&dir).unwrap_or(0o700), 0o700);
        crate::platform::testing::set_mode(&dir, 0o755).unwrap();
        if crate::platform::testing::mode_of(&dir).is_some() {
            assert!(ensure_dir(&dir).is_err());
        }
    }
}
