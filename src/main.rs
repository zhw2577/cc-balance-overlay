//! `cc-balance-overlay`: one-shot CLI that prints the remaining quota of
//! every CC Switch provider as JSON and exits.
//!
//! There is no window, tray icon, update check or message loop. The default
//! run queries all supported providers (see [`cc_balance_overlay::ccswitch`]),
//! writes one JSON document to stdout and exits. Nothing is ever written to
//! CC Switch, Codex, Antigravity or any credential store, and no token or
//! API key reaches stdout or stderr.

use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;

use cc_balance_overlay::antigravity::{self, AgUsage};
use cc_balance_overlay::ccswitch::{self, ProviderKind, ProviderRecord};
use cc_balance_overlay::usage::{
    self, BalanceSnapshot, ChatGptSubscriptionRequest, TokenPlanRequest, UsageScript,
};

/// `schema_version` of the JSON report. Bump on incompatible changes.
const SCHEMA_VERSION: u32 = 1;
/// Default value of `--timeout` (seconds, per provider).
const DEFAULT_TIMEOUT_SECS: u64 = 20;

const EXIT_OK: u8 = 0;
const EXIT_NO_SUCCESS: u8 = 1;
const EXIT_CC_SWITCH_UNREADABLE: u8 = 2;
const EXIT_BAD_ARGS: u8 = 3;

/// `message` reported for Antigravity rows that are not the logged-in
/// account. The `agy` CLI can only report the account it is logged in with,
/// so those rows are never queried.
pub const AGY_NOT_CURRENT_MESSAGE: &str = "agy 只能查当前登录账号";

const HELP_TEXT: &str = "\
cc-balance-overlay — one-shot CC Switch provider quota query

USAGE:
    cc-balance-overlay [--json | --pretty] [--provider <id>] [--timeout <secs>]

Queries the remaining quota of every CC Switch provider with app_type
codex, agy or pi, prints one JSON document on stdout and exits. Reads
~/.cc-switch/cc-switch.db read-only; Antigravity quota comes from the
local `agy` CLI. Nothing is written and no credential is printed.

OPTIONS:
    --json             compact JSON output (default)
    --pretty           indented JSON output
    --provider <id>    only query the provider with this CC Switch id
                       (an exact provider name also works)
    --timeout <secs>   per-provider timeout in seconds (default 20)
    -h, --help         show this help and exit
    -V, --version      show the version and exit

EXIT CODES:
    0   at least one provider query succeeded (failed providers are
        listed with \"valid\": false and a \"message\")
    1   no provider query succeeded (the report is still printed)
    2   the CC Switch directory or database could not be read
    3   invalid arguments
";

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliOptions {
    pretty: bool,
    provider: Option<String>,
    timeout: Duration,
    help: bool,
    version: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            pretty: false,
            provider: None,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            help: false,
            version: false,
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse_args(&args) {
        Ok(options) => options,
        Err(message) => return usage_error(&message),
    };
    if options.help {
        let mut stdout = std::io::stdout().lock();
        let _ = write!(stdout, "{HELP_TEXT}");
        let _ = stdout.flush();
        return ExitCode::from(EXIT_OK);
    }
    if options.version {
        println!("cc-balance-overlay {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::from(EXIT_OK);
    }
    finish(run(&options))
}

/// Map the outcome of [`run`] onto the process exit code.
fn finish(result: Result<u8, RunError>) -> ExitCode {
    match result {
        Ok(code) => ExitCode::from(code),
        Err(RunError::Usage(message)) => usage_error(&message),
        Err(RunError::CcSwitch(err)) => {
            eprintln!("error: {err:#}");
            ExitCode::from(EXIT_CC_SWITCH_UNREADABLE)
        }
    }
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("error: {message}");
    eprintln!("Run with --help for usage.");
    ExitCode::from(EXIT_BAD_ARGS)
}

/// Failures of [`run`] split by the exit code they map to.
enum RunError {
    Usage(String),
    CcSwitch(anyhow::Error),
}

fn run(options: &CliOptions) -> Result<u8, RunError> {
    let paths = ccswitch::CcSwitchPaths::discover().map_err(RunError::CcSwitch)?;
    let providers =
        ccswitch::load_quota_providers(&paths).map_err(RunError::CcSwitch)?;
    let providers =
        select_providers(providers, options.provider.as_deref()).map_err(RunError::Usage)?;

    let quotas: Vec<ProviderQuota> = providers
        .iter()
        .map(|provider| query_provider(provider, options.timeout))
        .collect();
    let exit_code = exit_code_for(&quotas);

    let report = QuotaReport {
        schema_version: SCHEMA_VERSION,
        fetched_at: rfc3339(Utc::now()),
        providers: quotas,
    };
    if let Err(err) = print_report(&report, options.pretty) {
        eprintln!("error: could not write the report to stdout: {err}");
        return Ok(EXIT_NO_SUCCESS);
    }
    Ok(exit_code)
}

// ----- argument parsing (hand-written, no clap) -----

fn parse_args(args: &[String]) -> Result<CliOptions, String> {
    let mut options = CliOptions::default();
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        let (flag, inline_value) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_string(), Some(value.to_string())),
            None => (arg.clone(), None),
        };
        match flag.as_str() {
            "--json" => {
                reject_inline_value(&flag, &inline_value)?;
                options.pretty = false;
            }
            "--pretty" => {
                reject_inline_value(&flag, &inline_value)?;
                options.pretty = true;
            }
            "--provider" => {
                let value = take_value(inline_value, args, &mut index, &flag)?;
                if value.is_empty() {
                    return Err("--provider requires a non-empty id".to_string());
                }
                options.provider = Some(value);
            }
            "--timeout" => {
                let value = take_value(inline_value, args, &mut index, &flag)?;
                let secs: u64 = value
                    .trim()
                    .parse()
                    .map_err(|_| format!("--timeout expects a whole number of seconds, got {value:?}"))?;
                if secs == 0 {
                    return Err("--timeout must be greater than zero".to_string());
                }
                options.timeout = Duration::from_secs(secs);
            }
            "--help" | "-h" => {
                reject_inline_value(&flag, &inline_value)?;
                options.help = true;
                return Ok(options);
            }
            "--version" | "-V" => {
                reject_inline_value(&flag, &inline_value)?;
                options.version = true;
                return Ok(options);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        index += 1;
    }
    Ok(options)
}

fn reject_inline_value(flag: &str, inline_value: &Option<String>) -> Result<(), String> {
    match inline_value {
        Some(_) => Err(format!("{flag} does not take a value")),
        None => Ok(()),
    }
}

fn take_value(
    inline_value: Option<String>,
    args: &[String],
    index: &mut usize,
    flag: &str,
) -> Result<String, String> {
    if let Some(value) = inline_value {
        return Ok(value);
    }
    let next = args
        .get(*index + 1)
        .ok_or_else(|| format!("{flag} requires a value"))?;
    if next.starts_with("--") {
        return Err(format!("{flag} requires a value"));
    }
    *index += 1;
    Ok(next.clone())
}

fn select_providers(
    providers: Vec<ProviderRecord>,
    wanted: Option<&str>,
) -> Result<Vec<ProviderRecord>, String> {
    let Some(wanted) = wanted else {
        return Ok(providers);
    };
    let matches: Vec<ProviderRecord> = providers
        .into_iter()
        .filter(|provider| provider.id == wanted || provider.name == wanted)
        .collect();
    if matches.is_empty() {
        Err(format!("no CC Switch provider with id or name {wanted:?}"))
    } else {
        Ok(matches)
    }
}

// ----- per-provider query -----

/// Which quota source a provider is queried against.
#[derive(Debug, Clone, PartialEq)]
enum QueryPlan {
    Chatgpt(ChatGptSubscriptionRequest),
    ApiKey(UsageScript),
    TokenPlan(TokenPlanRequest),
    Antigravity,
}

/// Decide how to query a provider without touching the network. `Err` is the
/// `message` reported for a provider that cannot be queried at all.
fn plan_query(provider: &ProviderRecord) -> Result<QueryPlan, String> {
    match provider.classify() {
        ProviderKind::Antigravity => {
            if provider.is_current {
                Ok(QueryPlan::Antigravity)
            } else {
                Err(AGY_NOT_CURRENT_MESSAGE.to_string())
            }
        }
        ProviderKind::Chatgpt => usage::try_chatgpt_subscription_request(
            provider.settings_config.as_deref(),
        )
        .map(QueryPlan::Chatgpt)
        .ok_or_else(|| "no ChatGPT login token available for this provider".to_string()),
        ProviderKind::ApiKey => provider
            .usage_script()
            .map(QueryPlan::ApiKey)
            .ok_or_else(|| "no usage_script configured for this provider".to_string()),
        kind @ (ProviderKind::Zhipu | ProviderKind::MiniMax) => token_plan_request(provider, kind)
            .map(QueryPlan::TokenPlan)
            .ok_or_else(|| "no API key available for a token_plan query".to_string()),
        ProviderKind::Unknown => Err("unsupported provider kind".to_string()),
    }
}

/// Build the coding-plan request for a Zhipu / MiniMax row: prefer the
/// `token_plan` usage script, fall back to the provider's `baseUrl`.
fn token_plan_request(provider: &ProviderRecord, kind: ProviderKind) -> Option<TokenPlanRequest> {
    let settings = provider.settings_config.as_deref();
    if let Some(script) = provider.usage_script() {
        if let Some(request) = usage::try_token_plan_request_unchecked(&script, settings) {
            return Some(request);
        }
    }
    usage::token_plan_request_for(kind.token_plan_provider()?, settings)
}

enum QueryOutcome {
    Snapshot(BalanceSnapshot),
    Antigravity(AgUsage),
}

fn execute_query(plan: QueryPlan, timeout: Duration) -> Result<QueryOutcome, String> {
    match plan {
        QueryPlan::Chatgpt(request) => usage::query_chatgpt_subscription_with_timeout(&request, timeout)
            .map(QueryOutcome::Snapshot)
            .map_err(|err| format!("{err:#}")),
        QueryPlan::ApiKey(script) => usage::query_balance_with_timeout(&script, Some(timeout))
            .map(QueryOutcome::Snapshot)
            .map_err(|err| format!("{err:#}")),
        QueryPlan::TokenPlan(request) => usage::query_token_plan_with_timeout(&request, timeout)
            .map(QueryOutcome::Snapshot)
            .map_err(|err| format!("{err:#}")),
        QueryPlan::Antigravity => antigravity::query_usage(timeout)
            .map(QueryOutcome::Antigravity)
            .map_err(|err| err.to_string()),
    }
}

/// Query one provider and shape the result for the report. Never fails:
/// every error becomes `valid: false` plus a `message`.
fn query_provider(provider: &ProviderRecord, timeout: Duration) -> ProviderQuota {
    let kind = provider.classify();
    let now = Utc::now();
    let mut quota = ProviderQuota::base(provider, kind);
    let outcome = plan_query(provider).and_then(|plan| execute_query(plan, timeout));
    match outcome {
        Ok(QueryOutcome::Snapshot(snapshot)) => quota.apply_snapshot(&snapshot, now),
        Ok(QueryOutcome::Antigravity(usage)) => quota.apply_antigravity(&usage),
        Err(message) => quota.set_invalid(message),
    }
    quota
}

fn exit_code_for(quotas: &[ProviderQuota]) -> u8 {
    if quotas.iter().any(|quota| quota.valid) {
        EXIT_OK
    } else {
        EXIT_NO_SUCCESS
    }
}

// ----- report schema -----

/// Top-level JSON document printed on stdout.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct QuotaReport {
    schema_version: u32,
    /// RFC 3339, UTC, when the report was produced.
    fetched_at: String,
    providers: Vec<ProviderQuota>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct ProviderQuota {
    id: String,
    app: String,
    name: String,
    kind: String,
    subscription: String,
    current: bool,
    valid: bool,
    /// `null` on success; otherwise why the provider could not be queried.
    /// API-key relays that report a monetary balance carry a short note
    /// here because they have no rate-limit windows.
    message: Option<String>,
    windows: QuotaWindows,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize)]
struct QuotaWindows {
    five_hour: Option<QuotaWindow>,
    weekly: Option<QuotaWindow>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct QuotaWindow {
    /// Remaining share of the window, 0..=100.
    remaining_percent: f64,
    /// RFC 3339 reset time; empty when the provider did not report one.
    reset_at: String,
}

impl ProviderQuota {
    fn base(provider: &ProviderRecord, kind: ProviderKind) -> Self {
        Self {
            id: provider.id.clone(),
            app: provider.app.as_str().to_string(),
            name: provider.name.clone(),
            kind: kind.as_str().to_string(),
            subscription: kind.subscription().to_string(),
            current: provider.is_current,
            valid: false,
            message: None,
            windows: QuotaWindows::default(),
        }
    }

    fn set_invalid(&mut self, message: String) {
        self.valid = false;
        self.message = Some(message);
        self.windows = QuotaWindows::default();
    }

    fn apply_snapshot(&mut self, snapshot: &BalanceSnapshot, now: DateTime<Utc>) {
        if !snapshot.valid {
            self.set_invalid(
                snapshot
                    .message
                    .clone()
                    .unwrap_or_else(|| "provider returned no usable quota".to_string()),
            );
            return;
        }
        let (windows, note) = windows_from_snapshot(snapshot, now);
        self.windows = windows;
        self.message = note;
        self.valid = true;
    }

    fn apply_antigravity(&mut self, usage: &AgUsage) {
        self.windows = QuotaWindows {
            five_hour: usage.five_hour.as_ref().map(window_from_ag),
            weekly: usage.weekly.as_ref().map(window_from_ag),
        };
        self.message = None;
        self.valid = true;
    }
}

fn window_from_ag(window: &antigravity::AgWindow) -> QuotaWindow {
    QuotaWindow {
        remaining_percent: round_percent(window.remaining_percent),
        reset_at: window.reset_at.clone(),
    }
}

/// Map a parsed `BalanceSnapshot` onto the report windows.
///
/// `remaining` is the parser's primary window. It becomes `weekly` (and
/// `five_hour` stays `None`) when the parser flagged it as weekly-only;
/// otherwise it is the five-hour window and `secondary` is the weekly one.
/// Monetary balances (unit not starting with `%`) have no windows.
fn windows_from_snapshot(
    snapshot: &BalanceSnapshot,
    now: DateTime<Utc>,
) -> (QuotaWindows, Option<String>) {
    let main = snapshot.remaining.map(|remaining| QuotaWindow {
        remaining_percent: round_percent(remaining),
        reset_at: reset_at(now, snapshot.next_reset_in_secs),
    });
    if !snapshot.unit.starts_with('%') {
        let note = snapshot
            .remaining
            .map(|remaining| format!("balance: {remaining} {} (no rate-limit windows)", snapshot.unit));
        return (QuotaWindows::default(), note);
    }
    let weekly = snapshot.secondary.as_ref().map(|secondary| QuotaWindow {
        remaining_percent: round_percent(secondary.remaining),
        reset_at: reset_at(now, secondary.next_reset_in_secs),
    });
    if snapshot.main_is_weekly || snapshot.unit == "%/w" {
        (QuotaWindows { five_hour: None, weekly: main }, None)
    } else {
        (QuotaWindows { five_hour: main, weekly }, None)
    }
}

fn round_percent(value: f64) -> f64 {
    (value.clamp(0.0, 100.0) * 100.0).round() / 100.0
}

/// Absolute reset time for a "seconds until reset" value. Parsers only
/// report durations, so this is `now + secs`; empty when unknown.
fn reset_at(now: DateTime<Utc>, secs: Option<u64>) -> String {
    secs.map(|secs| rfc3339(now + chrono::Duration::seconds(secs as i64)))
        .unwrap_or_default()
}

fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn print_report(report: &QuotaReport, pretty: bool) -> std::io::Result<()> {
    let text = if pretty {
        serde_json::to_string_pretty(report)
    } else {
        serde_json::to_string(report)
    }
    .unwrap_or_else(|err| format!("{{\"error\":\"serialization failed: {err}\"}}"));
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{text}")?;
    stdout.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cc_balance_overlay::ccswitch::AppType;
    use cc_balance_overlay::usage::SecondaryBalance;
    use chrono::TimeZone;
    use serde_json::json;

    fn record(id: &str, app: AppType, meta: serde_json::Value, settings: &str, current: bool) -> ProviderRecord {
        ProviderRecord {
            id: id.to_string(),
            app,
            name: format!("Provider {id}"),
            website_url: None,
            meta,
            settings_config: Some(settings.to_string()),
            is_current: current,
        }
    }

    fn snapshot(remaining: f64, unit: &str, reset: Option<u64>, secondary: Option<SecondaryBalance>, weekly_only: bool) -> BalanceSnapshot {
        BalanceSnapshot {
            remaining: Some(remaining),
            unit: unit.to_string(),
            valid: true,
            message: None,
            next_reset_in_secs: reset,
            secondary,
            main_is_weekly: weekly_only,
        }
    }

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap()
    }

    // ----- parse_args -----

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_args_defaults() {
        let options = parse_args(&[]).unwrap();
        assert_eq!(options, CliOptions::default());
        assert!(!options.pretty);
        assert_eq!(options.timeout, Duration::from_secs(20));
        assert_eq!(options.provider, None);
    }

    #[test]
    fn parse_args_accepts_all_flags_in_both_spellings() {
        let options = parse_args(&args(&["--pretty", "--provider", "provider-a", "--timeout", "5"])).unwrap();
        assert!(options.pretty);
        assert_eq!(options.provider.as_deref(), Some("provider-a"));
        assert_eq!(options.timeout, Duration::from_secs(5));

        let options = parse_args(&args(&["--provider=provider-b", "--timeout= 7 ", "--json"])).unwrap();
        assert!(!options.pretty);
        assert_eq!(options.provider.as_deref(), Some("provider-b"));
        assert_eq!(options.timeout, Duration::from_secs(7));
    }

    #[test]
    fn parse_args_rejects_mistakes() {
        assert!(parse_args(&args(&["--bogus"])).unwrap_err().contains("unknown argument"));
        assert!(parse_args(&args(&["--provider"])).unwrap_err().contains("requires a value"));
        assert!(parse_args(&args(&["--provider", "--pretty"])).unwrap_err().contains("requires a value"));
        assert!(parse_args(&args(&["--timeout"])).unwrap_err().contains("requires a value"));
        assert!(parse_args(&args(&["--timeout", "abc"])).unwrap_err().contains("whole number"));
        assert!(parse_args(&args(&["--timeout", "0"])).unwrap_err().contains("greater than zero"));
        assert!(parse_args(&args(&["--timeout", "-5"])).unwrap_err().contains("whole number"));
        assert!(parse_args(&args(&["--json=1"])).unwrap_err().contains("does not take a value"));
        assert!(parse_args(&args(&["--provider="])).unwrap_err().contains("non-empty"));
    }

    #[test]
    fn help_and_version_short_circuit() {
        // Flags are processed left to right: --help ends parsing immediately.
        let options = parse_args(&args(&["--help", "--timeout", "bogus"])).unwrap();
        assert!(options.help);
        let options = parse_args(&args(&["-V"])).unwrap();
        assert!(options.version);
        assert!(parse_args(&args(&["-h"])).unwrap().help);
        assert!(parse_args(&args(&["--version", "--bogus"])).unwrap().version);
    }

    // ----- select_providers -----

    #[test]
    fn select_providers_filters_by_id_or_exact_name() {
        let providers = vec![
            record("provider-a", AppType::Codex, json!({}), "{}", false),
            record("provider-b", AppType::Pi, json!({}), "{}", false),
        ];
        assert_eq!(select_providers(providers.clone(), None).unwrap().len(), 2);
        let selected = select_providers(providers.clone(), Some("provider-b")).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "provider-b");
        let by_name = select_providers(providers.clone(), Some("Provider provider-a")).unwrap();
        assert_eq!(by_name[0].id, "provider-a");
        let err = select_providers(providers, Some("missing")).unwrap_err();
        assert!(err.contains("no CC Switch provider"), "{err}");
    }

    // ----- plan_query -----

    #[test]
    fn plan_query_skips_non_current_agy_rows() {
        let provider = record("agy-old", AppType::Agy, json!({}), "{}", false);
        assert_eq!(plan_query(&provider).unwrap_err(), AGY_NOT_CURRENT_MESSAGE);
        let provider = record("agy-current", AppType::Agy, json!({}), "{}", true);
        assert_eq!(plan_query(&provider).unwrap(), QueryPlan::Antigravity);
    }

    #[test]
    fn plan_query_routes_codex_rows() {
        let chatgpt = record(
            "codex-official",
            AppType::Codex,
            json!({"providerType": "codex_oauth"}),
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"tok","account_id":"acct"}}"#,
            true,
        );
        assert!(matches!(plan_query(&chatgpt).unwrap(), QueryPlan::Chatgpt(_)));

        // Without any ChatGPT login (settings_config has no tokens and this
        // test must not depend on ~/.codex/auth.json) an api_key-shaped row
        // routes to the usage script.
        let relay = record(
            "codex-relay",
            AppType::Codex,
            json!({"usage_script": {"enabled": true, "baseUrl": "https://example.test", "code": "({ request: { url: \"{{baseUrl}}/v1/usage\" } })"}}),
            r#"{"auth":{"OPENAI_API_KEY":"k"}}"#,
            false,
        );
        assert!(matches!(plan_query(&relay).unwrap(), QueryPlan::ApiKey(_)));

        let no_script = record(
            "codex-noscript",
            AppType::Codex,
            json!({}),
            r#"{"auth":{"OPENAI_API_KEY":"k"}}"#,
            false,
        );
        assert_eq!(
            plan_query(&no_script).unwrap_err(),
            "no usage_script configured for this provider"
        );

        let plan = record(
            "codex-plan",
            AppType::Codex,
            json!({"usage_script": {"enabled": false, "templateType": "token_plan", "codingPlanProvider": "minimax"}}),
            r#"{"auth":{"OPENAI_API_KEY":"k"}}"#,
            false,
        );
        match plan_query(&plan).unwrap() {
            QueryPlan::TokenPlan(request) => {
                assert_eq!(request.provider, usage::TokenPlanProvider::MiniMax);
                assert_eq!(request.api_key, "k");
            }
            other => panic!("expected token_plan, got {other:?}"),
        }
    }

    #[test]
    fn plan_query_routes_pi_rows_by_base_url() {
        let zhipu = record(
            "pi-zhipu",
            AppType::Pi,
            json!({}),
            r#"{"apiKey":"pi-key","baseUrl":"https://open.bigmodel.cn/api/anthropic"}"#,
            false,
        );
        match plan_query(&zhipu).unwrap() {
            QueryPlan::TokenPlan(request) => {
                assert_eq!(request.provider, usage::TokenPlanProvider::Zhipu);
                assert!(request.url.starts_with("https://open.bigmodel.cn/"));
            }
            other => panic!("expected token_plan, got {other:?}"),
        }
        let unknown = record(
            "pi-other",
            AppType::Pi,
            json!({}),
            r#"{"apiKey":"k","baseUrl":"https://relay.example.test/v1"}"#,
            false,
        );
        assert_eq!(plan_query(&unknown).unwrap_err(), "unsupported provider kind");
        let no_key = record(
            "pi-nokey",
            AppType::Pi,
            json!({}),
            r#"{"baseUrl":"https://api.minimaxi.com/v1"}"#,
            false,
        );
        assert_eq!(
            plan_query(&no_key).unwrap_err(),
            "no API key available for a token_plan query"
        );
    }

    #[test]
    fn query_provider_reports_skipped_agy_row_without_querying() {
        let provider = record("agy-old", AppType::Agy, json!({}), "{}", false);
        let quota = query_provider(&provider, Duration::from_secs(1));
        assert_eq!(quota.app, "agy");
        assert_eq!(quota.kind, "antigravity");
        assert_eq!(quota.subscription, "google");
        assert!(!quota.current);
        assert!(!quota.valid);
        assert_eq!(quota.message.as_deref(), Some(AGY_NOT_CURRENT_MESSAGE));
        assert_eq!(quota.windows, QuotaWindows::default());
        assert_eq!(exit_code_for(std::slice::from_ref(&quota)), EXIT_NO_SUCCESS);
    }

    // ----- snapshot → windows -----

    #[test]
    fn dual_window_snapshot_maps_to_both_windows() {
        let snap = snapshot(
            73.4,
            "%",
            Some(3600),
            Some(SecondaryBalance { remaining: 87.1, unit: "%".to_string(), next_reset_in_secs: Some(604_800) }),
            false,
        );
        let (windows, note) = windows_from_snapshot(&snap, fixed_now());
        assert_eq!(note, None);
        assert_eq!(windows.five_hour.as_ref().unwrap().remaining_percent, 73.4);
        assert_eq!(windows.five_hour.as_ref().unwrap().reset_at, "2026-01-15T13:00:00Z");
        assert_eq!(windows.weekly.as_ref().unwrap().remaining_percent, 87.1);
        assert_eq!(windows.weekly.as_ref().unwrap().reset_at, "2026-01-22T12:00:00Z");
    }

    #[test]
    fn weekly_only_snapshot_leaves_five_hour_null() {
        let snap = snapshot(70.0, "%", None, None, true);
        let (windows, note) = windows_from_snapshot(&snap, fixed_now());
        assert_eq!(note, None);
        assert_eq!(windows.five_hour, None);
        let weekly = windows.weekly.expect("weekly window");
        assert_eq!(weekly.remaining_percent, 70.0);
        assert_eq!(weekly.reset_at, "");

        // wham team-plan shape signals weekly-only through the unit.
        let mut snap = snapshot(99.0, "%/w", Some(604_800), None, false);
        snap.main_is_weekly = false;
        let (windows, _) = windows_from_snapshot(&snap, fixed_now());
        assert_eq!(windows.five_hour, None);
        assert!(windows.weekly.is_some());
    }

    #[test]
    fn monetary_balance_has_no_windows_but_a_note() {
        let snap = snapshot(12.5, "USD", None, None, false);
        let (windows, note) = windows_from_snapshot(&snap, fixed_now());
        assert_eq!(windows, QuotaWindows::default());
        assert_eq!(note.as_deref(), Some("balance: 12.5 USD (no rate-limit windows)"));
    }

    #[test]
    fn invalid_snapshot_becomes_invalid_quota_with_parser_message() {
        let provider = record("codex-official", AppType::Codex, json!({}), "{}", true);
        let mut quota = ProviderQuota::base(&provider, ProviderKind::Chatgpt);
        quota.apply_snapshot(&BalanceSnapshot::unknown("chatgpt wham/usage returned 401 Unauthorized"), fixed_now());
        assert!(!quota.valid);
        assert_eq!(quota.message.as_deref(), Some("chatgpt wham/usage returned 401 Unauthorized"));
        assert_eq!(quota.windows, QuotaWindows::default());
    }

    #[test]
    fn antigravity_usage_maps_windows_directly() {
        let provider = record("agy-current", AppType::Agy, json!({}), "{}", true);
        let mut quota = ProviderQuota::base(&provider, ProviderKind::Antigravity);
        let usage = AgUsage {
            five_hour: None,
            weekly: Some(antigravity::AgWindow { remaining_percent: 100.0, reset_at: "2026-01-26T05:52:53Z".to_string() }),
        };
        quota.apply_antigravity(&usage);
        assert!(quota.valid);
        assert_eq!(quota.message, None);
        assert_eq!(quota.windows.five_hour, None);
        assert_eq!(quota.windows.weekly.as_ref().unwrap().remaining_percent, 100.0);
        assert_eq!(quota.windows.weekly.as_ref().unwrap().reset_at, "2026-01-26T05:52:53Z");
        assert_eq!(exit_code_for(&[quota]), EXIT_OK);
    }

    #[test]
    fn round_percent_clamps_and_rounds() {
        assert_eq!(round_percent(44.77000000000001), 44.77);
        assert_eq!(round_percent(120.0), 100.0);
        assert_eq!(round_percent(-3.0), 0.0);
        assert_eq!(round_percent(73.4), 73.4);
    }

    // ----- serialization -----

    fn sample_report() -> QuotaReport {
        let mut ok = ProviderQuota::base(
            &record("provider-a", AppType::Codex, json!({}), "{}", true),
            ProviderKind::Chatgpt,
        );
        ok.apply_antigravity(&AgUsage {
            five_hour: Some(antigravity::AgWindow { remaining_percent: 73.4, reset_at: "2026-01-15T17:00:00Z".to_string() }),
            weekly: Some(antigravity::AgWindow { remaining_percent: 87.1, reset_at: "2026-01-22T12:00:00Z".to_string() }),
        });
        let mut weekly_only = ProviderQuota::base(
            &record("provider-b", AppType::Agy, json!({}), "{}", true),
            ProviderKind::Antigravity,
        );
        weekly_only.apply_antigravity(&AgUsage {
            five_hour: None,
            weekly: Some(antigravity::AgWindow { remaining_percent: 100.0, reset_at: "2026-01-26T05:52:53Z".to_string() }),
        });
        let mut failed = ProviderQuota::base(
            &record("provider-c", AppType::Agy, json!({}), "{}", false),
            ProviderKind::Antigravity,
        );
        failed.set_invalid(AGY_NOT_CURRENT_MESSAGE.to_string());
        QuotaReport {
            schema_version: 1,
            fetched_at: "2026-01-15T12:00:00Z".to_string(),
            providers: vec![ok, weekly_only, failed],
        }
    }

    #[test]
    fn serializes_report_with_fixed_field_order_and_null_windows() {
        let json_text = serde_json::to_string(&sample_report()).unwrap();
        assert_eq!(
            json_text,
            concat!(
                r#"{"schema_version":1,"fetched_at":"2026-01-15T12:00:00Z","providers":["#,
                r#"{"id":"provider-a","app":"codex","name":"Provider provider-a","kind":"chatgpt","subscription":"openai","current":true,"valid":true,"message":null,"windows":{"five_hour":{"remaining_percent":73.4,"reset_at":"2026-01-15T17:00:00Z"},"weekly":{"remaining_percent":87.1,"reset_at":"2026-01-22T12:00:00Z"}}},"#,
                r#"{"id":"provider-b","app":"agy","name":"Provider provider-b","kind":"antigravity","subscription":"google","current":true,"valid":true,"message":null,"windows":{"five_hour":null,"weekly":{"remaining_percent":100.0,"reset_at":"2026-01-26T05:52:53Z"}}},"#,
                r#"{"id":"provider-c","app":"agy","name":"Provider provider-c","kind":"antigravity","subscription":"google","current":false,"valid":false,"message":"agy 只能查当前登录账号","windows":{"five_hour":null,"weekly":null}}"#,
                r#"]}"#
            )
        );
    }

    #[test]
    fn serialized_report_round_trips_through_json_values() {
        let report: serde_json::Value = serde_json::to_value(&sample_report()).unwrap();
        assert_eq!(report["schema_version"], json!(1));
        assert_eq!(report["providers"].as_array().unwrap().len(), 3);
        assert_eq!(report["providers"][0]["windows"]["five_hour"]["remaining_percent"], json!(73.4));
        assert!(report["providers"][1]["windows"]["five_hour"].is_null());
        assert!(report["providers"][2]["windows"]["weekly"].is_null());
        assert_eq!(report["providers"][0]["message"], json!(null));
    }

    #[test]
    fn pretty_output_is_indented_and_compact_output_is_single_line() {
        let report = sample_report();
        let pretty = serde_json::to_string_pretty(&report).unwrap();
        assert!(pretty.starts_with("{\n  \"schema_version\": 1,\n  \"fetched_at\""));
        assert!(pretty.contains("\n        \"five_hour\": null,\n        \"weekly\": {\n          \"remaining_percent\": 100.0,\n          \"reset_at\": \"2026-01-26T05:52:53Z\"\n        }"));
        let compact = serde_json::to_string(&report).unwrap();
        assert!(!compact.contains('\n'));
    }

    #[test]
    fn exit_code_requires_at_least_one_valid_provider() {
        let report = sample_report();
        assert_eq!(exit_code_for(&report.providers), EXIT_OK);
        assert_eq!(exit_code_for(&report.providers[2..]), EXIT_NO_SUCCESS);
        assert_eq!(exit_code_for(&[]), EXIT_NO_SUCCESS);
    }

    #[test]
    fn rfc3339_uses_utc_zulu_seconds() {
        assert_eq!(rfc3339(fixed_now()), "2026-01-15T12:00:00Z");
        assert_eq!(reset_at(fixed_now(), Some(3600)), "2026-01-15T13:00:00Z");
        assert_eq!(reset_at(fixed_now(), None), "");
    }

    #[test]
    fn finish_maps_run_outcomes_to_exit_codes() {
        assert_eq!(finish(Ok(EXIT_OK)), ExitCode::from(0));
        assert_eq!(finish(Ok(EXIT_NO_SUCCESS)), ExitCode::from(1));
        assert_eq!(
            finish(Err(RunError::CcSwitch(anyhow::anyhow!("CC Switch database not found")))),
            ExitCode::from(2)
        );
        assert_eq!(
            finish(Err(RunError::Usage("no CC Switch provider".to_string()))),
            ExitCode::from(3)
        );
    }
}
