//! AI 提交信息生成控制器（issue #135 / docs/plan.md §10.7）。
//!
//! 本模块把 `ai-resolver` 的 commit-msg 能力包装为提交面板内聚的状态机
//! [`AiCommitController`]；视图层（[`crate::commit_panel::CommitView`]）只负责
//! 把它映射为 GPUI 元素与既有的 `message: Entity<TextareaState>` 编辑框。
//!
//! # 安全不变量（与 §10.7 / §10.9 对齐）
//!
//! 1. **只生成草稿，绝不自动提交**：后台线程只调用 `ai-resolver` 的上下文构造、
//!    输出解析/清理与 provider `complete`；返回 [`CommitMessageDraft`] 后进入
//!    「草稿待确认」态（`draft` 字段）。**绝不触碰提交信息编辑框**，除非用户显式
//!    点击「采用」（由视图层写入 `TextareaState`，仍可手改）；绝不调用 `start_commit`、
//!    绝不写 `--no-verify`。
//! 2. **已有文字不直接替换**：生成前后编辑框内容完全由用户掌控；草稿卡展示
//!    subject / body / type / confidence / 来源、与编辑框原文的对比，以及
//!    「采用」「撤销」与重生成变体「更简洁 / 更详细 / 换措辞」。
//! 3. **同意门控（用途隔离）**：发请求前在本地用 `ai_resolver::build_commit_request`
//!    计算精确上下文与 [`PreparedCommitRequest::summary`]「将发送约 N 行到 <provider>」；
//!    按 `(repo_key, provider_id, PURPOSE_COMMIT_MESSAGE)` 检查同意。已有
//!    `conflict_resolution` 同意**不**覆盖 `commit_message`。点「同意并生成」先
//!    `grant_consent_for` 落盘成功才发请求，后台线程内再二次校验同意。
//! 4. **未配置 provider**：`status.configured == false` 时「✨ 生成信息」按钮隐藏，
//!    也不弹同意框；若规则模板开关开启（默认），提供独立的纯本地「本地规则模板」
//!    按钮（不调 provider、无需同意、只产草稿）；关闭规则模板开关则完全不显示入口。
//! 5. **空 diff 禁用**：禁用条件是「按当前提交路径算出的 diff 为空」（普通提交
//!    `git diff --cached`；Amend `git diff --cached HEAD~1`），而非字面的「暂存区条目数
//!    为 0」或「工作区干净」。空 diff 时按钮禁用且不弹同意框、不发请求（0 调用）。
//! 6. **静默回退规则模板，不阻塞提交**：provider 网络 / HTTP / schema / 输出解析失败
//!    在 `rule_template_fallback` 开启时静默回退 [`rule_template_draft`]（仍进草稿待确认
//!    态）；关闭开关时失败只显示非阻塞提示，编辑框与提交按钮完全不受影响。
//! 7. **暂存区树哈希绑定（stale）**：草稿绑定生成时 `git write-tree` 的暂存区树哈希；
//!    `index` 变化导致树哈希不同 → `draft_is_stale` 为 true，视图显示「基于旧暂存内容」
//!    与「重新生成」按钮，**不阻塞用户强行提交**。同一树哈希的默认生成命中内存缓存
//!    （不重复计费）；变体重生成强制绕过缓存并附带变体指令。
//! 8. **多标签 / 竞态隔离**：每个 `CommitView` 持有独立 `AiCommitController` 与 `epoch`；
//!    迟到响应若 `epoch` 或 `repo_path` 不匹配则直接丢弃，绝不串写其它仓库或标签。
//!
//! 为什么不直接调用 `AiResolver::generate_commit_message` 包装变体：该方法内部
//! 固定使用 `COMMIT_SYSTEM_PROMPT` 与不带变体的缓存键，无法表达「更简洁 / 更详细 /
//! 换措辞」提示词差异。这里改用 `ai-resolver` 公开的组合积木（`build_commit_request` +
//! `CompletionRequest`（temperature 固定 0）+ `parse_commit_message_output` +
//! `draft_from_model` + `rule_template_draft`），解析、安全清理（issue 号 / URL /
//! AI trailer / subject 长度上限）与回退规则与 `AiResolver` 逐行对齐，不修改 `ai-resolver`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use ai_resolver::{
    AiError, AiProvider, ChangeStats, CommitMessageDraft, CommitMessageOptions, CommitMode,
    CompletionRequest, DraftSource, PURPOSE_COMMIT_MESSAGE, PreparedCommitRequest,
    build_commit_request, create_provider, current_index_tree_hash, draft_from_model,
    parse_commit_message_output, rule_template_draft, untracked_files,
};
use gpui_kit::{App, KeyBinding};

use crate::ai_settings::{
    AiProviderStatus, AiRuntimeShared, commit_message_options_from_ai_settings,
    grant_commit_message_ai_consent, provider_config_from_ai_settings,
};
use crate::preferences::SettingsGlobal;
use crate::settings::AiSettings;

/// 提交面板键盘上下文标识（`Ctrl/Cmd+G` 只在该上下文内生效）。
pub const COMMIT_AI_KEY_CONTEXT: &str = "CommitPanel";

gpui_kit::actions!(commit_panel_ai, [GenerateCommitMessage]);

/// 提交面板 AI 快捷键（`Ctrl+G` / `Cmd+G` → 生成提交信息草稿，不自动提交）。
pub fn commit_key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("ctrl-g", GenerateCommitMessage, Some(COMMIT_AI_KEY_CONTEXT)),
        KeyBinding::new("cmd-g", GenerateCommitMessage, Some(COMMIT_AI_KEY_CONTEXT)),
    ]
}

/// `--ai-commit-msg-demo` 真机截图脚本模式 Global：真实 git 仓库（含暂存/未暂存/
/// 未跟踪改动）+ 显式标注的本地 fake provider，不读写用户真实 settings / keychain。
#[derive(Debug, Clone)]
pub struct AiCommitMsgDemoRun {
    pub scene: String,
    pub stage: u8,
}

impl gpui_kit::Global for AiCommitMsgDemoRun {}

/// 草稿重生成风格变体。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommitVariant {
    /// 默认生成。
    Standard,
    /// 更简洁。
    Concise,
    /// 更详细。
    Detailed,
    /// 换措辞。
    Rephrase,
}

impl CommitVariant {
    /// 展示用中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "默认",
            Self::Concise => "更简洁",
            Self::Detailed => "更详细",
            Self::Rephrase => "换措辞",
        }
    }
}

/// 由提交面板草稿选项映射到 ai-resolver 的提交上下文分支：
/// 勾选 Amend → `Amend`；否则普通提交 `Normal`（面板无 `-a` 选项，不自动用 `All`）。
pub fn commit_mode_for_options(amend: bool) -> CommitMode {
    if amend {
        CommitMode::Amend
    } else {
        CommitMode::Normal
    }
}

/// 变体对应的附加提示词指令（Standard 为空串，保证默认请求与 `build_commit_request`
/// 的 prompt 逐字节一致，同意框的 N 行数与实际发送完全一致）。
pub fn variant_directive(variant: CommitVariant, previous_subject: Option<&str>) -> String {
    match variant {
        CommitVariant::Standard => String::new(),
        CommitVariant::Concise => {
            "\n附加风格要求（重生成·更简洁）：subject 更短更精炼（不超过 36 字），去掉冗余修饰，body 省略或压缩为一句话。仍只输出规定的 JSON 对象。\n"
                .to_string()
        }
        CommitVariant::Detailed => {
            "\n附加风格要求（重生成·更详细）：在 body 中用 2-5 条要点列出具体变更内容与影响（仅依据给定上下文，不得编造），subject 保持概括。仍只输出规定的 JSON 对象。\n"
                .to_string()
        }
        CommitVariant::Rephrase => {
            let prev = previous_subject.unwrap_or("当前草稿").trim();
            format!(
                "\n附加风格要求（重生成·换措辞）：换一种与之前不同的措辞重写 subject（避免重复使用「{prev}」中的表述），语义不变。仍只输出规定的 JSON 对象。\n"
            )
        }
    }
}

/// 本地快速探测（供按钮禁用态与 stale 判定使用，不构造完整 prompt）：
/// 与 `ai-resolver` `extract_commit` 使用完全相同的 diff 参数与 numstat 统计规则，
/// 因此 `probe.stats.files_changed == 0` 与 `build_commit_request(...).context.is_empty_diff()`
/// 严格等价（未跟踪文件不算 diff 内容，只统计个数用于「先暂存再生成」提示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitAiProbe {
    pub tree_hash: String,
    pub stats: ChangeStats,
    pub untracked_count: usize,
}

impl CommitAiProbe {
    /// 算出的提交 diff 是否为空。
    pub fn is_empty_diff(&self) -> bool {
        self.stats.files_changed == 0
    }
}

fn run_git_bytes(repo: &Path, args: &[&str]) -> Result<Vec<u8>, AiError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| AiError::Git(format!("无法执行 git {}：{err}", args.join(" "))))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AiError::Git(format!(
            "git {} 失败：{}",
            args.join(" "),
            stderr.trim().chars().take(200).collect::<String>()
        )));
    }
    Ok(output.stdout)
}

fn git_text_optional(repo: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn empty_tree_hash_for(repo: &Path) -> String {
    match git_text_optional(repo, &["rev-parse", "--show-object-format"]).as_deref() {
        Some("sha256") => {
            "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321".to_string()
        }
        _ => "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string(),
    }
}

/// 本地探测当前提交路径下的树哈希、numstat 变更统计与未跟踪文件数。
pub fn probe_commit(repo: &Path, mode: CommitMode) -> Result<CommitAiProbe, AiError> {
    let tree_hash = current_index_tree_hash(repo)?;
    let has_head = git_text_optional(repo, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .is_some_and(|text| !text.is_empty());
    let leading: Vec<String> = match mode {
        CommitMode::Normal => vec!["--cached".to_string()],
        CommitMode::Amend => {
            let base = if !has_head {
                empty_tree_hash_for(repo)
            } else {
                let parents =
                    git_text_optional(repo, &["rev-list", "--parents", "-n", "1", "HEAD"])
                        .unwrap_or_default();
                let count = parents.split_whitespace().count();
                if count <= 1 {
                    empty_tree_hash_for(repo)
                } else if count == 2 {
                    "HEAD~1".to_string()
                } else {
                    "HEAD^1".to_string()
                }
            };
            vec!["--cached".to_string(), base]
        }
        CommitMode::All => {
            if has_head {
                vec!["HEAD".to_string()]
            } else {
                vec!["--cached".to_string(), empty_tree_hash_for(repo)]
            }
        }
    };
    let mut args: Vec<String> = ["diff", "--no-renames", "--numstat", "-z"]
        .into_iter()
        .map(str::to_string)
        .collect();
    args.extend(leading);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let stdout = run_git_bytes(repo, &arg_refs)?;

    let mut stats = ChangeStats::default();
    for record in stdout.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let mut parts = record.splitn(3, |byte| *byte == b'\t');
        let (Some(added), Some(deleted), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let added_num = String::from_utf8_lossy(added).trim().parse::<usize>().ok();
        let deleted_num = String::from_utf8_lossy(deleted)
            .trim()
            .parse::<usize>()
            .ok();
        stats.files_changed += 1;
        stats.insertions += added_num.unwrap_or(0);
        stats.deletions += deleted_num.unwrap_or(0);
    }
    let untracked_count = untracked_files(repo).map(|list| list.len()).unwrap_or(0);
    Ok(CommitAiProbe {
        tree_hash,
        stats,
        untracked_count,
    })
}

/// 同意对话框展示数据（来自发送前本地 `build_commit_request` 统计）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiCommitConsentPrompt {
    pub repo_key: String,
    pub provider_id: String,
    pub provider_label: String,
    /// `PreparedCommitRequest::summary`：形如「将发送约 N 行到 <provider>」。
    pub summary: String,
    pub sent_lines: usize,
    pub byte_len: usize,
    pub mode: CommitMode,
    pub variant: CommitVariant,
    pub redaction_applied: bool,
    pub truncated: bool,
    pub untracked_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CommitDraftCacheKey {
    repo_key: String,
    tree_hash: String,
    mode: CommitMode,
    provider_id: String,
    branch_name: String,
    subject_limit: usize,
    allow_ai_trailer: bool,
    variant: CommitVariant,
}

impl CommitDraftCacheKey {
    fn from_prepared(
        repo_key: &str,
        provider_id: &str,
        prepared: &PreparedCommitRequest,
        variant: CommitVariant,
        allow_ai_trailer: bool,
    ) -> Self {
        Self {
            repo_key: repo_key.to_string(),
            tree_hash: prepared.tree_hash.clone(),
            mode: prepared.context.mode,
            provider_id: provider_id.to_string(),
            branch_name: prepared.context.branch_name.clone(),
            subject_limit: prepared.context.style.subject_limit,
            allow_ai_trailer,
            variant,
        }
    }
}

struct CommitAiRequest {
    mode: CommitMode,
    variant: CommitVariant,
    force: bool,
    previous_subject: Option<String>,
}

struct CommitAiJobSpec {
    repo_key: String,
    repo_path: PathBuf,
    prepared: PreparedCommitRequest,
    variant: CommitVariant,
    directive: String,
    commit_options: CommitMessageOptions,
    cache_key: CommitDraftCacheKey,
    provider_config: Option<ai_resolver::ProviderConfig>,
}

struct AiCommitJobOutcome {
    epoch: u64,
    repo_path: PathBuf,
    mode: CommitMode,
    variant: CommitVariant,
    cache_key: CommitDraftCacheKey,
    result: Result<CommitMessageDraft, AiError>,
}

#[derive(Default)]
struct AiCommitJobSlot {
    in_flight: bool,
    outcome: Option<AiCommitJobOutcome>,
}

/// 与 `ai-resolver` `resolver.rs` 一致的致命错误分类：配置 / 凭据 / 同意 / 上下文 git
/// 错误不伪装成规则模板；其余 provider 失败（HTTP / 网络 / 超时 / 限流 / 输出解析或
/// schema 失败）在 `rule_template_fallback` 开启时静默回退规则模板。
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

fn fallback_draft(
    prepared: &PreparedCommitRequest,
    commit_options: &CommitMessageOptions,
    error: AiError,
) -> Result<CommitMessageDraft, AiError> {
    if commit_options.rule_template_fallback {
        Ok(rule_template_draft(
            &prepared.context.stats,
            &prepared.tree_hash,
        ))
    } else {
        Err(error)
    }
}

/// 执行单次 commit-msg 生成（在后台线程调用；不写工作区、不改 index、不提交）。
fn run_commit_generation(
    prepared: &PreparedCommitRequest,
    provider: &dyn AiProvider,
    provider_id: &str,
    repo_key: &str,
    directive: &str,
    commit_options: &CommitMessageOptions,
    consent: &ai_resolver::ConsentStore,
) -> Result<CommitMessageDraft, AiError> {
    if consent.requires_consent_for(repo_key, provider_id, PURPOSE_COMMIT_MESSAGE) {
        return Err(AiError::ConsentRequired {
            repo_key: repo_key.to_string(),
            provider: provider_id.to_string(),
        });
    }
    let user_prompt = if directive.is_empty() {
        prepared.user_prompt.clone()
    } else {
        format!("{}{}", prepared.user_prompt.trim_end(), directive)
    };
    let request = CompletionRequest::new(prepared.system_prompt.clone(), user_prompt);
    match provider.complete(&request) {
        Ok(completion) => match parse_commit_message_output(&completion.content) {
            Ok((model, source)) => {
                match draft_from_model(
                    model,
                    source,
                    &prepared.context.tree_hash,
                    &prepared.context.branch_name,
                    &prepared.context.style,
                    commit_options.allow_ai_trailer,
                ) {
                    Ok(draft) => Ok(draft),
                    Err(err) => fallback_draft(prepared, commit_options, err),
                }
            }
            Err(err) => fallback_draft(prepared, commit_options, err),
        },
        Err(err) if commit_error_is_fatal(&err) => Err(err),
        Err(err) => fallback_draft(prepared, commit_options, err),
    }
}

/// 单个提交面板的 AI 提交信息状态控制器（每仓库标签 / 每 `CommitView` 一份）。
pub struct AiCommitController {
    runtime: Arc<Mutex<AiRuntimeShared>>,
    status: AiProviderStatus,
    status_generation: u64,
    rule_template_fallback: bool,
    draft: Option<CommitMessageDraft>,
    draft_mode: CommitMode,
    variant: CommitVariant,
    pre_adopt_message: Option<String>,
    adopted_message: Option<String>,
    consent_prompt: Option<AiCommitConsentPrompt>,
    loading: bool,
    error: Option<String>,
    notice: Option<String>,
    epoch: u64,
    job: Arc<Mutex<AiCommitJobSlot>>,
    cache: HashMap<CommitDraftCacheKey, CommitMessageDraft>,
}

fn read_ai_settings(cx: &App) -> AiSettings {
    cx.try_global::<SettingsGlobal>()
        .map(|global| global.store.resolve().ai)
        .unwrap_or_default()
}

fn lock_runtime(
    shared: &Arc<Mutex<AiRuntimeShared>>,
) -> std::sync::MutexGuard<'_, AiRuntimeShared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl AiCommitController {
    pub fn new(runtime: Arc<Mutex<AiRuntimeShared>>, cx: &App) -> Self {
        let ai_settings = read_ai_settings(cx);
        let mut guard = lock_runtime(&runtime);
        let status = guard.provider_status(&ai_settings);
        let generation = guard.generation;
        drop(guard);
        Self {
            runtime,
            status,
            status_generation: generation,
            rule_template_fallback: ai_settings.rule_template_fallback,
            draft: None,
            draft_mode: CommitMode::Normal,
            variant: CommitVariant::Standard,
            pre_adopt_message: None,
            adopted_message: None,
            consent_prompt: None,
            loading: false,
            error: None,
            notice: None,
            epoch: 0,
            job: Arc::new(Mutex::new(AiCommitJobSlot::default())),
            cache: HashMap::new(),
        }
    }

    /// 刷新缓存的 provider 可用性与规则模板开关（与 #133 `AiPanelController` 同一纪律：
    /// 按 `AiRuntimeShared::generation` 缓存可用性，避免每帧读 keychain）。
    pub fn refresh_status(&mut self, cx: &App) {
        let ai_settings = read_ai_settings(cx);
        self.rule_template_fallback = ai_settings.rule_template_fallback;
        let mut guard = lock_runtime(&self.runtime);
        if self.status_generation == guard.generation {
            return;
        }
        let next = guard.provider_status(&ai_settings);
        self.status_generation = guard.generation;
        drop(guard);
        self.apply_status_change(next);
    }

    fn apply_status_change(&mut self, next: AiProviderStatus) {
        if (self.status.provider_id != next.provider_id || !next.configured)
            && self
                .consent_prompt
                .as_ref()
                .is_some_and(|prompt| prompt.provider_id != next.provider_id)
        {
            self.consent_prompt = None;
        }
        self.status = next;
    }

    pub fn status(&self) -> &AiProviderStatus {
        &self.status
    }

    pub fn is_available(&self) -> bool {
        self.status.configured
    }

    pub fn rule_template_fallback_enabled(&self) -> bool {
        self.rule_template_fallback
    }

    /// 「✨ 生成信息」AI 按钮是否应显示（未配置 provider / 缺 key 时隐藏）。
    pub fn shows_ai_generate_button(&self) -> bool {
        self.status.configured
    }

    /// 纯本地规则模板按钮是否应显示（未配置 provider 且规则模板开关开启时）。
    pub fn shows_local_rule_template_button(&self) -> bool {
        !self.status.configured && self.rule_template_fallback
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn draft(&self) -> Option<&CommitMessageDraft> {
        self.draft.as_ref()
    }

    pub fn draft_mode(&self) -> CommitMode {
        self.draft_mode
    }

    pub fn variant(&self) -> CommitVariant {
        self.variant
    }

    pub fn draft_is_stale(&self, current_index_tree: Option<&str>) -> bool {
        self.draft
            .as_ref()
            .zip(current_index_tree)
            .is_some_and(|(draft, current)| draft.is_draft_stale(current))
    }

    pub fn consent_prompt(&self) -> Option<&AiCommitConsentPrompt> {
        self.consent_prompt.as_ref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// 「撤销采用」可用的前提：采用后用户尚未手动修改编辑框内容（允许尾部换行差异）。
    pub fn can_undo_adopt(&self, current_message: &str) -> bool {
        match (&self.pre_adopt_message, &self.adopted_message) {
            (Some(_), Some(adopted)) => {
                adopted.trim_end_matches(['\r', '\n'])
                    == current_message.trim_end_matches(['\r', '\n'])
            }
            _ => false,
        }
    }

    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    pub fn clear_cache(&mut self) {
        self.cache.clear();
    }

    /// 编辑框内容变化回调：用户手动改过（与采用文本不一致）后隐藏「撤销采用」。
    pub fn note_editor_changed(&mut self, new_message: &str) {
        if !self.can_undo_adopt(new_message) {
            self.pre_adopt_message = None;
            self.adopted_message = None;
        }
    }

    /// 提交成功后清理草稿 / 同意框 / 缓存（编辑框已由提交逻辑清空）。
    pub fn clear_after_commit(&mut self) {
        self.draft = None;
        self.consent_prompt = None;
        self.pre_adopt_message = None;
        self.adopted_message = None;
        self.error = None;
        self.epoch = self.epoch.wrapping_add(1);
        self.cache.clear();
        let slot = self
            .job
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.loading = slot.in_flight;
    }

    /// 用户点击「采用」：返回要填入编辑框的草稿文本并关闭草稿待确认卡。
    /// **只返回文本**，由视图层写入编辑框；绝不触发提交。采用前的编辑框原文被记录，
    /// 供「撤销采用」恢复（用户手改后失效）。
    pub fn adopt_draft(&mut self, current_editor_message: &str) -> Option<String> {
        let draft = self.draft.take()?;
        let text = draft.message_text();
        self.pre_adopt_message = Some(current_editor_message.to_string());
        self.adopted_message = Some(text.clone());
        self.error = None;
        self.notice = Some("已采用草稿填入编辑框（可继续手改；未提交）".to_string());
        Some(text)
    }

    /// 用户点击「撤销」：丢弃待确认草稿，不触碰编辑框原文。
    pub fn discard_draft(&mut self) -> bool {
        let had = self.draft.take().is_some();
        if had {
            self.error = None;
            self.notice = Some("已撤销 AI 草稿（编辑框内容保持不变）".to_string());
        }
        had
    }

    /// 用户点击「撤销采用」（采用后尚未手改时可用）：恢复采用前的编辑框原文。
    pub fn undo_adopt(&mut self, current_editor_message: &str) -> Option<String> {
        if !self.can_undo_adopt(current_editor_message) {
            return None;
        }
        let original = self.pre_adopt_message.take()?;
        self.adopted_message = None;
        self.notice = Some("已撤销采用，恢复原编辑框文字（未提交）".to_string());
        Some(original)
    }

    /// 提交面板「✨ 生成信息」按钮 / `Ctrl/Cmd+G` 主入口。
    ///
    /// - 已配置 provider → 走 AI 生成（同意门控 → 树哈希缓存 → provider → 草稿待确认）。
    /// - 未配置 provider 且规则模板开启 → 走纯本地规则模板草稿（0 provider 调用）。
    /// - 未配置 provider 且规则模板关闭 → 只给非阻塞提示，返回 false。
    pub fn request_generate(
        &mut self,
        repo: &Path,
        mode: CommitMode,
        _current_message: &str,
        cx: &mut App,
    ) -> bool {
        self.refresh_status(cx);
        if self.loading {
            return false;
        }
        if !self.status.configured {
            if self.rule_template_fallback {
                return self.generate_rule_template(repo, mode, cx);
            }
            self.error = Some(
                "未配置 AI provider（规则模板已关闭）；请去 Preferences → AI 配置".to_string(),
            );
            self.notice = None;
            return false;
        }
        self.request_ai(
            repo,
            CommitAiRequest {
                mode,
                variant: CommitVariant::Standard,
                force: false,
                previous_subject: None,
            },
            cx,
        )
    }

    /// 纯本地规则模板生成（不调用任何 provider、不需要同意、不联网）：
    /// 结果同样进入草稿待确认态，绝不直接替换编辑框。
    pub fn generate_rule_template(&mut self, repo: &Path, mode: CommitMode, _cx: &mut App) -> bool {
        match probe_commit(repo, mode) {
            Ok(probe) => {
                if probe.is_empty_diff() {
                    self.notice = Some(empty_diff_message(&probe));
                    self.error = None;
                    self.consent_prompt = None;
                    return false;
                }
                let draft = rule_template_draft(&probe.stats, &probe.tree_hash);
                self.draft = Some(draft);
                self.draft_mode = mode;
                self.variant = CommitVariant::Standard;
                self.consent_prompt = None;
                self.pre_adopt_message = None;
                self.adopted_message = None;
                self.error = None;
                self.notice = Some(
                    "已用本地规则模板生成草稿（未调用 AI provider；编辑框未改动，确认后采用）"
                        .to_string(),
                );
                true
            }
            Err(err) => {
                self.error = Some(format!("本地规则模板读取变更统计失败（不影响提交）：{err}"));
                self.notice = None;
                false
            }
        }
    }

    fn request_ai(&mut self, repo: &Path, req: CommitAiRequest, cx: &mut App) -> bool {
        let CommitAiRequest {
            mode,
            variant,
            force,
            previous_subject,
        } = req;
        if self.loading {
            return false;
        }
        self.refresh_status(cx);
        if !self.status.configured {
            self.error = Some(format!(
                "AI 未配置或不可用（未发送请求）：{}",
                self.status.reason.as_deref().unwrap_or("未配置 provider")
            ));
            return false;
        }

        let ai_settings = read_ai_settings(cx);
        let base_options = commit_message_options_from_ai_settings(&ai_settings);
        let directive = variant_directive(variant, previous_subject.as_deref());
        // 为变体附加指令预留字节预算，保证整条 user_prompt 仍 ≤ max_context_bytes（默认 200KB）。
        let prompt_options = if directive.is_empty() {
            base_options.clone()
        } else {
            let budget = base_options
                .max_context_bytes
                .saturating_sub(directive.len() + 32)
                .max(1);
            base_options.clone().with_max_context_bytes(budget)
        };
        let prepared = match build_commit_request(repo, mode, &prompt_options) {
            Ok(prepared) => prepared,
            Err(err) => {
                self.error = Some(format!("构造提交上下文失败（未发送请求）：{err}"));
                self.consent_prompt = None;
                return false;
            }
        };
        if prepared.context.is_empty_diff() {
            self.consent_prompt = None;
            self.notice = Some(empty_diff_message(&CommitAiProbe {
                tree_hash: prepared.tree_hash.clone(),
                stats: prepared.context.stats,
                untracked_count: prepared.context.untracked_files.len(),
            }));
            self.error = None;
            return false;
        }

        let repo_key = repo.to_string_lossy().into_owned();
        let needs_consent = {
            let mut guard = lock_runtime(&self.runtime);
            guard.reload_consent();
            guard.consent.requires_consent_for(
                &repo_key,
                &self.status.provider_id,
                PURPOSE_COMMIT_MESSAGE,
            )
        };
        if needs_consent {
            self.consent_prompt = Some(AiCommitConsentPrompt {
                repo_key,
                provider_id: self.status.provider_id.clone(),
                provider_label: self.status.provider_label.clone(),
                summary: prepared.summary(&self.status.provider_label),
                sent_lines: prepared.sent_lines,
                byte_len: prepared.byte_len,
                mode,
                variant,
                redaction_applied: prepared.context.redaction_applied,
                truncated: prepared.context.truncated,
                untracked_count: prepared.context.untracked_files.len(),
            });
            self.error = None;
            self.notice = None;
            return true;
        }

        let cache_key = CommitDraftCacheKey::from_prepared(
            &repo_key,
            &self.status.provider_id,
            &prepared,
            variant,
            base_options.allow_ai_trailer,
        );
        if !force
            && variant == CommitVariant::Standard
            && let Some(cached) = self.cache.get(&cache_key).cloned()
        {
            self.draft = Some(cached);
            self.draft_mode = mode;
            self.variant = variant;
            self.consent_prompt = None;
            self.pre_adopt_message = None;
            self.adopted_message = None;
            self.error = None;
            self.notice = Some(
                "已生成草稿（暂存区树哈希缓存命中，未重复调用 provider；编辑框未改动）".to_string(),
            );
            return true;
        }

        self.consent_prompt = None;
        let provider_config = provider_config_from_ai_settings(&ai_settings);
        self.spawn_request(CommitAiJobSpec {
            repo_key,
            repo_path: repo.to_path_buf(),
            prepared,
            variant,
            directive,
            commit_options: base_options,
            cache_key,
            provider_config,
        })
    }

    /// 用户点击「同意并生成」：仅记录 `commit_message` 用途同意（落盘成功才发请求），
    /// 不会顺带授予 `conflict_resolution`；随后按当前面板模式生成草稿。
    pub fn accept_consent(
        &mut self,
        repo: &Path,
        mode: CommitMode,
        _current_message: &str,
        cx: &mut App,
    ) -> bool {
        self.refresh_status(cx);
        let Some(prompt) = self.consent_prompt.take() else {
            return false;
        };
        let repo_key = repo.to_string_lossy().into_owned();
        if prompt.repo_key != repo_key || prompt.provider_id != self.status.provider_id {
            self.error = Some(
                "同意对话框对应的仓库或 provider 已变化，已取消本次请求（未发送任何内容）"
                    .to_string(),
            );
            return false;
        }
        if let Err(err) = grant_commit_message_ai_consent(&prompt.repo_key, &prompt.provider_id, cx)
        {
            self.error = Some(format!("同意记录写入失败，未发送任何请求：{err}"));
            return false;
        }
        // 授权成功后以当前暂存区重新构造上下文并强制生成（跳过缓存），不弹第二次同意框。
        self.request_ai(
            repo,
            CommitAiRequest {
                mode,
                variant: prompt.variant,
                force: true,
                previous_subject: None,
            },
            cx,
        )
    }

    /// 用户取消同意：不记录同意、不发任何请求。
    pub fn cancel_consent(&mut self) -> bool {
        let had = self.consent_prompt.take().is_some();
        if had {
            self.notice = Some("已取消 AI 提交信息生成同意（未发送任何内容）".to_string());
            self.error = None;
        }
        had
    }

    /// 重生成变体（更简洁 / 更详细 / 换措辞）或普通重新生成（`CommitVariant::Standard`）。
    /// 强制绕过树哈希缓存；若未同意则同样先走同意门控。
    pub fn regenerate_variant(
        &mut self,
        variant: CommitVariant,
        repo: &Path,
        mode: CommitMode,
        current_message: &str,
        cx: &mut App,
    ) -> bool {
        self.refresh_status(cx);
        if self.loading {
            return false;
        }
        if !self.status.configured {
            if self.rule_template_fallback {
                return self.generate_rule_template(repo, mode, cx);
            }
            self.error = Some("AI 未配置且规则模板已关闭，无法重生成（不影响提交）".to_string());
            return false;
        }
        let previous_subject = self
            .draft
            .as_ref()
            .map(|draft| draft.subject.clone())
            .or_else(|| {
                let first = current_message.lines().next().unwrap_or("").trim();
                if first.is_empty() {
                    None
                } else {
                    Some(first.to_string())
                }
            });
        self.request_ai(
            repo,
            CommitAiRequest {
                mode,
                variant,
                force: true,
                previous_subject,
            },
            cx,
        )
    }

    fn spawn_request(&mut self, spec: CommitAiJobSpec) -> bool {
        let CommitAiJobSpec {
            repo_key,
            repo_path,
            prepared,
            variant,
            directive,
            commit_options,
            cache_key,
            provider_config,
        } = spec;
        if self.loading {
            return false;
        }
        let (credentials, consent_snapshot, provider_override) = {
            let guard = lock_runtime(&self.runtime);
            (
                guard.credentials.clone(),
                guard.consent.clone(),
                guard.provider_override.clone(),
            )
        };
        self.epoch = self.epoch.wrapping_add(1);
        let epoch = self.epoch;
        let mode = prepared.context.mode;
        let provider_id = self.status.provider_id.clone();
        {
            let mut slot = self
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if slot.in_flight {
                self.loading = true;
                return false;
            }
            slot.in_flight = true;
            slot.outcome = None;
        }
        let job = self.job.clone();
        self.loading = true;
        self.error = None;
        self.notice = Some("正在后台生成提交信息草稿（编辑框未改动）…".to_string());
        let thread_mode = mode;
        let spawned = std::thread::Builder::new()
            .name("bosk-ai-commit-msg".into())
            .spawn(move || {
                let provider: Option<Arc<dyn AiProvider>> =
                    if let Some(provider) = provider_override {
                        Some(provider)
                    } else {
                        provider_config.map(|cfg| create_provider(&cfg, credentials.clone()))
                    };
                let result = match &provider {
                    Some(provider) => run_commit_generation(
                        &prepared,
                        provider.as_ref(),
                        &provider_id,
                        &repo_key,
                        &directive,
                        &commit_options,
                        &consent_snapshot,
                    ),
                    None => Err(AiError::NotConfigured(
                        "未配置 AI provider，无法生成提交信息".to_string(),
                    )),
                };
                let mut slot = job.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                slot.outcome = Some(AiCommitJobOutcome {
                    epoch,
                    repo_path,
                    mode: thread_mode,
                    variant,
                    cache_key,
                    result,
                });
                slot.in_flight = false;
            });
        if let Err(err) = spawned {
            self.loading = false;
            let mut slot = self
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.in_flight = false;
            slot.outcome = None;
            self.error = Some(format!("无法启动 AI 生成线程（不影响提交）：{err}"));
            return false;
        }
        true
    }

    /// 轮询后台生成结果；有状态变化（或消费了结果）返回 true。
    pub fn poll(&mut self, expected_repo: &Path) -> bool {
        let (outcome, in_flight) = {
            let mut slot = self
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (slot.outcome.take(), slot.in_flight)
        };
        let loading_changed = self.loading != in_flight;
        self.loading = in_flight;
        let Some(outcome) = outcome else {
            return loading_changed;
        };
        if outcome.epoch != self.epoch || outcome.repo_path != expected_repo {
            return true;
        }
        self.consent_prompt = None;
        match outcome.result {
            Ok(draft) => {
                let source_label = match draft.source {
                    DraftSource::AiJson => "AI JSON（schema 通过）",
                    DraftSource::AiPlainText => "AI 纯文本回退解析",
                    DraftSource::RuleTemplate => "本地规则模板回退",
                };
                let is_rule_fallback = draft.source == DraftSource::RuleTemplate;
                if draft.source != DraftSource::RuleTemplate {
                    self.cache.insert(outcome.cache_key, draft.clone());
                }
                self.draft_mode = outcome.mode;
                self.variant = outcome.variant;
                self.draft = Some(draft);
                self.pre_adopt_message = None;
                self.adopted_message = None;
                self.error = None;
                self.notice = Some(if is_rule_fallback {
                    "已回退本地规则模板草稿（未采用前编辑框不变，不阻塞提交）".to_string()
                } else {
                    format!(
                        "已生成草稿（{source_label} · {}；仅草稿待确认，未改编辑框、未提交）",
                        outcome.variant.label()
                    )
                });
            }
            Err(err) => {
                self.error = Some(format!(
                    "AI 生成未成功（不阻塞提交，可手写或继续提交）：{err}"
                ));
                self.notice = None;
            }
        }
        true
    }
}

fn empty_diff_message(probe: &CommitAiProbe) -> String {
    if probe.untracked_count > 0 {
        format!(
            "这次提交算出的 diff 为空：有 {} 个未跟踪文件未暂存，请先暂存再生成（未发送请求）",
            probe.untracked_count
        )
    } else {
        "这次提交没有任何变更（diff 为空，含纯改信息 amend 的情况），未发送生成请求".to_string()
    }
}

/// 草稿卡对比摘要（纯函数，便于单测与视图共用）：同时展示当前编辑框与草稿文本。
pub fn draft_compare_summary(current_message: &str, draft: &CommitMessageDraft) -> String {
    let draft_text = draft.message_text();
    let current_trimmed = current_message.trim_end();
    if current_trimmed.trim().is_empty() {
        return format!(
            "编辑框当前为空，采用后填入草稿（{} 字）：{}",
            draft_text.trim().chars().count(),
            draft_text.trim()
        );
    }
    format!(
        "当前编辑框（{} 字）：{}  →  草稿（{} 字）：{}",
        current_trimmed.chars().count(),
        current_trimmed,
        draft_text.trim().chars().count(),
        draft_text.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct TempRepo(PathBuf);

    impl TempRepo {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "bosk-ai-commit-unit-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("mkdir temp repo");
            let repo = Self(path);
            repo.git(&["init", "-q", "-b", "main"]);
            repo.git(&["config", "user.email", "unit@bosk.local"]);
            repo.git(&["config", "user.name", "Unit Test"]);
            repo.git(&["config", "core.autocrlf", "false"]);
            repo.git(&["config", "commit.gpgsign", "false"]);
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&self.0)
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn probe_commit_matches_ai_resolver_context_across_modes_and_untracked() {
        let repo = TempRepo::new("probe");
        fs::write(repo.0.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        repo.git(&["add", "."]);
        repo.git(&["commit", "-q", "-m", "feat: initial"]);

        // 干净工作区：普通与 amend（纯改信息 amend，git diff --cached HEAD~1 在 root commit
        // 对比空树非空；先造第二个 commit 再测纯改信息 amend）。
        let opts = CommitMessageOptions::default();
        let normal_clean = build_commit_request(&repo.0, CommitMode::Normal, &opts).unwrap();
        let probe_clean = probe_commit(&repo.0, CommitMode::Normal).unwrap();
        assert!(normal_clean.context.is_empty_diff());
        assert_eq!(
            probe_clean.is_empty_diff(),
            normal_clean.context.is_empty_diff()
        );
        assert_eq!(probe_clean.tree_hash, normal_clean.tree_hash);

        fs::write(repo.0.join("a.txt"), "one\nchanged-two\nthree\nfour\n").unwrap();
        repo.git(&["add", "a.txt"]);
        // 未暂存工作区再改 + 未跟踪文件（Normal 模式均不进 diff，但 untracked_count 统计到）。
        fs::write(
            repo.0.join("a.txt"),
            "one\nchanged-two\nthree\nfour\nunstaged-five\n",
        )
        .unwrap();
        fs::write(repo.0.join("untracked.txt"), "brand new\n").unwrap();

        for mode in [CommitMode::Normal, CommitMode::Amend, CommitMode::All] {
            let prepared = build_commit_request(&repo.0, mode, &opts).unwrap();
            let probe = probe_commit(&repo.0, mode).unwrap();
            assert_eq!(
                probe.is_empty_diff(),
                prepared.context.is_empty_diff(),
                "mode {mode:?} empty diff parity"
            );
            assert_eq!(
                probe.stats, prepared.context.stats,
                "mode {mode:?} stats parity"
            );
            assert_eq!(probe.tree_hash, prepared.tree_hash);
            assert_eq!(
                probe.untracked_count,
                prepared.context.untracked_files.len()
            );
        }
        // Normal 模式 unstaged-five 不进 diff；All 模式（git diff HEAD）包含 unstaged。
        let normal_prepared = build_commit_request(&repo.0, CommitMode::Normal, &opts).unwrap();
        assert!(!normal_prepared.user_prompt.contains("unstaged-five"));
        let all_prepared = build_commit_request(&repo.0, CommitMode::All, &opts).unwrap();
        assert!(all_prepared.user_prompt.contains("unstaged-five"));

        // 纯改信息 amend：把暂存内容提交后，amend 相对 HEAD~1 仍有变更（HEAD~1 是上一个提交），
        // 但相对 HEAD 无变更——ai-resolver Amend 定义为 diff --cached HEAD~1，与 probe 完全一致。
        repo.git(&["commit", "-q", "-m", "fix: second"]);
        let amend_prepared = build_commit_request(&repo.0, CommitMode::Amend, &opts).unwrap();
        let amend_probe = probe_commit(&repo.0, CommitMode::Amend).unwrap();
        assert_eq!(
            amend_probe.is_empty_diff(),
            amend_prepared.context.is_empty_diff()
        );
        assert_eq!(amend_probe.stats, amend_prepared.context.stats);
    }

    #[test]
    fn variant_directives_and_cache_and_stale_helpers() {
        assert_eq!(variant_directive(CommitVariant::Standard, None), "");
        for variant in [
            CommitVariant::Concise,
            CommitVariant::Detailed,
            CommitVariant::Rephrase,
        ] {
            let directive = variant_directive(variant, Some("feat: 旧标题"));
            assert!(!directive.is_empty());
            assert!(directive.contains(variant.label()));
        }
        let variant_directive_rephrase =
            variant_directive(CommitVariant::Rephrase, Some("feat: 旧标题"));
        assert!(variant_directive_rephrase.contains("feat: 旧标题"));
        assert_eq!(commit_mode_for_options(false), CommitMode::Normal);
        assert_eq!(commit_mode_for_options(true), CommitMode::Amend);

        let draft = CommitMessageDraft {
            subject: "feat: x".to_string(),
            body: Some("body line".to_string()),
            r#type: "feat".to_string(),
            confidence: 0.9,
            tree_hash: "abc".to_string(),
            source: DraftSource::AiJson,
        };
        assert!(draft_compare_summary("", &draft).contains("feat: x"));
        assert!(draft_compare_summary("wip: mine", &draft).contains("wip: mine"));
        assert!(draft.is_draft_stale("def"));
        assert!(!draft.is_draft_stale("abc"));
    }
}
