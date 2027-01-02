//! GitHub PR 面板（issue #66 只读基础 + issue #67 PR 操作）。
//!
//! [`crate::panels::PullRequestPanel`] 的真实内容实现（Dock 中心区第二签，
//! 与 Commit Graph 并列；面板名 [`PR_PANEL`] 冻结）：
//!
//! - 顶部：仓库 / 账号 / 当前分支 + 状态过滤（Open / Draft / Merged / Closed）
//!   + 手动刷新 + 「在浏览器中打开」；
//! - 左列：PR 列表（虚拟 List；编号 / 标题 / 作者 / 评论数 / 更新时间 / 状态图标）；
//! - 右侧：PR 详情只读元数据（标题、描述、作者、reviewers、assignees、labels、
//!   milestone、base/head、mergeability）+ checks 汇总与条目（可点击跳网页）+
//!   PR diff（文件列表 + [`crate::diff_view::AppDiff`] Split/Unified/展开上下文，
//!   大 patch / 文件分页上限降级提示）；
//! - 自动刷新（限频 60s；rate limit 退避）+ 手动刷新。
//!
//! # 写操作（#67）
//! 详情操作条提供 Checkout PR / 在 worktree 打开 / 评论 / 审核 / 行内评论
//! （含 GitHub suggestion）/ 编辑元数据 / 合并 / 关闭 PR；顶部提供「新建 PR」。
//! **所有写操作都必须先打开对话框、由用户显式点击「确认」后才调用 API**；
//! 合并对话框展示策略与实际影响（merge commit / squash / rebase、删除分支），
//! 服务端返回的分支保护 / 必需 checks / 冲突 / 权限 / rate limit 分类展示，
//! 不绕过、不 force；写操作成功后 Hub 自动刷新 PR 状态与列表。
//!
//! 数据层见 [`crate::github_pr`]：所有网络 / git IO 在后台线程，面板泵轮询
//! [`PrHub::snapshot`] 的 revision，有变化才 `cx.notify()`。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use github::{
    BranchCleanupItem, CheckRun, CheckState, CheckStatus, CleanupSuggestion, CommentSide,
    CreatePullRequest, CreateReviewRequest, InlineCommentRequest, MergeMethod, MergePullRequest,
    PrFilter, PullRequest, PullRequestDetail, RerunMode, ReviewEvent, UpdatePullRequestMetadata,
    comment_with_suggestion, confirm_branch_delete_args, plan_check_rerun,
};
use gpui_kit::component::button::Button;
use gpui_kit::component::dock::{BasePanel, DockArea, Panel as DockPanel, PanelEvent};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::list::{List, ListState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, WeakEntity,
    Window, div, px, rgb,
};

use crate::diff_view::AppDiff;
use crate::github_pr::{
    PrDiffData, PrDisplayState, PrHub, PrPhase, PrSnapshot, check_state_color_u32,
    format_updated_at, is_fork_pr, pr_base_label, pr_display_state, pr_head_label,
};
use crate::pr_ops::{PrCheckoutOptions, default_pr_worktree_path};
use crate::preferences::{SettingsGlobal, open_preferences};
use crate::virtual_list::{RowProvider, VirtualListDelegate, virtual_list_state};
use crate::workbench::open_repo_in_workbench;

/// Dock 面板名（持久化契约，冻结）。
pub const PR_PANEL: &str = "PullRequestPanel";
/// PR 列表行高（逻辑像素；虚拟 List 固定行高）。
pub const PR_ROW_HEIGHT: f32 = 46.0;
/// PR diff 文件列表行高。
pub const PR_FILE_ROW_HEIGHT: f32 = 24.0;
/// 左侧 PR 列表宽度 / diff 文件列表宽度。
const PR_LIST_WIDTH: f32 = 320.0;
const PR_FILE_LIST_WIDTH: f32 = 240.0;
/// 分支清理行高（虚拟 List 固定行高）。
pub const CLEANUP_ROW_HEIGHT: f32 = 34.0;
/// 详情元数据区最大高度（超出滚动）。
const PR_META_MAX_HEIGHT: f32 = 238.0;
/// checks 条目最多直接渲染数（超过 100 行遵守虚拟化门禁：截断提示）。
const PR_MAX_CHECK_ROWS: usize = 100;
/// 面板泵轮询间隔：有请求在飞 30ms，空闲 250ms。
const PR_POLL_BUSY: Duration = Duration::from_millis(30);
const PR_POLL_IDLE: Duration = Duration::from_millis(250);

// ---------------------------------------------------------------------------
// PR 操作对话框状态（#67：所有写操作先弹表单 + 显式确认）
// ---------------------------------------------------------------------------

/// 对话框类别（测试断言用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrDialogKind {
    Checkout,
    Worktree,
    CreatePr,
    Comment,
    Review,
    InlineComment,
    EditMetadata,
    Merge,
    Close,
    RerunChecks,
    DeleteBranch,
}

/// PR 面板视图模式（#68：PR 列表 / 分支清理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrViewMode {
    PullRequests,
    BranchCleanup,
}

impl PrViewMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PullRequests => "prs",
            Self::BranchCleanup => "cleanup",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::PullRequests => "PR 列表",
            Self::BranchCleanup => "分支清理",
        }
    }
}

pub struct CheckoutDialog {
    pub number: u64,
    pub worktree: bool,
    pub worktree_path: Entity<InputState>,
}

pub struct CreatePrDialog {
    pub title: Entity<InputState>,
    pub body: Entity<TextareaState>,
    pub head: Entity<InputState>,
    pub base: Entity<InputState>,
    pub draft: bool,
}

pub struct CommentDialog {
    pub number: u64,
    pub body: Entity<TextareaState>,
}

pub struct ReviewDialog {
    pub number: u64,
    pub event: ReviewEvent,
    pub body: Entity<TextareaState>,
}

pub struct InlineCommentDialog {
    pub number: u64,
    pub path: Entity<InputState>,
    pub line: Entity<InputState>,
    pub side: CommentSide,
    pub body: Entity<TextareaState>,
    pub include_suggestion: bool,
    pub suggestion: Entity<TextareaState>,
}

pub struct EditMetadataDialog {
    pub number: u64,
    pub title: Entity<InputState>,
    pub body: Entity<TextareaState>,
    pub reviewers: Entity<InputState>,
    pub assignees: Entity<InputState>,
    pub milestone: Entity<InputState>,
    pub labels: Entity<InputState>,
    pub orig_title: String,
    pub orig_body: String,
    pub orig_reviewers: String,
    pub orig_assignees: String,
    pub orig_milestone: String,
    pub orig_labels: String,
}

pub struct MergeDialog {
    pub number: u64,
    pub method: MergeMethod,
    pub delete_branch: bool,
    pub commit_title: Entity<InputState>,
    pub commit_message: Entity<TextareaState>,
}

pub struct CloseDialog {
    pub number: u64,
    pub title: String,
}

pub struct RerunDialog {
    pub number: u64,
    pub mode: RerunMode,
}

pub struct DeleteBranchDialog {
    pub branch: String,
    pub args: Vec<String>,
    pub merged: bool,
    pub pr_label: String,
    pub reason: String,
}

/// 当前打开的 PR 操作对话框。
pub enum PrDialog {
    Checkout(CheckoutDialog),
    CreatePr(CreatePrDialog),
    Comment(CommentDialog),
    Review(ReviewDialog),
    InlineComment(InlineCommentDialog),
    EditMetadata(EditMetadataDialog),
    Merge(MergeDialog),
    Close(CloseDialog),
    Rerun(RerunDialog),
    DeleteBranch(DeleteBranchDialog),
}

impl PrDialog {
    pub fn kind(&self) -> PrDialogKind {
        match self {
            Self::Checkout(dialog) => {
                if dialog.worktree {
                    PrDialogKind::Worktree
                } else {
                    PrDialogKind::Checkout
                }
            }
            Self::CreatePr(_) => PrDialogKind::CreatePr,
            Self::Comment(_) => PrDialogKind::Comment,
            Self::Review(_) => PrDialogKind::Review,
            Self::InlineComment(_) => PrDialogKind::InlineComment,
            Self::EditMetadata(_) => PrDialogKind::EditMetadata,
            Self::Merge(_) => PrDialogKind::Merge,
            Self::Close(_) => PrDialogKind::Close,
            Self::Rerun(_) => PrDialogKind::RerunChecks,
            Self::DeleteBranch(_) => PrDialogKind::DeleteBranch,
        }
    }
}

fn single_line_editor(
    window: &mut Window,
    cx: &mut Context<PullRequestPanel>,
    initial: impl Into<String>,
) -> Entity<InputState> {
    let initial = initial.into();
    cx.new(|cx| InputState::new(window, cx).default_value(initial))
}

fn multi_line_editor(
    window: &mut Window,
    cx: &mut Context<PullRequestPanel>,
    initial: impl Into<String>,
) -> Entity<TextareaState> {
    let initial = initial.into();
    cx.new(|cx| TextareaState::new(window, cx).default_value(initial))
}

fn input_text(entity: &Entity<InputState>, cx: &App) -> String {
    entity.read(cx).value().to_string()
}

fn textarea_text(entity: &Entity<TextareaState>, cx: &App) -> String {
    entity.read(cx).value().to_string()
}

fn update_input(
    entity: &Entity<InputState>,
    value: String,
    window: &mut Window,
    cx: &mut Context<PullRequestPanel>,
) {
    entity.update(cx, |input, cx| {
        input.set_value(SharedString::from(value), window, cx);
    });
}

fn update_textarea(
    entity: &Entity<TextareaState>,
    value: String,
    window: &mut Window,
    cx: &mut Context<PullRequestPanel>,
) {
    entity.update(cx, |input, cx| {
        input.set_value(SharedString::from(value), window, cx);
    });
}

fn parse_csv_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

enum PreparedAction {
    Checkout(u64, PrCheckoutOptions),
    CreatePr(CreatePullRequest),
    Comment(u64, String),
    Review(u64, CreateReviewRequest),
    InlineComment(u64, InlineCommentRequest),
    UpdateMetadata(u64, UpdatePullRequestMetadata),
    Merge(u64, MergePullRequest, bool),
    Close(u64),
    Rerun(RerunMode),
    DeleteLocalBranch(String),
}

#[derive(Clone)]
enum PanelOp {
    OpenCreatePr,
    OpenCheckout,
    OpenWorktree,
    OpenComment,
    OpenReview,
    OpenInline,
    OpenEdit,
    OpenMerge,
    OpenClose,
    OpenRerunFailed,
    OpenRerunAll,
    RerunMode(RerunMode),
    OpenDeleteBranch,
    RefreshCleanup,
    SetViewMode(PrViewMode),
    Confirm,
    Cancel,
    ToggleWorktree,
    ToggleDraft,
    ToggleDeleteBranch,
    ToggleSuggestion,
    ReviewEvent(ReviewEvent),
    MergeMethod(MergeMethod),
    CommentSide(CommentSide),
    OpenWorktreeTab(std::path::PathBuf),
}

fn action_chip(
    id: &'static str,
    label: impl Into<SharedString>,
    enabled: bool,
    op: PanelOp,
    cx: &mut Context<PullRequestPanel>,
) -> AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let foreground = cx.theme().foreground;
    let mut chip = div()
        .id(ElementId::Name(SharedString::from(id)))
        .test_support()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .text_color(if enabled { foreground } else { muted })
        .text_size(px(11.0))
        .child(label.into());
    if enabled {
        chip = chip.hover(|el| el.bg(rgb(0x1f2937))).on_click(cx.listener(
            move |this, _event, window, cx| {
                this.handle_panel_op(op.clone(), window, cx);
            },
        ));
    }
    chip.into_any_element()
}

fn option_chip(
    id: &'static str,
    label: impl Into<SharedString>,
    active: bool,
    op: PanelOp,
    cx: &mut Context<PullRequestPanel>,
) -> AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let background = cx.theme().background;
    div()
        .id(ElementId::Name(SharedString::from(id)))
        .test_support()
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
        .text_color(if active { rgb(0xdde6f0).into() } else { muted })
        .text_size(px(11.0))
        .hover(|el| el.bg(rgb(0x1f2937)))
        .on_click(cx.listener(move |this, _event, window, cx| {
            this.handle_panel_op(op.clone(), window, cx);
        }))
        .child(label.into())
        .into_any_element()
}

fn dialog_heading(kind: PrDialogKind) -> &'static str {
    match kind {
        PrDialogKind::Checkout => "Checkout PR 到本地",
        PrDialogKind::Worktree => "在 worktree 中打开 PR",
        PrDialogKind::CreatePr => "创建 Pull Request",
        PrDialogKind::Comment => "发表 PR 评论",
        PrDialogKind::Review => "提交 PR 审核",
        PrDialogKind::InlineComment => "提交行内评论 / suggestion",
        PrDialogKind::EditMetadata => "编辑 PR 元数据",
        PrDialogKind::Merge => "合并 Pull Request",
        PrDialogKind::Close => "关闭 Pull Request",
        PrDialogKind::RerunChecks => "Rerun checks",
        PrDialogKind::DeleteBranch => "删除本地分支",
    }
}

fn confirm_label(kind: PrDialogKind) -> &'static str {
    match kind {
        PrDialogKind::Checkout => "确认 Checkout PR",
        PrDialogKind::Worktree => "确认在 worktree 打开",
        PrDialogKind::CreatePr => "确认创建 PR",
        PrDialogKind::Comment => "确认发表评论",
        PrDialogKind::Review => "确认提交审核",
        PrDialogKind::InlineComment => "确认提交行内评论",
        PrDialogKind::EditMetadata => "确认更新元数据",
        PrDialogKind::Merge => "确认合并 PR",
        PrDialogKind::Close => "确认关闭 PR",
        PrDialogKind::RerunChecks => "确认 Rerun checks",
        PrDialogKind::DeleteBranch => "确认删除本地分支",
    }
}

fn merge_method_impact(method: MergeMethod) -> &'static str {
    match method {
        MergeMethod::Merge => {
            "影响：在 base 分支创建一个 merge commit，保留该 PR 全部提交历史（历史为非线性）。"
        }
        MergeMethod::Squash => {
            "影响：把该 PR 的所有提交压缩成 base 上的 1 个新提交，PR 分支上的提交历史不进入 base。"
        }
        MergeMethod::Rebase => {
            "影响：把该 PR 的提交逐个重放到 base 之上，形成线性历史且无 merge commit；提交 SHA 会改变。"
        }
    }
}

// ---------------------------------------------------------------------------
// PR 列表行数据源（虚拟 List）
// ---------------------------------------------------------------------------

pub struct PrListRows {
    hub: Arc<PrHub>,
    panel: WeakEntity<PullRequestPanel>,
}

impl RowProvider for PrListRows {
    fn rows(&self, _cx: &App) -> usize {
        self.hub.snapshot().list.len()
    }

    fn selected_row(&self) -> Option<usize> {
        let snapshot = self.hub.snapshot();
        let selected = snapshot.selected?;
        snapshot.list.iter().position(|pr| pr.number == selected)
    }

    fn on_selected(&mut self, _row: Option<usize>) {}

    fn on_selected_ctx(
        &mut self,
        row: Option<usize>,
        _window: &mut Window,
        cx: &mut Context<ListState<VirtualListDelegate<Self>>>,
    ) {
        let Some(row) = row else {
            return;
        };
        let Some(pr) = self.hub.snapshot().list.get(row).cloned() else {
            return;
        };
        self.hub.select_pr(pr.number);
        self.panel
            .update(cx, |panel, cx| {
                panel.poll(cx);
                cx.notify();
            })
            .ok();
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let snapshot = self.hub.snapshot();
        let Some(pr) = snapshot.list.get(row) else {
            return div().h(px(PR_ROW_HEIGHT)).w_full().into_any_element();
        };
        let selected = snapshot.selected == Some(pr.number);
        let state = pr_display_state(pr);
        let color: gpui_kit::Hsla = rgb(state.color_u32()).into();
        let author = pr
            .user
            .as_ref()
            .map(|user| user.login.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let updated = format_updated_at(pr.updated_at.as_deref());
        let title = SharedString::from(format!("#{} {}", pr.number, pr.title));
        let meta = SharedString::from(format!("{author} · 评论 {} · {updated}", pr.comments));
        let icon = SharedString::from(state.icon());
        let state_label = SharedString::from(state.label());
        let row_id = SharedString::from(format!("pr-row-{}", pr.number));
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        h_flex()
            .id(ElementId::Name(row_id))
            .test_support()
            .h(px(PR_ROW_HEIGHT))
            .w_full()
            .items_center()
            .gap_2()
            .px_2()
            .when(selected, |el| el.bg(rgb(0x24304a)))
            .child(
                div()
                    .w(px(14.0))
                    .flex_none()
                    .text_size(px(12.0))
                    .text_color(color)
                    .child(icon),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .w_full()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(12.0))
                            .text_color(foreground)
                            .child(title),
                    )
                    .child(
                        div()
                            .w_full()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(10.0))
                            .text_color(muted)
                            .child(meta),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .px_1()
                    .rounded_sm()
                    .bg(color.opacity(0.18))
                    .text_color(color)
                    .text_size(px(10.0))
                    .child(state_label),
            )
            .into_any_element()
    }
}

// ---------------------------------------------------------------------------
// PR diff 文件列表行数据源（虚拟 List）
// ---------------------------------------------------------------------------

pub struct PrFileRows {
    hub: Arc<PrHub>,
    panel: WeakEntity<PullRequestPanel>,
    selected: Arc<Mutex<Option<usize>>>,
}

impl RowProvider for PrFileRows {
    fn rows(&self, _cx: &App) -> usize {
        self.hub
            .snapshot()
            .diff
            .as_ref()
            .map(|diff| diff.files.len())
            .unwrap_or(0)
    }

    fn selected_row(&self) -> Option<usize> {
        *self
            .selected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn on_selected(&mut self, row: Option<usize>) {
        *self
            .selected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = row;
    }

    fn on_selected_ctx(
        &mut self,
        row: Option<usize>,
        _window: &mut Window,
        cx: &mut Context<ListState<VirtualListDelegate<Self>>>,
    ) {
        *self
            .selected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = row;
        self.panel
            .update(cx, |panel, cx| {
                panel.on_pr_file_selected(row, cx);
            })
            .ok();
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let snapshot = self.hub.snapshot();
        let Some(diff) = snapshot.diff.as_ref() else {
            return div().h(px(PR_FILE_ROW_HEIGHT)).w_full().into_any_element();
        };
        let Some(file) = diff.files.get(row) else {
            return div().h(px(PR_FILE_ROW_HEIGHT)).w_full().into_any_element();
        };
        let selected = *self
            .selected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            == Some(row);
        let has_patch = file.patch.as_deref().is_some_and(|p| !p.trim().is_empty());
        let included = diff
            .parsed
            .as_ref()
            .is_some_and(|parsed| parsed.meta.iter().any(|meta| meta.path == file.filename));
        let status_letter = match file.status.to_ascii_lowercase().as_str() {
            "added" => "A",
            "removed" | "deleted" => "D",
            "renamed" => "R",
            "copied" => "C",
            "unchanged" => "=",
            _ => "M",
        };
        let status_color: gpui_kit::Hsla = match status_letter {
            "A" => rgb(0x2fbf71).into(),
            "D" => rgb(0xcf222e).into(),
            "R" | "C" => rgb(0xe5b445).into(),
            _ => rgb(0x4c8bf5).into(),
        };
        let name = SharedString::from(file.filename.clone());
        let counts = SharedString::from(format!("+{} -{}", file.additions, file.deletions));
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let row_id = SharedString::from(format!("pr-file-row-{row}"));
        let mut row_el = h_flex()
            .id(ElementId::Name(row_id))
            .test_support()
            .h(px(PR_FILE_ROW_HEIGHT))
            .w_full()
            .items_center()
            .gap_1()
            .px_2()
            .text_size(px(11.0))
            .when(selected, |el| el.bg(rgb(0x24304a)))
            .child(
                div()
                    .w(px(12.0))
                    .flex_none()
                    .text_color(status_color)
                    .child(SharedString::from(status_letter)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(if has_patch && included {
                        foreground
                    } else {
                        muted
                    })
                    .child(name),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(muted)
                    .child(counts),
            );
        if !included {
            row_el = row_el.child(
                div()
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(muted)
                    .child("无patch"),
            );
        }
        row_el.into_any_element()
    }
}

// ---------------------------------------------------------------------------
// 分支清理视图行数据源（虚拟 List；#68）
// ---------------------------------------------------------------------------

pub struct BranchCleanupRows {
    hub: Arc<PrHub>,
    panel: WeakEntity<PullRequestPanel>,
}

impl RowProvider for BranchCleanupRows {
    fn rows(&self, _cx: &App) -> usize {
        self.hub
            .snapshot()
            .cleanup
            .as_ref()
            .map(|items| items.len())
            .unwrap_or(0)
    }

    fn selected_row(&self) -> Option<usize> {
        let snapshot = self.hub.snapshot();
        let selected = snapshot.cleanup_selected.as_deref()?;
        snapshot
            .cleanup
            .as_ref()?
            .iter()
            .position(|item| item.branch == selected)
    }

    fn on_selected(&mut self, _row: Option<usize>) {}

    fn on_selected_ctx(
        &mut self,
        row: Option<usize>,
        _window: &mut Window,
        cx: &mut Context<ListState<VirtualListDelegate<Self>>>,
    ) {
        if let Some(row) = row {
            let branch = self
                .hub
                .snapshot()
                .cleanup
                .as_ref()
                .and_then(|items| items.get(row))
                .map(|item| item.branch.clone());
            if let Some(branch) = branch {
                self.hub.select_cleanup_branch(Some(&branch));
            }
        } else {
            self.hub.select_cleanup_branch(None);
        }
        self.panel
            .update(cx, |panel, cx| {
                panel.poll(cx);
                cx.notify();
            })
            .ok();
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let snapshot = self.hub.snapshot();
        let Some(item) = snapshot.cleanup.as_ref().and_then(|items| items.get(row)) else {
            return div().h(px(CLEANUP_ROW_HEIGHT)).w_full().into_any_element();
        };
        let selected = snapshot.cleanup_selected.as_deref() == Some(item.branch.as_str());
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let suggestion_color: gpui_kit::Hsla = match item.suggestion {
            CleanupSuggestion::DeleteMergedPr | CleanupSuggestion::DeleteLocalMerged => {
                rgb(0x2fbf71).into()
            }
            CleanupSuggestion::Current | CleanupSuggestion::Protected => rgb(0x8b949e).into(),
            CleanupSuggestion::Keep => rgb(0xe5b445).into(),
        };
        let merged_tag = if item.merged {
            "已合并"
        } else {
            "未合并"
        };
        let merged_color: gpui_kit::Hsla = if item.merged {
            rgb(0x2fbf71).into()
        } else {
            rgb(0x8b949e).into()
        };
        let current_marker = if item.is_current { " ●" } else { "" };
        let name = SharedString::from(format!("{}{}", item.branch, current_marker));
        let pr_label = SharedString::from(item.pr_label());
        let suggestion = SharedString::from(item.suggestion.label());
        let reason = SharedString::from(item.reason.clone());
        let row_id = SharedString::from(format!("pr-cleanup-row-{row}"));
        let hub = Arc::clone(&self.hub);
        let panel = self.panel.clone();
        let branch_for_click = item.branch.clone();
        h_flex()
            .id(ElementId::Name(row_id))
            .test_support()
            .h(px(CLEANUP_ROW_HEIGHT))
            .w_full()
            .items_center()
            .gap_2()
            .px_2()
            .text_size(px(11.0))
            .hover(|el| el.bg(rgb(0x1f2937)))
            .when(selected, |el| el.bg(rgb(0x24304a)))
            .on_click(move |_event, _window, cx: &mut App| {
                hub.select_cleanup_branch(Some(&branch_for_click));
                let _ = panel.update(cx, |panel, cx| {
                    panel.poll(cx);
                    cx.notify();
                });
            })
            .child(
                div()
                    .w(px(170.0))
                    .flex_none()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(foreground)
                    .child(name),
            )
            .child(
                div()
                    .w(px(52.0))
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(merged_color)
                    .child(merged_tag),
            )
            .child(
                div()
                    .w(px(90.0))
                    .flex_none()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(muted)
                    .child(pr_label),
            )
            .child(
                div()
                    .w(px(170.0))
                    .flex_none()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(suggestion_color)
                    .child(suggestion),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(muted)
                    .child(reason),
            )
            .into_any_element()
    }
}

// ---------------------------------------------------------------------------
// PullRequestPanel
// ---------------------------------------------------------------------------

/// GitHub PR 只读面板（Dock 中心区标签页）。
pub struct PullRequestPanel {
    focus: FocusHandle,
    hub: Option<Arc<PrHub>>,
    placeholder: SharedString,
    /// 所属 DockArea（侧栏 / 提交图徽标点击时切换 PR 标签页用）。
    area: Option<WeakEntity<DockArea>>,
    weak: WeakEntity<Self>,
    snapshot: Option<PrSnapshot>,
    seen_revision: u64,
    selected: Option<u64>,
    selected_file: Option<usize>,
    file_selected: Arc<Mutex<Option<usize>>>,
    view_mode: PrViewMode,
    /// 已装载到 AppDiff 的 diff Arc 指针（避免重复 set_parsed）。
    applied_diff_ptr: Option<usize>,
    app_diff: Option<AppDiff>,
    pr_list: Option<Entity<ListState<VirtualListDelegate<PrListRows>>>>,
    file_list: Option<Entity<ListState<VirtualListDelegate<PrFileRows>>>>,
    cleanup_list: Option<Entity<ListState<VirtualListDelegate<BranchCleanupRows>>>>,
    status: SharedString,
    notice: Option<SharedString>,
    dialog: Option<PrDialog>,
    dialog_error: Option<SharedString>,
    _diff_observe: Option<Subscription>,
}

impl PullRequestPanel {
    /// 占位构建（无仓库会话上下文）。
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            hub: None,
            placeholder: SharedString::from("GitHub PR：未连接仓库会话（#66）"),
            area: None,
            weak: cx.weak_entity(),
            snapshot: None,
            seen_revision: 0,
            selected: None,
            selected_file: None,
            file_selected: Arc::new(Mutex::new(None)),
            view_mode: PrViewMode::PullRequests,
            applied_diff_ptr: None,
            app_diff: None,
            pr_list: None,
            file_list: None,
            cleanup_list: None,
            status: SharedString::from("未连接仓库会话"),
            notice: None,
            dialog: None,
            dialog_error: None,
            _diff_observe: None,
        }
    }

    /// 以 PR Hub 构建面板（测试注入 / 正式装配）。
    pub fn with_hub(
        window: &mut Window,
        cx: &mut Context<Self>,
        hub: Arc<PrHub>,
        area: Option<WeakEntity<DockArea>>,
    ) -> Self {
        let focus = cx.focus_handle();
        let weak = cx.weak_entity();
        let file_selected: Arc<Mutex<Option<usize>>> = Arc::new(Mutex::new(None));
        let pr_list = Some(virtual_list_state(
            PrListRows {
                hub: Arc::clone(&hub),
                panel: weak.clone(),
            },
            window,
            cx,
        ));
        let file_list = Some(virtual_list_state(
            PrFileRows {
                hub: Arc::clone(&hub),
                panel: weak.clone(),
                selected: Arc::clone(&file_selected),
            },
            window,
            cx,
        ));
        let cleanup_list = Some(virtual_list_state(
            BranchCleanupRows {
                hub: Arc::clone(&hub),
                panel: weak.clone(),
            },
            window,
            cx,
        ));
        let app_diff = Some(AppDiff::new(window, cx));
        let diff_observe = app_diff.as_ref().map(|app_diff| {
            let entity = app_diff.entity().clone();
            cx.observe_in(&entity, window, |_this, _entity, window, cx| {
                window.refresh();
                cx.notify();
            })
        });
        let mut panel = Self {
            focus,
            hub: Some(hub),
            placeholder: SharedString::from(""),
            area,
            weak,
            snapshot: None,
            seen_revision: 0,
            selected: None,
            selected_file: None,
            file_selected,
            view_mode: PrViewMode::PullRequests,
            applied_diff_ptr: None,
            app_diff,
            pr_list,
            file_list,
            cleanup_list,
            status: SharedString::from("正在加载 GitHub PR…"),
            notice: None,
            dialog: None,
            dialog_error: None,
            _diff_observe: diff_observe,
        };
        panel.poll(cx);
        spawn_pr_pump(window, cx);
        panel
    }

    /// 以显式会话构建（测试注入：会话需先 `attach_pr_hub`）。
    pub fn with_session(
        window: &mut Window,
        cx: &mut Context<Self>,
        session: Arc<crate::commit_graph::CommitGraphSession>,
    ) -> Self {
        match session.pr_hub() {
            Some(hub) => Self::with_hub(window, cx, hub, None),
            None => {
                let mut panel = Self::new(cx);
                panel.placeholder = SharedString::from("GitHub PR：该标签未连接 PR Hub（#66）");
                panel
            }
        }
    }

    /// 面板构建正式入口（按 DockArea EntityId 取该标签会话的 PR Hub）。
    pub fn for_area(
        window: &mut Window,
        cx: &mut Context<Self>,
        area_id: Option<gpui_kit::EntityId>,
        area: Option<WeakEntity<DockArea>>,
    ) -> Self {
        let entry = area_id
            .and_then(|id| crate::commit_graph::SessionRegistry::lookup(cx, id))
            .unwrap_or_default();
        match entry.session.as_ref().and_then(|session| session.pr_hub()) {
            Some(hub) => Self::with_hub(window, cx, hub, area),
            None => {
                let mut panel = Self::new(cx);
                panel.area = area;
                panel.placeholder = SharedString::from(
                    entry
                        .error
                        .unwrap_or_else(|| "GitHub PR：未连接仓库会话（#66）".to_string()),
                );
                panel
            }
        }
    }

    pub fn hub(&self) -> Option<&Arc<PrHub>> {
        self.hub.as_ref()
    }

    pub fn snapshot(&self) -> Option<&PrSnapshot> {
        self.snapshot.as_ref()
    }

    pub fn status(&self) -> &SharedString {
        &self.status
    }

    pub fn notice(&self) -> Option<&SharedString> {
        self.notice.as_ref()
    }

    pub fn selected(&self) -> Option<u64> {
        self.selected
    }

    pub fn selected_file(&self) -> Option<usize> {
        self.selected_file
    }

    pub fn app_diff(&self) -> Option<&AppDiff> {
        self.app_diff.as_ref()
    }

    /// 手动刷新（从 SettingsGlobal 重新读取账号元数据后触发；未 ready 时
    /// 重新检测 remote / keychain token）。
    pub fn refresh_from_settings(&mut self, cx: &mut Context<Self>) {
        let Some(hub) = self.hub.clone() else {
            return;
        };
        if cx.has_global::<SettingsGlobal>() {
            let resolved = cx.global::<SettingsGlobal>().store.resolve();
            hub.update_account(
                resolved.accounts.github_host,
                resolved.accounts.github_login,
            );
        }
        hub.refresh_all();
        self.notice = Some(SharedString::from("刷新 GitHub PR 数据…"));
        self.poll(cx);
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // PR 操作对话框（#67：写操作 / checkout 必须显式点击 + 确认）
    // -----------------------------------------------------------------------

    pub fn dialog_kind(&self) -> Option<PrDialogKind> {
        self.dialog.as_ref().map(PrDialog::kind)
    }

    pub fn dialog_error(&self) -> Option<&str> {
        self.dialog_error.as_deref()
    }

    pub fn last_action(&self) -> Option<Arc<crate::github_pr::PrActionReport>> {
        self.snapshot.as_ref()?.action_result.clone()
    }

    pub fn checkout_outcome(&self) -> Option<Arc<crate::pr_ops::PrCheckoutOutcome>> {
        self.snapshot.as_ref()?.checkout_result.clone()
    }

    fn selected_pr_number(&self) -> Option<u64> {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.selected)
            .or(self.selected)
    }

    pub fn cancel_dialog(&mut self, cx: &mut Context<Self>) {
        self.dialog = None;
        self.dialog_error = None;
        cx.notify();
    }

    /// 打开 Checkout / worktree 确认对话框。
    pub fn open_checkout_dialog(
        &mut self,
        worktree: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(number) = self.selected_pr_number() else {
            self.notice = Some(SharedString::from("请先选择一个 PR"));
            cx.notify();
            return;
        };
        let default_path = self
            .hub
            .as_ref()
            .map(|hub| default_pr_worktree_path(hub.repo_path(), number))
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let worktree_path = single_line_editor(window, cx, default_path);
        self.dialog = Some(PrDialog::Checkout(CheckoutDialog {
            number,
            worktree,
            worktree_path,
        }));
        self.dialog_error = None;
        cx.notify();
    }

    /// 打开创建 PR 对话框（默认 head = 当前本地分支，base = 已选 PR base 或 main）。
    pub fn open_create_pr_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let head = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.current_branch.clone())
            .unwrap_or_default();
        let base = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.detail.as_ref())
            .and_then(|detail| detail.pull.base.as_ref())
            .map(|base| base.ref_name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "main".to_string());
        let title = single_line_editor(window, cx, "");
        let body = multi_line_editor(window, cx, "");
        let head = single_line_editor(window, cx, head);
        let base = single_line_editor(window, cx, base);
        self.dialog = Some(PrDialog::CreatePr(CreatePrDialog {
            title,
            body,
            head,
            base,
            draft: false,
        }));
        self.dialog_error = None;
        cx.notify();
    }

    pub fn open_comment_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(number) = self.selected_pr_number() else {
            self.notice = Some(SharedString::from("请先选择一个 PR"));
            cx.notify();
            return;
        };
        let body = multi_line_editor(window, cx, "");
        self.dialog = Some(PrDialog::Comment(CommentDialog { number, body }));
        self.dialog_error = None;
        cx.notify();
    }

    pub fn open_review_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(number) = self.selected_pr_number() else {
            self.notice = Some(SharedString::from("请先选择一个 PR"));
            cx.notify();
            return;
        };
        let body = multi_line_editor(window, cx, "");
        self.dialog = Some(PrDialog::Review(ReviewDialog {
            number,
            event: ReviewEvent::Comment,
            body,
        }));
        self.dialog_error = None;
        cx.notify();
    }

    pub fn open_inline_comment_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(number) = self.selected_pr_number() else {
            self.notice = Some(SharedString::from("请先选择一个 PR"));
            cx.notify();
            return;
        };
        let path = single_line_editor(window, cx, "");
        let line = single_line_editor(window, cx, "1");
        let body = multi_line_editor(window, cx, "");
        let suggestion = multi_line_editor(window, cx, "");
        self.dialog = Some(PrDialog::InlineComment(InlineCommentDialog {
            number,
            path,
            line,
            side: CommentSide::Right,
            body,
            include_suggestion: false,
            suggestion,
        }));
        self.dialog_error = None;
        cx.notify();
    }

    pub fn open_edit_metadata_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.detail.clone())
        else {
            self.notice = Some(SharedString::from("请先选择 PR 并等待详情加载完成"));
            cx.notify();
            return;
        };
        let pr = &detail.pull;
        let orig_title = pr.title.clone();
        let orig_body = pr.body.clone().unwrap_or_default();
        let orig_reviewers = detail
            .requested_reviewers
            .iter()
            .map(|user| user.login.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let orig_assignees = detail
            .assignees
            .iter()
            .map(|user| user.login.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let orig_milestone = detail
            .milestone
            .as_ref()
            .and_then(|milestone| milestone.number)
            .map(|number| number.to_string())
            .unwrap_or_default();
        let orig_labels = pr
            .labels
            .iter()
            .map(|label| label.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let title = single_line_editor(window, cx, orig_title.clone());
        let body = multi_line_editor(window, cx, orig_body.clone());
        let reviewers = single_line_editor(window, cx, orig_reviewers.clone());
        let assignees = single_line_editor(window, cx, orig_assignees.clone());
        let milestone = single_line_editor(window, cx, orig_milestone.clone());
        let labels = single_line_editor(window, cx, orig_labels.clone());
        self.dialog = Some(PrDialog::EditMetadata(EditMetadataDialog {
            number: pr.number,
            title,
            body,
            reviewers,
            assignees,
            milestone,
            labels,
            orig_title,
            orig_body,
            orig_reviewers,
            orig_assignees,
            orig_milestone,
            orig_labels,
        }));
        self.dialog_error = None;
        cx.notify();
    }

    pub fn open_merge_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(number) = self.selected_pr_number() else {
            self.notice = Some(SharedString::from("请先选择一个 PR"));
            cx.notify();
            return;
        };
        let commit_title = single_line_editor(window, cx, "");
        let commit_message = multi_line_editor(window, cx, "");
        self.dialog = Some(PrDialog::Merge(MergeDialog {
            number,
            method: MergeMethod::Merge,
            delete_branch: false,
            commit_title,
            commit_message,
        }));
        self.dialog_error = None;
        cx.notify();
    }

    pub fn open_close_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(number) = self.selected_pr_number() else {
            self.notice = Some(SharedString::from("请先选择一个 PR"));
            cx.notify();
            return;
        };
        let title = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.detail.as_ref())
            .map(|detail| detail.pull.title.clone())
            .unwrap_or_default();
        self.dialog = Some(PrDialog::Close(CloseDialog { number, title }));
        self.dialog_error = None;
        cx.notify();
    }

    /// 打开 checks rerun 确认对话框（#68；必须先显式确认才发请求）。
    pub fn open_rerun_dialog(&mut self, mode: RerunMode, cx: &mut Context<Self>) {
        let Some(number) = self.selected_pr_number() else {
            self.notice = Some(SharedString::from("请先选择一个 PR"));
            cx.notify();
            return;
        };
        let Some(checks) = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.checks.clone())
        else {
            self.notice = Some(SharedString::from("尚未加载 checks 数据，无法 rerun"));
            cx.notify();
            return;
        };
        let plan = plan_check_rerun(&checks, mode);
        if plan.is_empty() {
            self.notice = Some(SharedString::from(format!(
                "{}：没有可 rerun 的 checks",
                mode.label()
            )));
            cx.notify();
            return;
        }
        self.dialog = Some(PrDialog::Rerun(RerunDialog { number, mode }));
        self.dialog_error = None;
        cx.notify();
    }

    pub fn set_rerun_mode(&mut self, mode: RerunMode, cx: &mut Context<Self>) {
        if let Some(PrDialog::Rerun(dialog)) = self.dialog.as_mut() {
            dialog.mode = mode;
            cx.notify();
        }
    }

    /// 打开删除本地分支确认对话框（#68；只能对已加载的分支清理项操作）。
    pub fn open_delete_branch_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.selected_cleanup_item().cloned())
        else {
            self.notice = Some(SharedString::from("请先在分支清理列表中选择一个分支"));
            cx.notify();
            return;
        };
        let args = match confirm_branch_delete_args(&item, &[]) {
            Ok(args) => args,
            Err(message) => {
                self.notice = Some(SharedString::from(message));
                cx.notify();
                return;
            }
        };
        self.dialog = Some(PrDialog::DeleteBranch(DeleteBranchDialog {
            branch: item.branch.clone(),
            args,
            merged: item.merged,
            pr_label: item.pr_label(),
            reason: item.reason.clone(),
        }));
        self.dialog_error = None;
        cx.notify();
    }

    /// 切换视图模式（PR 列表 / 分支清理）；首次进入分支清理时懒加载。
    pub fn set_view_mode(&mut self, mode: PrViewMode, cx: &mut Context<Self>) {
        if self.view_mode == mode {
            return;
        }
        self.view_mode = mode;
        if mode == PrViewMode::BranchCleanup
            && let Some(hub) = &self.hub
        {
            hub.ensure_branch_cleanup_loaded();
            self.poll(cx);
        }
        cx.notify();
    }

    /// 分支清理视图当前选中的分支项。
    pub fn selected_cleanup_item(&self) -> Option<BranchCleanupItem> {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.selected_cleanup_item().cloned())
    }

    /// 分支清理列表（测试断言用）。
    pub fn cleanup_items(&self) -> Option<&Arc<Vec<BranchCleanupItem>>> {
        self.snapshot.as_ref()?.cleanup.as_ref()
    }

    /// 当前视图模式（测试断言用）。
    pub fn view_mode(&self) -> PrViewMode {
        self.view_mode
    }

    pub fn toggle_checkout_worktree(&mut self, cx: &mut Context<Self>) {
        if let Some(PrDialog::Checkout(dialog)) = self.dialog.as_mut() {
            dialog.worktree = !dialog.worktree;
            cx.notify();
        }
    }

    pub fn toggle_create_draft(&mut self, cx: &mut Context<Self>) {
        if let Some(PrDialog::CreatePr(dialog)) = self.dialog.as_mut() {
            dialog.draft = !dialog.draft;
            cx.notify();
        }
    }

    pub fn toggle_delete_branch(&mut self, cx: &mut Context<Self>) {
        if let Some(PrDialog::Merge(dialog)) = self.dialog.as_mut() {
            dialog.delete_branch = !dialog.delete_branch;
            cx.notify();
        }
    }

    pub fn toggle_include_suggestion(&mut self, cx: &mut Context<Self>) {
        if let Some(PrDialog::InlineComment(dialog)) = self.dialog.as_mut() {
            dialog.include_suggestion = !dialog.include_suggestion;
            cx.notify();
        }
    }

    pub fn set_review_event(&mut self, event: ReviewEvent, cx: &mut Context<Self>) {
        if let Some(PrDialog::Review(dialog)) = self.dialog.as_mut() {
            dialog.event = event;
            cx.notify();
        }
    }

    pub fn set_merge_method(&mut self, method: MergeMethod, cx: &mut Context<Self>) {
        if let Some(PrDialog::Merge(dialog)) = self.dialog.as_mut() {
            dialog.method = method;
            cx.notify();
        }
    }

    pub fn set_inline_side(&mut self, side: CommentSide, cx: &mut Context<Self>) {
        if let Some(PrDialog::InlineComment(dialog)) = self.dialog.as_mut() {
            dialog.side = side;
            cx.notify();
        }
    }

    /// 测试 / 键盘辅助：设置当前对话框文本字段。
    /// 字段名：`title` / `body` / `head` / `base` / `path` / `line` /
    /// `suggestion` / `reviewers` / `assignees` / `milestone` / `labels` /
    /// `commit_title` / `commit_message`。
    pub fn set_dialog_text(
        &mut self,
        field: &str,
        value: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        enum Target {
            Single(Entity<InputState>),
            Multi(Entity<TextareaState>),
        }
        let value = value.into();
        let target = match self.dialog.as_ref() {
            Some(PrDialog::Checkout(dialog)) if field == "path" => {
                Some(Target::Single(dialog.worktree_path.clone()))
            }
            Some(PrDialog::CreatePr(dialog)) => match field {
                "title" => Some(Target::Single(dialog.title.clone())),
                "head" => Some(Target::Single(dialog.head.clone())),
                "base" => Some(Target::Single(dialog.base.clone())),
                "body" => Some(Target::Multi(dialog.body.clone())),
                _ => None,
            },
            Some(PrDialog::Comment(dialog)) if field == "body" => {
                Some(Target::Multi(dialog.body.clone()))
            }
            Some(PrDialog::Review(dialog)) if field == "body" => {
                Some(Target::Multi(dialog.body.clone()))
            }
            Some(PrDialog::InlineComment(dialog)) => match field {
                "path" => Some(Target::Single(dialog.path.clone())),
                "line" => Some(Target::Single(dialog.line.clone())),
                "body" => Some(Target::Multi(dialog.body.clone())),
                "suggestion" => Some(Target::Multi(dialog.suggestion.clone())),
                _ => None,
            },
            Some(PrDialog::EditMetadata(dialog)) => match field {
                "title" => Some(Target::Single(dialog.title.clone())),
                "body" => Some(Target::Multi(dialog.body.clone())),
                "reviewers" => Some(Target::Single(dialog.reviewers.clone())),
                "assignees" => Some(Target::Single(dialog.assignees.clone())),
                "milestone" => Some(Target::Single(dialog.milestone.clone())),
                "labels" => Some(Target::Single(dialog.labels.clone())),
                _ => None,
            },
            Some(PrDialog::Merge(dialog)) => match field {
                "commit_title" => Some(Target::Single(dialog.commit_title.clone())),
                "commit_message" => Some(Target::Multi(dialog.commit_message.clone())),
                _ => None,
            },
            _ => None,
        };
        match target {
            Some(Target::Single(entity)) => {
                update_input(&entity, value, window, cx);
                cx.notify();
                true
            }
            Some(Target::Multi(entity)) => {
                update_textarea(&entity, value, window, cx);
                cx.notify();
                true
            }
            None => false,
        }
    }

    fn detail_head_sha(&self) -> Option<String> {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.detail.as_ref())
            .and_then(|detail| detail.pull.head.as_ref())
            .map(|head| head.sha.clone())
            .filter(|sha| !sha.is_empty())
    }

    /// 显式确认当前对话框：校验输入并触发对应写操作 / checkout。
    pub fn confirm_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(hub) = self.hub.clone() else {
            self.dialog_error = Some(SharedString::from("未连接 PR Hub"));
            cx.notify();
            return;
        };
        let head_sha = self.detail_head_sha();
        let prepared: Result<PreparedAction, String> = match self.dialog.as_ref() {
            None => return,
            Some(PrDialog::Checkout(dialog)) => {
                if dialog.worktree {
                    let raw = input_text(&dialog.worktree_path, cx);
                    let trimmed = raw.trim();
                    let path = if trimmed.is_empty() {
                        default_pr_worktree_path(hub.repo_path(), dialog.number)
                    } else {
                        PathBuf::from(trimmed)
                    };
                    Ok(PreparedAction::Checkout(
                        dialog.number,
                        PrCheckoutOptions::worktree(path),
                    ))
                } else {
                    Ok(PreparedAction::Checkout(
                        dialog.number,
                        PrCheckoutOptions::branch(),
                    ))
                }
            }
            Some(PrDialog::CreatePr(dialog)) => {
                let title = input_text(&dialog.title, cx).trim().to_string();
                let head = input_text(&dialog.head, cx).trim().to_string();
                let base = input_text(&dialog.base, cx).trim().to_string();
                let body = textarea_text(&dialog.body, cx);
                if title.is_empty() {
                    Err("PR 标题不能为空".to_string())
                } else if head.is_empty() {
                    Err("head 分支不能为空".to_string())
                } else if base.is_empty() {
                    Err("base 分支不能为空".to_string())
                } else {
                    let mut request = CreatePullRequest::new(title, head, base).draft(dialog.draft);
                    if !body.trim().is_empty() {
                        request = request.body(body);
                    }
                    Ok(PreparedAction::CreatePr(request))
                }
            }
            Some(PrDialog::Comment(dialog)) => {
                let body = textarea_text(&dialog.body, cx).trim().to_string();
                if body.is_empty() {
                    Err("评论内容不能为空".to_string())
                } else {
                    Ok(PreparedAction::Comment(dialog.number, body))
                }
            }
            Some(PrDialog::Review(dialog)) => {
                let body = textarea_text(&dialog.body, cx).trim().to_string();
                if dialog.event == ReviewEvent::RequestChanges && body.is_empty() {
                    Err("Request changes 需要填写说明".to_string())
                } else {
                    let mut request = CreateReviewRequest::new(dialog.event);
                    if !body.is_empty() {
                        request = request.body(body);
                    }
                    Ok(PreparedAction::Review(dialog.number, request))
                }
            }
            Some(PrDialog::InlineComment(dialog)) => {
                let path = input_text(&dialog.path, cx).trim().to_string();
                let line_raw = input_text(&dialog.line, cx).trim().to_string();
                let comment = textarea_text(&dialog.body, cx).trim().to_string();
                let suggestion = textarea_text(&dialog.suggestion, cx);
                let line = line_raw.parse::<u64>().ok().filter(|line| *line > 0);
                if path.is_empty() {
                    Err("文件路径（path）不能为空".to_string())
                } else if line.is_none() {
                    Err("行号必须是正整数".to_string())
                } else if dialog.include_suggestion {
                    if suggestion.trim().is_empty() {
                        Err("suggestion 替换内容不能为空".to_string())
                    } else {
                        let body = comment_with_suggestion(&comment, &suggestion);
                        let mut request =
                            InlineCommentRequest::new(path, line.unwrap_or(1), dialog.side, body);
                        if let Some(sha) = &head_sha {
                            request = request.commit_id(sha.clone());
                        }
                        Ok(PreparedAction::InlineComment(dialog.number, request))
                    }
                } else if comment.is_empty() {
                    Err("行内评论内容不能为空".to_string())
                } else {
                    let mut request =
                        InlineCommentRequest::new(path, line.unwrap_or(1), dialog.side, comment);
                    if let Some(sha) = &head_sha {
                        request = request.commit_id(sha.clone());
                    }
                    Ok(PreparedAction::InlineComment(dialog.number, request))
                }
            }
            Some(PrDialog::EditMetadata(dialog)) => {
                let title = input_text(&dialog.title, cx).trim().to_string();
                let body = textarea_text(&dialog.body, cx);
                let reviewers_raw = input_text(&dialog.reviewers, cx);
                let assignees_raw = input_text(&dialog.assignees, cx);
                let milestone_raw = input_text(&dialog.milestone, cx).trim().to_string();
                let labels_raw = input_text(&dialog.labels, cx);
                let mut request = UpdatePullRequestMetadata::default();
                let mut invalid_milestone = false;
                if title != dialog.orig_title {
                    request.title = Some(title);
                }
                if body != dialog.orig_body {
                    request.body = Some(body);
                }
                if reviewers_raw.trim() != dialog.orig_reviewers {
                    request.reviewers = Some(parse_csv_list(&reviewers_raw));
                }
                if assignees_raw.trim() != dialog.orig_assignees {
                    request.assignees = Some(parse_csv_list(&assignees_raw));
                }
                if labels_raw.trim() != dialog.orig_labels {
                    request.labels = Some(parse_csv_list(&labels_raw));
                }
                if milestone_raw != dialog.orig_milestone {
                    if milestone_raw.is_empty() {
                        request.clear_milestone = true;
                    } else if let Ok(number) = milestone_raw.parse::<u64>() {
                        request.milestone = Some(number);
                    } else {
                        invalid_milestone = true;
                    }
                }
                if invalid_milestone {
                    Err("milestone 必须是数字编号".to_string())
                } else if request.is_empty() {
                    Err("没有修改任何字段".to_string())
                } else {
                    Ok(PreparedAction::UpdateMetadata(dialog.number, request))
                }
            }
            Some(PrDialog::Merge(dialog)) => {
                let commit_title = input_text(&dialog.commit_title, cx).trim().to_string();
                let commit_message = textarea_text(&dialog.commit_message, cx).trim().to_string();
                let mut request = MergePullRequest::new(dialog.method);
                if !commit_title.is_empty() {
                    request.commit_title = Some(commit_title);
                }
                if !commit_message.is_empty() {
                    request.commit_message = Some(commit_message);
                }
                if let Some(sha) = head_sha {
                    request.sha = Some(sha);
                }
                Ok(PreparedAction::Merge(
                    dialog.number,
                    request,
                    dialog.delete_branch,
                ))
            }
            Some(PrDialog::Close(dialog)) => Ok(PreparedAction::Close(dialog.number)),
            Some(PrDialog::Rerun(dialog)) => match self
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.checks.clone())
            {
                None => Err("尚未加载 checks 数据，无法 rerun".to_string()),
                Some(checks) => {
                    let plan = plan_check_rerun(&checks, dialog.mode);
                    if plan.is_empty() {
                        Err(format!("{}：没有可 rerun 的 checks", dialog.mode.label()))
                    } else {
                        Ok(PreparedAction::Rerun(dialog.mode))
                    }
                }
            },
            Some(PrDialog::DeleteBranch(dialog)) => {
                Ok(PreparedAction::DeleteLocalBranch(dialog.branch.clone()))
            }
        };
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(message) => {
                self.dialog_error = Some(SharedString::from(message));
                cx.notify();
                return;
            }
        };
        self.dialog = None;
        self.dialog_error = None;
        let started = match prepared {
            PreparedAction::Checkout(number, options) => hub.checkout_pr(number, options),
            PreparedAction::CreatePr(request) => hub.create_pull_request(request),
            PreparedAction::Comment(number, body) => hub.submit_comment(number, body),
            PreparedAction::Review(number, request) => hub.submit_review(number, request),
            PreparedAction::InlineComment(number, request) => {
                hub.submit_inline_comment(number, request)
            }
            PreparedAction::UpdateMetadata(number, request) => {
                hub.update_pr_metadata(number, request)
            }
            PreparedAction::Merge(number, request, delete_branch) => {
                hub.merge_pr(number, request, delete_branch)
            }
            PreparedAction::Close(number) => hub.close_pr(number),
            PreparedAction::Rerun(mode) => hub.rerun_checks(mode),
            PreparedAction::DeleteLocalBranch(branch) => hub.delete_local_branch(&branch),
        };
        self.notice = Some(SharedString::from(if started {
            "已确认，正在后台执行…"
        } else {
            "写操作正在执行或 PR API 未就绪"
        }));
        self.poll(cx);
        cx.notify();
    }

    /// 点击动作按钮 / 对话框控件（渲染闭包统一入口）。
    fn handle_panel_op(&mut self, op: PanelOp, window: &mut Window, cx: &mut Context<Self>) {
        match op {
            PanelOp::OpenCreatePr => self.open_create_pr_dialog(window, cx),
            PanelOp::OpenCheckout => self.open_checkout_dialog(false, window, cx),
            PanelOp::OpenWorktree => self.open_checkout_dialog(true, window, cx),
            PanelOp::OpenComment => self.open_comment_dialog(window, cx),
            PanelOp::OpenReview => self.open_review_dialog(window, cx),
            PanelOp::OpenInline => self.open_inline_comment_dialog(window, cx),
            PanelOp::OpenEdit => self.open_edit_metadata_dialog(window, cx),
            PanelOp::OpenMerge => self.open_merge_dialog(window, cx),
            PanelOp::OpenClose => self.open_close_dialog(cx),
            PanelOp::OpenRerunFailed => self.open_rerun_dialog(RerunMode::FailedOnly, cx),
            PanelOp::OpenRerunAll => self.open_rerun_dialog(RerunMode::All, cx),
            PanelOp::RerunMode(mode) => self.set_rerun_mode(mode, cx),
            PanelOp::OpenDeleteBranch => self.open_delete_branch_dialog(cx),
            PanelOp::RefreshCleanup => {
                if let Some(hub) = &self.hub {
                    hub.load_branch_cleanup();
                    self.poll(cx);
                }
                cx.notify();
            }
            PanelOp::SetViewMode(mode) => self.set_view_mode(mode, cx),
            PanelOp::Confirm => self.confirm_dialog(cx),
            PanelOp::Cancel => self.cancel_dialog(cx),
            PanelOp::ToggleWorktree => self.toggle_checkout_worktree(cx),
            PanelOp::ToggleDraft => self.toggle_create_draft(cx),
            PanelOp::ToggleDeleteBranch => self.toggle_delete_branch(cx),
            PanelOp::ToggleSuggestion => self.toggle_include_suggestion(cx),
            PanelOp::ReviewEvent(event) => self.set_review_event(event, cx),
            PanelOp::MergeMethod(method) => self.set_merge_method(method, cx),
            PanelOp::CommentSide(side) => self.set_inline_side(side, cx),
            PanelOp::OpenWorktreeTab(path) => {
                if open_repo_in_workbench(path.clone(), cx) {
                    self.notice = Some(SharedString::from(format!(
                        "已在 workbench 打开标签：{}",
                        path.display()
                    )));
                } else {
                    self.notice = Some(SharedString::from(format!(
                        "worktree 已就绪（{}），但未找到可用的 workbench 窗口",
                        path.display()
                    )));
                }
                cx.notify();
            }
        }
    }

    /// 切换状态过滤（Open / Draft / Merged / Closed）。
    pub fn set_filter(&mut self, filter: PrFilter, cx: &mut Context<Self>) {
        if let Some(hub) = &self.hub {
            hub.set_filter(filter);
            self.notice = Some(SharedString::from(format!(
                "切换过滤：{}",
                filter_label(filter)
            )));
            self.poll(cx);
            cx.notify();
        }
    }

    /// 选中某个 PR（列表点击 / 徽标跳转 / 测试入口）。
    pub fn select_pr(&mut self, number: u64, cx: &mut Context<Self>) {
        if let Some(hub) = &self.hub {
            hub.select_pr(number);
            self.poll(cx);
            cx.notify();
        }
    }

    /// diff 文件列表行选中：包含在 patch 中则滚动到该文件，否则提示无 patch。
    pub(crate) fn on_pr_file_selected(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        self.selected_file = row;
        *self
            .file_selected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = row;
        let Some(row) = row else {
            cx.notify();
            return;
        };
        let snapshot = self.hub.as_ref().map(|hub| hub.snapshot());
        let Some(diff) = snapshot.as_ref().and_then(|snap| snap.diff.clone()) else {
            cx.notify();
            return;
        };
        let Some(file) = diff.files.get(row) else {
            cx.notify();
            return;
        };
        let inclusive = diff
            .parsed
            .as_ref()
            .is_some_and(|parsed| parsed.meta.iter().any(|meta| meta.path == file.filename));
        if inclusive {
            if let Some(app_diff) = self.app_diff.as_mut() {
                app_diff.scroll_to_file(&file.filename, cx);
            }
            self.notice = Some(SharedString::from(format!("已定位文件 {}", file.filename)));
        } else {
            self.notice = Some(SharedString::from(format!(
                "{} 没有可显示的文本 patch（二进制或超出 patch 上限）",
                file.filename
            )));
        }
        cx.notify();
    }

    /// 轮询 Hub 快照：revision 变化时应用（清空/装载 diff、更新状态文本）。
    /// 泵、测试与手动刷新共用入口；有变化返回 true。
    pub fn poll(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(hub) = self.hub.clone() else {
            return false;
        };
        let snapshot = hub.snapshot();
        if snapshot.revision == self.seen_revision {
            return false;
        }
        self.seen_revision = snapshot.revision;
        if snapshot.selected != self.selected {
            self.selected = snapshot.selected;
            self.selected_file = None;
            *self
                .file_selected
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            self.applied_diff_ptr = None;
            self.notice = None;
            if let Some(app_diff) = self.app_diff.as_mut() {
                app_diff.clear(cx);
            }
            if let Some(list) = &self.file_list {
                list.update(cx, |_, cx| cx.notify());
            }
        }
        if let Some(diff) = snapshot.diff.clone() {
            let ptr = Arc::as_ptr(&diff) as usize;
            if self.applied_diff_ptr != Some(ptr) {
                self.applied_diff_ptr = Some(ptr);
                if let Some(app_diff) = self.app_diff.as_mut() {
                    match &diff.parsed {
                        Some(parsed) => app_diff.set_parsed(parsed, cx),
                        None => app_diff.clear(cx),
                    }
                }
                let first = if diff.files.is_empty() { None } else { Some(0) };
                self.selected_file = first;
                *self
                    .file_selected
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = first;
                if let Some(list) = &self.file_list {
                    list.update(cx, |_, cx| cx.notify());
                }
                if let Some(notice) = diff.notice.clone() {
                    self.notice = Some(SharedString::from(notice));
                }
            }
        }
        self.snapshot = Some(snapshot);
        self.refresh_status();
        if let Some(list) = &self.cleanup_list {
            list.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
        true
    }

    fn refresh_status(&mut self) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            self.status = SharedString::from("正在加载 GitHub PR…");
            return;
        };
        let mut parts: Vec<String> = Vec::new();
        match &snapshot.phase {
            PrPhase::Initializing => parts.push("正在检测 GitHub remote / 账号…".to_string()),
            PrPhase::Ready {
                host,
                full_name,
                remote_name,
            } => {
                parts.push(format!("{full_name} @ {host}（remote {remote_name}）"));
                if let Some(branch) = &snapshot.current_branch {
                    let count = snapshot.branch_prs_for(branch).len();
                    if count > 0 {
                        let numbers: Vec<String> = snapshot
                            .branch_prs_for(branch)
                            .iter()
                            .map(|pr| format!("#{}", pr.number))
                            .collect();
                        parts.push(format!("分支 {branch} 关联 {}", numbers.join(" ")));
                    } else {
                        parts.push(format!("分支 {branch} 无关联 PR"));
                    }
                }
                parts.push(format!(
                    "列表 {} 条（{}）",
                    snapshot.list.len(),
                    filter_label(snapshot.list_filter)
                ));
                if snapshot.list_loading {
                    parts.push("刷新中…".to_string());
                }
                if let Some(updated) = snapshot.list_updated_at {
                    let secs = updated.elapsed().as_secs();
                    parts.push(format!("上次更新 {secs}s 前"));
                }
            }
            PrPhase::NoGithubRemote { .. } => parts.push("无 GitHub remote".to_string()),
            PrPhase::NotConnected { host } => parts.push(format!("未连接 GitHub 账号（{host}）")),
            PrPhase::Error(err) => parts.push(format!("加载失败：{err}")),
        }
        if let Some(error) = &snapshot.list_error {
            parts.push(format!("列表失败：{error}"));
        }
        if let Some(error) = &snapshot.branch_error {
            parts.push(format!("分支关联失败：{error}"));
        }
        if let Some(error) = &snapshot.detail_error {
            parts.push(format!("详情失败：{error}"));
        }
        if let Some(error) = &snapshot.checks_error {
            parts.push(format!("checks 失败：{error}"));
        }
        if let Some(error) = &snapshot.diff_error {
            parts.push(format!("diff 失败：{error}"));
        }
        self.status = SharedString::from(parts.join(" · "));
    }

    fn is_busy(&self) -> bool {
        self.hub
            .as_ref()
            .map(|hub| hub.snapshot().is_busy())
            .unwrap_or(false)
    }

    fn selected_browser_url(&self) -> Option<String> {
        let snapshot = self.snapshot.as_ref()?;
        if let Some(detail) = &snapshot.detail
            && !detail.pull.html_url.is_empty()
        {
            return Some(detail.pull.html_url.clone());
        }
        let selected = snapshot.selected?;
        snapshot
            .list
            .iter()
            .find(|pr| pr.number == selected)
            .map(|pr| pr.html_url.clone())
            .filter(|url| !url.is_empty())
    }

    /// 当前选中 PR 的详情（测试断言用）。
    pub fn detail(&self) -> Option<&Arc<PullRequestDetail>> {
        self.snapshot.as_ref()?.detail.as_ref()
    }

    /// 「在浏览器中打开」当前选中 PR 的 URL（测试断言用）。
    pub fn browser_url(&self) -> Option<String> {
        self.selected_browser_url()
    }

    /// 当前选中 PR 的 checks（测试断言用）。
    pub fn checks(&self) -> Option<&Arc<CheckStatus>> {
        self.snapshot.as_ref()?.checks.as_ref()
    }

    /// 当前选中 PR 的 diff 数据（测试断言用）。
    pub fn diff_data(&self) -> Option<&Arc<PrDiffData>> {
        self.snapshot.as_ref()?.diff.as_ref()
    }

    /// 当前列表（测试断言用）。
    pub fn list(&self) -> Option<&Arc<Vec<PullRequest>>> {
        Some(&self.snapshot.as_ref()?.list)
    }

    // -----------------------------------------------------------------------
    // 渲染
    // -----------------------------------------------------------------------

    fn render_header(&mut self, cx: &mut Context<Self>) -> gpui_kit::Div {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let background = theme.background;
        let snapshot = self.snapshot.clone();
        let ready = snapshot
            .as_ref()
            .is_some_and(|snap| matches!(snap.phase, PrPhase::Ready { .. }));
        let filter = snapshot
            .as_ref()
            .map(|snap| snap.list_filter)
            .unwrap_or_default();
        let title = match snapshot.as_ref().map(|snap| &snap.phase) {
            Some(PrPhase::Ready {
                host,
                full_name,
                remote_name,
            }) => {
                let branch = snapshot
                    .as_ref()
                    .and_then(|snap| snap.current_branch.as_deref())
                    .map(|branch| format!(" · 分支 {branch}"))
                    .unwrap_or_default();
                let login = snapshot
                    .as_ref()
                    .map(|snap| snap.login.as_str())
                    .filter(|login| !login.is_empty())
                    .map(|login| format!(" · 账号 {login}"))
                    .unwrap_or_default();
                format!("GitHub PR · {full_name} @ {host} · remote {remote_name}{branch}{login}")
            }
            Some(PrPhase::Initializing) | None => "GitHub PR · 正在检测 remote / 账号…".to_string(),
            Some(PrPhase::NoGithubRemote { .. }) => {
                "GitHub PR · 未检测到 GitHub remote".to_string()
            }
            Some(PrPhase::NotConnected { host }) => {
                format!("GitHub PR · 未连接账号（{host}）")
            }
            Some(PrPhase::Error(err)) => format!("GitHub PR · 初始化失败：{err}"),
        };
        let title = SharedString::from(title);
        let browser_url = self.selected_browser_url().map(SharedString::from);

        let mut bar = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(border)
            .text_size(px(11.0))
            .text_color(muted)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(foreground)
                    .child(title),
            );
        if ready {
            for mode in [PrViewMode::PullRequests, PrViewMode::BranchCleanup] {
                let active = self.view_mode == mode;
                let id = SharedString::from(format!("pr-view-{}", mode.as_str()));
                let label = SharedString::from(mode.label());
                bar = bar.child(
                    div()
                        .id(ElementId::Name(id))
                        .test_support()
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
                        .text_color(if active { rgb(0xdde6f0).into() } else { muted })
                        .hover(|el| el.bg(rgb(0x1f2937)))
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.handle_panel_op(PanelOp::SetViewMode(mode), window, cx);
                        }))
                        .child(label),
                );
            }
            if self.view_mode == PrViewMode::PullRequests {
                for item in PrFilter::ALL {
                    let active = item == filter;
                    let id = SharedString::from(format!("pr-filter-{}", item.as_str()));
                    let label = SharedString::from(filter_label(item));
                    bar = bar.child(
                        div()
                            .id(ElementId::Name(id))
                            .test_support()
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
                            .text_color(if active { rgb(0xdde6f0).into() } else { muted })
                            .hover(|el| el.bg(rgb(0x1f2937)))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.set_filter(item, cx);
                            }))
                            .child(label),
                    );
                }
                bar = bar.child(
                    div()
                        .id(ElementId::Name(SharedString::from("pr-new-pr")))
                        .test_support()
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(border)
                        .text_color(muted)
                        .hover(|el| el.bg(rgb(0x1f2937)).text_color(foreground))
                        .on_click(cx.listener(|this, _event, window, cx| {
                            this.handle_panel_op(PanelOp::OpenCreatePr, window, cx);
                        }))
                        .child("新建 PR"),
                );
            }
        }
        if let Some(url) = browser_url {
            bar = bar.child(
                div()
                    .id(ElementId::Name(SharedString::from("pr-open-browser")))
                    .test_support()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(border)
                    .text_color(muted)
                    .hover(|el| el.bg(rgb(0x1f2937)).text_color(foreground))
                    .on_click(move |_event, _window, cx: &mut App| {
                        cx.open_url(url.as_ref());
                    })
                    .child("在浏览器中打开"),
            );
        }
        if snapshot
            .as_ref()
            .is_some_and(|snap| !matches!(snap.phase, PrPhase::Ready { .. }))
        {
            bar = bar.child(
                div()
                    .id(ElementId::Name(SharedString::from("pr-open-preferences")))
                    .test_support()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(border)
                    .text_color(muted)
                    .hover(|el| el.bg(rgb(0x1f2937)).text_color(foreground))
                    .on_click(cx.listener(|_this, _event, window, cx| {
                        open_preferences(window, cx);
                    }))
                    .child("打开 Preferences"),
            );
        }
        bar = bar.child(
            div()
                .id(ElementId::Name(SharedString::from("pr-refresh")))
                .test_support()
                .px_2()
                .py_0p5()
                .rounded_sm()
                .border_1()
                .border_color(border)
                .text_color(muted)
                .hover(|el| el.bg(rgb(0x1f2937)).text_color(foreground))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.refresh_from_settings(cx);
                }))
                .child("刷新"),
        );
        bar
    }

    fn render_not_ready(&mut self, cx: &mut Context<Self>) -> gpui_kit::Div {
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let snapshot = self.snapshot.clone();
        let (headline, detail) = match snapshot.as_ref().map(|snap| &snap.phase) {
            None | Some(PrPhase::Initializing) => (
                "正在连接 GitHub…",
                "检测当前仓库 remote 与 keychain 账号 token（后台线程，不阻塞 UI）。".to_string(),
            ),
            Some(PrPhase::NoGithubRemote { detail }) => (
                "当前仓库没有可用的 GitHub remote",
                format!(
                    "{detail}\n支持 github.com 与 GitHub Enterprise host（GHE 需在 Preferences → Accounts 配置 host，或在 remote 中使用 github.com / ghe.* / 含 github 的主机名）。\n当前仓库：{}",
                    self.hub
                        .as_ref()
                        .map(|hub| hub.repo_path().display().to_string())
                        .unwrap_or_default()
                ),
            ),
            Some(PrPhase::NotConnected { host }) => (
                "未连接 GitHub 账号",
                format!(
                    "host {host} 在 OS keychain 中没有 token。\n请到 Preferences → Accounts 连接 GitHub 账号（Device Flow / PAT / gh CLI），然后点击右上角「刷新」。"
                ),
            ),
            Some(PrPhase::Error(err)) => ("GitHub PR 初始化失败", err.clone()),
            Some(PrPhase::Ready { .. }) => ("GitHub PR", String::new()),
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .p_6()
            .child(
                div()
                    .text_size(px(14.0))
                    .text_color(foreground)
                    .child(SharedString::from(headline)),
            )
            .child(
                div()
                    .max_w(px(720.0))
                    .text_size(px(12.0))
                    .text_color(muted)
                    .whitespace_normal()
                    .child(SharedString::from(detail)),
            )
    }

    fn render_body(&mut self, cx: &mut Context<Self>) -> gpui_kit::Div {
        let border = cx.theme().border;
        h_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .items_stretch()
            .child(
                div()
                    .w(px(PR_LIST_WIDTH))
                    .flex_none()
                    .h_full()
                    .border_r_1()
                    .border_color(border)
                    .overflow_hidden()
                    .child(self.render_pr_list(cx)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_h_0()
                    .min_w_0()
                    .child(self.render_detail_area(cx))
                    .child(self.render_diff_area(cx)),
            )
    }

    /// 分支清理视图（#68）：分支列表（虚拟 List）+ 建议清理 + 显式确认删除。
    fn render_cleanup_body(&mut self, cx: &mut Context<Self>) -> gpui_kit::Div {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let Some(snapshot) = self.snapshot.clone() else {
            return v_flex()
                .size_full()
                .p_2()
                .text_size(px(11.0))
                .text_color(muted)
                .child("正在加载分支清理数据…");
        };
        let busy = snapshot.write_busy;
        let items = snapshot.cleanup.clone();
        let selected = snapshot.selected_cleanup_item().cloned();
        let summary = match &items {
            Some(items) => {
                let suggested = items
                    .iter()
                    .filter(|item| item.suggestion.suggests_cleanup())
                    .count();
                format!(
                    "分支清理 · {} 个本地分支 · {} 个建议清理",
                    items.len(),
                    suggested
                )
            }
            None => "分支清理 · 正在加载…".to_string(),
        };
        let delete_enabled = !busy
            && selected.as_ref().is_some_and(|item| {
                !item.is_current
                    && !item.is_protected
                    && !matches!(
                        item.suggestion,
                        CleanupSuggestion::Current | CleanupSuggestion::Protected
                    )
            });
        let delete_label = selected
            .as_ref()
            .map(|item| format!("删除所选分支「{}」…", item.branch))
            .unwrap_or_else(|| "删除所选分支…".to_string());
        let mut column = v_flex().size_full().min_h_0();
        column = column.child(
            h_flex()
                .w_full()
                .px_2()
                .py_1()
                .gap_2()
                .items_center()
                .border_b_1()
                .border_color(border)
                .text_size(px(11.0))
                .text_color(muted)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_color(foreground)
                        .child(SharedString::from(summary)),
                )
                .child(action_chip(
                    "pr-cleanup-refresh",
                    "刷新",
                    !snapshot.cleanup_loading,
                    PanelOp::RefreshCleanup,
                    cx,
                ))
                .child(action_chip(
                    "pr-cleanup-delete",
                    delete_label,
                    delete_enabled,
                    PanelOp::OpenDeleteBranch,
                    cx,
                )),
        );
        column = column.child(
            div()
                .w_full()
                .px_2()
                .py_0p5()
                .text_size(px(10.0))
                .text_color(muted)
                .whitespace_normal()
                .child("已合并 PR 匹配覆盖 squash/rebase merge；删除仅针对本地分支，必须显式确认，绝不自动删除。"),
        );
        if let Some(report) = snapshot
            .action_result
            .as_ref()
            .filter(|report| report.action == crate::github_pr::PrActionKind::DeleteLocalBranch)
        {
            let color: gpui_kit::Hsla = if report.success {
                rgb(0x2fbf71).into()
            } else {
                rgb(0xcf222e).into()
            };
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from("pr-cleanup-result")))
                    .test_support()
                    .w_full()
                    .px_2()
                    .py_1()
                    .text_size(px(11.0))
                    .text_color(color)
                    .whitespace_normal()
                    .child(SharedString::from(format!(
                        "{}：{}",
                        report.action.label(),
                        report.message
                    ))),
            );
        }
        if let Some(error) = &snapshot.cleanup_error {
            column = column.child(
                div()
                    .w_full()
                    .px_2()
                    .py_1()
                    .text_size(px(11.0))
                    .text_color(rgb(0xcf222e))
                    .whitespace_normal()
                    .child(SharedString::from(format!("分支清理加载失败：{error}"))),
            );
        }
        if snapshot.cleanup_loading && items.is_none() {
            column = column.child(
                div()
                    .p_2()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("正在后台加载本地分支与 PR 匹配…"),
            );
        } else if items.as_ref().is_some_and(|items| items.is_empty()) {
            column = column.child(
                div()
                    .p_2()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("当前仓库没有本地分支"),
            );
        } else if items.is_some() {
            column = column.child(
                div().flex_1().min_h_0().min_w_0().child(List::new(
                    self.cleanup_list
                        .as_ref()
                        .expect("branch cleanup list exists"),
                )),
            );
        }
        column
    }

    fn render_pr_list(&mut self, cx: &App) -> gpui_kit::Div {
        let muted = cx.theme().muted_foreground;
        let Some(snapshot) = self.snapshot.clone() else {
            return v_flex()
                .size_full()
                .p_2()
                .text_size(px(11.0))
                .text_color(muted)
                .child("正在加载 PR 列表…");
        };
        if let Some(error) = &snapshot.list_error
            && snapshot.list.is_empty()
        {
            return v_flex()
                .size_full()
                .p_2()
                .gap_1()
                .text_size(px(11.0))
                .text_color(muted)
                .child("PR 列表加载失败")
                .child(SharedString::from(error.clone()));
        }
        if snapshot.list.is_empty() {
            let text = if snapshot.list_loading {
                "正在加载 PR 列表…".to_string()
            } else {
                format!("没有 {} 状态的 PR", filter_label(snapshot.list_filter))
            };
            return v_flex()
                .size_full()
                .p_2()
                .text_size(px(11.0))
                .text_color(muted)
                .child(SharedString::from(text));
        }
        v_flex().size_full().child(
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(List::new(self.pr_list.as_ref().expect("pr list exists"))),
        )
    }

    fn render_detail_area(&mut self, cx: &mut Context<Self>) -> gpui_kit::Div {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let Some(snapshot) = self.snapshot.clone() else {
            return v_flex().flex_none().p_3().child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("选择一个 PR 查看详情、checks 与 diff"),
            );
        };
        let Some(selected) = snapshot.selected else {
            return v_flex()
                .flex_none()
                .p_3()
                .border_b_1()
                .border_color(border)
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child("在左侧列表或分支徽标中选择一个 PR 查看详情、checks 与 diff"),
                );
        };
        let mut content = v_flex().w_full().gap_1();
        if let Some(detail) = snapshot.detail.as_ref() {
            content = content.child(self.render_metadata(detail, foreground, muted));
        } else if snapshot.detail_loading {
            content = content.child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(format!("正在加载 #{selected} 详情…"))),
            );
        } else if let Some(error) = &snapshot.detail_error {
            content = content.child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(0xcf222e))
                    .child(SharedString::from(format!("详情加载失败：{error}"))),
            );
        } else {
            content = content.child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(format!("PR #{selected} 详情未加载"))),
            );
        }
        content = content.child(self.render_checks_section(&snapshot, muted, cx));
        v_flex()
            .w_full()
            .flex_none()
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .id(ElementId::Name(SharedString::from("pr-detail-scroll")))
                    .w_full()
                    .max_h(px(PR_META_MAX_HEIGHT))
                    .overflow_y_scroll()
                    .p_2()
                    .child(content),
            )
            .child(self.render_action_bar(&snapshot, cx))
            .child(self.render_action_result(&snapshot, cx))
    }

    fn render_action_bar(&self, snapshot: &PrSnapshot, cx: &mut Context<Self>) -> gpui_kit::Div {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        if snapshot.selected.is_none() {
            return v_flex().w_full();
        }
        let busy = snapshot.write_busy;
        let detail_ready = snapshot.detail.is_some();
        let open = snapshot
            .detail
            .as_ref()
            .map(|detail| {
                matches!(
                    pr_display_state(&detail.pull),
                    PrDisplayState::Open | PrDisplayState::Draft
                )
            })
            .unwrap_or(false);
        let row1 = h_flex()
            .w_full()
            .gap_1()
            .items_center()
            .child(action_chip(
                "pr-action-checkout",
                "Checkout PR",
                !busy,
                PanelOp::OpenCheckout,
                cx,
            ))
            .child(action_chip(
                "pr-action-worktree",
                "在 worktree 打开",
                !busy,
                PanelOp::OpenWorktree,
                cx,
            ))
            .child(action_chip(
                "pr-action-comment",
                "评论",
                !busy,
                PanelOp::OpenComment,
                cx,
            ))
            .child(action_chip(
                "pr-action-review",
                "审核",
                !busy && open,
                PanelOp::OpenReview,
                cx,
            ))
            .child(action_chip(
                "pr-action-inline",
                "行内评论",
                !busy && open,
                PanelOp::OpenInline,
                cx,
            ));
        let row2 = h_flex()
            .w_full()
            .gap_1()
            .items_center()
            .child(action_chip(
                "pr-action-edit",
                "编辑元数据",
                !busy && detail_ready,
                PanelOp::OpenEdit,
                cx,
            ))
            .child(action_chip(
                "pr-action-merge",
                "合并 PR",
                !busy && open && detail_ready,
                PanelOp::OpenMerge,
                cx,
            ))
            .child(action_chip(
                "pr-action-close",
                "关闭 PR",
                !busy && open && detail_ready,
                PanelOp::OpenClose,
                cx,
            ))
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(muted)
                    .child("所有写操作均需确认后执行"),
            );
        v_flex()
            .w_full()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(border)
            .child(row1)
            .child(row2)
    }

    fn render_action_result(&self, snapshot: &PrSnapshot, cx: &mut Context<Self>) -> gpui_kit::Div {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let mut col = v_flex()
            .w_full()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(border);
        let mut has_content = false;
        if snapshot.write_busy {
            has_content = true;
            col = col.child(
                div()
                    .id(ElementId::Name(SharedString::from("pr-write-busy")))
                    .test_support()
                    .text_size(px(11.0))
                    .text_color(rgb(0xe5b445))
                    .child("正在后台执行操作…"),
            );
        }
        if let Some(report) = snapshot.action_result.as_ref() {
            has_content = true;
            let color: gpui_kit::Hsla = if report.success {
                rgb(0x2fbf71).into()
            } else {
                rgb(0xcf222e).into()
            };
            let prefix = report
                .error_kind
                .map(|kind| format!("[{}] ", kind.label()))
                .unwrap_or_default();
            col = col.child(
                div()
                    .id(ElementId::Name(SharedString::from("pr-action-result")))
                    .test_support()
                    .w_full()
                    .text_size(px(11.0))
                    .text_color(color)
                    .whitespace_normal()
                    .child(SharedString::from(format!(
                        "{prefix}{}：{}",
                        report.action.label(),
                        report.message
                    ))),
            );
        }
        if let Some(outcome) = snapshot.checkout_result.as_ref()
            && let Some(path) = &outcome.worktree_path
        {
            has_content = true;
            col = col.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(10.0))
                            .text_color(muted)
                            .child(SharedString::from(format!(
                                "worktree：{}（分支 {}）",
                                path.display(),
                                outcome.branch
                            ))),
                    )
                    .child(action_chip(
                        "pr-open-worktree-tab",
                        "在 workbench 打开该 worktree",
                        true,
                        PanelOp::OpenWorktreeTab(path.clone()),
                        cx,
                    )),
            );
        }
        if has_content { col } else { v_flex().w_full() }
    }

    fn render_dialog(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(dialog) = self.dialog.as_ref() else {
            return v_flex().w_full().into_any_element();
        };
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let kind = dialog.kind();
        let busy = self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.write_busy);
        let snapshot = self.snapshot.clone();
        let field_style = |label: &'static str, control: gpui_kit::AnyElement| {
            v_flex()
                .gap_0p5()
                .child(div().text_size(px(10.0)).text_color(muted).child(label))
                .child(control)
        };
        let mut fields = v_flex().w_full().gap_1();
        let mut subject: Option<u64> = None;
        match dialog {
            PrDialog::Checkout(d) => {
                subject = Some(d.number);
                fields = fields.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .whitespace_normal()
                        .child(format!(
                            "将 fetch refs/pull/{0}/head 到 refs/remotes/<remote>/pr/{0}，并检出本地分支 pr-{0}；已存在同名分支/worktree 时只做快进更新，不覆盖本地提交。",
                            d.number
                        )),
                );
                fields = fields.child(h_flex().items_center().gap_2().child(option_chip(
                    "pr-dialog-worktree",
                    "在 worktree 中打开（不污染当前工作区）",
                    d.worktree,
                    PanelOp::ToggleWorktree,
                    cx,
                )));
                if d.worktree {
                    fields = fields.child(field_style(
                        "worktree 路径",
                        Input::new(&d.worktree_path).w(px(420.0)).into_any_element(),
                    ));
                }
            }
            PrDialog::CreatePr(d) => {
                fields = fields.child(field_style(
                    "标题（必填）",
                    Input::new(&d.title).w(px(520.0)).into_any_element(),
                ));
                fields = fields.child(field_style(
                    "正文（Markdown，可选）",
                    Textarea::new(&d.body)
                        .h(px(72.0))
                        .bordered(true)
                        .into_any_element(),
                ));
                fields = fields.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(field_style(
                            "head 分支（fork 可用 owner:branch）",
                            Input::new(&d.head).w(px(240.0)).into_any_element(),
                        ))
                        .child(field_style(
                            "base 分支",
                            Input::new(&d.base).w(px(160.0)).into_any_element(),
                        ))
                        .child(option_chip(
                            "pr-dialog-draft",
                            "Draft PR",
                            d.draft,
                            PanelOp::ToggleDraft,
                            cx,
                        )),
                );
            }
            PrDialog::Comment(d) => {
                subject = Some(d.number);
                fields = fields.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child("确认后才会发送 POST /issues/{number}/comments。"),
                );
                fields = fields.child(field_style(
                    "评论内容（Markdown）",
                    Textarea::new(&d.body)
                        .h(px(72.0))
                        .bordered(true)
                        .into_any_element(),
                ));
            }
            PrDialog::Review(d) => {
                subject = Some(d.number);
                fields = fields.child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(option_chip(
                            "pr-dialog-review-approve",
                            "Approve",
                            d.event == ReviewEvent::Approve,
                            PanelOp::ReviewEvent(ReviewEvent::Approve),
                            cx,
                        ))
                        .child(option_chip(
                            "pr-dialog-review-request-changes",
                            "Request changes",
                            d.event == ReviewEvent::RequestChanges,
                            PanelOp::ReviewEvent(ReviewEvent::RequestChanges),
                            cx,
                        ))
                        .child(option_chip(
                            "pr-dialog-review-comment",
                            "Comment",
                            d.event == ReviewEvent::Comment,
                            PanelOp::ReviewEvent(ReviewEvent::Comment),
                            cx,
                        )),
                );
                fields = fields.child(field_style(
                    "审核说明（Markdown；Request changes 必填）",
                    Textarea::new(&d.body)
                        .h(px(72.0))
                        .bordered(true)
                        .into_any_element(),
                ));
            }
            PrDialog::InlineComment(d) => {
                subject = Some(d.number);
                fields = fields.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(field_style(
                            "文件路径",
                            Input::new(&d.path).w(px(260.0)).into_any_element(),
                        ))
                        .child(field_style(
                            "行号",
                            Input::new(&d.line).w(px(70.0)).into_any_element(),
                        ))
                        .child(option_chip(
                            "pr-dialog-side-left",
                            "LEFT",
                            d.side == CommentSide::Left,
                            PanelOp::CommentSide(CommentSide::Left),
                            cx,
                        ))
                        .child(option_chip(
                            "pr-dialog-side-right",
                            "RIGHT",
                            d.side == CommentSide::Right,
                            PanelOp::CommentSide(CommentSide::Right),
                            cx,
                        )),
                );
                fields = fields.child(field_style(
                    "评论内容（Markdown）",
                    Textarea::new(&d.body)
                        .h(px(60.0))
                        .bordered(true)
                        .into_any_element(),
                ));
                fields = fields.child(option_chip(
                    "pr-dialog-include-suggestion",
                    "附加 GitHub suggestion 代码建议块",
                    d.include_suggestion,
                    PanelOp::ToggleSuggestion,
                    cx,
                ));
                if d.include_suggestion {
                    fields = fields.child(field_style(
                        "替换代码（自动生成 ```suggestion 围栏块）",
                        Textarea::new(&d.suggestion)
                            .h(px(60.0))
                            .bordered(true)
                            .into_any_element(),
                    ));
                }
            }
            PrDialog::EditMetadata(d) => {
                subject = Some(d.number);
                fields = fields.child(field_style(
                    "标题",
                    Input::new(&d.title).w(px(520.0)).into_any_element(),
                ));
                fields = fields.child(field_style(
                    "正文（Markdown）",
                    Textarea::new(&d.body)
                        .h(px(60.0))
                        .bordered(true)
                        .into_any_element(),
                ));
                fields = fields.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(field_style(
                            "Reviewers（逗号分隔）",
                            Input::new(&d.reviewers).w(px(180.0)).into_any_element(),
                        ))
                        .child(field_style(
                            "Assignees（逗号分隔）",
                            Input::new(&d.assignees).w(px(180.0)).into_any_element(),
                        )),
                );
                fields = fields.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(field_style(
                            "Milestone 编号（留空清空）",
                            Input::new(&d.milestone).w(px(120.0)).into_any_element(),
                        ))
                        .child(field_style(
                            "Labels（逗号分隔）",
                            Input::new(&d.labels).w(px(320.0)).into_any_element(),
                        )),
                );
            }
            PrDialog::Merge(d) => {
                subject = Some(d.number);
                let strategy_row = h_flex()
                    .gap_1()
                    .items_center()
                    .child(option_chip(
                        "pr-dialog-merge-merge",
                        "Merge commit",
                        d.method == MergeMethod::Merge,
                        PanelOp::MergeMethod(MergeMethod::Merge),
                        cx,
                    ))
                    .child(option_chip(
                        "pr-dialog-merge-squash",
                        "Squash",
                        d.method == MergeMethod::Squash,
                        PanelOp::MergeMethod(MergeMethod::Squash),
                        cx,
                    ))
                    .child(option_chip(
                        "pr-dialog-merge-rebase",
                        "Rebase",
                        d.method == MergeMethod::Rebase,
                        PanelOp::MergeMethod(MergeMethod::Rebase),
                        cx,
                    ));
                fields = fields.child(strategy_row);
                fields = fields.child(
                    div()
                        .id(ElementId::Name(SharedString::from("pr-merge-impact")))
                        .test_support()
                        .text_size(px(11.0))
                        .text_color(rgb(0xe5b445))
                        .whitespace_normal()
                        .child(merge_method_impact(d.method)),
                );
                let detail = snapshot.as_ref().and_then(|s| s.detail.as_ref());
                if let Some(detail) = detail {
                    let fork = is_fork_pr(&detail.pull);
                    let head_branch = detail
                        .pull
                        .head
                        .as_ref()
                        .map(|head| head.ref_name.clone())
                        .unwrap_or_default();
                    let checks_summary = snapshot
                        .as_ref()
                        .and_then(|s| s.checks.as_ref())
                        .map(|checks| {
                            format!(
                                "passed {} / pending {} / failing {}",
                                checks.passed, checks.pending, checks.failing
                            )
                        })
                        .unwrap_or_else(|| "未加载".to_string());
                    fields = fields.child(
                        div()
                            .w_full()
                            .text_size(px(11.0))
                            .text_color(muted)
                            .whitespace_normal()
                            .child(SharedString::from(format!(
                                "PR #{} {} · base {} ← head {} · mergeable: {} · checks: {}",
                                detail.pull.number,
                                detail.pull.title,
                                pr_base_label(&detail.pull),
                                pr_head_label(&detail.pull),
                                mergeability_label(detail),
                                checks_summary
                            ))),
                    );
                    fields = fields.child(h_flex().gap_2().items_center().child(option_chip(
                        "pr-dialog-delete-branch",
                        if fork {
                            "合并后删除分支（fork PR 分支在 fork 仓库，不会删除）"
                        } else {
                            "合并后删除远程 head 分支"
                        },
                        d.delete_branch,
                        PanelOp::ToggleDeleteBranch,
                        cx,
                    )));
                    if !fork {
                        fields = fields.child(div().text_size(px(10.0)).text_color(muted).child(
                            SharedString::from(format!(
                                "删除目标：远程分支 {}（仅合并成功后执行）",
                                head_branch
                            )),
                        ));
                    }
                }
                fields = fields.child(
                    div()
                        .text_size(px(10.0))
                        .text_color(muted)
                        .whitespace_normal()
                        .child("分支保护与必需 checks 由 GitHub 判定：不可合并时会明确显示原因，不绕过、不 force。"),
                );
                fields = fields.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(field_style(
                            "commit title（可选）",
                            Input::new(&d.commit_title).w(px(260.0)).into_any_element(),
                        ))
                        .child(field_style(
                            "commit message（可选）",
                            Textarea::new(&d.commit_message)
                                .h(px(40.0))
                                .bordered(true)
                                .into_any_element(),
                        )),
                );
            }
            PrDialog::Close(d) => {
                subject = Some(d.number);
                fields = fields.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(foreground)
                        .whitespace_normal()
                        .child(SharedString::from(format!(
                            "确认关闭 PR #{}「{}」？关闭后不会合并该 PR（可稍后重新打开）。",
                            d.number, d.title
                        ))),
                );
            }
            PrDialog::Rerun(d) => {
                subject = Some(d.number);
                let checks = snapshot.as_ref().and_then(|snap| snap.checks.clone());
                let summary = checks
                    .as_ref()
                    .map(|checks| plan_check_rerun(checks, d.mode).summary())
                    .unwrap_or_else(|| "尚未加载 checks 数据".to_string());
                fields = fields.child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(option_chip(
                            "pr-dialog-rerun-failed",
                            RerunMode::FailedOnly.label(),
                            d.mode == RerunMode::FailedOnly,
                            PanelOp::RerunMode(RerunMode::FailedOnly),
                            cx,
                        ))
                        .child(option_chip(
                            "pr-dialog-rerun-all",
                            RerunMode::All.label(),
                            d.mode == RerunMode::All,
                            PanelOp::RerunMode(RerunMode::All),
                            cx,
                        )),
                );
                fields = fields.child(
                    div()
                        .id(ElementId::Name(SharedString::from("pr-rerun-plan")))
                        .test_support()
                        .w_full()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .whitespace_normal()
                        .child(SharedString::from(summary)),
                );
                fields = fields.child(
                    div()
                        .text_size(px(10.0))
                        .text_color(muted)
                        .whitespace_normal()
                        .child("确认后才会向 GitHub 发送 POST rerun 请求；成功后自动刷新 checks 状态。"),
                );
            }
            PrDialog::DeleteBranch(d) => {
                let command = format!("git {}", d.args.join(" "));
                fields = fields.child(
                    div()
                        .w_full()
                        .text_size(px(12.0))
                        .text_color(foreground)
                        .whitespace_normal()
                        .child(SharedString::from(format!(
                            "确认删除本地分支「{}」？关联 PR：{}；合并状态：{}。",
                            d.branch,
                            d.pr_label,
                            if d.merged { "已合并" } else { "未合并" }
                        ))),
                );
                fields = fields.child(
                    div()
                        .w_full()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .whitespace_normal()
                        .child(SharedString::from(d.reason.clone())),
                );
                fields = fields.child(
                    div()
                        .id(ElementId::Name(SharedString::from(
                            "pr-delete-branch-command",
                        )))
                        .test_support()
                        .w_full()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(rgb(0x161b22))
                        .text_size(px(11.0))
                        .text_color(foreground)
                        .child(SharedString::from(command)),
                );
                fields = fields.child(
                    div()
                        .w_full()
                        .text_size(px(10.0))
                        .text_color(rgb(0xe5b445))
                        .whitespace_normal()
                        .child("仅删除本地分支（不删除远程分支）；不会自动执行，删除后不可撤销。squash/rebase merge 的分支使用 -D。"),
                );
            }
        }
        let heading = match subject {
            Some(number) => format!("{} · PR #{}", dialog_heading(kind), number),
            None => dialog_heading(kind).to_string(),
        };
        let header = h_flex()
            .w_full()
            .gap_2()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .text_size(px(12.0))
                    .text_color(foreground)
                    .child(SharedString::from(heading)),
            )
            .child(action_chip(
                "pr-dialog-cancel",
                "取消",
                true,
                PanelOp::Cancel,
                cx,
            ))
            .child(action_chip(
                "pr-dialog-confirm",
                confirm_label(kind),
                !busy,
                PanelOp::Confirm,
                cx,
            ));
        let mut container = v_flex()
            .id(ElementId::Name(SharedString::from("pr-dialog")))
            .test_support()
            .w_full()
            .flex_none()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(border)
            .bg(rgb(0x161b22))
            .child(header)
            .child(fields);
        if let Some(error) = &self.dialog_error {
            container = container.child(
                div()
                    .id(ElementId::Name(SharedString::from("pr-dialog-error")))
                    .test_support()
                    .text_size(px(11.0))
                    .text_color(rgb(0xcf222e))
                    .child(error.clone()),
            );
        }
        container.into_any_element()
    }

    fn render_metadata(
        &self,
        detail: &PullRequestDetail,
        foreground: gpui_kit::Hsla,
        muted: gpui_kit::Hsla,
    ) -> gpui_kit::Div {
        let pr = &detail.pull;
        let state = pr_display_state(pr);
        let state_color: gpui_kit::Hsla = rgb(state.color_u32()).into();
        let title = SharedString::from(format!("#{} {}", pr.number, pr.title));
        let author = pr
            .user
            .as_ref()
            .map(|user| user.login.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let fork_tag = if is_fork_pr(pr) { " · fork PR" } else { "" };
        let branch_line = format!(
            "base {} ← head {}{fork_tag}",
            pr_base_label(pr),
            pr_head_label(pr)
        );
        let stats = format!(
            "作者 {author} · 评论 {} · 更新 {} · +{} -{} · {} 文件 · {}",
            pr.comments,
            format_updated_at(pr.updated_at.as_deref()),
            detail.additions.unwrap_or(0),
            detail.deletions.unwrap_or(0),
            detail.changed_files.unwrap_or(0),
            mergeability_label(detail),
        );
        let reviewers = if detail.requested_reviewers.is_empty() {
            "无".to_string()
        } else {
            detail
                .requested_reviewers
                .iter()
                .map(|user| user.login.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let assignees = if detail.assignees.is_empty() {
            "无".to_string()
        } else {
            detail
                .assignees
                .iter()
                .map(|user| user.login.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let milestone = detail
            .milestone
            .as_ref()
            .map(|milestone| milestone.title.clone())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| "无".to_string());
        let meta_line =
            format!("reviewers: {reviewers} · assignees: {assignees} · milestone: {milestone}");
        let body = pr
            .body
            .as_deref()
            .map(str::trim)
            .filter(|body| !body.is_empty())
            .map(truncate_body)
            .unwrap_or_else(|| "（无描述）".to_string());

        let mut labels_row = h_flex().gap_1().items_center();
        if pr.labels.is_empty() {
            labels_row = labels_row.child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("labels: 无"),
            );
        } else {
            labels_row =
                labels_row.child(div().text_size(px(11.0)).text_color(muted).child("labels:"));
            for label in pr.labels.iter().take(20) {
                let color: gpui_kit::Hsla = rgb(parse_hex_color(label.color.as_deref())).into();
                labels_row = labels_row.child(
                    div()
                        .px_1()
                        .rounded_sm()
                        .bg(color.opacity(0.22))
                        .text_color(color)
                        .text_size(px(10.0))
                        .child(SharedString::from(label.name.clone())),
                );
            }
        }

        v_flex()
            .w_full()
            .gap_1()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(13.0))
                            .text_color(foreground)
                            .child(title),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px_1()
                            .rounded_sm()
                            .bg(state_color.opacity(0.2))
                            .text_color(state_color)
                            .text_size(px(10.0))
                            .child(SharedString::from(format!(
                                "{} {}",
                                state.icon(),
                                state.label()
                            ))),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(branch_line)),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(stats)),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(meta_line)),
            )
            .child(labels_row)
            .child(
                div()
                    .w_full()
                    .mt_1()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(0x161b22))
                    .text_size(px(11.0))
                    .text_color(foreground)
                    .whitespace_normal()
                    .child(SharedString::from(body)),
            )
    }

    fn render_checks_section(
        &mut self,
        snapshot: &PrSnapshot,
        muted: gpui_kit::Hsla,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let mut section = v_flex().w_full().gap_1().mt_1();
        if snapshot.checks_loading {
            return section.child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("checks 加载中…"),
            );
        }
        if let Some(error) = &snapshot.checks_error {
            return section.child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(0xcf222e))
                    .child(SharedString::from(format!("checks 加载失败：{error}"))),
            );
        }
        let Some(checks) = snapshot.checks.as_ref() else {
            return section.child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("无 checks 数据"),
            );
        };
        let state_color: gpui_kit::Hsla = rgb(check_summary_color(checks.state)).into();
        let summary = format!(
            "Checks · 共 {} · passed {} · pending {} · failing {} · {}",
            checks.total,
            checks.passed,
            checks.pending,
            checks.failing,
            check_state_label(checks.state),
        );
        section = section.child(
            h_flex()
                .w_full()
                .items_center()
                .gap_2()
                .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(state_color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.0))
                        .text_color(state_color)
                        .child(SharedString::from(summary)),
                ),
        );
        // checks rerun（#68：失败 / 全部；需在对话框中显式确认）。
        let busy = snapshot.write_busy;
        let failed_plan = plan_check_rerun(checks, RerunMode::FailedOnly);
        let all_plan = plan_check_rerun(checks, RerunMode::All);
        section = section.child(
            h_flex()
                .w_full()
                .gap_1()
                .items_center()
                .child(action_chip(
                    "pr-rerun-failed",
                    format!("Rerun 失败 checks（{}）", failed_plan.len()),
                    !busy && !failed_plan.is_empty(),
                    PanelOp::OpenRerunFailed,
                    cx,
                ))
                .child(action_chip(
                    "pr-rerun-all",
                    format!("Rerun 全部 checks（{}）", all_plan.len()),
                    !busy && !all_plan.is_empty(),
                    PanelOp::OpenRerunAll,
                    cx,
                ))
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(muted)
                        .child("rerun 请求需确认后发送"),
                ),
        );
        if checks.check_runs.is_empty() {
            return section.child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("该 commit 没有 check runs / status checks"),
            );
        }
        let total = checks.check_runs.len();
        for (ix, run) in checks.check_runs.iter().take(PR_MAX_CHECK_ROWS).enumerate() {
            section = section.child(render_check_row(ix, run));
        }
        if total > PR_MAX_CHECK_ROWS {
            section = section.child(div().text_size(px(10.0)).text_color(muted).child(
                SharedString::from(format!(
                    "其余 {} 条 checks 未展开（共 {total} 条）",
                    total - PR_MAX_CHECK_ROWS
                )),
            ));
        }
        section
    }

    fn render_diff_area(&mut self, cx: &mut Context<Self>) -> gpui_kit::Div {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let Some(snapshot) = self.snapshot.clone() else {
            return v_flex().flex_1().min_h_0();
        };
        if snapshot.selected.is_none() {
            return v_flex().flex_1().min_h_0();
        }
        let weak = self.weak.clone();
        let diff = snapshot.diff.clone();
        let diff_loading = snapshot.diff_loading;
        let diff_error = snapshot.diff_error.clone();
        let mode_label = self
            .app_diff
            .as_ref()
            .map(|app| app.mode_label())
            .unwrap_or("Split");
        let diff_summary = match diff.as_ref() {
            Some(data) => {
                let additions: u64 = data.files.iter().map(|file| file.additions as u64).sum();
                let deletions: u64 = data.files.iter().map(|file| file.deletions as u64).sum();
                format!(
                    "PR Diff · {} 文件 · +{} -{} · patch {} 文件 / {} KiB{}",
                    data.files.len(),
                    additions,
                    deletions,
                    data.included_files,
                    data.patch_bytes / 1024,
                    if data.patch_truncated {
                        " · 已降级"
                    } else {
                        ""
                    }
                )
            }
            None if diff_loading => "PR Diff · 正在拉取文件列表与 patch…".to_string(),
            None => "PR Diff · 未加载".to_string(),
        };

        let toolbar = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(border)
            .text_size(px(11.0))
            .text_color(muted)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(SharedString::from(diff_summary)),
            )
            .child(
                Button::new("pr-diff-mode-toggle")
                    .label(if mode_label == "Split" {
                        "切到 Unified"
                    } else {
                        "切到 Split"
                    })
                    .on_click({
                        let weak = weak.clone();
                        move |_, _window, cx| {
                            weak.update(cx, |panel, cx| {
                                if let Some(app) = panel.app_diff.as_mut() {
                                    let mode = app.toggle_mode(cx);
                                    panel.notice =
                                        Some(SharedString::from(format!("已切换到 {mode:?} 视图")));
                                }
                                cx.notify();
                            })
                            .ok();
                        }
                    }),
            )
            .child(Button::new("pr-diff-expand").label("展开").on_click({
                let weak = weak.clone();
                move |_, _window, cx| {
                    weak.update(cx, |panel, cx| {
                        if let Some(app) = panel.app_diff.as_mut() {
                            app.expand_all(cx);
                            panel.notice = Some(SharedString::from("已展开全部上下文"));
                        }
                        cx.notify();
                    })
                    .ok();
                }
            }))
            .child(Button::new("pr-diff-collapse").label("折叠").on_click({
                let weak = weak.clone();
                move |_, _window, cx| {
                    weak.update(cx, |panel, cx| {
                        if let Some(app) = panel.app_diff.as_mut() {
                            app.collapse_all(cx);
                            panel.notice = Some(SharedString::from("已折叠上下文（默认 3 行）"));
                        }
                        cx.notify();
                    })
                    .ok();
                }
            }))
            .child(
                Button::new("pr-diff-prev-change")
                    .label("↑ 变更")
                    .on_click({
                        let weak = weak.clone();
                        move |_, _window, cx| {
                            weak.update(cx, |panel, cx| {
                                if let Some(app) = panel.app_diff.as_mut() {
                                    app.previous_change(cx);
                                }
                                cx.notify();
                            })
                            .ok();
                        }
                    }),
            )
            .child(
                Button::new("pr-diff-next-change")
                    .label("↓ 变更")
                    .on_click({
                        let weak = weak.clone();
                        move |_, _window, cx| {
                            weak.update(cx, |panel, cx| {
                                if let Some(app) = panel.app_diff.as_mut() {
                                    app.next_change(cx);
                                }
                                cx.notify();
                            })
                            .ok();
                        }
                    }),
            );

        let (file_pane, diff_pane) = if let Some(error) = &diff_error {
            (
                v_flex()
                    .size_full()
                    .p_2()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("PR diff 加载失败"),
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .p_3()
                    .text_size(px(12.0))
                    .text_color(rgb(0xcf222e))
                    .child(SharedString::from(error.clone())),
            )
        } else if let Some(data) = diff.as_ref() {
            let file_pane = if data.files.is_empty() {
                v_flex()
                    .size_full()
                    .p_2()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("该 PR 没有文件变更")
            } else {
                v_flex()
                    .size_full()
                    .min_h_0()
                    .child(div().flex_1().min_h_0().min_w_0().child(List::new(
                        self.file_list.as_ref().expect("pr file list exists"),
                    )))
            };
            let diff_pane: gpui_kit::Div = if let Some(parsed) = data.parsed.as_ref()
                && data.included_files > 0
            {
                let mut col = v_flex().size_full().min_h_0();
                if parsed.plain_lines {
                    col = col.child(
                        div()
                            .px_2()
                            .py_0p5()
                            .text_size(px(11.0))
                            .text_color(rgb(0xe5b445))
                            .child("含超长行（>20k 字符）→ 已降级为纯行 diff（无词级/语法高亮）"),
                    );
                }
                col.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .child(self.app_diff.as_ref().expect("app diff exists").render()),
                )
            } else if diff_loading {
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child("正在后台加载并解析 PR diff…")
            } else {
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .gap_1()
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child("没有可显示的 PR diff（二进制文件 / GitHub 未返回 patch / 超出上限）")
                    .when_some(data.notice.clone(), |el, notice| {
                        el.child(
                            div()
                                .text_size(px(11.0))
                                .text_color(muted)
                                .whitespace_normal()
                                .child(SharedString::from(notice)),
                        )
                    })
            };
            (file_pane, diff_pane)
        } else if diff_loading {
            (
                v_flex()
                    .size_full()
                    .p_2()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("正在拉取 PR 文件列表…"),
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child("正在后台加载并解析 PR diff…"),
            )
        } else {
            (
                v_flex()
                    .size_full()
                    .p_2()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("选择 PR 查看 diff"),
                v_flex().size_full(),
            )
        };

        let notice = self.notice.clone().or_else(|| {
            diff.as_ref()
                .and_then(|data| data.notice.clone())
                .map(SharedString::from)
        });
        let mut diff_col = v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .border_t_1()
            .border_color(border)
            .child(toolbar);
        if let Some(notice) = notice {
            diff_col = diff_col.child(
                div()
                    .w_full()
                    .px_2()
                    .py_0p5()
                    .border_b_1()
                    .border_color(border)
                    .text_size(px(10.0))
                    .text_color(rgb(0xe5b445))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(notice),
            );
        }
        diff_col.child(
            h_flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .items_stretch()
                .child(
                    div()
                        .w(px(PR_FILE_LIST_WIDTH))
                        .flex_none()
                        .h_full()
                        .border_r_1()
                        .border_color(border)
                        .overflow_hidden()
                        .child(file_pane),
                )
                .child(div().flex_1().h_full().min_h_0().min_w_0().child(diff_pane)),
        )
    }
}

impl BasePanel for PullRequestPanel {
    fn panel_name(&self) -> &'static str {
        PR_PANEL
    }
}

impl DockPanel for PullRequestPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if self.hub.is_some() {
            SharedString::from("GitHub PR")
        } else {
            SharedString::from("GitHub PR · 未连接仓库")
        }
    }
}

impl EventEmitter<PanelEvent> for PullRequestPanel {}

impl Focusable for PullRequestPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for PullRequestPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let border = cx.theme().border;
        let Some(hub) = self.hub.clone() else {
            return v_flex().size_full().text_color(foreground).child(
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(self.placeholder.clone()),
            );
        };
        let _ = hub;
        let ready = self
            .snapshot
            .as_ref()
            .is_some_and(|snap| matches!(snap.phase, PrPhase::Ready { .. }));
        let mut panel = v_flex()
            .size_full()
            .text_color(foreground)
            .child(self.render_header(cx));
        if self.dialog.is_some() {
            panel = panel.child(self.render_dialog(cx));
        }
        if ready {
            panel = if self.view_mode == PrViewMode::BranchCleanup {
                panel.child(self.render_cleanup_body(cx))
            } else {
                panel.child(self.render_body(cx))
            };
        } else {
            panel = panel.child(self.render_not_ready(cx));
        }
        let notice = self.notice.clone();
        let status = self.status.clone();
        panel.child(
            h_flex()
                .w_full()
                .px_2()
                .py_1()
                .gap_2()
                .border_t_1()
                .border_color(border)
                .text_size(px(11.0))
                .text_color(muted)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(status),
                )
                .when_some(notice, |el, notice| {
                    el.child(
                        div()
                            .flex_none()
                            .max_w(px(360.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(rgb(0xe5b445))
                            .child(notice),
                    )
                }),
        )
    }
}

// ---------------------------------------------------------------------------
// 辅助渲染 / 纯函数
// ---------------------------------------------------------------------------

fn spawn_pr_pump(window: &mut Window, cx: &mut Context<PullRequestPanel>) {
    cx.spawn_in(window, async move |this, cx| {
        loop {
            let busy = this.update_in(cx, |panel, window, cx| {
                let changed = panel.poll(cx);
                let auto = panel
                    .hub
                    .as_ref()
                    .is_some_and(|hub| hub.maybe_auto_refresh());
                if auto {
                    panel.poll(cx);
                }
                if changed || auto {
                    window.refresh();
                }
                panel.is_busy()
            });
            let busy = match busy {
                Ok(busy) => busy,
                Err(_) => return,
            };
            cx.background_executor()
                .timer(if busy { PR_POLL_BUSY } else { PR_POLL_IDLE })
                .await;
        }
    })
    .detach();
}

/// 过滤显示名。
pub fn filter_label(filter: PrFilter) -> &'static str {
    match filter {
        PrFilter::Open => "Open",
        PrFilter::Draft => "Draft",
        PrFilter::Merged => "Merged",
        PrFilter::Closed => "Closed",
    }
}

fn parse_hex_color(raw: Option<&str>) -> u32 {
    let Some(raw) = raw else {
        return 0x8b949e;
    };
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() == 6 && hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        u32::from_str_radix(hex, 16).unwrap_or(0x8b949e)
    } else {
        0x8b949e
    }
}

fn truncate_body(body: &str) -> String {
    const MAX_CHARS: usize = 2000;
    if body.chars().count() <= MAX_CHARS {
        body.to_string()
    } else {
        let mut out: String = body.chars().take(MAX_CHARS).collect();
        out.push_str("…（描述过长已截断）");
        out
    }
}

fn mergeability_label(detail: &PullRequestDetail) -> String {
    if detail.pull.is_merged() {
        return "已合并".to_string();
    }
    match detail.mergeable {
        Some(true) => match detail.mergeable_state.as_deref() {
            Some("clean") | Some("has_hooks") => "可合并（clean）".to_string(),
            Some("unstable") => "可合并（存在失败 checks）".to_string(),
            Some("blocked") => "不可合并（分支保护 / 待审）".to_string(),
            Some("dirty") => "不可合并（有冲突）".to_string(),
            Some("draft") => "Draft（不可合并）".to_string(),
            Some(other) => format!("可合并（{other}）"),
            None => "可合并".to_string(),
        },
        Some(false) => "不可合并（有冲突）".to_string(),
        None => match detail.mergeable_state.as_deref() {
            Some("unknown") | None => "合并状态未知/计算中".to_string(),
            Some(other) => format!("合并状态：{other}"),
        },
    }
}

fn check_state_label(state: CheckState) -> &'static str {
    if state == CheckState::Success {
        "passed"
    } else if state == CheckState::Failure || state.is_failure() {
        "failing"
    } else if state.is_pending() {
        "pending"
    } else {
        state.as_str()
    }
}

fn check_summary_color(state: CheckState) -> u32 {
    check_state_color_u32(state)
}

fn render_check_row(index: usize, run: &CheckRun) -> AnyElement {
    let state = run.state();
    let color: gpui_kit::Hsla = rgb(check_state_color_u32(state)).into();
    let url = run
        .html_url
        .clone()
        .or_else(|| run.details_url.clone())
        .filter(|url| !url.is_empty());
    let name = SharedString::from(run.name.clone());
    let state_text = SharedString::from(format!(
        "{} {}",
        check_icon(state),
        check_state_label(state)
    ));
    let row = h_flex()
        .w_full()
        .items_center()
        .gap_2()
        .px_1()
        .py_0p5()
        .rounded_sm()
        .text_size(px(11.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(name),
        )
        .child(div().flex_none().text_color(color).child(state_text));
    if let Some(url) = url {
        let id = SharedString::from(format!("pr-check-{index}"));
        let url_text = SharedString::from(url);
        return row
            .id(ElementId::Name(id))
            .test_support()
            .hover(|el| el.bg(rgb(0x1f2937)))
            .on_click(move |_event, _window, cx: &mut App| {
                cx.open_url(url_text.as_ref());
            })
            .child(div().flex_none().text_size(px(10.0)).child("↗"))
            .into_any_element();
    }
    row.into_any_element()
}

fn check_icon(state: CheckState) -> &'static str {
    if state == CheckState::Success {
        "✓"
    } else if state == CheckState::Failure || state.is_failure() {
        "✕"
    } else if state.is_pending() {
        "◌"
    } else {
        "•"
    }
}
