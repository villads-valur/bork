//! Which names a new project may take.
//!
//! A project name becomes part of issue ids (`{name}-{n}`), git branches
//! (`{name}-{n}/{slug}`), tmux session names and worktree folders, so it has
//! to be valid in all of them. Projects that are already registered are
//! never checked: a name that predates this rule keeps working as it did.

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
         git branches, tmux sessions and folder names. Use {ALLOWED}, for example '{}'.",
        suggest(name)
    ))
}

/// [`validate`] for a project that exists on disk and is about to be
/// registered. One the registry already has, by path or by name (it was
/// moved), passes whatever it is called.
pub fn validate_unregistered(name: &str, project_root: &Path) -> Result<(), String> {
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
    fn the_error_says_which_characters_are_allowed() {
        let error = validate("my project").unwrap_err();
        assert!(
            error.contains("letters, digits, '-' and '_', starting with a letter or digit"),
            "{error}"
        );
    }
}
