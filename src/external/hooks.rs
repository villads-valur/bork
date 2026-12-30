use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::external::agent::{claude, codex, opencode, pi};
use crate::global_config::normalize_path;

const OPENCODE_PLUGIN: &str = include_str!("../../plugins/bork-status.ts");

const PI_EXTENSION: &str = include_str!("../../plugins/bork-status-pi.ts");

/// The command every Claude Code and Codex hook runs. `bork agent-hook`
/// (`agent_hook.rs`) reads the payload and writes the status file, so the
/// status logic ships with the binary instead of living in settings files.
/// Outside a bork session it only drains stdin. It names `BORK_STATUS_DIR`,
/// which is how `is_bork_hook` recognises it. `BORK_BIN` points it at
/// another build.
fn hook_command(agent: &str) -> String {
    format!(
        "if [ -n \"$BORK_STATUS_DIR\" ] && [ -n \"$BORK_SESSION\" ]; then \
         \"${{BORK_BIN:-bork}}\" agent-hook {agent} >/dev/null 2>&1; \
         else cat >/dev/null; fi; true"
    )
}

/// One hook entry per event, each with an optional tool matcher.
fn hook_entries(
    agent: &str,
    events: &[(&str, Option<&str>)],
) -> serde_json::Map<String, serde_json::Value> {
    events
        .iter()
        .map(|(event, matcher)| {
            let mut entry = serde_json::json!({
                "hooks": [{"type": "command", "command": hook_command(agent)}]
            });
            if let Some(matcher) = matcher {
                entry["matcher"] = serde_json::json!(matcher);
            }
            (event.to_string(), serde_json::json!([entry]))
        })
        .collect()
}

fn claude_hooks() -> serde_json::Map<String, serde_json::Value> {
    hook_entries(
        "claude",
        &[
            ("SessionStart", None),
            ("UserPromptSubmit", None),
            ("PreToolUse", Some("*")),
            ("PostToolUse", Some("*")),
            ("Stop", None),
            ("Notification", None),
            ("PermissionRequest", None),
        ],
    )
}

/// Codex has no Notification event, so only a permission prompt shows as
/// waiting; a question in its reply shows as an unread reply instead.
fn codex_hooks() -> serde_json::Map<String, serde_json::Value> {
    hook_entries(
        "codex",
        &[
            ("SessionStart", None),
            ("UserPromptSubmit", None),
            ("PreToolUse", Some("Bash")),
            ("PermissionRequest", None),
            ("PostToolUse", None),
            ("Stop", None),
            ("Interrupt", None),
        ],
    )
}

/// `bork install`: the global hooks, plus the bundled skills in every
/// registered project.
pub fn install() -> anyhow::Result<()> {
    install_global_hooks()?;
    refresh_skills();
    Ok(())
}

/// Install bork hooks for every registered agent that ships them, and the
/// Rex Ctrl+q binding when Rex is installed. Touches no project.
///
/// Iterates `AgentKind::ALL` through the provider registry so a new harness
/// with hooks is picked up without editing a hand-written call list here.
pub fn install_global_hooks() -> anyhow::Result<()> {
    install_agent_hooks()?;
    if let Err(e) = crate::external::rex_config::install_board_binding() {
        eprintln!("  Rex Ctrl+q binding not installed: {e:#}");
    }
    println!("bork hooks installed successfully");
    Ok(())
}

/// Only the global agent hooks, without touching any project's skills.
/// For `bork import`, which restores each project's skills from the backup.
pub fn install_agent_hooks() -> anyhow::Result<()> {
    for kind in crate::types::AgentKind::ALL {
        crate::external::agent::provider(kind).install_hooks()?;
    }
    Ok(())
}

/// Whether `path` already exists and holds exactly `content`.
fn file_has_content(path: &Path, content: &str) -> bool {
    fs::read_to_string(path).is_ok_and(|existing| existing == content)
}

const SKILLS: [(&str, &str); 2] = [
    ("worktree", include_str!("../../skills/worktree.md")),
    ("bork-cli", include_str!("../../skills/bork-cli.md")),
];

/// `.claude/skills/` is read by Claude Code; `.agents/skills/` is the
/// cross-agent standard that Pi (and other harnesses) discover. Skills go to
/// both so every supported agent picks them up.
const SKILL_ROOTS: [&str; 2] = [".claude/skills", ".agents/skills"];

/// Write the bundled skills to one project. Returns whether anything changed.
/// A copy that differs is overwritten, also when it was edited by hand: an
/// edit can't be told apart from an older version, and keeping it would leave
/// agents with outdated commands.
pub fn install_skills_in(project_root: &Path) -> anyhow::Result<bool> {
    let mut changed = false;
    for root in SKILL_ROOTS {
        for (name, content) in SKILLS {
            let skill_dir = project_root.join(root).join(name);
            let skill_path = skill_dir.join("SKILL.md");
            if file_has_content(&skill_path, content) {
                continue;
            }
            fs::create_dir_all(&skill_dir)
                .and_then(|()| fs::write(&skill_path, content))
                .with_context(|| format!("writing {}", skill_path.display()))?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Bring the bundled skills up to date in every registered project and the
/// one bork runs in. A project that can't be written is reported and doesn't
/// stop the others.
pub fn refresh_skills() {
    let refresh = refresh_skills_from(&crate::config::find_project_root());
    for project in &refresh.updated {
        println!("Updated bork's skills in {}", project.display());
    }
    for failure in &refresh.failures {
        eprintln!("Warning: bork's skills not updated: {failure}");
    }
}

#[derive(Default)]
struct SkillRefresh {
    updated: Vec<PathBuf>,
    failures: Vec<String>,
}

fn refresh_skills_from(current_root: &Path) -> SkillRefresh {
    let mut refresh = SkillRefresh::default();
    let mut roots = vec![current_root.to_path_buf()];
    match crate::global_config::try_list_projects() {
        Ok(projects) => roots.extend(projects.into_iter().map(|project| project.path)),
        Err(err) => refresh.failures.push(format!("{err:#}")),
    }

    let mut seen = HashSet::new();
    for root in roots {
        // A registered project's folder can be gone or on an unmounted disk.
        if !root.join(".bork").is_dir() || !seen.insert(normalize_path(&root)) {
            continue;
        }
        match install_skills_in(&root) {
            Ok(true) => refresh.updated.push(root),
            Ok(false) => {}
            Err(err) => refresh.failures.push(format!("{err:#}")),
        }
    }
    refresh
}

/// Remove bork hooks from every registered agent that ships them.
pub fn uninstall() -> anyhow::Result<()> {
    for kind in crate::types::AgentKind::ALL {
        crate::external::agent::provider(kind).uninstall_hooks()?;
    }
    if let Err(e) = crate::external::rex_config::uninstall_board_binding() {
        eprintln!("  Rex Ctrl+q binding not removed: {e}");
    }
    println!("bork hooks uninstalled successfully");
    Ok(())
}

fn opencode_plugin_path() -> anyhow::Result<PathBuf> {
    Ok(require_dir(opencode::config_dir(), "OpenCode")?
        .join("plugins")
        .join("bork-status.ts"))
}

pub(crate) fn install_opencode_plugin() -> anyhow::Result<()> {
    let path = opencode_plugin_path()?;

    if path.exists() {
        if let Ok(existing) = fs::read_to_string(&path) {
            if existing == OPENCODE_PLUGIN {
                println!("  OpenCode plugin already installed (skipped)");
                return Ok(());
            }
        }
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, OPENCODE_PLUGIN)?;
    println!("  OpenCode plugin installed at {}", path.display());
    Ok(())
}

pub(crate) fn uninstall_opencode_plugin() -> anyhow::Result<()> {
    let path = opencode_plugin_path()?;
    if path.exists() {
        fs::remove_file(&path)?;
        println!("  OpenCode plugin removed from {}", path.display());
    } else {
        println!("  OpenCode plugin not found (already removed)");
    }
    Ok(())
}

// --- Pi extension ---

/// Pi loads extensions from `<PI_CODING_AGENT_DIR or ~/.pi/agent>/extensions/`.
fn pi_extension_path() -> anyhow::Result<PathBuf> {
    Ok(require_dir(pi::agent_dir(), "Pi")?
        .join("extensions")
        .join("bork-status.ts"))
}

/// An agent's own dir, from its provider. Without a home dir there is
/// nowhere to install into, which is an error rather than a path relative
/// to the cwd.
fn require_dir(dir: Option<PathBuf>, agent: &str) -> anyhow::Result<PathBuf> {
    dir.with_context(|| format!("can't locate {agent}'s config dir: HOME is not set"))
}

pub(crate) fn install_pi_extension() -> anyhow::Result<()> {
    let path = pi_extension_path()?;

    if file_has_content(&path, PI_EXTENSION) {
        println!("  Pi extension already installed (skipped)");
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, PI_EXTENSION)?;
    println!("  Pi extension installed at {}", path.display());
    Ok(())
}

pub(crate) fn uninstall_pi_extension() -> anyhow::Result<()> {
    let path = pi_extension_path()?;
    if path.exists() {
        fs::remove_file(&path)?;
        println!("  Pi extension removed from {}", path.display());
    } else {
        println!("  Pi extension not found (already removed)");
    }
    Ok(())
}

fn claude_settings_path() -> anyhow::Result<PathBuf> {
    Ok(require_dir(claude::config_dir(), "Claude Code")?.join("settings.json"))
}

fn codex_hooks_path() -> anyhow::Result<PathBuf> {
    Ok(require_dir(codex::codex_dir(), "Codex")?.join("hooks.json"))
}

fn codex_config_path() -> anyhow::Result<PathBuf> {
    Ok(require_dir(codex::codex_dir(), "Codex")?.join("config.toml"))
}

// --- Shared hooks helpers ---

/// Check whether all expected hook entries are already present in `file[hooks_key]`.
fn json_hooks_already_installed(
    path: &PathBuf,
    expected: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    let Ok(contents) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(settings) = serde_json::from_str::<serde_json::Value>(&contents) else {
        return false;
    };
    let Some(hooks) = settings.get("hooks").and_then(|v| v.as_object()) else {
        return false;
    };

    expected.iter().all(|(event_name, bork_entries)| {
        let Some(existing) = hooks.get(event_name).and_then(|v| v.as_array()) else {
            return false;
        };
        let Some(expected_arr) = bork_entries.as_array() else {
            return false;
        };
        expected_arr.iter().all(|entry| existing.contains(entry))
    })
}

/// Merge bork hook entries into `file["hooks"]`, replacing any existing bork hooks.
fn merge_hooks_into_file(
    path: &Path,
    expected: &serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut settings: serde_json::Value = if path.exists() {
        let contents = fs::read_to_string(path)?;
        serde_json::from_str(&contents).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };

    let root = settings
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("{} is not an object", path.display()))?;

    if !root.contains_key("hooks") {
        root.insert("hooks".to_string(), serde_json::json!({}));
    }

    let existing_hooks: &mut serde_json::Map<String, serde_json::Value> = root
        .get_mut("hooks")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| anyhow::anyhow!("hooks is not an object"))?;

    for (event_name, bork_entries) in expected {
        let Some(bork_arr) = bork_entries.as_array() else {
            continue;
        };

        if let Some(existing_entries) = existing_hooks.get_mut(event_name) {
            let Some(existing_arr) = existing_entries.as_array_mut() else {
                continue;
            };
            existing_arr.retain(|entry| !is_bork_hook(entry));
            for entry in bork_arr {
                existing_arr.push(entry.clone());
            }
        } else {
            existing_hooks.insert(
                event_name.clone(),
                serde_json::Value::Array(bork_arr.clone()),
            );
        }
    }

    let json = serde_json::to_string_pretty(&settings)?;
    fs::write(path, format!("{}\n", json))?;
    Ok(())
}

/// Remove all bork hook entries from `file["hooks"]`, cleaning up empty events.
fn remove_hooks_from_file(path: &Path) -> anyhow::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }

    let contents = fs::read_to_string(path)?;
    let mut settings: serde_json::Value =
        serde_json::from_str(&contents).unwrap_or_else(|_| serde_json::json!({}));

    let Some(hooks_obj) = settings.get_mut("hooks").and_then(|v| v.as_object_mut()) else {
        return Ok(false);
    };

    let mut empty_events = Vec::new();
    for (event_name, entries) in hooks_obj.iter_mut() {
        if let Some(arr) = entries.as_array_mut() {
            arr.retain(|entry| !is_bork_hook(entry));
            if arr.is_empty() {
                empty_events.push(event_name.clone());
            }
        }
    }
    for event_name in empty_events {
        hooks_obj.remove(&event_name);
    }

    let json = serde_json::to_string_pretty(&settings)?;
    fs::write(path, format!("{}\n", json))?;
    Ok(true)
}

// --- Claude hooks ---

pub(crate) fn install_claude_hooks() -> anyhow::Result<()> {
    let path = claude_settings_path()?;
    let expected = claude_hooks();

    if path.exists() && json_hooks_already_installed(&path, &expected) {
        println!("  Claude Code hooks already installed (skipped)");
        return Ok(());
    }

    merge_hooks_into_file(&path, &expected)?;
    println!("  Claude Code hooks installed in {}", path.display());
    Ok(())
}

pub(crate) fn uninstall_claude_hooks() -> anyhow::Result<()> {
    let path = claude_settings_path()?;
    if remove_hooks_from_file(&path)? {
        println!("  Claude Code hooks removed from {}", path.display());
    } else {
        println!("  Claude Code settings not found (already removed)");
    }
    Ok(())
}

// --- Codex hooks ---

pub(crate) fn install_codex_hooks() -> anyhow::Result<()> {
    ensure_codex_hooks_feature_enabled()?;

    let path = codex_hooks_path()?;
    let expected = codex_hooks();

    if path.exists() && json_hooks_already_installed(&path, &expected) {
        println!("  Codex hooks already installed (skipped)");
        return Ok(());
    }

    merge_hooks_into_file(&path, &expected)?;
    println!("  Codex hooks installed in {}", path.display());
    Ok(())
}

pub(crate) fn uninstall_codex_hooks() -> anyhow::Result<()> {
    let path = codex_hooks_path()?;
    if remove_hooks_from_file(&path)? {
        println!("  Codex hooks removed from {}", path.display());
    } else {
        println!("  Codex hooks not found (already removed)");
    }
    Ok(())
}

fn ensure_codex_hooks_feature_enabled() -> anyhow::Result<()> {
    let path = codex_config_path()?;
    crate::config::upsert_toml_file(&path, Some("features"), "codex_hooks", "true")?;
    println!("  Codex hooks feature enabled in {}", path.display());
    Ok(())
}

fn is_bork_hook(entry: &serde_json::Value) -> bool {
    entry
        .get("hooks")
        .and_then(|v| v.as_array())
        .is_some_and(|hooks| {
            hooks.iter().any(|hook| {
                hook.get("command")
                    .and_then(|v| v.as_str())
                    .is_some_and(|cmd| cmd.contains("BORK_STATUS_DIR"))
            })
        })
}

#[cfg(test)]
mod tests {
    use crate::global_config::register_project;

    use super::*;
    use serde_json::json;

    // --- is_bork_hook ---

    #[test]
    fn is_bork_hook_with_bork_command() {
        let entry = json!({
            "hooks": [{
                "type": "command",
                "command": "echo BORK_STATUS_DIR test"
            }]
        });
        assert!(is_bork_hook(&entry));
    }

    #[test]
    fn is_bork_hook_without_bork_command() {
        let entry = json!({
            "hooks": [{
                "type": "command",
                "command": "echo hello"
            }]
        });
        assert!(!is_bork_hook(&entry));
    }

    #[test]
    fn is_bork_hook_no_hooks_key() {
        let entry = json!({"type": "command"});
        assert!(!is_bork_hook(&entry));
    }

    #[test]
    fn is_bork_hook_empty_hooks_array() {
        let entry = json!({"hooks": []});
        assert!(!is_bork_hook(&entry));
    }

    #[test]
    fn is_bork_hook_hooks_not_array() {
        let entry = json!({"hooks": "not an array"});
        assert!(!is_bork_hook(&entry));
    }

    #[test]
    fn is_bork_hook_command_not_string() {
        let entry = json!({"hooks": [{"command": 42}]});
        assert!(!is_bork_hook(&entry));
    }

    // --- json_hooks_already_installed ---

    fn claude_hook_entries() -> serde_json::Map<String, serde_json::Value> {
        claude_hooks()
    }

    #[test]
    fn hooks_installed_detects_full_match() {
        let tmp = std::env::temp_dir().join("bork-test-hooks-installed.json");
        let settings = json!({
            "hooks": claude_hooks()
        });
        std::fs::write(&tmp, serde_json::to_string(&settings).unwrap()).unwrap();
        assert!(json_hooks_already_installed(&tmp, &claude_hook_entries()));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn hooks_installed_false_when_no_file() {
        let tmp = std::env::temp_dir().join("bork-test-hooks-nonexistent.json");
        assert!(!json_hooks_already_installed(&tmp, &claude_hook_entries()));
    }

    #[test]
    fn hooks_installed_false_when_empty_hooks() {
        let tmp = std::env::temp_dir().join("bork-test-hooks-empty.json");
        let settings = json!({"hooks": {}});
        std::fs::write(&tmp, serde_json::to_string(&settings).unwrap()).unwrap();
        assert!(!json_hooks_already_installed(&tmp, &claude_hook_entries()));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn hooks_installed_false_when_no_hooks_key() {
        let tmp = std::env::temp_dir().join("bork-test-hooks-nokey.json");
        let settings = json!({"other": "stuff"});
        std::fs::write(&tmp, serde_json::to_string(&settings).unwrap()).unwrap();
        assert!(!json_hooks_already_installed(&tmp, &claude_hook_entries()));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn hooks_installed_false_when_invalid_json() {
        let tmp = std::env::temp_dir().join("bork-test-hooks-invalid.json");
        std::fs::write(&tmp, "not json").unwrap();
        assert!(!json_hooks_already_installed(&tmp, &claude_hook_entries()));
        let _ = std::fs::remove_file(&tmp);
    }

    // --- regression: hook commands must exit 0 when BORK env vars are unset ---

    fn assert_all_hooks_exit_zero_without_env(events: &serde_json::Map<String, serde_json::Value>) {
        let mut count = 0;
        for (event_name, entries) in events {
            for entry in entries.as_array().expect("event entries are array") {
                let matcher = entry
                    .get("matcher")
                    .and_then(|v| v.as_str())
                    .unwrap_or("<none>");
                let hooks = entry
                    .get("hooks")
                    .and_then(|v| v.as_array())
                    .expect("entry has hooks array");
                for hook in hooks {
                    let cmd = hook
                        .get("command")
                        .and_then(|v| v.as_str())
                        .expect("hook has command string");
                    let status = std::process::Command::new("sh")
                        .arg("-c")
                        .arg(cmd)
                        .env_remove("BORK_STATUS_DIR")
                        .env_remove("BORK_SESSION")
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .expect("sh -c runs");
                    assert!(
                        status.success(),
                        "{}[{}] exited {:?} with BORK env unset\n  cmd: {}",
                        event_name,
                        matcher,
                        status.code(),
                        cmd
                    );
                    count += 1;
                }
            }
        }
        assert!(count > 0, "expected at least one hook command");
    }

    // What each event does to the status is tested in `agent_hook.rs`.

    #[test]
    fn every_hook_is_recognised_as_borks_so_install_replaces_it() {
        for events in [claude_hooks(), codex_hooks()] {
            for (event, entries) in events {
                for entry in entries.as_array().unwrap() {
                    assert!(is_bork_hook(entry), "{event}");
                }
            }
        }
    }

    #[test]
    fn both_agents_report_permission_prompts_and_finished_turns() {
        for events in [claude_hooks(), codex_hooks()] {
            for event in [
                "PermissionRequest",
                "PostToolUse",
                "Stop",
                "UserPromptSubmit",
            ] {
                assert!(events.contains_key(event), "{event}");
            }
        }
    }

    #[test]
    fn installing_over_the_old_shell_hooks_replaces_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let old = json!({"hooks": {"Stop": [
            {"hooks": [{"type": "command", "command": "printf x > \"$BORK_STATUS_DIR/$BORK_SESSION.json\""}]},
            {"hooks": [{"type": "command", "command": "echo mine"}]},
        ]}});
        fs::write(&path, old.to_string()).unwrap();

        merge_hooks_into_file(&path, &claude_hooks()).unwrap();

        let settings: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let commands: Vec<&str> = settings["hooks"]["Stop"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["hooks"][0]["command"].as_str().unwrap())
            .collect();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0], "echo mine");
        assert!(commands[1].contains("agent-hook claude"));
    }

    #[test]
    fn claude_hooks_exit_zero_when_bork_env_unset() {
        assert_all_hooks_exit_zero_without_env(&claude_hooks());
    }

    #[test]
    fn codex_hooks_exit_zero_when_bork_env_unset() {
        assert_all_hooks_exit_zero_without_env(&codex_hooks());
    }

    fn project(parent: &Path, name: &str) -> PathBuf {
        let root = parent.join(name);
        fs::create_dir_all(root.join(".bork")).unwrap();
        root
    }

    fn write_skill(project: &Path, skill: &str, content: &str) {
        let dir = project.join(skill);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), content).unwrap();
    }

    fn assert_has_current_skills(project: &Path) {
        for (path, bundled) in [
            (".claude/skills/worktree", "skills/worktree.md"),
            (".claude/skills/bork-cli", "skills/bork-cli.md"),
            (".agents/skills/worktree", "skills/worktree.md"),
            (".agents/skills/bork-cli", "skills/bork-cli.md"),
        ] {
            let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(bundled);
            assert_eq!(
                fs::read_to_string(project.join(path).join("SKILL.md")).unwrap(),
                fs::read_to_string(source).unwrap(),
                "{path} in {}",
                project.display()
            );
        }
    }

    /// Runs `test` with a temp dir that also holds the project registry.
    fn with_registry(test: impl FnOnce(&Path)) {
        let dir = tempfile::tempdir().unwrap();
        crate::global_config::with_test_config_home(&dir.path().join("config"), || {
            test(dir.path())
        });
    }

    #[test]
    fn refresh_updates_every_registered_project_and_the_current_one() {
        with_registry(|dir| {
            let stale = project(dir, "stale");
            write_skill(&stale, ".claude/skills/worktree", "an older version");
            let without_skills = project(dir, "without-skills");
            register_project("stale", &stale).unwrap();
            register_project("without-skills", &without_skills).unwrap();
            let unregistered = project(dir, "unregistered");

            let refresh = refresh_skills_from(&unregistered);

            assert!(refresh.failures.is_empty(), "{:?}", refresh.failures);
            for root in [&stale, &without_skills, &unregistered] {
                assert_has_current_skills(root);
            }
        });
    }

    #[test]
    fn refresh_reports_only_projects_it_changed() {
        with_registry(|dir| {
            let first = project(dir, "first");
            let second = project(dir, "second");
            register_project("first", &first).unwrap();
            register_project("second", &second).unwrap();
            assert_eq!(refresh_skills_from(&first).updated.len(), 2);

            write_skill(&second, ".agents/skills/bork-cli", "edited by hand");
            let refresh = refresh_skills_from(&first);

            assert_eq!(refresh.updated.len(), 1);
            assert!(refresh.updated[0].ends_with("second"));
            assert_has_current_skills(&second);
        });
    }

    #[test]
    fn refresh_leaves_other_skills_alone() {
        with_registry(|dir| {
            let root = project(dir, "proj");
            write_skill(&root, ".claude/skills/deploy", "the project's own skill");

            refresh_skills_from(&root);

            assert_eq!(
                fs::read_to_string(root.join(".claude/skills/deploy/SKILL.md")).unwrap(),
                "the project's own skill"
            );
        });
    }

    #[test]
    fn refresh_skips_missing_projects_without_recreating_them() {
        with_registry(|dir| {
            let gone = project(dir, "gone");
            let present = project(dir, "present");
            register_project("gone", &gone).unwrap();
            register_project("present", &present).unwrap();
            fs::remove_dir_all(&gone).unwrap();

            // Run from a folder that isn't a bork project.
            let refresh = refresh_skills_from(dir);

            assert!(refresh.failures.is_empty(), "{:?}", refresh.failures);
            assert!(!gone.exists());
            assert!(!dir.join(".claude").exists());
            assert_has_current_skills(&present);
        });
    }

    #[test]
    fn a_project_that_cannot_be_written_does_not_stop_the_others() {
        with_registry(|dir| {
            let blocked = project(dir, "blocked");
            fs::write(blocked.join(".claude"), "a file, not a folder").unwrap();
            let fine = project(dir, "fine");
            register_project("blocked", &blocked).unwrap();
            register_project("fine", &fine).unwrap();

            let refresh = refresh_skills_from(dir);

            assert_eq!(refresh.failures.len(), 1);
            assert!(refresh.failures[0].contains("blocked"));
            assert_has_current_skills(&fine);
        });
    }

    #[test]
    fn a_corrupt_registry_is_reported_and_the_current_project_still_refreshed() {
        with_registry(|dir| {
            let current = project(dir, "current");
            let config_dir = crate::global_config::global_config_dir();
            fs::create_dir_all(&config_dir).unwrap();
            fs::write(config_dir.join("projects.json"), "{not json").unwrap();

            let refresh = refresh_skills_from(&current);

            assert_eq!(refresh.failures.len(), 1);
            assert_has_current_skills(&current);
        });
    }
}
