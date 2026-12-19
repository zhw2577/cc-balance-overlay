# CC Balance Overlay (quota CLI)

<p align="center">
  <strong>One-shot CLI that prints the remaining quota of every CC Switch provider as JSON.</strong>
</p>

<p align="center">
  <a href="README.zh-CN.md">简体中文</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#output-schema">Output schema</a>
</p>

<p align="center">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2021-orange?logo=rust&logoColor=white">
  <img alt="License" src="https://img.shields.io/badge/license-MIT-green">
</p>

`cc-balance-overlay` runs once, queries the quota of all supported providers
configured in [CC Switch](https://github.com/farion1231/cc-switch), prints a
single JSON document on stdout and exits. There is no window, tray icon,
background refresh, update check or message loop.

It is built to be the quota source for agent runtimes that route requests
between models dynamically: run it, parse the JSON, pick a provider whose
window still has budget.

Supported providers:

| CC Switch `app_type` | `kind` | Quota source |
| --- | --- | --- |
| `codex` (ChatGPT / OAuth login) | `chatgpt` | `chatgpt.com/backend-api/wham/usage` |
| `codex` (API key) | `api_key` | the provider's `usage_script` (`/v1/usage`) |
| `codex` / `pi` (Zhipu GLM coding plan) | `zhipu` | `open.bigmodel.cn` / `api.z.ai` quota endpoint |
| `codex` / `pi` (MiniMax coding plan) | `minimax` | `api.minimaxi.com` coding-plan endpoint |
| `agy` (Antigravity) | `antigravity` | the local `agy` CLI |

Other CC Switch app types (`claude`, `gemini`, ...) are skipped.

## Quick start

Requirements:

- CC Switch installed and configured (`~/.cc-switch/cc-switch.db`)
- For Antigravity quota: the `agy` CLI installed and logged in
- To build: a stable Rust toolchain and a C toolchain (MSVC Build Tools or
  MinGW-w64) for the bundled SQLite

```powershell
cargo test
cargo build --release
.\target\release\cc-balance-overlay.exe --pretty
```

Copy `target\release\cc-balance-overlay.exe` wherever you want to call it
from. The binary has no runtime dependencies besides the Windows system
libraries and reads only the files listed under [How it works](#how-it-works).

## Usage

```text
cc-balance-overlay [--json | --pretty] [--provider <id>] [--timeout <secs>]
```

| Option | Description |
| --- | --- |
| `--json` | compact JSON output (default) |
| `--pretty` | indented JSON output |
| `--provider <id>` | only query the provider with this CC Switch id (an exact provider name also works) |
| `--timeout <secs>` | per-provider timeout in seconds (default `20`) |
| `-h`, `--help` | show help |
| `-V`, `--version` | show the version |

All diagnostics go to stderr; stdout carries exactly one JSON document.

### Exit codes

| Code | Meaning |
| --- | --- |
| `0` | at least one provider query succeeded (failed providers are listed with `"valid": false`) |
| `1` | no provider query succeeded (the report is still printed) |
| `2` | the CC Switch directory or database could not be read |
| `3` | invalid arguments |

## Output schema

```json
{
  "schema_version": 1,
  "fetched_at": "2026-01-15T12:00:00Z",
  "providers": [
    {
      "id": "<cc-switch providers.id>",
      "app": "codex",
      "name": "<providers.name>",
      "kind": "chatgpt",
      "subscription": { "label": "openai", "active": true, "tier": "plus", "source": "vendor-api" },
      "current": true,
      "valid": true,
      "message": null,
      "windows": {
        "five_hour": { "remaining_percent": 73.4, "reset_at": "2026-01-15T17:00:00Z" },
        "weekly":   { "remaining_percent": 87.1, "reset_at": "2026-01-22T12:00:00Z" }
      }
    },
    {
      "id": "provider-b",
      "app": "agy",
      "name": "Antigravity",
      "kind": "antigravity",
      "subscription": { "label": "google", "active": true, "tier": "pro", "source": "declared" },
      "current": true,
      "valid": true,
      "message": null,
      "windows": {
        "five_hour": null,
        "weekly": { "remaining_percent": 100.0, "reset_at": "2026-01-26T05:52:53Z" }
      }
    }
  ]
}
```

| Field | Meaning |
| --- | --- |
| `schema_version` | `1`; bumped on incompatible changes |
| `fetched_at` | RFC 3339, UTC, when the report was produced |
| `providers[]` | one entry per enumerated provider, in CC Switch order (`app_type`, `sort_index`, `name`) |
| `id`, `name` | copied from the CC Switch `providers` table |
| `app` | `codex`, `agy` or `pi` |
| `kind` | `chatgpt`, `api_key`, `antigravity`, `zhipu`, `minimax` or `unknown` |
| `subscription` | object with exactly `label`, `active`, `tier`, `source` — see [The `subscription` field](#the-subscription-field) |
| `subscription.label` | vendor family: `openai`, `google`, `zhipu`, `minimax` or `unknown` (the string this field carried before it became an object) |
| `subscription.active` | `true` / `false` when the subscription state is known, `null` = unknown |
| `subscription.tier` | lower-case plan tier (`free`, `plus`, `pro`, `max`, ...) or `null` = unknown |
| `subscription.source` | `vendor-api` (read from the vendor's endpoint), `declared` (set by the user in CC Switch) or `null` |
| `current` | CC Switch `providers.is_current` |
| `valid` | `true` when a quota was read; `false` when the provider was skipped or the query failed |
| `message` | `null` on success; otherwise why the provider is not `valid` |
| `windows.five_hour`, `windows.weekly` | `null` when the provider does not report that window |
| `remaining_percent` | remaining share of the window, `0`–`100`, rounded to two decimals |
| `reset_at` | RFC 3339 reset time; an empty string when the provider did not report one |

Notes:

- A missing window is `null`, never `0`.
- API-key relays that only report a monetary balance have no windows; their
  balance is summarised in `message` (for example `balance: 12.5 USD (no
  rate-limit windows)`) while `valid` stays `true`.
- Antigravity rows that are not the currently logged-in account are reported
  with `valid: false` and the message `agy 只能查当前登录账号`, because the
  `agy` CLI can only report the account it is logged in with.
- `name` is whatever the user typed into CC Switch; treat it as display text.

### The `subscription` field

Every provider carries a `subscription` object with exactly four keys:

```json
"subscription": { "label": "openai", "active": true, "tier": "plus", "source": "vendor-api" }
```

Gate on `active` and `tier`; treat `null` as *not known*, never as `false`.
`schema_version` stays `1` — the `label` is the string the field used to be.

Where the facts come from:

| `kind` | `source` | How `active` / `tier` are determined |
| --- | --- | --- |
| `chatgpt` | `vendor-api` | top-level `plan_type` of `chatgpt.com/backend-api/wham/usage` (`free`, `go`, `plus`, `pro`, `team`, `business`, `edu`, `enterprise`, lower-cased as-is). `free` ⇒ `active: false`, every other plan ⇒ `active: true`. Known even when no window parsed. |
| `zhipu` | `vendor-api` | an answered `quota/limit` query ⇒ `active: true`; `data.level` (`pro`, `max`, ...) becomes `tier` |
| `minimax` | `vendor-api` | an answered `coding_plan/remains` query with an active window ⇒ `active: true`; the endpoint has no plan name, so `tier` is `null` unless declared. `current_interval_status != 1` ⇒ `active: false` with `valid: false` |
| `api_key` | `null` | pay-as-you-go relay: no subscription concept, `active: false`, `tier: null` |
| `antigravity` | `null` | `agy --print /usage` reports windows only and no other `agy` command exposes the plan, so everything is `null` unless declared. (`/account`, `/plan`, `/status` are **not** `agy` commands — in print mode they are sent to the model.) |
| any failed / skipped query | `null` | nothing is claimed |

#### Declaring a tier

Providers whose endpoint does not reveal the plan (Antigravity) or whose
value you want to pin can declare it in CC Switch, inside the provider's
`usage_script` (any provider row may carry one):

```json
"usage_script": {
  "templateType": "official_subscription",
  "subscription": { "tier": "pro", "active": true }
}
```

- `tier` is lower-cased; `active` is optional and defaults to `true` when a
  `tier` is given (`"active": false` says "tier X, but expired").
- A declaration wins over anything the endpoint left unknown (`source:
  "declared"`), including the `api_key` default.
- When the endpoint also reports a value, the endpoint wins field by field
  and the declaration only fills the gaps; a contradicting tier is reported
  in `message` as `declared tier X differs from vendor tier Y` (and
  likewise for `active`). The note never contains a provider name or id.

## How it works

The tool only reads:

- `~/.cc-switch/cc-switch.db` — opened read-only (`providers` table:
  `app_type`, `name`, `meta`, `settings_config`, `is_current`, `sort_index`)
- `~/.codex/auth.json` — read-only fallback for the ChatGPT OAuth token when
  a Codex provider's `settings_config` carries no tokens
- The `agy` CLI — `agy --print /usage --output-format json`; no Google
  endpoint or credential store is contacted directly

Provider classification:

- `codex` with `settings_config.auth_mode == "chatgpt"` or
  `meta.providerType == "codex_oauth"` → `chatgpt`
- `meta.usage_script.templateType == "token_plan"` with
  `codingPlanProvider` `zhipu` / `minimax` → `zhipu` / `minimax`
- `pi` providers without a usage script are recognised by the host of their
  `baseUrl` (`bigmodel.cn`, `z.ai` → `zhipu`; `minimaxi.com`, `minimax.io` →
  `minimax`)
- any other `codex` provider → `api_key`; `agy` → `antigravity`; the rest →
  `unknown`

The `enabled` flag of a CC Switch `usage_script` is ignored: CC Switch only
uses it to decide whether *it* polls the endpoint in the background, while
this tool is invoked on purpose.

Nothing is written to CC Switch, Codex, Antigravity or any credential
store, and no token, API key or `settings_config` content is ever printed.

## Troubleshooting

- Exit code `2`: CC Switch is not installed for this user, or the database
  cannot be opened. Check `~/.cc-switch/cc-switch.db`.
- `"valid": false` with `"agy CLI not found"`: install the `agy` CLI or
  ignore the entry.
- `"valid": false` with `"no usage_script configured for this provider"`:
  the relay has no balance script in CC Switch, so there is nothing to query.
- `"valid": false` with `"no ChatGPT login token available for this provider"`:
  the Codex provider is marked as a ChatGPT login but neither its
  `settings_config` nor `~/.codex/auth.json` holds an OAuth token.
- `"valid": false` with `timed out`: raise `--timeout` or check the network.

## License

MIT
