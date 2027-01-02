# ai-resolver — Bosk AI 冲突合并与提交信息生成核心

覆盖 `docs/plan.md` §10.6（issue #54）与 §10.7（issue #55）。纯核心 + HTTP 客户端
（无 UI 依赖）。冲突面板 / 提交面板的按钮与草稿待确认态留待后续 UI issue。

## 模块

- `provider`：`AiProvider` trait；内置 `OpenAiCompatibleProvider`（OpenAI / DeepSeek /
  Ollama 本地，`POST {base_url}/chat/completions`）与 `AnthropicProvider`
  （`POST {base_url}/messages`，`x-api-key` + `anthropic-version`）。
  `ProviderConfig { kind, base_url, model, api_key_ref }` **不含明文 token**：
  API key 只从 OS keychain（`CredentialStore`，service = `bosk.ai-resolver`）读取；
  未配置或缺少 key 时 `AiResolver::availability()` 返回 `Unavailable`，调用返回
  `AiError::NotConfigured`。`AiProvider::complete(CompletionRequest)` 提供通用文本
  补全（提交信息生成）；旧插件未实现时默认返回不支持，不影响 `resolve`。
- `context`（§10.6）：`build_request(file, hunks, options)` / `build_request_default`：
  每个冲突 hunk 前后 ±50 行（可配）、单 stage ≤ 200KB、请求文本 ≤ 200KB；
  默认排除 `Cargo.lock` / `package-lock.json` / `yarn.lock` / `pnpm-lock.yaml` /
  `go.sum` 等 lockfile（可配）；拒绝二进制（扩展名或 NUL/控制字符）；发送前用
  `crash-reporting::Redactor` 脱敏（URL 凭据 / Authorization / token 前缀 /
  key=value / PEM）；`PreparedRequest::summary(provider_label)` 返回
  「将发送约 N 行到 <provider>」；上下文有省略或预算缩减时提示词显式声明
  「已截断」。
- `consent`：`ConsentStore` 按 `repo_key + provider` 记录 `purposes` 集合并持久化到
  本地 JSON（version 1；兼容旧版单用途 `purpose` 字段读取，不会自动并入其它用途）。
  默认/兼容 API `grant_consent` / `requires_consent` / `revoke` 面向
  `conflict_resolution`；集合适配 `grant_consents(repo, provider, &[ConsentPurpose::ConflictResolution, ConsentPurpose::CommitMessage])`；
  单用途 `grant_consent_for(repo, provider, PURPOSE_*)`。只有冲突合并同意不覆盖
  `commit_message`，反之亦然。
- `schema`（§10.6）：temperature 固定 0；要求 `{"resolutions":[{"hunk_id","resolution":
  "ours"|"theirs"|"both"|"manual","resolved_text"?,"reason","confidence"}]}`；
  `parse_and_validate` 严格校验（多余字段、未知/重复/缺失 hunk_id、非法
  resolution、confidence 越界、manual 缺 `resolved_text`、空 reason 均拒绝）。
- `resolver`：`AiResolver` 编排「同意 → 上下文构造 → provider → schema」；
  校验/解析失败回退 `ResolveOutcome::Fallback`（仅展示冲突，不崩溃）；成功映射为
  `SuggestedResolution { hunk_id, choice: HunkChoice, reason, confidence }`。
  **只是建议**：不写文件、不 `git add`、不 continue。`apply_accepted_suggestions`
  只在用户接受全部 hunk 后写工作区（仍需显式 `conflict::stage_resolved` /
  `continue_operation`；`abort_operation` 始终可用）。
- `trivial`（§10.6）：平凡冲突启发式（仅空白/换行差异 → 建议 Ours；import 排序
  差异 → 建议按字典序合并的 Manual）；`TrivialQueue` 状态机
  `Idle → Running ⇄ Paused → Completed`，`pause` / `resume` / `skip` / `accept`
  非法转换返回 `QueueError::InvalidTransition`。
- `commit_context`（§10.7）：子进程 git CLI argv（`-C <repo>`，只读命令）提取与本次
  提交精确一致的上下文（三支）：
  - 普通提交 `CommitMode::Normal`：`git diff --cached`（仅暂存区）；
  - Amend `CommitMode::Amend`：`git diff --cached HEAD~1` + 原提交信息；root commit
    无 `HEAD~1` 时与空树对比（SHA-1 / SHA-256 空树哈希），merge commit 用 `HEAD^1`；
  - `commit -a` 等价 `CommitMode::All`：`git diff HEAD`；
  - 未跟踪文件从 `status --porcelain=v1 -z` 取文件名清单并在提示词提示「先暂存再生成」，
    绝不读取其内容当 diff；
  - 禁用条件 = 按提交路径算出的 diff 为空（含空提交的纯改信息 amend），返回
    `AiError::Disabled(DisabledReason::EmptyDiff)`，不发任何请求；
  - 工作区未暂存修改在 Normal / Amend 下绝不进入上下文，仅 All 模式按 `commit -a`
    语义包含已跟踪文件的未暂存修改；
  - 有界：`--stat` + 逐文件 unified diff 与整条用户提示词均 ≤ `max_context_bytes`
    （默认 200KB）；截断时提示词显式声明「已截断」；排除 lockfile / 二进制（扩展名
    或 numstat `-`）/ 生成文件（`dist/`、`*.min.js`、`*.map`、`*.generated.*` 等）；
    附最近 5–10 条提交主题做风格检测（conventional commits、中/英文、subject 上限
    50/72）；发送前统一 `Redactor` 脱敏。
- `commit_message`（§10.7）：结构化 JSON `{ subject, body?, type, confidence }` 严格
  schema 校验（允许 Markdown 代码围栏）；失败回退纯文本解析（首行 subject，其余
  body；拒绝 JSON 形态垃圾）；`CommitMessageDraft { subject, body, type, confidence,
  tree_hash, source }`（只生成草稿，绝不自动提交）；subject 按仓库历史惯例截到
  ≤50/72 字符；安全清理：剔除未在分支名中独立出现的 `#123` 引用与 URL，默认剔除
  `Co-Authored-By` 等 AI 署名 trailer（`with_allow_ai_trailer(true)` 才保留）；
  provider 失败 / 无有效输出静默回退规则模板「修改 X 个文件，新增 Y 行，删除 Z 行」
  （`with_rule_template_fallback(false)` 可关闭）。
- 树哈希与缓存：生成时记录 `git write-tree` 暂存区树哈希到草稿；`draft.is_draft_stale(current_index)`
  检测 index 变化；`AiResolver` 按树哈希（连同仓库 / 模式 / provider / 风格上下文）
  缓存成功草稿，同一暂存内容不重复请求 provider；`clear_commit_cache()` 清空。

## 安全不变量

1. AI 输出永远不会自动写文件 / stage / continue / commit；commit-msg 只产生草稿。
2. 未同意不发请求；`conflict_resolution` 与 `commit_message` 同意按用途集合隔离；
   同意记录 JSON 不含 API key。
3. API key 只出现在 keychain 与 provider 请求头；不进入 `ProviderConfig`、日志、
   错误消息或发送 payload（错误文本会替换 key 明文并套用通用脱敏）。
4. lockfile / 二进制 / 生成文件 / 超限内容不进入上下文；截断显式声明。
5. 模型输出不得编造 issue 号或链接；不自动追加 AI 署名 trailer（显式开启除外）。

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
- `tests/commit_context.rs`：普通 / Amend / root / merge amend / `commit -a` 真实
  git 上下文；工作区脏未暂存不发请求且不进 prompt（含同文件暂存+未暂存）；未跟踪
  文件仅列名并提示先暂存；空 diff（含空提交纯改信息 amend）禁用；lockfile / 二进制
  / 生成文件排除但计入统计；>200KB 截断声明与硬预算；风格检测（conventional /
  中文两套 fixture 与 5–10 条限制）；脱敏；树哈希随 index 变化；SHA-256 空树。
- `tests/commit_output.rs`：结构化 JSON draft 字段与序列化；schema 违规矩阵、代码
  围栏 JSON、纯文本回退；provider 500 / 空输出 → 规则模板统计文案（及关闭开关）；
  未验证 issue 引用 / URL / `Co-Authored-By` 清理与 `allow_ai_trailer` 显式开启；
  subject 50/72 截断与中文 fixture；树哈希缓存命中 / 失效 / 清空；同意按用途集合
  隔离与持久化、旧版单用途兼容、撤销；内置 provider `complete` 请求形状。

## 限制

- 未做真实公网 provider 调用验证（测试全程本地 mock server，不联网）。
- `build_request` 以每个 hunk 为单位输出三方窗口；相邻 hunk 的窗口可能重叠并
  重复计入「约 N 行」统计（`约` 为近似值）。
- commit-msg 上下文关闭 rename 检测（`--no-renames`），重命名按删除 + 新增展示
  （内容仍精确等于提交内容）。
- 树哈希按 `docs/plan.md` §10.7 绑定暂存区（`git write-tree`）；`commit -a` 模式下
  生成后仅改动未暂存工作区内容不会改变暂存区树哈希，因此不会触发草稿过期提示。
- `git write-tree` 可能向对象库写入缺失的树对象（不改变 index、工作区或 HEAD）。
- `parse_plain_text_commit_message` 拒绝 JSON 形态文本，避免把 schema 违规的 JSON
  当提交信息；此路径最终回退规则模板。
