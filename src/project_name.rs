//! Which names a new project may take.
//!
//! A project name becomes part of issue ids (`{name}-{n}`), tmux session
//! names, worktree folders and the git branches of older worktrees
//! (`{name}-{n}/{slug}`), so it has to be valid in all of them. Projects that
//! are already registered are never checked: a name that predates this rule
//! keeps working as it did.

use std::path::Path;

const ALLOWED: &str = "letters, digits, '-' and '_', starting with a letter or digit";

/// Check a name before a project is created or first registered under it.
/// The error names the rule and suggests a cleaned-up version.
///
/// The rule is narrower than each tool's own: `git check-ref-format`
/// refuses spaces, `..`, `~^:?*[\`, a leading `-` and a trailing `.lock`,
/// tmux turns `.` and `:` in a session name into `_`, and anything a shell
/// would need quoted makes the folder awkward. ASCII letters, digits, `-`
/// and `_` pass everywhere.
pub fn validate(name: &str) -> Result<(), String> {
    if is_valid(name) {
        return Ok(());
    }
    Err(format!(
        "'{name}' can't be used as a project name, because the name becomes part of issue ids, \
         tmux sessions and folder names. Use {ALLOWED}, for example '{}'.",
        suggest(name)
    ))
}

/// [`validate`] for a project that exists on disk and is about to be
/// registered. One the registry already has, by path or by name (it was
/// moved), passes whatever it is called. A name match is only a move when
/// the registered folder is gone: a project still there is another project,
/// and two can't share a name.
pub fn validate_unregistered(name: &str, project_root: &Path) -> Result<(), String> {
    if let Some(taken) = crate::global_config::name_taken(name, project_root) {
        return Err(taken);
    }
    if crate::global_config::knows_project(name, project_root) {
        return Ok(());
    }
    validate(name)
}

fn is_valid(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_alphanumeric()) && name.chars().all(is_allowed)
}

fn is_allowed(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'
}

/// The closest valid name: every run of other characters becomes one `-`.
fn suggest(name: &str) -> String {
    let mut cleaned = String::new();
    for ch in name.chars() {
        if is_allowed(ch) {
            cleaned.push(ch);
        } else if !cleaned.ends_with('-') {
            cleaned.push('-');
        }
    }
    let cleaned = cleaned.trim_matches(|ch| ch == '-' || ch == '_');
    if cleaned.is_empty() {
        return "project".to_string();
    }
    cleaned.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_names_made_of_letters_digits_dashes_and_underscores() {
        for name in ["bork", "arcane-life", "orb_tui", "Leya", "2fast", "a"] {
            assert_eq!(validate(name), Ok(()), "{name}");
        }
    }

    #[test]
    fn rejects_names_git_tmux_or_a_folder_cant_take_and_suggests_one_that_works() {
        for (name, suggestion) in [
            (r#"my "quoted" proj"#, "my-quoted-proj"),
            ("my project", "my-project"),
            ("team/api", "team-api"),
            (r"team\api", "team-api"),
            ("-leading-dash", "leading-dash"),
            ("_leading", "leading"),
            ("a..b", "a-b"),
            ("next.js", "next-js"),
            ("host:8080", "host-8080"),
            ("blåbær", "bl-b-r"),
            ("repo.lock", "repo-lock"),
            ("what?*", "what"),
            ("", "project"),
            ("...", "project"),
        ] {
            let error = validate(name).unwrap_err();
            assert!(
                error.ends_with(&format!("for example '{suggestion}'.")),
                "{name}: {error}"
            );
            assert_eq!(validate(suggestion), Ok(()), "{suggestion}");
        }
    }

    #[test]
    fn a_project_the_registry_knows_keeps_its_name_also_after_a_move() {
        let home = tempfile::tempdir().unwrap();
        let old_place = tempfile::tempdir().unwrap();
        let new_place = tempfile::tempdir().unwrap();
        crate::global_config::with_test_config_home(home.path(), || {
            let unknown = validate_unregistered("my project", old_place.path());
            assert!(unknown.is_err());

            crate::global_config::register_project("my project", old_place.path()).unwrap();

            assert_eq!(
                validate_unregistered("my project", old_place.path()),
                Ok(())
            );
            assert_eq!(
                validate_unregistered("my project", new_place.path()),
                Ok(())
            );
            assert!(validate_unregistered("other project", new_place.path()).is_err());
        });
    }

    #[test]
    fn a_name_whose_registered_project_is_still_there_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(first.path().join(".bork")).unwrap();
        std::fs::write(
            first.path().join(".bork/config.toml"),
            "project_name = \"api\"\n",
        )
        .unwrap();
        crate::global_config::with_test_config_home(home.path(), || {
            crate::global_config::register_project("api", first.path()).unwrap();

            let error = validate_unregistered("api", second.path()).unwrap_err();
            assert!(error.contains("already registered"), "{error}");
            assert!(
                error.contains(&first.path().display().to_string()),
                "{error}"
            );
            assert_eq!(validate_unregistered("api", first.path()), Ok(()));

            // Its folder is gone, so the same name at a new path is a move.
            std::fs::remove_file(first.path().join(".bork/config.toml")).unwrap();
            assert_eq!(validate_unregistered("api", second.path()), Ok(()));
        });
    }

    #[test]
    fn the_error_says_which_characters_are_allowed() {
        let error = validate("my project").unwrap_err();
        assert!(
            error.contains("letters, digits, '-' and '_', starting with a letter or digit"),
            "{error}"
        );
    }
}
