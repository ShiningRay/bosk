//! # ai-resolver — Bosk AI 冲突合并核心（docs/plan.md §10.6 需求⑥，issue #54）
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
//!
//! ## 安全红线（docs/plan.md §10.9）
//! - AI 结果永不自动写入 / add / continue / commit；
//! - API key 不进入 [`ProviderConfig`]、日志、错误消息或发送 payload；
//! - 未同意不发请求；lockfile / 二进制 / 超限文件不发送；
//! - 本 crate 暂无 `commit-msg` 生成能力（§10.7 留待后续 issue；同意用途已区分）。

pub mod consent;
pub mod context;
pub mod credential;
pub mod error;
pub mod provider;
pub mod resolver;
pub mod schema;
pub mod trivial;

pub use consent::{
    CONSENT_VERSION, ConsentEntry, ConsentStore, PURPOSE_COMMIT_MESSAGE,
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
pub use error::{AiError, ExcludeReason};
pub use provider::{
    AiProvider, AnthropicProvider, OpenAiCompatibleProvider, ProviderConfig, ProviderKind,
    ResolutionRequest, create_provider,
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
