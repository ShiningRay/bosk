//! 分列式多仓库视图（issue #50 / docs/plan.md §10.1，v1.0 基础版）。
//!
//! 设计要点：
//! - **列 = 仓库**：每列列头显示仓库名 + 分支 + ahead/behind/dirty 状态
//!   chips（复用 #87 的轻量状态数据），点击列头聚焦该列；列宽可拖拽、
//!   可折叠为标签并从折叠栏恢复；
//! - **焦点分层（性能硬预算）**：只有焦点列创建 [`CommitGraphSession`] /
//!   [`DiffBridge`] 并启动提交历史流与 Diff 视图（复用既有 Commit Graph +
//!   Diff 视图纵向组合）；可见非焦点列只加载轻量状态行（分支 / ahead/
//!   behind / dirty），**绝不**发起提交历史流或 Diff 请求；隐藏列（折叠或
//!   超出可见上限 6 列）按需，切回时刷新一次；
//! - **焦点切换取消旧任务**：切换焦点时丢弃旧列运行时（会话 drop →
//!   viewmodels 后台任务取消），并记录 [`ColumnLoadKind::RuntimeCancel`]；
//! - **三档 watcher 调度**：焦点列 watcher 实时事件、可见列 ≥2s 慢轮询
//!   （防抖合并）、隐藏列按需；由 [`ColumnScheduler`] 产出确定性决策；
//! - **列级错误边界**：单仓库路径失效/损坏只影响该列（错误态 + 重试/关闭），
//!   其它列继续工作；
//! - **Project 持久化**：仓库集合 + 每列 repo_path + 列宽与顺序 + 焦点写入
//!   `<state-dir>/projects.json`（[`ProjectStore`]），重启/切换恢复。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, ElementId, Entity, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, Window, div, px, rgb,
};
use watcher::{ChangeBatch, RepoWatcher};

use crate::columns::model::{
    ColumnEntry, ColumnLoadKind, ColumnLoadStats, ColumnModel, ColumnTier, DEFAULT_COLUMN_WIDTH,
    MAX_COLUMN_WIDTH, MIN_COLUMN_WIDTH, VISIBLE_POLL_INTERVAL, clamp_width,
};
use crate::columns::projects::{ProjectStore, ProjectsFile};
use crate::columns::scheduler::{ColumnScheduler, RefreshReason, RefreshRequest};
use crate::commit_graph::{CommitGraphSession, SessionEntry};
use crate::diff_view::DiffBridge;
use crate::panels::{CommitListPanel, DiffPanel};
use crate::repo_list::hub::load_lightweight_status;
use crate::repo_list::model::{
    RepoStatusInfo, RepoStatusPhase, display_path, normalize_absolute_path, path_key,
};

/// 分列视图可注入选项（测试需要确定性驱动时关闭自动泵/设置间隔）。
#[derive(Debug, Clone)]
pub struct ColumnsOptions {
    /// 可见列慢轮询最小间隔（默认 [`VISIBLE_POLL_INTERVAL`] = 2s，硬预算 ≥2s）。
    pub visible_poll_interval: Duration,
    /// 是否启用焦点列 watcher（实时事件）。默认开启。
    pub watch_enabled: bool,
    /// 可见列上限（默认 [`crate::columns::model::MAX_VISIBLE_COLUMNS`] = 6）。
    pub max_visible: usize,
    /// 是否启动内部 100ms 后台泵（测试可关闭并手动 [`ColumnsView::poll_pump_at`]）。
    pub auto_pump: bool,
}

impl Default for ColumnsOptions {
    fn default() -> Self {
        Self {
            visible_poll_interval: VISIBLE_POLL_INTERVAL,
            watch_enabled: true,
            max_visible: crate::columns::model::MAX_VISIBLE_COLUMNS,
            auto_pump: true,
        }
    }
}

/// 焦点列的重加载运行时（只有焦点列拥有）。
struct FocusedRuntime {
    path: PathBuf,
    session: Arc<CommitGraphSession>,
    diff: Arc<DiffBridge>,
    commit_panel: Entity<CommitListPanel>,
    diff_panel: Entity<DiffPanel>,
}

/// 焦点列 watcher 句柄：drop/stop 时停止监听并 join 后台线程。
struct FocusedWatch {
    path: PathBuf,
    watcher: RepoWatcher,
    rx: std::sync::mpsc::Receiver<ChangeBatch>,
}

impl Drop for FocusedWatch {
    fn drop(&mut self) {
        self.watcher.stop();
    }
}

/// 列宽拖拽锚点（`on_mouse_down` 记录，`on_drag_move` 按位移计算新宽度）。
#[derive(Debug, Clone, Copy)]
struct ResizeAnchor {
    column_ix: usize,
    start_pointer_x: f32,
    start_width: f32,
}

/// `on_drag` 载荷类型标记（仅用于匹配 `on_drag_move::<ColumnResizeDrag>`）。
#[derive(Debug, Clone, Copy)]
struct ColumnResizeDrag;

/// 拖拽跟随视图（空元素：只承担拖拽类型匹配）。
struct ResizeDragGhost;

impl Render for ResizeDragGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// 分列式多仓库视图实体。
pub struct ColumnsView {
    model: ColumnModel,
    store: ProjectStore,
    options: ColumnsOptions,
    scheduler: ColumnScheduler,
    statuses: HashMap<String, RepoStatusInfo>,
    status_inflight: HashSet<String>,
    errors: HashMap<String, String>,
    trace: Arc<Mutex<ColumnLoadStats>>,
    runtime: Option<FocusedRuntime>,
    focused_attempt: Option<String>,
    watch: Option<FocusedWatch>,
    watch_error: Option<String>,
    resize_anchor: Option<ResizeAnchor>,
    active: bool,
    save_pending: bool,
    restored_columns_mode: bool,
    project_notice: Option<SharedString>,
}

impl ColumnsView {
    pub fn new(state_dir: impl Into<PathBuf>, cx: &mut Context<Self>) -> Self {
        Self::with_options(state_dir, ColumnsOptions::default(), cx)
    }

    pub fn with_options(
        state_dir: impl Into<PathBuf>,
        options: ColumnsOptions,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = ProjectStore::new(state_dir);
        let mut project_notice: Option<SharedString> = None;
        let file = match store.load() {
            Ok(file) => file,
            Err(err) => {
                project_notice = Some(SharedString::from(format!(
                    "读取 projects.json 失败，使用默认 Project：{err}"
                )));
                ProjectsFile::default()
            }
        };
        let restored_columns_mode = file.columns_mode;
        let mut model = file
            .active()
            .map(ColumnModel::from_project)
            .unwrap_or_default();
        model.set_max_visible(options.max_visible);
        let scheduler = ColumnScheduler::with_visible_interval(options.visible_poll_interval);
        let view = Self {
            model,
            store,
            options,
            scheduler,
            statuses: HashMap::new(),
            status_inflight: HashSet::new(),
            errors: HashMap::new(),
            trace: Arc::new(Mutex::new(ColumnLoadStats::default())),
            runtime: None,
            focused_attempt: None,
            watch: None,
            watch_error: None,
            resize_anchor: None,
            active: false,
            save_pending: false,
            restored_columns_mode,
            project_notice,
        };
        if view.options.auto_pump {
            spawn_columns_pump(cx);
        }
        view
    }

    /// 启动时 `projects.json` 记录的分列视图模式（Workbench 决定是否恢复）。
    pub fn restored_columns_mode(&self) -> bool {
        self.restored_columns_mode
    }

    pub fn model(&self) -> &ColumnModel {
        &self.model
    }

    pub fn is_empty(&self) -> bool {
        self.model.is_empty()
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn project_name(&self) -> &str {
        self.model.project_name()
    }

    pub fn project_notice(&self) -> Option<&str> {
        self.project_notice.as_deref()
    }

    pub fn watch_error(&self) -> Option<&str> {
        self.watch_error.as_deref()
    }

    pub fn focused_index(&self) -> Option<usize> {
        self.model.focused_index()
    }

    pub fn focused_path(&self) -> Option<&Path> {
        self.model.focused_path()
    }

    pub fn tier(&self, ix: usize) -> ColumnTier {
        self.model.tier(ix)
    }

    pub fn visible_indices(&self) -> Vec<usize> {
        self.model.visible_indices()
    }

    pub fn status_for_path(&self, path: &Path) -> Option<&RepoStatusInfo> {
        self.statuses.get(&path_key(path))
    }

    pub fn status_inflight(&self, path: &Path) -> bool {
        self.status_inflight.contains(&path_key(path))
    }

    pub fn column_error(&self, ix: usize) -> Option<String> {
        self.column_error_message(ix)
    }

    /// 加载轨迹/计数快照（断言非焦点列不加载历史与 Diff 的证据）。
    pub fn trace(&self) -> ColumnLoadStats {
        self.trace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn scheduler(&self) -> &ColumnScheduler {
        &self.scheduler
    }

    /// 当前焦点列运行时（测试/诊断）。
    pub fn focused_session(&self) -> Option<Arc<CommitGraphSession>> {
        self.runtime
            .as_ref()
            .map(|runtime| Arc::clone(&runtime.session))
    }

    pub fn focused_commit_panel(&self) -> Option<Entity<CommitListPanel>> {
        self.runtime
            .as_ref()
            .map(|runtime| runtime.commit_panel.clone())
    }

    pub fn focused_diff_panel(&self) -> Option<Entity<DiffPanel>> {
        self.runtime
            .as_ref()
            .map(|runtime| runtime.diff_panel.clone())
    }

    /// 当前唯一重加载运行时所属仓库路径（非焦点列不会持有运行时）。
    pub fn heavy_runtime_path(&self) -> Option<&Path> {
        self.runtime.as_ref().map(|runtime| runtime.path.as_path())
    }

    /// 当前焦点列已加载的提交行数（测试等待流式加载）。
    pub fn focused_commit_rows(&self) -> usize {
        self.runtime
            .as_ref()
            .map(|runtime| runtime.session.session().commit_snapshot().rows().len())
            .unwrap_or(0)
    }

    fn trace_record(&self, path: &Path, kind: ColumnLoadKind) {
        let mut trace = self
            .trace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        trace.record(path, kind);
    }

    fn column_error_message(&self, ix: usize) -> Option<String> {
        let entry = self.model.entry(ix)?;
        let key = path_key(&entry.path);
        if let Some(error) = self.errors.get(&key) {
            return Some(error.clone());
        }
        self.statuses.get(&key).and_then(|status| {
            if status.phase == RepoStatusPhase::Error {
                Some(
                    status
                        .error
                        .clone()
                        .unwrap_or_else(|| "仓库状态读取失败".to_string()),
                )
            } else {
                None
            }
        })
    }

    // -----------------------------------------------------------------------
    // 列集合与 Project 操作
    // -----------------------------------------------------------------------

    /// 用给定仓库路径初始化空列集合（Workbench 从现有标签进入分列视图用）。
    pub fn seed_columns(&mut self, paths: &[PathBuf], focus: Option<&Path>) {
        if !self.model.is_empty() {
            return;
        }
        for path in paths {
            let _ = self.model.add_column(path, None);
        }
        if let Some(path) = focus
            && let Some(ix) = self.model.index_of_path(path)
        {
            let _ = self.model.focus(ix);
            return;
        }
        if let Some(ix) = self.model.visible_indices().first().copied() {
            let _ = self.model.focus(ix);
        }
    }

    /// 加入一个仓库列并（可选）聚焦；返回列下标。
    pub fn add_repo(
        &mut self,
        path: impl AsRef<Path>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let path = normalize_absolute_path(path.as_ref());
        let ix = match self.model.add_column(&path, None) {
            crate::columns::model::AddColumnResult::Added(ix)
            | crate::columns::model::AddColumnResult::Existing(ix) => ix,
        };
        let target = if focus {
            self.model.focus(ix).unwrap_or(ix)
        } else {
            ix
        };
        self.errors.remove(&path_key(&path));
        if self.active {
            let now = Instant::now();
            let requests = self.scheduler.sync_tiers(&self.model, self.active, now);
            for request in requests {
                self.dispatch_refresh(request, cx);
            }
            self.apply_focus_runtime(window, cx);
        }
        self.request_project_save(cx);
        cx.notify();
        target
    }

    /// 聚焦第 `ix` 列（点击列头 / Cmd+Ctrl+1..9）；切换时丢弃旧运行时并取消
    /// 旧任务，按需启动新焦点列的历史/Diff 加载。
    pub fn focus_column(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(_) = self.model.focus(ix) else {
            return false;
        };
        self.after_layout_change(window, cx);
        true
    }

    /// 折叠为标签（隐藏该列；若为焦点列则焦点移到下一可见列）。
    pub fn collapse_column(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.model.collapse(ix) {
            return false;
        }
        self.after_layout_change(window, cx);
        true
    }

    /// 从折叠标签恢复到可见列（必要时换入 6 列可见窗口）。
    pub fn restore_column(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.model.restore(ix) {
            return false;
        }
        self.after_layout_change(window, cx);
        true
    }

    /// 关闭列（移除并释放其状态；若为焦点列则聚焦相邻列）。
    pub fn close_column(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(removed) = self.model.remove_column(ix) else {
            return false;
        };
        let key = path_key(&removed.path);
        self.statuses.remove(&key);
        self.errors.remove(&key);
        self.status_inflight.remove(&key);
        if self
            .runtime
            .as_ref()
            .is_some_and(|runtime| path_key(&runtime.path) == key)
        {
            self.stop_focused_runtime(cx);
        }
        if self
            .watch
            .as_ref()
            .is_some_and(|watch| path_key(&watch.path) == key)
        {
            self.stop_focused_watch();
        }
        self.focused_attempt = None;
        let now = Instant::now();
        let requests = self.scheduler.sync_tiers(&self.model, self.active, now);
        for request in requests {
            self.dispatch_refresh(request, cx);
        }
        self.apply_focus_runtime(window, cx);
        self.request_project_save(cx);
        cx.notify();
        true
    }

    /// 调整列宽（拖拽/测试共用）；夹取到 `[MIN_COLUMN_WIDTH, MAX_COLUMN_WIDTH]`。
    pub fn resize_column(&mut self, ix: usize, width: f32, cx: &mut Context<Self>) -> Option<f32> {
        let new_width = self.model.resize_column(ix, width)?;
        self.request_project_save(cx);
        cx.notify();
        Some(new_width)
    }

    /// 列级错误边界：清除错误并重试该列（焦点列重建运行时 / 状态刷新）。
    pub fn retry_column(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(path) = self.model.path_at(ix).map(Path::to_path_buf) else {
            return false;
        };
        let key = path_key(&path);
        self.errors.remove(&key);
        if self.model.focused_index() == Some(ix) && self.active {
            self.focused_attempt = None;
            self.apply_focus_runtime(window, cx);
        }
        let now = Instant::now();
        if self.active && self.model.tier(ix) != ColumnTier::Hidden {
            if self.scheduler.force_refresh(&path, now) {
                self.refresh_status_for(ix, cx);
            } else {
                self.trace_record(&path, ColumnLoadKind::HiddenDeferred);
            }
        }
        self.project_notice = Some(SharedString::from(format!("重试列：{}", repo_label(&path))));
        cx.notify();
        true
    }

    /// 保存当前 Project 到 `projects.json`（显式；也用于测试）。
    pub fn save_current_project(&mut self, cx: &mut Context<Self>) -> std::io::Result<()> {
        let project = self.model.to_project();
        let result = self
            .store
            .save_project(&project, self.active, true)
            .map(|_| ());
        self.project_notice = Some(SharedString::from(match &result {
            Ok(()) => format!("已保存 Project：{}", self.model.project_name()),
            Err(err) => format!("保存 Project 失败：{err}"),
        }));
        cx.notify();
        result
    }

    /// 另存为指定名称的 Project 并设为活动 Project。
    pub fn save_project_as(
        &mut self,
        name: impl Into<String>,
        cx: &mut Context<Self>,
    ) -> std::io::Result<()> {
        self.model.set_project_name(name);
        self.save_current_project(cx)
    }

    pub fn project_names(&self) -> Vec<String> {
        self.store
            .load()
            .map(|file| file.project_names())
            .unwrap_or_default()
    }

    /// 切换到指定名称的已保存 Project（恢复仓库集合、列宽、顺序、折叠、焦点）。
    pub fn switch_project(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let file = match self.store.load() {
            Ok(file) => file,
            Err(err) => {
                self.project_notice = Some(SharedString::from(format!("读取 Project 失败：{err}")));
                cx.notify();
                return false;
            }
        };
        let Some(project) = file.project(name).cloned() else {
            self.project_notice = Some(SharedString::from(format!("Project 不存在：{name}")));
            cx.notify();
            return false;
        };
        self.stop_focused_runtime(cx);
        self.stop_focused_watch();
        self.focused_attempt = None;
        self.model.apply_project(&project);
        self.model.set_max_visible(self.options.max_visible);
        self.statuses.clear();
        self.errors.clear();
        self.status_inflight.clear();
        self.scheduler = ColumnScheduler::with_visible_interval(self.options.visible_poll_interval);
        if let Err(err) = self.store.set_active_project(name, Some(self.active)) {
            self.project_notice = Some(SharedString::from(format!("切换 Project 失败：{err}")));
            cx.notify();
            return false;
        }
        if self.active {
            let now = Instant::now();
            let requests = self.scheduler.sync_tiers(&self.model, true, now);
            for request in requests {
                self.dispatch_refresh(request, cx);
            }
            self.apply_focus_runtime(window, cx);
        }
        self.project_notice = Some(SharedString::from(format!("已切换 Project：{name}")));
        cx.notify();
        true
    }

    /// 轮换到下一个已保存 Project（工具栏按钮用）。
    pub fn cycle_project(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let names = self.project_names();
        if names.len() <= 1 {
            self.project_notice = Some(SharedString::from(
                "没有其他已保存 Project（点击「保存 Project」先保存当前布局）",
            ));
            cx.notify();
            return false;
        }
        let current = self.model.project_name().to_string();
        let index = names.iter().position(|name| name == &current).unwrap_or(0);
        let next = names[(index + 1) % names.len()].clone();
        self.switch_project(&next, window, cx)
    }

    fn request_project_save(&mut self, cx: &mut Context<Self>) {
        if self.save_pending {
            return;
        }
        self.save_pending = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.save_pending = false;
                view.persist_project_quiet();
                cx.notify();
            });
        })
        .detach();
    }

    fn persist_project_quiet(&mut self) {
        let project = self.model.to_project();
        if let Err(err) = self.store.save_project(&project, self.active, true) {
            self.project_notice = Some(SharedString::from(format!("保存 Project 失败：{err}")));
        }
    }

    // -----------------------------------------------------------------------
    // 激活 / 停用 / 调度
    // -----------------------------------------------------------------------

    /// 进入分列视图（启用状态加载 / 焦点运行时 / watcher 调度）。
    pub fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_at(window, cx, Instant::now());
    }

    /// 同 [`Self::activate`]，但注入调度时钟（测试确定性驱动三档降频）。
    pub fn activate_at(&mut self, window: &mut Window, cx: &mut Context<Self>, now: Instant) {
        self.active = true;
        if self.model.focused_index().is_none()
            && let Some(ix) = self.model.visible_indices().first().copied()
        {
            let _ = self.model.focus(ix);
        }
        let requests = self.scheduler.sync_tiers(&self.model, true, now);
        for request in requests {
            self.dispatch_refresh(request, cx);
        }
        self.apply_focus_runtime(window, cx);
        self.request_project_save(cx);
        cx.notify();
    }

    /// 退出分列视图：丢弃焦点运行时（取消后台任务）与 watcher，停止轮询。
    pub fn deactivate(&mut self, cx: &mut Context<Self>) {
        self.active = false;
        self.stop_focused_runtime(cx);
        self.stop_focused_watch();
        self.focused_attempt = None;
        let _ = self
            .scheduler
            .sync_tiers(&self.model, false, Instant::now());
        self.request_project_save(cx);
        cx.notify();
    }

    fn after_layout_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active {
            let now = Instant::now();
            let requests = self.scheduler.sync_tiers(&self.model, self.active, now);
            for request in requests {
                self.dispatch_refresh(request, cx);
            }
            self.apply_focus_runtime(window, cx);
        }
        self.request_project_save(cx);
        cx.notify();
    }

    fn dispatch_refresh(&mut self, request: RefreshRequest, cx: &mut Context<Self>) {
        match request.reason {
            RefreshReason::VisiblePoll => {
                self.trace_record(&request.path, ColumnLoadKind::VisiblePoll)
            }
            RefreshReason::ShownOnDemand => {
                self.trace_record(&request.path, ColumnLoadKind::ShownOnDemand)
            }
            RefreshReason::InitialVisible | RefreshReason::FocusSwitch | RefreshReason::Manual => {}
            RefreshReason::FocusedEvent => {}
        }
        if request.column_ix < self.model.len() {
            self.refresh_status_for(request.column_ix, cx);
        }
    }

    /// 后台读取单列轻量状态（分支 / ahead-behind / dirty），不触碰历史与 Diff。
    fn refresh_status_for(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(path) = self.model.path_at(ix).map(Path::to_path_buf) else {
            return;
        };
        let key = path_key(&path);
        if self.status_inflight.contains(&key) {
            return;
        }
        self.status_inflight.insert(key.clone());
        self.trace_record(&path, ColumnLoadKind::Status);
        let path_for_thread = path.clone();
        let path_for_update = path.clone();
        let key_for_update = key;
        cx.spawn(async move |this, cx| {
            let info = cx
                .background_executor()
                .spawn(async move { load_lightweight_status(&path_for_thread) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.status_inflight.remove(&key_for_update);
                if view.model.contains_path(&path_for_update) {
                    view.statuses.insert(key_for_update, info);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 当前焦点列应有重加载运行时：仅焦点列创建/保留；切换时先 drop 旧运行时
    /// （取消旧任务）再按需启动新焦点列。
    fn apply_focus_runtime(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let desired = self.model.focused_entry().map(|entry| entry.path.clone());
        if !self.active {
            self.stop_focused_runtime(cx);
            self.stop_focused_watch();
            self.focused_attempt = None;
            return;
        }
        match desired {
            Some(path) => {
                let key = path_key(&path);
                if self.focused_attempt.as_deref() != Some(key.as_str()) {
                    self.stop_focused_runtime(cx);
                    self.focused_attempt = Some(key);
                    if let Some(ix) = self.model.focused_index() {
                        self.start_focused_runtime(ix, window, cx);
                    }
                }
                let same_watch = self
                    .watch
                    .as_ref()
                    .is_some_and(|watch| path_key(&watch.path) == path_key(&path));
                if !same_watch {
                    self.stop_focused_watch();
                    if self.options.watch_enabled {
                        self.start_focused_watch(&path);
                    }
                }
            }
            None => {
                self.stop_focused_runtime(cx);
                self.stop_focused_watch();
                self.focused_attempt = None;
            }
        }
    }

    fn start_focused_runtime(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.model.entry(ix).cloned() else {
            return;
        };
        let key = path_key(&entry.path);
        self.errors.remove(&key);
        let session = match CommitGraphSession::open(&entry.path) {
            Ok(session) => Arc::new(session),
            Err(err) => {
                self.errors.insert(key, format!("打开仓库失败：{err}"));
                return;
            }
        };
        let diff = Arc::new(DiffBridge::new(Arc::clone(&session)));
        let commit_panel = cx.new(|cx| {
            CommitListPanel::with_session_and_diff(
                window,
                cx,
                Arc::clone(&session),
                Arc::clone(&diff),
            )
        });
        let diff_panel = cx.new(|cx| {
            DiffPanel::with_entry(
                window,
                cx,
                SessionEntry {
                    session: Some(Arc::clone(&session)),
                    error: None,
                    diff: Some(Arc::clone(&diff)),
                },
            )
        });
        if let Err(err) = session.ensure_stream_started() {
            self.errors
                .insert(key, format!("启动提交历史流失败：{err}"));
            return;
        }
        self.trace_record(&entry.path, ColumnLoadKind::HistoryStart);
        self.trace_record(&entry.path, ColumnLoadKind::DiffCreated);
        let _ = session.refresh_refs();
        self.runtime = Some(FocusedRuntime {
            path: entry.path,
            session,
            diff,
            commit_panel,
            diff_panel,
        });
    }

    fn stop_focused_runtime(&mut self, _cx: &mut Context<Self>) {
        if let Some(runtime) = self.runtime.take() {
            self.trace_record(&runtime.path, ColumnLoadKind::RuntimeCancel);
            let FocusedRuntime {
                path: _,
                session,
                diff,
                commit_panel,
                diff_panel,
            } = runtime;
            // 丢弃运行时：会话 Arc 引用归零即取消 viewmodels 后台任务。
            drop(diff_panel);
            drop(commit_panel);
            drop(diff);
            drop(session);
        }
    }

    fn start_focused_watch(&mut self, path: &Path) {
        self.watch_error = None;
        match watcher::watch_repo(path) {
            Ok((watcher, rx)) => {
                self.trace_record(path, ColumnLoadKind::WatcherStart);
                self.watch = Some(FocusedWatch {
                    path: path.to_path_buf(),
                    watcher,
                    rx,
                });
            }
            Err(err) => {
                self.watch_error = Some(format!("监听失败：{err}"));
            }
        }
    }

    fn stop_focused_watch(&mut self) {
        if let Some(watch) = self.watch.take() {
            self.trace_record(&watch.path, ColumnLoadKind::WatcherStop);
            drop(watch);
        }
    }

    // -----------------------------------------------------------------------
    // 主线程泵：watcher 实时事件 + 可见列 ≥2s 慢轮询 + 隐藏列按需
    // -----------------------------------------------------------------------

    pub fn poll_pump(&mut self, cx: &mut Context<Self>) -> bool {
        self.poll_pump_at(Instant::now(), cx)
    }

    /// 同 [`Self::poll_pump`]，注入当前时刻（测试可推进时钟验证 ≥2s 慢轮询
    /// 与隐藏列按需刷新，无需真实等待）。
    pub fn poll_pump_at(&mut self, now: Instant, cx: &mut Context<Self>) -> bool {
        if !self.active {
            return false;
        }
        let mut changed = false;
        let mut batches: Vec<ChangeBatch> = Vec::new();
        if let Some(watch) = &self.watch {
            while let Ok(batch) = watch.rx.try_recv() {
                if !batch.is_empty() {
                    batches.push(batch);
                }
            }
        }
        if !batches.is_empty() {
            let focused_path = self.watch.as_ref().map(|watch| watch.path.clone());
            if let Some(path) = focused_path {
                let any_refs = batches.iter().any(ChangeBatch::refs_changed);
                if self.scheduler.request_focused_event(&path, now) {
                    if let Some(ix) = self.model.index_of_path(&path) {
                        self.refresh_status_for(ix, cx);
                        changed = true;
                    }
                    if let Some(runtime) = &self.runtime
                        && path_key(&runtime.path) == path_key(&path)
                        && any_refs
                    {
                        let _ = runtime.session.reload_commits();
                        runtime.session.refresh_refs();
                        self.trace_record(&path, ColumnLoadKind::HistoryStart);
                    }
                }
            }
        }
        let requests = self.scheduler.sync_tiers(&self.model, self.active, now);
        for request in requests {
            self.dispatch_refresh(request, cx);
            changed = true;
        }
        let polls = self.scheduler.tick(&self.model, now);
        for request in polls {
            self.dispatch_refresh(request, cx);
            changed = true;
        }
        if changed {
            cx.notify();
        }
        changed
    }

    // -----------------------------------------------------------------------
    // 渲染
    // -----------------------------------------------------------------------

    fn header_accessible_label(&self, ix: usize, entry: &ColumnEntry) -> String {
        let status = self.statuses.get(&path_key(&entry.path));
        let branch = status
            .map(RepoStatusInfo::branch_label)
            .unwrap_or_else(|| "—".to_string());
        let ahead = status.and_then(|info| info.ahead).unwrap_or(0);
        let behind = status.and_then(|info| info.behind).unwrap_or(0);
        let dirty = status.and_then(|info| info.dirty).unwrap_or(0);
        format!(
            "列 {ix} {} · {} · 分支 {branch} · ↑{ahead} ↓{behind} · dirty {dirty} · 焦点 {}",
            repo_label(&entry.path),
            self.model.tier(ix).label(),
            if self.model.focused_index() == Some(ix) {
                1
            } else {
                0
            }
        )
    }

    fn render_project_bar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let visible = self.model.visible_len();
        let hidden = self.model.hidden_indices().len();
        let summary = format!(
            "Project: {} · 可见 {visible}/{} · 隐藏 {hidden} · Project 文件 projects.json",
            self.model.project_name(),
            self.model.max_visible()
        );
        let notice = self.project_notice.clone();
        h_flex()
            .id(ElementId::Name(SharedString::from("columns-project-bar")))
            .test_support()
            .w_full()
            .flex_none()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .bg(rgb(0x161b22))
            .border_b_1()
            .border_color(border)
            .text_size(px(11.0))
            .child(
                div()
                    .id(ElementId::Name(SharedString::from(
                        "columns-project-summary",
                    )))
                    .test_support()
                    .aria_label(SharedString::from(summary.clone()))
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(foreground)
                    .child(SharedString::from(summary)),
            )
            .when_some(notice, |bar, notice| {
                bar.child(
                    div()
                        .id(ElementId::Name(SharedString::from("columns-notice")))
                        .test_support()
                        .max_w(px(320.0))
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_color(muted)
                        .child(notice),
                )
            })
            .child(self.project_bar_button(
                "columns-save-project",
                "保存 Project",
                cx,
                |this, _window, cx| {
                    let _ = this.save_current_project(cx);
                },
            ))
            .child(self.project_bar_button(
                "columns-cycle-project",
                "切换 Project",
                cx,
                |this, window, cx| {
                    let _ = this.cycle_project(window, cx);
                },
            ))
            .into_any_element()
    }

    fn project_bar_button(
        &self,
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let on_click = std::rc::Rc::new(on_click);
        div()
            .id(ElementId::Name(SharedString::from(id)))
            .test_support()
            .aria_label(SharedString::from(label))
            .flex_none()
            .px_2()
            .py_0p5()
            .rounded_sm()
            .border_1()
            .border_color(border)
            .text_color(muted)
            .hover(move |el| el.bg(rgb(0x1f2937)).text_color(foreground))
            .on_click(cx.listener(move |this, _event, window, cx| {
                on_click(this, window, cx);
                cx.notify();
            }))
            .child(label)
            .into_any_element()
    }

    fn render_collapsed_bar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let mut hidden_entries: Vec<(usize, bool)> = self
            .model
            .collapsed_indices()
            .into_iter()
            .map(|ix| (ix, true))
            .collect();
        hidden_entries.extend(
            self.model
                .overflow_indices()
                .into_iter()
                .map(|ix| (ix, false)),
        );
        hidden_entries.sort_by_key(|(ix, _)| *ix);
        let mut bar = h_flex()
            .id(ElementId::Name(SharedString::from("columns-collapsed-bar")))
            .test_support()
            .w_full()
            .flex_none()
            .px_2()
            .py_1()
            .gap_1()
            .items_center()
            .bg(rgb(0x141a22))
            .border_b_1()
            .border_color(border)
            .text_size(px(10.5))
            .text_color(muted);
        if hidden_entries.is_empty() {
            return bar
                .child(SharedString::from(
                    "无折叠列（折叠的列会以标签形式出现在这里，可点击恢复）",
                ))
                .into_any_element();
        }
        bar = bar.child(SharedString::from("折叠/隐藏列："));
        for (ix, collapsed) in hidden_entries {
            let Some(entry) = self.model.entry(ix).cloned() else {
                continue;
            };
            let id = if collapsed {
                format!("column-collapsed-tab-{ix}")
            } else {
                format!("column-overflow-tab-{ix}")
            };
            let label = format!(
                "{}{}",
                repo_label(&entry.path),
                if collapsed {
                    "（折叠）"
                } else {
                    "（超限）"
                }
            );
            let target_ix = ix;
            let restore = collapsed;
            bar = bar.child(
                div()
                    .id(ElementId::Name(SharedString::from(id)))
                    .test_support()
                    .aria_label(SharedString::from(label.clone()))
                    .flex_none()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(border)
                    .text_color(foreground)
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(cx.listener(move |this, _event, window, cx| {
                        if restore {
                            let _ = this.restore_column(target_ix, window, cx);
                        } else {
                            let _ = this.focus_column(target_ix, window, cx);
                        }
                    }))
                    .child(SharedString::from(label)),
            );
        }
        bar.into_any_element()
    }

    fn render_column(
        &mut self,
        ix: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let Some(entry) = self.model.entry(ix).cloned() else {
            return div().into_any_element();
        };
        let key = path_key(&entry.path);
        let focused = self.model.focused_index() == Some(ix);
        let tier = self.model.tier(ix);
        let status = self.statuses.get(&key).cloned();
        let error = self.column_error_message(ix);
        let width = clamp_width(entry.width);
        let label = self.header_accessible_label(ix, &entry);
        let name = repo_label(&entry.path);
        let path_text = display_path(&entry.path);
        let header_bg: gpui_kit::Hsla = if focused {
            rgb(0x24304a).into()
        } else {
            rgb(0x161b22).into()
        };

        // 列头：仓库名 + 分支 + 状态 chips（复用 #87 轻量状态）+ 折叠按钮。
        let mut header = h_flex()
            .id(ElementId::Name(SharedString::from(format!(
                "column-header-{ix}"
            ))))
            .test_support()
            .aria_label(SharedString::from(label))
            .w_full()
            .flex_none()
            .px_2()
            .py_1()
            .gap_1()
            .items_center()
            .bg(header_bg)
            .border_b_1()
            .border_color(border)
            .on_click(cx.listener(move |this, _event, window, cx| {
                let _ = this.focus_column(ix, window, cx);
            }))
            .child(
                div()
                    .flex_none()
                    .max_w(px(120.0))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(12.0))
                    .text_color(if focused {
                        rgb(0xdde6f0).into()
                    } else {
                        foreground
                    })
                    .child(SharedString::from(name.clone())),
            );
        if focused {
            header = header.child(chip_el("焦点", rgb(0x4c8bf5).into()));
        }
        match &status {
            Some(info) if info.phase == RepoStatusPhase::Ready => {
                header = header.child(chip_el(
                    info.branch_label(),
                    if info.detached {
                        rgb(0xe5b445).into()
                    } else {
                        rgb(0x4c8bf5).into()
                    },
                ));
                if let (Some(ahead), Some(behind)) = (info.ahead, info.behind) {
                    header = header.child(chip_el(
                        format!("↑{ahead} ↓{behind}"),
                        if ahead > 0 || behind > 0 {
                            rgb(0x2fbf71).into()
                        } else {
                            muted
                        },
                    ));
                }
                if let Some(dirty) = info.dirty {
                    header = header.child(chip_el(
                        format!("dirty {dirty}"),
                        if dirty > 0 {
                            rgb(0xe5b445).into()
                        } else {
                            muted
                        },
                    ));
                }
            }
            Some(info) if info.phase == RepoStatusPhase::Error => {
                header = header.child(chip_el("状态错误", rgb(0xef6e5e).into()));
            }
            _ => {
                header = header.child(chip_el("状态…", muted));
            }
        }
        header = header.child(div().flex_1());
        header = header.child(
            div()
                .id(ElementId::Name(SharedString::from(format!(
                    "column-collapse-{ix}"
                ))))
                .test_support()
                .aria_label(SharedString::from("折叠为标签"))
                .flex_none()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .border_1()
                .border_color(border)
                .text_size(px(10.0))
                .text_color(muted)
                .hover(|el| el.bg(rgb(0x1f2937)).text_color(foreground))
                .on_click(cx.listener(move |this, _event, window, cx| {
                    let _ = this.collapse_column(ix, window, cx);
                    cx.stop_propagation();
                }))
                .child("折叠"),
        );
        header = header.child(
            div()
                .id(ElementId::Name(SharedString::from(format!(
                    "column-close-{ix}"
                ))))
                .test_support()
                .aria_label(SharedString::from("关闭列"))
                .flex_none()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .border_1()
                .border_color(border)
                .text_size(px(10.0))
                .text_color(muted)
                .hover(|el| el.bg(rgb(0x1f2937)).text_color(foreground))
                .on_click(cx.listener(move |this, _event, window, cx| {
                    let _ = this.close_column(ix, window, cx);
                    cx.stop_propagation();
                }))
                .child("×"),
        );

        let body: AnyElement = if let Some(error) = error {
            self.render_error_body(ix, &name, &error, cx)
        } else if focused {
            self.render_focused_body(ix, cx)
        } else {
            self.render_lightweight_body(ix, &name, &path_text, &status)
        };

        let body_wrapped = div()
            .id(ElementId::Name(SharedString::from(format!(
                "column-body-{ix}"
            ))))
            .test_support()
            .aria_label(SharedString::from(format!(
                "{} 列体（{}）",
                name,
                match tier {
                    ColumnTier::Focused => "焦点列：提交列表 + Diff",
                    ColumnTier::Visible => "可见列：仅轻量状态",
                    ColumnTier::Hidden => "隐藏列",
                }
            )))
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_hidden()
            .child(body);

        v_flex()
            .id(ElementId::Name(SharedString::from(format!("column-{ix}"))))
            .test_support()
            .aria_label(SharedString::from(format!("{name}（{}）", tier.label())))
            .h_full()
            .min_h_0()
            .min_w(px(MIN_COLUMN_WIDTH))
            .max_w(px(MAX_COLUMN_WIDTH))
            .flex_basis(px(width))
            .flex_grow_0()
            .flex_shrink_1()
            .border_r_1()
            .border_color(border)
            .child(header)
            .child(body_wrapped)
            .into_any_element()
    }

    fn render_focused_body(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let key = self.model.path_at(ix).map(path_key);
        match &self.runtime {
            Some(runtime) if key.as_deref() == Some(path_key(&runtime.path).as_str()) => v_flex()
                .size_full()
                .min_h_0()
                .gap_0()
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(runtime.commit_panel.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .child(runtime.diff_panel.clone()),
                )
                .into_any_element(),
            _ => v_flex()
                .size_full()
                .p_3()
                .gap_2()
                .text_size(px(11.0))
                .text_color(muted)
                .child(SharedString::from("焦点列：正在按需加载提交列表与 Diff…"))
                .into_any_element(),
        }
    }

    fn render_lightweight_body(
        &self,
        ix: usize,
        name: &str,
        path_text: &str,
        status: &Option<RepoStatusInfo>,
    ) -> AnyElement {
        let line = match status {
            Some(info) if info.phase == RepoStatusPhase::Ready => {
                let ahead = info.ahead.unwrap_or(0);
                let behind = info.behind.unwrap_or(0);
                let dirty = info.dirty.unwrap_or(0);
                format!(
                    "{name} · 分支 {} · ↑{ahead} ↓{behind} · dirty {dirty} · 仅轻量状态（未加载提交历史与 Diff）",
                    info.branch_label()
                )
            }
            Some(info) if info.phase == RepoStatusPhase::Error => format!(
                "{name} · 状态读取失败：{}",
                info.error.clone().unwrap_or_default()
            ),
            _ => format!("{name} · 正在读取轻量状态…"),
        };
        v_flex()
            .size_full()
            .min_h_0()
            .min_w_0()
            .p_3()
            .gap_2()
            .text_size(px(11.0))
            .child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "column-status-line-{ix}"
                    ))))
                    .test_support()
                    .aria_label(SharedString::from(line.clone()))
                    .whitespace_normal()
                    .text_color(rgb(0xb9c4d0))
                    .child(SharedString::from(line)),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(0x7d8590))
                    .whitespace_normal()
                    .child(SharedString::from(format!(
                        "路径：{path_text} · 点击列头聚焦后按需加载提交列表 + Diff（非焦点列不加载历史与 Diff）"
                    ))),
            )
            .into_any_element()
    }

    fn render_error_body(
        &self,
        ix: usize,
        name: &str,
        error: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let error = error.to_string();
        v_flex()
            .size_full()
            .min_h_0()
            .min_w_0()
            .p_3()
            .gap_2()
            .text_size(px(11.0))
            .child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "column-error-{ix}"
                    ))))
                    .test_support()
                    .aria_label(SharedString::from(error.clone()))
                    .whitespace_normal()
                    .text_color(rgb(0xef6e5e))
                    .child(SharedString::from(format!(
                        "列错误（已隔离，不影响其他列）：{name} · {error}"
                    ))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "column-retry-{ix}"
                            ))))
                            .test_support()
                            .aria_label(SharedString::from("重试"))
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(border)
                            .text_color(foreground)
                            .hover(|el| el.bg(rgb(0x1f2937)))
                            .on_click(cx.listener(move |this, _event, window, cx| {
                                let _ = this.retry_column(ix, window, cx);
                            }))
                            .child("重试"),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "column-error-close-{ix}"
                            ))))
                            .test_support()
                            .aria_label(SharedString::from("关闭列"))
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(border)
                            .text_color(muted)
                            .hover(|el| el.bg(rgb(0x1f2937)).text_color(foreground))
                            .on_click(cx.listener(move |this, _event, window, cx| {
                                let _ = this.close_column(ix, window, cx);
                            }))
                            .child("关闭"),
                    ),
            )
            .into_any_element()
    }

    fn render_resize_handle(&self, column_ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        div()
            .id(ElementId::Name(SharedString::from(format!(
                "column-resize-{column_ix}"
            ))))
            .test_support()
            .aria_label(SharedString::from("拖拽调整列宽"))
            .flex_none()
            .w(px(crate::columns::model::COLUMN_RESIZE_HANDLE_WIDTH))
            .h_full()
            .bg(rgb(0x161b22))
            .border_l_1()
            .border_r_1()
            .border_color(border)
            .hover(|el| el.bg(rgb(0x4c8bf5)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _window, cx| {
                    let start_width = this
                        .model
                        .entry(column_ix)
                        .map(|entry| entry.width)
                        .unwrap_or(DEFAULT_COLUMN_WIDTH);
                    this.resize_anchor = Some(ResizeAnchor {
                        column_ix,
                        start_pointer_x: f32::from(event.position.x),
                        start_width,
                    });
                    cx.stop_propagation();
                }),
            )
            .on_drag(ColumnResizeDrag, |_drag, _offset, _window, cx| {
                cx.new(|_| ResizeDragGhost)
            })
            .into_any_element()
    }
}

impl Render for ColumnsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;

        let mut root = v_flex()
            .id(ElementId::Name(SharedString::from("columns-root")))
            .test_support()
            .size_full()
            .min_h_0()
            .min_w_0()
            .bg(theme.background)
            .text_color(foreground)
            .on_drag_move::<ColumnResizeDrag>(cx.listener(
                |this, event: &gpui_kit::DragMoveEvent<ColumnResizeDrag>, _window, cx| {
                    let Some(anchor) = this.resize_anchor else {
                        return;
                    };
                    let pointer_x = f32::from(event.event.position.x);
                    let width = anchor.start_width + (pointer_x - anchor.start_pointer_x);
                    if this.model.resize_column(anchor.column_ix, width).is_some() {
                        this.request_project_save(cx);
                        cx.notify();
                    }
                },
            ))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _event, _window, cx| {
                    if this.resize_anchor.take().is_some() {
                        this.request_project_save(cx);
                        cx.notify();
                    }
                }),
            )
            .child(self.render_project_bar(cx))
            .child(self.render_collapsed_bar(cx));

        if self.model.is_empty() {
            root = root.child(
                div()
                    .id(ElementId::Name(SharedString::from("columns-empty")))
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px_4()
                    .text_size(px(11.5))
                    .text_color(muted)
                    .whitespace_normal()
                    .child(SharedString::from(
                        "分列视图暂无仓库：在左侧仓库列表右键「打开为分列」把仓库加入分列（每仓库一列，可见上限 6 列；非焦点列仅显示轻量状态行）",
                    )),
            );
        } else {
            let mut row = h_flex()
                .id(ElementId::Name(SharedString::from("columns-row")))
                .test_support()
                .w_full()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_hidden();
            let visible = self.model.visible_indices();
            if visible.is_empty() {
                row = row.child(
                    div()
                        .flex_1()
                        .p_3()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(SharedString::from("所有列均已折叠：点击上方折叠标签恢复列")),
                );
            } else {
                for (pos, ix) in visible.iter().copied().enumerate() {
                    if pos > 0 {
                        let prev_ix = visible[pos - 1];
                        row = row.child(self.render_resize_handle(prev_ix, cx));
                    }
                    row = row.child(self.render_column(ix, _window, cx));
                }
            }
            root = root.child(row);
        }
        let _ = border;
        root
    }
}

fn chip_el(label: impl Into<SharedString>, color: gpui_kit::Hsla) -> AnyElement {
    div()
        .flex_none()
        .px_1()
        .rounded_sm()
        .bg(color.opacity(0.16))
        .text_color(color)
        .text_size(px(10.0))
        .child(label.into())
        .into_any_element()
}

fn repo_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| display_path(path))
}

fn spawn_columns_pump(cx: &mut Context<ColumnsView>) {
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            if this
                .update(cx, |view, cx| {
                    view.poll_pump(cx);
                })
                .is_err()
            {
                return;
            }
        }
    })
    .detach();
}

/// 启动时供 Workbench 决定是否恢复分列模式（读取 `projects.json`）。
pub fn load_restored_columns_mode(state_dir: &Path) -> bool {
    ProjectStore::new(state_dir)
        .load()
        .map(|file| file.columns_mode && file.active().is_some_and(|p| !p.columns.is_empty()))
        .unwrap_or(false)
}

/// 测试/诊断：Project 文件路径。
pub fn projects_file(state_dir: &Path) -> PathBuf {
    ProjectStore::new(state_dir).file()
}
