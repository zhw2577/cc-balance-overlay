//! Read-only access to the local CC Switch database.
//!
//! The CLI never writes to CC Switch. This module locates the SQLite
//! database under `~/.cc-switch`, lists the providers whose quota can be
//! queried (`app_type` in `codex` / `agy` / `pi`), and classifies each row
//! into a [`ProviderKind`] so the caller knows which quota endpoint to hit.

use anyhow::{Context, Result};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection, OpenFlags};
use serde_json::Value;
use std::path::{Path, PathBuf};

use crate::usage::{Subscription, TokenPlanProvider, UsageScript};

/// Locations of the CC Switch data files for the current user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcSwitchPaths {
    pub root: PathBuf,
    pub database: PathBuf,
}

impl CcSwitchPaths {
    /// `~/.cc-switch` of the current user.
    pub fn discover() -> Result<Self> {
        let home = dirs::home_dir().context("could not find user home directory")?;
        Self::from_root(home.join(".cc-switch"))
    }

    /// Explicit root directory (used by tests to point at a temp dir).
    pub fn from_root(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        Ok(Self {
            database: root.join("cc-switch.db"),
            root,
        })
    }
}

/// CC Switch `app_type` values this CLI knows how to query. Every other
/// app type (`claude`, `gemini`, ...) is skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppType {
    Codex,
    Agy,
    Pi,
}

impl AppType {
    /// App types enumerated by [`load_quota_providers`], in query order.
    pub const QUOTA_APPS: &'static [AppType] = &[AppType::Codex, AppType::Agy, AppType::Pi];

    /// Value stored in the `providers.app_type` column.
    pub fn as_str(self) -> &'static str {
        match self {
            AppType::Codex => "codex",
            AppType::Agy => "agy",
            AppType::Pi => "pi",
        }
    }

    /// Inverse of [`AppType::as_str`]; `None` for app types this CLI skips.
    pub fn parse(app_type: &str) -> Option<Self> {
        match app_type {
            "codex" => Some(AppType::Codex),
            "agy" => Some(AppType::Agy),
            "pi" => Some(AppType::Pi),
            _ => None,
        }
    }
}

/// Which quota endpoint a provider is queried against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    /// Codex provider logged in with a ChatGPT subscription (OAuth).
    Chatgpt,
    /// Codex provider authenticating with an API key (`/v1/usage` script).
    ApiKey,
    /// Antigravity (`app_type = agy`), queried through the `agy` CLI.
    Antigravity,
    /// Zhipu GLM coding plan (`token_plan`).
    Zhipu,
    /// MiniMax coding plan (`token_plan`).
    MiniMax,
    /// Recognised app type but no supported quota source.
    Unknown,
}

impl ProviderKind {
    /// Value used in the `kind` field of the JSON report.
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderKind::Chatgpt => "chatgpt",
            ProviderKind::ApiKey => "api_key",
            ProviderKind::Antigravity => "antigravity",
            ProviderKind::Zhipu => "zhipu",
            ProviderKind::MiniMax => "minimax",
            ProviderKind::Unknown => "unknown",
        }
    }

    /// Vendor family of the provider (`openai`, `google`, `zhipu`,
    /// `minimax`, `unknown`): the `label` of the `subscription` object in
    /// the JSON report, and the string that field carried before it became
    /// an object.
    pub fn subscription_label(self) -> &'static str {
        match self {
            ProviderKind::Chatgpt | ProviderKind::ApiKey => "openai",
            ProviderKind::Antigravity => "google",
            ProviderKind::Zhipu => "zhipu",
            ProviderKind::MiniMax => "minimax",
            ProviderKind::Unknown => "unknown",
        }
    }

    /// Subscription facts implied by the kind alone, before any endpoint is
    /// queried or declaration read: API-key relays are pay-as-you-go with no
    /// subscription concept, every other kind starts out unknown. The vendor
    /// family is always part of it.
    pub fn default_subscription(self) -> Subscription {
        let facts = match self {
            ProviderKind::ApiKey => Subscription::NONE,
            _ => Subscription::UNKNOWN,
        };
        facts.with_label(self.subscription_label())
    }

    /// Token-plan endpoint for the coding-plan kinds, `None` otherwise.
    pub fn token_plan_provider(self) -> Option<TokenPlanProvider> {
        match self {
            ProviderKind::Zhipu => Some(TokenPlanProvider::Zhipu),
            ProviderKind::MiniMax => Some(TokenPlanProvider::MiniMax),
            _ => None,
        }
    }
}

/// One row of the `providers` table, restricted to the columns this CLI
/// needs. `settings_config` is kept as raw text because the quota code
/// reads keys from it; it must never be printed.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRecord {
    pub id: String,
    pub app: AppType,
    pub name: String,
    pub website_url: Option<String>,
    pub meta: Value,
    /// Raw `settings_config` column (env vars, auth blobs, API keys).
    pub settings_config: Option<String>,
    /// `providers.is_current`: the provider CC Switch has active for its
    /// app type.
    pub is_current: bool,
}

impl ProviderRecord {
    /// `meta.usage_script`, when present and well-formed.
    pub fn usage_script(&self) -> Option<UsageScript> {
        let script = self.meta.get("usage_script")?;
        serde_json::from_value(script.clone()).ok()
    }

    /// Classify this row with [`classify_provider`].
    pub fn classify(&self) -> ProviderKind {
        classify_provider(self.app, &self.meta, self.settings_config.as_deref())
    }
}

/// Decide which quota endpoint a provider uses.
///
/// * `codex` with `settings_config.auth_mode == "chatgpt"` (or
///   `meta.providerType == "codex_oauth"`) is a ChatGPT subscription login.
/// * `usage_script.templateType == "token_plan"` selects the Zhipu /
///   MiniMax coding-plan endpoint named by `codingPlanProvider` (or, when
///   that is missing, by the configured `baseUrl`).
/// * `pi` providers without a usage script are recognised by `baseUrl`.
/// * Any other `codex` provider is an API-key relay; any other `pi`
///   provider is `Unknown`. `agy` is always Antigravity.
pub fn classify_provider(
    app: AppType,
    meta: &Value,
    settings_config: Option<&str>,
) -> ProviderKind {
    let settings: Option<Value> = settings_config.and_then(|raw| serde_json::from_str(raw).ok());
    match app {
        AppType::Agy => ProviderKind::Antigravity,
        AppType::Codex => {
            if is_chatgpt_login(&settings, meta) {
                return ProviderKind::Chatgpt;
            }
            if let Some(kind) = token_plan_kind(meta, &settings) {
                return kind;
            }
            ProviderKind::ApiKey
        }
        AppType::Pi => token_plan_kind(meta, &settings)
            .or_else(|| kind_from_base_url(&settings))
            .unwrap_or(ProviderKind::Unknown),
    }
}

fn is_chatgpt_login(settings: &Option<Value>, meta: &Value) -> bool {
    let auth_mode = settings
        .as_ref()
        .and_then(|s| s.get("auth_mode"))
        .and_then(Value::as_str);
    auth_mode == Some("chatgpt")
        || meta.get("providerType").and_then(Value::as_str) == Some("codex_oauth")
        || meta
            .pointer("/authBinding/authProvider")
            .and_then(Value::as_str)
            == Some("codex_oauth")
}

/// Kind encoded by `meta.usage_script` when it is a `token_plan` template.
fn token_plan_kind(meta: &Value, settings: &Option<Value>) -> Option<ProviderKind> {
    let script = meta.get("usage_script")?;
    if script.get("templateType").and_then(Value::as_str) != Some("token_plan") {
        return None;
    }
    match script.get("codingPlanProvider").and_then(Value::as_str) {
        Some(name) => TokenPlanProvider::parse(name).map(provider_kind_for),
        None => kind_from_base_url(settings),
    }
}

fn provider_kind_for(provider: TokenPlanProvider) -> ProviderKind {
    match provider {
        TokenPlanProvider::MiniMax => ProviderKind::MiniMax,
        TokenPlanProvider::Zhipu => ProviderKind::Zhipu,
    }
}

/// Recognise Zhipu / MiniMax by the host of any base URL found in
/// `settings_config` (top-level `baseUrl`, `env.*BASE_URL*`).
pub fn kind_from_base_url(settings: &Option<Value>) -> Option<ProviderKind> {
    let settings = settings.as_ref()?;
    let mut candidates: Vec<&str> = Vec::new();
    for key in ["baseUrl", "base_url"] {
        if let Some(url) = settings.get(key).and_then(Value::as_str) {
            candidates.push(url);
        }
    }
    if let Some(env) = settings.get("env").and_then(Value::as_object) {
        for (key, value) in env {
            if key.to_ascii_lowercase().contains("base_url") {
                if let Some(url) = value.as_str() {
                    candidates.push(url);
                }
            }
        }
    }
    candidates
        .iter()
        .find_map(|url| provider_kind_for_host(host_of(url)))
}

/// Host part of a URL (without port); tolerant of missing scheme.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    authority.rsplit_once(':').map_or(authority, |(host, _)| host)
}

fn provider_kind_for_host(host: &str) -> Option<ProviderKind> {
    let host = host.to_ascii_lowercase();
    let host = host.trim_start_matches("www.");
    let is_zhipu = host == "bigmodel.cn" || host.ends_with(".bigmodel.cn") || host == "z.ai" || host.ends_with(".z.ai");
    let is_minimax = host == "minimaxi.com"
        || host.ends_with(".minimaxi.com")
        || host == "minimax.io"
        || host.ends_with(".minimax.io");
    match (is_zhipu, is_minimax) {
        (true, _) => Some(ProviderKind::Zhipu),
        (_, true) => Some(ProviderKind::MiniMax),
        _ => None,
    }
}

/// Enumerate every CC Switch provider this CLI can query.
///
/// Rows come back ordered by `app_type`, then the user's CC Switch sort
/// order (`sort_index`, nulls last), then name and id. Fails with a
/// descriptive error when `~/.cc-switch/cc-switch.db` cannot be read.
pub fn load_quota_providers(paths: &CcSwitchPaths) -> Result<Vec<ProviderRecord>> {
    let db = ProviderDb::open_read_only(&paths.database)?;
    db.list_providers(AppType::QUOTA_APPS)
}

pub struct ProviderDb {
    conn: Connection,
}

impl ProviderDb {
    /// Open the database strictly read-only. CC Switch keeps the file in
    /// WAL mode; SQLite reads the committed state without taking a write
    /// lock, so a running CC Switch is safe.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(anyhow::anyhow!(
                "CC Switch database not found at {}",
                path.display()
            ));
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .with_context(|| format!("failed to open CC Switch database at {}", path.display()))?;
        Ok(Self { conn })
    }

    /// Read-write open on an arbitrary path; only for tests that create a
    /// synthetic database.
    pub fn open_for_tests(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            conn: Connection::open(path)?,
        })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Select every provider whose `app_type` is in `apps`, ordered by
    /// `app_type`, `sort_index` (nulls last), `name`, `id`.
    pub fn list_providers(&self, apps: &[AppType]) -> Result<Vec<ProviderRecord>> {
        if apps.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = apps.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            "select id, app_type, name, website_url, meta, settings_config, is_current
             from providers
             where app_type in ({placeholders})
             order by
                 app_type,
                 case when sort_index is null then 1 else 0 end,
                 sort_index,
                 name,
                 id"
        );
        let names: Vec<&str> = apps.iter().map(|app| app.as_str()).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(names), |row| {
            let app_type: String = row.get(1)?;
            let app = AppType::parse(&app_type).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    format!("unsupported app_type {app_type:?}").into(),
                )
            })?;
            let meta_text: Option<String> = row.get(4)?;
            let meta = meta_text
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or(Value::Null);
            let is_current = match row.get::<_, SqlValue>(6)? {
                SqlValue::Integer(n) => n != 0,
                SqlValue::Real(n) => n != 0.0,
                SqlValue::Text(t) => t == "1" || t.eq_ignore_ascii_case("true"),
                _ => false,
            };
            Ok(ProviderRecord {
                id: row.get(0)?,
                app,
                name: row.get(2)?,
                website_url: row.get(3)?,
                meta,
                settings_config: row.get(5)?,
                is_current,
            })
        })?;
        rows.enumerate()
            .map(|(index, row)| row.with_context(|| format!("failed to read provider row {index}")))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn create_providers_table(db: &ProviderDb) {
        db.connection()
            .execute_batch(
                r#"
                create table providers (
                    id text primary key,
                    app_type text not null,
                    name text not null,
                    settings_config text not null,
                    website_url text,
                    category text,
                    created_at integer,
                    sort_index integer,
                    notes text,
                    icon text,
                    icon_color text,
                    meta text not null default '{}',
                    is_current boolean not null default 0,
                    in_failover_queue boolean not null default 0
                );
                "#,
            )
            .unwrap();
    }

    fn insert_provider(
        db: &ProviderDb,
        id: &str,
        app_type: &str,
        name: &str,
        settings_config: &str,
        meta: &str,
        sort_index: Option<i64>,
        is_current: bool,
    ) {
        db.connection()
            .execute(
                "insert into providers (id, app_type, name, settings_config, meta, sort_index, is_current)
                 values (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![id, app_type, name, settings_config, meta, sort_index, is_current],
            )
            .unwrap();
    }

    #[test]
    fn classifies_codex_chatgpt_login_by_auth_mode() {
        let settings = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"tok","account_id":"acct"}}"#;
        assert_eq!(
            classify_provider(AppType::Codex, &json!({}), Some(settings)),
            ProviderKind::Chatgpt
        );
    }

    #[test]
    fn classifies_managed_codex_oauth_row_without_tokens() {
        // Built-in "OpenAI Official" row: settings_config.auth is empty but
        // meta marks the binding as codex_oauth.
        let meta = json!({"providerType": "codex_oauth", "authBinding": {"authProvider": "codex_oauth"}});
        assert_eq!(
            classify_provider(AppType::Codex, &meta, Some(r#"{"auth":{}}"#)),
            ProviderKind::Chatgpt
        );
        let meta = json!({"authBinding": {"authProvider": "codex_oauth"}});
        assert_eq!(
            classify_provider(AppType::Codex, &meta, Some(r#"{"auth":{}}"#)),
            ProviderKind::Chatgpt
        );
    }

    #[test]
    fn classifies_codex_token_plan_and_api_key_rows() {
        let minimax = json!({"usage_script": {"enabled": false, "templateType": "token_plan", "codingPlanProvider": "minimax"}});
        assert_eq!(
            classify_provider(AppType::Codex, &minimax, Some(r#"{"auth":{"OPENAI_API_KEY":"k"}}"#)),
            ProviderKind::MiniMax
        );
        // Plain API-key relay: no usage script at all.
        assert_eq!(
            classify_provider(AppType::Codex, &json!({"apiFormat": "openai"}), Some(r#"{"auth":{"OPENAI_API_KEY":"k"}}"#)),
            ProviderKind::ApiKey
        );
        // token_plan for a coding plan we don't support stays api_key.
        let kimi = json!({"usage_script": {"templateType": "token_plan", "codingPlanProvider": "kimi"}});
        assert_eq!(
            classify_provider(AppType::Codex, &kimi, Some(r#"{"auth":{"OPENAI_API_KEY":"k"}}"#)),
            ProviderKind::ApiKey
        );
    }

    #[test]
    fn classifies_agy_rows_as_antigravity() {
        let meta = json!({"usage_script": {"templateType": "official_subscription"}});
        assert_eq!(
            classify_provider(AppType::Agy, &meta, Some(r#"{"env":{}}"#)),
            ProviderKind::Antigravity
        );
        assert_eq!(
            classify_provider(AppType::Agy, &json!({}), None),
            ProviderKind::Antigravity
        );
    }

    #[test]
    fn classifies_pi_rows_by_token_plan_then_base_url() {
        // usage_script with token_plan (even when disabled) wins.
        let zhipu = json!({"usage_script": {"enabled": false, "templateType": "token_plan", "codingPlanProvider": "zhipu"}});
        assert_eq!(
            classify_provider(AppType::Pi, &zhipu, Some(r#"{"apiKey":"k","baseUrl":"https://open.bigmodel.cn/api/anthropic"}"#)),
            ProviderKind::Zhipu
        );
        // No usage script → baseUrl recognition.
        assert_eq!(
            classify_provider(AppType::Pi, &json!({}), Some(r#"{"apiKey":"k","baseUrl":"https://api.minimaxi.com/v1"}"#)),
            ProviderKind::MiniMax
        );
        assert_eq!(
            classify_provider(AppType::Pi, &json!({}), Some(r#"{"apiKey":"k","baseUrl":"https://api.z.ai/api/coding/paas/v4"}"#)),
            ProviderKind::Zhipu
        );
        // env-style base URL is honoured too.
        assert_eq!(
            classify_provider(AppType::Pi, &json!({}), Some(r#"{"env":{"ANTHROPIC_BASE_URL":"https://open.bigmodel.cn/api/anthropic"}}"#)),
            ProviderKind::Zhipu
        );
        // Unknown host → Unknown; token_plan without codingPlanProvider falls
        // back to baseUrl.
        assert_eq!(
            classify_provider(AppType::Pi, &json!({}), Some(r#"{"apiKey":"k","baseUrl":"https://relay.example.test/v1"}"#)),
            ProviderKind::Unknown
        );
        let plan_no_provider = json!({"usage_script": {"templateType": "token_plan"}});
        assert_eq!(
            classify_provider(AppType::Pi, &plan_no_provider, Some(r#"{"apiKey":"k","baseUrl":"https://api.minimax.io/v1"}"#)),
            ProviderKind::MiniMax
        );
        // Malformed settings_config must not panic.
        assert_eq!(
            classify_provider(AppType::Pi, &json!({}), Some("not json")),
            ProviderKind::Unknown
        );
    }

    #[test]
    fn base_url_host_matching_is_strict_about_the_host() {
        assert_eq!(host_of("https://api.z.ai:443/api/coding/paas/v4"), "api.z.ai");
        assert_eq!(host_of("open.bigmodel.cn/api/anthropic"), "open.bigmodel.cn");
        assert_eq!(host_of("https://www.minimax.io"), "www.minimax.io");
        assert_eq!(provider_kind_for_host("api.z.ai"), Some(ProviderKind::Zhipu));
        assert_eq!(provider_kind_for_host("open.bigmodel.cn"), Some(ProviderKind::Zhipu));
        assert_eq!(provider_kind_for_host("api.minimaxi.com"), Some(ProviderKind::MiniMax));
        assert_eq!(provider_kind_for_host("api.minimax.io"), Some(ProviderKind::MiniMax));
        // Substring look-alikes must not match.
        assert_eq!(provider_kind_for_host("notz.ai"), None);
        assert_eq!(provider_kind_for_host("fakebigmodel.cn"), None);
        assert_eq!(provider_kind_for_host("minimaxi.com.evil.test"), None);
    }

    #[test]
    fn app_type_round_trip_and_filter_list() {
        for app in AppType::QUOTA_APPS {
            assert_eq!(AppType::parse(app.as_str()), Some(*app));
        }
        assert_eq!(AppType::parse("claude"), None);
        assert_eq!(AppType::parse("gemini"), None);
        assert_eq!(AppType::QUOTA_APPS.len(), 3);
    }

    #[test]
    fn kind_and_subscription_labels_match_the_report_schema() {
        let cases = [
            (ProviderKind::Chatgpt, "chatgpt", "openai"),
            (ProviderKind::ApiKey, "api_key", "openai"),
            (ProviderKind::Antigravity, "antigravity", "google"),
            (ProviderKind::Zhipu, "zhipu", "zhipu"),
            (ProviderKind::MiniMax, "minimax", "minimax"),
            (ProviderKind::Unknown, "unknown", "unknown"),
        ];
        for (kind, label, subscription) in cases {
            assert_eq!(kind.as_str(), label);
            assert_eq!(kind.subscription_label(), subscription);
            // The label is part of every kind default.
            assert_eq!(kind.default_subscription().label.as_deref(), Some(subscription));
        }
        assert_eq!(ProviderKind::Zhipu.token_plan_provider(), Some(TokenPlanProvider::Zhipu));
        assert_eq!(ProviderKind::Chatgpt.token_plan_provider(), None);
    }

    #[test]
    fn kind_subscription_defaults_are_none_for_api_key_and_unknown_otherwise() {
        assert_eq!(
            ProviderKind::ApiKey.default_subscription(),
            Subscription::NONE.with_label("openai")
        );
        assert_eq!(ProviderKind::ApiKey.default_subscription().active, Some(false));
        for kind in [ProviderKind::Chatgpt, ProviderKind::Antigravity, ProviderKind::Zhipu, ProviderKind::MiniMax, ProviderKind::Unknown] {
            assert_eq!(
                kind.default_subscription(),
                Subscription::UNKNOWN.with_label(kind.subscription_label()),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn load_quota_providers_filters_app_types_and_flags_current() {
        let dir = tempdir().unwrap();
        let paths = CcSwitchPaths::from_root(dir.path()).unwrap();
        let db = ProviderDb::open_for_tests(&paths.database).unwrap();
        create_providers_table(&db);
        insert_provider(&db, "claude-a", "claude", "Claude Relay", "{}", "{}", Some(0), true);
        insert_provider(&db, "gemini-a", "gemini", "Gemini", "{}", "{}", Some(0), false);
        insert_provider(&db, "opencode-a", "opencode", "OpenCode", "{}", "{}", Some(0), false);
        insert_provider(&db, "codex-relay", "codex", "Relay B", r#"{"auth":{"OPENAI_API_KEY":"k"}}"#, "{}", Some(1), false);
        insert_provider(&db, "codex-official", "codex", "OpenAI Official", r#"{"auth":{}}"#, r#"{"providerType":"codex_oauth"}"#, None, true);
        insert_provider(&db, "codex-plan", "codex", "Relay A", r#"{"auth":{"OPENAI_API_KEY":"k"}}"#, r#"{"usage_script":{"templateType":"token_plan","codingPlanProvider":"minimax"}}"#, Some(0), false);
        insert_provider(&db, "agy-old", "agy", "Antigravity Backup", "{}", "{}", Some(1), false);
        insert_provider(&db, "agy-current", "agy", "Antigravity", "{}", "{}", Some(0), true);
        insert_provider(&db, "pi-zhipu", "pi", "Zhipu GLM", r#"{"apiKey":"k","baseUrl":"https://open.bigmodel.cn/api/anthropic"}"#, "{}", Some(0), false);
        insert_provider(&db, "pi-unknown", "pi", "Other", r#"{"apiKey":"k","baseUrl":"https://relay.example.test/v1"}"#, "{}", Some(1), false);

        let providers = load_quota_providers(&paths).unwrap();

        let ids: Vec<&str> = providers.iter().map(|p| p.id.as_str()).collect();
        // claude/gemini/opencode skipped; agy < codex < pi alphabetically;
        // sort_index null goes last inside codex.
        assert_eq!(
            ids,
            ["agy-current", "agy-old", "codex-plan", "codex-relay", "codex-official", "pi-zhipu", "pi-unknown"]
        );
        let by_id = |id: &str| providers.iter().find(|p| p.id == id).unwrap();
        assert_eq!(by_id("codex-official").classify(), ProviderKind::Chatgpt);
        assert!(by_id("codex-official").is_current);
        assert_eq!(by_id("codex-relay").classify(), ProviderKind::ApiKey);
        assert!(!by_id("codex-relay").is_current);
        assert_eq!(by_id("codex-plan").classify(), ProviderKind::MiniMax);
        assert_eq!(by_id("agy-old").classify(), ProviderKind::Antigravity);
        assert!(!by_id("agy-old").is_current);
        assert!(by_id("agy-current").is_current);
        assert_eq!(by_id("pi-zhipu").classify(), ProviderKind::Zhipu);
        assert_eq!(by_id("pi-unknown").classify(), ProviderKind::Unknown);
        assert_eq!(by_id("pi-zhipu").name, "Zhipu GLM");
    }

    #[test]
    fn usage_script_is_decoded_from_meta_without_exposing_secrets() {
        let dir = tempdir().unwrap();
        let paths = CcSwitchPaths::from_root(dir.path()).unwrap();
        let db = ProviderDb::open_for_tests(&paths.database).unwrap();
        create_providers_table(&db);
        insert_provider(
            &db,
            "codex-relay",
            "codex",
            "Relay",
            r#"{"env":{"OPENAI_API_KEY":"settings-key"}}"#,
            r#"{"usage_script":{"enabled":true,"baseUrl":"https://example.test","apiKey":"TEST_SECRET","code":"({ request: { url: \"{{baseUrl}}/v1/usage\" } })"}}"#,
            Some(0),
            true,
        );

        let providers = load_quota_providers(&paths).unwrap();
        let script = providers[0].usage_script().expect("usage_script");
        assert_eq!(script.base_url.as_deref(), Some("https://example.test"));
        assert_eq!(script.api_key.as_deref(), Some("TEST_SECRET"));
        // The Debug output of a record still carries settings_config, so
        // callers must use the JSON report, never `{:?}`, for logging.
        assert!(providers[0].settings_config.is_some());
    }

    #[test]
    fn load_quota_providers_fails_when_database_is_missing() {
        let dir = tempdir().unwrap();
        let paths = CcSwitchPaths::from_root(dir.path()).unwrap();
        let err = load_quota_providers(&paths).unwrap_err().to_string();
        assert!(err.contains("CC Switch database not found"), "{err}");
    }

    #[test]
    fn list_providers_with_no_apps_returns_empty() {
        let dir = tempdir().unwrap();
        let db = ProviderDb::open_for_tests(dir.path().join("cc-switch.db")).unwrap();
        create_providers_table(&db);
        assert!(db.list_providers(&[]).unwrap().is_empty());
    }

    #[test]
    fn is_current_accepts_text_and_real_storage() {
        let dir = tempdir().unwrap();
        let paths = CcSwitchPaths::from_root(dir.path()).unwrap();
        let db = ProviderDb::open_for_tests(&paths.database).unwrap();
        create_providers_table(&db);
        db.connection()
            .execute_batch(
                r#"
                insert into providers (id, app_type, name, settings_config, meta, is_current) values
                    ('pi-a', 'pi', 'A', '{}', '{}', 'true'),
                    ('pi-b', 'pi', 'B', '{}', '{}', 1.0),
                    ('pi-c', 'pi', 'C', '{}', '{}', '0');
                "#,
            )
            .unwrap();
        let providers = load_quota_providers(&paths).unwrap();
        let current: Vec<bool> = providers.iter().map(|p| p.is_current).collect();
        assert_eq!(current, [true, true, false]);
    }
}
