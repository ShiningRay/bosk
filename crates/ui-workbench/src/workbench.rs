//! Workbench 根视图：多标签仓库（tab 条）+ 每标签一个 DockArea
//! + 布局持久化联动（issue #16）。
//!
//! - 标签条显示仓库名（目录名），点击或 `Ctrl/Cmd+1..9` 切换活动标签；
//! - 每个标签持有独立 DockArea：面板布局、标签组、活动面板全部进
//!   gpui-base 的可序列化 [`DockAreaState`]，随 [`WorkbenchState`] 一起
//!   落盘；布局变化经 `DockEvent::LayoutChanged` 订阅做 400ms 去抖保存；
//! - 启动恢复语义见 [`WorkbenchView::new`] 文档。
//! - #126：活动标签仓库含 LFS 而 `git lfs` 缺失时，在仓库区顶部显示 `InstallHint`
//!   横幅并在底部状态栏显示 LFS 状态（只读检测、绝不自动安装）；切标签/打开新仓库
//!   时按活动仓库刷新缓存，多标签互不串提示。

use std::{path::Path, path::PathBuf, time::Duration};

use github::{MyWorkFilter, MyWorkItem, NotificationEvent};
use gpui_kit::component::dock::{DockArea, DockEvent, DockSkin};
use gpui_kit::component::list::{List, ListState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement as _, KeyBinding, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, WeakEntity,
    Window, div, px, rgb,
};

use crate::columns::{ColumnsView, load_restored_columns_mode};
use crate::commit_graph::{CommitGraphSession, SessionEntry, SessionRegistry};
use crate::conflict_panel::ConflictBanner;
use crate::github_pr::{PrConfig, PrHub, PrPhase, PrSnapshot};
use crate::identity_ui::{
    ActiveIdentityDisplay, active_identity_display, current_home_dir, current_identity_config,
    identity_ui_revision,
};
use crate::my_work::{MyWorkHub, MyWorkOptions, MyWorkPhase, MyWorkSnapshot};
use crate::panels::{
    BatchPanelRegistry, ConflictPanelRegistry, activate_conflict_panel, activate_pr_panel,
    install_default_layout,
};
use crate::preferences::{SettingsGlobal, open_preferences};
use crate::state::{LayoutStore, TabState, WorkbenchState};
use crate::virtual_list::{RowProvider, VirtualListDelegate, virtual_list_state};

pub const WINDOW_TITLE: &str = "Bosk Phase 1 Workbench";

/// `--columns-demo` 真机演示/截图模式（issue #50）：启动即进入分列视图
/// （6 个夹具仓库、每列一仓库），窗口保持 `hold_ms` 毫秒供外部截图。
#[derive(Debug, Clone, Copy)]
pub struct ColumnsDemoRun {
    pub hold_ms: u64,
}

impl gpui_kit::Global for ColumnsDemoRun {}

/// 全局 Workbench 句柄：PR 面板 checkout / worktree 成功后可在 workbench
/// 打开对应仓库标签（#67）。窗口创建时注册弱引用，旧窗口释放后自动失效。
#[derive(Default)]
pub struct WorkbenchOpener {
    pub view: Option<gpui_kit::WeakEntity<WorkbenchView>>,
}

impl gpui_kit::Global for WorkbenchOpener {}

/// 在 workbench 中打开（或切换到）指定仓库路径的标签；无活动 workbench
/// 时返回 false（例如测试中直接创建面板）。
pub fn open_repo_in_workbench(path: PathBuf, cx: &mut gpui_kit::App) -> bool {
    let weak = cx
        .try_global::<WorkbenchOpener>()
        .and_then(|opener| opener.view.clone());
    let Some(weak) = weak else {
        return false;
    };
    weak.update_in(cx, |view, window, cx| {
        view.open_repo_tab(path, window, cx);
    })
    .is_ok()
}

/// 与 [`open_repo_in_workbench`] 相同，但在调用方已持有 `&mut Window` 时
/// 直接使用（例如右键菜单 / 点击回调运行在 window update 栈内）——避免
/// `WeakEntity::update_in` 在窗口已在更新栈时找不到可用窗口。
pub fn open_repo_in_workbench_with_window(
    path: PathBuf,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) -> bool {
    let weak = cx
        .try_global::<WorkbenchOpener>()
        .and_then(|opener| opener.view.clone());
    let Some(weak) = weak else {
        return false;
    };
    weak.update(cx, |view, cx| {
        view.open_repo_tab(path, window, cx);
    })
    .is_ok()
}

/// 把仓库加入分列视图（右键「打开为分列」#50）；无活动 workbench 返回 false。
pub fn open_repo_in_columns(path: PathBuf, cx: &mut gpui_kit::App) -> bool {
    let weak = cx
        .try_global::<WorkbenchOpener>()
        .and_then(|opener| opener.view.clone());
    let Some(weak) = weak else {
        return false;
    };
    weak.update_in(cx, |view, window, cx| {
        view.open_split_repo(path, window, cx);
    })
    .is_ok()
}

/// 与 [`open_repo_in_columns`] 相同，但在调用方已持有 `&mut Window` 时直接使用。
pub fn open_repo_in_columns_with_window(
    path: PathBuf,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) -> bool {
    let weak = cx
        .try_global::<WorkbenchOpener>()
        .and_then(|opener| opener.view.clone());
    let Some(weak) = weak else {
        return false;
    };
    weak.update(cx, |view, cx| {
        view.open_split_repo(path, window, cx);
    })
    .is_ok()
}

// Ctrl/Cmd+1..9 → 激活第 N 个仓库标签（rustdoc 不为宏展开生成文档，
// 故用普通注释）。
gpui_kit::actions!(
    workbench,
    [
        ActivateRepoTab1,
        ActivateRepoTab2,
        ActivateRepoTab3,
        ActivateRepoTab4,
        ActivateRepoTab5,
        ActivateRepoTab6,
        ActivateRepoTab7,
        ActivateRepoTab8,
        ActivateRepoTab9,
        OpenPreferences,
    ]
);

/// 标签切换快捷键（Ctrl + Cmd 双绑，覆盖 Windows/macOS 语义）。
pub fn tab_action_bindings() -> Vec<KeyBinding> {
    macro_rules! tab_bindings {
        ($($n:literal => $a:ident),* $(,)?) => {
            vec![
                $(
                    KeyBinding::new(concat!("ctrl-", stringify!($n)), $a, None),
                    KeyBinding::new(concat!("cmd-", stringify!($n)), $a, None),
                )*
            ]
        };
    }
    let mut bindings = tab_bindings! {
        1 => ActivateRepoTab1, 2 => ActivateRepoTab2, 3 => ActivateRepoTab3,
        4 => ActivateRepoTab4, 5 => ActivateRepoTab5, 6 => ActivateRepoTab6,
        7 => ActivateRepoTab7, 8 => ActivateRepoTab8, 9 => ActivateRepoTab9,
    };
    // 提交面板内 Cmd/Ctrl+G 生成 AI 提交信息草稿（context="CommitPanel"，不影响其它面板）。
    bindings.extend(crate::ai_commit::commit_key_bindings());
    bindings
}

/// Preferences 快捷键（Ctrl + Cmd 双绑；macOS 惯例 Cmd+,）。
pub fn preferences_key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("ctrl-,", OpenPreferences, None),
        KeyBinding::new("cmd-,", OpenPreferences, None),
    ]
}

/// 没有可用仓库时的默认打开列表（存在性过滤后取第一个）。
pub fn default_repos() -> Vec<PathBuf> {
    const CANDIDATES: [&str; 2] = [
        r"C:\Users\ShiningRay\bench-fixtures\repo-1m",
        r"C:\Users\ShiningRay\projects\bosk",
    ];
    CANDIDATES
        .iter()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect()
}

// ---------------------------------------------------------------------------
// 通知中心 / My Work 虚拟行数据源（#68）
// ---------------------------------------------------------------------------

/// 通知中心聚合条目（某仓库标签下的单条通知事件）。
#[derive(Debug, Clone)]
pub struct NotificationCenterEntry {
    pub tab_ix: usize,
    pub full_name: String,
    pub event: NotificationEvent,
}

/// 通知中心虚拟列表行（点击 → 切仓库标签 + 选中 PR + 切 PR 面板 + 标已读）。
pub struct NotificationCenterRows {
    view: WeakEntity<WorkbenchView>,
}

impl RowProvider for NotificationCenterRows {
    fn rows(&self, cx: &App) -> usize {
        let Some(entity) = self.view.upgrade() else {
            return 0;
        };
        entity.read(cx).aggregate_notifications().len()
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let Some(entity) = self.view.upgrade() else {
            return div().h(px(34.0)).w_full().into_any_element();
        };
        let entry = entity
            .read(cx)
            .aggregate_notifications()
            .into_iter()
            .nth(row);
        let Some(entry) = entry else {
            return div().h(px(34.0)).w_full().into_any_element();
        };
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let kind = entry.event.kind;
        let color_u32 = match kind {
            github::NotificationKind::ReviewRequested => 0x4c8bf5,
            github::NotificationKind::Approved => 0x2fbf71,
            github::NotificationKind::ChangesRequested => 0xe5b445,
            github::NotificationKind::ChecksFailed => 0xcf222e,
        };
        let color: gpui_kit::Hsla = rgb(color_u32).into();
        let unread = !entry.event.read;
        let icon = SharedString::from(kind.icon());
        let kind_label = SharedString::from(kind.label());
        let title = SharedString::from(format!(
            "{}#{} {}",
            entry.full_name, entry.event.number, entry.event.title
        ));
        let detail = SharedString::from(format!(
            "{}{}",
            entry.event.detail,
            entry
                .event
                .branch
                .as_deref()
                .map(|branch| format!(" · {branch}"))
                .unwrap_or_default()
        ));
        let view = self.view.clone();
        let click_entry = entry.clone();
        let row_id = SharedString::from(format!("notification-row-{row}"));
        h_flex()
            .id(ElementId::Name(row_id))
            .test_support()
            .h(px(34.0))
            .w_full()
            .items_center()
            .gap_2()
            .px_2()
            .text_size(px(11.0))
            .when(unread, |el| el.bg(rgb(0x1b2434)))
            .hover(|el| el.bg(rgb(0x1f2937)))
            .on_click(move |_event, window, cx: &mut App| {
                let _ = view.update(cx, |view, cx| {
                    let entry = click_entry.clone();
                    if let Some(hub) = view
                        .tabs
                        .get(entry.tab_ix)
                        .and_then(|tab| tab.session.as_ref())
                        .and_then(|session| session.pr_hub())
                    {
                        hub.mark_notification_read(&entry.event.id);
                    }
                    let opened = view.open_pr_from_inbox(
                        &entry.full_name,
                        entry.event.number,
                        entry.event.branch.clone(),
                        window,
                        cx,
                    );
                    if opened {
                        view.show_notifications = false;
                    }
                    cx.notify();
                });
            })
            .child(
                div()
                    .w(px(12.0))
                    .flex_none()
                    .text_color(color)
                    .child(SharedString::from(if unread { "●" } else { " " })),
            )
            .child(
                div()
                    .flex_none()
                    .px_1()
                    .rounded_sm()
                    .bg(color.opacity(0.18))
                    .text_color(color)
                    .child(SharedString::from(format!("{icon} {kind_label}"))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(if unread { foreground } else { muted })
                    .child(title),
            )
            .child(
                div()
                    .max_w(px(320.0))
                    .flex_none()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(muted)
                    .child(detail),
            )
            .into_any_element()
    }
}

/// My Work 收件箱虚拟列表行（点击 → 打开对应仓库标签 / 提示未打开）。
pub struct MyWorkRows {
    view: WeakEntity<WorkbenchView>,
}

impl RowProvider for MyWorkRows {
    fn rows(&self, cx: &App) -> usize {
        let Some(entity) = self.view.upgrade() else {
            return 0;
        };
        entity
            .read(cx)
            .my_work_snapshot()
            .map(|snapshot| snapshot.filtered_items().len())
            .unwrap_or(0)
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let Some(entity) = self.view.upgrade() else {
            return div().h(px(38.0)).w_full().into_any_element();
        };
        let item: Option<MyWorkItem> = entity
            .read(cx)
            .my_work_snapshot()
            .and_then(|snapshot| snapshot.filtered_items().into_iter().nth(row));
        let Some(item) = item else {
            return div().h(px(38.0)).w_full().into_any_element();
        };
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let state_color: gpui_kit::Hsla = match item.display_state() {
            "Open" => rgb(0x2fbf71).into(),
            "Draft" => rgb(0x8b949e).into(),
            "Merged" => rgb(0x8957e5).into(),
            _ => rgb(0xcf222e).into(),
        };
        let repo = SharedString::from(format!("{}#{}", item.repo, item.number));
        let title = SharedString::from(item.title.clone());
        let state_label = SharedString::from(item.display_state());
        let meta = SharedString::from(format!(
            "{} · {} · {}{}",
            item.category_labels(),
            item.author.as_deref().unwrap_or("unknown"),
            item.head_ref.as_deref().unwrap_or("?"),
            item.checks_state
                .map(|state| format!(" · checks {}", state.as_str()))
                .unwrap_or_default()
        ));
        let view = self.view.clone();
        let click_item = item.clone();
        let row_id = SharedString::from(format!("my-work-row-{row}"));
        h_flex()
            .id(ElementId::Name(row_id))
            .test_support()
            .h(px(38.0))
            .w_full()
            .items_center()
            .gap_2()
            .px_2()
            .text_size(px(11.0))
            .hover(|el| el.bg(rgb(0x1f2937)))
            .on_click(move |_event, window, cx: &mut App| {
                let _ = view.update(cx, |view, cx| {
                    let opened = view.open_pr_from_inbox(
                        &click_item.repo,
                        click_item.number,
                        click_item.head_ref.clone(),
                        window,
                        cx,
                    );
                    if opened {
                        view.show_my_work = false;
                    }
                    cx.notify();
                });
            })
            .child(
                div()
                    .w(px(150.0))
                    .flex_none()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(muted)
                    .child(repo),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(foreground)
                    .child(title),
            )
            .child(
                div()
                    .max_w(px(240.0))
                    .flex_none()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(muted)
                    .child(meta),
            )
            .child(
                div()
                    .flex_none()
                    .px_1()
                    .rounded_sm()
                    .bg(state_color.opacity(0.18))
                    .text_color(state_color)
                    .child(state_label),
            )
            .into_any_element()
    }
}

struct RepoTab {
    path: PathBuf,
    area: Entity<DockArea>,
    /// 该标签的 Commit Graph 会话（issue #18）。激活标签时启动后台流式
    /// 读取；`WorkbenchView` 释放（窗口关闭）时从注册表移除 → 会话 drop
    /// → 泵任务取消 + 调度器关停（viewmodels drop 语义，无泄漏）。
    session: Option<std::sync::Arc<CommitGraphSession>>,
    _subscription: Subscription,
}

impl RepoTab {
    fn label(&self) -> String {
        repo_label(&self.path)
    }
}

fn repo_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Workbench 根视图。
pub struct WorkbenchView {
    store: LayoutStore,
    columns: Entity<ColumnsView>,
    columns_mode: bool,
    tabs: Vec<RepoTab>,
    active: usize,
    save_pending: bool,
    /// 本会话内 Preferences 被打开的次数（测试锚定快捷键派发；
    /// 面板重复打开由对话框层管理，这里只计数）。
    pub preferences_opens: usize,
    /// 根视图焦点：Ctrl/Cmd+1..9 的动作从焦点沿祖先链冒泡，必须先落到
    /// 本视图焦点（根 div track_focus 同一把手），键盘切签才能命中根容器。
    focus: FocusHandle,
    /// 跨仓库 My Work 收件箱 Hub（#68；惰性加载，不在构造时触碰 keychain）。
    my_work: Option<std::sync::Arc<MyWorkHub>>,
    /// 通知中心浮层是否展开（#68）。
    show_notifications: bool,
    /// My Work 收件箱浮层是否展开（#68）。
    show_my_work: bool,
    /// 全局工作台提示（通知/收件箱点击目标未打开等）。
    workspace_notice: Option<SharedString>,
    notification_list: Entity<ListState<VirtualListDelegate<NotificationCenterRows>>>,
    my_work_list: Entity<ListState<VirtualListDelegate<MyWorkRows>>>,
    /// 各标签 PR Hub 已观测 revision（后台泵去重）。
    seen_pr_revisions: Vec<u64>,
    seen_my_work_revision: u64,
    /// 活动标签仓库的冲突横幅摘要（来自该标签 ConflictPanel 的刷新快照）。
    conflict_banner: Option<ConflictBanner>,
    /// 活动标签仓库的 resolved identity（#92：状态栏显示 + 规则自动套用提示）。
    identity_display: Option<ActiveIdentityDisplay>,
    /// 已消费的 IdentityUi 修改代数（Preferences 改动身份后刷新活动标签）。
    identity_revision_seen: u64,
    /// 已消费的 LFS 扫描缓存 revision（后台扫描完成或手动刷新后重绘状态栏/横幅）。
    lfs_revision_seen: u64,
}

impl WorkbenchView {
    /// 启动恢复语义：
    /// - CLI 给了仓库 → 标签列表 = CLI 仓库（同名路径复用已存布局）；
    /// - 没给且已存布局可用 → 完整恢复标签列表 + 活动标签 + 每签 Dock 布局；
    /// - 都没有 → 默认仓库列表 + 默认布局。
    pub fn new(
        store: LayoutStore,
        repo_paths: Vec<PathBuf>,
        saved: Option<WorkbenchState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let saved = saved.filter(|s| s.usable());
        let saved_for = |p: &Path| {
            saved
                .as_ref()
                .and_then(|s| s.tabs.iter().find(|t| Path::new(&t.path) == p).cloned())
        };

        let entries: Vec<(PathBuf, Option<TabState>)> = if !repo_paths.is_empty() {
            let mut seen = std::collections::HashSet::new();
            repo_paths
                .into_iter()
                .filter(|p| seen.insert(p.clone()))
                .map(|p| {
                    let st = saved_for(&p);
                    (p, st)
                })
                .collect()
        } else if let Some(state) = saved.as_ref() {
            state
                .tabs
                .iter()
                .map(|t| (PathBuf::from(&t.path), Some(t.clone())))
                .collect()
        } else {
            default_repos().into_iter().map(|p| (p, None)).collect()
        };

        let weak_view = cx.weak_entity();
        let notification_list = virtual_list_state(
            NotificationCenterRows {
                view: weak_view.clone(),
            },
            window,
            cx,
        );
        let my_work_list = virtual_list_state(MyWorkRows { view: weak_view }, window, cx);
        let my_work = {
            let (configured_host, login) = if cx.has_global::<SettingsGlobal>() {
                let settings = cx.global::<SettingsGlobal>().store.resolve();
                (
                    settings.accounts.github_host,
                    settings.accounts.github_login,
                )
            } else {
                ("github.com".to_string(), String::new())
            };
            Some(MyWorkHub::new_production(
                std::sync::Arc::new(github::KeyringTokenStore::new()),
                configured_host,
                login,
                MyWorkOptions::default(),
            ))
        };
        let store_dir = store.dir().to_path_buf();
        let mut view = Self {
            store,
            columns: cx.new(|cx| ColumnsView::new(store_dir.clone(), cx)),
            columns_mode: false,
            tabs: Vec::new(),
            active: 0,
            save_pending: false,
            preferences_opens: 0,
            focus: cx.focus_handle(),
            my_work,
            show_notifications: false,
            show_my_work: false,
            workspace_notice: None,
            notification_list,
            my_work_list,
            seen_pr_revisions: Vec::new(),
            seen_my_work_revision: 0,
            conflict_banner: None,
            identity_display: None,
            identity_revision_seen: 0,
            lfs_revision_seen: 0,
        };
        for (ix, (path, tab_state)) in entries.into_iter().enumerate() {
            view.tabs
                .push(view.build_tab(ix, path, tab_state, window, cx));
        }
        view.seen_pr_revisions = vec![0; view.tabs.len()];
        if let Some(state) = saved.as_ref() {
            view.active = state
                .clamped_active()
                .min(view.tabs.len().saturating_sub(1));
        }
        // 活动仓库同步进设置层（仓库级覆盖的读取目标）。
        view.sync_settings_repo_path(cx);
        // 首次启动即落盘：即使本次会话无任何布局改动，重启也能恢复。
        view.save_now(cx);
        // 分列视图恢复（#50）：projects.json 记录的分列模式或 --columns-demo。
        let columns = view.columns.clone();
        let demo_columns = cx.has_global::<ColumnsDemoRun>();
        let restored_columns = if demo_columns {
            let paths = view.tab_paths();
            let active_path = view.tabs.get(view.active).map(|tab| tab.path.clone());
            columns.update(cx, |cols, cx| {
                cols.seed_columns(&paths, active_path.as_deref());
                // 演示布局：焦点列更宽（提交列表 + Diff 可读），其余 5 列等宽
                // 轻量状态行，6 列同屏。
                let _ = cols.resize_column(0, 360.0, cx);
                for ix in 1..cols.model().len() {
                    let _ = cols.resize_column(ix, 196.0, cx);
                }
            });
            true
        } else {
            load_restored_columns_mode(view.store.dir())
        };
        view.columns_mode = restored_columns && !columns.read(cx).is_empty();
        if view.columns_mode {
            // 分列模式：只激活分列视图（非焦点列仅轻量状态；不启动标签流）。
            columns.update(cx, |cols, cx| cols.activate(window, cx));
        } else {
            // 活动标签的 Commit Graph 流式读取随激活启动（issue #18）。
            view.ensure_active_session_started();
            // 活动标签的 Sidebar refs 刷新（issue #17；切标签时同入口）。
            view.refresh_active_refs();
            // 活动标签的 Status watcher 监听 + 首扫（issue #20：仅活动标签监听，
            // 切标签停止旧监听、启动新监听）。
            view.start_active_status_watch();
        }
        // 活动标签仓库的 resolved identity（#92）：命中目录/remote 规则时自动
        // 套用并在顶部提示条（workspace_notice）提示；状态栏显示身份名称与来源。
        view.refresh_active_identity(true, cx);
        // 活动标签仓库的 LFS 检测（#126）：只读扫描，绝不自动安装 git lfs。
        view.refresh_active_lfs(true, cx);
        // `--blame-demo`：自动打开夹具文件的文件历史与 Blame 面板供截图。
        let blame_demo = cx.try_global::<crate::panels::BlameDemoRun>().cloned();
        if let Some(run) = blame_demo
            && let Some(tab) = view.tabs.get(view.active)
        {
            let area = tab.area.downgrade();
            crate::panels::open_file_history_panel_for_area(
                area.clone(),
                run.path.clone(),
                window,
                cx,
            );
            crate::panels::open_blame_panel_for_area(area, run.path.clone(), None, window, cx);
        }
        // 注册表清理挂到视图释放：窗口关闭 → 会话 drop → 后台任务取消。
        cx.on_release(|view, cx| {
            for tab in &view.tabs {
                if let Some(session) = &tab.session {
                    session.stop_status_watch();
                }
                SessionRegistry::detach(cx, tab.area.entity_id());
                crate::panels::PrPanelRegistry::detach(cx, tab.area.entity_id());
                ConflictPanelRegistry::detach(cx, tab.area.entity_id());
                crate::panels::RepoListPanelRegistry::detach(cx, tab.area.entity_id());
                BatchPanelRegistry::detach(cx, tab.area.entity_id());
                crate::panels::DiffPanelRegistry::detach(cx, tab.area.entity_id());
                crate::panels::CommitListPanelRegistry::detach(cx, tab.area.entity_id());
                crate::panels::StatusPanelRegistry::detach(cx, tab.area.entity_id());
                crate::panels::BlamePanelRegistry::detach(cx, tab.area.entity_id());
                crate::panels::FileHistoryPanelRegistry::detach(cx, tab.area.entity_id());
            }
        })
        .detach();
        // 键盘动作入口：初始焦点落在根视图。
        cx.focus_self(window);
        // 注册 workbench 句柄（PR 面板打开 worktree 标签用）。
        let weak_self = cx.weak_entity();
        cx.default_global::<WorkbenchOpener>().view = Some(weak_self);
        // 后台泵（#68）：定时触发限频通知轮询 / My Work 自动刷新，并轮询
        // snapshot revision 变化刷新标签栏徽标与浮层（主线程无 IO）。
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                if this
                    .update(cx, |view, cx| {
                        view.poll_background(cx);
                    })
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
        view
    }

    fn build_tab(
        &self,
        ix: usize,
        path: PathBuf,
        state: Option<TabState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> RepoTab {
        // 每仓库标签一个 Commit Graph 会话（issue #18）：打开失败不阻塞
        // 布局装配，错误经注册表条目透出到面板占位视图。
        let (session, open_error) = match CommitGraphSession::open(&path) {
            Ok(session) => (Some(std::sync::Arc::new(session)), None),
            Err(err) => (None, Some(err.to_string())),
        };
        // 每仓库标签一个 Diff 集成桥（issue #19）：hub + 两条 diff 流水线
        // 模型 + LRU 缓存，随注册表条目注入 Commit/Diff 两块面板。
        let diff = session.as_ref().map(|session| {
            std::sync::Arc::new(crate::diff_view::DiffBridge::new(std::sync::Arc::clone(
                session,
            )))
        });
        // 每仓库标签一个 GitHub PR Hub（issue #66）：remote / keychain 检测
        // 与 API 请求都在后台线程（不阻塞 UI）；无 GitHub remote 时优雅提示。
        if let Some(session) = session.as_ref() {
            let override_factory = cx
                .try_global::<crate::github_pr::PrHubFactoryOverride>()
                .and_then(|override_global| override_global.factory.clone());
            let pr_hub = if let Some(factory) = override_factory {
                factory(session.repo_path(), std::sync::Arc::clone(session.engine()))
            } else {
                let (configured_host, login) = if cx.has_global::<SettingsGlobal>() {
                    let settings = cx.global::<SettingsGlobal>().store.resolve();
                    (
                        settings.accounts.github_host,
                        settings.accounts.github_login,
                    )
                } else {
                    ("github.com".to_string(), String::new())
                };
                let config = PrConfig::production(
                    std::sync::Arc::clone(session.engine()),
                    session.repo_path().to_path_buf(),
                    std::sync::Arc::new(github::KeyringTokenStore::new()),
                    configured_host,
                    login,
                );
                PrHub::new_production(config)
            };
            session.attach_pr_hub(pr_hub);
        }
        let entry = SessionEntry {
            session: session.clone(),
            error: open_error.clone(),
            diff,
        };

        let id = format!("workbench-tab-{ix}");
        let (area, _skin) =
            DockSkin::dock_area(id, Some(crate::state::STATE_VERSION as usize), window, cx);
        // bench 模式：会话加载窗口按 --count 覆盖（issue #18 实测口径）。
        if let Some(session) = &session
            && cx.has_global::<crate::commit_graph::BenchRun>()
        {
            session.set_window_limit(cx.global::<crate::commit_graph::BenchRun>().max_count);
        }
        // 面板构建（默认装配或布局恢复）之前挂注册表：CommitListPanel
        // 按 area 实体 id 取会话。
        SessionRegistry::attach(cx, area.entity_id(), entry);

        let mut restored = false;
        if let Some(tab_state) = state {
            let ok = area
                .update(cx, |area, cx| area.load(tab_state.dock.clone(), window, cx))
                .is_ok();
            restored = ok;
        }
        if !restored {
            area.update(cx, |area, cx| install_default_layout(area, window, cx));
        }
        if let Some(err) = &open_error {
            eprintln!("ui-workbench: open repo {} failed: {err}", path.display());
        }

        let subscription = cx.subscribe_in(
            &area,
            window,
            |this, _area, event: &DockEvent, _window, cx| {
                if matches!(event, DockEvent::LayoutChanged) {
                    this.request_save(cx);
                }
            },
        );

        RepoTab {
            path,
            area,
            session,
            _subscription: subscription,
        }
    }

    /// 活动标签的 Commit Graph 会话（测试与集成检查用）。
    pub fn active_session(&self) -> Option<&std::sync::Arc<CommitGraphSession>> {
        self.tabs
            .get(self.active)
            .and_then(|tab| tab.session.as_ref())
    }

    /// 第 `ix` 个标签的 Commit Graph 会话（测试用；None = 打开失败或越界）。
    pub fn session_at(&self, ix: usize) -> Option<&std::sync::Arc<CommitGraphSession>> {
        self.tabs.get(ix).and_then(|tab| tab.session.as_ref())
    }

    /// 第 `ix` 个标签的 DockArea（测试 / 集成检查用；None = 越界）。
    pub fn tab_area(&self, ix: usize) -> Option<&Entity<DockArea>> {
        self.tabs.get(ix).map(|tab| &tab.area)
    }

    /// 活动标签的 DockArea（提交面板等按 DockArea 取会话）。
    pub fn active_area(&self) -> Option<&Entity<DockArea>> {
        self.tabs.get(self.active).map(|tab| &tab.area)
    }

    /// 活动标签的 GitHub PR Hub（issue #66；测试与集成检查用）。
    pub fn active_pr_hub(&self) -> Option<std::sync::Arc<PrHub>> {
        self.tabs
            .get(self.active)
            .and_then(|tab| tab.session.as_ref())
            .and_then(|session| session.pr_hub())
    }

    /// 第 `ix` 个标签的 GitHub PR Hub（测试用）。
    pub fn pr_hub_at(&self, ix: usize) -> Option<std::sync::Arc<PrHub>> {
        self.tabs
            .get(ix)
            .and_then(|tab| tab.session.as_ref())
            .and_then(|session| session.pr_hub())
    }

    /// 注入 My Work Hub（测试用；生产在 `new` 中构造 keychain 版本）。
    pub fn set_my_work_hub(&mut self, hub: std::sync::Arc<MyWorkHub>) {
        self.my_work = Some(hub);
    }

    pub fn my_work_hub(&self) -> Option<&std::sync::Arc<MyWorkHub>> {
        self.my_work.as_ref()
    }

    pub fn my_work_snapshot(&self) -> Option<MyWorkSnapshot> {
        self.my_work.as_ref().map(|hub| hub.snapshot())
    }

    pub fn show_notifications(&self) -> bool {
        self.show_notifications
    }

    pub fn show_my_work(&self) -> bool {
        self.show_my_work
    }

    pub fn workspace_notice(&self) -> Option<&str> {
        self.workspace_notice.as_deref()
    }

    /// 活动标签仓库的 resolved identity（#92；测试与诊断用）。
    pub fn active_identity(&self) -> Option<&ActiveIdentityDisplay> {
        self.identity_display.as_ref()
    }

    /// 活动标签仓库的 LFS 轻量摘要（纯内存缓存读取；测试与状态栏/横幅用）。
    pub fn active_lfs_summary(&self, cx: &App) -> Option<crate::lfs_ui::LfsStatusSummary> {
        let repo = self.tabs.get(self.active).map(|tab| tab.path.as_path())?;
        crate::lfs_ui::lfs_summary_for_repo(cx, repo)
    }

    /// 切标签 / 打开仓库 / 手动请求时刷新活动仓库的 LFS 状态（缓存先展示，后台重扫）。
    fn refresh_active_lfs(&mut self, force: bool, cx: &mut Context<Self>) {
        if let Some(repo) = self.tabs.get(self.active).map(|tab| tab.path.clone()) {
            crate::lfs_ui::request_lfs_scan(cx, repo, force);
        }
        self.lfs_revision_seen = crate::lfs_ui::lfs_runtime_revision(cx);
    }

    /// 重新解析活动标签仓库的生效身份（标签切换 / 新打开仓库 / 身份配置改动）。
    /// `announce = true` 时，命中目录规则或 remote 规则会写入顶部提示（自动套用提示）。
    fn refresh_active_identity(&mut self, announce: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else {
            self.identity_display = None;
            self.identity_revision_seen = identity_ui_revision(cx);
            return;
        };
        let repo = tab.path.clone();
        let config = current_identity_config(cx);
        let home = current_home_dir(cx);
        let display = active_identity_display(&config, &repo, home.as_deref());
        if announce && let Some(notice) = display.auto_apply_notice() {
            self.workspace_notice = Some(SharedString::from(notice));
        }
        self.identity_display = Some(display);
        self.identity_revision_seen = identity_ui_revision(cx);
    }

    pub fn active_tab(&self) -> usize {
        self.active
    }

    /// 汇总所有打开仓库标签的通知（按时间倒序；虚拟 List 数据源）。
    pub fn aggregate_notifications(&self) -> Vec<NotificationCenterEntry> {
        let mut entries = Vec::new();
        for (tab_ix, tab) in self.tabs.iter().enumerate() {
            let Some(hub) = tab.session.as_ref().and_then(|session| session.pr_hub()) else {
                continue;
            };
            let snapshot: PrSnapshot = hub.snapshot();
            let full_name = match &snapshot.phase {
                PrPhase::Ready { full_name, .. } => full_name.clone(),
                _ => continue,
            };
            for event in snapshot.notifications.iter() {
                entries.push(NotificationCenterEntry {
                    tab_ix,
                    full_name: full_name.clone(),
                    event: event.clone(),
                });
            }
        }
        entries.sort_by(|a, b| {
            b.event
                .created_at
                .cmp(&a.event.created_at)
                .then_with(|| a.full_name.cmp(&b.full_name))
                .then_with(|| a.event.number.cmp(&b.event.number))
                .then_with(|| a.event.kind.sort_key().cmp(&b.event.kind.sort_key()))
        });
        entries
    }

    /// 所有标签未读通知总数（标签栏徽标）。
    pub fn total_unread_notifications(&self) -> usize {
        self.tabs
            .iter()
            .filter_map(|tab| tab.session.as_ref().and_then(|session| session.pr_hub()))
            .map(|hub| hub.unread_notifications())
            .sum()
    }

    /// 后台泵轮询入口：触发到期的通知轮询 / My Work 自动刷新，并检测
    /// snapshot revision 变化刷新 UI（无主线程 IO）。返回是否有变化。
    pub fn poll_background(&mut self, cx: &mut Context<Self>) -> bool {
        for tab in &self.tabs {
            if let Some(hub) = tab.session.as_ref().and_then(|session| session.pr_hub()) {
                hub.maybe_poll_notifications();
            }
        }
        if let Some(my_work) = &self.my_work {
            my_work.maybe_auto_refresh();
        }
        if self.seen_pr_revisions.len() != self.tabs.len() {
            self.seen_pr_revisions = vec![0; self.tabs.len()];
        }
        let mut changed = false;
        for (ix, tab) in self.tabs.iter().enumerate() {
            let revision = tab
                .session
                .as_ref()
                .and_then(|session| session.pr_hub())
                .map(|hub| hub.snapshot().revision)
                .unwrap_or(0);
            if revision != self.seen_pr_revisions[ix] {
                self.seen_pr_revisions[ix] = revision;
                changed = true;
            }
        }
        let my_work_revision = self
            .my_work
            .as_ref()
            .map(|hub| hub.snapshot().revision)
            .unwrap_or(0);
        if my_work_revision != self.seen_my_work_revision {
            self.seen_my_work_revision = my_work_revision;
            changed = true;
        }
        if self.refresh_conflict_banner(cx) {
            changed = true;
        }
        if identity_ui_revision(cx) != self.identity_revision_seen {
            self.refresh_active_identity(false, cx);
            changed = true;
        }
        let lfs_revision = crate::lfs_ui::lfs_runtime_revision(cx);
        if lfs_revision != self.lfs_revision_seen {
            self.lfs_revision_seen = lfs_revision;
            changed = true;
        }
        if changed {
            self.notification_list.update(cx, |_, cx| cx.notify());
            self.my_work_list.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
        changed
    }

    /// 活动标签冲突面板的横幅摘要（有冲突/进行中操作时展示在标签栏下方）。
    pub fn conflict_banner(&self) -> Option<&ConflictBanner> {
        self.conflict_banner.as_ref()
    }

    /// 活动标签的冲突面板实体（测试与诊断用；未构建时为 None）。
    pub fn active_conflict_panel(
        &self,
        cx: &gpui_kit::App,
    ) -> Option<gpui_kit::Entity<crate::panels::ConflictPanel>> {
        let area_id = self.tabs.get(self.active)?.area.entity_id();
        ConflictPanelRegistry::entity(cx, area_id)
    }

    /// 从活动标签 ConflictPanel 的最新快照刷新横幅；有变化返回 true。
    fn refresh_conflict_banner(&mut self, cx: &mut Context<Self>) -> bool {
        let banner = self.tabs.get(self.active).and_then(|tab| {
            let entity = ConflictPanelRegistry::entity(cx, tab.area.entity_id())?;
            entity
                .read(cx)
                .conflict_view()
                .and_then(|view| view.banner())
        });
        if banner == self.conflict_banner {
            return false;
        }
        self.conflict_banner = banner;
        true
    }

    /// 手动刷新所有标签的通知（限频仅约束自动轮询，手动不受限）。
    pub fn poll_all_notifications(&self) {
        for tab in &self.tabs {
            if let Some(hub) = tab.session.as_ref().and_then(|session| session.pr_hub()) {
                hub.poll_notifications();
            }
        }
    }

    /// 全部通知标为已读。
    pub fn mark_all_notifications_read(&mut self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if let Some(hub) = tab.session.as_ref().and_then(|session| session.pr_hub()) {
                hub.mark_all_notifications_read();
            }
        }
        self.notification_list.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    /// 打开通知 / My Work 指向的 PR：切到对应仓库标签、选中 PR、切换到
    /// PR 面板；仓库未打开时给出明确提示（不静默失败）。
    pub fn open_pr_from_inbox(
        &mut self,
        repo: &str,
        number: u64,
        branch: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let tab_ix = self.tabs.iter().position(|tab| {
            tab.session
                .as_ref()
                .and_then(|session| session.pr_hub())
                .is_some_and(|hub| {
                    matches!(
                        &hub.snapshot().phase,
                        PrPhase::Ready { full_name, .. } if full_name.eq_ignore_ascii_case(repo)
                    )
                })
        });
        let Some(tab_ix) = tab_ix else {
            self.workspace_notice = Some(SharedString::from(format!(
                "仓库 {repo} 未在 workbench 打开：请先在标签栏打开该仓库（可在终端 `ui-workbench <path>` 或 checkout 后打开），再点击通知/收件箱条目"
            )));
            cx.notify();
            return false;
        };
        self.activate_tab(tab_ix, cx);
        if let Some(hub) = self.tabs[tab_ix]
            .session
            .as_ref()
            .and_then(|session| session.pr_hub())
        {
            hub.select_pr(number);
        }
        let area = self.tabs[tab_ix].area.downgrade();
        activate_pr_panel(Some(&area), window, cx);
        let branch = branch
            .filter(|branch| !branch.is_empty())
            .map(|branch| format!("（分支 {branch}）"))
            .unwrap_or_default();
        self.workspace_notice = Some(SharedString::from(format!(
            "已跳转到 {repo}#{number}{branch}"
        )));
        cx.notify();
        true
    }

    /// 当前打开的仓库标签路径（测试与诊断用）。
    pub fn tab_paths(&self) -> Vec<PathBuf> {
        self.tabs.iter().map(|tab| tab.path.clone()).collect()
    }

    /// 打开（或切换到）指定仓库路径的 workbench 标签（#67：checkout 的
    /// worktree 打开后可直接切到该标签）。返回标签下标。
    pub fn open_repo_tab(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        if let Some(ix) = self.tabs.iter().position(|tab| tab.path == path) {
            self.activate_tab(ix, cx);
            return ix;
        }
        let ix = self.tabs.len();
        let tab = self.build_tab(ix, path, None, window, cx);
        self.tabs.push(tab);
        self.seen_pr_revisions.push(0);
        self.activate_tab(ix, cx);
        // 新打开仓库：命中目录/remote 规则时自动套用并提示（#92）。
        self.refresh_active_identity(true, cx);
        cx.notify();
        ix
    }

    // -----------------------------------------------------------------------
    // 分列视图（issue #50）
    // -----------------------------------------------------------------------

    pub fn columns_mode(&self) -> bool {
        self.columns_mode
    }

    pub fn columns_view(&self) -> &Entity<ColumnsView> {
        &self.columns
    }

    /// 切换分列视图 / 标签视图。首次进入时用当前标签仓库初始化列集合。
    pub fn set_columns_mode(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.columns_mode == enabled {
            return;
        }
        if enabled {
            let tab_paths = self.tab_paths();
            let active_path = self.tabs.get(self.active).map(|tab| tab.path.clone());
            let columns = self.columns.clone();
            columns.update(cx, |cols, cx| {
                cols.seed_columns(&tab_paths, active_path.as_deref());
                cols.activate(window, cx);
                let _ = cols.save_current_project(cx);
            });
            // 进入分列视图后停止标签侧 watcher，避免重复监听同一仓库。
            if let Some(session) = self
                .tabs
                .get(self.active)
                .and_then(|tab| tab.session.as_ref())
            {
                session.stop_status_watch();
            }
            self.columns_mode = true;
        } else {
            self.columns_mode = false;
            let columns = self.columns.clone();
            columns.update(cx, |cols, cx| {
                cols.deactivate(cx);
                let _ = cols.save_current_project(cx);
            });
            if let Some(session) = self
                .tabs
                .get(self.active)
                .and_then(|tab| tab.session.as_ref())
            {
                let _ = session.start_status_watch();
            }
        }
        cx.notify();
    }

    pub fn toggle_columns_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.columns_mode;
        self.set_columns_mode(next, window, cx);
    }

    /// 仓库列表面板右键「打开为分列」：把仓库加入分列视图、聚焦该列并切到
    /// 分列模式（若尚未保存过 Project 则立即以当前布局保存）。
    pub fn open_split_repo(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.columns_mode {
            self.columns_mode = true;
            if let Some(session) = self
                .tabs
                .get(self.active)
                .and_then(|tab| tab.session.as_ref())
            {
                session.stop_status_watch();
            }
        }
        let columns = self.columns.clone();
        columns.update(cx, |cols, cx| {
            cols.add_repo(path, true, window, cx);
            cols.activate(window, cx);
            let _ = cols.save_current_project(cx);
        });
        cx.notify();
        true
    }

    fn activate_index(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.columns_mode {
            let columns = self.columns.clone();
            let mut focused = false;
            columns.update(cx, |cols, cx| {
                focused = cols.focus_column(ix, window, cx);
            });
            if focused {
                cx.notify();
            }
        } else {
            self.activate_tab(ix, cx);
        }
    }

    /// 活动标签的 Commit Graph 流式读取（幂等；issue #18：标签切到该仓库
    /// 时启动，先首屏后后台继续）。
    fn ensure_active_session_started(&mut self) {
        if let Some(session) = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.session.as_ref())
            && let Err(err) = session.ensure_stream_started()
        {
            eprintln!(
                "ui-workbench: start commit stream for {} failed: {err}",
                session.repo_path().display()
            );
        }
    }

    /// 活动标签的 Sidebar refs 刷新（issue #17：切标签/仓库时刷新；
    /// 后台 `GitEngine::list_refs`，不阻塞 UI）。
    fn refresh_active_refs(&mut self) {
        if let Some(session) = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.session.as_ref())
        {
            session.refresh_refs();
        }
    }

    fn activate_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.tabs.len() && ix != self.active {
            // 切标签：停止旧标签 watcher（drop 即停/join），刷新并监听新标签。
            if let Some(old) = self
                .tabs
                .get(self.active)
                .and_then(|tab| tab.session.as_ref())
            {
                old.stop_status_watch();
            }
            self.active = ix;
            self.ensure_active_session_started();
            self.refresh_active_refs();
            self.refresh_active_file_panels(cx);
            if let Some(session) = self
                .tabs
                .get(self.active)
                .and_then(|tab| tab.session.as_ref())
            {
                session.refresh_status();
                if !session.start_status_watch()
                    && let Some(err) = session.status_watch_error()
                {
                    eprintln!(
                        "ui-workbench: start status watcher for {} failed: {err}",
                        session.repo_path().display()
                    );
                }
            }
            self.sync_settings_repo_path(cx);
            self.refresh_active_identity(false, cx);
            self.refresh_active_lfs(true, cx);
            if self.refresh_conflict_banner(cx) {
                cx.notify();
            }
            self.request_save(cx);
            cx.notify();
        }
    }

    /// 切标签刷新该标签已打开的 Blame / 文件历史视图（面板本身按标签隔离；
    /// 这里对当前目标重跑查询，保证展示的是最新工作区内容）。
    fn refresh_active_file_panels(&self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let area_id = tab.area.entity_id();
        if let Some(panel) = crate::panels::BlamePanelRegistry::entity(cx, area_id) {
            panel.update(cx, |panel, cx| panel.refresh(cx));
        }
        if let Some(panel) = crate::panels::FileHistoryPanelRegistry::entity(cx, area_id) {
            panel.update(cx, |panel, cx| panel.refresh(cx));
        }
    }

    /// 活动标签的 Status watcher 启动（issue #20；面板构建时可能已触发首扫，
    /// 若未触发则补一次；watcher 仅活动标签启动）。
    fn start_active_status_watch(&mut self) {
        if let Some(session) = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.session.as_ref())
        {
            let snapshot = session.status_snapshot();
            if snapshot.entries.is_none() && !snapshot.loading {
                session.refresh_status();
            }
            if !session.start_status_watch()
                && let Some(err) = session.status_watch_error()
            {
                eprintln!(
                    "ui-workbench: start status watcher for {} failed: {err}",
                    session.repo_path().display()
                );
            }
        }
    }

    /// 让设置层的仓库级覆盖跟随活动标签（Repository 页签的语义）。
    fn sync_settings_repo_path(&self, cx: &mut Context<Self>) {
        if !cx.has_global::<SettingsGlobal>() {
            return;
        }
        let repo_path = self.tabs.get(self.active).map(|tab| tab.path.clone());
        let result = cx
            .global_mut::<SettingsGlobal>()
            .store
            .set_repo_path(repo_path);
        if let Err(err) = result {
            eprintln!("ui-workbench: load repo settings failed: {err}");
        }
    }

    /// 去抖保存：400ms 内的连发事件（拖拽分栏的中间帧）只写盘一次。
    fn request_save(&mut self, cx: &mut Context<Self>) {
        if self.save_pending {
            return;
        }
        self.save_pending = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.save_pending = false;
                view.save_now(cx);
            });
        })
        .detach();
    }

    fn save_now(&mut self, cx: &mut Context<Self>) {
        let tabs = self
            .tabs
            .iter()
            .map(|tab| TabState {
                path: tab.path.to_string_lossy().into_owned(),
                dock: tab.area.read(cx).dump(cx),
            })
            .collect();
        let state = WorkbenchState::new(self.active, tabs);
        if let Err(err) = self.store.save(&state) {
            eprintln!("ui-workbench: save layout failed: {err}");
        }
    }

    fn render_tab_bar(&mut self, cx: &mut Context<Self>) -> gpui_kit::Div {
        let theme = cx.theme();
        // Ctrl/Cmd+1..9 的动作处理器挂在根容器上（见 render）：动作从焦点
        // 元素沿祖先链冒泡，tab 条不是 dock 区的祖先，挂这里收不到。
        let mut bar = h_flex()
            .w_full()
            .gap_1()
            .px_2()
            .py_1()
            .bg(rgb(0x161b22))
            .border_b_1()
            .border_color(theme.border);

        for (ix, tab) in self.tabs.iter().enumerate() {
            let active = ix == self.active;
            let label = tab.label();
            bar = bar.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "repo-tab-{ix}"
                    ))))
                    .px_3()
                    .py_1()
                    .rounded_sm()
                    .text_size(px(12.0))
                    .when(active, |el| el.bg(rgb(0x2b3648)).text_color(rgb(0xdde6f0)))
                    .when(!active, |el| el.text_color(theme.muted_foreground))
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        if this.columns_mode {
                            this.set_columns_mode(false, window, cx);
                        }
                        this.activate_tab(ix, cx);
                    }))
                    .child(SharedString::from(label)),
            );
        }
        bar = bar
            .child(div().flex_1())
            .child(
                div()
                    .id(ElementId::Name("workbench-columns-toggle".into()))
                    .test_support()
                    .aria_label(SharedString::from(if self.columns_mode {
                        "切换到标签视图"
                    } else {
                        "切换到分列视图"
                    }))
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .text_size(px(11.0))
                    .when(self.columns_mode, |el| {
                        el.bg(rgb(0x2b3648)).text_color(rgb(0xdde6f0))
                    })
                    .when(!self.columns_mode, |el| {
                        el.text_color(theme.muted_foreground)
                    })
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.toggle_columns_mode(window, cx);
                    }))
                    .child(SharedString::from(if self.columns_mode {
                        "标签视图"
                    } else {
                        "分列视图"
                    })),
            )
            .child(
                div()
                    .id(ElementId::Name("workbench-notifications".into()))
                    .test_support()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .text_size(px(11.0))
                    .when(self.show_notifications, |el| {
                        el.bg(rgb(0x2b3648)).text_color(rgb(0xdde6f0))
                    })
                    .when(!self.show_notifications, |el| {
                        el.text_color(if self.total_unread_notifications() > 0 {
                            gpui_kit::Hsla::from(rgb(0xe5b445))
                        } else {
                            theme.muted_foreground
                        })
                    })
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.show_notifications = !this.show_notifications;
                        if this.show_notifications {
                            this.show_my_work = false;
                            this.workspace_notice = None;
                            this.poll_all_notifications();
                        }
                        cx.notify();
                    }))
                    .child(SharedString::from(format!(
                        "通知 ({})",
                        self.total_unread_notifications()
                    ))),
            )
            .child(
                div()
                    .id(ElementId::Name("workbench-my-work".into()))
                    .test_support()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .text_size(px(11.0))
                    .when(self.show_my_work, |el| {
                        el.bg(rgb(0x2b3648)).text_color(rgb(0xdde6f0))
                    })
                    .when(!self.show_my_work, |el| {
                        el.text_color(theme.muted_foreground)
                    })
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.show_my_work = !this.show_my_work;
                        if this.show_my_work {
                            this.show_notifications = false;
                            this.workspace_notice = None;
                            if let Some(hub) = &this.my_work {
                                hub.activate();
                                hub.refresh();
                            }
                            this.my_work_list.update(cx, |_, cx| cx.notify());
                        }
                        cx.notify();
                    }))
                    .child(SharedString::from(format!(
                        "My Work ({})",
                        self.my_work_snapshot()
                            .map(|snapshot| snapshot.items.len())
                            .unwrap_or(0)
                    ))),
            )
            .child(
                div()
                    .id(ElementId::Name("open-preferences".into()))
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .text_size(px(11.0))
                    .text_color(theme.muted_foreground)
                    .hover(|el| el.bg(rgb(0x1f2937)).text_color(rgb(0xdde6f0)))
                    .on_click(
                        cx.listener(move |_this, _ev, window, cx| open_preferences(window, cx)),
                    )
                    .child("Preferences (Ctrl+,)"),
            )
            .child(
                div()
                    .px_2()
                    .text_size(px(11.0))
                    .text_color(theme.muted_foreground)
                    .child("Ctrl+1..9 切换标签"),
            );
        bar
    }

    /// 底部状态栏：活动标签仓库的 resolved identity 名称与来源（#92）。
    fn render_identity_status_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let status = self
            .identity_display
            .as_ref()
            .map(ActiveIdentityDisplay::status_label)
            .unwrap_or_else(|| "Identity: 未配置".to_string());
        let lfs_chip = if self.tabs.get(self.active).is_some() {
            let summary = self.active_lfs_summary(cx);
            let label = summary
                .as_ref()
                .map(crate::lfs_ui::LfsStatusSummary::status_bar_label)
                .unwrap_or_else(|| "LFS：检测中…".to_string());
            let aria = summary
                .as_ref()
                .map(crate::lfs_ui::LfsStatusSummary::status_bar_aria)
                .unwrap_or_else(|| label.clone());
            Some(
                div()
                    .id(ElementId::Name(SharedString::from("workbench-status-lfs")))
                    .test_support()
                    .aria_label(aria)
                    .flex_none()
                    .text_color(if summary.as_ref().is_some_and(|s| s.hint_text.is_some()) {
                        rgb(0xf0b44c).into()
                    } else {
                        theme.muted_foreground
                    })
                    .child(SharedString::from(label)),
            )
        } else {
            None
        };
        h_flex()
            .id(ElementId::Name(SharedString::from("workbench-status-bar")))
            .test_support()
            .w_full()
            .flex_none()
            .px_2()
            .py_0p5()
            .gap_2()
            .items_center()
            .bg(rgb(0x161b22))
            .border_t_1()
            .border_color(theme.border)
            .text_size(px(11.0))
            .text_color(theme.muted_foreground)
            .child(
                div()
                    .id(ElementId::Name(SharedString::from(
                        "workbench-active-identity",
                    )))
                    .test_support()
                    .aria_label(status.clone())
                    .child(SharedString::from(status)),
            )
            .children(lfs_chip)
            .child(
                div()
                    .text_size(px(10.0))
                    .child("身份解析优先级：仓库显式绑定 > 目录规则 > remote 规则 > 默认 profile"),
            )
            .into_any_element()
    }

    fn overlay_button(
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let on_click = std::rc::Rc::new(on_click);
        div()
            .id(ElementId::Name(SharedString::from(id)))
            .test_support()
            .px_2()
            .py_0p5()
            .rounded_sm()
            .border_1()
            .border_color(border)
            .text_size(px(11.0))
            .text_color(muted)
            .hover(move |el| el.bg(rgb(0x1f2937)).text_color(foreground))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                on_click(this, cx);
            }))
            .child(label)
            .into_any_element()
    }

    fn render_notification_center(&mut self, cx: &mut Context<Self>) -> gpui_kit::Div {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let count = self.aggregate_notifications().len();
        let unread = self.total_unread_notifications();
        let mut column = v_flex()
            .w_full()
            .flex_none()
            .border_b_1()
            .border_color(border)
            .bg(rgb(0x161b22));
        let header = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .text_size(px(11.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(foreground)
                    .child(SharedString::from(format!(
                        "通知中心 · 共 {count} 条 · 未读 {unread}"
                    ))),
            )
            .child(Self::overlay_button(
                "workbench-notifications-refresh",
                "刷新通知",
                cx,
                |this, cx| {
                    this.poll_all_notifications();
                    this.notification_list.update(cx, |_, cx| cx.notify());
                    cx.notify();
                },
            ))
            .child(Self::overlay_button(
                "workbench-notifications-read-all",
                "全部已读",
                cx,
                |this, cx| this.mark_all_notifications_read(cx),
            ))
            .child(Self::overlay_button(
                "workbench-notifications-close",
                "关闭",
                cx,
                |this, cx| {
                    this.show_notifications = false;
                    cx.notify();
                },
            ));
        column = column.child(header);
        if count == 0 {
            column = column.child(
                div()
                    .w_full()
                    .px_2()
                    .py_2()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .whitespace_normal()
                    .child("暂无高信号通知（review requested / approved / changes requested / checks failed）。仅轮询已打开仓库标签的 open PR 状态变化（默认 20s 限频）；系统级 OS toast 当前未实现（不引入跨平台新依赖），使用应用内通知中心 + 徽标。"),
            );
        } else {
            column = column.child(
                div()
                    .w_full()
                    .h(px(220.0))
                    .min_h_0()
                    .child(List::new(&self.notification_list)),
            );
        }
        column
    }

    fn render_my_work(&mut self, cx: &mut Context<Self>) -> gpui_kit::Div {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let snapshot = self.my_work_snapshot();
        let filter = snapshot
            .as_ref()
            .map(|snapshot| snapshot.filter)
            .unwrap_or(MyWorkFilter::All);
        let mut column = v_flex()
            .w_full()
            .flex_none()
            .border_b_1()
            .border_color(border)
            .bg(rgb(0x161b22));
        let total = snapshot
            .as_ref()
            .map(|snapshot| snapshot.items.len())
            .unwrap_or(0);
        let mut header = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .text_size(px(11.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(foreground)
                    .child(SharedString::from(format!(
                        "My Work 收件箱 · 跨仓库 · 共 {total} 条"
                    ))),
            );
        for item in MyWorkFilter::ALL {
            let active = item == filter;
            let count = snapshot
                .as_ref()
                .map(|snapshot| snapshot.count_for(item))
                .unwrap_or(0);
            let id = SharedString::from(format!("workbench-my-work-filter-{}", item.as_str()));
            let label = SharedString::from(format!("{} ({count})", item.label()));
            header = header.child(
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
                        cx.theme().background
                    })
                    .text_color(if active { rgb(0xdde6f0).into() } else { muted })
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        if let Some(hub) = &this.my_work {
                            hub.set_filter(item);
                        }
                        this.my_work_list.update(cx, |_, cx| cx.notify());
                        cx.notify();
                    }))
                    .child(label),
            );
        }
        header = header
            .child(Self::overlay_button(
                "workbench-my-work-refresh",
                "刷新",
                cx,
                |this, cx| {
                    if let Some(hub) = &this.my_work {
                        hub.refresh();
                    }
                    this.my_work_list.update(cx, |_, cx| cx.notify());
                    cx.notify();
                },
            ))
            .child(Self::overlay_button(
                "workbench-my-work-close",
                "关闭",
                cx,
                |this, cx| {
                    this.show_my_work = false;
                    cx.notify();
                },
            ));
        column = column.child(header);
        let Some(snapshot) = snapshot else {
            return column.child(
                div()
                    .px_2()
                    .py_2()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("未配置 My Work Hub"),
            );
        };
        match &snapshot.phase {
            MyWorkPhase::Idle => {
                column = column.child(
                    div()
                        .px_2()
                        .py_2()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child("点击 My Work 按钮加载收件箱"),
                );
            }
            MyWorkPhase::Loading if snapshot.items.is_empty() => {
                column = column.child(
                    div()
                        .px_2()
                        .py_2()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child("正在后台拉取 My Work（单次 GraphQL：我的 PR / 待我 review / assigned）…"),
                );
            }
            MyWorkPhase::NotConnected { host } => {
                column = column.child(
                    div()
                        .px_2()
                        .py_2()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .whitespace_normal()
                        .child(SharedString::from(format!(
                            "未连接 GitHub 账号（{host}）：请到 Preferences → Accounts 连接后点击「刷新」。"
                        ))),
                );
            }
            MyWorkPhase::Error(message) => {
                column = column.child(
                    div()
                        .px_2()
                        .py_2()
                        .text_size(px(11.0))
                        .text_color(rgb(0xcf222e))
                        .whitespace_normal()
                        .child(SharedString::from(format!("My Work 加载失败：{message}"))),
                );
            }
            _ => {
                let filtered = snapshot.filtered_items();
                if filtered.is_empty() {
                    column = column.child(
                        div()
                            .px_2()
                            .py_2()
                            .text_size(px(11.0))
                            .text_color(muted)
                            .child(SharedString::from(format!(
                                "当前筛选（{}）下没有条目",
                                filter.label()
                            ))),
                    );
                } else {
                    column = column.child(
                        div()
                            .w_full()
                            .h(px(240.0))
                            .min_h_0()
                            .child(List::new(&self.my_work_list)),
                    );
                }
            }
        }
        column
    }
}

impl Focusable for WorkbenchView {
    fn focus_handle(&self, _cx: &gpui_kit::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl gpui_kit::Render for WorkbenchView {
    fn render(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        let (background, foreground, border) = {
            let theme = cx.theme();
            (theme.background, theme.foreground, theme.border)
        };
        let active_area = self
            .tabs
            .get(self.active)
            .map(|tab| tab.area.clone())
            .map(|area| div().flex_1().min_h_0().child(area));
        let columns_body = self.columns_mode.then(|| {
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(self.columns.clone())
        });

        let mut root = v_flex()
            .size_full()
            .bg(background)
            .text_color(foreground)
            .track_focus(&self.focus)
            // Ctrl/Cmd+1..9：根容器是整棵树的祖先，动作冒泡必经此处。
            .on_action(cx.listener(|this, _: &ActivateRepoTab1, window, cx| {
                this.activate_index(0, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ActivateRepoTab2, window, cx| {
                this.activate_index(1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ActivateRepoTab3, window, cx| {
                this.activate_index(2, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ActivateRepoTab4, window, cx| {
                this.activate_index(3, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ActivateRepoTab5, window, cx| {
                this.activate_index(4, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ActivateRepoTab6, window, cx| {
                this.activate_index(5, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ActivateRepoTab7, window, cx| {
                this.activate_index(6, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ActivateRepoTab8, window, cx| {
                this.activate_index(7, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ActivateRepoTab9, window, cx| {
                this.activate_index(8, window, cx)
            }))
            // Cmd/Ctrl+, → Preferences（对话框经 window.open_dialog 打开）。
            .on_action(cx.listener(|this, _: &OpenPreferences, window, cx| {
                this.preferences_opens += 1;
                cx.notify();
                open_preferences(window, cx)
            }))
            .child(self.render_tab_bar(cx));
        if let Some(notice) = self.workspace_notice.clone() {
            root = root.child(
                div()
                    .id(ElementId::Name(SharedString::from("workbench-notice")))
                    .test_support()
                    .w_full()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(border)
                    .bg(rgb(0x161b22))
                    .text_size(px(11.0))
                    .text_color(rgb(0xe5b445))
                    .whitespace_normal()
                    .child(notice),
            );
        }
        if let Some(banner) = self.conflict_banner.clone() {
            let summary = banner.summary();
            root = root.child(
                h_flex()
                    .id(ElementId::Name(SharedString::from(
                        "workbench-conflict-banner",
                    )))
                    .test_support()
                    .aria_label(summary.clone())
                    .w_full()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(border)
                    .bg(rgb(0x2a1f1a))
                    .text_size(px(11.0))
                    .text_color(rgb(0xf0b44c))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .child(SharedString::from(summary)),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(
                                "workbench-open-conflict-panel",
                            )))
                            .test_support()
                            .flex_none()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(border)
                            .text_color(foreground)
                            .hover(|el| el.bg(rgb(0x1f2937)))
                            .on_click(cx.listener(move |this, _event, window, cx| {
                                let area = this.active_area().map(|area| area.downgrade());
                                activate_conflict_panel(area.as_ref(), window, cx);
                            }))
                            .child("打开冲突面板"),
                    ),
            );
        }
        if let Some(lfs_summary) = self.active_lfs_summary(cx)
            && lfs_summary.hint_text.is_some()
        {
            root = root.child(crate::lfs_ui::render_lfs_hint_banner(&lfs_summary, cx));
        }
        if self.show_notifications {
            root = root.child(self.render_notification_center(cx));
        } else if self.show_my_work {
            root = root.child(self.render_my_work(cx));
        }
        root.child(columns_body.unwrap_or_else(|| active_area.unwrap_or_else(|| div().flex_1())))
            .child(self.render_identity_status_bar(cx))
    }
}
