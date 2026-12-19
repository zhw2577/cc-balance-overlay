//! Antigravity quota via the local `agy` CLI.
//!
//! `agy --print /usage --output-format json` prints one JSON document that
//! describes the quota groups of the logged-in account. We only read the
//! `Gemini` group and map its buckets onto the report's windows:
//!
//! * `window == "weekly"` → `weekly`
//! * anything else (e.g. `five_hour`) → `five_hour`
//!
//! No Google endpoint is contacted and no keyring/credential store is
//! touched; the CLI does the authentication itself, exactly like CC Switch.

use std::fmt;
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

/// Executable resolved through `PATH`.
pub const AGY_EXE: &str = "agy";
/// Arguments of the one-shot usage command.
pub const AGY_USAGE_ARGS: &[&str] = &["--print", "/usage", "--output-format", "json"];
/// How often the child process is polled for completion.
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Upper bound on the length of any child-process text echoed in errors.
const ERROR_EXCERPT_CHARS: usize = 160;

/// Remaining quota of one window.
#[derive(Debug, Clone, PartialEq)]
pub struct AgWindow {
    /// `remaining_fraction × 100`, clamped to 0..=100.
    pub remaining_percent: f64,
    /// `reset_time` exactly as reported (RFC 3339).
    pub reset_at: String,
}

/// Quota of the Gemini group. A missing window is `None`, never `0`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AgUsage {
    pub five_hour: Option<AgWindow>,
    pub weekly: Option<AgWindow>,
}

/// Why an Antigravity query failed. `Display` output is safe to put into
/// the JSON report: it never contains credentials, and e-mail addresses
/// from the CLI's output are redacted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgyError {
    /// `agy` is not installed / not on `PATH`.
    NotFound,
    /// The CLI did not finish within the timeout and was killed.
    Timeout(Duration),
    /// The CLI could not be started or exited with a non-zero status.
    Failed(String),
    /// Top-level `status` is not `"SUCCESS"`.
    Status(String),
    /// The output could not be parsed or lacks the Gemini group.
    Parse(String),
}

impl fmt::Display for AgyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AgyError::NotFound => write!(f, "agy CLI not found"),
            AgyError::Timeout(limit) => {
                write!(f, "agy --print /usage timed out after {}s", limit.as_secs())
            }
            AgyError::Failed(detail) => write!(f, "agy --print /usage failed: {detail}"),
            AgyError::Status(status) => write!(f, "agy reported status {status}"),
            AgyError::Parse(detail) => write!(f, "could not parse agy usage output: {detail}"),
        }
    }
}

impl std::error::Error for AgyError {}

/// Run `agy --print /usage --output-format json` and parse its output.
pub fn query_usage(timeout: Duration) -> Result<AgUsage, AgyError> {
    let stdout = run_agy(timeout)?;
    parse_usage_output(&stdout)
}

/// Run the CLI and return its raw stdout. Stderr is only used for error
/// messages (redacted and truncated).
pub fn run_agy(timeout: Duration) -> Result<String, AgyError> {
    run_agy_with(AGY_EXE, AGY_USAGE_ARGS, timeout)
}

/// [`run_agy`] against an explicit program and argument list, so tests can
/// exercise the process plumbing (missing binary, timeout, stdout capture)
/// without depending on a real `agy` login.
pub fn run_agy_with(program: &str, args: &[&str], timeout: Duration) -> Result<String, AgyError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Do not pop up a console window when the caller has none (e.g. an
    // agent runtime spawning us hidden).
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(AgyError::NotFound),
        Err(err) => return Err(AgyError::Failed(format!("could not start agy: {err}"))),
    };
    let stdout = child
        .stdout
        .take()
        .expect("stdout is piped");
    let stderr = child
        .stderr
        .take()
        .expect("stderr is piped");
    // Drain both pipes concurrently so a chatty child never deadlocks on a
    // full pipe buffer while we wait.
    let stdout_reader = thread::spawn(move || read_to_string(stdout));
    let stderr_reader = thread::spawn(move || read_to_string(stderr));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_reader.join();
                    let _ = stderr_reader.join();
                    return Err(AgyError::Timeout(timeout));
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(AgyError::Failed(format!("could not wait for agy: {err}")));
            }
        }
    };
    let stdout_text = stdout_reader.join().unwrap_or_default();
    let stderr_text = stderr_reader.join().unwrap_or_default();

    if !status.success() {
        let excerpt = excerpt(&stderr_text).or_else(|| excerpt(&stdout_text));
        return Err(AgyError::Failed(match excerpt {
            Some(text) => format!("{status}: {text}"),
            None => status.to_string(),
        }));
    }
    Ok(stdout_text)
}

/// Parse the JSON document printed by `agy --print /usage --output-format json`.
pub fn parse_usage_output(stdout: &str) -> Result<AgUsage, AgyError> {
    let value: Value = serde_json::from_str(stdout)
        .map_err(|err| AgyError::Parse(format!("invalid JSON ({err})")))?;
    parse_usage_value(&value)
}

/// Parse an already-decoded usage document.
pub fn parse_usage_value(value: &Value) -> Result<AgUsage, AgyError> {
    let status = value.get("status").and_then(Value::as_str).unwrap_or("");
    if status != "SUCCESS" {
        let detail = ["error", "message", "response"]
            .iter()
            .filter_map(|key| value.get(*key).and_then(Value::as_str))
            .find(|text| !text.trim().is_empty())
            .map(|text| redact_emails(&excerpt(text).unwrap_or_default()));
        return Err(AgyError::Status(match detail {
            Some(detail) if !detail.is_empty() => format!("{status:?}: {detail}"),
            _ => format!("{status:?}"),
        }));
    }

    let groups = value
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .ok_or_else(|| AgyError::Parse("missing command.data.groups".to_string()))?;
    let group = groups
        .iter()
        .find(|group| {
            group
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.to_ascii_lowercase().contains("gemini"))
        })
        .ok_or_else(|| {
            AgyError::Parse("no Gemini group in agy usage output".to_string())
        })?;
    let buckets = group
        .get("buckets")
        .and_then(Value::as_array)
        .filter(|buckets| !buckets.is_empty())
        .ok_or_else(|| AgyError::Parse("Gemini group has no buckets".to_string()))?;

    let mut usage = AgUsage::default();
    for bucket in buckets {
        let Some(fraction) = bucket.get("remaining_fraction").and_then(number_loose) else {
            continue;
        };
        let Some(reset_time) = bucket.get("reset_time").and_then(Value::as_str) else {
            continue;
        };
        let window = AgWindow {
            remaining_percent: (fraction * 100.0).clamp(0.0, 100.0),
            reset_at: reset_time.to_string(),
        };
        let is_weekly = bucket.get("window").and_then(Value::as_str) == Some("weekly");
        let slot = if is_weekly {
            &mut usage.weekly
        } else {
            &mut usage.five_hour
        };
        if slot.is_none() {
            *slot = Some(window);
        }
    }
    if usage.weekly.is_none() && usage.five_hour.is_none() {
        return Err(AgyError::Parse(
            "Gemini group buckets lack remaining_fraction/reset_time".to_string(),
        ));
    }
    Ok(usage)
}

fn number_loose(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

fn read_to_string<R: Read>(mut reader: R) -> String {
    let mut buffer = Vec::new();
    if reader.read_to_end(&mut buffer).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

/// First non-empty line of `text`, trimmed to [`ERROR_EXCERPT_CHARS`].
fn excerpt(text: &str) -> Option<String> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut excerpt: String = line.chars().take(ERROR_EXCERPT_CHARS).collect();
    if line.chars().count() > ERROR_EXCERPT_CHARS {
        excerpt.push('…');
    }
    Some(redact_emails(&excerpt))
}

/// Replace anything that looks like an e-mail address with a placeholder.
fn redact_emails(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '@' {
            // The local part is what we wrote since the last whitespace; the
            // domain is what follows up to the first non-domain character
            // (which stays unconsumed).
            let local_start = out
                .rfind(|c: char| c.is_whitespace())
                .map(|idx| idx + ch.len_utf8())
                .unwrap_or(0);
            let local = &out[local_start..];
            let mut local_chars = local.chars();
            let local_ok = local_chars.next().is_some_and(|c| c.is_alphanumeric())
                && local
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '.' || c == '_' || c == '-' || c == '+');
            let mut domain = String::new();
            while let Some(next) = chars.peek() {
                if next.is_alphanumeric() || *next == '.' || *next == '-' {
                    domain.push(*next);
                    chars.next();
                } else {
                    break;
                }
            }
            if local_ok && domain.contains('.') {
                out.truncate(local_start);
                out.push_str("<email>");
                continue;
            }
            // Not an address: keep what we consumed.
            out.push('@');
            out.push_str(&domain);
            continue;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic `agy --print /usage --output-format json` output that only
    /// reports the weekly bucket.
    const WEEKLY_ONLY: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t100%\t2026-01-26T05:52:53Z\n","duration_seconds":8,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"command":{"name":"usage","data":{"description":"Within each group, models share a weekly limit.","groups":[{"name":"Gemini Models","description":"Models within this group: Gemini Helium, Gemini Hydrogen","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1,"reset_time":"2026-01-26T05:52:53Z"}]}]}}}"#;

    /// Two buckets (5-hour and weekly) plus a non-Gemini group that must be ignored.
    const DUAL_BUCKET: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"ok","duration_seconds":5,"num_turns":0,"usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Claude Models","buckets":[{"id":"claude-weekly","window":"weekly","remaining_fraction":0.1,"reset_time":"2026-01-20T00:00:00Z"}]},{"name":"Gemini Models","buckets":[{"id":"gemini-5h","name":"5-Hour Limit Remaining","window":"five_hour","remaining_fraction":0.734,"reset_time":"2026-01-19T08:00:00Z"},{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.871,"reset_time":"2026-01-26T05:52:53Z"}]}]}}}"#;

    const STATUS_FAILURE: &str = r#"{"conversation_id":"","status":"ERROR","response":"not logged in for someone@example.test, run agy login","duration_seconds":1,"num_turns":0,"command":{"name":"usage","data":null}}"#;

    const NO_GEMINI_GROUP: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"ok","duration_seconds":1,"num_turns":0,"command":{"name":"usage","data":{"groups":[{"name":"Claude Models","buckets":[{"id":"claude-weekly","window":"weekly","remaining_fraction":0.5,"reset_time":"2026-01-26T00:00:00Z"}]}]}}}"#;

    #[test]
    fn parses_weekly_only_output_with_null_five_hour() {
        let usage = parse_usage_output(WEEKLY_ONLY).unwrap();
        assert_eq!(usage.five_hour, None);
        let weekly = usage.weekly.expect("weekly bucket");
        assert_eq!(weekly.remaining_percent, 100.0);
        assert_eq!(weekly.reset_at, "2026-01-26T05:52:53Z");
    }

    #[test]
    fn parses_dual_bucket_output_and_ignores_other_groups() {
        let usage = parse_usage_output(DUAL_BUCKET).unwrap();
        let five_hour = usage.five_hour.expect("five-hour bucket");
        assert_eq!(five_hour.remaining_percent, 73.4);
        assert_eq!(five_hour.reset_at, "2026-01-19T08:00:00Z");
        let weekly = usage.weekly.expect("weekly bucket");
        assert_eq!(weekly.remaining_percent, 87.1);
        assert_eq!(weekly.reset_at, "2026-01-26T05:52:53Z");
    }

    #[test]
    fn non_success_status_is_an_error_with_redacted_detail() {
        let err = parse_usage_output(STATUS_FAILURE).unwrap_err();
        assert_eq!(
            err,
            AgyError::Status("\"ERROR\": not logged in for <email>, run agy login".to_string())
        );
        assert_eq!(
            err.to_string(),
            "agy reported status \"ERROR\": not logged in for <email>, run agy login"
        );
    }

    #[test]
    fn missing_gemini_group_is_an_error() {
        let err = parse_usage_output(NO_GEMINI_GROUP).unwrap_err();
        assert_eq!(
            err,
            AgyError::Parse("no Gemini group in agy usage output".to_string())
        );
    }

    #[test]
    fn clamps_percentages_and_accepts_string_numbers() {
        let value: Value = serde_json::from_str(
            r#"{"status":"SUCCESS","command":{"data":{"groups":[{"name":"gemini pro","buckets":[
                {"window":"five_hour","remaining_fraction":"1.25","reset_time":"2026-01-19T08:00:00Z"},
                {"window":"weekly","remaining_fraction":-0.2,"reset_time":"2026-01-26T05:52:53Z"},
                {"window":"weekly","remaining_fraction":0.5,"reset_time":"2026-01-26T05:52:53Z"},
                {"window":"weekly","remaining_fraction":0.5}
            ]}]}}}"#,
        )
        .unwrap();
        let usage = parse_usage_value(&value).unwrap();
        assert_eq!(usage.five_hour.as_ref().unwrap().remaining_percent, 100.0);
        // First weekly bucket wins and is clamped to 0; the bucket without
        // reset_time is skipped.
        assert_eq!(usage.weekly.as_ref().unwrap().remaining_percent, 0.0);
    }

    #[test]
    fn malformed_outputs_are_rejected() {
        assert!(matches!(
            parse_usage_output("not json"),
            Err(AgyError::Parse(_))
        ));
        assert!(matches!(
            parse_usage_output("{}"),
            Err(AgyError::Status(_))
        ));
        let no_groups = r#"{"status":"SUCCESS","command":{"name":"usage","data":{}}}"#;
        assert!(matches!(
            parse_usage_output(no_groups),
            Err(AgyError::Parse(ref m)) if m == "missing command.data.groups"
        ));
        let no_buckets = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[]}]}}}"#;
        assert!(matches!(
            parse_usage_output(no_buckets),
            Err(AgyError::Parse(ref m)) if m == "Gemini group has no buckets"
        ));
        let bad_buckets = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"weekly"}]}]}}}"#;
        assert!(matches!(
            parse_usage_output(bad_buckets),
            Err(AgyError::Parse(_))
        ));
    }

    #[test]
    fn error_display_is_safe_and_compact() {
        assert_eq!(AgyError::NotFound.to_string(), "agy CLI not found");
        assert_eq!(
            AgyError::Timeout(Duration::from_secs(20)).to_string(),
            "agy --print /usage timed out after 20s"
        );
        assert_eq!(
            AgyError::Failed("exit code: 1".to_string()).to_string(),
            "agy --print /usage failed: exit code: 1"
        );
    }

    #[test]
    fn excerpt_redacts_emails_and_truncates() {
        assert_eq!(
            excerpt("  \nError: user first.last+tag@example.test is not logged in\nmore").unwrap(),
            "Error: user <email> is not logged in"
        );
        assert_eq!(excerpt("no status code: 3").unwrap(), "no status code: 3");
        let long = "x".repeat(ERROR_EXCERPT_CHARS + 10);
        let clipped = excerpt(&long).unwrap();
        assert_eq!(clipped.chars().count(), ERROR_EXCERPT_CHARS + 1);
        assert!(clipped.ends_with('…'));
        assert_eq!(excerpt("   \n\t"), None);
        // '@' inside ordinary words is left alone.
        assert_eq!(excerpt("handle @user mentioned").unwrap(), "handle @user mentioned");
        assert_eq!(excerpt("a@b").unwrap(), "a@b");
    }

    #[test]
    fn run_agy_with_reports_missing_cli() {
        let err = run_agy_with("cc-balance-overlay-agy-does-not-exist", &[], Duration::from_secs(5)).unwrap_err();
        assert_eq!(err, AgyError::NotFound);
    }

    #[cfg(windows)]
    #[test]
    fn run_agy_with_captures_stdout_and_reports_failures() {
        let cmd = windows_cmd();
        // Success: the child's stdout is returned verbatim and parses.
        let stdout = run_agy_with(&cmd, &["/C", "echo", r#"{"status":"SUCCESS"}"#], Duration::from_secs(20)).unwrap();
        assert!(matches!(parse_usage_output(&stdout), Err(AgyError::Parse(_))));

        // Non-zero exit → Failed with the exit status in the message.
        let err = run_agy_with(&cmd, &["/C", "exit", "3"], Duration::from_secs(20)).unwrap_err();
        assert!(matches!(err, AgyError::Failed(ref m) if m.contains("3")), "{err:?}");
    }

    #[cfg(windows)]
    #[test]
    fn run_agy_with_kills_a_hanging_child_on_timeout() {
        // A child that reliably outlives the timeout. Absolute path so a
        // busybox-style `ping` earlier on PATH cannot interfere, and no
        // cmd.exe quoting games.
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let powershell = format!(r"{}\System32\WindowsPowerShell\v1.0\powershell.exe", system_root);
        let start = Instant::now();
        let err = run_agy_with(
            &powershell,
            &["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 30"],
            Duration::from_millis(500),
        )
        .unwrap_err();
        assert_eq!(err, AgyError::Timeout(Duration::from_millis(500)));
        assert!(start.elapsed() < Duration::from_secs(10), "child was not killed promptly");
    }

    /// Absolute path of the Windows command interpreter. `cmd.exe` resolved
    /// through `PATH` may be an unrelated busybox-style binary.
    #[cfg(windows)]
    fn windows_cmd() -> String {
        std::env::var_os("ComSpec")
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".to_string())
    }
}
