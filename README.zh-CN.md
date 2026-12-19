# CC Balance Overlay（额度查询 CLI）

<p align="center">
  <strong>一次性执行，把 CC Switch 里所有订阅的剩余额度以 JSON 打到 stdout。</strong>
</p>

<p align="center">
  <a href="README.md">English</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#输出-schema">输出 schema</a>
</p>

<p align="center">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2021-orange?logo=rust&logoColor=white">
  <img alt="License" src="https://img.shields.io/badge/license-MIT-green">
</p>

`cc-balance-overlay` 跑一次、查完 [CC Switch](https://github.com/farion1231/cc-switch) 中所有支持的 provider 的额度、把一个 JSON 文档打到 stdout、退出。没有窗口、托盘图标、后台刷新、更新检查或消息循环。

它是为需要动态在多个模型之间路由请求的 agent 运行时准备的额度来源：执行一次，解析 JSON，挑一个窗口还有预算的 provider。

支持的 provider：

| CC Switch `app_type` | `kind` | 额度来源 |
| --- | --- | --- |
| `codex`（ChatGPT / OAuth 登录） | `chatgpt` | `chatgpt.com/backend-api/wham/usage` |
| `codex`（API key） | `api_key` | provider 自带的 `usage_script`（`/v1/usage`） |
| `codex` / `pi`（智谱 GLM 编码套餐） | `zhipu` | `open.bigmodel.cn` / `api.z.ai` 额度接口 |
| `codex` / `pi`（MiniMax 编码套餐） | `minimax` | `api.minimaxi.com` coding-plan 接口 |
| `agy`（Antigravity） | `antigravity` | 本机 `agy` CLI |

其它 app_type（`claude`、`gemini` 等）会被跳过。

## 快速开始

前置条件：

- 已安装并配置 CC Switch（`~/.cc-switch/cc-switch.db`）
- 查 Antigravity 额度需要本机 `agy` CLI 已安装并登录
- 从源码构建需要稳定版 Rust 工具链，以及一个 C 工具链（MSVC Build Tools 或 MinGW-w64）用来编译内置的 SQLite

```powershell
cargo test
cargo build --release
.\target\release\cc-balance-overlay.exe --pretty
```

把 `target\release\cc-balance-overlay.exe` 复制到任意你想调用它的位置即可。二进制除了 Windows 系统库外没有其它运行时依赖，也只读取[工作原理](#工作原理)里列出的文件。

## 用法

```text
cc-balance-overlay [--json | --pretty] [--provider <id>] [--timeout <secs>]
```

| 参数 | 说明 |
| --- | --- |
| `--json` | 紧凑 JSON 输出（默认） |
| `--pretty` | 带缩进的 JSON 输出 |
| `--provider <id>` | 只查这个 CC Switch provider id（精确名称也可以） |
| `--timeout <secs>` | 单个 provider 的超时秒数（默认 `20`） |
| `-h`, `--help` | 显示帮助 |
| `-V`, `--version` | 显示版本 |

所有诊断信息走 stderr；stdout 只有一个 JSON 文档。

### 退出码

| 退出码 | 含义 |
| --- | --- |
| `0` | 至少一个 provider 查询成功（失败的 provider 以 `"valid": false` 列出） |
| `1` | 没有任何 provider 查询成功（报告仍会打印） |
| `2` | cc-switch 目录或数据库无法读取 |
| `3` | 参数错误 |

## 输出 schema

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

| 字段 | 含义 |
| --- | --- |
| `schema_version` | 固定为 `1`，不兼容变更时递增 |
| `fetched_at` | 报告生成时间，RFC 3339，UTC |
| `providers[]` | 每个枚举到的 provider 一项，按 CC Switch 顺序（`app_type`、`sort_index`、`name`） |
| `id`、`name` | 直接取自 CC Switch 的 `providers` 表 |
| `app` | `codex`、`agy` 或 `pi` |
| `kind` | `chatgpt`、`api_key`、`antigravity`、`zhipu`、`minimax` 或 `unknown` |
| `subscription` | 固定包含 `label`、`active`、`tier`、`source` 四个键的对象，见 [subscription 字段](#subscription-字段) |
| `subscription.label` | 厂商归属：`openai`、`google`、`zhipu`、`minimax` 或 `unknown`（即该字段变成对象之前所承载的字符串） |
| `subscription.active` | 订阅状态已知时为 `true` / `false`，`null` = 未知 |
| `subscription.tier` | 小写档位名（`free`、`plus`、`pro`、`max` 等），`null` = 未知 |
| `subscription.source` | `vendor-api`（厂商接口读到）、`declared`（用户在 CC Switch 里声明）或 `null` |
| `current` | CC Switch 的 `providers.is_current` |
| `valid` | 读到额度为 `true`；provider 被跳过或查询失败为 `false` |
| `message` | 成功时为 `null`；否则说明为什么不是 `valid` |
| `windows.five_hour`、`windows.weekly` | provider 没有该窗口时为 `null` |
| `remaining_percent` | 窗口剩余百分比，`0`–`100`，保留两位小数 |
| `reset_at` | 重置时间，RFC 3339；provider 未提供时为空字符串 |

说明：

- 缺失的窗口是 `null`，绝不是 `0`。
- 只返回余额（金额）的 API key 中转站没有窗口；余额会写在 `message` 里（例如 `balance: 12.5 USD (no rate-limit windows)`），`valid` 仍为 `true`。
- 不是当前登录账号的 Antigravity 行会以 `valid: false` 和消息 `agy 只能查当前登录账号` 报告，因为 `agy` CLI 只能查它当前登录的账号。
- `name` 是用户在 CC Switch 里填的原文，当作展示文本对待。

### subscription 字段

每个 provider 都带一个 `subscription` 对象，固定四个键：

```json
"subscription": { "label": "openai", "active": true, "tier": "plus", "source": "vendor-api" }
```

门禁看 `active` 和 `tier`；`null` 表示**未知**，绝不当成 `false`。`schema_version` 仍为 `1`——`label` 就是该字段原来承载的字符串。

各来源的判定：

| `kind` | `source` | `active` / `tier` 如何得到 |
| --- | --- | --- |
| `chatgpt` | `vendor-api` | `chatgpt.com/backend-api/wham/usage` 顶层的 `plan_type`（`free`、`go`、`plus`、`pro`、`team`、`business`、`edu`、`enterprise`，原样小写化）。`free` ⇒ `active: false`，其他计划 ⇒ `active: true`。即使没有解析到窗口也能得到档位。 |
| `zhipu` | `vendor-api` | `quota/limit` 成功返回 ⇒ `active: true`；`data.level`（`pro`、`max` 等）作为 `tier` |
| `minimax` | `vendor-api` | `coding_plan/remains` 成功返回且窗口激活 ⇒ `active: true`；接口没有套餐名，`tier` 为 `null`（除非声明）。`current_interval_status != 1` ⇒ `active: false` 且 `valid: false` |
| `api_key` | `null` | 按量中转站：没有订阅概念，`active: false`，`tier: null` |
| `antigravity` | `null` | `agy --print /usage` 只给窗口，`agy` 没有其他命令暴露套餐，因此全部 `null`（除非声明）。`/account`、`/plan`、`/status` **不是** `agy` 命令——print 模式下会被当成提示词发给模型。 |
| 任何失败 / 跳过的查询 | `null` | 不做任何声称 |

#### 声明档位

接口不暴露套餐的 provider（Antigravity）或想固定取值的 provider，可以在 CC Switch 的 `usage_script` 里声明（任何 provider 行都可带）：

```json
"usage_script": {
  "templateType": "official_subscription",
  "subscription": { "tier": "pro", "active": true }
}
```

- `tier` 会被小写化；`active` 可选，给了 `tier` 时默认为 `true`（`"active": false` 表示「档位是 X，但已过期」）。
- 声明优先于接口没探到的值（`source: "declared"`），包括 `api_key` 的默认值。
- 接口也给出了值时，按字段以接口为准，声明只补缺口；档位冲突会写进 `message`：`declared tier X differs from vendor tier Y`（`active` 同理）。该提示不含 provider 名称或 id。

## 工作原理

工具只读以下内容：

- `~/.cc-switch/cc-switch.db`——以只读方式打开（`providers` 表：`app_type`、`name`、`meta`、`settings_config`、`is_current`、`sort_index`）
- `~/.codex/auth.json`——当某个 Codex provider 的 `settings_config` 里没有 token 时，作为 ChatGPT OAuth token 的只读兜底
- `agy` CLI——`agy --print /usage --output-format json`；不直接访问 Google 的接口或凭据存储

provider 判定：

- `codex` 且 `settings_config.auth_mode == "chatgpt"` 或 `meta.providerType == "codex_oauth"` → `chatgpt`
- `meta.usage_script.templateType == "token_plan"` 且 `codingPlanProvider` 为 `zhipu` / `minimax` → `zhipu` / `minimax`
- 没有 usage script 的 `pi` provider 按 `baseUrl` 的主机名识别（`bigmodel.cn`、`z.ai` → `zhipu`；`minimaxi.com`、`minimax.io` → `minimax`）
- 其它 `codex` provider → `api_key`；`agy` → `antigravity`；其余 → `unknown`

CC Switch `usage_script` 里的 `enabled` 标志会被忽略：它只决定 CC Switch 自己是否在后台轮询该接口，而本工具是被主动调用的。

不会向 CC Switch、Codex、Antigravity 或任何凭据存储写入任何内容，也不会打印 token、API key 或 `settings_config` 原文。

## 常见问题

- 退出码 `2`：当前用户没有安装 CC Switch，或数据库无法打开。检查 `~/.cc-switch/cc-switch.db`。
- `"valid": false` 且消息为 `"agy CLI not found"`：安装 `agy` CLI，或忽略这一项。
- `"valid": false` 且消息为 `"no usage_script configured for this provider"`：该中转站在 CC Switch 里没有余额脚本，无额可查。
- `"valid": false` 且消息为 `"no ChatGPT login token available for this provider"`：该 Codex provider 被标记为 ChatGPT 登录，但它的 `settings_config` 和 `~/.codex/auth.json` 里都没有 OAuth token。
- `"valid": false` 且消息含 `timed out`：调大 `--timeout` 或检查网络。

## 许可证

MIT
