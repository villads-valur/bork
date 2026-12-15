use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Stdio;

use anyhow::{bail, Context};

use crate::toml_lite;
use crate::types::AgentKind;

pub const WORKTREE_SKILL: &str = include_str!("../skills/worktree.md");
pub const BORK_CLI_SKILL: &str = include_str!("../skills/bork-cli.md");
const AGENTS_MD_TEMPLATE: &str = include_str!("../templates/AGENTS.md");
const CLAUDE_MD_TEMPLATE: &str = include_str!("../templates/CLAUDE.md");

const OPENCODE_JSONC: &str = r#"{
  "$schema": "https://opencode.ai/config.json"
}
"#;

/// Normalize a repo argument into a clone-able URL.
///
/// Supports:
/// - `owner/repo` -> `https://github.com/owner/repo.git`
/// - Full HTTPS URLs (passthrough)
/// - SSH URLs like `git@github.com:owner/repo.git` (passthrough)
pub fn normalize_repo_url(repo: &str) -> String {
    if repo.contains("://")
        || repo.starts_with("git@")
        || repo.starts_with('/')
        || repo.starts_with('.')
    {
        return repo.to_string();
    }
    format!("https://github.com/{}.git", repo)
}

/// Extract the repository name from any supported repo format.
///
/// Strips `.git` suffix and takes the last path/segment.
pub fn extract_repo_name(repo: &str) -> anyhow::Result<String> {
    let path_part = if let Some(rest) = repo.strip_prefix("git@") {
        // git@github.com:owner/repo.git -> owner/repo.git
        rest.rsplit(':').next().unwrap_or("")
    } else if repo.contains("://") {
        // https://github.com/owner/repo.git -> repo.git
        repo.split("://")
            .nth(1)
            .and_then(|s| s.rsplit('/').next())
            .unwrap_or("")
    } else if repo.starts_with('/') || repo.starts_with('.') {
        // Local path: /path/to/repo.git or ./repo -> last segment
        repo.trim_end_matches('/').rsplit('/').next().unwrap_or("")
    } else if repo.contains('/') {
        // owner/repo -> repo
        repo.rsplit('/').next().unwrap_or("")
    } else {
        repo
    };

    let name = path_part.strip_suffix(".git").unwrap_or(path_part);

    // For SSH URLs, take just the last segment (repo name)
    let name = name.rsplit('/').next().unwrap_or(name);

    if name.is_empty() {
        bail!("Could not extract repository name from: {}", repo);
    }

    Ok(name.to_string())
}

/// Clone `url` into `main_dir` (a container's `main/`) with live progress
/// output. Shared by `bork init` and `bork import`.
///
/// git's stderr is passed through as it arrives and also kept, so a failure
/// carries git's own reason (a SAML SSO block, a missing repo) instead of
/// just the exit code, which matters for the import summary printed after
/// the progress has scrolled away.
pub fn clone_repo(url: &str, main_dir: &Path) -> anyhow::Result<()> {
    // Not through `run`: stderr is shown as it arrives, which needs the child.
    let mut child = crate::external::git_command()
        .args(["clone", "--progress", "--", url])
        .arg(main_dir)
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to run git clone")?;
    let mut captured = Vec::new();
    if let Some(mut stderr) = child.stderr.take() {
        let mut buf = [0u8; 4096];
        let mut out = std::io::stderr();
        loop {
            match stderr.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let _ = out.write_all(&buf[..n]);
                    let _ = out.flush();
                    captured.extend_from_slice(&buf[..n]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
    let status = child.wait().context("Failed to run git clone")?;
    if !status.success() {
        let reason = clone_failure_reason(&String::from_utf8_lossy(&captured));
        match reason {
            Some(reason) => bail!("git clone failed: {reason}"),
            None => bail!("git clone failed (exit code: {})", status),
        }
    }
    Ok(())
}

/// The useful part of a failed clone's stderr: every message line, minus
/// progress (lines git rewrites with `\r`, or that end in `, done.`) and the
/// "Cloning into" banner, joined into one line. Adds a hint for GitHub's
/// SAML SSO block, since git's text doesn't say how to fix it.
fn clone_failure_reason(stderr: &str) -> Option<String> {
    let lines: Vec<&str> = stderr
        .split('\n')
        .filter(|line| !line.contains('\r'))
        .map(|line| line.trim())
        .map(|line| line.strip_prefix("remote:").map_or(line, str::trim))
        .filter(|line| {
            !line.is_empty() && !line.starts_with("Cloning into") && !line.ends_with(", done.")
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    let mut reason = lines.join(" ");
    if reason.contains("SAML SSO") {
        reason.push_str(
            " (authorize your token or SSH key for the organization, e.g. `gh auth refresh`, then retry)",
        );
    }
    Some(reason)
}

/// Initialize a new bork project by cloning a git repo and scaffolding the
/// `.bork/` directory structure.
///
/// `work_dir` overrides the working directory (defaults to cwd). This exists
/// so tests can run in a temp directory without side effects.
pub fn run_init(
    repo: &str,
    directory: Option<&str>,
    agent_kind: AgentKind,
    work_dir: Option<&Path>,
) -> anyhow::Result<()> {
    let cwd = match work_dir {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir().context("Failed to get current directory")?,
    };

    let repo_name = extract_repo_name(repo)?;
    let dir_name = directory.unwrap_or(&repo_name);
    crate::project_name::validate(dir_name).map_err(|error| {
        anyhow::anyhow!("{error} Pass a name after the repo: bork init {repo} <name>")
    })?;
    let container = cwd.join(dir_name);

    if container.exists() {
        bail!(
            "Directory '{}' already exists. Remove it first or choose a different name.",
            dir_name
        );
    }

    crate::project_name::validate_unregistered(dir_name, &container).map_err(|error| {
        anyhow::anyhow!("{error} Pass another name after the repo: bork init {repo} <name>")
    })?;

    let clone_url = normalize_repo_url(repo);
    let main_dir = container.join("main");

    println!("Cloning {} into {}/main ...", clone_url, dir_name);
    clone_repo(&clone_url, &main_dir)?;

    // Create .bork/ directory structure
    let bork_dir = container.join(".bork");
    fs::create_dir_all(bork_dir.join("agent-status"))
        .context("Failed to create .bork/agent-status directory")?;

    // Write config.toml
    let config_content = format!(
        "project_name = {}\nagent_kind = {}\n",
        toml_lite::quote(dir_name),
        toml_lite::quote(&agent_kind.to_string()),
    );
    fs::write(bork_dir.join("config.toml"), config_content)
        .context("Failed to write config.toml")?;

    // Write empty state.json
    let state_content = serde_json::to_string_pretty(&serde_json::json!({
        "issues": []
    }))?;
    fs::write(bork_dir.join("state.json"), state_content).context("Failed to write state.json")?;

    // Scaffold opencode.jsonc
    fs::write(container.join("opencode.jsonc"), OPENCODE_JSONC)
        .context("Failed to write opencode.jsonc")?;

    // Scaffold AGENTS.md at container root (unless one already exists)
    let agents_path = container.join("AGENTS.md");
    if !agents_path.exists() {
        let agents_content = AGENTS_MD_TEMPLATE.replace("{project_name}", dir_name);
        fs::write(&agents_path, agents_content).context("Failed to write AGENTS.md")?;
    }

    // Scaffold CLAUDE.md inside the git repo (unless one already exists)
    let claude_path = main_dir.join("CLAUDE.md");
    if !claude_path.exists() {
        let claude_content = CLAUDE_MD_TEMPLATE.replace("{project_name}", dir_name);
        fs::write(&claude_path, claude_content).context("Failed to write CLAUDE.md")?;
    }

    // Scaffold worktree skill for Claude Code
    let skill_dir = container.join(".claude/skills/worktree");
    fs::create_dir_all(&skill_dir).context("Failed to create .claude/skills/worktree")?;
    fs::write(skill_dir.join("SKILL.md"), WORKTREE_SKILL)
        .context("Failed to write worktree SKILL.md")?;

    // Scaffold CLI skill for Claude Code
    let cli_skill_dir = container.join(".claude/skills/bork-cli");
    fs::create_dir_all(&cli_skill_dir).context("Failed to create .claude/skills/bork-cli")?;
    fs::write(cli_skill_dir.join("SKILL.md"), BORK_CLI_SKILL)
        .context("Failed to write bork-cli SKILL.md")?;

    // Install agent hooks
    println!("Installing agent hooks...");
    if let Err(e) = crate::external::hooks::install() {
        eprintln!("Warning: hook installation failed: {}", e);
        eprintln!("You can run 'bork install' later to set up hooks.");
    }

    // Register project in global config
    if let Err(e) = crate::global_config::register_project(dir_name, &container) {
        eprintln!("Warning: failed to register project globally: {}", e);
    }

    println!();
    println!("Initialized bork project in ./{}/", dir_name);
    println!();
    println!("Next steps:");
    println!("  cd {}", dir_name);
    println!("  bork");

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn with_isolated_config(tmp: &Path, test: impl FnOnce()) {
        let config_dir = tmp.join("xdg-config");
        let _ = fs::create_dir_all(&config_dir);
        crate::global_config::with_test_config_home(&config_dir, test);
    }

    // --- clone_failure_reason ---

    #[test]
    fn clone_failure_reason_explains_a_saml_block_over_ssh() {
        let stderr = "Cloning into '/tmp/x/main'...\n\
            ERROR: The 'acme' organization has enabled or enforced SAML SSO.\n\
            To access this repository, you must use an SSH key authorized for this organization.\n\
            \n\
            fatal: Could not read from remote repository.\n";
        let reason = clone_failure_reason(stderr).unwrap();
        assert!(
            reason.starts_with("ERROR: The 'acme' organization has enabled or enforced SAML SSO.")
        );
        assert!(reason.contains("fatal: Could not read from remote repository."));
        assert!(reason.contains("gh auth refresh"));
        assert!(!reason.contains("Cloning into"));
    }

    #[test]
    fn clone_failure_reason_strips_remote_prefix_and_progress() {
        let stderr = "Cloning into 'main'...\n\
            remote: Enumerating objects: 5, done.\n\
            Receiving objects:  20% (1/5)\rReceiving objects: 100% (5/5), done.\n\
            remote: Repository not found.\n\
            fatal: repository 'https://github.com/acme/gone.git/' not found\n";
        assert_eq!(
            clone_failure_reason(stderr).unwrap(),
            "Repository not found. fatal: repository 'https://github.com/acme/gone.git/' not found"
        );
    }

    #[test]
    fn clone_failure_reason_is_none_without_a_message() {
        assert_eq!(clone_failure_reason(""), None);
        assert_eq!(clone_failure_reason("Cloning into 'main'...\n"), None);
    }

    #[test]
    fn clone_repo_error_carries_gits_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let err = clone_repo(
            tmp.path().join("missing.git").to_str().unwrap(),
            &tmp.path().join("main"),
        )
        .unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("does not exist"), "{message}");
    }

    // --- normalize_repo_url ---

    #[test]
    fn normalize_github_shorthand() {
        assert_eq!(
            normalize_repo_url("villads-valur/bork"),
            "https://github.com/villads-valur/bork.git"
        );
    }

    #[test]
    fn normalize_shorthand_with_dashes() {
        assert_eq!(
            normalize_repo_url("my-org/my-cool-project"),
            "https://github.com/my-org/my-cool-project.git"
        );
    }

    #[test]
    fn normalize_https_url_passthrough() {
        let url = "https://github.com/owner/repo.git";
        assert_eq!(normalize_repo_url(url), url);
    }

    #[test]
    fn normalize_https_url_without_git_suffix() {
        let url = "https://github.com/owner/repo";
        assert_eq!(normalize_repo_url(url), url);
    }

    #[test]
    fn normalize_ssh_url_passthrough() {
        let url = "git@github.com:owner/repo.git";
        assert_eq!(normalize_repo_url(url), url);
    }

    #[test]
    fn normalize_gitlab_https_passthrough() {
        let url = "https://gitlab.com/owner/repo.git";
        assert_eq!(normalize_repo_url(url), url);
    }

    #[test]
    fn normalize_absolute_path_passthrough() {
        let path = "/tmp/my-repo.git";
        assert_eq!(normalize_repo_url(path), path);
    }

    #[test]
    fn normalize_relative_path_passthrough() {
        let path = "./my-repo";
        assert_eq!(normalize_repo_url(path), path);
    }

    // --- extract_repo_name ---

    #[test]
    fn extract_name_from_shorthand() {
        assert_eq!(extract_repo_name("owner/repo").unwrap(), "repo");
    }

    #[test]
    fn extract_name_from_shorthand_with_dashes() {
        assert_eq!(
            extract_repo_name("my-org/my-project").unwrap(),
            "my-project"
        );
    }

    #[test]
    fn extract_name_from_https_with_git_suffix() {
        assert_eq!(
            extract_repo_name("https://github.com/owner/my-project.git").unwrap(),
            "my-project"
        );
    }

    #[test]
    fn extract_name_from_https_without_git_suffix() {
        assert_eq!(
            extract_repo_name("https://github.com/owner/my-project").unwrap(),
            "my-project"
        );
    }

    #[test]
    fn extract_name_from_ssh() {
        assert_eq!(
            extract_repo_name("git@github.com:owner/repo.git").unwrap(),
            "repo"
        );
    }

    #[test]
    fn extract_name_from_ssh_without_git_suffix() {
        assert_eq!(
            extract_repo_name("git@github.com:owner/repo").unwrap(),
            "repo"
        );
    }

    #[test]
    fn extract_name_from_absolute_path() {
        assert_eq!(
            extract_repo_name("/tmp/cool-project.git").unwrap(),
            "cool-project"
        );
    }

    #[test]
    fn extract_name_from_relative_path() {
        assert_eq!(extract_repo_name("./my-repo").unwrap(), "my-repo");
    }

    #[test]
    fn extract_name_empty_input_fails() {
        assert!(extract_repo_name("").is_err());
    }

    // --- run_init integration tests ---

    #[test]
    fn init_creates_bork_structure() {
        let tmp = std::env::temp_dir().join(format!("bork-test-init-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        with_isolated_config(&tmp, || {
            let bare_repo = tmp.join("test-repo.git");
            fs::create_dir_all(&bare_repo).unwrap();
            let output = Command::new("git")
                .args(["init", "--bare"])
                .current_dir(&bare_repo)
                .output()
                .unwrap();
            assert!(output.status.success(), "Failed to create bare repo");

            let result = run_init(
                bare_repo.to_str().unwrap(),
                Some("my-project"),
                AgentKind::OpenCode,
                Some(&tmp),
            );
            assert!(result.is_ok(), "run_init failed: {:?}", result.err());
        });

        let container = tmp.join("my-project");

        // Verify directory structure
        assert!(container.join("main").exists(), "main/ should exist");
        assert!(
            container.join("main/.git").exists(),
            "main/.git should exist"
        );
        assert!(
            container.join(".bork/config.toml").exists(),
            "config.toml should exist"
        );
        assert!(
            container.join(".bork/state.json").exists(),
            "state.json should exist"
        );
        assert!(
            container.join(".bork/agent-status").is_dir(),
            "agent-status/ should be a directory"
        );

        // Verify config content
        let config = fs::read_to_string(container.join(".bork/config.toml")).unwrap();
        assert!(
            config.contains("project_name = \"my-project\""),
            "config should contain project name"
        );
        assert!(
            config.contains("agent_kind = \"opencode\""),
            "config should contain agent kind"
        );

        // Verify state is empty
        let state: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(container.join(".bork/state.json")).unwrap())
                .unwrap();
        assert_eq!(state["issues"], serde_json::json!([]));

        // Verify opencode.jsonc
        assert!(
            container.join("opencode.jsonc").exists(),
            "opencode.jsonc should exist"
        );
        let oc = fs::read_to_string(container.join("opencode.jsonc")).unwrap();
        assert!(oc.contains("opencode.ai/config.json"));

        // Verify worktree skill
        assert!(
            container.join(".claude/skills/worktree/SKILL.md").exists(),
            "worktree SKILL.md should exist"
        );
        let skill = fs::read_to_string(container.join(".claude/skills/worktree/SKILL.md")).unwrap();
        assert!(skill.contains("git worktree"));

        // Verify AGENTS.md at container root
        assert!(
            container.join("AGENTS.md").exists(),
            "AGENTS.md should exist"
        );
        let agents = fs::read_to_string(container.join("AGENTS.md")).unwrap();
        assert!(
            agents.contains("my-project"),
            "AGENTS.md should contain project name"
        );
        assert!(
            agents.contains("bork issue start"),
            "AGENTS.md should mention bork issue start"
        );

        // Verify CLAUDE.md inside git repo
        assert!(
            container.join("main/CLAUDE.md").exists(),
            "CLAUDE.md should exist in main/"
        );
        let claude = fs::read_to_string(container.join("main/CLAUDE.md")).unwrap();
        assert!(
            claude.contains("my-project"),
            "CLAUDE.md should contain project name"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn init_with_claude_agent() {
        let tmp = std::env::temp_dir().join(format!("bork-test-claude-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        with_isolated_config(&tmp, || {
            let bare_repo = tmp.join("test-repo.git");
            fs::create_dir_all(&bare_repo).unwrap();
            Command::new("git")
                .args(["init", "--bare"])
                .current_dir(&bare_repo)
                .output()
                .unwrap();

            let result = run_init(
                bare_repo.to_str().unwrap(),
                Some("claude-project"),
                AgentKind::Claude,
                Some(&tmp),
            );
            assert!(result.is_ok(), "run_init failed: {:?}", result.err());
        });

        let config = fs::read_to_string(tmp.join("claude-project/.bork/config.toml")).unwrap();
        assert!(config.contains("agent_kind = \"claude\""));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn init_refuses_a_name_that_cant_be_a_branch_and_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let name = r#"my "quoted" proj"#;

        let error = run_init("acme/repo", Some(name), AgentKind::Claude, Some(tmp.path()))
            .unwrap_err()
            .to_string();

        assert!(error.contains("for example 'my-quoted-proj'"), "{error}");
        assert!(error.contains("bork init acme/repo <name>"), "{error}");
        assert!(!tmp.path().join(name).exists());
    }

    #[test]
    fn init_refuses_a_repo_name_that_cant_be_a_project_name() {
        let tmp = tempfile::tempdir().unwrap();

        let error = run_init("vercel/next.js", None, AgentKind::Claude, Some(tmp.path()))
            .unwrap_err()
            .to_string();

        assert!(error.contains("for example 'next-js'"), "{error}");
        assert!(!tmp.path().join("next.js").exists());
    }

    #[test]
    fn init_defaults_directory_to_repo_name() {
        let tmp =
            std::env::temp_dir().join(format!("bork-test-default-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        with_isolated_config(&tmp, || {
            let bare_repo = tmp.join("cool-project.git");
            fs::create_dir_all(&bare_repo).unwrap();
            Command::new("git")
                .args(["init", "--bare"])
                .current_dir(&bare_repo)
                .output()
                .unwrap();

            let result = run_init(
                bare_repo.to_str().unwrap(),
                None,
                AgentKind::OpenCode,
                Some(&tmp),
            );
            assert!(result.is_ok(), "run_init failed: {:?}", result.err());
        });

        assert!(
            tmp.join("cool-project/main").exists(),
            "Should create directory from repo name"
        );
        assert!(tmp.join("cool-project/.bork/config.toml").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn init_fails_if_directory_exists() {
        let tmp = std::env::temp_dir().join(format!("bork-test-exists-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("existing")).unwrap();

        let result = run_init(
            "owner/repo",
            Some("existing"),
            AgentKind::OpenCode,
            Some(&tmp),
        );

        assert!(result.is_err(), "Should fail when directory exists");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("already exists"),
            "Error should mention directory exists, got: {}",
            err
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn init_refuses_a_name_another_project_has_before_cloning() {
        let tmp = tempfile::tempdir().unwrap();
        let registered = tmp.path().join("elsewhere/api");
        fs::create_dir_all(registered.join(".bork")).unwrap();
        fs::write(
            registered.join(".bork/config.toml"),
            "project_name = \"api\"\n",
        )
        .unwrap();

        with_isolated_config(tmp.path(), || {
            crate::global_config::register_project("api", &registered).unwrap();

            let err = run_init(
                "owner/repo",
                Some("api"),
                AgentKind::Claude,
                Some(tmp.path()),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("already registered"), "{err}");
        });
        assert!(!tmp.path().join("api").exists());
    }

    #[test]
    fn init_fails_with_bad_clone_url() {
        let tmp = std::env::temp_dir().join(format!("bork-test-bad-url-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let result = run_init(
            "https://github.com/nonexistent/repo-that-does-not-exist-12345.git",
            Some("bad-clone"),
            AgentKind::OpenCode,
            Some(&tmp),
        );

        assert!(result.is_err(), "Should fail with bad clone URL");

        // Container dir should not be left behind on clone failure
        // (git clone creates and cleans up on failure)

        let _ = fs::remove_dir_all(&tmp);
    }
}
