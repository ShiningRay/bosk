# ai-resolver — Bosk AI 冲突合并核心（docs/plan.md §10.6 / issue #54）

纯核心 + HTTP 客户端（无 UI 依赖）。UI 冲突面板的 AI 解决按钮留待后续 UI issue。

## 模块

- `provider`：`AiProvider` trait；内置 `OpenAiCompatibleProvider`（OpenAI / DeepSeek /
  Ollama 本地，`POST {base_url}/chat/completions`）与 `AnthropicProvider`
  （`POST {base_url}/messages`，`x-api-key` + `anthropic-version`）。
  `ProviderConfig { kind, base_url, model, api_key_ref }` **不含明文 token**：
  API key 只从 OS keychain（`CredentialStore`，service = `bosk.ai-resolver`）读取；
  未配置或缺少 key 时 `AiResolver::availability()` 返回 `Unavailable`，调用返回
  `AiError::NotConfigured`。
- `context`：`build_request(file, hunks, options)` / `build_request_default`：
  每个冲突 hunk 前后 ±50 行（可配）、单 stage ≤ 200KB、请求文本 ≤ 200KB；
  默认排除 `Cargo.lock` / `package-lock.json` / `yarn.lock` / `pnpm-lock.yaml` /
  `go.sum` 等 lockfile（可配）；拒绝二进制（扩展名或 NUL/控制字符）；发送前用
  `crash-reporting::Redactor` 脱敏（URL 凭据 / Authorization / token 前缀 /
  key=value / PEM）；`PreparedRequest::summary(provider_label)` 返回
  「将发送约 N 行到 <provider>」；上下文有省略或预算缩减时提示词显式声明
  「已截断」。
- `consent`：`ConsentStore` 按 `repo_key + provider + purpose` 记录到本地 JSON
  （`requires_consent` / `grant_consent` / `revoke`）。默认用途
  `conflict_resolution`；`commit_message` 用途预留且不默认并入。
- `schema`：temperature 固定 0；要求 `{"resolutions":[{"hunk_id","resolution":
  "ours"|"theirs"|"both"|"manual","resolved_text"?,"reason","confidence"}]}`；
  `parse_and_validate` 严格校验（多余字段、未知/重复/缺失 hunk_id、非法
  resolution、confidence 越界、manual 缺 `resolved_text`、空 reason 均拒绝）。
- `resolver`：`AiResolver` 编排「同意 → 上下文构造 → provider → schema」；
  校验/解析失败回退 `ResolveOutcome::Fallback`（仅展示冲突，不崩溃）；成功映射为
  `SuggestedResolution { hunk_id, choice: HunkChoice, reason, confidence }`。
  **只是建议**：不写文件、不 `git add`、不 continue。`apply_accepted_suggestions`
  只在用户接受全部 hunk 后写工作区（仍需显式 `conflict::stage_resolved` /
  `continue_operation`；`abort_operation` 始终可用）。
- `trivial`：平凡冲突启发式（仅空白/换行差异 → 建议 Ours；import 排序差异 →
  建议按字典序合并的 Manual）；`TrivialQueue` 状态机
  `Idle → Running ⇄ Paused → Completed`，`pause` / `resume` / `skip` / `accept`
  非法转换返回 `QueueError::InvalidTransition`。

## 安全不变量

1. AI 输出永远不会自动写文件 / stage / continue / commit。
2. 未同意不发请求；同意记录 JSON 不含 API key。
3. API key 只出现在 keychain 与 provider 请求头；不进入 `ProviderConfig`、日志、
   错误消息或发送 payload（错误文本会替换 key 明文并套用通用脱敏）。
4. lockfile / 二进制 / 超限文件在发请求前被拒绝。

## 测试（不联网）

测试使用本地 `TcpListener` mock HTTP server 与真实临时 git 仓库（不 mock git）：

- `tests/redaction_and_context.rs`：脱敏、±50 行窗口、50 行可配、200KB 单文件与
  请求预算截断/显式声明、lockfile 可配排除、二进制拒绝、统计数字与 summary。
- `tests/consent_and_schema.rs`：同意门控（未同意 0 请求）、本地 JSON 持久化与
  revoke、用途隔离、损坏/版本校验、合法映射、12 类 schema 违规与非法 JSON 回退、
  自定义 provider 插件。
- `tests/providers_and_errors.rs`：OpenAI-compatible / Ollama 本地 / Anthropic
  请求形状（URL/头/体/temperature 0）、401/429/500/超时/网络/非法 JSON/非法
  schema 映射与 key 脱敏、未配置/缺 key 明确不可用。
- `tests/conflict_e2e.rs`：真实 git merge 与 rebase 冲突 → `conflict` 读三方 →
  mock provider 建议（工作区仍 UU、未 add）→ 模拟 Accept → 只写工作区 →
  显式 `stage_resolved` → 显式 `continue_operation`；部分接受拒绝写入；Abort 路径。
- `tests/trivial_queue.rs`：空白/换行差异、import 排序、真实代码冲突、平凡/剩余
  切分、队列 pause/resume/skip/accept 状态机与空队列。

## 限制

- 本 crate 不包含 `commit-msg` 生成能力（docs/plan.md §10.7 留待后续 issue）。
- 未做真实公网 provider 调用验证（测试全程本地 mock server，不联网）。
- `build_request` 以每个 hunk 为单位输出三方窗口；相邻 hunk 的窗口可能重叠并
  重复计入「约 N 行」统计（`约` 为近似值）。
