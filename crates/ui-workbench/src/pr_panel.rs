//! GitHub PR 只读面板（issue #66 / docs/plan.md §10.14 P1 核心）。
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
//! 数据层见 [`crate::github_pr`]：所有网络 IO 在后台线程，面板泵轮询
//! [`PrHub::snapshot`] 的 revision，有变化才 `cx.notify()`；本面板不包含任何
//! 评论 / 合并 / 创建 PR 等写操作。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use github::{CheckRun, CheckState, CheckStatus, PrFilter, PullRequest, PullRequestDetail};
use gpui_kit::component::button::Button;
use gpui_kit::component::dock::{BasePanel, DockArea, Panel as DockPanel, PanelEvent};
use gpui_kit::component::list::{List, ListState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, ElementId, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, WeakEntity,
    Window, div, px, rgb,
};

use crate::diff_view::AppDiff;
use crate::github_pr::{
    PrDiffData, PrHub, PrPhase, PrSnapshot, check_state_color_u32, format_updated_at, is_fork_pr,
    pr_base_label, pr_display_state, pr_head_label,
};
use crate::preferences::{SettingsGlobal, open_preferences};
use crate::virtual_list::{RowProvider, VirtualListDelegate, virtual_list_state};

/// Dock 面板名（持久化契约，冻结）。
pub const PR_PANEL: &str = "PullRequestPanel";
/// PR 列表行高（逻辑像素；虚拟 List 固定行高）。
pub const PR_ROW_HEIGHT: f32 = 46.0;
/// PR diff 文件列表行高。
pub const PR_FILE_ROW_HEIGHT: f32 = 24.0;
/// 左侧 PR 列表宽度 / diff 文件列表宽度。
const PR_LIST_WIDTH: f32 = 320.0;
const PR_FILE_LIST_WIDTH: f32 = 240.0;
/// 详情元数据区最大高度（超出滚动）。
const PR_META_MAX_HEIGHT: f32 = 238.0;
/// checks 条目最多直接渲染数（超过 100 行遵守虚拟化门禁：截断提示）。
const PR_MAX_CHECK_ROWS: usize = 100;
/// 面板泵轮询间隔：有请求在飞 30ms，空闲 250ms。
const PR_POLL_BUSY: Duration = Duration::from_millis(30);
const PR_POLL_IDLE: Duration = Duration::from_millis(250);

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
    /// 已装载到 AppDiff 的 diff Arc 指针（避免重复 set_parsed）。
    applied_diff_ptr: Option<usize>,
    app_diff: Option<AppDiff>,
    pr_list: Option<Entity<ListState<VirtualListDelegate<PrListRows>>>>,
    file_list: Option<Entity<ListState<VirtualListDelegate<PrFileRows>>>>,
    status: SharedString,
    notice: Option<SharedString>,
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
            applied_diff_ptr: None,
            app_diff: None,
            pr_list: None,
            file_list: None,
            status: SharedString::from("未连接仓库会话"),
            notice: None,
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
            applied_diff_ptr: None,
            app_diff,
            pr_list,
            file_list,
            status: SharedString::from("正在加载 GitHub PR…"),
            notice: None,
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
                        .child("在左侧列表或分支徽标中选择一个 PR 查看只读详情、checks 与 diff"),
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
        content = content.child(self.render_checks_section(&snapshot, muted));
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

    fn render_checks_section(&self, snapshot: &PrSnapshot, muted: gpui_kit::Hsla) -> gpui_kit::Div {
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
            SharedString::from("GitHub PR · 只读")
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
        if ready {
            panel = panel.child(self.render_body(cx));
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
