use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::external::hooks;
use crate::types::AgentMode;

use super::{
    is_uuid_like, poll_for_new_session_id, shell_escape_single_quotes, AgentProvider,
    DetectContext, LaunchContext,
};

pub struct Pi;

impl AgentProvider for Pi {
    fn binary(&self) -> &'static str {
        "pi"
    }

    fn display_name(&self) -> &'static str {
        "pi"
    }

    fn parse_aliases(&self) -> &'static [&'static str] {
        &["pi"]
    }

    // Pi has a single mode and no built-in plan/yolo flags. Users can still
    // add per-mode args via `[agent.pi.mode.<mode>]` if desired.
    fn mode_flag(&self, _mode: AgentMode) -> &'static str {
        ""
    }

    fn has_modes(&self) -> bool {
        false
    }

    fn supports_yolo(&self) -> bool {
        false
    }

    fn build_cmd(&self, ctx: &LaunchContext) -> (String, Option<String>, Option<String>) {
        let session_display_name = format!("{}: {}", ctx.issue.id, ctx.issue.title);
        let escaped_name = shell_escape_single_quotes(&session_display_name);

        if let Some(sid) = ctx.current_session {
            // Resume existing session — skip the prompt, history is preserved.
            let escaped_sid = shell_escape_single_quotes(sid);
            let cmd = format!(
                "{} && pi --session '{}'{}",
                ctx.env_prefix, escaped_sid, ctx.trailing,
            );
            (cmd, Some(sid.to_string()), None)
        } else {
            let cmd = format!(
                "{} && pi --name '{}'{} {}{}",
                ctx.env_prefix, escaped_name, ctx.trailing, ctx.prompt_subst, ctx.prompt_cleanup,
            );
            (cmd, None, Some(ctx.build_prompt()))
        }
    }

    fn snapshot_session_ids(&self, project_root: &Path) -> HashSet<String> {
        sessions_dir(project_root)
            .map(|dir| collect_session_ids(&dir))
            .unwrap_or_default()
    }

    fn detect_session_id(&self, ctx: &DetectContext) -> Option<String> {
        let dir = sessions_dir(ctx.project_root)?;
        detect_session_id(&dir, ctx.before)
    }

    fn has_session(&self, project_root: &Path, session_id: &str) -> bool {
        sessions_dir(project_root)
            .and_then(|dir| session_in(&dir, session_id))
            .unwrap_or(true)
    }

    fn install_hooks(&self) -> anyhow::Result<()> {
        hooks::install_pi_extension()
    }

    fn uninstall_hooks(&self) -> anyhow::Result<()> {
        hooks::uninstall_pi_extension()
    }
}

/// `None` when the session dir (e.g. Pi never ran for this cwd) or one of its
/// entries can't be read and the id wasn't found, so the session is kept.
fn session_in(dir: &Path, session_id: &str) -> Option<bool> {
    let mut unreadable = false;
    for entry in fs::read_dir(dir).ok()? {
        let Ok(entry) = entry else {
            unreadable = true;
            continue;
        };
        let found = entry
            .file_name()
            .to_str()
            .and_then(parse_session_id_from_filename)
            .is_some_and(|id| id == session_id);
        if found {
            return Some(true);
        }
    }
    (!unreadable).then_some(false)
}

fn detect_session_id(dir: &Path, before: &HashSet<String>) -> Option<String> {
    poll_for_new_session_id(before, || collect_session_ids(dir))
}

/// Pi's dir: `PI_CODING_AGENT_DIR` when set, else `~/.pi/agent`. Holds its
/// sessions and the `extensions/` bork's status extension goes in.
pub(crate) fn agent_dir() -> Option<PathBuf> {
    match std::env::var("PI_CODING_AGENT_DIR") {
        Ok(dir) => Some(PathBuf::from(dir)),
        Err(_) => Some(crate::paths::home_dir()?.join(".pi").join("agent")),
    }
}

/// Resolve Pi's session directory for a given working directory.
/// Honors `PI_CODING_AGENT_SESSION_DIR` (flat dir) and `PI_CODING_AGENT_DIR`
/// overrides, falling back to `~/.pi/agent/sessions/--<cwd>--/`.
pub(super) fn sessions_dir(project_root: &Path) -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("PI_CODING_AGENT_SESSION_DIR") {
        return Some(PathBuf::from(dir));
    }

    let cwd = project_root.to_str()?;
    Some(
        agent_dir()?
            .join("sessions")
            .join(format!("--{}--", cwd.replace('/', "-"))),
    )
}

/// Collect Pi session UUIDs from a session dir.
pub(super) fn collect_session_ids(sessions_dir: &Path) -> HashSet<String> {
    let mut sessions = HashSet::new();
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return sessions;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(session_id) = parse_session_id_from_filename(file_name) else {
            continue;
        };
        sessions.insert(session_id);
    }
    sessions
}

/// Extract the session UUID from a Pi session filename (`<timestamp>_<uuid>.jsonl`).
fn parse_session_id_from_filename(file_name: &str) -> Option<String> {
    let stem = file_name.strip_suffix(".jsonl")?;
    let candidate = stem.rsplit('_').next()?;
    if is_uuid_like(candidate) {
        Some(candidate.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_session_created_between_snapshot_and_polling() {
        let dir = std::env::temp_dir().join(format!("bork-pi-snapshot-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let old = "019d76ad-9734-77c0-8169-a727a5524013";
        let new = "019d76ad-9734-77c0-8169-a727a5524014";
        fs::write(dir.join(format!("2026-04-10T11-16-21_{old}.jsonl")), "").unwrap();
        let before = collect_session_ids(&dir);
        fs::write(dir.join(format!("2026-04-10T11-16-22_{new}.jsonl")), "").unwrap();

        let detected = detect_session_id(&dir, &before);
        fs::remove_dir_all(dir).unwrap();
        assert!(before.contains(old));
        assert_eq!(detected.as_deref(), Some(new));
    }

    #[test]
    fn session_in_matches_session_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let sid = "019d76ad-9734-77c0-8169-a727a5524013";
        fs::write(
            dir.path().join(format!("2026-11-05T09-00-00_{sid}.jsonl")),
            "",
        )
        .unwrap();

        assert_eq!(session_in(dir.path(), sid), Some(true));
        assert_eq!(
            session_in(dir.path(), "019d76ad-9734-77c0-8169-a727a5524099"),
            Some(false)
        );
        assert_eq!(session_in(&dir.path().join("missing"), sid), None);
    }

    #[test]
    fn pi_session_id_parsed_from_filename() {
        assert_eq!(
            parse_session_id_from_filename(
                "2024-12-03T14-00-00_019d76ad-9734-77c0-8169-a727a5524013.jsonl"
            ),
            Some("019d76ad-9734-77c0-8169-a727a5524013".to_string())
        );
        assert_eq!(parse_session_id_from_filename("not-a-session.txt"), None);
        assert_eq!(parse_session_id_from_filename("123_short.jsonl"), None);
    }
}
