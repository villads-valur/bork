//! Minimal hand-rolled TOML reader and writer shared across config files.
//!
//! Reading is [`parse`] / [`parse_with_warnings`]. Writing is [`upsert`]
//! (set one key in place, keeping the rest of the file) with [`quote`] and
//! [`quote_list`] for the values.
//!
//! Supports a flat schema with section headers and dotted keys:
//! - `key = "value"` (string, optional quotes)
//! - `key = true` / `key = false` (or quoted equivalents)
//! - `key = 300` (integer; quoted form also accepted)
//! - `key = ["a", "b"]` (string array, optional quotes per element;
//!   double-quoted strings support `\"`, `\\`, `\n`, `\r`, and `\t` escapes)
//! - `[section]` / `[section.subsection]` headers — keys inside the section
//!   are flattened into dotted keys, e.g. `[agent.claude]` + `args = [...]`
//!   becomes `agent.claude.args`.
//! - `a.b.c = "x"` (dotted keys), equivalent to placing `c = "x"` under
//!   `[a.b]`.
//! - `# comment` (line or trailing inline)
//!
//! No inline-table syntax (`{ ... }`), no array-of-tables, no multiline
//! strings. We deliberately stay off the `toml` crate dependency.

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    String(String),
    Bool(bool),
    Int(i64),
    List(Vec<String>),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            Value::String(s) => match s.as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(n) => Some(*n),
            Value::String(s) => s.parse::<i64>().ok(),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        self.as_int().and_then(|n| u64::try_from(n).ok())
    }

    pub fn as_list(&self) -> Option<&[String]> {
        match self {
            Value::List(items) => Some(items),
            _ => None,
        }
    }
}

pub type Table = HashMap<String, Value>;

/// Parse a TOML-lite document. Unknown shapes are silently skipped so partial
/// configs do not fail; callers decide which keys they care about.
pub fn parse(contents: &str) -> Table {
    parse_with_warnings(contents).0
}

/// Like [`parse`], but also reports constructs we know users will reach for
/// that this reader deliberately does not support (currently: `"""` multiline
/// strings). Callers can surface these so a prompt doesn't silently mis-parse.
pub fn parse_with_warnings(contents: &str) -> (Table, Vec<String>) {
    let mut warnings = Vec::new();
    if contents.contains("\"\"\"") {
        warnings.push(
            "multiline strings (\"\"\") are not supported; use a single-line value with \\n escapes"
                .to_string(),
        );
    }

    let mut table = Table::new();
    let mut section: Vec<String> = Vec::new();

    for raw in contents.lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }

        if let Some(header) = parse_section_header(line) {
            section = header;
            continue;
        }

        let Some((key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }

        let full_key = join_key(&section, key);
        if full_key.is_empty() {
            continue;
        }
        let value = parse_value(raw_value.trim());
        table.insert(full_key, value);
    }

    (table, warnings)
}

/// Parse a `[a.b.c]` header. Returns the dotted segments, or `None` if the
/// line is not a well-formed header. Empty `[]` resets to the root section.
fn parse_section_header(line: &str) -> Option<Vec<String>> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let parts: Vec<String> = inner
        .split('.')
        .map(|p| p.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(parts)
}

/// Combine the current section path with a (possibly dotted) key. Both empty
/// section and empty key are tolerated; the result is the dotted path joined
/// with `.` and stripped of empty segments.
fn join_key(section: &[String], key: &str) -> String {
    let key_parts = key
        .split('.')
        .map(|p| p.trim().trim_matches('"').trim_matches('\''))
        .filter(|p| !p.is_empty());
    let mut out: Vec<String> = section.to_vec();
    for part in key_parts {
        out.push(part.to_string());
    }
    out.join(".")
}

/// Strip an inline `#` comment, but only when the `#` is not inside a quoted
/// string.
fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if ch == '\\' => escaped = true,
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '#' => return &line[..idx],
            None => {}
        }
    }
    line
}

/// Parse one value as it would appear after `key =`. A quoted value is
/// always a string, so text such as `"true"` or `"42"` stays text (the
/// `as_bool` and `as_int` accessors still read it).
pub fn parse_value(raw: &str) -> Value {
    if let Some(list) = parse_list(raw) {
        return Value::List(list);
    }
    let token = parse_token(raw);
    if unquoted(raw.trim()).is_some() {
        return Value::String(token);
    }
    if token == "true" {
        return Value::Bool(true);
    }
    if token == "false" {
        return Value::Bool(false);
    }
    if let Ok(n) = token.parse::<i64>() {
        return Value::Int(n);
    }
    Value::String(token)
}

fn parse_list(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?;
    let mut items = Vec::new();

    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if ch == '\\' => escaped = true,
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == ',' => {
                push_list_item(&mut items, &inner[start..idx]);
                start = idx + ch.len_utf8();
            }
            None => {}
        }
    }
    push_list_item(&mut items, &inner[start..]);

    Some(items)
}

fn push_list_item(items: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() {
        items.push(parse_token(trimmed));
    }
}

fn parse_token(value: &str) -> String {
    let trimmed = value.trim();
    match unquoted(trimmed) {
        Some((inner, '"')) => unescape_double_quoted(inner),
        Some((inner, _)) => inner.to_string(),
        None => trimmed.to_string(),
    }
}

/// The text between a matching pair of quotes, with the quote character.
fn unquoted(trimmed: &str) -> Option<(&str, char)> {
    ['"', '\''].into_iter().find_map(|quote| {
        let inner = trimmed.strip_prefix(quote)?.strip_suffix(quote)?;
        Some((inner, quote))
    })
}

fn unescape_double_quoted(value: &str) -> String {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Render `value` as a quoted TOML string that [`parse`] reads back unchanged.
/// Use it for every string written into a TOML file. The reader is line-based,
/// so newlines, carriage returns and tabs are escaped along with quotes and
/// backslashes.
pub fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Render strings as a one-line TOML array, each item through [`quote`].
pub fn quote_list<S: AsRef<str>>(items: &[S]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| quote(item.as_ref())).collect();
    format!("[{}]", quoted.join(", "))
}

/// Set `key = literal` in a TOML document and return the new text. This is
/// the one way to edit a TOML file in place: comments and every other line
/// are kept as they are. To edit a file on disk, use
/// `config::upsert_toml_file`, which wraps this.
///
/// `section` is `None` for a top-level key, or a header name such as
/// `"features"` for a key under `[features]`. An existing key in that scope
/// is replaced, a missing one is added at the end of the scope, and a missing
/// section is appended to the document. The same key in another section is
/// never touched. `literal` is written as given, so pass strings through
/// [`quote`].
pub fn upsert(contents: &str, section: Option<&str>, key: &str, literal: &str) -> String {
    let mut lines: Vec<String> = contents.lines().map(str::to_string).collect();

    let start = match section {
        None => 0,
        Some(name) => {
            let header = lines
                .iter()
                .position(|line| header_of(line).is_some_and(|parts| parts.join(".") == name));
            match header {
                Some(index) => index + 1,
                None => {
                    if lines.last().is_some_and(|line| !line.trim().is_empty()) {
                        lines.push(String::new());
                    }
                    lines.push(format!("[{name}]"));
                    lines.len()
                }
            }
        }
    };
    let end = lines[start..]
        .iter()
        .position(|line| header_of(line).is_some())
        .map_or(lines.len(), |offset| start + offset);

    let new_line = format!("{key} = {literal}");
    let existing = lines[start..end]
        .iter()
        .position(|line| line_key(line) == Some(key));
    match existing {
        Some(offset) => lines[start + offset] = new_line,
        None => lines.insert(end, new_line),
    }

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// The section a line opens, if it is a `[header]` line.
fn header_of(line: &str) -> Option<Vec<String>> {
    parse_section_header(strip_comment(line).trim())
}

/// The key of a `key = value` line without its quotes, as the reader names
/// it. Comments and blanks have none.
fn line_key(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let (key, _) = trimmed.split_once('=')?;
    Some(key.trim().trim_matches('"').trim_matches('\''))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_escapes_control_chars_for_roundtrip() {
        let literal = quote("line one\nline two\twith \"quotes\" and \\ and \r");
        assert_eq!(
            literal,
            r#""line one\nline two\twith \"quotes\" and \\ and \r""#
        );
        let table = parse(&format!("prompt = {literal}"));
        assert_eq!(
            table["prompt"].as_str(),
            Some("line one\nline two\twith \"quotes\" and \\ and \r")
        );
    }

    #[test]
    fn quoted_values_that_look_like_bools_or_numbers_stay_text() {
        for text in ["true", "false", "42", "-1"] {
            let table = parse(&format!("setup_script = {}", quote(text)));
            assert_eq!(table["setup_script"].as_str(), Some(text));
        }
        assert_eq!(parse("name = '2024'")["name"].as_str(), Some("2024"));
        assert_eq!(parse("debug = true")["debug"].as_str(), None);
    }

    #[test]
    fn quote_list_roundtrips_items_with_commas_and_quotes() {
        let items = ["--allowed-tools", "Read,Grep", "say \"hi\""];
        let literal = quote_list(&items);
        assert_eq!(literal, r#"["--allowed-tools", "Read,Grep", "say \"hi\""]"#);
        let table = parse(&format!("args = {literal}"));
        assert_eq!(table["args"].as_list(), Some(&items.map(String::from)[..]));
        assert_eq!(quote_list::<&str>(&[]), "[]");
    }

    #[test]
    fn upsert_replaces_existing_top_level_key() {
        let out = upsert(
            "project_name = \"bork\"\nauto_import_reviews = true\n",
            None,
            "auto_import_reviews",
            "false",
        );
        assert_eq!(
            out,
            "project_name = \"bork\"\nauto_import_reviews = false\n"
        );
    }

    #[test]
    fn upsert_replaces_a_quoted_key_the_reader_accepts() {
        let out = upsert(
            "\"default_mode\" = \"plan\"\n",
            None,
            "default_mode",
            "\"build\"",
        );
        assert_eq!(out, "default_mode = \"build\"\n");
    }

    #[test]
    fn upsert_inserts_before_first_section() {
        let out = upsert(
            "project_name = \"bork\"\n\n[agent.claude]\nargs = [\"--foo\"]\n",
            None,
            "auto_import_reviews",
            "false",
        );
        assert_eq!(
            out,
            "project_name = \"bork\"\n\nauto_import_reviews = false\n[agent.claude]\nargs = [\"--foo\"]\n"
        );
    }

    #[test]
    fn upsert_appends_when_key_absent_and_no_section() {
        let out = upsert("project_name = \"bork\"", None, "debug", "true");
        assert_eq!(out, "project_name = \"bork\"\ndebug = true\n");
        assert_eq!(upsert("", None, "debug", "true"), "debug = true\n");
    }

    #[test]
    fn upsert_does_not_touch_same_key_inside_section() {
        let out = upsert(
            "project_name = \"bork\"\n[agent.claude]\ndebug = false\n",
            None,
            "debug",
            "true",
        );
        assert_eq!(
            out,
            "project_name = \"bork\"\ndebug = true\n[agent.claude]\ndebug = false\n"
        );
    }

    #[test]
    fn upsert_preserves_comments() {
        let out = upsert(
            "# top comment\nproject_name = \"bork\"\n# debug = true\n",
            None,
            "debug",
            "false",
        );
        assert_eq!(
            out,
            "# top comment\nproject_name = \"bork\"\n# debug = true\ndebug = false\n"
        );
    }

    #[test]
    fn upsert_replaces_key_inside_its_section_only() {
        let out = upsert(
            "codex_hooks = \"top\"\n[features]\nother = 1\ncodex_hooks = false\n[tools]\ncodex_hooks = false\n",
            Some("features"),
            "codex_hooks",
            "true",
        );
        assert_eq!(
            out,
            "codex_hooks = \"top\"\n[features]\nother = 1\ncodex_hooks = true\n[tools]\ncodex_hooks = false\n"
        );
    }

    #[test]
    fn upsert_adds_key_at_the_end_of_an_existing_section() {
        let out = upsert(
            "model = \"x\"\n[features] # flags\nother = 1\n[tools]\nweb = true\n",
            Some("features"),
            "codex_hooks",
            "true",
        );
        assert_eq!(
            out,
            "model = \"x\"\n[features] # flags\nother = 1\ncodex_hooks = true\n[tools]\nweb = true\n"
        );
    }

    #[test]
    fn upsert_appends_a_missing_section() {
        assert_eq!(
            upsert("model = \"x\"\n", Some("features"), "codex_hooks", "true"),
            "model = \"x\"\n\n[features]\ncodex_hooks = true\n"
        );
        assert_eq!(
            upsert("", Some("features"), "codex_hooks", "true"),
            "[features]\ncodex_hooks = true\n"
        );
    }

    #[test]
    fn upsert_matches_the_whole_key_not_a_prefix() {
        let out = upsert(
            "[features]\ncodex_hooks_v2 = false\n",
            Some("features"),
            "codex_hooks",
            "true",
        );
        assert_eq!(
            out,
            "[features]\ncodex_hooks_v2 = false\ncodex_hooks = true\n"
        );
    }

    #[test]
    fn parses_string_scalars() {
        let t = parse(r#"name = "bork""#);
        assert_eq!(t["name"].as_str(), Some("bork"));
    }

    #[test]
    fn parses_unquoted_strings() {
        let t = parse("name = bork");
        assert_eq!(t["name"].as_str(), Some("bork"));
    }

    #[test]
    fn parses_bools() {
        let t = parse("debug = true\nverbose = false");
        assert_eq!(t["debug"].as_bool(), Some(true));
        assert_eq!(t["verbose"].as_bool(), Some(false));
    }

    #[test]
    fn parses_quoted_bools() {
        let t = parse(r#"debug = "true""#);
        assert_eq!(t["debug"].as_bool(), Some(true));
    }

    #[test]
    fn parses_ints() {
        let t = parse("ttl = 300");
        assert_eq!(t["ttl"].as_int(), Some(300));
        assert_eq!(t["ttl"].as_u64(), Some(300));
    }

    #[test]
    fn parses_quoted_ints() {
        let t = parse(r#"ttl = "600""#);
        assert_eq!(t["ttl"].as_u64(), Some(600));
    }

    #[test]
    fn parses_arrays() {
        let t = parse(r#"agents = ["claude", "opencode"]"#);
        assert_eq!(
            t["agents"].as_list(),
            Some(&["claude".to_string(), "opencode".to_string()][..])
        );
    }

    #[test]
    fn parses_arrays_with_unquoted_items() {
        let t = parse("agents = [claude, opencode]");
        assert_eq!(
            t["agents"].as_list(),
            Some(&["claude".to_string(), "opencode".to_string()][..])
        );
    }

    #[test]
    fn parses_arrays_with_quoted_commas() {
        let t = parse(r#"args = ["--allowed-tools", "Read,Grep"]"#);
        assert_eq!(
            t["args"].as_list(),
            Some(&["--allowed-tools".to_string(), "Read,Grep".to_string()][..])
        );
    }

    #[test]
    fn parses_arrays_with_escaped_quotes() {
        let t = parse(r#"args = ["--flag=\"value\""]"#);
        assert_eq!(
            t["args"].as_list(),
            Some(&["--flag=\"value\"".to_string()][..])
        );
    }

    #[test]
    fn parses_arrays_with_hash_inside_single_quotes() {
        let t = parse("args = ['--flag=#value'] # trailing");
        assert_eq!(
            t["args"].as_list(),
            Some(&["--flag=#value".to_string()][..])
        );
    }

    #[test]
    fn empty_array() {
        let t = parse("agents = []");
        assert_eq!(t["agents"].as_list(), Some(&[][..]));
    }

    #[test]
    fn ignores_comments_and_blank_lines() {
        let t = parse(
            r#"
# top comment
name = "bork"   # trailing

debug = true
"#,
        );
        assert_eq!(t["name"].as_str(), Some("bork"));
        assert_eq!(t["debug"].as_bool(), Some(true));
    }

    #[test]
    fn hash_inside_quotes_is_not_a_comment() {
        let t = parse(r#"prompt = "hello # world""#);
        assert_eq!(t["prompt"].as_str(), Some("hello # world"));
    }

    #[test]
    fn hash_inside_single_quotes_is_not_a_comment() {
        let t = parse("prompt = 'hello # world'");
        assert_eq!(t["prompt"].as_str(), Some("hello # world"));
    }

    #[test]
    fn skips_lines_without_equals() {
        let t = parse("not a key value pair\nname = ok");
        assert_eq!(t.len(), 1);
        assert_eq!(t["name"].as_str(), Some("ok"));
    }

    #[test]
    fn last_value_wins_on_duplicate_keys() {
        let t = parse("name = first\nname = second");
        assert_eq!(t["name"].as_str(), Some("second"));
    }

    #[test]
    fn invalid_int_falls_back_to_string() {
        let t = parse("ttl = notanumber");
        assert_eq!(t["ttl"].as_int(), None);
        assert_eq!(t["ttl"].as_str(), Some("notanumber"));
    }

    #[test]
    fn section_header_flattens_keys() {
        let t = parse(
            r#"
[agent.claude]
args = ["--dangerously-skip-permissions"]
"#,
        );
        assert_eq!(
            t["agent.claude.args"].as_list(),
            Some(&["--dangerously-skip-permissions".to_string()][..])
        );
    }

    #[test]
    fn nested_section_headers() {
        let t = parse(
            r#"
[agent.claude.mode.build]
args = ["--foo"]
"#,
        );
        assert_eq!(
            t["agent.claude.mode.build.args"].as_list(),
            Some(&["--foo".to_string()][..])
        );
    }

    #[test]
    fn dotted_keys_flatten_like_sections() {
        let t = parse(r#"agent.claude.args = ["--foo"]"#);
        assert_eq!(
            t["agent.claude.args"].as_list(),
            Some(&["--foo".to_string()][..])
        );
    }

    #[test]
    fn dotted_key_inside_section_combines_paths() {
        let t = parse(
            r#"
[agent.claude]
mode.build.args = ["--foo"]
"#,
        );
        assert_eq!(
            t["agent.claude.mode.build.args"].as_list(),
            Some(&["--foo".to_string()][..])
        );
    }

    #[test]
    fn empty_section_header_resets_to_root() {
        let t = parse(
            r#"
[agent.claude]
args = ["--foo"]
[]
top = "level"
"#,
        );
        assert_eq!(
            t["agent.claude.args"].as_list(),
            Some(&["--foo".to_string()][..])
        );
        assert_eq!(t["top"].as_str(), Some("level"));
    }

    #[test]
    fn multiple_sections_in_one_file() {
        let t = parse(
            r#"
project_name = "bork"

[agent.claude]
args = ["--foo"]

[agent.codex.mode.yolo]
args = ["--bar"]
"#,
        );
        assert_eq!(t["project_name"].as_str(), Some("bork"));
        assert_eq!(
            t["agent.claude.args"].as_list(),
            Some(&["--foo".to_string()][..])
        );
        assert_eq!(
            t["agent.codex.mode.yolo.args"].as_list(),
            Some(&["--bar".to_string()][..])
        );
    }
}
