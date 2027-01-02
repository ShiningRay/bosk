//! AI 冲突解决编排：同意检查 → 上下文安全构造 → provider 调用 → 严格 schema
//! 校验 → 回退 `Fallback` 或映射为 [`SuggestedResolution`] 建议。
//!
//! **安全不变量**：AI 结果只是建议。
//! - 编排本身绝不写文件、绝不 `git add`、绝不 `continue` / `commit`；
//! - 只有调用方在用户接受全部 hunk 后显式调用 [`apply_accepted_suggestions`]
//!   才把解析结果写入工作区（仍不 stage）；
//! - `stage_resolved` / `continue_operation` / `abort_operation` 始终由调用方
//!   显式调用 `conflict` crate 完成。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use conflict::{
    ConflictHunk, HunkChoice, ResolvedFile, ThreeWayFile, analyze_three_way, apply_resolved_file,
    resolve_file,
};

use crate::commit_context::{
    CommitMessageOptions, CommitMode, PreparedCommitRequest, build_commit_request,
};
use crate::commit_message::{
    CommitMessageDraft, DraftSource, draft_from_model, parse_commit_message_output,
    rule_template_draft,
};
use crate::consent::ConsentStore;
use crate::context::{ContextOptions, build_request};
use crate::credential::{CredentialStore, KeyringCredentialStore};
use crate::error::{AiError, DisabledReason};
use crate::provider::{AiProvider, ProviderConfig, create_provider};
use crate::schema::{ModelResolutionKind, ResolutionResponse};

/// 功能可用性状态（未配置 provider 时 UI 可据此隐藏/禁用入口）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    /// 已配置且凭据就绪。
    Available {
        /// 展示用 provider 名。
        provider: String,
    },
    /// 不可用（未配置 / 缺 key / 配置非法），附原因。
    Unavailable {
        /// 明确原因。
        reason: String,
    },
}

impl Availability {
    /// 是否可用。
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available { .. })
    }
}

/// 映射后的逐 hunk 建议（对应 `conflict::HunkChoice`）。
#[derive(Debug, Clone, PartialEq)]
pub struct SuggestedResolution {
    /// hunk id（与 `conflict::ConflictHunk::id` 一致）。
    pub hunk_id: usize,
    /// 建议选择（仅建议，不自动应用）。
    pub choice: HunkChoice,
    /// 模型给出的简短理由。
    pub reason: String,
    /// 置信度（0..=1）。
    pub confidence: f32,
}

/// 一次 AI 解决请求的结果。
#[derive(Debug, Clone, PartialEq)]
pub enum ResolveOutcome {
    /// 模型给出了通过 schema 校验的建议。
    Suggested {
        /// 建议列表（按 hunk_id 升序）。
        suggestions: Vec<SuggestedResolution>,
        /// 「将发送约 N 行到 <provider>」文案。
        summary: String,
        /// 发送的上下文行数。
        sent_lines: usize,
        /// 仓库相对路径。
        path: String,
    },
    /// schema 校验失败或无有效响应：回退为「仅展示冲突，不产生建议」。
    Fallback {
        /// 回退原因（已截断）。
        reason: String,
        /// 「将发送约 N 行到 <provider>」文案。
        summary: String,
        /// 发送的上下文行数。
        sent_lines: usize,
        /// 仓库相对路径。
        path: String,
    },
}

impl ResolveOutcome {
    /// 是否为 Fallback。
    pub fn is_fallback(&self) -> bool {
        matches!(self, Self::Fallback { .. })
    }

    /// 建议列表；Fallback 时为空切片。
    pub fn suggestions(&self) -> &[SuggestedResolution] {
        match self {
            Self::Suggested { suggestions, .. } => suggestions,
            Self::Fallback { .. } => &[],
        }
    }

    /// 「将发送约 N 行到 <provider>」文案。
    pub fn summary(&self) -> &str {
        match self {
            Self::Suggested { summary, .. } | Self::Fallback { summary, .. } => summary,
        }
    }

    /// 发送的上下文行数。
    pub fn sent_lines(&self) -> usize {
        match self {
            Self::Suggested { sent_lines, .. } | Self::Fallback { sent_lines, .. } => *sent_lines,
        }
    }
}

fn truncate_reason(text: &str) -> String {
    const MAX: usize = 300;
    if text.chars().count() <= MAX {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(MAX).collect();
        out.push('…');
        out
    }
}

/// 把模型响应映射为 `conflict::HunkChoice` 建议（按 hunk_id 升序）。
pub fn suggestions_from_response(
    response: &ResolutionResponse,
) -> Result<Vec<SuggestedResolution>, AiError> {
    let mut suggestions = Vec::with_capacity(response.resolutions.len());
    for resolution in &response.resolutions {
        let choice = match resolution.resolution {
            ModelResolutionKind::Ours => HunkChoice::Ours,
            ModelResolutionKind::Theirs => HunkChoice::Theirs,
            ModelResolutionKind::Both => HunkChoice::BothOursThenTheirs,
            ModelResolutionKind::Manual => {
                let Some(text) = &resolution.resolved_text else {
                    return Err(AiError::SchemaValidation(format!(
                        "hunk_id {} 选择 manual 但缺少 resolved_text",
                        resolution.hunk_id
                    )));
                };
                HunkChoice::Manual(text.clone())
            }
        };
        suggestions.push(SuggestedResolution {
            hunk_id: resolution.hunk_id,
            choice,
            reason: resolution.reason.clone(),
            confidence: resolution.confidence,
        });
    }
    suggestions.sort_by_key(|suggestion| suggestion.hunk_id);
    Ok(suggestions)
}

/// AI 冲突解决编排器。
pub struct AiResolver {
    config: Option<ProviderConfig>,
    credentials: Arc<dyn CredentialStore>,
    consent: ConsentStore,
    context: ContextOptions,
    commit_options: CommitMessageOptions,
    commit_cache: Mutex<BTreeMap<CommitCacheKey, CommitMessageDraft>>,
    provider_override: Option<Arc<dyn AiProvider>>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CommitCacheKey {
    repo_key: String,
    tree_hash: String,
    mode: CommitMode,
    provider_id: String,
    branch_name: String,
    original_message: Option<String>,
    recent_subjects: Vec<String>,
    subject_limit: usize,
    allow_ai_trailer: bool,
}

impl Default for AiResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl AiResolver {
    /// 新建未配置的编排器（默认 OS keychain、内存同意记录、默认上下文选项）。
    pub fn new() -> Self {
        Self {
            config: None,
            credentials: Arc::new(KeyringCredentialStore::new()),
            consent: ConsentStore::in_memory(),
            context: ContextOptions::default(),
            commit_options: CommitMessageOptions::default(),
            commit_cache: Mutex::new(BTreeMap::new()),
            provider_override: None,
        }
    }

    /// 设置 provider 配置（不含明文 token）。
    pub fn with_config(mut self, config: ProviderConfig) -> Self {
        self.config = Some(config);
        self
    }

    /// 注入凭据存储（生产为 OS keychain；测试用内存实现）。
    pub fn with_credentials(mut self, credentials: Arc<dyn CredentialStore>) -> Self {
        self.credentials = credentials;
        self
    }

    /// 注入同意记录存储。
    pub fn with_consent(mut self, consent: ConsentStore) -> Self {
        self.consent = consent;
        self
    }

    /// 注入上下文安全配置。
    pub fn with_context_options(mut self, context: ContextOptions) -> Self {
        self.context = context;
        self
    }

    /// 注入 commit-msg 生成配置（上下文上限、脱敏器、AI trailer 开关等）。
    pub fn with_commit_options(mut self, commit_options: CommitMessageOptions) -> Self {
        self.commit_options = commit_options;
        self
    }

    /// 当前 commit-msg 生成配置。
    pub fn commit_options(&self) -> &CommitMessageOptions {
        &self.commit_options
    }

    /// 清空按暂存区树哈希缓存的提交信息草稿。
    pub fn clear_commit_cache(&self) {
        self.commit_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    /// 注入自定义 provider（插件 / 测试用；绕过内置 HTTP 构造）。
    pub fn with_provider_override(mut self, provider: Arc<dyn AiProvider>) -> Self {
        self.provider_override = Some(provider);
        self
    }

    /// 当前 provider 配置。
    pub fn config(&self) -> Option<&ProviderConfig> {
        self.config.as_ref()
    }

    /// 当前同意记录存储（只读）。
    pub fn consent(&self) -> &ConsentStore {
        &self.consent
    }

    /// 当前同意记录存储（可变：`grant_consent` / `revoke`）。
    pub fn consent_mut(&mut self) -> &mut ConsentStore {
        &mut self.consent
    }

    /// 当前上下文配置。
    pub fn context_options(&self) -> &ContextOptions {
        &self.context
    }

    /// 功能可用性（未配置 provider / 缺 key 时给出明确不可用原因）。
    pub fn availability(&self) -> Availability {
        if let Some(provider) = &self.provider_override {
            return Availability::Available {
                provider: provider.provider_label(),
            };
        }
        let Some(config) = &self.config else {
            return Availability::Unavailable {
                reason: "未配置 AI provider（功能不可用）".to_string(),
            };
        };
        match config.check_ready(self.credentials.as_ref()) {
            Ok(()) => Availability::Available {
                provider: config.provider_label(),
            },
            Err(err) => Availability::Unavailable {
                reason: err.to_string(),
            },
        }
    }

    /// 对冲突文件的 hunk 请求 AI 建议。
    ///
    /// 只产生建议或回退，不写文件、不 stage、不 continue。
    pub fn resolve_conflicts(
        &self,
        repo_key: &str,
        file: &ThreeWayFile,
        hunks: &[ConflictHunk],
    ) -> Result<ResolveOutcome, AiError> {
        if let Some(provider) = &self.provider_override {
            let label = provider.provider_label();
            let provider_id = format!("override:{label}");
            return self.resolve_with_provider(
                provider.as_ref(),
                &provider_id,
                repo_key,
                file,
                hunks,
            );
        }
        let Some(config) = &self.config else {
            return Err(AiError::NotConfigured(
                "未配置 AI provider，AI 冲突合并不可用".to_string(),
            ));
        };
        let provider = create_provider(config, self.credentials.clone());
        self.resolve_with_provider(
            provider.as_ref(),
            &config.provider_id(),
            repo_key,
            file,
            hunks,
        )
    }

    /// 使用显式 provider 实例发请求（自定义插件 / 测试）。
    ///
    /// `provider_id` 用于同意记录（与展示用 `provider_label` 可以不同）。
    pub fn resolve_with_provider(
        &self,
        provider: &dyn AiProvider,
        provider_id: &str,
        repo_key: &str,
        file: &ThreeWayFile,
        hunks: &[ConflictHunk],
    ) -> Result<ResolveOutcome, AiError> {
        if self.consent.requires_consent(repo_key, provider_id) {
            return Err(AiError::ConsentRequired {
                repo_key: repo_key.to_string(),
                provider: provider_id.to_string(),
            });
        }
        let prepared = build_request(file, hunks, &self.context)?;
        let summary = prepared.summary(&provider.provider_label());
        let sent_lines = prepared.sent_lines;
        let path = prepared.path.clone();
        let request = prepared.resolution_request();

        match provider.resolve(&request) {
            Ok(response) => match suggestions_from_response(&response) {
                Ok(suggestions) => Ok(ResolveOutcome::Suggested {
                    suggestions,
                    summary,
                    sent_lines,
                    path,
                }),
                Err(AiError::SchemaValidation(reason)) | Err(AiError::InvalidResponse(reason)) => {
                    Ok(ResolveOutcome::Fallback {
                        reason: truncate_reason(&reason),
                        summary,
                        sent_lines,
                        path,
                    })
                }
                Err(err) => Err(err),
            },
            Err(AiError::SchemaValidation(reason)) | Err(AiError::InvalidResponse(reason)) => {
                Ok(ResolveOutcome::Fallback {
                    reason: truncate_reason(&reason),
                    summary,
                    sent_lines,
                    path,
                })
            }
            Err(err) => Err(err),
        }
    }

    /// 生成提交信息草稿（**只生成草稿，绝不自动提交**）。
    ///
    /// 流程：提取与本次提交精确一致的上下文 → diff 为空则返回
    /// [`AiError::Disabled`]`(`[`DisabledReason::EmptyDiff`]`)` → 检查
    /// `commit_message` 用途同意（冲突合并同意不覆盖）→ 按暂存区树哈希查缓存 →
    /// 调用 provider → 严格 JSON schema / 纯文本回退 → 安全清理。provider 失败
    /// （网络 / HTTP / schema 等）静默回退规则模板（可配置关闭）。
    pub fn generate_commit_message(
        &self,
        repo: &Path,
        repo_key: &str,
        mode: CommitMode,
    ) -> Result<CommitMessageDraft, AiError> {
        let prepared = build_commit_request(repo, mode, &self.commit_options)?;
        if prepared.context.is_empty_diff() {
            return Err(AiError::Disabled(DisabledReason::EmptyDiff));
        }
        if let Some(provider) = &self.provider_override {
            let label = provider.provider_label();
            let provider_id = format!("override:{label}");
            return self.generate_prepared_with_provider(
                provider.as_ref(),
                &provider_id,
                repo_key,
                prepared,
            );
        }
        let Some(config) = &self.config else {
            return Err(AiError::NotConfigured(
                "未配置 AI provider，AI 提交信息生成不可用".to_string(),
            ));
        };
        let provider = create_provider(config, self.credentials.clone());
        self.generate_prepared_with_provider(
            provider.as_ref(),
            &config.provider_id(),
            repo_key,
            prepared,
        )
    }

    /// 使用显式 provider 实例生成提交信息草稿（自定义插件 / 测试）。
    pub fn generate_commit_message_with_provider(
        &self,
        provider: &dyn AiProvider,
        provider_id: &str,
        repo: &Path,
        repo_key: &str,
        mode: CommitMode,
    ) -> Result<CommitMessageDraft, AiError> {
        let prepared = build_commit_request(repo, mode, &self.commit_options)?;
        if prepared.context.is_empty_diff() {
            return Err(AiError::Disabled(DisabledReason::EmptyDiff));
        }
        self.generate_prepared_with_provider(provider, provider_id, repo_key, prepared)
    }

    fn generate_prepared_with_provider(
        &self,
        provider: &dyn AiProvider,
        provider_id: &str,
        repo_key: &str,
        prepared: PreparedCommitRequest,
    ) -> Result<CommitMessageDraft, AiError> {
        if self.consent.requires_consent_for(
            repo_key,
            provider_id,
            crate::consent::PURPOSE_COMMIT_MESSAGE,
        ) {
            return Err(AiError::ConsentRequired {
                repo_key: repo_key.to_string(),
                provider: provider_id.to_string(),
            });
        }
        let context = &prepared.context;
        let cache_key = CommitCacheKey {
            repo_key: repo_key.to_string(),
            tree_hash: context.tree_hash.clone(),
            mode: context.mode,
            provider_id: provider_id.to_string(),
            branch_name: context.branch_name.clone(),
            original_message: context.original_message.clone(),
            recent_subjects: context.style.recent_subjects.clone(),
            subject_limit: context.style.subject_limit,
            allow_ai_trailer: self.commit_options.allow_ai_trailer,
        };
        if let Some(cached) = self
            .commit_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&cache_key)
            .cloned()
        {
            return Ok(cached);
        }

        let request = prepared.completion_request();
        let draft = match provider.complete(&request) {
            Ok(completion) => match parse_commit_message_output(&completion.content) {
                Ok((model, source)) => {
                    match draft_from_model(
                        model,
                        source,
                        &context.tree_hash,
                        &context.branch_name,
                        &context.style,
                        self.commit_options.allow_ai_trailer,
                    ) {
                        Ok(draft) => draft,
                        Err(err) => self.commit_fallback(&prepared, err)?,
                    }
                }
                Err(err) => self.commit_fallback(&prepared, err)?,
            },
            Err(err) if commit_error_is_fatal(&err) => return Err(err),
            Err(err) => self.commit_fallback(&prepared, err)?,
        };
        if draft.source != DraftSource::RuleTemplate {
            self.commit_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(cache_key, draft.clone());
        }
        Ok(draft)
    }

    fn commit_fallback(
        &self,
        prepared: &PreparedCommitRequest,
        error: AiError,
    ) -> Result<CommitMessageDraft, AiError> {
        if self.commit_options.rule_template_fallback {
            Ok(rule_template_draft(
                &prepared.context.stats,
                &prepared.tree_hash,
            ))
        } else {
            Err(error)
        }
    }

    /// 草稿是否已相对给定当前暂存区树哈希过期。
    pub fn is_draft_stale(&self, draft: &CommitMessageDraft, current_index: &str) -> bool {
        draft.is_draft_stale(current_index)
    }
}

fn commit_error_is_fatal(err: &AiError) -> bool {
    matches!(
        err,
        AiError::NotConfigured(_)
            | AiError::Config(_)
            | AiError::ConsentRequired { .. }
            | AiError::CredentialStore(_)
            | AiError::Disabled(_)
            | AiError::Git(_)
    )
}

/// 应用用户已接受的全部建议（**仅在用户接受全部 hunk 后**由调用方触发）。
///
/// - 必须覆盖文件中的全部冲突 hunk；只接受部分 hunk 时返回
///   [`AiError::IncompleteResolution`]，不写任何文件；
/// - 通过 `conflict::resolve_file` 组装并调用 `conflict::apply_resolved_file`
///   **只写工作区**；
/// - **绝不 stage、绝不 continue、绝不 commit**：调用方仍需显式调用
///   `conflict::stage_resolved` 与 `conflict::continue_operation`（Abort 始终可用）。
pub fn apply_accepted_suggestions(
    repo: &Path,
    file: &ThreeWayFile,
    accepted: &[SuggestedResolution],
) -> Result<ResolvedFile, AiError> {
    let analysis = analyze_three_way(file);
    if analysis.hunks.is_empty() {
        return Err(AiError::Conflict(format!(
            "文件 {} 当前没有冲突 hunk",
            file.path
        )));
    }
    let mut by_id: BTreeMap<usize, &SuggestedResolution> = BTreeMap::new();
    for suggestion in accepted {
        if !analysis
            .hunks
            .iter()
            .any(|hunk| hunk.id == suggestion.hunk_id)
        {
            return Err(AiError::SchemaValidation(format!(
                "已接受建议包含未知 hunk_id {}",
                suggestion.hunk_id
            )));
        }
        if by_id.insert(suggestion.hunk_id, suggestion).is_some() {
            return Err(AiError::SchemaValidation(format!(
                "已接受建议包含重复 hunk_id {}",
                suggestion.hunk_id
            )));
        }
    }
    let mut missing_hunks = Vec::new();
    let mut choices = Vec::with_capacity(analysis.hunks.len());
    for hunk in &analysis.hunks {
        match by_id.get(&hunk.id) {
            Some(suggestion) => choices.push(suggestion.choice.clone()),
            None => missing_hunks.push(hunk.id),
        }
    }
    if !missing_hunks.is_empty() {
        return Err(AiError::IncompleteResolution { missing_hunks });
    }
    let resolved = resolve_file(file, &choices);
    apply_resolved_file(repo, &resolved).map_err(|err| AiError::Conflict(err.to_string()))?;
    Ok(resolved)
}
