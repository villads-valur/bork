//! Where the user's files live: the home dir, the XDG config dir, and the
//! two path checks that go with them.
//!
//! Read `HOME` and `XDG_CONFIG_HOME` through here, never directly, so an
//! unset or empty variable means the same everywhere. bork's own config dir
//! is `global_config::global_config_dir()`, which tests can redirect. An
//! agent's dir (`~/.claude`, `~/.codex`, ...) belongs to its provider in
//! `external/agent/`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The user's home dir, or `None` when `HOME` is unset or empty. Callers
/// decide what a missing home means; nothing falls back to the cwd.
pub fn home_dir() -> Option<PathBuf> {
    non_empty(std::env::var_os("HOME"))
}

/// The XDG config dir: `XDG_CONFIG_HOME`, else `~/.config`.
///
/// With neither `XDG_CONFIG_HOME` nor `HOME` (a broken environment) this is
/// `.config` relative to the cwd, which is non-ideal but avoids a hard error
/// at every call site.
pub fn xdg_config_home() -> PathBuf {
    locate_xdg_config_home().unwrap_or_else(|| PathBuf::from(".config"))
}

/// [`xdg_config_home`] without the cwd fallback: `None` with neither
/// variable set. Use when writing into another tool's config, where a file
/// dropped in the cwd would be worse than an error.
pub fn locate_xdg_config_home() -> Option<PathBuf> {
    xdg_config_home_from(std::env::var_os("XDG_CONFIG_HOME"), home_dir())
}

fn xdg_config_home_from(xdg: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    non_empty(xdg).or_else(|| home.map(|home| home.join(".config")))
}

fn non_empty(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// Expand a leading `~` or `~/` in a path from a config file. Left as
/// written when there is no home dir.
pub fn expand_tilde(path: &str) -> PathBuf {
    expand_tilde_with(path, home_dir().as_deref())
}

fn expand_tilde_with(path: &str, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return PathBuf::from(path);
    };
    if path == "~" {
        return home.to_path_buf();
    }
    match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(path),
    }
}

/// Whether `path` is a file with an executable bit set. The check behind
/// every `PATH` lookup (`agent_config::command_exists`).
pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_home_prefers_xdg_then_home() {
        let home = || Some(PathBuf::from("/home/me"));
        assert_eq!(
            xdg_config_home_from(Some("/xdg".into()), home()),
            Some(PathBuf::from("/xdg"))
        );
        assert_eq!(
            xdg_config_home_from(None, home()),
            Some(PathBuf::from("/home/me/.config"))
        );
    }

    #[test]
    fn an_empty_variable_counts_as_unset() {
        assert_eq!(
            xdg_config_home_from(Some("".into()), Some(PathBuf::from("/home/me"))),
            Some(PathBuf::from("/home/me/.config"))
        );
        assert_eq!(non_empty(Some("".into())), None);
        assert_eq!(non_empty(None), None);
        assert_eq!(non_empty(Some("/home/me".into())), Some("/home/me".into()));
    }

    #[test]
    fn without_xdg_or_home_there_is_no_config_dir_to_locate() {
        assert_eq!(xdg_config_home_from(None, None), None);
        assert_eq!(xdg_config_home_from(Some("".into()), None), None);
    }

    #[test]
    fn tilde_expands_only_at_the_start() {
        let home = Path::new("/home/me");
        assert_eq!(expand_tilde_with("~", Some(home)), home);
        assert_eq!(
            expand_tilde_with("~/Backups", Some(home)),
            PathBuf::from("/home/me/Backups")
        );
        assert_eq!(
            expand_tilde_with("/abs/~/x", Some(home)),
            PathBuf::from("/abs/~/x")
        );
        assert_eq!(
            expand_tilde_with("~other/x", Some(home)),
            PathBuf::from("~other/x")
        );
        assert_eq!(expand_tilde_with("~/x", None), PathBuf::from("~/x"));
    }

    #[test]
    fn executable_means_a_file_with_an_exec_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("tool");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();

        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable(&script));

        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable(&script));

        // A directory has exec bits too, but can't be run.
        assert!(!is_executable(dir.path()));
        assert!(!is_executable(&dir.path().join("missing")));
    }
}
