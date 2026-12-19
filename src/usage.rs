use anyhow::{Context, Result};
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageScript {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default, alias = "apiKey")]
    pub api_key: Option<String>,
    #[serde(default)]
    pub auto_query_interval: Option<u64>,
    /// Newer CC Switch providers (>= 2025) store a template selector here
    /// instead of a JS script. Supported value so far: "token_plan"
    /// (queries coding-plan balance endpoints like MiniMax / Kimi / Zhipu).
    #[serde(default)]
    pub template_type: Option<String>,
    /// Provider key inside the token_plan template (e.g. "minimax", "kimi").
    #[serde(default)]
    pub coding_plan_provider: Option<String>,
    #[serde(flatten)]
    pub extra: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BalanceSnapshot {
    pub remaining: Option<f64>,
    pub unit: String,
    pub valid: bool,
    pub message: Option<String>,
    /// Seconds until the quota window resets. Only meaningful for quota-based
    /// endpoints (e.g. MiniMax 5-hour coding plan window).
    pub next_reset_in_secs: Option<u64>,
    /// Second quota window (weekly) shown side by side with the main
    /// (5-hour) window, mirroring CC Switch's “5小时 / 7天” layout.
    pub secondary: Option<SecondaryBalance>,
    /// `true` when `remaining` itself describes the weekly window (no 5-hour
    /// window was reported), so consumers do not mislabel it as five-hour.
    pub main_is_weekly: bool,
    /// Subscription facts the endpoint itself reported (`source` is always
    /// `VendorApi` here, or everything `None` when it said nothing). Kind-level
    /// defaults and user declarations are merged in later by
    /// [`resolve_subscription`].
    pub subscription: Subscription,
}

/// The weekly window rendered next to the 5-hour window. Convention across
/// all parsers: `BalanceSnapshot.remaining` is the 5-hour window and
/// `secondary` is the weekly one, so the display layer can label them
/// “5小时:” / “7天:” without knowing the provider.
#[derive(Debug, Clone, PartialEq)]
pub struct SecondaryBalance {
    pub remaining: f64,
    pub unit: String,
    pub next_reset_in_secs: Option<u64>,
}

impl BalanceSnapshot {
    pub fn unknown(message: impl Into<String>) -> Self {
        Self {
            remaining: None,
            unit: String::new(),
            valid: false,
            message: Some(message.into()),
            next_reset_in_secs: None,
            secondary: None,
            main_is_weekly: false,
            subscription: Subscription::UNKNOWN,
        }
    }
}

// ----- subscription (plan tier) -----

/// Where the facts in a [`Subscription`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubscriptionSource {
    /// Read from the vendor's usage endpoint (OpenAI `plan_type`, Zhipu
    /// `level`, an active MiniMax coding-plan window, ...).
    VendorApi,
    /// Declared by the user in CC Switch (`usage_script.extra.subscription`).
    Declared,
}

/// Whether a provider is on a subscription and which tier, as reported in
/// the `subscription` field of the JSON report. Every field may be `None`
/// (= unknown); consumers must gate on `active` and treat `None` as "not
/// known", never as `false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Subscription {
    /// Vendor family the provider belongs to (`"openai"`, `"google"`,
    /// `"zhipu"`, `"minimax"`, `"unknown"`) — the string this field
    /// carried before it became an object. Filled from the provider kind by
    /// [`resolve_subscription`]; `None` only on values that never went
    /// through it (endpoint facts, kind defaults in isolation).
    pub label: Option<String>,
    /// `Some(true)` / `Some(false)` when the subscription state is known.
    pub active: Option<bool>,
    /// Lower-case tier name (`"free"`, `"plus"`, `"pro"`, `"max"`, ...).
    pub tier: Option<String>,
    pub source: Option<SubscriptionSource>,
}

impl Subscription {
    /// Nothing is known (Antigravity, failed queries, unknown kinds).
    pub const UNKNOWN: Subscription = Subscription {
        label: None,
        active: None,
        tier: None,
        source: None,
    };

    /// No subscription concept at all: pay-as-you-go API-key relays.
    pub const NONE: Subscription = Subscription {
        label: None,
        active: Some(false),
        tier: None,
        source: None,
    };

    /// Facts reported by the vendor's endpoint.
    pub fn vendor_api(active: Option<bool>, tier: Option<String>) -> Self {
        Subscription {
            label: None,
            active,
            tier,
            source: Some(SubscriptionSource::VendorApi),
        }
    }

    /// The same facts, tagged with the vendor family of the provider.
    pub fn with_label(mut self, label: &str) -> Self {
        self.label = Some(label.to_string());
        self
    }

    /// `true` when the vendor endpoint reported at least one fact.
    pub fn has_vendor_facts(&self) -> bool {
        self.source == Some(SubscriptionSource::VendorApi)
            && (self.active.is_some() || self.tier.is_some())
    }
}

/// Lower-case and trim a tier name; `None` when nothing is left.
pub fn normalize_tier(raw: &str) -> Option<String> {
    let tier = raw.trim().to_ascii_lowercase();
    (!tier.is_empty()).then_some(tier)
}

/// `usage_script.extra.subscription` in CC Switch: `{"tier": "pro"}` with an
/// optional `"active": false`. Lets the user pin the tier of providers whose
/// endpoint does not reveal it (Antigravity) or override an unknown value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredSubscription {
    pub tier: Option<String>,
    pub active: Option<bool>,
}

impl DeclaredSubscription {
    /// Read the declaration out of the unknown keys of a `usage_script`.
    /// `None` when there is no `subscription` object, when it is not an
    /// object, or when it carries neither a non-empty `tier` string nor an
    /// `active` boolean.
    pub fn from_extra(extra: &Value) -> Option<Self> {
        let declared = extra.get("subscription")?.as_object()?;
        let tier = declared
            .get("tier")
            .and_then(Value::as_str)
            .and_then(normalize_tier);
        let active = declared.get("active").and_then(Value::as_bool);
        if tier.is_none() && active.is_none() {
            return None;
        }
        Some(Self { tier, active })
    }

    /// `active` as the user meant it: an explicit `active` wins; a bare
    /// `tier` declaration implies an active subscription (the optional
    /// `"active": false` exists precisely to say "tier X, but expired").
    fn implied_active(&self) -> Option<bool> {
        self.active.or_else(|| self.tier.as_ref().map(|_| true))
    }
}

/// Combine the three inputs to the reported `subscription`:
///
/// 1. `vendor_api` — facts read from the endpoint — win field by field.
/// 2. `declared` fills whatever the endpoint left unknown (and replaces
///    `default` entirely when the endpoint said nothing).
/// 3. `default` is what the provider kind alone implies (`Subscription::NONE`
///    for API-key relays, `Subscription::UNKNOWN` otherwise) and supplies the
///    `label`, which is always carried over.
///
/// When both the vendor and the declaration state a tier (or an active
/// flag) and they disagree, the vendor value is kept and a sentence of the
/// form `declared tier X differs from vendor tier Y` is returned to be
/// appended to the provider's `message`. Neither the declaration nor the
/// note ever contains a provider name or id.
pub fn resolve_subscription(
    default: &Subscription,
    vendor_api: &Subscription,
    declared: Option<&DeclaredSubscription>,
) -> (Subscription, Option<String>) {
    // The vendor family is a property of the provider, never of a response
    // or a declaration: it always comes from the kind default.
    let label = default.label.clone();

    if !vendor_api.has_vendor_facts() {
        // Nothing from the endpoint: the declaration is the whole record
        // (a bare tier implies an active subscription), else the kind
        // default stands.
        let merged = match declared {
            Some(declared) => Subscription {
                label,
                active: declared.implied_active(),
                tier: declared.tier.as_deref().and_then(normalize_tier),
                source: Some(SubscriptionSource::Declared),
            },
            None => default.clone(),
        };
        return (merged, None);
    }

    // Vendor facts exist: keep them, let the declaration fill the gaps and
    // note down where it contradicts them. Tier names are compared after
    // normalisation so a hand-built `DeclaredSubscription` with odd casing
    // does not produce a spurious conflict note.
    let mut merged = vendor_api.clone();
    let mut notes = Vec::new();
    if let Some(declared) = declared {
        let declared_tier = declared.tier.as_deref().and_then(normalize_tier);
        if merged.tier.is_none() {
            merged.tier = declared_tier.clone();
        }
        if merged.active.is_none() {
            merged.active = declared.implied_active();
        }
        if let (Some(declared_tier), Some(vendor_tier)) =
            (declared_tier.as_deref(), vendor_api.tier.as_deref().and_then(normalize_tier))
        {
            if declared_tier != vendor_tier {
                notes.push(format!(
                    "declared tier {declared_tier} differs from vendor tier {vendor_tier}"
                ));
            }
        }
        if let (Some(declared_active), Some(vendor_active)) = (declared.active, vendor_api.active) {
            if declared_active != vendor_active {
                notes.push(format!(
                    "declared active {declared_active} differs from vendor active {vendor_active}"
                ));
            }
        }
    }
    merged.label = label;
    let note = (!notes.is_empty()).then(|| notes.join("; "));
    (merged, note)
}

/// Subscription facts from the top-level `plan_type` of a
/// `chatgpt.com/backend-api/wham/usage` response. Observed values (already
/// lower case): `free`, `go`, `plus`, `pro`, `team`, `business`, `edu`,
/// `enterprise`. The `free` plan is reported as `active: false`; every
/// other plan as `active: true`. Any other string is lower-cased and passed
/// through; a missing, empty or non-string `plan_type` leaves the
/// subscription unknown.
///
/// The response also carries `user_id`, `account_id` and `email`; this
/// function reads `plan_type` only and nothing else from it is ever kept.
pub fn subscription_from_wham_plan_type(body: &Value) -> Subscription {
    let Some(tier) = body
        .get("plan_type")
        .and_then(Value::as_str)
        .and_then(normalize_tier)
    else {
        return Subscription::UNKNOWN;
    };
    let active = tier != "free";
    Subscription::vendor_api(Some(active), Some(tier))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub timeout_secs: u64,
}

impl BalanceRequest {
    pub fn redacted_headers(&self) -> Vec<(String, String)> {
        self.headers
            .iter()
            .map(|(name, value)| {
                if is_sensitive_header(name) {
                    (name.clone(), format!("<redacted len={}>", value.len()))
                } else {
                    (name.clone(), value.clone())
                }
            })
            .collect()
    }
}

pub fn build_balance_request(script: &UsageScript) -> Result<BalanceRequest> {
    let base_url = script
        .base_url
        .as_deref()
        .context("usage script does not define baseUrl")?
        .trim_end_matches('/');
    let endpoint = infer_endpoint(&script.code).unwrap_or_else(|| "/v1/usage".to_string());
    let url = if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        endpoint
    } else {
        format!("{base_url}{endpoint}")
    };

    let mut headers = Vec::new();
    headers.push(("Content-Type".to_string(), "application/json".to_string()));
    if let Some(key) = script.api_key.as_deref() {
        headers.push(("Authorization".to_string(), format!("Bearer {key}")));
    }
    if let Some(token) = script.access_token.as_deref() {
        headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    }
    if let Some(user_id) = script.user_id.as_deref() {
        headers.push(("New-Api-User".to_string(), user_id.to_string()));
    }

    Ok(BalanceRequest {
        url,
        headers,
        timeout_secs: script.timeout.unwrap_or(10),
    })
}

pub fn query_balance(script: &UsageScript) -> Result<BalanceSnapshot> {
    query_balance_with_timeout(script, None)
}

/// `query_balance` with an optional cap on the HTTP timeout. The script's
/// own `timeout` (default 10s) still applies when it is smaller than `cap`.
pub fn query_balance_with_timeout(
    script: &UsageScript,
    cap: Option<Duration>,
) -> Result<BalanceSnapshot> {
    let req = build_balance_request(script)?;
    let timeout = Duration::from_secs(req.timeout_secs);
    let timeout = cap.map_or(timeout, |cap| timeout.min(cap));
    let mut headers = HeaderMap::new();
    for (name, value) in &req.headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("invalid header name {name}"))?;
        let value = HeaderValue::from_str(value).context("invalid header value")?;
        if name == CONTENT_TYPE && headers.contains_key(CONTENT_TYPE) {
            continue;
        }
        headers.insert(name, value);
    }

    let client = Client::builder()
        .timeout(timeout)
        .default_headers(headers)
        .build()?;
    let response = client.get(&req.url).send()?;
    let status = response.status();
    let body: Value = response.json().unwrap_or(Value::Null);
    if !status.is_success() {
        return Ok(BalanceSnapshot::unknown(format!(
            "balance endpoint returned {status}"
        )));
    }
    Ok(extract_balance(&body))
}

// ----- token_plan support (MiniMax / Kimi / Zhipu / etc.) -----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenPlanProvider {
    MiniMax,
    Zhipu,
}

impl TokenPlanProvider {
    /// Key used inside CC Switch's `codingPlanProvider` field.
    pub fn as_str(self) -> &'static str {
        match self {
            TokenPlanProvider::MiniMax => "minimax",
            TokenPlanProvider::Zhipu => "zhipu",
        }
    }

    /// Inverse of `as_str`; case-insensitive.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "minimax" => Some(TokenPlanProvider::MiniMax),
            "zhipu" => Some(TokenPlanProvider::Zhipu),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TokenPlanRequest {
    pub provider: TokenPlanProvider,
    pub url: String,
    pub api_key: String,
}

/// Return Some(request) when the script encodes a token_plan query that we
/// know how to dispatch. Caller must still pass it through `query_token_plan`
/// to perform the HTTP call.
pub fn try_token_plan_request(
    script: &UsageScript,
    settings_config: Option<&str>,
) -> Option<TokenPlanRequest> {
    if !script.enabled {
        return None;
    }
    try_token_plan_request_unchecked(script, settings_config)
}

/// Same as `try_token_plan_request` but ignores the script's `enabled`
/// flag. CC Switch only uses that flag to decide whether *it* polls the
/// endpoint in the background; a one-shot CLI that the user invoked on
/// purpose should still query.
pub fn try_token_plan_request_unchecked(
    script: &UsageScript,
    settings_config: Option<&str>,
) -> Option<TokenPlanRequest> {
    if script.template_type.as_deref() != Some("token_plan") {
        return None;
    }
    let provider = TokenPlanProvider::parse(script.coding_plan_provider.as_deref()?)?;
    let (_, url) = token_plan_target(provider.as_str(), settings_config)?;

    // Prefer explicit apiKey on the script; otherwise fish one out of the
    // provider's settings_config (env.ANTHROPIC_AUTH_TOKEN, auth.OPENAI_API_KEY, ...)
    let api_key = script
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| settings_api_key(settings_config))?;

    Some(TokenPlanRequest {
        provider,
        url,
        api_key,
    })
}

/// Build a token_plan request for a provider that carries no `usage_script`
/// (for example pi providers recognised only by their `baseUrl`). Returns
/// `None` when no API key is available in `settings_config`.
pub fn token_plan_request_for(
    provider: TokenPlanProvider,
    settings_config: Option<&str>,
) -> Option<TokenPlanRequest> {
    let (_, url) = token_plan_target(provider.as_str(), settings_config)?;
    let api_key = settings_api_key(settings_config)?;
    Some(TokenPlanRequest {
        provider,
        url,
        api_key,
    })
}

fn token_plan_target(
    provider: &str,
    settings_config: Option<&str>,
) -> Option<(TokenPlanProvider, String)> {
    match provider {
        "minimax" => Some((
            TokenPlanProvider::MiniMax,
            "https://api.minimaxi.com/v1/api/openplatform/coding_plan/remains".to_string(),
        )),
        "zhipu" => {
            // 智谱国内外共用同一 quota 接口与响应结构，域名跟随该 provider
            // 实际配置的推理 base_url（cc-switch 同款做法）：配置里出现
            // z.ai 走 api.z.ai，否则默认国内 open.bigmodel.cn。
            let cfg = settings_config.unwrap_or("").to_ascii_lowercase();
            let host = if cfg.contains("z.ai") {
                "https://api.z.ai"
            } else {
                "https://open.bigmodel.cn"
            };
            Some((
                TokenPlanProvider::Zhipu,
                format!("{host}/api/monitor/usage/quota/limit"),
            ))
        }
        _ => None,
    }
}

/// Pull an API key out of CC Switch's `providers.settings_config` JSON blob.
/// We need it for token_plan queries that don't carry their own key, and for
/// deduping provider rows that share the same billing credential.
pub fn settings_api_key(settings_config: Option<&str>) -> Option<String> {
    let raw = settings_config?;
    let v: Value = serde_json::from_str(raw).ok()?;
    for pointer in [
        "/env/ANTHROPIC_AUTH_TOKEN",
        "/env/ANTHROPIC_API_KEY",
        "/auth/OPENAI_API_KEY",
        "/env/OPENAI_API_KEY",
        "/apiKey",
    ] {
        if let Some(s) = v.pointer(pointer).and_then(|x| x.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

// ----- chatgpt_subscription support (Codex ChatGPT Plus/Pro) -----

/// OAuth tokens pulled out of `provider.settings_config.auth.tokens`. The
/// provider record is the single source of truth: CC Switch refreshes these
/// for us and writes the latest access_token back into the same field, so
/// we never touch `~/.codex/auth.json` or `codex_oauth_auth.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatGptTokens {
    pub access_token: String,
    pub chatgpt_account_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatGptSubscriptionRequest {
    pub url: String,
    pub access_token: String,
    pub chatgpt_account_id: String,
}

/// Pull the ChatGPT OAuth token bundle out of CC Switch's
/// `settings_config.auth` blob (Codex-shaped JSON). Returns None when the
/// provider is not a ChatGPT subscription login — empty `auth: {}`,
/// API-key logins, and missing fields all fall through cleanly.
///
/// As a fallback, also reads `~/.codex/auth.json` so the built-in
/// `codex-official` provider (which writes `settings_config.auth = {}`
/// in CC Switch's DB) still resolves to a live ChatGPT login via the
/// file Codex CLI itself maintains.
pub fn extract_chatgpt_tokens(settings_config: Option<&str>) -> Option<ChatGptTokens> {
    if let Some(t) = extract_chatgpt_tokens_from_settings(settings_config) {
        return Some(t);
    }
    extract_chatgpt_tokens_from_codex_cli()
}

/// Pure settings_config-only extractor. No disk access — used in tests
/// so they don't accidentally pick up tokens from the developer's
/// `~/.codex/auth.json`.
pub(crate) fn extract_chatgpt_tokens_from_settings(
    settings_config: Option<&str>,
) -> Option<ChatGptTokens> {
    let raw = settings_config?;
    let v: Value = serde_json::from_str(raw).ok()?;
    let auth_mode = v.pointer("/auth_mode").and_then(|x| x.as_str());
    if auth_mode != Some("chatgpt") {
        return None;
    }
    let access_token = v
        .pointer("/tokens/access_token")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let chatgpt_account_id = v
        .pointer("/tokens/account_id")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    Some(ChatGptTokens {
        access_token,
        chatgpt_account_id,
    })
}

fn extract_chatgpt_tokens_from_codex_cli() -> Option<ChatGptTokens> {
    let home = dirs::home_dir()?;
    extract_chatgpt_tokens_from_codex_cli_file(&home.join(".codex").join("auth.json"))
}

/// Reads the Codex CLI `auth.json` from an explicit path. Pure disk read
/// with no home-directory lookup, so tests can point it at a synthetic file
/// instead of touching the developer's real `~/.codex/auth.json`.
pub fn extract_chatgpt_tokens_from_codex_cli_file(path: &Path) -> Option<ChatGptTokens> {
    let raw = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let auth_mode = v.get("auth_mode").and_then(|x| x.as_str());
    if auth_mode != Some("chatgpt") {
        return None;
    }
    let access_token = v
        .pointer("/tokens/access_token")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let chatgpt_account_id = v
        .pointer("/tokens/account_id")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    Some(ChatGptTokens {
        access_token,
        chatgpt_account_id,
    })
}

/// Build a wham/usage request from a ChatGPT-tokenized provider.
/// Returns None when the provider does not carry a ChatGPT OAuth login.
pub fn try_chatgpt_subscription_request(
    settings_config: Option<&str>,
) -> Option<ChatGptSubscriptionRequest> {
    let tokens = extract_chatgpt_tokens(settings_config)?;
    Some(ChatGptSubscriptionRequest {
        url: "https://chatgpt.com/backend-api/wham/usage".to_string(),
        access_token: tokens.access_token,
        chatgpt_account_id: tokens.chatgpt_account_id,
    })
}

pub fn query_chatgpt_subscription(req: &ChatGptSubscriptionRequest) -> Result<BalanceSnapshot> {
    query_chatgpt_subscription_with_timeout(req, Duration::from_secs(15))
}

/// `query_chatgpt_subscription` with an explicit HTTP timeout.
pub fn query_chatgpt_subscription_with_timeout(
    req: &ChatGptSubscriptionRequest,
    timeout: Duration,
) -> Result<BalanceSnapshot> {
    let client = Client::builder()
        .timeout(timeout)
        .build()
        .context("failed to build HTTP client for chatgpt wham/usage")?;
    let resp = client
        .get(&req.url)
        .header("Authorization", format!("Bearer {}", req.access_token))
        .header("ChatGPT-Account-Id", &req.chatgpt_account_id)
        .header("Accept", "application/json")
        .header("Origin", "https://chatgpt.com")
        .header("Referer", "https://chatgpt.com/")
        .send()
        .context("chatgpt wham/usage HTTP request failed")?;
    let status = resp.status();
    let body: Value = resp.json().unwrap_or(Value::Null);
    if !status.is_success() {
        return Ok(BalanceSnapshot::unknown(format!(
            "chatgpt wham/usage returned {status}"
        )));
    }
    Ok(parse_wham_usage_response(&body))
}

/// Parse `chatgpt.com/backend-api/wham/usage` responses.
///
/// Three shapes have been observed in the wild:
///   * Legacy: `{rate_limit: {five_hour: {percent_left, reset_time_ms},
///                              weekly:    {percent_left, reset_time_ms}}}`
///   * Current primary+secondary: `{rate_limit: {primary_window:
///                       {used_percent, reset_at, limit_window_seconds},
///                              secondary_window: {...}}}`
///   * Team plans: only `primary_window` (with `limit_window_seconds=604800`)
///     is present, classified as the weekly window by duration.
///
/// Windows are classified by `limit_window_seconds` (`>= 172800` ⇒ weekly)
/// rather than by positional slot, so a lone 7-day `primary_window` lands
/// in the weekly bucket instead of being mislabeled five-hour.
///
/// We prefer the five-hour window when present (it's the "how much can I
/// use right now" signal), falling back to weekly if absent.
/// We prefer the five-hour window when present (it's the "how much can I
/// use right now" signal), with the weekly window attached as `secondary`
/// for the side-by-side display; a lone weekly window (team plans) keeps
/// the "%/w" single-window rendering.
pub fn parse_wham_usage_response(body: &Value) -> BalanceSnapshot {
    let rate_limit = body
        .get("rate_limit")
        .or_else(|| body.get("rate_limits"))
        .unwrap_or(&Value::Null);

    // Walk the alias families; pick the first present object.
    let primary = first_present_window(rate_limit, &["primary_window", "primary", "five_hour"]);
    let secondary =
        first_present_window(rate_limit, &["secondary_window", "secondary", "weekly"]);

    // Re-classify each window by `limit_window_seconds`. A window without
    // that field keeps the positional slot it arrived in.
    let (five_hour, weekly) = classify_windows(primary, secondary);

    // Main = 5-hour window when present; weekly becomes the secondary.
    let subscription = subscription_from_wham_plan_type(body);
    let Some(window) = five_hour.clone().or_else(|| weekly.clone()) else {
        let mut snapshot = BalanceSnapshot::unknown("no rate-limit windows present");
        // The plan tier is known even when no window parsed.
        snapshot.subscription = subscription;
        return snapshot;
    };
    let secondary_window = if window.window_kind() == WindowKind::FiveHour {
        weekly
    } else {
        None
    };

    let remaining = window.percent_remaining();
    // 额度吃满（remaining 0）不再折叠成 "unknown"：红色 0% + 重置倒计时
    // 比凭空消失更有信息量（用户看到 "--" 反而不知道为什么）。

    let next_reset = window.reset_seconds();
    let unit = if window.window_kind() == WindowKind::FiveHour {
        "%"
    } else {
        "%/w"
    };

    BalanceSnapshot {
        remaining: Some(remaining.clamp(0.0, 100.0)),
        unit: unit.to_string(),
        valid: true,
        message: None,
        next_reset_in_secs: next_reset,
        secondary: secondary_window.map(|w| SecondaryBalance {
            remaining: w.percent_remaining().clamp(0.0, 100.0),
            unit: "%".to_string(),
            next_reset_in_secs: w.reset_seconds(),
        }),
        main_is_weekly: window.window_kind() == WindowKind::Weekly,
        subscription,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowKind {
    FiveHour,
    Weekly,
    Unknown,
}

#[derive(Debug, Clone)]
struct RateWindow {
    raw: Value,
    kind: WindowKind,
}

impl RateWindow {
    fn percent_remaining(&self) -> f64 {
        // wham/usage carries `used_percent` / `usedPercent` (the share of
        // the window already consumed, 0–100) and — on legacy payloads —
        // `percent_left` (the share left). For our overlay the
        // remaining percentage is what the user cares about, so we
        // always normalize to remaining:
        //   * `percent_left`          -> identity (already remaining)
        //   * `used_percent` / `usedPercent` -> 100 − used
        if let Some(p) = self
            .raw
            .get("percent_left")
            .and_then(parse_f64_loose)
        {
            return p;
        }
        let used = self
            .raw
            .get("used_percent")
            .or_else(|| self.raw.get("usedPercent"))
            .and_then(parse_f64_loose)
            .unwrap_or(0.0);
        100.0 - used
    }

    fn reset_seconds(&self) -> Option<u64> {
        // wham/usage carries the wall-clock instant the window resets,
        // not a duration. We always normalize to *seconds until reset*
        // (`reset_at - now`) so downstream consumers can pass the value
        // straight into `format_duration_xhxxm`.
        //
        // Field priority: reset_time_ms (ms) -> resetsAt (RFC3339 string)
        // -> reset_at (unix seconds integer or string). The latter two
        // come back as absolute timestamps, so we subtract `now`.
        let now = chrono::Utc::now().timestamp() as f64;
        let as_duration = |t: f64| -> u64 { (t - now).max(0.0) as u64 };

        if let Some(ms) = self.raw.get("reset_time_ms").and_then(parse_f64_loose) {
            return Some((ms / 1000.0).max(0.0) as u64); // already a duration
        }
        if let Some(s) = self.raw.get("resetsAt").and_then(parse_f64_loose) {
            return Some(as_duration(s));
        }
        if let Some(v) = self.raw.get("reset_at") {
            if let Some(s) = v.as_f64().or_else(|| v.as_i64().map(|x| x as f64)) {
                return Some(as_duration(s));
            }
            if let Some(s) = v.as_str() {
                if let Some(secs) = parse_rfc3339_to_unix_seconds(s) {
                    return Some(as_duration(secs as f64));
                }
            }
        }
        None
    }

    fn window_kind(&self) -> WindowKind {
        self.kind
    }
}

fn first_present_window<'a>(rate_limit: &'a Value, aliases: &[&str]) -> Option<RateWindow> {
    for alias in aliases {
        if let Some(v) = rate_limit.get(*alias) {
            if v.is_object() {
                return Some(RateWindow {
                    raw: v.clone(),
                    kind: WindowKind::Unknown,
                });
            }
        }
    }
    None
}

/// Re-classify each window by its `limit_window_seconds`. A window with
/// `>= 172800` seconds (2 days) is the weekly window; anything shorter is
/// the five-hour window. A window without `limit_window_seconds` keeps the
/// positional slot it arrived in.
///
/// After classification, lone `primary` windows carrying weekly duration
/// are swapped into the weekly slot (and likewise lone `secondary` windows
/// carrying 5h duration into the 5h slot), so the parser only has to
/// pick `five_hour.or(weekly)` regardless of which positional slot the
/// data arrived in.
fn classify_windows(
    primary: Option<RateWindow>,
    secondary: Option<RateWindow>,
) -> (Option<RateWindow>, Option<RateWindow>) {
    let primary = primary.map(set_kind_from_window);
    let secondary = secondary.map(set_kind_from_window);

    match (primary, secondary) {
        (Some(p), None) if p.kind == WindowKind::Weekly => (None, Some(p)),
        (None, Some(s)) if s.kind == WindowKind::FiveHour => (Some(s), None),
        (p, s) => (p, s),
    }
}

fn set_kind_from_window(mut window: RateWindow) -> RateWindow {
    window.kind = match window.raw.get("limit_window_seconds").and_then(parse_f64_loose) {
        Some(secs) if secs >= 172_800.0 => WindowKind::Weekly,
        Some(secs) if secs > 0.0 => WindowKind::FiveHour,
        _ => window.kind,
    };
    window
}

fn parse_rfc3339_to_unix_seconds(s: &str) -> Option<u64> {
    // Cheap RFC3339 parser: accept "YYYY-MM-DDTHH:MM:SS[.fff][Z|+HH:MM]".
    // Avoids pulling in chrono here just for one timestamp field; chrono is
    // already a dep so this could be swapped later if more parsing is needed.
    use chrono::DateTime;
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp().max(0) as u64)
}

pub fn query_token_plan(req: &TokenPlanRequest) -> Result<BalanceSnapshot> {
    query_token_plan_with_timeout(req, Duration::from_secs(15))
}

/// `query_token_plan` with an explicit HTTP timeout.
pub fn query_token_plan_with_timeout(
    req: &TokenPlanRequest,
    timeout: Duration,
) -> Result<BalanceSnapshot> {
    let client = Client::builder()
        .timeout(timeout)
        .build()
        .context("failed to build HTTP client for token_plan query")?;
    // MiniMax expects a Bearer token; Zhipu's quota endpoint wants the raw
    // API key in the Authorization header with no Bearer prefix (mirrors
    // cc-switch's coding_plan.rs).
    let auth_value = match req.provider {
        TokenPlanProvider::MiniMax => format!("Bearer {}", req.api_key),
        TokenPlanProvider::Zhipu => req.api_key.clone(),
    };
    let resp = client
        .get(&req.url)
        .header("Authorization", auth_value)
        .header("Content-Type", "application/json")
        .send()
        .context("token_plan HTTP request failed")?;
    let status = resp.status();
    let body: Value = resp.json().unwrap_or(Value::Null);
    if !status.is_success() {
        return Ok(BalanceSnapshot::unknown(format!(
            "token_plan endpoint returned {status}"
        )));
    }
    Ok(parse_token_plan_response(req.provider, &body))
}

pub fn parse_token_plan_response(
    provider: TokenPlanProvider,
    body: &Value,
) -> BalanceSnapshot {
    match provider {
        TokenPlanProvider::MiniMax => parse_minimax_response(body),
        TokenPlanProvider::Zhipu => parse_zhipu_response(body),
    }
}
/// Parse MiniMax /v1/api/openplatform/coding_plan/remains responses.
///
/// Returns the "general" model's 5-hour window as `remaining = percent` and
/// `unit = "%"`. Weekly tier is intentionally omitted (matches CC Switch's
/// parse_minimax_tiers which skips status != 1).
fn parse_minimax_response(body: &Value) -> BalanceSnapshot {
    let Some(items) = body.get("model_remains").and_then(|v| v.as_array()) else {
        return BalanceSnapshot::unknown("missing model_remains in token_plan response");
    };
    let Some(general) = items.iter().find(|item| {
        item.get("model_name").and_then(|v| v.as_str()) == Some("general")
    }) else {
        return BalanceSnapshot::unknown("no 'general' model in token_plan response");
    };
    // 5-hour window: status==1 means active plan. Without it the percent is
    // forced to 100 by the upstream, so showing 0% used would be misleading.
    let interval_status = general
        .get("current_interval_status")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if interval_status != 1 {
        return BalanceSnapshot {
            remaining: None,
            unit: String::new(),
            valid: false,
            message: Some("coding plan inactive".to_string()),
            next_reset_in_secs: None,
            secondary: None,
            main_is_weekly: false,
            // The endpoint answered, but reports no active plan window.
            subscription: Subscription::vendor_api(Some(false), None),
        };
    }
    let remaining_percent = general
        .get("current_interval_remaining_percent")
        .and_then(parse_f64_loose)
        .unwrap_or(0.0);
    // Clamp 0..=100 so a misbehaving upstream can't render nonsense.
    let remaining = remaining_percent.clamp(0.0, 100.0);
    // MiniMax returns remains_time in milliseconds; clamp to non-negative.
    let next_reset_in_secs = general
        .get("remains_time")
        .and_then(parse_f64_loose)
        .map(|ms| (ms / 1000.0).max(0.0) as u64);
    // 周窗仅在激活（current_weekly_status == 1）时作为 secondary 并排显示；
    // 未激活套餐该字段恒为 100%，展示出来有误导性。
    let secondary = if general.get("current_weekly_status").and_then(|v| v.as_i64()) == Some(1) {
        general
            .get("current_weekly_remaining_percent")
            .and_then(parse_f64_loose)
            .map(|p| SecondaryBalance {
                remaining: p.clamp(0.0, 100.0),
                unit: "%".to_string(),
                next_reset_in_secs: general
                    .get("weekly_end_time")
                    .and_then(parse_f64_loose)
                    .map(|ms| (ms / 1000.0).max(0.0) as u64),
            })
    } else {
        None
    };
    BalanceSnapshot {
        remaining: Some(remaining),
        unit: "%".to_string(),
        valid: true,
        message: None,
        next_reset_in_secs,
        secondary,
        main_is_weekly: false,
        // The coding-plan endpoint reports windows but no plan name.
        subscription: Subscription::vendor_api(Some(true), None),
    }
}

fn parse_f64_loose(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// Parse Zhipu GLM `{open.bigmodel.cn|api.z.ai}/api/monitor/usage/quota/limit`
/// responses (same shape on both hosts, mirroring cc-switch's coding_plan.rs).
///
/// `data.limits[]` carries the quota windows:
///   * `type: "TOKENS_LIMIT"` (also accept `CREDIT_LIMIT`)
///   * `unit: 3` → 5-hour rolling window, `unit: 6` → weekly window
///   * `percentage` is *used* percent → remaining = 100 − percentage
///   * `nextResetTime` is an absolute unix-ms timestamp
///
/// `data.level` (observed: `"max"`, `"pro"`) names the coding-plan tier
/// and becomes `subscription.tier`.
///
/// We prefer the 5-hour window (the binding constraint for coding usage)
/// and fall back to weekly, consistent with the MiniMax parser.
fn parse_zhipu_response(body: &Value) -> BalanceSnapshot {
    if body.get("success").and_then(|v| v.as_bool()) == Some(false) {
        let msg = body
            .get("msg")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        return BalanceSnapshot::unknown(format!("zhipu quota error: {msg}"));
    }
    let Some(limits) = body
        .pointer("/data/limits")
        .and_then(|v| v.as_array())
    else {
        return BalanceSnapshot::unknown("missing data.limits in zhipu quota response");
    };

    let mut five_hour: Option<(f64, Option<f64>)> = None;
    let mut weekly: Option<(f64, Option<f64>)> = None;
    let mut unclassified: Vec<(f64, Option<f64>)> = Vec::new();
    for item in limits {
        let typ = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if !(typ.eq_ignore_ascii_case("TOKENS_LIMIT")
            || typ.eq_ignore_ascii_case("CREDIT_LIMIT"))
        {
            continue;
        }
        let used = item
            .get("percentage")
            .and_then(parse_f64_loose)
            .unwrap_or(0.0);
        let reset_ms = item.get("nextResetTime").and_then(parse_f64_loose);
        match item.get("unit").and_then(|v| v.as_i64()) {
            Some(3) if five_hour.is_none() => five_hour = Some((used, reset_ms)),
            Some(6) if weekly.is_none() => weekly = Some((used, reset_ms)),
            _ => unclassified.push((used, reset_ms)),
        }
    }
    // `unit` missing/unrecognized → fill slots by earliest reset, but a
    // window with no reset time goes first (the 5h bucket can sit at 0%
    // with no reset scheduled; same heuristic as cc-switch #3036).
    unclassified.sort_by_key(|(_, reset)| (reset.is_none(), (reset.unwrap_or(0.0)) as i64));
    for entry in unclassified {
        if five_hour.is_none() {
            five_hour = Some(entry);
        } else if weekly.is_none() {
            weekly = Some(entry);
        }
    }

    // Main = 5-hour window (the binding constraint); weekly rides along as
    // the secondary for the side-by-side display. If 5h is absent, weekly
    // becomes the main and there is no secondary.
    let main_is_five_hour = five_hour.is_some();
    let weekly_slot = weekly.take();
    let Some((used_percent, reset_ms)) = five_hour.or(weekly_slot) else {
        return BalanceSnapshot::unknown("no TOKENS_LIMIT windows in zhipu quota response");
    };
    let remaining = (100.0 - used_percent).clamp(0.0, 100.0);
    let next_reset_in_secs = reset_ms.map(|ms| {
        let now_ms = chrono::Utc::now().timestamp_millis() as f64;
        ((ms - now_ms) / 1000.0).max(0.0) as u64
    });
    let secondary = if main_is_five_hour {
        weekly_slot.map(|(weekly_used, weekly_reset)| SecondaryBalance {
            remaining: (100.0 - weekly_used).clamp(0.0, 100.0),
            unit: "%".to_string(),
            next_reset_in_secs: weekly_reset.map(|ms| {
                let now_ms = chrono::Utc::now().timestamp_millis() as f64;
                ((ms - now_ms) / 1000.0).max(0.0) as u64
            }),
        })
    } else {
        None
    };
    BalanceSnapshot {
        remaining: Some(remaining),
        unit: "%".to_string(),
        valid: true,
        message: None,
        next_reset_in_secs,
        secondary,
        main_is_weekly: !main_is_five_hour,
        // An answered quota query means an active coding plan; `data.level`
        // names the tier when present.
        subscription: Subscription::vendor_api(
            Some(true),
            body.pointer("/data/level").and_then(Value::as_str).and_then(normalize_tier),
        ),
    }
}

/// Subscription-capability probe that never touches `~/.codex/auth.json`.
///
/// The disk fallback inside `extract_chatgpt_tokens` is correct when actually
/// *querying* a provider, but wrong for listing/labeling: on any machine with
/// a Codex CLI login, every provider would advertise ChatGPT. Managed
/// `codex-official` rows carry an empty `settings_config.auth`, so we also
/// accept `meta.providerType == "codex_oauth"` (with its authBinding).
pub fn is_chatgpt_subscription_record(settings_config: Option<&str>, meta: &Value) -> bool {
    if extract_chatgpt_tokens_from_settings(settings_config).is_some() {
        return true;
    }
    meta.get("providerType").and_then(|v| v.as_str()) == Some("codex_oauth")
        || meta
            .pointer("/authBinding/authProvider")
            .and_then(|v| v.as_str())
            == Some("codex_oauth")
}

pub fn extract_balance(value: &Value) -> BalanceSnapshot {
    let data = value.get("data").unwrap_or(value);
    let remaining = first_number(data, &["remaining", "balance", "quota_remaining"])
        .or_else(|| {
            data.get("quota")
                .and_then(|q| first_number(q, &["remaining", "balance"]))
        })
        .or_else(|| first_number(data, &["quota"]).map(normalize_quota));
    let unit = first_string(data, &["unit", "currency"])
        .or_else(|| {
            data.get("quota")
                .and_then(|q| first_string(q, &["unit", "currency"]))
        })
        .unwrap_or_else(|| "USD".to_string());
    let valid = first_bool(data, &["is_active", "isValid", "valid"]).unwrap_or(true);

    BalanceSnapshot {
        remaining,
        unit,
        valid,
        message: None,
        next_reset_in_secs: None,
        secondary: None,
        main_is_weekly: false,
        // Generic `/v1/usage` endpoints say nothing about subscriptions;
        // the api_key kind default is applied by `resolve_subscription`.
        subscription: Subscription::UNKNOWN,
    }
}

fn normalize_quota(value: f64) -> f64 {
    if value.abs() > 100_000.0 {
        value / 500_000.0
    } else {
        value
    }
}

fn infer_endpoint(code: &str) -> Option<String> {
    let marker = "{{baseUrl}}";
    let idx = code.find(marker)?;
    let rest = &code[idx + marker.len()..];
    let quote_idx = rest.find(['"', '\'', '`']).unwrap_or(rest.len());
    let endpoint = &rest[..quote_idx];
    if endpoint.starts_with('/') {
        Some(endpoint.to_string())
    } else {
        None
    }
}

fn first_number(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .filter_map(|key| value.get(*key))
        .find_map(|v| match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.parse().ok(),
            _ => None,
        })
}

fn first_string(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| value.get(*key))
        .find_map(|v| match v {
            Value::String(s) => Some(s.clone()),
            _ => None,
        })
}

fn first_bool(value: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .filter_map(|key| value.get(*key))
        .find_map(|v| match v {
            Value::Bool(b) => Some(*b),
            _ => None,
        })
}

fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization" | "x-api-key" | "api-key" | "new-api-key"
    )
}


#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

        #[test]
        fn detects_token_plan_request_for_minimax() {
            let script: UsageScript = serde_json::from_value(json!({
                "enabled": true,
                "templateType": "token_plan",
                "codingPlanProvider": "minimax",
                "baseUrl": null,
                "apiKey": null
            }))
            .unwrap();
            let settings = r#"{"auth":{"OPENAI_API_KEY":"settings-key"}}"#;
            let req = try_token_plan_request(&script, Some(settings)).unwrap();
            assert_eq!(req.api_key, "settings-key");
            assert!(req.url.contains("/coding_plan/remains"));
        }

        #[test]
        fn token_plan_script_api_key_wins_over_settings() {
            let script: UsageScript = serde_json::from_value(json!({
                "enabled": true,
                "templateType": "token_plan",
                "codingPlanProvider": "minimax",
                "apiKey": "explicit-key"
            }))
            .unwrap();
            let settings = r#"{"auth":{"OPENAI_API_KEY":"settings-key"}}"#;
            let req = try_token_plan_request(&script, Some(settings)).unwrap();
            assert_eq!(req.api_key, "explicit-key");
        }

        #[test]
        fn token_plan_skipped_when_disabled() {
            let script: UsageScript = serde_json::from_value(json!({
                "enabled": false,
                "templateType": "token_plan",
                "codingPlanProvider": "minimax"
            }))
            .unwrap();
            assert!(try_token_plan_request(&script, None).is_none());
        }

        #[test]
        fn token_plan_skipped_for_unknown_provider() {
            let script: UsageScript = serde_json::from_value(json!({
                "enabled": true,
                "templateType": "token_plan",
                "codingPlanProvider": "made-up-provider"
            }))
            .unwrap();
            assert!(try_token_plan_request(&script, None).is_none());
        }

        #[test]
        fn parses_minimax_response_with_active_5h_window() {
            let body = json!({
                "model_remains": [{
                    "model_name": "general",
                    "current_interval_status": 1,
                    "current_interval_remaining_percent": 84.0,
                    "current_weekly_status": 3,
                    "current_weekly_remaining_percent": 100.0
                }]
            });
            let snap = parse_token_plan_response(TokenPlanProvider::MiniMax, &body);
            assert_eq!(snap.remaining, Some(84.0));
            assert_eq!(snap.unit, "%");
            assert!(snap.valid);
        }

        #[test]
        fn parses_minimax_response_with_inactive_5h_window() {
            let body = json!({
                "model_remains": [{
                    "model_name": "general",
                    "current_interval_status": 0,
                    "current_interval_remaining_percent": 0.0
                }]
            });
            let snap = parse_token_plan_response(TokenPlanProvider::MiniMax, &body);
            assert!(!snap.valid);
            assert!(snap.remaining.is_none());
        }

        #[test]
        fn parses_minimax_response_ignores_video_tier() {
            let body = json!({
                "model_remains": [
                    {"model_name": "video", "current_interval_status": 1, "current_interval_remaining_percent": 50.0},
                    {"model_name": "general", "current_interval_status": 1, "current_interval_remaining_percent": 75.0}
                ]
            });
            let snap = parse_token_plan_response(TokenPlanProvider::MiniMax, &body);
            assert_eq!(snap.remaining, Some(75.0));
        }

        #[test]
        fn parses_minimax_response_missing_general_returns_unknown() {
            let body = json!({
                "model_remains": [
                    {"model_name": "video", "current_interval_status": 1, "current_interval_remaining_percent": 50.0}
                ]
            });
            let snap = parse_token_plan_response(TokenPlanProvider::MiniMax, &body);
            assert!(!snap.valid);
            assert!(snap.remaining.is_none());
        }

    #[test]
    fn builds_codex_usage_request_from_usage_script() {
        let script: UsageScript = serde_json::from_value(json!({
            "enabled": true,
            "baseUrl": "https://api.example.test",
            "apiKey": "TEST_SECRET",
            "timeout": 7,
            "code": "({ request: { url: \"{{baseUrl}}/v1/usage\", method: \"GET\" } })"
        }))
        .unwrap();

        let req = build_balance_request(&script).unwrap();

        assert_eq!(req.url, "https://api.example.test/v1/usage");
        assert_eq!(req.timeout_secs, 7);
        assert!(req
            .redacted_headers()
            .iter()
            .any(|(k, v)| k == "Authorization" && v.starts_with("<redacted")));
    }

    #[test]
    fn extracts_remaining_from_common_response_shapes() {
        let direct = extract_balance(&json!({"remaining": "12.5", "unit": "CNY"}));
        let nested = extract_balance(&json!({"quota": {"remaining": 7.0, "unit": "USD"}}));
        let normalized =
            extract_balance(&json!({"data": {"quota": 8_863_627, "used_quota": 77_136_373}}));

        assert_eq!(direct.remaining, Some(12.5));
        assert_eq!(direct.unit, "CNY");
        assert_eq!(nested.remaining, Some(7.0));
        assert_eq!(normalized.remaining, Some(17.727254));
    }

    #[test]
    fn extract_chatgpt_tokens_from_settings_skips_api_key_mode() {
        // Tests against the deterministic inner function so the
        // developer's `~/.codex/auth.json` (if any) doesn't poison the
        // assertions. The disk fallback is exercised separately.

        let raw = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"abc","account_id":"ws_1"}}"#;
        match extract_chatgpt_tokens_from_settings(Some(raw)) {
            Some(t) => {
                assert_eq!(t.access_token, "abc");
                assert_eq!(t.chatgpt_account_id, "ws_1");
            }
            None => panic!("expected Some(ChatGptTokens) for chatgpt auth_mode"),
        }

        // API-key mode must be skipped even if tokens are present.
        let api = r#"{"auth_mode":"api_key","tokens":{"access_token":"abc","account_id":"x"}}"#;
        assert!(extract_chatgpt_tokens_from_settings(Some(api)).is_none());

        // Empty auth must be skipped.
        let empty = r#"{"auth":{}}"#;
        assert!(extract_chatgpt_tokens_from_settings(Some(empty)).is_none());

        // Missing access_token / account_id must be skipped.
        let half = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"abc"}}"#;
        assert!(extract_chatgpt_tokens_from_settings(Some(half)).is_none());

        // None input.
        assert!(extract_chatgpt_tokens_from_settings(None).is_none());
    }

    #[test]
    fn extract_chatgpt_tokens_from_codex_cli_file_reads_synthetic_auth_json() {
        // Exercises the Codex CLI fallback parser against a synthetic file in a
        // temp dir, never the developer's real ~/.codex/auth.json.
        let dir = tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");

        // Missing file → None.
        assert!(extract_chatgpt_tokens_from_codex_cli_file(&auth_path).is_none());

        // ChatGPT login → tokens.
        std::fs::write(
            &auth_path,
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"abc","account_id":"ws_1"}}"#,
        )
        .unwrap();
        let tokens = extract_chatgpt_tokens_from_codex_cli_file(&auth_path)
            .expect("expected tokens from synthetic auth.json");
        assert_eq!(tokens.access_token, "abc");
        assert_eq!(tokens.chatgpt_account_id, "ws_1");

        // API-key login → None.
        std::fs::write(
            &auth_path,
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-test"}"#,
        )
        .unwrap();
        assert!(extract_chatgpt_tokens_from_codex_cli_file(&auth_path).is_none());

        // Malformed JSON → None.
        std::fs::write(&auth_path, "{not json").unwrap();
        assert!(extract_chatgpt_tokens_from_codex_cli_file(&auth_path).is_none());
    }

    #[test]
    fn try_chatgpt_subscription_builds_wham_request() {
        let raw = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"abc","account_id":"ws_1"}}"#;
        match try_chatgpt_subscription_request(Some(raw)) {
            Some(req) => {
                assert!(req.url.contains("chatgpt.com/backend-api/wham/usage"));
                assert_eq!(req.access_token, "abc");
                assert_eq!(req.chatgpt_account_id, "ws_1");
            }
            None => panic!("expected Some(ChatGptSubscriptionRequest)"),
        }
    }

    #[test]
    fn parses_wham_legacy_two_window_shape() {
        let body = json!({
            "plan_type": "plus",
            "rate_limit": {
                "five_hour": {
                    "percent_left": 73.4,
                    "reset_time_ms": 1_716_393_600_000_i64,
                    "limit_window_seconds": 18000
                },
                "weekly": {
                    "percent_left": 87.1,
                    "reset_time_ms": 1_716_998_400_000_i64,
                    "limit_window_seconds": 604800
                }
            }
        });
        let snap = parse_wham_usage_response(&body);
        assert!(snap.valid);
        // Main = 5-hour window (percent_left 73.4); weekly rides along as
        // the side-by-side secondary.
        assert_eq!(snap.remaining, Some(73.4));
        assert_eq!(snap.unit, "%");
        assert_eq!(snap.next_reset_in_secs, Some(1_716_393_600));
        let weekly = snap.secondary.expect("weekly secondary");
        assert_eq!(weekly.remaining, 87.1);
        assert_eq!(weekly.unit, "%");
        assert_eq!(weekly.next_reset_in_secs, Some(1_716_998_400));
    }

    #[test]
    fn parses_wham_current_two_window_shape() {
        // Anchor `reset_at` to `now` so the test stays deterministic
        // across timezones / clock skew — the parser subtracts `now` from
        // the wall-clock instant, so we need the timestamps in the future.
        let now = chrono::Utc::now().timestamp();
        let primary_reset_at = now + 18_000; // 5h window
        let secondary_reset_at = now + 604_800; // 7d window
        let body = json!({
            "plan_type": "team",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 1,
                    "limit_window_seconds": 18000,
                    "reset_at": primary_reset_at
                },
                "secondary_window": {
                    "used_percent": 0,
                    "limit_window_seconds": 604800,
                    "reset_at": secondary_reset_at
                }
            }
        });
        let snap = parse_wham_usage_response(&body);
        assert!(snap.valid);
        // Main = five-hour (used_percent 1 → remaining 99); the weekly
        // window (used_percent 0 → remaining 100) is the side-by-side
        // secondary.
        assert_eq!(snap.remaining, Some(99.0));
        assert_eq!(snap.unit, "%");
        assert_eq!(snap.next_reset_in_secs, Some(18_000));
        let weekly = snap.secondary.expect("weekly secondary");
        assert_eq!(weekly.remaining, 100.0);
        assert_eq!(weekly.next_reset_in_secs, Some(604_800));
    }

    #[test]
    fn parses_wham_team_plan_single_weekly_primary_window() {
        // Team plan on 2026-07-22: only a 7-day window arrives under primary.
        // The classifier must route it to weekly, not mislabel it as five-hour.
        let now = chrono::Utc::now().timestamp();
        let reset_at = now + 604_800; // 7d in the future
        let body = json!({
            "plan_type": "team",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 1,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 498833,
                    "reset_at": reset_at
                },
                "secondary_window": null
            }
        });
        let snap = parse_wham_usage_response(&body);
        assert!(snap.valid);
        // used_percent 1 → remaining 99 (we always show "how much is left").
        assert_eq!(snap.remaining, Some(99.0));
        // weekly window → unit is "%/w" so the overlay can hint at the cadence.
        assert_eq!(snap.unit, "%/w");
        assert_eq!(snap.next_reset_in_secs, Some(604_800));
    }

    #[test]
    fn parses_wham_accepts_rate_limits_plural_root() {
        let now = chrono::Utc::now().timestamp();
        let body = json!({
            "rate_limits": {
                "primary_window": {
                    "used_percent": 25,
                    "limit_window_seconds": 18000,
                    "reset_at": now + 18_000
                }
            }
        });
        let snap = parse_wham_usage_response(&body);
        assert!(snap.valid);
        // used_percent 25 → remaining 75.
        assert_eq!(snap.remaining, Some(75.0));
    }

    #[test]
    fn parses_wham_uses_used_percent_when_percent_left_missing() {
        let body = json!({
            "rate_limit": {
                "primary_window": {
                    "usedPercent": 42,
                    "limit_window_seconds": 18000,
                    "reset_at": 1_779_000_000_i64
                }
            }
        });
        let snap = parse_wham_usage_response(&body);
        // usedPercent 42 → remaining 58 (camelCase key supported).
        assert_eq!(snap.remaining, Some(58.0));
    }

    #[test]
    fn parses_wham_exhausted_quota_shows_zero_percent() {
        // used_percent 100 → remaining 0：不再折叠成 unknown，红色 0%
        // 比凭空消失（"--"）更有信息量。
        let body = json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 100,
                    "limit_window_seconds": 18000,
                    "reset_at": 1_779_000_000_i64
                }
            }
        });
        let snap = parse_wham_usage_response(&body);
        assert!(snap.valid);
        assert_eq!(snap.remaining, Some(0.0));
        assert_eq!(snap.unit, "%");
    }

    #[test]
    fn parses_wham_missing_root_returns_unknown() {
        let snap = parse_wham_usage_response(&json!({"plan_type": "plus"}));
        assert!(!snap.valid);
        assert_eq!(snap.message.as_deref(), Some("no rate-limit windows present"));
    }

    #[test]
    fn parses_wham_reset_at_as_rfc3339_string() {
        let body = json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 1,
                    "limit_window_seconds": 18000,
                    "reset_at": "2026-05-22T18:00:00Z"
                }
            }
        });
        let snap = parse_wham_usage_response(&body);
        // The DateTime<Utc> parses to a non-zero unix timestamp; we don't pin
        // the exact second here to avoid coupling tests to a specific epoch.
        assert!(snap.next_reset_in_secs.is_some());
    }

    #[test]
    fn parses_minimax_remains_time_as_seconds() {
        let body = json!({
            "model_remains": [{
                "model_name": "general",
                "current_interval_status": 1,
                "current_interval_remaining_percent": 84.0,
                "remains_time": 6_227_353   // milliseconds
            }]
        });
        let snap = parse_token_plan_response(TokenPlanProvider::MiniMax, &body);
        assert_eq!(snap.next_reset_in_secs, Some(6227));  // 6227353 / 1000 = 6227
    }

        #[test]
        fn zhipu_target_routes_host_from_settings_config() {
            let cn = token_plan_target("zhipu", Some(r#"{"env":{"ANTHROPIC_BASE_URL":"https://open.bigmodel.cn/api/anthropic"}}"#)).unwrap();
            assert!(cn.1.starts_with("https://open.bigmodel.cn/"));
            let en = token_plan_target("zhipu", Some(r#"{"apiKey":"k","baseUrl":"https://api.z.ai/api/coding/paas/v4"}"#)).unwrap();
            assert!(en.1.starts_with("https://api.z.ai/"));
            // 未识别的配置默认国内域名。
            let fallback = token_plan_target("zhipu", None).unwrap();
            assert!(fallback.1.starts_with("https://open.bigmodel.cn/"));
            assert!(fallback.1.ends_with("/api/monitor/usage/quota/limit"));
        }

        #[test]
        fn parses_zhipu_quota_prefers_five_hour_window() {
            let body = json!({
                "success": true,
                "data": {
                    "level": "pro",
                    "limits": [
                        {"type": "TOKENS_LIMIT", "unit": 6, "number": 7, "percentage": 20.0, "nextResetTime": 1_900_000_000_000i64},
                        {"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 55.0, "nextResetTime": 1_800_000_000_000i64}
                    ]
                }
            });
            let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &body);
            // percentage 是已用百分比 → remaining = 100 - 55
            assert_eq!(snap.remaining, Some(45.0));
            assert_eq!(snap.unit, "%");
            assert!(snap.valid);
            assert!(snap.next_reset_in_secs.is_some());
        }

        #[test]
        fn parses_zhipu_quota_falls_back_to_weekly() {
            let body = json!({
                "data": {
                    "limits": [
                        {"type": "tokens_limit", "unit": 6, "percentage": 30.0}
                    ]
                }
            });
            let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &body);
            assert_eq!(snap.remaining, Some(70.0));
            assert!(snap.next_reset_in_secs.is_none());
        }

        #[test]
        fn parses_zhipu_quota_business_error_returns_unknown() {
            let body = json!({"success": false, "msg": "quota exceeded"});
            let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &body);
            assert!(!snap.valid);
            assert!(snap.remaining.is_none());
            assert!(snap.message.unwrap().contains("quota exceeded"));
        }

        #[test]
        fn chatgpt_subscription_probe_accepts_managed_codex_oauth_meta() {
            // settings_config 无 OAuth tokens，但 meta 标了 codex_oauth
            // （CC Switch 的 OpenAI Official 行）——应识别为 ChatGPT 订阅。
            let meta = json!({
                "providerType": "codex_oauth",
                "authBinding": {"authProvider": "codex_oauth", "accountId": "ws_1"}
            });
            assert!(is_chatgpt_subscription_record(Some(r#"{"auth":{}}"#), &meta));

            // 普通 API-key provider 不能因为磁盘上有 Codex 登录就误判
            // （probe 不得读 ~/.codex/auth.json）。
            let plain_meta = json!({});
            assert!(!is_chatgpt_subscription_record(
                Some(r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"x"}}"#),
                &plain_meta
            ));
        }

        #[test]
        fn parses_minimax_weekly_secondary_when_active() {
            let body = json!({
                "model_remains": [{
                    "model_name": "general",
                    "current_interval_status": 1,
                    "current_interval_remaining_percent": 84.0,
                    "current_weekly_status": 1,
                    "current_weekly_remaining_percent": 66.0,
                    "weekly_end_time": 1_800_000_000_000i64
                }]
            });
            let snap = parse_token_plan_response(TokenPlanProvider::MiniMax, &body);
            assert_eq!(snap.remaining, Some(84.0));
            let weekly = snap.secondary.expect("active weekly window");
            assert_eq!(weekly.remaining, 66.0);
            assert!(weekly.next_reset_in_secs.is_some());
        }

        #[test]
        fn parses_zhipu_dual_windows_side_by_side() {
            let body = json!({
                "success": true,
                "data": {
                    "level": "max",
                    "limits": [
                        {"type": "CREDIT_LIMIT", "unit": 3, "percentage": 1.0, "nextResetTime": 1_791_000_000_000i64},
                        {"type": "CREDIT_LIMIT", "unit": 6, "percentage": 2.0, "nextResetTime": 1_792_000_000_000i64}
                    ]
                }
            });
            let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &body);
            // 5小时窗为主：已用 1% → 剩余 99
            assert_eq!(snap.remaining, Some(99.0));
            let weekly = snap.secondary.expect("weekly secondary");
            // 周窗：已用 2% → 剩余 98
            assert_eq!(weekly.remaining, 98.0);
            assert!(weekly.next_reset_in_secs.is_some());
            assert!(!snap.main_is_weekly);
        }

        #[test]
        fn token_plan_provider_parse_round_trip() {
            assert_eq!(TokenPlanProvider::parse("minimax"), Some(TokenPlanProvider::MiniMax));
            assert_eq!(TokenPlanProvider::parse(" Zhipu "), Some(TokenPlanProvider::Zhipu));
            assert_eq!(TokenPlanProvider::parse("kimi"), None);
            assert_eq!(TokenPlanProvider::MiniMax.as_str(), "minimax");
            assert_eq!(TokenPlanProvider::Zhipu.as_str(), "zhipu");
        }

        #[test]
        fn unchecked_token_plan_request_ignores_enabled_flag() {
            let script: UsageScript = serde_json::from_value(json!({
                "enabled": false,
                "templateType": "token_plan",
                "codingPlanProvider": "zhipu"
            }))
            .unwrap();
            let settings = r#"{"apiKey":"pi-key","baseUrl":"https://open.bigmodel.cn/api/anthropic"}"#;
            let req = try_token_plan_request_unchecked(&script, Some(settings)).unwrap();
            assert_eq!(req.provider, TokenPlanProvider::Zhipu);
            assert_eq!(req.api_key, "pi-key");
            assert!(req.url.starts_with("https://open.bigmodel.cn/"));
            // The enabled-aware variant keeps returning None.
            assert!(try_token_plan_request(&script, Some(settings)).is_none());
        }

        #[test]
        fn token_plan_request_for_pi_provider_needs_api_key() {
            let with_key = r#"{"apiKey":"pi-key","baseUrl":"https://api.minimaxi.com/v1"}"#;
            let req = token_plan_request_for(TokenPlanProvider::MiniMax, Some(with_key)).unwrap();
            assert_eq!(req.api_key, "pi-key");
            assert!(req.url.contains("/coding_plan/remains"));
            // No key anywhere → None.
            assert!(token_plan_request_for(TokenPlanProvider::MiniMax, Some(r#"{"baseUrl":"https://api.minimaxi.com/v1"}"#)).is_none());
            assert!(token_plan_request_for(TokenPlanProvider::Zhipu, None).is_none());
        }

        #[test]
        fn weekly_only_snapshots_are_flagged() {
            // Zhipu fallback: only a weekly limit → main_is_weekly so the CLI
            // does not publish it as a five-hour window.
            let body = json!({"data": {"limits": [{"type": "TOKENS_LIMIT", "unit": 6, "percentage": 30.0}]}});
            let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &body);
            assert!(snap.main_is_weekly);
            assert_eq!(snap.remaining, Some(70.0));

            // Dual-window responses stay five-hour primary.
            let body = json!({"data": {"limits": [
                {"type": "TOKENS_LIMIT", "unit": 3, "percentage": 10.0},
                {"type": "TOKENS_LIMIT", "unit": 6, "percentage": 20.0}
            ]}});
            let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &body);
            assert!(!snap.main_is_weekly);
        }

    // ----- subscription: wham/usage plan_type -----

    #[test]
    fn wham_plan_type_maps_to_tier_and_active() {
        // Every documented plan_type: lower-cased, active unless free.
        let cases = [
            ("free", false),
            ("go", true),
            ("plus", true),
            ("pro", true),
            ("team", true),
            ("business", true),
            ("edu", true),
            ("enterprise", true),
        ];
        for (plan_type, active) in cases {
            let sub = subscription_from_wham_plan_type(&json!({"plan_type": plan_type}));
            assert_eq!(
                sub,
                Subscription::vendor_api(Some(active), Some(plan_type.to_string())),
                "plan_type {plan_type}"
            );
            assert_eq!(sub.source, Some(SubscriptionSource::VendorApi));
        }
        // Case and surrounding whitespace are normalised; unknown names pass
        // through lower-cased.
        let sub = subscription_from_wham_plan_type(&json!({"plan_type": "Pro"}));
        assert_eq!(sub, Subscription::vendor_api(Some(true), Some("pro".to_string())));
        let sub = subscription_from_wham_plan_type(&json!({"plan_type": " Plus "}));
        assert_eq!(sub, Subscription::vendor_api(Some(true), Some("plus".to_string())));
        let sub = subscription_from_wham_plan_type(&json!({"plan_type": "FREE"}));
        assert_eq!(sub.active, Some(false));
        assert_eq!(sub.tier.as_deref(), Some("free"));
        let sub = subscription_from_wham_plan_type(&json!({"plan_type": "someNewPlan"}));
        assert_eq!(sub, Subscription::vendor_api(Some(true), Some("somenewplan".to_string())));
    }

    #[test]
    fn wham_plan_type_missing_or_malformed_leaves_subscription_unknown() {
        // Old responses without plan_type → all null.
        for body in [
            json!({"rate_limit": {}}),
            json!({"plan_type": null}),
            json!({"plan_type": ""}),
            json!({"plan_type": "   "}),
            json!({"plan_type": 42}),
            json!({"plan_type": ["plus"]}),
            json!({"plan_type": {"name": "plus"}}),
        ] {
            let sub = subscription_from_wham_plan_type(&body);
            assert_eq!(sub, Subscription::UNKNOWN, "{body}");
            assert!(!sub.has_vendor_facts());
        }
    }

    #[test]
    fn wham_parser_carries_plan_type_with_and_without_windows() {
        let now = chrono::Utc::now().timestamp();
        let with_windows = json!({
            "plan_type": "plus",
            "rate_limit": {"primary_window": {"used_percent": 1, "limit_window_seconds": 18000, "reset_at": now + 18000}}
        });
        let snap = parse_wham_usage_response(&with_windows);
        assert!(snap.valid);
        assert_eq!(snap.subscription, Subscription::vendor_api(Some(true), Some("plus".to_string())));

        // No windows: valid stays false (unchanged semantics) but the tier is
        // still reported because the endpoint did say it.
        let no_windows = json!({"plan_type": "free", "rate_limit": {"primary_window": null}});
        let snap = parse_wham_usage_response(&no_windows);
        assert!(!snap.valid);
        assert_eq!(snap.message.as_deref(), Some("no rate-limit windows present"));
        assert_eq!(snap.subscription, Subscription::vendor_api(Some(false), Some("free".to_string())));

        // Old response without plan_type → unknown even when windows parse.
        let legacy = json!({"rate_limit": {"primary_window": {"used_percent": 1, "limit_window_seconds": 18000, "reset_at": now + 18000}}});
        let snap = parse_wham_usage_response(&legacy);
        assert!(snap.valid);
        assert_eq!(snap.subscription, Subscription::UNKNOWN);
    }

    #[test]
    fn wham_parser_reads_plan_type_only_and_drops_identity_fields() {
        // The real response carries user_id / account_id / email next to
        // plan_type; only plan_type may influence the snapshot.
        let now = chrono::Utc::now().timestamp();
        let body = json!({
            "user_id": "user-abc",
            "account_id": "acct-xyz",
            "email": "someone@example.test",
            "plan_type": "pro",
            "rate_limit": {"primary_window": {"used_percent": 1, "limit_window_seconds": 18000, "reset_at": now + 18000}}
        });
        let snap = parse_wham_usage_response(&body);
        let serialized = serde_json::to_string(&snap.subscription).unwrap();
        assert_eq!(serialized, r#"{"label":null,"active":true,"tier":"pro","source":"vendor-api"}"#);
        assert!(!serialized.contains("user-abc"));
        assert!(!serialized.contains("acct-xyz"));
        assert!(!serialized.contains("example.test"));
    }

    // ----- subscription: token_plan -----

    #[test]
    fn minimax_active_window_is_an_active_subscription_without_a_tier() {
        // The coding_plan/remains response has no plan-name field.
        let body = json!({
            "base_resp": {"status_code": 0, "status_msg": "success"},
            "model_remains": [{
                "model_name": "general",
                "current_interval_status": 1,
                "current_interval_remaining_percent": 84.0
            }]
        });
        let snap = parse_token_plan_response(TokenPlanProvider::MiniMax, &body);
        assert!(snap.valid);
        assert_eq!(snap.subscription, Subscription::vendor_api(Some(true), None));
    }

    #[test]
    fn minimax_inactive_window_reports_an_inactive_subscription() {
        let body = json!({
            "model_remains": [{"model_name": "general", "current_interval_status": 0, "current_interval_remaining_percent": 0.0}]
        });
        let snap = parse_token_plan_response(TokenPlanProvider::MiniMax, &body);
        assert!(!snap.valid);
        assert_eq!(snap.message.as_deref(), Some("coding plan inactive"));
        assert_eq!(snap.subscription, Subscription::vendor_api(Some(false), None));
    }

    #[test]
    fn token_plan_unexpected_shapes_leave_subscription_unknown() {
        // Missing model_remains / no general model / zhipu business error:
        // the endpoint did not describe a plan, so nothing is claimed.
        let snap = parse_token_plan_response(TokenPlanProvider::MiniMax, &json!({"base_resp": {"status_code": 0}}));
        assert!(!snap.valid);
        assert_eq!(snap.subscription, Subscription::UNKNOWN);
        let snap = parse_token_plan_response(
            TokenPlanProvider::MiniMax,
            &json!({"model_remains": [{"model_name": "video", "current_interval_status": 1}]}),
        );
        assert!(!snap.valid);
        assert_eq!(snap.subscription, Subscription::UNKNOWN);
        let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &json!({"success": false, "msg": "no plan"}));
        assert!(!snap.valid);
        assert_eq!(snap.subscription, Subscription::UNKNOWN);
        let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &json!({"data": {"limits": []}}));
        assert!(!snap.valid);
        assert_eq!(snap.subscription, Subscription::UNKNOWN);
    }

    #[test]
    fn zhipu_level_becomes_the_tier() {
        // data.level observed in the wild: "max" (and "pro" in cc-switch
        // fixtures); lower-cased into subscription.tier.
        let body = json!({
            "code": 200,
            "success": true,
            "data": {
                "level": "max",
                "limits": [
                    {"type": "CREDIT_LIMIT", "unit": 3, "percentage": 1.0, "nextResetTime": 1_800_000_000_000i64},
                    {"type": "CREDIT_LIMIT", "unit": 6, "percentage": 2.0, "nextResetTime": 1_900_000_000_000i64}
                ]
            }
        });
        let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &body);
        assert!(snap.valid);
        assert_eq!(snap.subscription, Subscription::vendor_api(Some(true), Some("max".to_string())));

        // Uppercase level is normalised.
        let body = json!({"data": {"level": "PRO", "limits": [{"type": "TOKENS_LIMIT", "unit": 3, "percentage": 10.0}]}});
        let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &body);
        assert_eq!(snap.subscription.tier.as_deref(), Some("pro"));

        // No level → active plan, tier unknown.
        let body = json!({"data": {"limits": [{"type": "TOKENS_LIMIT", "unit": 3, "percentage": 10.0}]}});
        let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &body);
        assert!(snap.valid);
        assert_eq!(snap.subscription, Subscription::vendor_api(Some(true), None));

        // Empty / non-string level is ignored rather than reported.
        for level in [json!(""), json!(null), json!(3)] {
            let body = json!({"data": {"level": level, "limits": [{"type": "TOKENS_LIMIT", "unit": 3, "percentage": 10.0}]}});
            let snap = parse_token_plan_response(TokenPlanProvider::Zhipu, &body);
            assert_eq!(snap.subscription.tier, None, "{level}");
        }
    }

    #[test]
    fn generic_usage_endpoints_claim_nothing_about_subscriptions() {
        let snap = extract_balance(&json!({"remaining": "12.5", "unit": "CNY"}));
        assert_eq!(snap.subscription, Subscription::UNKNOWN);
        // Balance errors (HTTP or business) also stay unknown.
        let snap = BalanceSnapshot::unknown("balance endpoint returned 500 Internal Server Error");
        assert_eq!(snap.subscription, Subscription::UNKNOWN);
    }

    // ----- subscription: declarations in usage_script.extra -----

    #[test]
    fn declared_subscription_is_read_from_usage_script_extra() {
        // Extra keys of a usage_script land in `extra` via serde flatten.
        let script: UsageScript = serde_json::from_value(json!({
            "enabled": false,
            "templateType": "official_subscription",
            "subscription": {"tier": "Pro"}
        }))
        .unwrap();
        assert_eq!(
            DeclaredSubscription::from_extra(&script.extra),
            Some(DeclaredSubscription { tier: Some("pro".to_string()), active: None })
        );
        assert_eq!(
            DeclaredSubscription::from_extra(&json!({"subscription": {"tier": "ultra", "active": false}})),
            Some(DeclaredSubscription { tier: Some("ultra".to_string()), active: Some(false) })
        );
        assert_eq!(
            DeclaredSubscription::from_extra(&json!({"subscription": {"active": true}})),
            Some(DeclaredSubscription { tier: None, active: Some(true) })
        );
        // Known keys are not part of extra.
        let plain: UsageScript = serde_json::from_value(json!({"enabled": true, "timeout": 5, "code": "x"})).unwrap();
        assert_eq!(DeclaredSubscription::from_extra(&plain.extra), None);
    }

    #[test]
    fn malformed_declarations_are_ignored() {
        for extra in [
            json!({}),
            json!({"subscription": null}),
            json!({"subscription": "pro"}),
            json!({"subscription": ["pro"]}),
            json!({"subscription": {}}),
            json!({"subscription": {"tier": ""}}),
            json!({"subscription": {"tier": "   "}}),
            json!({"subscription": {"tier": 3}}),
            json!({"subscription": {"tier": null, "active": "false"}}),
            json!({"subscription": {"active": 1}}),
            json!({"plan": {"tier": "pro"}}),
        ] {
            assert_eq!(DeclaredSubscription::from_extra(&extra), None, "{extra}");
        }
        // A wrong tier type does not throw away a valid active flag.
        assert_eq!(
            DeclaredSubscription::from_extra(&json!({"subscription": {"tier": 3, "active": false}})),
            Some(DeclaredSubscription { tier: None, active: Some(false) })
        );
    }

    #[test]
    fn normalize_tier_lowercases_and_trims() {
        assert_eq!(normalize_tier("Plus"), Some("plus".to_string()));
        assert_eq!(normalize_tier("  AI Pro "), Some("ai pro".to_string()));
        assert_eq!(normalize_tier(""), None);
        assert_eq!(normalize_tier("\t\n"), None);
    }

    #[test]
    fn subscription_constants_and_helpers() {
        assert!(!Subscription::UNKNOWN.has_vendor_facts());
        assert!(!Subscription::NONE.has_vendor_facts());
        assert!(!Subscription::vendor_api(None, None).has_vendor_facts());
        assert!(Subscription::vendor_api(Some(false), None).has_vendor_facts());
        assert!(Subscription::vendor_api(None, Some("x".to_string())).has_vendor_facts());
        assert_eq!(
            serde_json::to_string(&Subscription::UNKNOWN).unwrap(),
            r#"{"label":null,"active":null,"tier":null,"source":null}"#
        );
        assert_eq!(
            serde_json::to_string(&Subscription::NONE).unwrap(),
            r#"{"label":null,"active":false,"tier":null,"source":null}"#
        );
        assert_eq!(
            serde_json::to_string(&Subscription::vendor_api(Some(true), Some("pro".to_string()))).unwrap(),
            r#"{"label":null,"active":true,"tier":"pro","source":"vendor-api"}"#
        );
        assert_eq!(
            serde_json::to_string(&Subscription::UNKNOWN.with_label("google")).unwrap(),
            r#"{"label":"google","active":null,"tier":null,"source":null}"#
        );
    }
}
