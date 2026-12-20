use std::path::{Path, PathBuf};

use crate::external::hooks;
use crate::paths;
use crate::types::AgentMode;

use super::{
    exists_in_any_subdir, generate_uuid, shell_escape_single_quotes, AgentProvider, LaunchContext,
};

pub struct Claude;

impl AgentProvider for Claude {
    fn binary(&self) -> &'static str {
        "claude"
    }

    fn display_name(&self) -> &'static str {
        "claude"
    }

    fn parse_aliases(&self) -> &'static [&'static str] {
        &["claude"]
    }

    fn mode_flag(&self, mode: AgentMode) -> &'static str {
        match mode {
            AgentMode::Plan => "--permission-mode plan",
            AgentMode::Yolo => "--dangerously-skip-permissions",
            AgentMode::Build => "",
        }
    }

    fn has_modes(&self) -> bool {
        true
    }

    fn supports_yolo(&self) -> bool {
        true
    }

    fn build_cmd(&self, ctx: &LaunchContext) -> (String, Option<String>, Option<String>) {
        let session_display_name = format!("{}: {}", ctx.issue.id, ctx.issue.title);
        let escaped_name = shell_escape_single_quotes(&session_display_name);

        if let Some(sid) = ctx.current_session {
            // Resume existing session: history is preserved, so the only
            // prompt it can carry is a kind brief.
            let escaped_sid = shell_escape_single_quotes(sid);
            let cmd = format!(
                "{} && claude --name '{}'{} --resume '{}'",
                ctx.env_prefix, escaped_name, ctx.trailing, escaped_sid,
            );
            if ctx.brief_on_resume {
                let cmd = format!("{cmd} {}{}", ctx.prompt_subst, ctx.prompt_cleanup);
                return (cmd, Some(sid.to_string()), Some(ctx.build_prompt()));
            }
            (cmd, Some(sid.to_string()), None)
        } else {
            // Fresh session: stage prompt and optionally pre-assign a UUID
            let prompt = ctx.build_prompt();
            let uuid = generate_uuid().unwrap_or_default();
            if uuid.is_empty() {
                let cmd = format!(
                    "{} && claude --name '{}'{} {}{}",
                    ctx.env_prefix,
                    escaped_name,
                    ctx.trailing,
                    ctx.prompt_subst,
                    ctx.prompt_cleanup,
                );
                (cmd, None, Some(prompt))
            } else {
                let escaped_uuid = shell_escape_single_quotes(&uuid);
                let cmd = format!(
                    "{} && claude --name '{}'{} --session-id '{}' {}{}",
                    ctx.env_prefix,
                    escaped_name,
                    ctx.trailing,
                    escaped_uuid,
                    ctx.prompt_subst,
                    ctx.prompt_cleanup,
                );
                (cmd, Some(uuid), Some(prompt))
            }
        }
    }

    fn has_session(&self, _project_root: &Path, session_id: &str) -> bool {
        config_dir()
            .and_then(|dir| transcript_exists(&dir.join("projects"), session_id))
            .unwrap_or(true)
    }

    fn install_hooks(&self) -> anyhow::Result<()> {
        hooks::install_claude_hooks()
    }

    fn uninstall_hooks(&self) -> anyhow::Result<()> {
        hooks::uninstall_claude_hooks()
    }
}

/// Claude's config dir: `CLAUDE_CONFIG_DIR` when set, else `~/.claude`.
/// Holds its transcripts and the `settings.json` bork's hooks go in.
pub(crate) fn config_dir() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => Some(paths::home_dir()?.join(".claude")),
    }
}

/// Claude keeps transcripts in `<config dir>/projects/<encoded cwd>/<id>.jsonl`.
/// Searches every project dir rather than re-deriving Claude's cwd encoding,
/// which truncates long paths.
fn transcript_exists(projects_dir: &Path, session_id: &str) -> Option<bool> {
    exists_in_any_subdir(projects_dir, &format!("{session_id}.jsonl"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const SID: &str = "cb2f9a52-8df5-4b17-8088-883ed5edcec6";

    #[test]
    fn transcript_found_in_any_project_dir() {
        let root = tempfile::TempDir::new().unwrap();
        fs::create_dir(root.path().join("-Users-x-code-bork")).unwrap();
        fs::create_dir(root.path().join("-Users-x-other")).unwrap();
        fs::write(
            root.path()
                .join("-Users-x-other")
                .join(format!("{SID}.jsonl")),
            "",
        )
        .unwrap();

        assert_eq!(transcript_exists(root.path(), SID), Some(true));
    }

    #[test]
    fn transcript_missing() {
        let root = tempfile::TempDir::new().unwrap();
        fs::create_dir(root.path().join("-Users-x-code-bork")).unwrap();

        assert_eq!(transcript_exists(root.path(), SID), Some(false));
    }

    #[test]
    fn stray_file_in_projects_dir_is_ignored() {
        let root = tempfile::TempDir::new().unwrap();
        fs::create_dir(root.path().join("-Users-x-code-bork")).unwrap();
        fs::write(root.path().join(".DS_Store"), "").unwrap();

        assert_eq!(transcript_exists(root.path(), SID), Some(false));
    }

    #[test]
    fn unreadable_project_subdir_is_unknown() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::TempDir::new().unwrap();
        let project = root.path().join("-Users-x-code-bork");
        fs::create_dir(&project).unwrap();
        fs::set_permissions(&project, fs::Permissions::from_mode(0o000)).unwrap();

        let result = transcript_exists(root.path(), SID);
        fs::set_permissions(&project, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(result, None);
    }

    #[test]
    fn unreadable_projects_dir_is_unknown() {
        let root = tempfile::TempDir::new().unwrap();

        assert_eq!(transcript_exists(&root.path().join("nope"), SID), None);
    }
}
