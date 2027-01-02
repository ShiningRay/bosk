//! # ai-resolver — Bosk AI 冲突合并与提交信息生成核心
//!
//! 覆盖 docs/plan.md §10.6（需求⑥，issue #54）与 §10.7（需求⑦，issue #55）。
//!
//! 纯核心 + HTTP 客户端，无 UI 依赖（冲突面板 AI 按钮留待后续 UI issue）。
//!
//! ## 能力
//! 1. **Provider 可插拔（BYOK）**：[`AiProvider`] trait；内置 OpenAI-compatible
//!    （OpenAI / DeepSeek / Ollama 本地，base_url 可配）与 Anthropic Messages API
//!    实现；[`ProviderConfig`] 只存 `kind / base_url / model / api_key_ref`，
//!    **API key 只从 OS keychain（[`CredentialStore`]）读取**；未配置时
//!    [`AiResolver::availability`] 明确返回不可用，调用返回 [`AiError::NotConfigured`]。
//! 2. **上下文安全**：[`build_request`] 生成冲突 hunk ±50 行（可配）三方上下文；
//!    单文件 ≤ 200KB、排除二进制与 lockfile（可配）；发送前应用可配置脱敏
//!    （复用 `crash-reporting::Redactor`：URL 凭据 / Authorization / token 前缀 /
//!    key=value / PEM）；返回 [`PreparedRequest::summary`]「将发送约 N 行到
//!    &lt;provider&gt;」；截断时提示词显式声明。
//! 3. **同意门控**：[`ConsentStore`] 按 `repo_key + provider`（+ 用途）记录于本地
//!    JSON；`requires_consent` / `grant_consent` / `revoke`；未同意时拒绝发送并
//!    返回 [`AiError::ConsentRequired`]。
//! 4. **Prompt & 结构化输出**：temperature 固定 0；要求 JSON
//!    `{"resolutions":[...]}`；[`schema::parse_and_validate`] 严格校验（hunk_id
//!    必须存在于请求、字段不许多余、confidence 0..1、manual 必须带 resolved_text）；
//!    校验失败编排层回退 [`ResolveOutcome::Fallback`]（仅展示冲突，不崩溃）。
//! 5. **与 `conflict` 集成**：[`SuggestedResolution`] 映射为 `HunkChoice` 建议；
//!    **只是建议**，不写文件、不 `git add`、不 continue；用户 Accept 后由调用方
//!    显式调用 [`apply_accepted_suggestions`]（只写工作区，仍不 stage），再显式
//!    调用 `conflict::stage_resolved` / `continue_operation` / `abort_operation`。
//! 6. **平凡冲突队列**：[`classify_trivial`] 启发式识别仅空白差异与 import 排序
//!    差异；[`TrivialQueue`] 提供 `Idle/Running/Paused/Completed` 状态机与
//!    pause / resume / skip / accept。
//! 7. **Commit-msg 生成（§10.7）**：[`build_commit_request`] 按提交路径提取精确
//!    上下文（普通 `git diff --cached` / Amend `git diff --cached HEAD~1` /
//!    `commit -a` `git diff HEAD`），有界（`--stat` + diff ≤200KB，截断显式声明）、
//!    排除 lockfile / 二进制 / 生成文件、附最近提交主题学习风格、发送前脱敏；
//!    [`AiResolver::generate_commit_message`] 生成 [`CommitMessageDraft`]（只生成
//!    草稿，绝不自动提交）：严格 JSON schema 失败回退纯文本解析，provider 失败
//!    静默回退规则模板；草稿绑定暂存区树哈希并用同树哈希缓存；剔除未在分支名
//!    出现的 `#issue` 引用/链接与默认剔除 `Co-Authored-By` 等 AI trailer。
//!
//! ## 安全红线（docs/plan.md §10.9）
//! - AI 结果永不自动写入 / add / continue / commit；
//! - API key 不进入 [`ProviderConfig`]、日志、错误消息或发送 payload；
//! - 未同意不发请求；lockfile / 二进制 / 超限文件不发送；
//! - 每仓库同意按用途集合显式隔离：`conflict_resolution` 同意不覆盖
//!   `commit_message`（反之亦然）。

pub mod commit_context;
pub mod commit_message;
pub mod consent;
pub mod context;
pub mod credential;
pub mod error;
pub mod provider;
pub mod resolver;
pub mod schema;
pub mod trivial;

pub use commit_context::{
    COMMIT_SYSTEM_PROMPT, ChangeStats, CommitContext, CommitLanguage, CommitMessageOptions,
    CommitMode, DEFAULT_RECENT_COMMITS, ExcludedCommitFile, MAX_RECENT_COMMITS, MIN_RECENT_COMMITS,
    PreparedCommitRequest, RepoStyle, build_commit_request, collect_commit_context,
    conventional_type, current_index_tree_hash, detect_repo_style, untracked_files,
};
pub use commit_message::{
    CommitMessageDraft, CommitMessageModel, DraftSource, allowed_issue_numbers, draft_from_model,
    parse_commit_message_output, parse_plain_text_commit_message, parse_structured_commit_message,
    rule_template_draft, sanitize_issue_references, strip_ai_trailers,
};
pub use consent::{
    CONSENT_VERSION, ConsentEntry, ConsentPurpose, ConsentStore, PURPOSE_COMMIT_MESSAGE,
    PURPOSE_CONFLICT_RESOLUTION,
};
pub use context::{
    ContextOptions, DEFAULT_CONTEXT_LINES, DEFAULT_EXCLUDED_FILES, DEFAULT_MAX_FILE_BYTES,
    DEFAULT_MAX_REQUEST_BYTES, PreparedRequest, SYSTEM_PROMPT, build_request,
    build_request_default,
};
pub use credential::{
    AI_KEYCHAIN_SERVICE, CredentialStore, CredentialStoreError, KeyringCredentialStore,
    MemoryCredentialStore, SecretString, delete_api_key, save_api_key,
};
pub use error::{AiError, DisabledReason, ExcludeReason};
pub use provider::{
    AiProvider, AnthropicProvider, CompletionRequest, CompletionResponse, OpenAiCompatibleProvider,
    ProviderConfig, ProviderKind, ResolutionRequest, create_provider,
};
pub use resolver::{
    AiResolver, Availability, ResolveOutcome, SuggestedResolution, apply_accepted_suggestions,
    suggestions_from_response,
};
pub use schema::{ModelResolution, ModelResolutionKind, ResolutionResponse, parse_and_validate};
pub use trivial::{
    QueueError, QueueItem, QueueItemState, QueueState, TrivialConflict, TrivialKind, TrivialQueue,
    TrivialSplit, classify_trivial, collect_trivial_conflicts, split_trivial_conflicts,
};
