//! The Ctrl+q "back to the board" binding in Rex's `init.lua`.
//!
//! Under tmux, bork binds Ctrl+q itself (`bind-key -n C-q`). Rex reads key
//! bindings only from its own config file, so `bork install` writes a
//! `bork_board` action there instead, inside a marked block that `bork
//! uninstall` removes again. A `bork_board` the user wrote by hand outside
//! the block is left alone.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const BEGIN: &str = "-- >>> bork (managed by `bork install`, edits are overwritten) >>>";
const END: &str = "-- <<< bork <<<";

/// Ctrl+q in an agent session switches back to the board session that bork
/// records in `rex-board-session`; on the board it passes Ctrl+q through so
/// bork can close its modals. Also adds the `New bork Card…` and `bork Card
/// Actions…` palette actions.
const BINDING: &str = include_str!("rex_board.lua");

/// The binding block's Lua, reading the board session from `board_file`
/// and running `bork_exe`, both resolved here because Rex.app may not see
/// the shell's `XDG_CONFIG_HOME` or `PATH`.
fn binding(board_file: &Path, bork_exe: &Path) -> String {
    BINDING
        .replace("BORK_BOARD_FILE", &lua_path(board_file))
        .replace("BORK_EXE", &lua_path(bork_exe))
}

fn lua_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Rex's config file: `REX_CONFIG`, else `rex/init.lua` in the config dir.
fn config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("REX_CONFIG") {
        return PathBuf::from(path);
    }
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".config")
        });
    config_dir.join("rex").join("init.lua")
}

/// Write the binding block when the `multiplexer` setting picks Rex and
/// Rex is installed, so tmux users' Rex config is left alone.
pub fn install_board_binding() -> anyhow::Result<()> {
    let wants_rex = matches!(
        crate::config::multiplexer_setting().as_deref(),
        Some("rex" | "auto")
    );
    if !wants_rex || !crate::agent_config::command_exists("rex") {
        return Ok(());
    }
    let path = config_path();
    let existing = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let board_file =
        crate::global_config::global_config_dir().join(crate::external::rex::BOARD_SESSION_FILE);
    let bork_exe = match bork_on_path(std::env::var_os("PATH")) {
        Some(path) => path,
        None => std::env::current_exe()?,
    };
    let Some(updated) = with_block(&existing, &binding(&board_file, &bork_exe)) else {
        println!(
            "  Rex Ctrl+q binding: {} already defines bork_board (skipped)",
            path.display()
        );
        return Ok(());
    };
    if updated == existing {
        println!("  Rex Ctrl+q binding already installed (skipped)");
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::config::atomic_write(&path, updated.as_bytes())?;
    reload();
    println!(
        "  Rex Ctrl+q binding installed in {} (runs {})",
        path.display(),
        bork_exe.display()
    );
    Ok(())
}

/// The `bork` the shell's `PATH` finds. Preferred over the running binary,
/// which can be a worktree's debug build that goes away with the worktree.
/// Relative entries are skipped: Rex would resolve them against its own
/// working directory.
fn bork_on_path(paths: Option<std::ffi::OsString>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(&paths?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("bork"))
        .find(|path| {
            fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Remove the binding block, if bork wrote one.
pub fn uninstall_board_binding() -> anyhow::Result<()> {
    let path = config_path();
    let Ok(existing) = fs::read_to_string(&path) else {
        return Ok(());
    };
    let updated = without_block(&existing);
    if updated != existing {
        crate::config::atomic_write(&path, updated.as_bytes())?;
        reload();
        println!("  Rex Ctrl+q binding removed from {}", path.display());
    }
    Ok(())
}

/// Have a running Rex server pick up the change. Best effort: without a
/// server, Rex reads the file when it starts.
fn reload() {
    let _ = Command::new("rex")
        .args(["--autostart=false", "config", "reload"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// `config` with bork's block in it (replacing an older one), or `None`
/// when a hand-written `bork_board` outside the block would clash with it.
fn with_block(config: &str, binding: &str) -> Option<String> {
    let rest = without_block(config);
    if rest.contains("\"bork_board\"") {
        return None;
    }
    let mut updated = rest.trim_end().to_string();
    if !updated.is_empty() {
        updated.push_str("\n\n");
    }
    updated.push_str(&format!("{BEGIN}\n{binding}{END}\n"));
    Some(updated)
}

/// `config` without bork's block and the blank line that separated it.
fn without_block(config: &str) -> String {
    let (Some(start), Some(end)) = (config.find(BEGIN), config.find(END)) else {
        return config.to_string();
    };
    if end < start {
        return config.to_string();
    }
    let before = config[..start].trim_end();
    let after = config[end + END.len()..].trim_start_matches('\n');
    match (before.is_empty(), after.is_empty()) {
        (true, _) => after.to_string(),
        (false, true) => format!("{before}\n"),
        (false, false) => format!("{before}\n\n{after}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_runs_the_bork_on_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (plain, bin) = (dir.path().join("plain"), dir.path().join("bin"));
        fs::create_dir_all(&plain).unwrap();
        fs::create_dir_all(&bin).unwrap();
        // Not executable, so not the one PATH would run.
        fs::write(plain.join("bork"), "").unwrap();
        let bork = bin.join("bork");
        fs::write(&bork, "").unwrap();
        fs::set_permissions(&bork, fs::Permissions::from_mode(0o755)).unwrap();

        let paths = std::env::join_paths([&plain, &bin]).unwrap();
        assert_eq!(bork_on_path(Some(paths)), Some(bork));
        assert_eq!(bork_on_path(Some(plain.into_os_string())), None);
        // A relative entry that does hold an executable `bork` is still
        // skipped, so the absolute one after it wins.
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let other = elsewhere.join("bork");
        fs::write(&other, "").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).unwrap();
        let cwd = std::env::current_dir().unwrap();
        let up: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
        let relative = up.join(elsewhere.strip_prefix("/").unwrap());
        assert!(relative.is_relative() && relative.join("bork").is_file());
        let paths = std::env::join_paths([&relative, &bin]).unwrap();
        assert_eq!(bork_on_path(Some(paths)), Some(bin.join("bork")));
        assert_eq!(bork_on_path(None), None);
    }

    #[test]
    fn adds_block_to_empty_config() {
        let updated = with_block("", BINDING).unwrap();
        assert!(updated.starts_with(BEGIN));
        assert!(updated.ends_with(&format!("{END}\n")));
        assert!(updated.contains("rex.bind(\"ctrl+q\", \"bork_board\")"));
    }

    #[test]
    fn appends_after_user_config_and_is_idempotent() {
        let user = "rex.bind(\"ctrl+t\", \"tab.new\")\n";
        let once = with_block(user, BINDING).unwrap();
        assert!(once.starts_with(user));
        assert_eq!(with_block(&once, BINDING).unwrap(), once);
    }

    #[test]
    fn replaces_an_older_block_in_place_of_appending() {
        let old = format!("a = 1\n\n{BEGIN}\nold\n{END}\nb = 2\n");
        let updated = with_block(&old, BINDING).unwrap();
        assert!(!updated.contains("\nold\n"));
        assert_eq!(updated.matches(BEGIN).count(), 1);
        assert!(updated.starts_with("a = 1\n\nb = 2\n\n"));
    }

    #[test]
    fn the_board_file_path_is_written_into_the_block() {
        let block = binding(
            Path::new("/Users/a \"b\"/bork/rex-board-session"),
            Path::new("/opt/bin/bork"),
        );
        assert!(
            block.contains(r#"local bork_board_file = "/Users/a \"b\"/bork/rex-board-session""#)
        );
        assert!(block.contains(r#"return "/opt/bin/bork""#));
        assert!(!block.contains("BORK_BOARD_FILE") && !block.contains("BORK_EXE"));
    }

    #[test]
    fn leaves_a_hand_written_binding_alone() {
        assert_eq!(with_block(&format!("{BINDING}\n"), BINDING), None);
    }

    #[test]
    fn uninstall_restores_the_user_config() {
        let user = "rex.bind(\"ctrl+t\", \"tab.new\")\n";
        assert_eq!(without_block(&with_block(user, BINDING).unwrap()), user);
        assert_eq!(without_block(&with_block("", BINDING).unwrap()), "");
        assert_eq!(without_block(user), user);
    }
}
