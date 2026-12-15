//! A tiny HTTPS client built on `curl --config -`, for the services bork
//! talks to without a CLI of their own (Cursor's API, Linear's GraphQL API).
//!
//! Everything about a request (URL, method, headers, credentials, body) goes
//! to curl as a config file on stdin, so `ps` only ever shows the fixed
//! [`CURL_ARGS`]. Build a [`CurlConfig`] and pass it to [`send`]. No HTTP
//! crate: this is the one way bork makes an HTTP request.

use std::fmt;
use std::io::{self, Write};
use std::process::{Command, Stdio};

/// The whole curl argv. Nothing per-request, and so never a credential.
///
/// `--disable` has to come first: it stops curl reading `~/.curlrc`, which
/// could otherwise turn on `--verbose` or `--trace` and write the
/// `Authorization` header to stderr or a file.
///
/// No `--fail`: an error status still comes back with its body, which is
/// where APIs put the reason.
pub(crate) const CURL_ARGS: &[&str] = &[
    "--disable",
    "--silent",
    "--show-error",
    "--proto",
    "=https",
    "--connect-timeout",
    "10",
    "--write-out",
    "\\n%{http_code}",
    "--config",
    "-",
];

/// One request as a curl config. It can hold a credential, so only its bytes
/// go anywhere, and only to curl's stdin; `Debug` hides the contents.
pub struct CurlConfig(String);

impl CurlConfig {
    /// A `method` request to `url` that gives up after `max_time_secs`.
    ///
    /// The time limit isn't optional: one poll worker serves a service for
    /// the whole session, so a request that never returns stops every later
    /// poll with the thread still alive and nothing on screen to say so.
    pub fn new(method: &str, url: &str, max_time_secs: u32) -> Self {
        let mut config = Self(String::new());
        config.push("url", url);
        config.push("request", method);
        config.push("max-time", &max_time_secs.to_string());
        config
    }

    /// Send HTTP Basic auth with `user` and an empty password.
    pub fn basic_user(mut self, user: &str) -> Self {
        self.push("user", &format!("{user}:"));
        self
    }

    /// Add a header, written out as `Name: value`.
    pub fn header(mut self, header: &str) -> Self {
        self.push("header", header);
        self
    }

    /// Send `body` as JSON.
    ///
    /// `data-raw` rather than `data` or `data-binary`: a body starting with
    /// `@` would make those read a local file and upload it.
    pub fn json_body(mut self, body: &str) -> Self {
        self.push("header", "Content-Type: application/json");
        self.push("data-raw", body);
        self
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    fn push(&mut self, name: &str, value: &str) {
        self.0.push_str(name);
        self.0.push_str(" = \"");
        self.0.push_str(&escape_config_value(value));
        self.0.push_str("\"\n");
    }
}

impl fmt::Debug for CurlConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CurlConfig(***)")
    }
}

/// Escape for a double-quoted curl config value. curl understands `\\`, `\"`,
/// `\n`, `\r`, `\t` and `\v` there; a raw newline would end the value early.
fn escape_config_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0b}' => out.push_str("\\v"),
            other => out.push(other),
        }
    }
    out
}

/// What one curl run produced. `stdout` is the body followed by `\n` and the
/// HTTP status, from `--write-out`.
struct CurlOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// An HTTP response, whatever its status.
#[derive(Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: String,
}

/// Why a curl run gave no HTTP response.
#[derive(Debug, PartialEq, Eq)]
pub enum CurlError {
    /// curl couldn't be run (not installed). Holds the reason.
    Spawn(String),
    /// curl exited non-zero (no network, TLS failure, timeout). Holds its
    /// trimmed stderr.
    Failed(String),
    /// curl exited 0 without the status line `--write-out` adds.
    NoStatus,
}

impl fmt::Display for CurlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CurlError::Spawn(reason) => write!(f, "failed to run curl: {reason}"),
            CurlError::Failed(stderr) => f.write_str(stderr),
            CurlError::NoStatus => f.write_str("curl printed no HTTP status"),
        }
    }
}

impl CurlOutput {
    /// Split the body from the status. An error status (4xx, 5xx) is still a
    /// response: the caller decides what it means.
    fn into_response(self) -> Result<Response, CurlError> {
        if !self.success {
            let stderr = String::from_utf8_lossy(&self.stderr);
            return Err(CurlError::Failed(stderr.trim().to_string()));
        }
        let stdout = String::from_utf8_lossy(&self.stdout);
        let (body, status) = stdout.rsplit_once('\n').ok_or(CurlError::NoStatus)?;
        let status = status.trim().parse().map_err(|_| CurlError::NoStatus)?;
        Ok(Response {
            status,
            body: body.to_string(),
        })
    }
}

/// Send the request in `config` with the system `curl` and return the
/// response, whatever its HTTP status.
pub fn send(config: &CurlConfig) -> Result<Response, CurlError> {
    send_with("curl", config)
}

fn send_with(program: &str, config: &CurlConfig) -> Result<Response, CurlError> {
    run_program(program, config)
        .map_err(|error| CurlError::Spawn(error.to_string()))?
        .into_response()
}

/// Spawn `program` with the fixed argv and write the config to its stdin.
fn run_program(program: &str, config: &CurlConfig) -> io::Result<CurlOutput> {
    // Not through `run`: the config is written to the child's stdin.
    let mut child = curl_command(program).spawn()?;

    // Dropping stdin after the write closes it, which is how curl knows the
    // config has ended. Wait for the child even if the write failed, so it
    // isn't left as a zombie.
    let written = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(config.as_bytes()),
        None => Err(io::Error::other("curl stdin unavailable")),
    };
    let output = child.wait_with_output()?;
    written?;

    Ok(CurlOutput {
        success: output.status.success(),
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

/// `SSLKEYLOGFILE` makes some curl builds write TLS session secrets to a file,
/// and with those anyone holding a packet capture can read the
/// `Authorization` header. `--disable` doesn't cover environment variables.
fn curl_command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .args(CURL_ARGS)
        .env_remove("SSLKEYLOGFILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Standard base64 with padding. Used to recognise a key in a Basic auth
/// header so it can be redacted, and in Rex status reports, so no crate is
/// pulled in for it.
pub(crate) fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Parse a curl config the way curl does: `name = "value"` lines with
    /// backslash escapes inside the quotes.
    pub fn parse_config(config: &str) -> Vec<(String, String)> {
        config
            .lines()
            .map(|line| {
                let (name, quoted) = line.split_once(" = ").expect("name = value");
                let inner = quoted
                    .strip_prefix('"')
                    .and_then(|rest| rest.strip_suffix('"'))
                    .expect("quoted value");
                let mut value = String::new();
                let mut chars = inner.chars();
                while let Some(c) = chars.next() {
                    if c != '\\' {
                        assert_ne!(c, '"', "unescaped quote in {line}");
                        value.push(c);
                        continue;
                    }
                    match chars.next().expect("dangling backslash") {
                        'n' => value.push('\n'),
                        'r' => value.push('\r'),
                        't' => value.push('\t'),
                        'v' => value.push('\u{0b}'),
                        other => value.push(other),
                    }
                }
                (name.to_string(), value)
            })
            .collect()
    }

    pub fn config_text(config: &CurlConfig) -> String {
        String::from_utf8(config.as_bytes().to_vec()).unwrap()
    }

    fn output(success: bool, stdout: &str, stderr: &str) -> CurlOutput {
        CurlOutput {
            success,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_request_is_one_option_per_line_in_order() {
        let config = CurlConfig::new("POST", "https://example.com/x", 30)
            .basic_user("key")
            .header("Accept: application/json")
            .json_body("{}");

        assert_eq!(
            parse_config(&config_text(&config)),
            [
                ("url", "https://example.com/x"),
                ("request", "POST"),
                ("max-time", "30"),
                ("user", "key:"),
                ("header", "Accept: application/json"),
                ("header", "Content-Type: application/json"),
                ("data-raw", "{}"),
            ]
            .map(|(name, value)| (name.to_string(), value.to_string()))
        );
    }

    #[test]
    fn config_round_trips_awkward_bodies() {
        let bodies = [
            r#"{"prompt":{"text":"say \"hi\""}}"#.to_string(),
            "back\\slash \\n literal and C:\\path\\".to_string(),
            "line one\nline two\r\n\ttabbed\u{0b}".to_string(),
            "æøå 日本語 emoji 🚀 and \u{2028}".to_string(),
            "@/etc/passwd".to_string(),
            "\"".repeat(5),
        ];
        for body in bodies {
            let config = CurlConfig::new("POST", "https://example.com/x", 20).json_body(&body);
            let text = config_text(&config);
            // One option per line: an unescaped newline would split the body.
            assert_eq!(text.lines().count(), 5, "{text}");
            assert!(
                parse_config(&text).contains(&("data-raw".into(), body.clone())),
                "{text}"
            );
        }
    }

    #[test]
    fn debug_hides_the_config() {
        let config = CurlConfig::new("GET", "https://example.com", 20).basic_user("s3cret");
        assert_eq!(format!("{config:?}"), "CurlConfig(***)");
    }

    #[test]
    fn argv_is_fixed_and_reads_the_config_from_stdin() {
        assert_eq!(CURL_ARGS.first(), Some(&"--disable"));
        assert!(CURL_ARGS.ends_with(&["--config", "-"]));
        assert!(CURL_ARGS
            .windows(2)
            .any(|pair| pair == ["--proto", "=https"]));
        assert!(!CURL_ARGS.contains(&"--fail"));
    }

    #[test]
    fn curl_never_inherits_a_tls_key_log_file() {
        let command = curl_command("curl");
        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_os_string())
            .collect();
        assert_eq!(removed, ["SSLKEYLOGFILE"]);
    }

    #[test]
    fn the_status_is_split_from_the_body() {
        assert_eq!(
            output(true, "{\"a\":1}\n200", "").into_response(),
            Ok(Response {
                status: 200,
                body: "{\"a\":1}".into()
            })
        );
        // Only the last line is the status; the body keeps its own newlines.
        assert_eq!(
            output(true, "line one\nline two\n\n404", "").into_response(),
            Ok(Response {
                status: 404,
                body: "line one\nline two\n".into()
            })
        );
    }

    #[test]
    fn a_curl_failure_carries_its_stderr() {
        assert_eq!(
            output(false, "", "curl: (6) Could not resolve host: x\n").into_response(),
            Err(CurlError::Failed(
                "curl: (6) Could not resolve host: x".into()
            ))
        );
    }

    #[test]
    fn output_without_a_status_line_is_an_error() {
        for stdout in ["garbage", "body\nnot-a-status", ""] {
            assert_eq!(
                output(true, stdout, "").into_response(),
                Err(CurlError::NoStatus),
                "{stdout:?}"
            );
        }
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(b"key:"), "a2V5Og==");
    }

    /// Run the real spawn path against a stand-in `curl` script that records
    /// its argv, environment and stdin. The config must arrive on stdin and
    /// nowhere else a process listing or the environment could show it.
    #[test]
    fn real_spawn_keeps_the_config_out_of_argv_and_env() {
        use std::os::unix::fs::PermissionsExt;
        const SECRET: &str = "key_SENTINEL_5e81d0";

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("curl");
        let out = dir.path();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}/argv'\nenv > '{0}/env'\ncat > '{0}/stdin'\nprintf '{{\"ok\":true}}\\n200'\n",
                out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = CurlConfig::new("GET", "https://example.com/v1/me", 20).basic_user(SECRET);
        let response = send_with(&script.to_string_lossy(), &config).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, "{\"ok\":true}");

        let argv = std::fs::read_to_string(out.join("argv")).unwrap();
        let env = std::fs::read_to_string(out.join("env")).unwrap();
        let stdin = std::fs::read_to_string(out.join("stdin")).unwrap();

        assert_eq!(argv.lines().collect::<Vec<_>>(), CURL_ARGS);
        assert!(!argv.contains(SECRET), "key in argv: {argv}");
        assert!(!env.contains(SECRET), "key in env");
        assert!(stdin.contains(&format!("user = \"{SECRET}:\"")), "{stdin}");
    }

    #[test]
    fn a_missing_curl_is_a_spawn_error() {
        let config = CurlConfig::new("GET", "https://example.com", 20);
        let error = send_with("bork-no-such-curl", &config).unwrap_err();
        assert!(matches!(error, CurlError::Spawn(_)), "{error:?}");
        assert!(error.to_string().starts_with("failed to run curl: "));
    }
}
