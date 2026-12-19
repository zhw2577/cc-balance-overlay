# ARCHITECTURE

## 文件职责

- `src/main.rs`：一次性 CLI 入口。手写参数解析（`--json` / `--pretty` / `--provider` / `--timeout` / `--help` / `--version`）、退出码（0 / 1 / 2 / 3）、逐 provider 查询编排、JSON 报告 schema（`QuotaReport` / `ProviderQuota` / `QuotaWindows` / `QuotaWindow`）与序列化。
- `src/ccswitch.rs`：只读读取 CC Switch。定位 `~/.cc-switch/cc-switch.db`，枚举 `app_type ∈ {codex, agy, pi}` 的 `providers` 行（含 `is_current`），并把每行分类为 `ProviderKind`（chatgpt / api_key / antigravity / zhipu / minimax / unknown）。
- `src/usage.rs`：HTTP 额度查询与解析。ChatGPT `wham/usage`、API key 中转站的 `usage_script` `/v1/usage`、智谱 / MiniMax `token_plan` 编码套餐接口；统一产出 `BalanceSnapshot`（主窗口 + 可选周窗 + `main_is_weekly` 标记）。
- `src/antigravity.rs`：执行 `agy --print /usage --output-format json`（带超时、无控制台窗口），解析 `command.data.groups[]` 中名称含 Gemini 的组，产出 `AgUsage`（`five_hour` / `weekly`，缺失为 `None`）。
- `src/lib.rs`：导出 `antigravity`、`ccswitch`、`usage` 三个模块。
- `README.md` / `README.zh-CN.md`：用户说明（构建、用法、输出 schema、支持的 provider、只读范围）。
- `CONTEXT.md`：历史任务记录。
- `lessons.md`：历史经验沉淀。

## 调用关系

`main.rs` 解析参数 → `ccswitch::load_quota_providers` 只读打开数据库并分类 → 对每个 provider 调用 `plan_query` 决定查询方式（agy 非当前账号直接跳过；chatgpt / api_key / token_plan / antigravity）→ `usage.rs` 或 `antigravity.rs` 执行查询 → 结果统一映射到报告 schema → `serde_json` 打到 stdout → 按成功与否返回退出码。

## 关键决定

- 纯一次性 CLI：没有窗口、托盘、消息循环、更新检查，也不写任何文件；配置来源只有 CC Switch 数据库、`~/.codex/auth.json` 兜底和 `agy` CLI。
- 退出码区分"至少一个成功"（0）、"全部失败但仍输出报告"（1）、"cc-switch 不可读"（2）、"参数错误"（3）。
- 报告 schema 固定（`schema_version: 1`）：缺失的窗口为 `null` 而不是 0；`reset_at` 在 provider 未提供时为空字符串；绝不输出 token、api key 或 `settings_config` 原文，错误 message 中的邮箱会被脱敏。
- `usage_script.enabled` 被忽略：它只控制 CC Switch 自己是否后台轮询，本工具是被主动调用的。
- Antigravity 只通过 `agy` CLI 查询，不碰 Google 接口或 keyring；非当前登录账号的 agy 行直接 `valid:false`，不执行查询。
- 智谱 / MiniMax 优先按 `meta.usage_script.templateType == "token_plan"` + `codingPlanProvider` 识别，没有 usage script 的 pi provider 再按 `baseUrl` 主机名识别。
