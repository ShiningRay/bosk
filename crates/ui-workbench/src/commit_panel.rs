//! 提交 / Amend 面板内容（issue #96 / docs/plan.md §7 Phase 2 / #24 UI 部分）。
//!
//! 面板挂在底 dock（`CommitPanel`），每个仓库标签一份（随 DockArea 经
//! [`SessionRegistry`](crate::commit_graph::SessionRegistry) 取该标签会话），
//! 因此切换标签时自动跟随当前活动仓库。
//!
//! # 数据与写路径
//!
//! - **暂存列表**：复用 #20 Status 的 `GitEngine::status()` 快照
//!   （[`StatusViewData`] 的 staged 分组，`index.is_some()`），后台线程扫描、
//!   主线程限频轮询；超过 100 行仍走 [`crate::virtual_list`] 虚拟列表。
//! - **提交 / Amend**：全部经 `git-write` 的
//!   [`GitCliWriteEngine::commit`]（`CommitRequest { message, amend,
//!   allow_empty, sign }`，`-F` 传参、`GIT_EDITOR=true`、绝不
//!   `--no-verify`），在后台线程执行，主线程以 [`CommitOutcome`] 展示
//!   `oid` 与 git 实际写入的 `final_message`（钩子改写后的最终信息）。
//! - **失败**：`CommitError::Rejected { hook_output, draft }` / `Failed` /
//!   `SigningFailed` 都保留编辑框与草稿（不自动重试、不加 `--no-verify`），
//!   钩子输出展示在可滚动区域。
//! - **草稿**：按仓库路径存入 GPUI Global [`CommitDraftStore`]；切换标签、
//!   切换仓库或面板重建（布局恢复）后草稿不丢。
//! - **签名**：`CommitRequest::sign` 单次覆盖（默认 `None` / 是
//!   `Some(true)` / 否 `Some(false)`），面板提供三档切换并显示当前档位。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use git_engine::{StatusEntry, WriteError};
use git_write::{CommitError, CommitOutcome, CommitRequest, GitCliWriteEngine};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::list::{List, ListState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, TestSupportExt as _, Window, div, px, rgb,
};

use crate::commit_graph::CommitGraphSession;
use crate::panels::CommitPanel;
use crate::status_view::{StatusCounts, StatusRow, StatusViewData};
use crate::virtual_list::{RowProvider, VirtualListDelegate, virtual_list_state};

/// 暂存列表行高（逻辑像素；虚拟 List 固定行高）。
pub const COMMIT_STAGED_ROW_HEIGHT: f32 = 22.0;
/// 提交在飞时的泵轮询间隔。
const COMMIT_POLL_BUSY: Duration = Duration::from_millis(20);
/// 空闲时的泵轮询间隔。
const COMMIT_POLL_IDLE: Duration = Duration::from_millis(80);

// ---------------------------------------------------------------------------
// 草稿模型与按仓库草稿存储
// ---------------------------------------------------------------------------

/// 提交面板草稿（提交信息 + 选项），按仓库路径保存在
/// [`CommitDraftStore`]；失败（钩子拒绝 / 其它错误）时原样保留。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitDraft {
    /// 完整提交信息（主题 + 正文，多行原样）。
    pub message: String,
    /// `true` → `git commit --amend`。
    pub amend: bool,
    /// `true` → `--allow-empty`。
    pub allow_empty: bool,
    /// 单次签名覆盖：`None` 遵循 git 配置 / `Some(true)` `-S` /
    /// `Some(false)` `--no-gpg-sign`。
    pub sign: Option<bool>,
}

impl CommitDraft {
    /// 当前草稿对应的 [`CommitRequest`]（消息字段单独传入，允许调用方在
    /// 提交瞬间以编辑框当前值为准）。
    pub fn request_with_message(&self, message: impl Into<String>) -> CommitRequest {
        CommitRequest::new(message)
            .with_amend(self.amend)
            .with_allow_empty(self.allow_empty)
            .with_sign(self.sign)
    }
}

/// 按仓库保存草稿的 GPUI Global（键为规范化后的仓库路径）。
#[derive(Default)]
pub struct CommitDraftStore {
    drafts: HashMap<PathBuf, CommitDraft>,
}

impl gpui_kit::Global for CommitDraftStore {}

impl CommitDraftStore {
    /// 取得仓库草稿副本。
    pub fn get(&self, repo: &Path) -> Option<CommitDraft> {
        self.drafts.get(&normalize_repo_key(repo)).cloned()
    }

    /// 写入 / 覆盖仓库草稿。
    pub fn set(&mut self, repo: &Path, draft: CommitDraft) {
        self.drafts.insert(normalize_repo_key(repo), draft);
    }

    /// 移除仓库草稿。
    pub fn remove(&mut self, repo: &Path) -> Option<CommitDraft> {
        self.drafts.remove(&normalize_repo_key(repo))
    }

    /// 当前保存的仓库草稿数量（测试用）。
    pub fn len(&self) -> usize {
        self.drafts.len()
    }

    /// 是否没有任何草稿（测试用）。
    pub fn is_empty(&self) -> bool {
        self.drafts.is_empty()
    }
}

fn normalize_repo_key(repo: &Path) -> PathBuf {
    std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf())
}

/// 读取某仓库已保存的草稿（无 Global / 无记录返回 `None`）。
pub fn stored_commit_draft(cx: &App, repo: &Path) -> Option<CommitDraft> {
    cx.try_global::<CommitDraftStore>()
        .and_then(|store| store.get(repo))
}

/// 提交门禁：禁用状态与原因（UI 提示 + 测试共用）。
///
/// - 提交中禁止重复提交；
/// - 提交信息为空（trim 后）禁止提交；
/// - 非 amend 且未勾选 `allow_empty` 且暂存区为空时禁止提交。
pub fn submit_gate(
    message: &str,
    amend: bool,
    allow_empty: bool,
    staged_count: usize,
    submitting: bool,
) -> Result<(), &'static str> {
    if submitting {
        return Err("正在提交中…");
    }
    if message.trim().is_empty() {
        return Err("请填写提交信息");
    }
    if !amend && !allow_empty && staged_count == 0 {
        return Err("暂存区为空：先暂存改动，或勾选 Amend / allow-empty");
    }
    Ok(())
}

/// 提交失败类别（面板展示用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitFailureKind {
    /// git 钩子拒绝（`CommitError::Rejected`）。
    HookRejected,
    /// 签名失败（`CommitError::SigningFailed`，不会降级为未签名提交）。
    SigningFailed,
    /// 其它失败（`CommitError::Failed`，含空提交 / index.lock / spawn 等）。
    Failed,
}

// ---------------------------------------------------------------------------
// 虚拟暂存列表
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StagedShared {
    rows: Arc<Vec<StatusRow>>,
}

struct CommitStagedRows {
    shared: Arc<Mutex<StagedShared>>,
}

impl RowProvider for CommitStagedRows {
    fn rows(&self, _cx: &App) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .rows
            .len()
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let item = {
            let shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            shared.rows.get(row).cloned()
        };
        match item {
            Some(item) => render_staged_row(&item, cx),
            None => div()
                .h(px(COMMIT_STAGED_ROW_HEIGHT))
                .w_full()
                .into_any_element(),
        }
    }
}

fn render_staged_row(row: &StatusRow, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let color = match row.letter {
        "D" => 0xef6e5e,
        _ => 0x2fbf71,
    };
    h_flex()
        .h(px(COMMIT_STAGED_ROW_HEIGHT))
        .w_full()
        .items_center()
        .gap_2()
        .px_2()
        .child(
            div()
                .w(px(16.0))
                .h(px(16.0))
                .flex_none()
                .rounded_sm()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgb(color).opacity(0.18))
                .text_color(rgb(color))
                .text_size(px(10.0))
                .child(SharedString::from(row.letter)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_size(px(11.0))
                .text_color(theme.foreground)
                .child(SharedString::from(if row.display.is_empty() {
                    row.path.clone()
                } else {
                    row.display.clone()
                })),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// 后台提交任务槽
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CommitJobSlot {
    in_flight: bool,
    result: Option<Result<CommitOutcome, CommitError>>,
}

type CommitJob = Arc<Mutex<CommitJobSlot>>;

// ---------------------------------------------------------------------------
// CommitView：面板内容
// ---------------------------------------------------------------------------

/// `CommitPanel` 的真实内容（issue #96）。
pub struct CommitView {
    session: Arc<CommitGraphSession>,
    repo_path: PathBuf,
    engine: GitCliWriteEngine,
    message: Entity<TextareaState>,
    _message_subscription: Subscription,
    draft: CommitDraft,
    status_revision_seen: u64,
    entries: Option<Arc<Vec<StatusEntry>>>,
    status_loading: bool,
    status_error: Option<String>,
    staged: Vec<StatusRow>,
    counts: StatusCounts,
    staged_shared: Arc<Mutex<StagedShared>>,
    staged_list: Entity<ListState<VirtualListDelegate<CommitStagedRows>>>,
    job: CommitJob,
    submitting: bool,
    last_outcome: Option<CommitOutcome>,
    failure_kind: Option<CommitFailureKind>,
    error_message: Option<String>,
    hook_output: Option<String>,
    notice: Option<SharedString>,
    status_text: SharedString,
}

impl CommitView {
    /// 构建提交面板视图（由 `CommitPanel::with_entry` 调用）。
    pub(crate) fn new(
        session: Arc<CommitGraphSession>,
        window: &mut Window,
        cx: &mut Context<CommitPanel>,
    ) -> Self {
        let repo_path = session.repo_path().to_path_buf();
        let draft = cx
            .try_global::<CommitDraftStore>()
            .and_then(|store| store.get(&repo_path))
            .unwrap_or_default();
        let message = cx.new(|cx| {
            TextareaState::new(window, cx)
                .default_value(draft.message.clone())
                .placeholder("提交主题\n\n正文（可选，空行分隔；Ctrl/Cmd+Enter 提交）")
        });
        let message_subscription = cx.subscribe_in(
            &message,
            window,
            |this, state, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = state.read(cx).value().to_string();
                    if let Some(view) = this.commit_view_mut() {
                        view.draft.message = value;
                        view.persist_draft(cx);
                        view.refresh_status_text();
                        cx.notify();
                    }
                }
            },
        );

        let staged_shared = Arc::new(Mutex::new(StagedShared::default()));
        let staged_list = virtual_list_state(
            CommitStagedRows {
                shared: Arc::clone(&staged_shared),
            },
            window,
            cx,
        );
        let engine = GitCliWriteEngine::new(repo_path.clone());
        let mut view = Self {
            session,
            repo_path,
            engine,
            message,
            _message_subscription: message_subscription,
            draft,
            status_revision_seen: u64::MAX,
            entries: None,
            status_loading: false,
            status_error: None,
            staged: Vec::new(),
            counts: StatusCounts::default(),
            staged_shared,
            staged_list,
            job: Arc::new(Mutex::new(CommitJobSlot::default())),
            submitting: false,
            last_outcome: None,
            failure_kind: None,
            error_message: None,
            hook_output: None,
            notice: None,
            status_text: SharedString::from("正在加载暂存区…"),
        };
        view.session.refresh_status();
        view.poll_status(cx);
        spawn_commit_pump(window, cx);
        view
    }

    pub fn session(&self) -> &Arc<CommitGraphSession> {
        &self.session
    }

    /// 面板绑定的仓库路径（提交目标；测试与多标签断言用）。
    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    /// 多行提交信息编辑框（GPUI 测试驱动用）。
    pub fn message_input(&self) -> &Entity<TextareaState> {
        &self.message
    }

    /// 当前草稿（消息 + amend / allow_empty / sign）。
    pub fn draft(&self) -> &CommitDraft {
        &self.draft
    }

    /// 编辑框当前文本。
    pub fn message_value(&self, cx: &App) -> String {
        self.message.read(cx).value().to_string()
    }

    /// 已暂存文件行（来自 status 快照的 staged 分组）。
    pub fn staged_rows(&self) -> &[StatusRow] {
        &self.staged
    }

    /// status 计数（staged / unstaged / untracked / unmerged）。
    pub fn counts(&self) -> StatusCounts {
        self.counts
    }

    /// 当前 status 原始条目（测试断言用）。
    pub fn entries(&self) -> Option<&Arc<Vec<StatusEntry>>> {
        self.entries.as_ref()
    }

    /// 是否正在提交。
    pub fn is_submitting(&self) -> bool {
        self.submitting
    }

    /// 当前状态文本（工具栏透出）。
    pub fn status_text(&self) -> &SharedString {
        &self.status_text
    }

    /// 最近一次成功提交的结果（`oid` + git 实际写入的 `final_message`）。
    pub fn last_outcome(&self) -> Option<&CommitOutcome> {
        self.last_outcome.as_ref()
    }

    /// 最近一次失败类别（成功 / 未尝试时为 None）。
    pub fn failure_kind(&self) -> Option<CommitFailureKind> {
        self.failure_kind
    }

    /// 最近一次失败说明（保留草稿提示 / 错误详情）。
    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    /// 钩子拒绝输出（`CommitError::Rejected` 时的 stdout+stderr 合并文本）。
    pub fn hook_output(&self) -> Option<&str> {
        self.hook_output.as_deref()
    }

    /// 通知文本（刷新 / 提交成功或草稿保留提示）。
    pub fn notice(&self) -> Option<&SharedString> {
        self.notice.as_ref()
    }

    /// 当前 disabled 原因（`None` = 可提交）。
    pub fn disabled_reason(&self, cx: &App) -> Option<&'static str> {
        let message = self.message.read(cx).value().to_string();
        submit_gate(
            &message,
            self.draft.amend,
            self.draft.allow_empty,
            self.staged.len(),
            self.submitting,
        )
        .err()
    }

    /// 提交按钮当前是否可用。
    pub fn can_submit(&self, cx: &App) -> bool {
        self.disabled_reason(cx).is_none()
    }

    fn persist_draft(&self, cx: &mut Context<CommitPanel>) {
        cx.default_global::<CommitDraftStore>()
            .set(&self.repo_path, self.draft.clone());
    }

    fn refresh_status_text(&mut self) {
        let counts = self.counts;
        let mut text = format!(
            "已暂存 {} · 未暂存 {} · 未跟踪 {} · 未合并 {}",
            counts.staged, counts.unstaged, counts.untracked, counts.unmerged
        );
        if self.status_loading {
            text.push_str(" · 刷新中…");
        }
        if let Some(error) = &self.status_error {
            text.push_str(" · 读取失败：");
            text.push_str(error);
        }
        if let Some(notice) = &self.notice {
            text.push_str(" · ");
            text.push_str(notice);
        }
        self.status_text = SharedString::from(text);
    }

    /// 消费会话 status 快照；有变化返回 true（泵与测试共用）。
    pub fn poll_status(&mut self, cx: &mut Context<CommitPanel>) -> bool {
        let snapshot = self.session.status_snapshot();
        if snapshot.revision == self.status_revision_seen {
            return false;
        }
        self.status_revision_seen = snapshot.revision;
        self.status_loading = snapshot.loading;
        self.status_error = snapshot.error;
        if let Some(entries) = &snapshot.entries
            && !self
                .entries
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(old, entries))
        {
            self.entries = Some(Arc::clone(entries));
            let data = StatusViewData::from_entries(entries);
            self.counts = data.counts();
            self.staged = data.staged;
            {
                let mut shared = self
                    .staged_shared
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                shared.rows = Arc::new(self.staged.clone());
            }
            self.staged_list.update(cx, |_, cx| cx.notify());
        }
        self.refresh_status_text();
        cx.notify();
        true
    }

    /// 手动刷新暂存列表（触发后台 status 重扫）。
    pub fn refresh_now(&mut self, cx: &mut Context<CommitPanel>) {
        let started = self.session.refresh_status();
        self.notice = Some(SharedString::from(if started {
            "正在刷新暂存列表…"
        } else {
            "暂存列表刷新已排队…"
        }));
        if !self.poll_status(cx) {
            self.refresh_status_text();
            cx.notify();
        }
    }

    /// 程序化设置编辑框文本（测试 / 恢复路径；同步草稿存储）。
    pub fn set_message(
        &mut self,
        message: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<CommitPanel>,
    ) {
        let message = message.into();
        self.draft.message = message.clone();
        self.message.update(cx, |state, cx| {
            state.set_value(SharedString::from(message), window, cx);
        });
        self.persist_draft(cx);
        self.refresh_status_text();
        cx.notify();
    }

    /// 设置 Amend 勾选（写回草稿存储）。
    pub fn set_amend(&mut self, amend: bool, cx: &mut Context<CommitPanel>) {
        self.draft.amend = amend;
        self.persist_draft(cx);
        self.refresh_status_text();
        cx.notify();
    }

    /// 设置 allow-empty 开关。
    pub fn set_allow_empty(&mut self, allow_empty: bool, cx: &mut Context<CommitPanel>) {
        self.draft.allow_empty = allow_empty;
        self.persist_draft(cx);
        self.refresh_status_text();
        cx.notify();
    }

    /// 设置单次签名覆盖（None / Some(true) / Some(false)）。
    pub fn set_sign(&mut self, sign: Option<bool>, cx: &mut Context<CommitPanel>) {
        self.draft.sign = sign;
        self.persist_draft(cx);
        self.refresh_status_text();
        cx.notify();
    }

    /// 发起提交（后台线程调用 [`GitCliWriteEngine::commit`]）。
    ///
    /// 返回 true 表示已启动提交线程；禁用状态返回 false。
    pub fn start_commit(&mut self, cx: &mut Context<CommitPanel>) -> bool {
        let message = self.message.read(cx).value().to_string();
        if submit_gate(
            &message,
            self.draft.amend,
            self.draft.allow_empty,
            self.staged.len(),
            self.submitting,
        )
        .is_err()
        {
            return false;
        }
        self.draft.message = message.clone();
        self.persist_draft(cx);
        self.submitting = true;
        self.last_outcome = None;
        self.failure_kind = None;
        self.error_message = None;
        self.hook_output = None;
        self.notice = Some(SharedString::from("正在提交…"));
        {
            let mut slot = self
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.in_flight = true;
            slot.result = None;
        }

        let request = self.draft.request_with_message(message);
        let engine = self.engine.clone();
        let job = Arc::clone(&self.job);
        let spawned = std::thread::Builder::new()
            .name("bosk-commit-submit".into())
            .spawn(move || {
                let result = engine.commit(request);
                let mut slot = job.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                slot.result = Some(result);
            });
        if let Err(error) = spawned {
            self.submitting = false;
            self.failure_kind = Some(CommitFailureKind::Failed);
            self.error_message = Some(format!("无法启动提交线程：{error}（草稿已保留）"));
            self.notice = Some(SharedString::from("提交未完成，草稿已保留"));
            let mut slot = self
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.in_flight = false;
            slot.result = None;
        }
        self.refresh_status_text();
        cx.notify();
        true
    }

    /// 取回后台提交结果并更新 UI；有结果返回 true。
    pub fn poll_job(&mut self, window: &mut Window, cx: &mut Context<CommitPanel>) -> bool {
        let (result, in_flight) = {
            let mut slot = self
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let result = slot.result.take();
            if result.is_some() {
                slot.in_flight = false;
            }
            (result, slot.in_flight)
        };
        self.submitting = in_flight;
        let Some(result) = result else {
            return false;
        };
        self.finish_commit(result, window, cx);
        true
    }

    fn finish_commit(
        &mut self,
        result: Result<CommitOutcome, CommitError>,
        window: &mut Window,
        cx: &mut Context<CommitPanel>,
    ) {
        self.submitting = false;
        match result {
            Ok(outcome) => {
                self.last_outcome = Some(outcome.clone());
                self.failure_kind = None;
                self.error_message = None;
                self.hook_output = None;
                self.draft.message.clear();
                // 成功后清空一次性选项（避免下一次误 amend / 空提交）。
                self.draft.amend = false;
                self.draft.allow_empty = false;
                self.message.update(cx, |state, cx| {
                    state.set_value(SharedString::default(), window, cx);
                });
                self.persist_draft(cx);
                self.notice = Some(SharedString::from(format!(
                    "已提交 {}",
                    short_oid(&outcome.oid)
                )));
                // 写后刷新：Status 面板 / Sidebar refs / Commit Graph 流式重载。
                self.session.refresh_status();
                self.session.refresh_refs();
                let _ = self.session.reload_commits();
                self.poll_status(cx);
            }
            Err(error) => {
                self.last_outcome = None;
                // 草稿原样保留：编辑框 + 草稿存储都不清空。
                let draft = error.draft().to_string();
                if self.draft.message != draft {
                    self.draft.message = draft.clone();
                    self.message.update(cx, |state, cx| {
                        state.set_value(SharedString::from(draft), window, cx);
                    });
                }
                self.persist_draft(cx);
                match &error {
                    CommitError::Rejected { hook_output, .. } => {
                        self.failure_kind = Some(CommitFailureKind::HookRejected);
                        self.hook_output = Some(hook_output.clone());
                        self.error_message = Some(
                            "git 钩子拒绝了提交（未使用 --no-verify；草稿已保留，可修改后重试）"
                                .to_string(),
                        );
                    }
                    CommitError::SigningFailed { kind, error, .. } => {
                        self.failure_kind = Some(CommitFailureKind::SigningFailed);
                        self.hook_output = None;
                        self.error_message = Some(format!(
                            "签名失败（{}）：{}（未降级为未签名提交；草稿已保留）",
                            kind.hint(),
                            describe_write_error(error)
                        ));
                    }
                    CommitError::Failed { error, .. } => {
                        self.failure_kind = Some(CommitFailureKind::Failed);
                        self.hook_output = None;
                        self.error_message = Some(format!(
                            "提交失败：{}（草稿已保留）",
                            describe_write_error(error)
                        ));
                    }
                }
                self.notice = Some(SharedString::from("提交未完成，草稿已保留"));
            }
        }
        self.refresh_status_text();
        cx.notify();
    }

    /// 渲染提交面板内容（工具栏 + 暂存列表 + 信息编辑框 + 操作 / 输出）。
    pub fn render(&mut self, cx: &mut Context<CommitPanel>) -> gpui_kit::Div {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let enabled = !self.submitting;
        let can_submit = self.can_submit(cx);
        let disabled_reason = self.disabled_reason(cx);
        let status_text = self.status_text.clone();
        let staged_count = self.staged.len();
        let counts = self.counts;
        let draft = self.draft.clone();
        let submitting = self.submitting;

        let toolbar = h_flex()
            .w_full()
            .flex_none()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .id(ElementId::Name(SharedString::from("commit-status")))
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(status_text),
            )
            .child(action_chip(
                "commit-refresh",
                "刷新",
                enabled,
                cx,
                |this, _window, cx| {
                    if let Some(view) = this.commit_view_mut() {
                        view.refresh_now(cx);
                    }
                },
            ));

        let mut left = v_flex()
            .w(px(260.0))
            .h_full()
            .flex_none()
            .min_h_0()
            .border_r_1()
            .border_color(border)
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(format!(
                        "已暂存 · Staged ({staged_count})"
                    ))),
            );
        if staged_count == 0 {
            let hint = if self.status_loading {
                "正在读取暂存区…".to_string()
            } else if counts.unstaged > 0 || counts.untracked > 0 || counts.unmerged > 0 {
                format!(
                    "暂存区为空：未暂存 {} · 未跟踪 {} · 未合并 {}。先暂存（git add）再提交。",
                    counts.unstaged, counts.untracked, counts.unmerged
                )
            } else {
                "暂存区为空（工作区干净，或改动尚未暂存）。".to_string()
            };
            left = left.child(
                div()
                    .id(ElementId::Name(SharedString::from("commit-staged-hint")))
                    .test_support()
                    .px_2()
                    .py_1()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .whitespace_normal()
                    .child(SharedString::from(hint)),
            );
        } else {
            left = left.child(
                div()
                    .id(ElementId::Name(SharedString::from("commit-staged-list")))
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(List::new(&self.staged_list)),
            );
        }

        let submit_label = if submitting {
            "提交中…"
        } else if draft.amend {
            "Amend 提交"
        } else {
            "提交"
        };
        let mut options = h_flex()
            .w_full()
            .flex_none()
            .gap_1()
            .items_center()
            .child(option_chip(
                "commit-amend",
                format!("Amend 上一提交{}", if draft.amend { " ✓" } else { "" }),
                draft.amend,
                enabled,
                cx,
                |this, cx| {
                    if let Some(view) = this.commit_view_mut() {
                        let checked = view.draft.amend;
                        view.set_amend(!checked, cx);
                    }
                },
            ))
            .child(option_chip(
                "commit-allow-empty",
                format!(
                    "允许空提交 allow-empty{}",
                    if draft.allow_empty { " ✓" } else { "" }
                ),
                draft.allow_empty,
                enabled,
                cx,
                |this, cx| {
                    if let Some(view) = this.commit_view_mut() {
                        let checked = view.draft.allow_empty;
                        view.set_allow_empty(!checked, cx);
                    }
                },
            ))
            .child(
                div()
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(muted)
                    .child("签名："),
            )
            .child(option_chip(
                "commit-sign-default",
                format!("默认{}", if draft.sign.is_none() { " ✓" } else { "" }),
                draft.sign.is_none(),
                enabled,
                cx,
                |this, cx| {
                    if let Some(view) = this.commit_view_mut() {
                        view.set_sign(None, cx);
                    }
                },
            ))
            .child(option_chip(
                "commit-sign-yes",
                format!("是 -S{}", if draft.sign == Some(true) { " ✓" } else { "" }),
                draft.sign == Some(true),
                enabled,
                cx,
                |this, cx| {
                    if let Some(view) = this.commit_view_mut() {
                        view.set_sign(Some(true), cx);
                    }
                },
            ))
            .child(option_chip(
                "commit-sign-no",
                format!(
                    "否 --no-gpg-sign{}",
                    if draft.sign == Some(false) {
                        " ✓"
                    } else {
                        ""
                    }
                ),
                draft.sign == Some(false),
                enabled,
                cx,
                |this, cx| {
                    if let Some(view) = this.commit_view_mut() {
                        view.set_sign(Some(false), cx);
                    }
                },
            ))
            .child(div().flex_1())
            .child(action_chip(
                "commit-submit",
                submit_label,
                can_submit,
                cx,
                |this, _window, cx| {
                    if let Some(view) = this.commit_view_mut() {
                        view.start_commit(cx);
                    }
                },
            ));

        if let Some(reason) = disabled_reason {
            options = options.child(
                div()
                    .id(ElementId::Name(SharedString::from("commit-submit-hint")))
                    .test_support()
                    .aria_label(reason)
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(muted)
                    .child(SharedString::from(reason)),
            );
        }

        let mut right = v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .p_2()
            .gap_1()
            .child(
                div()
                    .id(ElementId::Name(SharedString::from("commit-message")))
                    .test_support()
                    .w_full()
                    .flex_none()
                    .child(
                        Textarea::new(&self.message)
                            .w_full()
                            .h(px(68.0))
                            .bordered(true)
                            .disabled(submitting),
                    ),
            )
            .child(options);

        if let Some(kind) = self.failure_kind {
            let color = match kind {
                CommitFailureKind::HookRejected => 0xe5b445,
                CommitFailureKind::SigningFailed | CommitFailureKind::Failed => 0xef6e5e,
            };
            let message = self
                .error_message
                .clone()
                .unwrap_or_else(|| "提交失败".to_string());
            let mut error_box = v_flex()
                .id(ElementId::Name(SharedString::from("commit-error")))
                .test_support()
                .w_full()
                .flex_none()
                .gap_1()
                .p_1()
                .rounded_sm()
                .bg(rgb(0x2a1f1a))
                .border_1()
                .border_color(rgb(color))
                .aria_label(message.clone())
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(color))
                        .whitespace_normal()
                        .child(SharedString::from(message)),
                );
            if let Some(hook) = &self.hook_output {
                let text = if hook.trim().is_empty() {
                    "（钩子未输出任何内容）".to_string()
                } else {
                    hook.clone()
                };
                error_box = error_box.child(
                    div()
                        .id(ElementId::Name(SharedString::from("commit-hook-output")))
                        .test_support()
                        .w_full()
                        .max_h(px(96.0))
                        .overflow_y_scroll()
                        .p_1()
                        .rounded_sm()
                        .bg(rgb(0x161b22))
                        .text_size(px(10.0))
                        .text_color(foreground)
                        .whitespace_normal()
                        .aria_label(text.clone())
                        .child(SharedString::from(text)),
                );
            }
            right = right.child(error_box);
        }

        if let Some(outcome) = &self.last_outcome {
            let oid = outcome.oid.clone();
            let final_message = outcome.final_message.clone();
            right = right.child(
                v_flex()
                    .id(ElementId::Name(SharedString::from("commit-result")))
                    .test_support()
                    .w_full()
                    .flex_none()
                    .gap_1()
                    .p_1()
                    .rounded_sm()
                    .bg(rgb(0x16261d))
                    .border_1()
                    .border_color(rgb(0x2fbf71))
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from("commit-result-oid")))
                            .test_support()
                            .text_size(px(11.0))
                            .text_color(rgb(0x2fbf71))
                            .aria_label(format!("已提交 oid={oid}"))
                            .child(SharedString::from(format!("已提交 oid={oid}"))),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(muted)
                            .child("git 实际写入的最终提交信息（钩子改写后）："),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from("commit-result-message")))
                            .test_support()
                            .w_full()
                            .max_h(px(96.0))
                            .overflow_y_scroll()
                            .p_1()
                            .rounded_sm()
                            .bg(rgb(0x161b22))
                            .text_size(px(10.0))
                            .text_color(foreground)
                            .whitespace_normal()
                            .aria_label(final_message.clone())
                            .child(SharedString::from(final_message)),
                    ),
            );
        }

        v_flex()
            .size_full()
            .text_color(foreground)
            .child(toolbar)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(left)
                    .child(right),
            )
    }
}

fn option_chip(
    id: &'static str,
    label: impl Into<SharedString>,
    active: bool,
    enabled: bool,
    cx: &mut Context<CommitPanel>,
    on_click: impl Fn(&mut CommitPanel, &mut Context<CommitPanel>) + 'static,
) -> AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let background = cx.theme().background;
    let label: SharedString = label.into();
    let mut chip = div()
        .id(ElementId::Name(SharedString::from(id)))
        .test_support()
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(if active { rgb(0x4c8bf5).into() } else { border })
        .bg(if active {
            rgb(0x24304a).into()
        } else {
            background
        })
        .text_size(px(11.0))
        .text_color(if enabled {
            if active { rgb(0xdde6f0).into() } else { muted }
        } else {
            muted
        })
        .child(label);
    if enabled {
        chip = chip.hover(|el| el.bg(rgb(0x1f2937))).on_click(cx.listener(
            move |this, _event, _window, cx| {
                on_click(this, cx);
            },
        ));
    }
    chip.into_any_element()
}

fn action_chip(
    id: &'static str,
    label: impl Into<SharedString>,
    enabled: bool,
    cx: &mut Context<CommitPanel>,
    on_click: impl Fn(&mut CommitPanel, &mut Window, &mut Context<CommitPanel>) + 'static,
) -> AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let foreground = cx.theme().foreground;
    let label: SharedString = label.into();
    let mut chip = div()
        .id(ElementId::Name(SharedString::from(id)))
        .test_support()
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .text_size(px(11.0))
        .text_color(if enabled { foreground } else { muted })
        .child(label);
    if enabled {
        chip = chip.hover(|el| el.bg(rgb(0x1f2937))).on_click(cx.listener(
            move |this, _event, window, cx| {
                on_click(this, window, cx);
            },
        ));
    }
    chip.into_any_element()
}

fn describe_write_error(error: &WriteError) -> String {
    let mut text = if error.message.is_empty() {
        error.context.to_string()
    } else {
        error.message.clone()
    };
    if error.lock_conflict {
        text.push_str("（index.lock / HEAD.lock 锁冲突，可清理残留锁后重试）");
    }
    let stderr = error.stderr.trim();
    if !stderr.is_empty() && !text.contains(stderr) {
        text.push('：');
        text.push_str(stderr);
    }
    text
}

fn short_oid(oid: &str) -> &str {
    const LEN: usize = 8;
    if oid.len() > LEN { &oid[..LEN] } else { oid }
}

/// 提交面板泵：轮询会话 status 快照与后台提交任务槽（面板释放即退出）。
fn spawn_commit_pump(window: &mut Window, cx: &mut Context<CommitPanel>) {
    cx.spawn_in(window, async move |this, cx| {
        loop {
            let result = this.update_in(cx, |panel, window, cx| {
                let Some(view) = panel.commit_view_mut() else {
                    return false;
                };
                view.poll_status(cx);
                view.poll_job(window, cx);
                view.submitting
            });
            let submitting = match result {
                Ok(submitting) => submitting,
                Err(_) => return,
            };
            let interval = if submitting {
                COMMIT_POLL_BUSY
            } else {
                COMMIT_POLL_IDLE
            };
            cx.background_executor().timer(interval).await;
        }
    })
    .detach();
}
