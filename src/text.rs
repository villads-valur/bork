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

/// `text` on one line, without control characters, at most `max` characters.
pub fn one_line(text: &str, max: usize) -> Option<String> {
    let line = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>();
    (!line.is_empty()).then_some(line)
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

    #[test]
    fn one_line_cuts_long_text_and_drops_control_characters() {
        let long = one_line(&"word ".repeat(100), 200).unwrap();
        assert_eq!(long.chars().count(), 200);
        assert_eq!(one_line("a\x1b[31mb\tc", 50).as_deref(), Some("a[31mb c"));
        assert_eq!(one_line(" \n ", 50), None);
    }
}
