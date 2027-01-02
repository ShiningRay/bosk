//! 冲突面板 AI 合并控制器（issue #133 / docs/plan.md §10.6）。
//!
//! 本模块把 `ai-resolver` 的能力包装为面板内聚的状态机 [`AiPanelController`]，
//! 视图层（[`crate::conflict_panel::ConflictView`]）只负责把它映射为 GPUI 元素与
//! 既有的 `choices: Vec<Option<HunkChoice>>` 选择状态。
//!
//! # 安全不变量（与 §10.9 / issue #133 对齐）
//!
//! 1. **AI 只产生建议**：后台线程只调用 `AiResolver::resolve_with_provider`，返回
//!    `ResolveOutcome`（建议或 schema `Fallback`），绝不触碰工作区文件或 git index。
//! 2. **Accept 只写入内存选择**：Accept 把 `SuggestedResolution.choice`（`HunkChoice`）
//!    交还面板填入 `choices[hunk_id]`（等价于用户点击 Ours/Theirs/手改），**不写文件、
//!    不 stage、不 continue**；后续「写入工作区」「标记已解决（git add）」「Continue」
//!    仍然必须由用户显式点击既有按钮完成。
//! 3. **同意门控**：发请求前用 `build_request` 在本地构造上下文并得到精确的
//!    「将发送约 N 行到 <provider>」摘要；若该 `(repo_key, provider_id)` 对
//!    `conflict_resolution` 用途尚未同意，则只弹出同意对话框、不发任何请求。
//!    用户点击同意后调用 `ConsentStore::grant_consent_for` 落盘，持久化成功才发请求；
//!    点击取消则直接丢弃请求。`AiResolver::resolve_with_provider` 内部还会再次检查同意。
//! 4. **未配置 provider**：`status.configured == false`，视图层隐藏全部 AI 解决按钮，
//!    控制器自身也拒绝发请求。
//! 5. **schema 回退**：`ResolveOutcome::Fallback` 只填充 `fallback` 原因横幅，清空本次
//!    建议列表，保留原冲突展示与用户已有选择（「仅展示冲突」）。
//! 6. **多标签 / 切文件隔离**：每个 `ConflictView`（每仓库标签一个实例）持有自己的
//!    `AiPanelController`；每次发请求递增 `epoch`，切文件清空状态并递增 `epoch`，
//!    迟到或跨文件的后台结果直接丢弃，绝不串写其它文件或仓库的状态。

use std::sync::{Arc, Mutex};

use ai_resolver::{
    AiError, AiResolver, PURPOSE_CONFLICT_RESOLUTION, QueueItemState, ResolveOutcome,
    SuggestedResolution, TrivialQueue, build_request, collect_trivial_conflicts, create_provider,
};
use conflict::{ConflictHunk, HunkChoice, SideLabels, ThreeWayFile};
use gpui_kit::App;

use crate::ai_settings::{
    AiProviderStatus, AiRuntimeShared, context_options_from_ai_settings, grant_conflict_ai_consent,
    provider_config_from_ai_settings,
};
use crate::conflict_panel::choice_label;
use crate::preferences::SettingsGlobal;

/// `--ai-conflict-demo` 真机截图脚本模式：真实 git merge 冲突仓库 + 显式标注的
/// fake provider（`DemoFakeProvider (本地演示·非真实模型)`）+ 内存 keychain/consent，
/// 不读写用户真实 settings/keychain，仅驱动面板进入各演示态供外部截图。
#[derive(Debug, Clone)]
pub struct AiConflictDemoRun {
    pub scene: String,
    pub stage: u8,
}

impl gpui_kit::Global for AiConflictDemoRun {}

/// AI 请求范围（同意对话框与测试可读）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiRequestScope {
    /// 单个 hunk。
    Hunk(usize),
    /// 显式 hunk 列表（AI 解决全部 / 剩余非平凡 hunk）。
    Hunks(Vec<usize>),
}

/// 同意对话框展示数据（来自本地 `build_request` 统计，发送前生成）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiConsentPrompt {
    pub repo_key: String,
    pub provider_id: String,
    pub provider_label: String,
    /// `PreparedRequest::summary`：形如「将发送约 N 行到 <provider>」。
    pub summary: String,
    pub sent_lines: usize,
    pub file_path: String,
    pub hunk_ids: Vec<usize>,
    pub redaction_applied: bool,
    pub truncated: bool,
    pub scope: AiRequestScope,
    pub(crate) hunks: Vec<ConflictHunk>,
}

/// 用户对单条 AI 建议的审核决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiReviewDecision {
    /// 待用户审核。
    Pending,
    /// 用户已 Accept（已映射为 `HunkChoice` 填入选择，尚未写文件 / stage）。
    Accepted,
    /// 用户已 Reject（保持原选择不变）。
    Rejected,
    /// 用户选择手改或手动覆盖了建议。
    ManualEdited,
}

impl AiReviewDecision {
    /// 中文状态标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "待审核",
            Self::Accepted => "已 Accept（仅填入选择，未落盘）",
            Self::Rejected => "已 Reject（保持原状）",
            Self::ManualEdited => "手改 / 手动覆盖",
        }
    }
}

/// 单条 hunk 建议及其审核状态。
#[derive(Debug, Clone, PartialEq)]
pub struct HunkAiReview {
    pub suggestion: SuggestedResolution,
    pub decision: AiReviewDecision,
}

/// 把建议渲染成一行可比较的摘要（含分辨率、置信度、理由、审核状态）。
pub fn suggestion_summary_text(review: &HunkAiReview, labels: SideLabels) -> String {
    let pct = (review.suggestion.confidence.clamp(0.0, 1.0) * 100.0).round() as i32;
    format!(
        "AI 建议：{} · 置信度 {}% · 理由：{} · {}",
        choice_label(&review.suggestion.choice, labels),
        pct,
        review.suggestion.reason,
        review.decision.label()
    )
}

/// 平凡队列单项状态的中文标签。
pub fn queue_item_state_label(state: QueueItemState) -> &'static str {
    match state {
        QueueItemState::Pending => "待审核",
        QueueItemState::Current => "当前待审",
        QueueItemState::Skipped => "已跳过",
        QueueItemState::Resolved => "已应用选择",
    }
}

/// schema 校验失败回退信息（「仅展示冲突」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiFallbackInfo {
    pub reason: String,
    pub summary: String,
}

struct AiJobOutcome {
    epoch: u64,
    file_path: String,
    result: Result<ResolveOutcome, AiError>,
}

#[derive(Default)]
struct AiJobSlot {
    in_flight: bool,
    outcome: Option<AiJobOutcome>,
}

/// 单个冲突面板的 AI 状态控制器（每仓库标签 / 每 `ConflictView` 一份）。
pub struct AiPanelController {
    runtime: Arc<Mutex<AiRuntimeShared>>,
    status: AiProviderStatus,
    status_generation: u64,
    suggestions: Vec<HunkAiReview>,
    consent_prompt: Option<AiConsentPrompt>,
    loading: bool,
    error: Option<String>,
    fallback: Option<AiFallbackInfo>,
    summary: Option<String>,
    epoch: u64,
    job: Arc<Mutex<AiJobSlot>>,
    trivial_queue: Option<TrivialQueue>,
}

impl AiPanelController {
    pub fn new(runtime: Arc<Mutex<AiRuntimeShared>>, cx: &App) -> Self {
        let ai_settings = cx
            .try_global::<SettingsGlobal>()
            .map(|global| global.store.resolve().ai)
            .unwrap_or_default();
        let mut guard = runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let status = guard.provider_status(&ai_settings);
        let generation = guard.generation;
        drop(guard);
        Self {
            runtime,
            status,
            status_generation: generation,
            suggestions: Vec::new(),
            consent_prompt: None,
            loading: false,
            error: None,
            fallback: None,
            summary: None,
            epoch: 0,
            job: Arc::new(Mutex::new(AiJobSlot::default())),
            trivial_queue: None,
        }
    }

    /// 刷新缓存的 provider 可用性（读取当前 `SettingsGlobal` 配置；可用性由
    /// `ai-resolver` 的 `AiResolver::availability()` 判定）。
    pub fn refresh_status(&mut self, cx: &App) {
        let mut guard = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.status_generation == guard.generation {
            return;
        }
        let ai_settings = cx
            .try_global::<SettingsGlobal>()
            .map(|global| global.store.resolve().ai)
            .unwrap_or_default();
        let next = guard.provider_status(&ai_settings);
        self.status_generation = guard.generation;
        drop(guard);
        self.apply_status_change(next);
    }

    fn apply_status_change(&mut self, next: AiProviderStatus) {
        if self.status.provider_id != next.provider_id || !next.configured {
            // provider 变更或变为不可用：关闭旧 provider 的待决同意框，绝不跨 provider 复用。
            if self
                .consent_prompt
                .as_ref()
                .is_some_and(|prompt| prompt.provider_id != next.provider_id)
            {
                self.consent_prompt = None;
            }
        }
        self.status = next;
    }

    pub fn status(&self) -> &AiProviderStatus {
        &self.status
    }

    pub fn is_available(&self) -> bool {
        self.status.configured
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn suggestions(&self) -> &[HunkAiReview] {
        &self.suggestions
    }

    pub fn suggestion_for(&self, hunk_id: usize) -> Option<&HunkAiReview> {
        self.suggestions
            .iter()
            .find(|review| review.suggestion.hunk_id == hunk_id)
    }

    pub fn consent_prompt(&self) -> Option<&AiConsentPrompt> {
        self.consent_prompt.as_ref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn fallback(&self) -> Option<&AiFallbackInfo> {
        self.fallback.as_ref()
    }

    pub fn summary(&self) -> Option<&str> {
        self.summary.as_deref()
    }

    pub fn trivial_queue(&self) -> Option<&TrivialQueue> {
        self.trivial_queue.as_ref()
    }

    /// 切文件 / 重新加载三方内容时清空该文件专属 AI 状态并使在飞旧请求结果失效。
    pub fn clear_file_state(&mut self) {
        self.suggestions.clear();
        self.consent_prompt = None;
        self.error = None;
        self.fallback = None;
        self.summary = None;
        self.trivial_queue = None;
        self.epoch = self.epoch.wrapping_add(1);
        let slot = self
            .job
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.loading = slot.in_flight;
    }

    /// 请求单 hunk 或一组 hunk 的 AI 建议：先做上下文安全构造，再按同意门控决定
    /// 弹同意框还是后台发送。绝不写文件、不 stage。
    pub fn request_hunks(
        &mut self,
        repo_key: &str,
        file_path: &str,
        three_way: &ThreeWayFile,
        target_hunks: Vec<ConflictHunk>,
        scope: AiRequestScope,
        cx: &mut App,
    ) -> bool {
        self.refresh_status(cx);
        if !self.status.configured {
            self.error = Some(format!(
                "AI 未配置或不可用（未发送请求）：{}",
                self.status.reason.as_deref().unwrap_or("未配置 provider")
            ));
            return false;
        }
        if self.loading {
            return false;
        }
        if target_hunks.is_empty() {
            self.error = Some("当前没有可请求 AI 的冲突 hunk（未发送请求）".to_string());
            return false;
        }

        let ai_settings = cx
            .try_global::<SettingsGlobal>()
            .map(|global| global.store.resolve().ai)
            .unwrap_or_default();
        let context_options = context_options_from_ai_settings(&ai_settings);
        let prepared = match build_request(three_way, &target_hunks, &context_options) {
            Ok(prepared) => prepared,
            Err(err) => {
                self.error = Some(format!("上下文安全校验未通过（未发送请求）：{err}"));
                self.fallback = None;
                self.consent_prompt = None;
                return false;
            }
        };

        let needs_consent = {
            let guard = self
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.consent.requires_consent_for(
                repo_key,
                &self.status.provider_id,
                PURPOSE_CONFLICT_RESOLUTION,
            )
        };
        if needs_consent {
            self.consent_prompt = Some(AiConsentPrompt {
                repo_key: repo_key.to_string(),
                provider_id: self.status.provider_id.clone(),
                provider_label: self.status.provider_label.clone(),
                summary: prepared.summary(&self.status.provider_label),
                sent_lines: prepared.sent_lines,
                file_path: file_path.to_string(),
                hunk_ids: prepared.hunk_ids.clone(),
                redaction_applied: prepared.redaction_applied,
                truncated: prepared.truncated,
                scope,
                hunks: target_hunks,
            });
            self.error = None;
            self.fallback = None;
            return true;
        }

        self.spawn_request(
            repo_key.to_string(),
            file_path.to_string(),
            three_way.clone(),
            target_hunks,
            context_options,
            provider_config_from_ai_settings(&ai_settings),
        )
    }

    /// 用户在同意对话框点击「同意」：记录 `conflict_resolution` 用途同意到
    /// `ConsentStore`（落盘），成功后才发请求；文件/仓库/provider 已切换则拒绝。
    pub fn accept_consent(
        &mut self,
        current_repo_key: &str,
        three_way: Option<ThreeWayFile>,
        cx: &mut App,
    ) -> bool {
        let Some(prompt) = self.consent_prompt.take() else {
            return false;
        };
        let matches_context = three_way.as_ref().is_some_and(|three_way| {
            prompt.repo_key == current_repo_key
                && three_way.path == prompt.file_path
                && prompt.provider_id == self.status.provider_id
        });
        if !matches_context {
            self.error = Some(
                "同意对话框对应的文件或 provider 已变化，已取消本次请求（未发送任何内容）"
                    .to_string(),
            );
            return false;
        };
        let Some(three_way) = three_way else {
            return false;
        };
        if let Err(err) = grant_conflict_ai_consent(&prompt.repo_key, &prompt.provider_id, cx) {
            self.error = Some(format!("同意记录写入失败，未发送任何请求：{err}"));
            return false;
        }
        let ai_settings = cx
            .try_global::<SettingsGlobal>()
            .map(|global| global.store.resolve().ai)
            .unwrap_or_default();
        let context_options = context_options_from_ai_settings(&ai_settings);
        self.spawn_request(
            prompt.repo_key,
            prompt.file_path,
            three_way,
            prompt.hunks,
            context_options,
            provider_config_from_ai_settings(&ai_settings),
        )
    }

    /// 用户取消同意对话框：不记录同意、不发任何请求。
    pub fn cancel_consent(&mut self) -> bool {
        self.consent_prompt.take().is_some()
    }

    fn spawn_request(
        &mut self,
        repo_key: String,
        file_path: String,
        three_way: ThreeWayFile,
        target_hunks: Vec<ConflictHunk>,
        context_options: ai_resolver::ContextOptions,
        config: Option<ai_resolver::ProviderConfig>,
    ) -> bool {
        let (credentials, consent_snapshot, provider_override) = {
            let guard = self
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                guard.credentials.clone(),
                guard.consent.clone(),
                guard.provider_override.clone(),
            )
        };
        self.consent_prompt = None;
        self.error = None;
        self.fallback = None;
        self.epoch = self.epoch.wrapping_add(1);
        let epoch = self.epoch;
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
        let spawned = std::thread::Builder::new()
            .name("bosk-ai-conflict-resolve".into())
            .spawn(move || {
                let resolver = AiResolver::new()
                    .with_credentials(credentials.clone())
                    .with_consent(consent_snapshot)
                    .with_context_options(context_options);
                let result = if let Some(provider) = &provider_override {
                    resolver.resolve_with_provider(
                        provider.as_ref(),
                        &provider_id,
                        &repo_key,
                        &three_way,
                        &target_hunks,
                    )
                } else if let Some(cfg) = &config {
                    let provider = create_provider(cfg, credentials.clone());
                    resolver.resolve_with_provider(
                        provider.as_ref(),
                        &provider_id,
                        &repo_key,
                        &three_way,
                        &target_hunks,
                    )
                } else {
                    Err(AiError::NotConfigured(
                        "未配置 AI provider，AI 冲突合并不可用".to_string(),
                    ))
                };
                let mut slot = job.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                slot.outcome = Some(AiJobOutcome {
                    epoch,
                    file_path,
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
            self.error = Some(format!("无法启动 AI 请求线程：{err}"));
            return false;
        }
        true
    }

    pub fn poll(&mut self, current_file_path: Option<&str>, hunk_ids: &[usize]) -> bool {
        let (outcome, in_flight) = {
            let mut slot = self
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (slot.outcome.take(), slot.in_flight)
        };
        self.loading = in_flight;
        let Some(outcome) = outcome else {
            return false;
        };
        if outcome.epoch != self.epoch || current_file_path != Some(outcome.file_path.as_str()) {
            return true;
        }
        match outcome.result {
            Ok(ResolveOutcome::Suggested {
                suggestions,
                summary,
                sent_lines,
                ..
            }) => {
                self.error = None;
                self.fallback = None;
                self.summary = Some(format!(
                    "{summary} · 实际发送上下文 {sent_lines} 行 · 返回 {} 条建议（仅建议，未写文件未 add）",
                    suggestions.len()
                ));
                let mut incoming = Vec::new();
                for suggestion in suggestions {
                    if hunk_ids.contains(&suggestion.hunk_id) {
                        incoming.push(HunkAiReview {
                            suggestion,
                            decision: AiReviewDecision::Pending,
                        });
                    }
                }
                for review in incoming {
                    if let Some(existing) = self
                        .suggestions
                        .iter_mut()
                        .find(|item| item.suggestion.hunk_id == review.suggestion.hunk_id)
                    {
                        *existing = review;
                    } else {
                        self.suggestions.push(review);
                    }
                }
                self.suggestions.sort_by_key(|item| item.suggestion.hunk_id);
            }
            Ok(ResolveOutcome::Fallback {
                reason, summary, ..
            }) => {
                // schema / 输出校验失败：清空建议，仅展示原冲突与回退原因；不动用户选择。
                self.suggestions.clear();
                self.error = None;
                self.summary = None;
                self.fallback = Some(AiFallbackInfo { reason, summary });
            }
            Err(err) => {
                self.error = Some(err.to_string());
            }
        }
        true
    }

    // -----------------------------------------------------------------------
    // 建议审核（Accept / Reject / 手改）——只改状态与返回 HunkChoice，绝不落盘
    // -----------------------------------------------------------------------

    /// 标记某 hunk 建议为 Accepted，返回要写入面板选择的 `HunkChoice`。
    pub fn mark_accepted(&mut self, hunk_id: usize) -> Option<HunkChoice> {
        let review = self
            .suggestions
            .iter_mut()
            .find(|review| review.suggestion.hunk_id == hunk_id)?;
        review.decision = AiReviewDecision::Accepted;
        Some(review.suggestion.choice.clone())
    }

    /// 标记某 hunk 建议为 Rejected；不改变用户原选择。
    pub fn mark_rejected(&mut self, hunk_id: usize) -> bool {
        let Some(review) = self
            .suggestions
            .iter_mut()
            .find(|review| review.suggestion.hunk_id == hunk_id)
        else {
            return false;
        };
        review.decision = AiReviewDecision::Rejected;
        true
    }

    /// 用户对该 hunk 选择手改：标记 `ManualEdited`，若建议本身是 Manual 则返回其
    /// 文本作为手改编辑框初始值（方便在 AI 草稿基础上修改）。
    pub fn mark_manual_edit(&mut self, hunk_id: usize) -> Option<Option<String>> {
        let review = self
            .suggestions
            .iter_mut()
            .find(|review| review.suggestion.hunk_id == hunk_id)?;
        review.decision = AiReviewDecision::ManualEdited;
        let prefill = match &review.suggestion.choice {
            HunkChoice::Manual(text) => Some(text.clone()),
            _ => None,
        };
        Some(prefill)
    }

    /// 用户点击原生 Ours/Theirs/Both 按钮覆盖了 AI 建议：把该 hunk 建议标为手动覆盖。
    pub fn note_choice_overridden(&mut self, hunk_id: usize) {
        if let Some(review) = self
            .suggestions
            .iter_mut()
            .find(|review| review.suggestion.hunk_id == hunk_id)
            && review.decision != AiReviewDecision::ManualEdited
        {
            review.decision = AiReviewDecision::ManualEdited;
        }
    }

    // -----------------------------------------------------------------------
    // 平凡冲突启发式队列（纯本地，不依赖 provider；不自动写盘 / stage）
    // -----------------------------------------------------------------------

    /// 用 `ai-resolver::collect_trivial_conflicts` 分拣平凡冲突并启动 `TrivialQueue`。
    /// 返回识别到的平凡冲突数量（0 时不创建队列）。
    pub fn start_trivial_queue(
        &mut self,
        three_way: &ThreeWayFile,
        hunks: &[ConflictHunk],
    ) -> usize {
        let conflicts = collect_trivial_conflicts(three_way, hunks);
        let count = conflicts.len();
        if count == 0 {
            self.trivial_queue = None;
            return 0;
        }
        let mut queue = TrivialQueue::new(conflicts);
        let _ = queue.start();
        self.trivial_queue = Some(queue);
        count
    }

    /// 审核并接受当前项：推进队列并返回 `(hunk_id, HunkChoice)` 供面板写入内存选择。
    pub fn trivial_accept(&mut self) -> Result<Option<(usize, HunkChoice)>, String> {
        let Some(queue) = self.trivial_queue.as_mut() else {
            return Err("平凡冲突队列尚未启动".to_string());
        };
        queue
            .accept()
            .map(|item| item.map(|c| (c.hunk_id, c.suggested_choice)))
            .map_err(|err| err.to_string())
    }

    /// 跳过当前项：推进队列，不返回选择（调用方保持该 hunk 原选择不变）。
    pub fn trivial_skip(&mut self) -> Result<Option<usize>, String> {
        let Some(queue) = self.trivial_queue.as_mut() else {
            return Err("平凡冲突队列尚未启动".to_string());
        };
        queue
            .skip()
            .map(|item| item.map(|c| c.hunk_id))
            .map_err(|err| err.to_string())
    }

    pub fn trivial_pause(&mut self) -> Result<(), String> {
        let Some(queue) = self.trivial_queue.as_mut() else {
            return Err("平凡冲突队列尚未启动".to_string());
        };
        queue.pause().map_err(|err| err.to_string())
    }

    pub fn trivial_resume(&mut self) -> Result<(), String> {
        let Some(queue) = self.trivial_queue.as_mut() else {
            return Err("平凡冲突队列尚未启动".to_string());
        };
        queue.resume().map_err(|err| err.to_string())
    }

    pub fn close_trivial_queue(&mut self) {
        self.trivial_queue = None;
    }

    /// 未被识别为平凡冲突的 hunk（供平凡队列完成后一键交 AI 处理；仍需同意与 Accept，
    /// 已被用户跳过的平凡项保持跳过状态，不会被强行混入非平凡批次）。
    pub fn non_trivial_hunks(&self, hunks: &[ConflictHunk]) -> Vec<usize> {
        let trivial_ids: Vec<usize> = self
            .trivial_queue
            .as_ref()
            .map(|queue| {
                queue
                    .items()
                    .iter()
                    .map(|item| item.conflict.hunk_id)
                    .collect()
            })
            .unwrap_or_default();
        hunks
            .iter()
            .filter(|hunk| !trivial_ids.contains(&hunk.id))
            .map(|hunk| hunk.id)
            .collect()
    }
}
