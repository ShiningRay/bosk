//! Workbench 根视图：多标签仓库（tab 条）+ 每标签一个 DockArea
//! + 布局持久化联动（issue #16）。
//!
//! - 标签条显示仓库名（目录名），点击或 `Ctrl/Cmd+1..9` 切换活动标签；
//! - 每个标签持有独立 DockArea：面板布局、标签组、活动面板全部进
//!   gpui-base 的可序列化 [`DockAreaState`]，随 [`WorkbenchState`] 一起
//!   落盘；布局变化经 `DockEvent::LayoutChanged` 订阅做 400ms 去抖保存；
//! - 启动恢复语义见 [`WorkbenchView::new`] 文档。

use std::{path::Path, path::PathBuf, time::Duration};

use gpui_kit::component::dock::{DockArea, DockEvent, DockSkin};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, ElementId, Entity, FocusHandle, Focusable, InteractiveElement as _, KeyBinding,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Window, div, px, rgb,
};

use crate::commit_graph::{CommitGraphSession, SessionEntry, SessionRegistry};
use crate::github_pr::{PrConfig, PrHub};
use crate::panels::install_default_layout;
use crate::preferences::{SettingsGlobal, open_preferences};
use crate::state::{LayoutStore, TabState, WorkbenchState};

pub const WINDOW_TITLE: &str = "Bosk Phase 1 Workbench";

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
    tab_bindings! {
        1 => ActivateRepoTab1, 2 => ActivateRepoTab2, 3 => ActivateRepoTab3,
        4 => ActivateRepoTab4, 5 => ActivateRepoTab5, 6 => ActivateRepoTab6,
        7 => ActivateRepoTab7, 8 => ActivateRepoTab8, 9 => ActivateRepoTab9,
    }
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
    tabs: Vec<RepoTab>,
    active: usize,
    save_pending: bool,
    /// 本会话内 Preferences 被打开的次数（测试锚定快捷键派发；
    /// 面板重复打开由对话框层管理，这里只计数）。
    pub preferences_opens: usize,
    /// 根视图焦点：Ctrl/Cmd+1..9 的动作从焦点沿祖先链冒泡，必须先落到
    /// 本视图焦点（根 div track_focus 同一把手），键盘切签才能命中根容器。
    focus: FocusHandle,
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

        let mut view = Self {
            store,
            tabs: Vec::new(),
            active: 0,
            save_pending: false,
            preferences_opens: 0,
            focus: cx.focus_handle(),
        };
        for (ix, (path, tab_state)) in entries.into_iter().enumerate() {
            view.tabs
                .push(view.build_tab(ix, path, tab_state, window, cx));
        }
        if let Some(state) = saved.as_ref() {
            view.active = state
                .clamped_active()
                .min(view.tabs.len().saturating_sub(1));
        }
        // 活动仓库同步进设置层（仓库级覆盖的读取目标）。
        view.sync_settings_repo_path(cx);
        // 首次启动即落盘：即使本次会话无任何布局改动，重启也能恢复。
        view.save_now(cx);
        // 活动标签的 Commit Graph 流式读取随激活启动（issue #18）。
        view.ensure_active_session_started();
        // 活动标签的 Sidebar refs 刷新（issue #17；切标签时同入口）。
        view.refresh_active_refs();
        // 活动标签的 Status watcher 监听 + 首扫（issue #20：仅活动标签监听，
        // 切标签停止旧监听、启动新监听）。
        view.start_active_status_watch();
        // 注册表清理挂到视图释放：窗口关闭 → 会话 drop → 后台任务取消。
        cx.on_release(|view, cx| {
            for tab in &view.tabs {
                if let Some(session) = &tab.session {
                    session.stop_status_watch();
                }
                SessionRegistry::detach(cx, tab.area.entity_id());
                crate::panels::PrPanelRegistry::detach(cx, tab.area.entity_id());
            }
        })
        .detach();
        // 键盘动作入口：初始焦点落在根视图。
        cx.focus_self(window);
        // 注册 workbench 句柄（PR 面板打开 worktree 标签用）。
        let weak_self = cx.weak_entity();
        cx.default_global::<WorkbenchOpener>().view = Some(weak_self);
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
            let pr_hub = PrHub::new_production(config);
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
        self.activate_tab(ix, cx);
        ix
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
            self.request_save(cx);
            cx.notify();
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
                    .on_click(cx.listener(move |this, _ev, _window, cx| this.activate_tab(ix, cx)))
                    .child(SharedString::from(label)),
            );
        }
        bar = bar
            .child(div().flex_1())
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
        let theme = cx.theme();
        let active_area = self
            .tabs
            .get(self.active)
            .map(|tab| tab.area.clone())
            .map(|area| div().flex_1().min_h_0().child(area));

        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .track_focus(&self.focus)
            // Ctrl/Cmd+1..9：根容器是整棵树的祖先，动作冒泡必经此处。
            .on_action(cx.listener(|this, _: &ActivateRepoTab1, _, cx| this.activate_tab(0, cx)))
            .on_action(cx.listener(|this, _: &ActivateRepoTab2, _, cx| this.activate_tab(1, cx)))
            .on_action(cx.listener(|this, _: &ActivateRepoTab3, _, cx| this.activate_tab(2, cx)))
            .on_action(cx.listener(|this, _: &ActivateRepoTab4, _, cx| this.activate_tab(3, cx)))
            .on_action(cx.listener(|this, _: &ActivateRepoTab5, _, cx| this.activate_tab(4, cx)))
            .on_action(cx.listener(|this, _: &ActivateRepoTab6, _, cx| this.activate_tab(5, cx)))
            .on_action(cx.listener(|this, _: &ActivateRepoTab7, _, cx| this.activate_tab(6, cx)))
            .on_action(cx.listener(|this, _: &ActivateRepoTab8, _, cx| this.activate_tab(7, cx)))
            .on_action(cx.listener(|this, _: &ActivateRepoTab9, _, cx| this.activate_tab(8, cx)))
            // Cmd/Ctrl+, → Preferences（对话框经 window.open_dialog 打开）。
            .on_action(cx.listener(|this, _: &OpenPreferences, window, cx| {
                this.preferences_opens += 1;
                cx.notify();
                open_preferences(window, cx)
            }))
            .child(self.render_tab_bar(cx))
            .child(active_area.unwrap_or_else(|| div().flex_1()))
    }
}
