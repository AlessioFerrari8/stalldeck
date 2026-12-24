//! Launching Claude and agy with the tap (spec §6.5.5 and §6.5.14): their panes get
//! `--settings <file>` first, a private settings file whose status line runs
//! `stalldeck __statusline [--agy] <limits dir>`, unless the user's own status line, the user's own
//! `--settings` or `STALLDECK_CLAUDE_TAP` (`STALLDECK_AGY_TAP`) says otherwise. Nothing here touches
//! the pane's environment.

use super::tap::Tapped;
use crate::platform::{self, Env};
use crate::pty::Kind;
use crate::runtime;
use std::io;
use std::path::{Path, PathBuf};

/// Claude's settings file, in the limits directory.
pub const SETTINGS: &str = "claude-settings.json";
/// agy's.
pub const AGY_SETTINGS: &str = "agy-settings.json";
/// The most of a user's settings file that is read; a larger one counts as absent.
const MAX_SETTINGS: u64 = 1 << 20;
/// The note of a pane left untapped for the user's own status line.
pub const STATUS_LINE_SET: &str = "limits: your Claude status line is set, tap skipped";
/// The same for agy.
pub const AGY_STATUS_LINE_SET: &str = "limits: your agy status line is set, tap skipped";
/// The variables that pick the mode.
const MODE_VAR: &str = "STALLDECK_CLAUDE_TAP";
const AGY_MODE_VAR: &str = "STALLDECK_AGY_TAP";

/// When to tap: `auto` leaves a user's own status line alone, `always` replaces it in
/// stalldeck's panes, `never` never taps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapMode {
    Auto,
    Always,
    Never,
}

impl TapMode {
    /// The mode `value` of the variable `var` names (unset or empty is `auto`). Anything else is
    /// `auto` too, with a note that says so.
    pub fn parse(var: &str, value: Option<&str>) -> (TapMode, Option<String>) {
        match value.map(str::trim) {
            None | Some("") => (TapMode::Auto, None),
            Some(v) if v.eq_ignore_ascii_case("auto") => (TapMode::Auto, None),
            Some(v) if v.eq_ignore_ascii_case("always") => (TapMode::Always, None),
            Some(v) if v.eq_ignore_ascii_case("never") => (TapMode::Never, None),
            Some(v) => (
                TapMode::Auto,
                Some(format!("limits: {var}={v:?} is not auto, always or never; auto used")),
            ),
        }
    }
}

/// What the deck needs to tap a Claude or an agy pane.
#[derive(Clone, Debug)]
pub struct TapSetup {
    /// `false` leaves every launch as it is.
    pub enabled: bool,
    /// stalldeck's own executable, which the status line runs.
    pub exe: PathBuf,
    /// Where the settings file and the tap's state files go.
    pub limits_dir: PathBuf,
    /// Whether that lies in stalldeck's own runtime directory, not where `STALLDECK_LIMITS_DIR` says.
    pub in_runtime_dir: bool,
    pub mode: TapMode,
    /// Claude's configuration directory, where the user's `settings.json` is.
    pub claude_root: PathBuf,
    pub agy_mode: TapMode,
    /// The user's settings file of agy.
    pub agy_settings: PathBuf,
}

impl TapSetup {
    /// No tap at all: what a deck starts with, so that no test writes anywhere by accident.
    pub fn off() -> Self {
        TapSetup {
            enabled: false,
            exe: PathBuf::new(),
            limits_dir: PathBuf::new(),
            in_runtime_dir: false,
            mode: TapMode::Auto,
            claude_root: PathBuf::new(),
            agy_mode: TapMode::Auto,
            agy_settings: PathBuf::new(),
        }
    }

    /// The tap of this process: its own executable, `STALLDECK_CLAUDE_TAP`, `STALLDECK_AGY_TAP`, the
    /// limits directory and where the two agents' settings are (`home` is `--home`). The notes say what
    /// was not usable.
    pub fn from_env(home: Option<&Path>) -> (Self, Vec<String>) {
        let cwd = std::env::current_dir().unwrap_or_default();
        Self::from_parts(&platform::process_env, home, &cwd, std::env::current_exe())
    }

    fn from_parts(env: Env, home: Option<&Path>, cwd: &Path, exe: io::Result<PathBuf>) -> (Self, Vec<String>) {
        let mut notes = Vec::new();
        let [mode, agy_mode] = [MODE_VAR, AGY_MODE_VAR].map(|var| {
            let value = env(var).map(|v| v.to_string_lossy().into_owned());
            let (mode, note) = TapMode::parse(var, value.as_deref());
            notes.extend(note);
            mode
        });
        let chosen = env("STALLDECK_LIMITS_DIR").filter(|v| !v.is_empty());
        let in_runtime_dir = chosen.is_none();
        let limits_dir = match chosen {
            // Taken from the deck's directory, so it never depends on a pane's.
            Some(dir) => Some(cwd.join(dir)),
            // Nothing is made here: `plan` makes and checks it when a pane is tapped.
            None => platform::runtime_dir(env).map(|dir| dir.join(runtime::LIMITS)),
        };
        let exe = match exe {
            Ok(exe) => Some(exe),
            Err(e) => {
                notes.push(format!("limits: cannot find stalldeck's own path ({e}), tap skipped"));
                None
            }
        };
        if limits_dir.is_none() {
            notes.push("limits: no runtime directory, tap skipped".into());
        }
        let setup = TapSetup {
            enabled: exe.is_some() && limits_dir.is_some(),
            exe: exe.unwrap_or_default(),
            limits_dir: limits_dir.unwrap_or_default(),
            in_runtime_dir,
            mode,
            claude_root: claude_root(env, home),
            agy_mode,
            agy_settings: agy_settings(env, home),
        };
        (setup, notes)
    }
}

/// The arguments a pane starts with, and what the deck should say about them.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub args: Vec<String>,
    pub note: Option<String>,
}

/// The arguments `kind` starts with in `cwd`, given `args`: for a Claude or an agy pane
/// `--settings <file>` comes first, when the tap applies; any failure leaves `args` as they are,
/// with a note.
pub fn plan(setup: &TapSetup, kind: Kind, cwd: &Path, args: &[String]) -> Plan {
    let unchanged = |note: Option<String>| Plan {
        args: args.to_vec(),
        note,
    };
    let (of, mode, flags): (Tapped, TapMode, &[&str]) = match kind {
        Kind::Claude => (Tapped::Claude, setup.mode, &["--settings"]),
        // agy reads a flag with one dash as well as with two.
        Kind::Agy => (Tapped::Agy, setup.agy_mode, &["--settings", "-settings"]),
        _ => return unchanged(None),
    };
    if !setup.enabled || mode == TapMode::Never || has_flag(args, flags) {
        return unchanged(None);
    }
    if mode == TapMode::Auto && user_status_line(setup, of, cwd) {
        let note = match of {
            Tapped::Claude => STATUS_LINE_SET,
            Tapped::Agy => AGY_STATUS_LINE_SET,
        };
        return unchanged(Some(note.into()));
    }
    match write_settings(setup, of) {
        Ok(file) => {
            let mut tapped = vec!["--settings".to_string(), file];
            tapped.extend_from_slice(args);
            Plan {
                args: tapped,
                note: None,
            }
        }
        Err(e) => unchanged(Some(format!("limits: {e}, tap skipped"))),
    }
}

/// Whether the user passed settings of their own, by one of `flags`: `--settings X` or `--settings=X`.
fn has_flag(args: &[String], flags: &[&str]) -> bool {
    let is = |arg: &str, flag: &str| {
        arg.strip_prefix(flag)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
    };
    args.iter().any(|a| flags.iter().any(|flag| is(a, flag)))
}

/// Whether a settings file the agent reads for a pane in `cwd` sets a status line: for Claude the
/// root's, then the project's two; agy has the user's alone. The user's may be a link they made
/// (home-manager, stow) and is followed; a project's, which may be hostile, never is.
fn user_status_line(setup: &TapSetup, of: Tapped, cwd: &Path) -> bool {
    match of {
        Tapped::Claude => {
            let project = cwd.join(".claude");
            has_status_line(&setup.claude_root.join("settings.json"), true)
                || has_status_line(&project.join("settings.json"), false)
                || has_status_line(&project.join("settings.local.json"), false)
        }
        Tapped::Agy => has_status_line(&setup.agy_settings, true),
    }
}

/// Whether `file` has the key `statusLine` at its top. It is read only as a small regular
/// file (through a symlink only with `follow`); anything else, or what does not parse, is
/// absent.
fn has_status_line(file: &Path, follow: bool) -> bool {
    let read = if follow {
        platform::read_regular_capped_following(file, MAX_SETTINGS)
    } else {
        platform::read_regular_capped(file, MAX_SETTINGS)
    };
    let Ok(Some(bytes)) = read else {
        return false;
    };
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|v| v.as_object().map(|o| o.contains_key("statusLine")))
        .unwrap_or(false)
}

/// `s` as one word for `sh`: in single quotes, each `'` as `'\''`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Writes the settings file in a checked limits directory and gives its path.
fn write_settings(setup: &TapSetup, of: Tapped) -> io::Result<String> {
    let text = |p: &Path| {
        p.to_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("{} is not UTF-8", p.display())))
    };
    let (exe, dir) = (text(&setup.exe)?, text(&setup.limits_dir)?);
    if let Some(parent) = setup.limits_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        ready_parent(parent, setup.in_runtime_dir)?;
    }
    runtime::ensure_dir(&setup.limits_dir)?;
    let (exe, dir) = (sh_quote(&exe), sh_quote(&dir));
    let (name, body) = match of {
        Tapped::Claude => {
            let command = format!("{exe} __statusline {dir}");
            let line = serde_json::json!({ "type": "command", "command": command });
            (SETTINGS, serde_json::json!({ "statusLine": line }))
        }
        Tapped::Agy => {
            let command = format!("{exe} __statusline --agy {dir}");
            // Under agy's own line, which stays: the tap prints nothing.
            let line = serde_json::json!({ "type": "command", "command": command, "stack_with_default": true });
            (AGY_SETTINGS, serde_json::json!({ "statusLine": line }))
        }
    };
    let file = setup.limits_dir.join(name);
    platform::write_private(&file, body.to_string().as_bytes())
        .map_err(|e| io::Error::new(e.kind(), format!("cannot write {}: {e}", file.display())))?;
    text(&file)
}

/// Sees to the directory that the limits directory is in: whoever can write there can put another one in its
/// place, with a settings file that names the program Claude runs. Stalldeck's `own` is private or refused.
/// One of the user's choice is left as it is, but nobody else may be able to swap what is in it. One missing
/// level is made private, as `stalldeck __statusline` does.
fn ready_parent(parent: &Path, own: bool) -> io::Result<()> {
    let missing = std::fs::symlink_metadata(parent).is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
    if own || missing {
        runtime::ensure_dir(parent)
    } else {
        platform::is_safe_dir(parent)
    }
}

/// Claude's configuration directory, by stalltop's rule (not by calling it, so that the tap
/// works where stalltop is not built): `<home>/.claude` when `home` is given, else
/// `CLAUDE_CONFIG_DIR`, else `$HOME/.claude`.
pub fn claude_root(env: Env, home: Option<&Path>) -> PathBuf {
    match home {
        Some(home) => home.join(".claude"),
        None => env("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                platform::home_dir(env)
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".claude")
            }),
    }
}

/// The user's settings file of agy: under `<home>` when `home` is given, else under `$HOME`.
fn agy_settings(env: Env, home: Option<&Path>) -> PathBuf {
    let home = home.map(Path::to_path_buf).or_else(|| platform::home_dir(env));
    let home = home.unwrap_or_else(|| PathBuf::from("."));
    home.join(".gemini/antigravity-cli/settings.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::{TempDir, mode_of, script, set_mode, symlink};
    use std::ffi::OsString;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|a| a.to_string()).collect()
    }

    /// A tap on `base`: limits in `base/limits`, as if chosen there, the Claude root in `base/root`, a
    /// project in `base/project`.
    fn setup(base: &TempDir) -> TapSetup {
        // Whatever the umask is: a limits directory is refused where others can write.
        set_mode(base.path(), 0o755).unwrap();
        std::fs::create_dir_all(base.path().join("root")).unwrap();
        std::fs::create_dir_all(base.path().join("project/.claude")).unwrap();
        TapSetup {
            enabled: true,
            exe: PathBuf::from("/opt/stalldeck/bin/stalldeck"),
            limits_dir: base.path().join("limits"),
            in_runtime_dir: false,
            mode: TapMode::Auto,
            claude_root: base.path().join("root"),
            agy_mode: TapMode::Auto,
            agy_settings: base.path().join("agy.json"),
        }
    }

    fn project(base: &TempDir) -> PathBuf {
        base.path().join("project")
    }

    fn settings_of(setup: &TapSetup) -> PathBuf {
        setup.limits_dir.join(SETTINGS)
    }

    fn tapped(setup: &TapSetup, rest: &[&str]) -> Vec<String> {
        let mut args = s(&["--settings"]);
        args.push(settings_of(setup).to_string_lossy().into_owned());
        args.extend(s(rest));
        args
    }

    const USER_LINE: &str = r#"{"statusLine":{"type":"command","command":"my-line"}}"#;

    #[test]
    fn agy_gets_its_status_line_for_the_session() {
        let base = TempDir::new("launch-agy");
        let setup = setup(&base);
        let p = plan(&setup, Kind::Agy, &project(&base), &s(&["--continue"]));
        let file = setup.limits_dir.join(AGY_SETTINGS);
        assert_eq!(p.args, s(&["--settings", &file.to_string_lossy(), "--continue"]));
        assert_eq!(p.note, None);
        let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let line = &json["statusLine"];
        assert_eq!(
            (&line["type"], &line["stack_with_default"]),
            (&"command".into(), &true.into())
        );
        let command = line["command"].as_str().unwrap();
        let dir = setup.limits_dir.display();
        assert_eq!(
            command,
            format!("'/opt/stalldeck/bin/stalldeck' __statusline --agy '{dir}'")
        );
    }

    #[test]
    fn an_agy_status_line_of_the_users_own_is_left_alone() {
        let base = TempDir::new("launch-agy-own");
        let mut setup = setup(&base);
        std::fs::write(&setup.agy_settings, USER_LINE).unwrap();
        let p = plan(&setup, Kind::Agy, &project(&base), &[]);
        assert_eq!((p.args, p.note.as_deref()), (vec![], Some(AGY_STATUS_LINE_SET)));
        // It is nothing to Claude, nor is Claude's to agy.
        assert_eq!(plan(&setup, Kind::Claude, &project(&base), &[]).note, None);
        setup.agy_mode = TapMode::Always;
        assert_eq!(plan(&setup, Kind::Agy, &project(&base), &[]).args.len(), 2);
        std::fs::write(&setup.agy_settings, r#"{"colorScheme":"dark"}"#).unwrap();
        std::fs::write(setup.claude_root.join("settings.json"), USER_LINE).unwrap();
        setup.agy_mode = TapMode::Auto;
        assert_eq!(plan(&setup, Kind::Agy, &project(&base), &[]).args.len(), 2);
    }

    #[test]
    fn agy_is_left_as_it_is_with_settings_of_the_users_or_when_told() {
        let base = TempDir::new("launch-agy-off");
        let mut setup = setup(&base);
        for own in [
            &["--settings", "x"][..],
            &["--settings=x"],
            &["-settings", "x"],
            &["-settings={}"],
        ] {
            let p = plan(&setup, Kind::Agy, &project(&base), &s(own));
            assert_eq!((p.args, p.note), (s(own), None));
        }
        setup.agy_mode = TapMode::Never;
        assert_eq!(plan(&setup, Kind::Agy, &project(&base), &[]).args, Vec::<String>::new());
        assert_eq!(
            plan(&setup, Kind::Opencode, &project(&base), &[]).args,
            Vec::<String>::new()
        );
    }

    #[test]
    fn settings_come_first_then_the_resume_args() {
        let base = TempDir::new("launch-first");
        let setup = setup(&base);
        let p = plan(&setup, Kind::Claude, &project(&base), &s(&["--resume", "abc"]));
        assert_eq!(p.args, tapped(&setup, &["--resume", "abc"]));
        assert_eq!(p.note, None);
        let p = plan(&setup, Kind::Claude, &project(&base), &[]);
        assert_eq!(p.args, tapped(&setup, &[]));
        assert!(settings_of(&setup).is_file());
    }

    #[test]
    fn a_missing_runtime_dir_is_made_private() {
        let base = TempDir::new("launch-runtime");
        let mut setup = setup(&base);
        setup.limits_dir = base.path().join("run/limits");
        let p = plan(&setup, Kind::Claude, &project(&base), &[]);
        assert_eq!(
            p,
            Plan {
                args: tapped(&setup, &[]),
                note: None
            }
        );
        if let Some(mode) = mode_of(&base.path().join("run")) {
            assert_eq!(mode, 0o700);
        }
        // Two levels missing is not made up.
        setup.limits_dir = base.path().join("a/b/limits");
        assert!(plan(&setup, Kind::Claude, &project(&base), &[]).note.is_some());
    }

    #[test]
    fn a_users_settings_flag_wins() {
        let base = TempDir::new("launch-user-flag");
        let setup = setup(&base);
        for args in [
            s(&["--settings", "mine.json", "--continue"]),
            s(&["--continue", "--settings=mine.json"]),
        ] {
            let p = plan(&setup, Kind::Claude, &project(&base), &args);
            assert_eq!(p, Plan { args, note: None });
        }
        assert!(!settings_of(&setup).exists(), "nothing was written");
    }

    #[test]
    fn a_user_status_line_disables_the_tap() {
        let base = TempDir::new("launch-user-line");
        let setup = setup(&base);
        let places = [
            setup.claude_root.join("settings.json"),
            project(&base).join(".claude/settings.json"),
            project(&base).join(".claude/settings.local.json"),
        ];
        for place in &places {
            std::fs::write(place, USER_LINE).unwrap();
            let p = plan(&setup, Kind::Claude, &project(&base), &s(&["--continue"]));
            assert_eq!(p.args, s(&["--continue"]), "{}", place.display());
            assert_eq!(p.note.as_deref(), Some(STATUS_LINE_SET), "{}", place.display());
            assert!(p.note.unwrap().contains("status line"));
            std::fs::remove_file(place).unwrap();
        }
        // Other keys are not a status line.
        std::fs::write(&places[0], r#"{"model":"opus","statusline":1}"#).unwrap();
        let p = plan(&setup, Kind::Claude, &project(&base), &[]);
        assert_eq!(p.args, tapped(&setup, &[]));
    }

    #[test]
    fn an_unparsable_settings_file_counts_as_absent() {
        let base = TempDir::new("launch-unparsable");
        let setup = setup(&base);
        std::fs::write(setup.claude_root.join("settings.json"), r#"{"statusLine": "#).unwrap();
        std::fs::write(project(&base).join(".claude/settings.json"), "statusLine").unwrap();
        let p = plan(&setup, Kind::Claude, &project(&base), &[]);
        assert_eq!(
            p,
            Plan {
                args: tapped(&setup, &[]),
                note: None
            }
        );
    }

    #[test]
    fn always_taps_over_a_user_status_line() {
        let base = TempDir::new("launch-always");
        let mut setup = setup(&base);
        setup.mode = TapMode::Always;
        std::fs::write(setup.claude_root.join("settings.json"), USER_LINE).unwrap();
        let p = plan(&setup, Kind::Claude, &project(&base), &[]);
        assert_eq!(
            p,
            Plan {
                args: tapped(&setup, &[]),
                note: None
            }
        );
    }

    #[test]
    fn never_never_taps() {
        let base = TempDir::new("launch-never");
        let mut setup = setup(&base);
        setup.mode = TapMode::Never;
        let p = plan(&setup, Kind::Claude, &project(&base), &s(&["--continue"]));
        assert_eq!(
            p,
            Plan {
                args: s(&["--continue"]),
                note: None
            }
        );
        assert!(!setup.limits_dir.exists(), "nothing was made");
    }

    #[test]
    fn other_kinds_are_untouched() {
        let base = TempDir::new("launch-kinds");
        let setup = setup(&base);
        for kind in [Kind::Shell, Kind::Codex, Kind::Gemini] {
            let args = kind.resume_args(Some("abc"));
            let p = plan(&setup, kind, &project(&base), &args);
            assert_eq!(p, Plan { args, note: None }, "{kind:?}");
        }
        assert!(!setup.limits_dir.exists(), "nothing was made");
    }

    #[test]
    fn the_settings_file_is_0600_with_a_quoted_command() {
        let base = TempDir::new("launch-quoted");
        let mut setup = setup(&base);
        setup.exe = PathBuf::from("/opt/my tools/it's/$(touch x)/`touch y`/new\nline/stalldeck");
        setup.limits_dir = base.path().join("lim'its dir $(touch x) `touch y`\n;touch z");
        let p = plan(&setup, Kind::Claude, &project(&base), &[]);
        assert_eq!(p.args, tapped(&setup, &[]));
        let file = settings_of(&setup);
        if let Some(mode) = mode_of(&file) {
            assert_eq!(mode, 0o600);
        }
        let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let line = &json["statusLine"];
        assert_eq!(line["type"], "command");
        assert_eq!(json.as_object().unwrap().len(), 1, "only the status line: {json}");
        let command = line["command"].as_str().unwrap();
        let Some((program, args)) = script(&format!("printf '%s\\n' {command}"), None) else {
            return;
        };
        // Run where a command that slipped through would leave its files.
        let sandbox = base.path().join("sandbox");
        std::fs::create_dir(&sandbox).unwrap();
        let out = std::process::Command::new(program)
            .args(args)
            .current_dir(&sandbox)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(std::fs::read_dir(&sandbox).unwrap().count(), 0, "something ran");
        let expected = format!(
            "{}\n__statusline\n{}\n",
            setup.exe.display(),
            setup.limits_dir.display()
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    }

    #[test]
    fn the_settings_file_is_rewritten_each_launch() {
        let base = TempDir::new("launch-rewrite");
        let mut setup = setup(&base);
        plan(&setup, Kind::Claude, &project(&base), &[]);
        let first = std::fs::read_to_string(settings_of(&setup)).unwrap();
        assert!(first.contains("/opt/stalldeck/bin/stalldeck"), "{first}");
        // `cargo install` put the binary elsewhere.
        setup.exe = PathBuf::from("/home/u/.cargo/bin/stalldeck");
        plan(&setup, Kind::Claude, &project(&base), &[]);
        let second = std::fs::read_to_string(settings_of(&setup)).unwrap();
        assert!(second.contains("/home/u/.cargo/bin/stalldeck"), "{second}");
        assert!(!second.contains("/opt/stalldeck"), "{second}");
    }

    #[test]
    fn an_unusable_limits_dir_skips_the_tap_with_a_note() {
        let base = TempDir::new("launch-unusable");
        let mut setup = setup(&base);
        // Readable by others.
        std::fs::create_dir(&setup.limits_dir).unwrap();
        set_mode(&setup.limits_dir, 0o755).unwrap();
        let mut cases = Vec::new();
        if mode_of(&setup.limits_dir).is_some() {
            cases.push(setup.limits_dir.clone());
        }
        // A symlink to a private directory.
        let real = base.path().join("real");
        crate::runtime::ensure_dir(&real).unwrap();
        let link = base.path().join("link");
        symlink(&real, &link).unwrap();
        cases.push(link);
        for dir in cases {
            setup.limits_dir = dir.clone();
            let p = plan(&setup, Kind::Claude, &project(&base), &s(&["--continue"]));
            assert_eq!(p.args, s(&["--continue"]), "{}", dir.display());
            let note = p.note.unwrap_or_default();
            assert!(note.starts_with("limits: "), "{note}");
            assert!(note.contains(&dir.display().to_string()), "{note}");
            assert!(note.contains("tap skipped"), "{note}");
            assert!(!dir.join(SETTINGS).exists());
        }
    }

    /// What another user puts there would be run by Claude: the file names the program of the status line.
    #[test]
    fn nothing_is_written_below_a_directory_of_somebody_elses_making() {
        let base = TempDir::new("launch-parent");
        let mut setup = setup(&base);
        let (open, real, link) = (
            base.path().join("open"),
            base.path().join("real"),
            base.path().join("link"),
        );
        std::fs::create_dir(&open).unwrap();
        set_mode(&open, 0o777).unwrap();
        crate::runtime::ensure_dir(&real).unwrap();
        symlink(&real, &link).unwrap();
        let mut cases = vec![(&link, true, "a runtime directory that is a symlink")];
        // Where there are modes.
        if mode_of(&open).is_some() {
            cases.push((&open, true, "a runtime directory others can write to"));
            cases.push((&open, false, "a directory of the user's choice others can write to"));
        }
        for (parent, in_runtime_dir, what) in cases {
            (setup.limits_dir, setup.in_runtime_dir) = (parent.join("limits"), in_runtime_dir);
            let p = plan(&setup, Kind::Claude, &project(&base), &s(&["--continue"]));
            assert_eq!(p.args, s(&["--continue"]), "{what}");
            let note = p.note.unwrap_or_default();
            assert!(note.contains(&parent.display().to_string()), "{what}: {note}");
            assert!(note.contains("tap skipped"), "{what}: {note}");
            assert!(!setup.limits_dir.exists(), "{what}: nothing was made");
        }
    }

    #[test]
    fn a_directory_of_the_users_choice_need_not_be_private() {
        let base = TempDir::new("launch-chosen");
        let mut setup = setup(&base);
        let (chosen, link) = (base.path().join("chosen"), base.path().join("link"));
        std::fs::create_dir(&chosen).unwrap();
        set_mode(&chosen, 0o755).unwrap();
        symlink(&chosen, &link).unwrap();
        for parent in [chosen, link] {
            setup.limits_dir = parent.join("limits");
            let p = plan(&setup, Kind::Claude, &project(&base), &[]);
            assert_eq!(p.args, tapped(&setup, &[]), "{:?}", p.note);
        }
    }

    #[test]
    fn an_unknown_mode_means_auto_with_a_note() {
        assert_eq!(TapMode::parse(MODE_VAR, None), (TapMode::Auto, None));
        assert_eq!(TapMode::parse(MODE_VAR, Some("")), (TapMode::Auto, None));
        assert_eq!(TapMode::parse(MODE_VAR, Some("auto")), (TapMode::Auto, None));
        assert_eq!(TapMode::parse(MODE_VAR, Some("always")), (TapMode::Always, None));
        assert_eq!(TapMode::parse(MODE_VAR, Some("never")), (TapMode::Never, None));
        let (mode, note) = TapMode::parse(MODE_VAR, Some("sometimes"));
        assert_eq!(mode, TapMode::Auto);
        let note = note.unwrap();
        assert!(note.starts_with("limits: "), "{note}");
        assert!(
            note.contains("STALLDECK_CLAUDE_TAP") && note.contains("sometimes"),
            "{note}"
        );

        // The same through the environment, with everything else usable.
        let base = TempDir::new("launch-mode-env");
        let limits = base.path().join("limits");
        let vars: Vec<(&str, OsString)> = vec![
            ("STALLDECK_CLAUDE_TAP", "sometimes".into()),
            ("STALLDECK_LIMITS_DIR", limits.clone().into()),
        ];
        let env = move |name: &str| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.clone());
        let (tap, notes) =
            TapSetup::from_parts(&env, Some(base.path()), Path::new("/deck"), Ok("/bin/stalldeck".into()));
        assert!(tap.enabled);
        assert_eq!(tap.mode, TapMode::Auto);
        assert_eq!(tap.limits_dir, limits);
        assert!(!tap.in_runtime_dir);
        assert_eq!(tap.exe, PathBuf::from("/bin/stalldeck"));
        assert_eq!(tap.claude_root, base.path().join(".claude"));
        assert_eq!(notes, [note]);
        // No executable to point at: no tap, and a note.
        let (tap, notes) = TapSetup::from_parts(&env, None, Path::new("/deck"), Err(io::Error::other("gone")));
        assert!(!tap.enabled);
        assert!(notes.iter().any(|n| n.contains("tap skipped")), "{notes:?}");
    }

    #[test]
    fn without_a_choice_the_limits_are_in_the_runtime_directory() {
        for chosen in [None, Some("")] {
            let env = move |name: &str| match name {
                "STALLDECK_LIMITS_DIR" => chosen.map(OsString::from),
                "XDG_RUNTIME_DIR" => Some(OsString::from("/run/me")),
                _ => None,
            };
            let (tap, _) = TapSetup::from_parts(&env, None, Path::new("/deck"), Ok("/bin/stalldeck".into()));
            assert!(tap.in_runtime_dir, "{chosen:?}");
            let own = platform::runtime_dir(&env).unwrap();
            assert_eq!(tap.limits_dir.parent(), Some(own.as_path()), "{chosen:?}");
        }
    }

    #[test]
    fn off_changes_nothing() {
        let base = TempDir::new("launch-off");
        let off = TapSetup::off();
        assert!(!off.enabled);
        let args = s(&["--resume", "abc"]);
        let p = plan(&off, Kind::Claude, &project(&base), &args);
        assert_eq!(p, Plan { args, note: None });
    }

    #[test]
    fn project_settings_are_read_only_as_small_regular_files() {
        let base = TempDir::new("launch-hostile");
        let setup = setup(&base);
        let dot = project(&base).join(".claude");
        let mut big = br#"{"statusLine":{"type":"command","command":"x"},"pad":""#.to_vec();
        big.resize(10 << 20, b' ');
        big.extend_from_slice(br#""}"#);
        std::fs::write(dot.join("settings.json"), &big).unwrap();
        // A link to the big one, then to a small one elsewhere: a symlink is never followed.
        symlink(&dot.join("settings.json"), &dot.join("settings.local.json")).unwrap();
        let p = plan(&setup, Kind::Claude, &project(&base), &[]);
        assert_eq!(
            p,
            Plan {
                args: tapped(&setup, &[]),
                note: None
            }
        );
        let small = base.path().join("small.json");
        std::fs::write(&small, USER_LINE).unwrap();
        std::fs::remove_file(dot.join("settings.local.json")).unwrap();
        symlink(&small, &dot.join("settings.local.json")).unwrap();
        let p = plan(&setup, Kind::Claude, &project(&base), &[]);
        assert_eq!(
            p,
            Plan {
                args: tapped(&setup, &[]),
                note: None
            }
        );
    }

    #[test]
    fn the_claude_root_follows_claude_config_dir() {
        let env_of = |vars: Vec<(&'static str, &'static str)>| {
            move |name: &str| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(v))
        };
        let both = env_of(vec![("CLAUDE_CONFIG_DIR", "/cfg/claude"), ("HOME", "/h")]);
        assert_eq!(claude_root(&both, None), PathBuf::from("/cfg/claude"));
        // `--home` stands for the whole home, as in stalltop.
        assert_eq!(claude_root(&both, Some(Path::new("/t"))), PathBuf::from("/t/.claude"));
        let home = env_of(vec![("HOME", "/h")]);
        assert_eq!(claude_root(&home, None), PathBuf::from("/h/.claude"));
        let empty = env_of(vec![("CLAUDE_CONFIG_DIR", ""), ("HOME", "/h")]);
        assert_eq!(claude_root(&empty, None), PathBuf::from("/h/.claude"));
    }

    #[test]
    fn a_linked_root_settings_file_is_followed_and_a_linked_project_one_is_not() {
        let base = TempDir::new("launch-linked");
        let setup = setup(&base);
        let dotfiles = base.path().join("dotfiles.json");
        std::fs::write(&dotfiles, USER_LINE).unwrap();
        // home-manager, stow, chezmoi: the root's settings.json is a link the user made.
        symlink(&dotfiles, &setup.claude_root.join("settings.json")).unwrap();
        let p = plan(&setup, Kind::Claude, &project(&base), &s(&["--continue"]));
        assert_eq!(p.args, s(&["--continue"]));
        assert_eq!(p.note.as_deref(), Some(STATUS_LINE_SET));
        // A link to /dev/zero there is still absent.
        std::fs::remove_file(setup.claude_root.join("settings.json")).unwrap();
        symlink(Path::new("/dev/zero"), &setup.claude_root.join("settings.json")).unwrap();
        let p = plan(&setup, Kind::Claude, &project(&base), &[]);
        assert_eq!(p.args, tapped(&setup, &[]));
        // The project's own settings.json, linked the same way, counts as absent.
        symlink(&dotfiles, &project(&base).join(".claude/settings.json")).unwrap();
        let p = plan(&setup, Kind::Claude, &project(&base), &[]);
        assert_eq!(
            p,
            Plan {
                args: tapped(&setup, &[]),
                note: None
            }
        );
    }

    #[test]
    fn a_relative_limits_dir_is_taken_from_the_decks_directory() {
        let vars: Vec<(&str, OsString)> = vec![("STALLDECK_LIMITS_DIR", "run/limits".into())];
        let env = move |name: &str| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.clone());
        let (tap, _) = TapSetup::from_parts(&env, None, Path::new("/deck/here"), Ok("/bin/stalldeck".into()));
        assert_eq!(tap.limits_dir, PathBuf::from("/deck/here/run/limits"));
        // So the file and the command do not depend on the pane's directory.
        let base = TempDir::new("launch-relative");
        let mut setup = setup(&base);
        let vars: Vec<(&str, OsString)> = vec![("STALLDECK_LIMITS_DIR", "limits".into())];
        let env = move |name: &str| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.clone());
        let (tap, _) = TapSetup::from_parts(&env, None, base.path(), Ok("/bin/stalldeck".into()));
        setup.limits_dir = tap.limits_dir;
        assert!(setup.limits_dir.is_absolute());
        let p = plan(&setup, Kind::Claude, &project(&base), &[]);
        assert_eq!(p.args, tapped(&setup, &[]));
        assert!(base.path().join("limits").join(SETTINGS).is_file());
        let text = std::fs::read_to_string(base.path().join("limits").join(SETTINGS)).unwrap();
        assert!(
            text.contains(&base.path().join("limits").display().to_string()),
            "{text}"
        );
    }
}
