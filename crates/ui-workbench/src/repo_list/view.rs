//! 仓库列表面板（issue #87 / docs/plan.md §10.2 UI 部分）：
//! 左 dock 「仓库列表」标签页的真实内容实现。
//!
//! - 多 Workspace 根：添加目录（输入路径或内置目录浏览器）、移除根；
//! - 虚拟列表（[`crate::virtual_list`] R3 纪律）：行 = 分组头 / 仓库行，
//!   固定行高 [`REPO_LIST_ROW_HEIGHT`]；1,000+ 仓库只渲染可视行；
//! - 仓库行：名称、相对路径、分支、ahead/behind、dirty 数 chips；
//!   worktree/bare 标注与 submodule 关联（submodule 不进主列表）；
//! - 过滤（名称 / 路径）、按目录分组、排序（名称 / 路径 / 状态）；
//! - 右键菜单：打开为全视图（真实打开 workbench 标签）/ 打开为分列
//!   （#50：真实加入 workbench 分列视图并聚焦该列）/ 从 Workspace 移除；
//! - 数据经 [`WorkspaceHub`] 后台扫描 + 缓存 + watcher 2s 防抖增量重扫 +
//!   轻量状态限频并发加载；UI 泵仅按 revision 拉快照，不阻塞 UI。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::{List, ListState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, WeakEntity,
    Window, div, px, rgb,
};
use workspace_scan::RepoKind;

use crate::repo_list::hub::{RemoveRepoOutcome, RootScanPhase, WorkspaceHub, WorkspaceSnapshot};
use crate::repo_list::model::{
    GroupRow, REPO_LIST_ROW_HEIGHT, RepoEntry, RepoListOptions, RepoListRow, RepoRowAction,
    RepoSort, RepoStatusPhase, WorkspaceStore, build_repo_projection, normalize_absolute_path,
    path_key, row_element_id, workspace_name,
};
use crate::virtual_list::{RowProvider, VirtualListDelegate, virtual_list_state};
use crate::workbench::{
    open_repo_in_columns, open_repo_in_columns_with_window, open_repo_in_workbench,
    open_repo_in_workbench_with_window,
};

/// 面板名（持久化契约，冻结）。
pub const REPO_LIST_PANEL: &str = "RepoListPanel";
/// 面板内虚拟列表行高（含 ListItem 默认 padding 前的内层高度 32 + 上下 8）。
const INNER_ROW_HEIGHT: f32 = REPO_LIST_ROW_HEIGHT - 8.0;
/// 目录浏览器一次展示的最多子目录数（其余提示输入路径；避免面板内非虚拟大列表）。
const BROWSE_DIR_LIMIT: usize = 8;
/// UI 泵轮询间隔（忙 = 扫描/状态加载中；空闲降低频率）。
const PUMP_BUSY: Duration = Duration::from_millis(16);
const PUMP_IDLE: Duration = Duration::from_millis(200);

/// 全局共享 WorkspaceHub（main / 测试注入；面板共享同一 watcher 与缓存状态）。
#[derive(Default)]
pub struct WorkspaceHubGlobal {
    pub hub: Option<Arc<WorkspaceHub>>,
}

impl gpui_kit::Global for WorkspaceHubGlobal {}

/// 安装全局 WorkspaceHub。
pub fn install_workspace_hub(cx: &mut App, hub: Arc<WorkspaceHub>) {
    cx.set_global(WorkspaceHubGlobal { hub: Some(hub) });
}

/// 启动时自动切到「仓库列表」标签页（CLI 传入 `--workspace-root` 时使用，
/// 真机演示/截图与首次使用更直观）。
#[derive(Default)]
pub struct RepoListAutoFocus;

impl gpui_kit::Global for RepoListAutoFocus {}

fn hub_from_global(cx: &mut App) -> Arc<WorkspaceHub> {
    if let Some(hub) = cx
        .try_global::<WorkspaceHubGlobal>()
        .and_then(|global| global.hub.clone())
    {
        hub.start();
        return hub;
    }
    let state_dir =
        std::env::temp_dir().join(format!("bosk-repo-list-default-{}", std::process::id()));
    let hub = WorkspaceHub::new(state_dir);
    hub.start();
    cx.set_global(WorkspaceHubGlobal {
        hub: Some(Arc::clone(&hub)),
    });
    hub
}

// ---------------------------------------------------------------------------
// panel wrapper (Dock panel)
// ---------------------------------------------------------------------------

/// 仓库列表面板（左 dock 标签页；与 Sidebar 并列）。
pub struct RepoListPanel {
    focus: FocusHandle,
    view: RepoListView,
}

impl RepoListPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hub = hub_from_global(cx);
        Self::with_hub(hub, window, cx)
    }

    pub fn with_hub(hub: Arc<WorkspaceHub>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        hub.start();
        let shared = Arc::new(Mutex::new(RepoListShared {
            rows: Arc::new(Vec::new()),
            query: String::new(),
            selected_row: None,
        }));
        let rendered = Arc::new(AtomicU64::new(0));
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("过滤仓库（名称 / 路径）…"));
        let add_root_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("输入或粘贴目录路径，然后点击「添加」")
        });
        let weak_panel = cx.weak_entity();
        let input_subscription = cx.subscribe_in(
            &input,
            window,
            |this, state, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = state.read(cx).value().to_string();
                    this.view.set_filter(query, cx);
                }
            },
        );
        let rows = RepoListRows {
            shared: Arc::clone(&shared),
            weak_panel: weak_panel.clone(),
            rendered: Arc::clone(&rendered),
        };
        let list = virtual_list_state(rows, window, cx);

        let initial_browse = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let initial_browse = normalize_absolute_path(&initial_browse);
        let (browse_dirs, browse_total) = read_subdirs(&initial_browse, BROWSE_DIR_LIMIT);

        let mut view = RepoListView {
            hub,
            shared,
            list,
            input,
            add_root_input,
            entries: Vec::new(),
            snapshot: WorkspaceSnapshot::default(),
            seen_revision: u64::MAX,
            query: String::new(),
            sort: RepoSort::Name,
            group_by_dir: false,
            matched: 0,
            total: 0,
            group_count: 0,
            show_add_root: false,
            browse_path: initial_browse,
            browse_dirs,
            browse_total,
            notice: None,
            status_text: SharedString::from("加载中…"),
            rendered,
            _input_subscription: input_subscription,
        };
        view.poll_hub(cx);
        spawn_repo_list_pump(cx);
        Self { focus, view }
    }

    pub fn repo_list_view(&self) -> &RepoListView {
        &self.view
    }

    pub fn repo_list_view_mut(&mut self) -> &mut RepoListView {
        &mut self.view
    }
}

impl BasePanel for RepoListPanel {
    fn panel_name(&self) -> &'static str {
        REPO_LIST_PANEL
    }
}

impl DockPanel for RepoListPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        SharedString::from("仓库列表")
    }
}

impl EventEmitter<PanelEvent> for RepoListPanel {}

impl Focusable for RepoListPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for RepoListPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.view.render(cx)
    }
}

// ---------------------------------------------------------------------------
// virtual list row source
// ---------------------------------------------------------------------------

struct RepoListShared {
    rows: Arc<Vec<RepoListRow>>,
    query: String,
    selected_row: Option<usize>,
}

/// 虚拟列表行数据源：render_row 只对可视行调用（R3）。
pub struct RepoListRows {
    shared: Arc<Mutex<RepoListShared>>,
    weak_panel: WeakEntity<RepoListPanel>,
    rendered: Arc<AtomicU64>,
}

impl RowProvider for RepoListRows {
    fn rows(&self, _cx: &App) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .rows
            .len()
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        self.rendered.fetch_add(1, Ordering::Relaxed);
        let (row_data, query) = {
            let shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (shared.rows.get(row).cloned(), shared.query.clone())
        };
        match row_data {
            Some(RepoListRow::Group(group)) => render_group_row(row, &group, cx),
            Some(RepoListRow::Repo(entry)) => {
                render_repo_row(row, &entry, &self.weak_panel, &query, cx)
            }
            None => div().h(px(INNER_ROW_HEIGHT)).w_full().into_any_element(),
        }
    }

    fn selected_row(&self) -> Option<usize> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .selected_row
    }

    fn on_selected(&mut self, row: Option<usize>) {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .selected_row = row;
    }
}

fn chip(label: impl Into<SharedString>, color: gpui_kit::Hsla) -> gpui_kit::Div {
    div()
        .flex_none()
        .px_1()
        .rounded_sm()
        .bg(color.opacity(0.16))
        .text_color(color)
        .text_size(px(10.0))
        .child(label.into())
}

fn render_group_row(row: usize, group: &GroupRow, cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .id(ElementId::Name(SharedString::from(row_element_id(row))))
        .test_support()
        .h(px(INNER_ROW_HEIGHT))
        .w_full()
        .justify_center()
        .px_1()
        .bg(rgb(0x161b22))
        .border_b_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .w_full()
                .items_center()
                .gap_1()
                .text_size(px(10.5))
                .text_color(theme.muted_foreground)
                .child(div().flex_none().child("▾"))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(SharedString::from(group.label.clone())),
                )
                .child(
                    div()
                        .flex_none()
                        .child(SharedString::from(format!("({})", group.count))),
                ),
        )
        .into_any_element()
}

fn render_repo_row(
    row: usize,
    entry: &RepoEntry,
    weak_panel: &WeakEntity<RepoListPanel>,
    query: &str,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let foreground = theme.foreground;
    let muted = theme.muted_foreground;
    let border = theme.border;

    let name_color =
        if !query.is_empty() && entry.name.to_lowercase().contains(&query.to_lowercase()) {
            rgb(0x9ecbff).into()
        } else {
            foreground
        };
    let mut top = h_flex().w_full().h(px(18.0)).items_center().gap_1().child(
        div()
            .flex_none()
            .max_w(px(160.0))
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .text_size(px(12.0))
            .text_color(name_color)
            .child(SharedString::from(entry.name.clone())),
    );
    if entry.kind == RepoKind::Worktree {
        top = top.child(chip("worktree", rgb(0x9a6ee8).into()));
    }
    if entry.is_bare {
        top = top.child(chip("bare", rgb(0x9a6ee8).into()));
    }
    match entry.status.phase {
        RepoStatusPhase::Disabled => {}
        RepoStatusPhase::Pending | RepoStatusPhase::Loading => {
            top = top.child(chip("状态…", muted));
        }
        RepoStatusPhase::Error => {
            top = top.child(chip("状态错误", rgb(0xef6e5e).into()));
        }
        RepoStatusPhase::Ready => {
            top = top.child(chip(
                entry.status.branch_label(),
                if entry.status.detached {
                    rgb(0xe5b445).into()
                } else {
                    rgb(0x4c8bf5).into()
                },
            ));
            if let (Some(ahead), Some(behind)) = (entry.status.ahead, entry.status.behind) {
                top = top.child(chip(
                    format!("↑{ahead} ↓{behind}"),
                    if ahead > 0 || behind > 0 {
                        rgb(0x2fbf71).into()
                    } else {
                        muted
                    },
                ));
            }
            if let Some(dirty) = entry.status.dirty {
                top = top.child(chip(
                    format!("dirty {dirty}"),
                    if dirty > 0 {
                        rgb(0xe5b445).into()
                    } else {
                        muted
                    },
                ));
            }
        }
    }

    let mut bottom = h_flex().w_full().h(px(14.0)).items_center().gap_1().child(
        div()
            .flex_none()
            .max_w(px(120.0))
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .text_size(px(10.0))
            .text_color(muted)
            .child(SharedString::from(entry.rel_path_display.clone())),
    );
    if let Some(main) = &entry.worktree_of {
        let main_name = workspace_name(main);
        bottom = bottom.child(
            div()
                .flex_none()
                .max_w(px(120.0))
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_size(px(10.0))
                .text_color(rgb(0x9a6ee8))
                .child(SharedString::from(format!("↳ {main_name}"))),
        );
    }
    if !entry.submodules.is_empty() {
        let paths = entry.submodules.join(", ");
        bottom = bottom
            .child(chip(
                format!("sub ×{}", entry.submodules.len()),
                rgb(0x9a6ee8).into(),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(10.0))
                    .text_color(muted)
                    .child(SharedString::from(paths)),
            );
    } else if entry.status.phase == RepoStatusPhase::Error
        && let Some(error) = &entry.status.error
    {
        bottom = bottom.child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_size(px(10.0))
                .text_color(rgb(0xef6e5e))
                .child(SharedString::from(error.clone())),
        );
    }

    let accessible = entry.accessible_label();
    let menu_entry = entry.clone();
    let weak_menu = weak_panel.clone();
    let row_id = SharedString::from(row_element_id(row));
    let menu_query = query.to_string();
    v_flex()
        .id(ElementId::Name(row_id))
        .test_support()
        .aria_label(SharedString::from(accessible))
        .h(px(INNER_ROW_HEIGHT))
        .w_full()
        .justify_center()
        .gap_0()
        .px_1()
        .border_b_1()
        .border_color(border)
        .hover(|el| el.bg(rgb(0x1f2937)))
        .child(top)
        .child(bottom)
        .context_menu(move |menu, _window, _cx| {
            let _ = &menu_query;
            let weak_full = weak_menu.clone();
            let path_full = menu_entry.path.clone();
            let weak_split = weak_menu.clone();
            let path_split = menu_entry.path.clone();
            let weak_remove = weak_menu.clone();
            let path_remove = menu_entry.path.clone();
            menu.item(
                PopupMenuItem::new(RepoRowAction::OpenFullView.label()).on_click(
                    move |_, window, cx| {
                        if let Some(panel) = weak_full.upgrade() {
                            panel.update(cx, |panel, cx| {
                                panel
                                    .repo_list_view_mut()
                                    .apply_action_for_path_with_window(
                                        &path_full,
                                        RepoRowAction::OpenFullView,
                                        window,
                                        cx,
                                    );
                            });
                        }
                    },
                ),
            )
            .item(
                PopupMenuItem::new(RepoRowAction::OpenSplit.label()).on_click(
                    move |_, window, cx| {
                        if let Some(panel) = weak_split.upgrade() {
                            panel.update(cx, |panel, cx| {
                                panel
                                    .repo_list_view_mut()
                                    .apply_action_for_path_with_window(
                                        &path_split,
                                        RepoRowAction::OpenSplit,
                                        window,
                                        cx,
                                    );
                            });
                        }
                    },
                ),
            )
            .separator()
            .item(
                PopupMenuItem::new(RepoRowAction::RemoveFromWorkspace.label()).on_click(
                    move |_, window, cx| {
                        if let Some(panel) = weak_remove.upgrade() {
                            panel.update(cx, |panel, cx| {
                                panel
                                    .repo_list_view_mut()
                                    .apply_action_for_path_with_window(
                                        &path_remove,
                                        RepoRowAction::RemoveFromWorkspace,
                                        window,
                                        cx,
                                    );
                            });
                        }
                    },
                ),
            )
        })
        .into_any_element()
}

// ---------------------------------------------------------------------------
// view state + actions
// ---------------------------------------------------------------------------

/// 仓库列表视图（测试与渲染共用的核心状态）。
pub struct RepoListView {
    hub: Arc<WorkspaceHub>,
    shared: Arc<Mutex<RepoListShared>>,
    list: Entity<ListState<VirtualListDelegate<RepoListRows>>>,
    input: Entity<InputState>,
    add_root_input: Entity<InputState>,
    entries: Vec<RepoEntry>,
    snapshot: WorkspaceSnapshot,
    seen_revision: u64,
    query: String,
    sort: RepoSort,
    group_by_dir: bool,
    matched: usize,
    total: usize,
    group_count: usize,
    show_add_root: bool,
    browse_path: PathBuf,
    browse_dirs: Vec<PathBuf>,
    browse_total: usize,
    notice: Option<SharedString>,
    status_text: SharedString,
    rendered: Arc<AtomicU64>,
    _input_subscription: Subscription,
}

impl RepoListView {
    pub fn hub(&self) -> &Arc<WorkspaceHub> {
        &self.hub
    }

    pub fn input(&self) -> &Entity<InputState> {
        &self.input
    }

    pub fn add_root_input(&self) -> &Entity<InputState> {
        &self.add_root_input
    }

    pub fn list(&self) -> &Entity<ListState<VirtualListDelegate<RepoListRows>>> {
        &self.list
    }

    pub fn snapshot(&self) -> &WorkspaceSnapshot {
        &self.snapshot
    }

    pub fn entries(&self) -> &[RepoEntry] {
        &self.entries
    }

    pub fn rows(&self) -> Vec<RepoListRow> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .rows
            .as_ref()
            .clone()
    }

    pub fn row_at(&self, index: usize) -> Option<RepoListRow> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .rows
            .get(index)
            .cloned()
    }

    pub fn row_count(&self) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .rows
            .len()
    }

    /// 查找某仓库路径当前的仓库行下标（测试/右键菜单定位用）。
    pub fn row_index_of(&self, path: &Path) -> Option<usize> {
        let key = path_key(path);
        let shared = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        shared.rows.iter().position(|row| match row {
            RepoListRow::Repo(entry) => path_key(&entry.path) == key,
            RepoListRow::Group(_) => false,
        })
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn sort(&self) -> RepoSort {
        self.sort
    }

    pub fn group_by_dir(&self) -> bool {
        self.group_by_dir
    }

    pub fn matched(&self) -> usize {
        self.matched
    }

    pub fn total(&self) -> usize {
        self.total
    }

    pub fn group_count(&self) -> usize {
        self.group_count
    }

    pub fn notice(&self) -> Option<&SharedString> {
        self.notice.as_ref()
    }

    pub fn status_text(&self) -> &SharedString {
        &self.status_text
    }

    pub fn show_add_root(&self) -> bool {
        self.show_add_root
    }

    pub fn browse_path(&self) -> &Path {
        &self.browse_path
    }

    pub fn browse_dirs(&self) -> &[PathBuf] {
        &self.browse_dirs
    }

    pub fn rendered_rows(&self) -> u64 {
        self.rendered.load(Ordering::Relaxed)
    }

    pub fn is_busy(&self) -> bool {
        self.snapshot.is_busy()
    }

    /// 消费 WorkspaceHub 最新快照（revision 变化才重建行）；返回是否有变化。
    pub fn poll_hub(&mut self, cx: &mut Context<RepoListPanel>) -> bool {
        let revision = self.hub.revision();
        if revision == self.seen_revision && self.seen_revision != u64::MAX {
            return false;
        }
        let snapshot = self.hub.snapshot();
        self.seen_revision = snapshot.revision;
        self.entries = snapshot.entries();
        self.snapshot = snapshot;
        self.rebuild_rows(cx);
        self.refresh_status_text();
        cx.notify();
        true
    }

    fn rebuild_rows(&mut self, cx: &mut Context<RepoListPanel>) {
        let projection = build_repo_projection(
            &self.entries,
            &RepoListOptions {
                query: self.query.clone(),
                group_by_dir: self.group_by_dir,
                sort: self.sort,
            },
        );
        self.matched = projection.matched_repos;
        self.total = projection.total_repos;
        self.group_count = projection.group_count;
        {
            let mut shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            shared.rows = Arc::new(projection.rows);
            shared.query = self.query.clone();
            if let Some(selected) = shared.selected_row
                && selected >= shared.rows.len()
            {
                shared.selected_row = None;
            }
        }
        self.list.update(cx, |_, cx| cx.notify());
    }

    fn refresh_status_text(&mut self) {
        let root_count = self.snapshot.roots.len();
        let mut text = format!("Workspace {root_count} · 仓库 {}", self.total);
        if !self.query.is_empty() {
            text.push_str(&format!(" · 显示 {}", self.matched));
        }
        if self.snapshot.scanning {
            text.push_str(" · 扫描中…");
        }
        let status_loaded = self
            .entries
            .iter()
            .filter(|entry| entry.status.phase == RepoStatusPhase::Ready)
            .count();
        if self.snapshot.statuses_pending > 0 || self.snapshot.status_running {
            text.push_str(&format!(" · 状态 {status_loaded}/{}", self.entries.len()));
        }
        for root in &self.snapshot.roots {
            if let Some(diff) = root.last_diff
                && !diff.is_empty()
            {
                text.push_str(&format!(" · 重扫 {}", diff.summary_text()));
                break;
            }
        }
        if let Some(root) = self
            .snapshot
            .roots
            .iter()
            .find(|root| matches!(root.phase, RootScanPhase::Error(_)) || root.error.is_some())
            && let Some(error) = root.error.as_ref().or(match &root.phase {
                RootScanPhase::Error(message) => Some(message),
                _ => None,
            })
        {
            text.push_str(&format!(" · 扫描错误：{error}"));
        }
        if let Some(notice) = &self.notice {
            text.push_str(" · ");
            text.push_str(notice.as_ref());
        }
        self.status_text = SharedString::from(text);
    }

    /// 设置过滤查询（名称 / 路径）。
    pub fn set_filter(&mut self, query: impl Into<String>, cx: &mut Context<RepoListPanel>) {
        let query = query.into().trim().to_string();
        if self.query == query {
            return;
        }
        self.query = query;
        self.rebuild_rows(cx);
        self.refresh_status_text();
        cx.notify();
    }

    pub fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<RepoListPanel>) {
        self.input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        self.set_filter(String::new(), cx);
    }

    pub fn set_sort(&mut self, sort: RepoSort, cx: &mut Context<RepoListPanel>) {
        if self.sort == sort {
            return;
        }
        self.sort = sort;
        self.rebuild_rows(cx);
        self.refresh_status_text();
        self.notice = Some(SharedString::from(format!("排序：{}", sort.label())));
        self.refresh_status_text();
        cx.notify();
    }

    pub fn cycle_sort(&mut self, cx: &mut Context<RepoListPanel>) {
        self.set_sort(self.sort.next(), cx);
    }

    pub fn set_group_by_dir(&mut self, enabled: bool, cx: &mut Context<RepoListPanel>) {
        if self.group_by_dir == enabled {
            return;
        }
        self.group_by_dir = enabled;
        self.rebuild_rows(cx);
        self.refresh_status_text();
        cx.notify();
    }

    pub fn toggle_group_by_dir(&mut self, cx: &mut Context<RepoListPanel>) {
        let enabled = !self.group_by_dir;
        self.set_group_by_dir(enabled, cx);
        self.notice = Some(SharedString::from(if enabled {
            "按目录分组：开"
        } else {
            "按目录分组：关"
        }));
        self.refresh_status_text();
        cx.notify();
    }

    /// 添加 Workspace 根（真实目录）。成功返回 Ok(true=新增, false=已存在)。
    pub fn add_root(
        &mut self,
        root: impl AsRef<Path>,
        cx: &mut Context<RepoListPanel>,
    ) -> Result<bool, String> {
        let root = normalize_absolute_path(root.as_ref());
        let name = workspace_name(&root);
        match self.hub.add_root(&root) {
            Ok(true) => {
                self.show_add_root = false;
                self.notice = Some(SharedString::from(format!(
                    "已添加 Workspace：{name}（后台扫描中…）"
                )));
                self.poll_hub(cx);
                self.refresh_status_text();
                cx.notify();
                Ok(true)
            }
            Ok(false) => {
                self.notice = Some(SharedString::from(format!("Workspace 已存在：{name}")));
                self.refresh_status_text();
                cx.notify();
                Ok(false)
            }
            Err(err) => {
                self.notice = Some(SharedString::from(format!("添加失败：{err}")));
                self.refresh_status_text();
                cx.notify();
                Err(err)
            }
        }
    }

    pub fn remove_root(&mut self, root: &Path, cx: &mut Context<RepoListPanel>) -> bool {
        let removed = self.hub.remove_root(root);
        if removed {
            self.notice = Some(SharedString::from(format!(
                "已移除 Workspace：{}",
                workspace_name(root)
            )));
            self.poll_hub(cx);
        }
        self.refresh_status_text();
        cx.notify();
        removed
    }

    /// 手动刷新全部根（立即重扫 + 强制刷新状态）。
    pub fn refresh_all(&mut self, cx: &mut Context<RepoListPanel>) {
        if self.snapshot.roots.is_empty() {
            self.notice = Some(SharedString::from("尚未添加 Workspace 根目录"));
            self.refresh_status_text();
            cx.notify();
            return;
        }
        self.notice = Some(SharedString::from("正在刷新仓库列表与状态…"));
        self.hub.refresh_all(true);
        self.poll_hub(cx);
        self.refresh_status_text();
        cx.notify();
    }

    pub fn toggle_add_root_panel(&mut self, cx: &mut Context<RepoListPanel>) {
        self.show_add_root = !self.show_add_root;
        if self.show_add_root {
            let dir = if self.browse_path.is_dir() {
                self.browse_path.clone()
            } else if let Some(root) = self.snapshot.roots.first() {
                root.path.clone()
            } else {
                self.browse_path.clone()
            };
            self.browse_to(dir, cx);
        }
        cx.notify();
    }

    pub fn close_add_root_panel(&mut self, cx: &mut Context<RepoListPanel>) {
        self.show_add_root = false;
        cx.notify();
    }

    pub fn browse_to(&mut self, path: impl AsRef<Path>, cx: &mut Context<RepoListPanel>) {
        let path = normalize_absolute_path(path.as_ref());
        let (dirs, total) = read_subdirs(&path, BROWSE_DIR_LIMIT);
        self.browse_path = path;
        self.browse_dirs = dirs;
        self.browse_total = total;
        cx.notify();
    }

    pub fn browse_up(&mut self, cx: &mut Context<RepoListPanel>) {
        if let Some(parent) = self.browse_path.parent() {
            let parent = parent.to_path_buf();
            self.browse_to(parent, cx);
        }
    }

    pub fn browse_enter(&mut self, index: usize, cx: &mut Context<RepoListPanel>) {
        if let Some(dir) = self.browse_dirs.get(index).cloned() {
            self.browse_to(dir, cx);
        }
    }

    pub fn confirm_browse_selection(
        &mut self,
        cx: &mut Context<RepoListPanel>,
    ) -> Result<bool, String> {
        let path = self.browse_path.clone();
        self.add_root(path, cx)
    }

    pub fn confirm_add_root_input(
        &mut self,
        cx: &mut Context<RepoListPanel>,
    ) -> Result<bool, String> {
        let text = self.add_root_input.read(cx).value().trim().to_string();
        if text.is_empty() {
            self.notice = Some(SharedString::from("请输入目录路径"));
            self.refresh_status_text();
            cx.notify();
            return Err("empty path".to_string());
        }
        self.add_root(PathBuf::from(text), cx)
    }

    /// 执行右键菜单动作（按仓库路径定位当前行）。
    pub fn apply_action_for_path(
        &mut self,
        path: &Path,
        action: RepoRowAction,
        cx: &mut Context<RepoListPanel>,
    ) -> bool {
        self.apply_action_inner(path, action, None, cx)
    }

    /// 带窗口上下文的右键动作（菜单点击回调内使用；打开为全视图可立即
    /// 更新 workbench 标签，不依赖窗口更新栈外的 `update_in`）。
    pub fn apply_action_for_path_with_window(
        &mut self,
        path: &Path,
        action: RepoRowAction,
        window: &mut Window,
        cx: &mut Context<RepoListPanel>,
    ) -> bool {
        self.apply_action_inner(path, action, Some(window), cx)
    }

    fn apply_action_inner(
        &mut self,
        path: &Path,
        action: RepoRowAction,
        window: Option<&mut Window>,
        cx: &mut Context<RepoListPanel>,
    ) -> bool {
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| path_key(&entry.path) == path_key(path))
            .cloned()
        else {
            self.notice = Some(SharedString::from("该仓库已不在列表中"));
            self.refresh_status_text();
            cx.notify();
            return false;
        };
        match action {
            RepoRowAction::OpenSplit => {
                let opened = match window {
                    Some(window) => {
                        open_repo_in_columns_with_window(entry.path.clone(), window, cx)
                    }
                    None => open_repo_in_columns(entry.path.clone(), cx),
                };
                self.notice = Some(SharedString::from(if opened {
                    format!("已加入分列视图：{}", entry.path.display())
                } else {
                    format!(
                        "未找到可用的 workbench 窗口，无法加入分列：{}",
                        entry.path.display()
                    )
                }));
                self.refresh_status_text();
                cx.notify();
                opened
            }
            RepoRowAction::OpenFullView => {
                let opened = match window {
                    Some(window) => {
                        open_repo_in_workbench_with_window(entry.path.clone(), window, cx)
                    }
                    None => open_repo_in_workbench(entry.path.clone(), cx),
                };
                self.notice = Some(SharedString::from(if opened {
                    format!("已在 workbench 打开标签：{}", entry.path.display())
                } else {
                    format!(
                        "未找到可用的 workbench 窗口，无法打开标签：{}",
                        entry.path.display()
                    )
                }));
                self.refresh_status_text();
                cx.notify();
                opened
            }
            RepoRowAction::RemoveFromWorkspace => {
                let outcome = self.hub.remove_repo(&entry.path);
                match outcome {
                    RemoveRepoOutcome::RemovedRoot => {
                        self.notice = Some(SharedString::from(format!(
                            "已从 Workspace 移除根：{}",
                            entry.name
                        )));
                    }
                    RemoveRepoOutcome::Excluded => {
                        self.notice = Some(SharedString::from(format!(
                            "已从 Workspace 移除：{}（不删除磁盘目录）",
                            entry.name
                        )));
                    }
                    RemoveRepoOutcome::NotFound => {
                        self.notice = Some(SharedString::from(format!(
                            "未找到要移除的仓库：{}",
                            entry.name
                        )));
                    }
                }
                self.poll_hub(cx);
                self.refresh_status_text();
                cx.notify();
                true
            }
        }
    }

    pub fn apply_action_for_row(
        &mut self,
        row_index: usize,
        action: RepoRowAction,
        cx: &mut Context<RepoListPanel>,
    ) -> bool {
        let Some(RepoListRow::Repo(entry)) = self.row_at(row_index) else {
            return false;
        };
        let path = entry.path.clone();
        self.apply_action_for_path(&path, action, cx)
    }

    // -----------------------------------------------------------------------
    // rendering
    // -----------------------------------------------------------------------

    pub fn render(&mut self, cx: &mut Context<RepoListPanel>) -> gpui_kit::Div {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let border_color = border;

        let toolbar = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_1()
            .items_center()
            .border_b_1()
            .border_color(border_color)
            .child(toolbar_button(
                "repo-list-add-root",
                "＋ 添加 Workspace",
                cx,
                |this, cx| this.toggle_add_root_panel(cx),
            ))
            .child(toolbar_button(
                "repo-list-refresh",
                "刷新",
                cx,
                |this, cx| this.refresh_all(cx),
            ))
            .child(div().flex_1())
            .child(toolbar_button(
                "repo-list-group-toggle",
                if self.group_by_dir {
                    "分组:开"
                } else {
                    "分组:关"
                },
                cx,
                |this, cx| this.toggle_group_by_dir(cx),
            ))
            .child(toolbar_button(
                "repo-list-sort",
                format!("排序:{}", self.sort.label()),
                cx,
                |this, cx| this.cycle_sort(cx),
            ));

        let filter_row = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_1()
            .items_center()
            .border_b_1()
            .border_color(border_color)
            .child(div().flex_1().min_w_0().child(Input::new(&self.input)))
            .child(
                div()
                    .id(ElementId::Name(SharedString::from(
                        "repo-list-clear-filter",
                    )))
                    .test_support()
                    .flex_none()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(border_color)
                    .text_size(px(11.0))
                    .text_color(muted)
                    .hover(|el| el.bg(rgb(0x1f2937)).text_color(foreground))
                    .on_click(cx.listener(|this, _event, window, cx| {
                        this.repo_list_view_mut().clear_filter(window, cx);
                    }))
                    .child("清空"),
            );

        let mut column = v_flex()
            .size_full()
            .text_color(foreground)
            .child(toolbar)
            .child(filter_row);

        if self.show_add_root {
            column = column.child(self.render_add_root_panel(cx));
        }

        column = column.child(
            div()
                .id(ElementId::Name(SharedString::from("repo-list-status-text")))
                .test_support()
                .w_full()
                .px_2()
                .py_0p5()
                .border_b_1()
                .border_color(border_color)
                .text_size(px(10.5))
                .text_color(muted)
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .aria_label(self.status_text.clone())
                .child(self.status_text.clone()),
        );

        let body: AnyElement = if self.snapshot.roots.is_empty() {
            placeholder_text(
                "尚未添加 Workspace 根目录。点击「＋ 添加 Workspace」选择目录后自动扫描 Git 仓库。",
                muted,
            )
        } else if self.row_count() == 0 {
            if !self.query.is_empty() {
                placeholder_text(format!("没有匹配「{}」的仓库", self.query), muted)
            } else if self.snapshot.scanning {
                placeholder_text("正在扫描 Workspace 目录…", muted)
            } else {
                placeholder_text(
                    "未发现 Git 仓库（submodule 与 bare 依扫描配置处理；可在右下「刷新」重试）",
                    muted,
                )
            }
        } else {
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(List::new(&self.list))
                .into_any_element()
        };
        column.child(body)
    }

    fn render_add_root_panel(&self, cx: &mut Context<RepoListPanel>) -> gpui_kit::Div {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let mut panel = v_flex()
            .w_full()
            .px_2()
            .py_2()
            .gap_1()
            .bg(rgb(0x161b22))
            .border_b_1()
            .border_color(border)
            .text_size(px(11.0))
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.add_root_input)),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from("repo-list-add-confirm")))
                            .test_support()
                            .flex_none()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(border)
                            .text_color(foreground)
                            .hover(|el| el.bg(rgb(0x1f2937)))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                let _ = this.repo_list_view_mut().confirm_add_root_input(cx);
                            }))
                            .child("添加"),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(muted)
                            .child(SharedString::from(format!(
                                "目录：{}",
                                self.browse_path.display()
                            ))),
                    )
                    .child(small_button(
                        "repo-list-browse-up",
                        "上一级",
                        cx,
                        |this, cx| this.browse_up(cx),
                    ))
                    .child(small_button(
                        "repo-list-browse-select",
                        "选择当前目录",
                        cx,
                        |this, cx| {
                            let _ = this.confirm_browse_selection(cx);
                        },
                    ))
                    .child(small_button(
                        "repo-list-add-close",
                        "关闭",
                        cx,
                        |this, cx| this.close_add_root_panel(cx),
                    )),
            );
        for (index, dir) in self.browse_dirs.iter().enumerate() {
            let name = dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| dir.display().to_string());
            let id = SharedString::from(format!("repo-list-browse-dir-{index}"));
            panel = panel.child(
                div()
                    .id(ElementId::Name(id))
                    .test_support()
                    .w_full()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(rgb(0x9ecbff))
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.repo_list_view_mut().browse_enter(index, cx);
                    }))
                    .child(SharedString::from(format!("▸ {name}"))),
            );
        }
        if self.browse_total > self.browse_dirs.len() {
            panel = panel.child(div().text_size(px(10.0)).text_color(muted).child(
                SharedString::from(format!(
                    "… 另有 {} 个目录（可直接输入路径）",
                    self.browse_total - self.browse_dirs.len()
                )),
            ));
        }
        panel
    }
}

fn toolbar_button(
    id: &'static str,
    label: impl Into<SharedString>,
    cx: &mut Context<RepoListPanel>,
    on_click: impl Fn(&mut RepoListView, &mut Context<RepoListPanel>) + 'static,
) -> AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let foreground = cx.theme().foreground;
    let label: SharedString = label.into();
    let on_click = std::rc::Rc::new(on_click);
    div()
        .id(ElementId::Name(SharedString::from(id)))
        .test_support()
        .aria_label(label.clone())
        .flex_none()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .text_size(px(10.5))
        .text_color(muted)
        .hover(move |el| el.bg(rgb(0x1f2937)).text_color(foreground))
        .on_click(cx.listener(move |this, _event, _window, cx| {
            on_click(this.repo_list_view_mut(), cx);
            cx.notify();
        }))
        .child(label)
        .into_any_element()
}

fn small_button(
    id: &'static str,
    label: &'static str,
    cx: &mut Context<RepoListPanel>,
    on_click: impl Fn(&mut RepoListView, &mut Context<RepoListPanel>) + 'static,
) -> AnyElement {
    toolbar_button(id, label, cx, on_click)
}

fn placeholder_text(text: impl Into<SharedString>, muted: gpui_kit::Hsla) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .flex()
        .items_center()
        .justify_center()
        .px_3()
        .py_3()
        .text_size(px(11.0))
        .text_color(muted)
        .whitespace_normal()
        .child(text.into())
        .into_any_element()
}

fn read_subdirs(path: &Path, limit: usize) -> (Vec<PathBuf>, usize) {
    let mut dirs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    dirs.sort_by_key(|dir| {
        dir.file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    });
    let total = dirs.len();
    dirs.truncate(limit);
    (dirs, total)
}

fn spawn_repo_list_pump(cx: &mut Context<RepoListPanel>) {
    cx.spawn(async move |this, cx| {
        loop {
            let busy = match this.update(cx, |this, cx| {
                let view = this.repo_list_view_mut();
                view.poll_hub(cx);
                view.is_busy()
            }) {
                Ok(busy) => busy,
                Err(_) => return,
            };
            cx.background_executor()
                .timer(if busy { PUMP_BUSY } else { PUMP_IDLE })
                .await;
        }
    })
    .detach();
}

/// 测试/诊断：WorkspaceStore 文件路径（当前 state-dir 下）。
pub fn workspace_store_file(state_dir: &Path) -> PathBuf {
    WorkspaceStore::file(state_dir)
}
