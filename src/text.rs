//! Wording helpers for messages shown to the user (status bar, CLI output).

/// A count with its noun: "1 session", "3 sessions". Use it instead of
/// spelling the plural inline. Only adds an "s", so it doesn't fit nouns
/// with another plural.
pub fn count_of(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_of_adds_an_s_unless_there_is_exactly_one() {
        assert_eq!(count_of(0, "stale PR"), "0 stale PRs");
        assert_eq!(count_of(1, "stale PR"), "1 stale PR");
        assert_eq!(count_of(2, "stale PR"), "2 stale PRs");
    }
}
