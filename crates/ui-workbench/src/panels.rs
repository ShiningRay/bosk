//! Workbench 面板：Dock 里可拖拽/停靠/序列化的最小占位实现。
//!
//! 每个面板 = 实现 [`BasePanel`]（行为：panel_name 参与持久化）+
//! `gpui_kit::component::dock::Panel`（外观：标题栏文案）+ Render/Focusable。
//! 名称（"SidebarPanel" 等）写入布局 JSON，经
//! [`register_workbench_panels`] 的 builder 在恢复时重建——改名即断恢复，
//! 一经定稿不得更改。
//!
//! 已挂载：#18 Commit Graph（[`CommitListPanel`] → [`CommitGraphView`]，接
//! viewmodels `RepoSession`）、#17 Sidebar（[`SidebarView`]，refs 分组树 +
//! 虚拟 Tree + 过滤 + 右键菜单骨架 + 跳转 Commit Graph）、#19 Diff
//! ([`DiffPanel`])、#20 Status（[`StatusPanel`] → [`StatusView`]，分组
//! 虚拟列表 + watcher 防抖刷新）、#66 GitHub PR（[`PullRequestPanel`]，
//! 只读 PR 列表 / 详情 / checks / diff）、#96 提交 / Amend（[`CommitPanel`]
//! → [`crate::commit_panel::CommitView`]，暂存列表 + 信息编辑框 +
//! 提交/Amend + 钩子输出）、#94 冲突解决（[`ConflictPanel`] →
//! [`crate::conflict_panel::ConflictView`]，三方可视化 + 逐 hunk 选择 +
//! 显式 apply/stage/Continue/Abort）。Dock 位置由布局 JSON 决定，不在面板内写死。

use gpui_kit::WeakEntity;
use gpui_kit::component::dock::{
    BasePanel, DockArea, DockLayout, DockPlacement, Panel as DockPanel, PanelEvent, panel_handle,
    register_panel,
};
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, ElementId, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div,
    px,
};
use serde_json::json;

use crate::commit_graph::{CommitGraphSession, CommitGraphView, SessionEntry, SessionRegistry};
use crate::commit_panel::CommitView;
use crate::conflict_panel::{ConflictDemoRun, ConflictView};
use crate::diff_view::{DiffBridge, DiffPanelView};
use crate::repo_list::RepoListAutoFocus;
use crate::sidebar::SidebarView;
use crate::status_view::{StatusBenchRun, StatusView};

pub use crate::batch_ui::{BATCH_PANEL, BatchDemoRun, BatchPanel};
pub use crate::pr_panel::{PR_PANEL, PullRequestPanel};
pub use crate::repo_list::{REPO_LIST_PANEL, RepoListPanel};

/// 面板名（持久化契约，冻结）。
pub const SIDEBAR_PANEL: &str = "SidebarPanel";
pub const COMMIT_LIST_PANEL: &str = "CommitListPanel";
pub const DIFF_PANEL: &str = "DiffPanel";
pub const STATUS_PANEL: &str = "StatusPanel";
pub const COMMIT_PANEL: &str = "CommitPanel";
pub const CONFLICT_PANEL: &str = "ConflictPanel";

/// 默认 Dock 布局的区域尺寸（逻辑像素）。
pub const LEFT_DOCK_SIZE: Pixels = px(300.0);
pub const BOTTOM_DOCK_SIZE: Pixels = px(220.0);

// ---------------------------------------------------------------------------
// PR 面板标签页注册表（侧栏 / 提交图 PR 徽标点击 → 切换到 PR 面板标签）
// ---------------------------------------------------------------------------

/// DockArea EntityId → PullRequestPanel EntityId（每标签一份；面板恢复 /
/// 默认装配时 attach，窗口释放时 detach）。
#[derive(Default)]
pub struct PrPanelRegistry {
    entries: std::collections::HashMap<EntityId, EntityId>,
}

impl gpui_kit::Global for PrPanelRegistry {}

impl PrPanelRegistry {
    pub fn attach(cx: &mut App, area_id: EntityId, panel_id: EntityId) {
        cx.default_global::<PrPanelRegistry>()
            .entries
            .insert(area_id, panel_id);
    }

    pub fn lookup(cx: &App, area_id: EntityId) -> Option<EntityId> {
        cx.try_global::<PrPanelRegistry>()
            .and_then(|registry| registry.entries.get(&area_id).copied())
    }

    pub fn detach(cx: &mut App, area_id: EntityId) {
        if cx.has_global::<PrPanelRegistry>() {
            cx.global_mut::<PrPanelRegistry>().entries.remove(&area_id);
        }
    }
}

// ---------------------------------------------------------------------------
// 冲突面板注册表（横幅「打开冲突面板」→ 选中活动标签的 ConflictPanel 签）
// ---------------------------------------------------------------------------

/// DockArea EntityId → ConflictPanel 弱实体（每标签一份；面板恢复 / 默认
/// 装配时 attach，窗口释放时 detach）。
#[derive(Default)]
pub struct ConflictPanelRegistry {
    entries: std::collections::HashMap<EntityId, WeakEntity<ConflictPanel>>,
}

impl gpui_kit::Global for ConflictPanelRegistry {}

impl ConflictPanelRegistry {
    /// 记录某标签 DockArea 的冲突面板。
    pub fn attach(cx: &mut App, area_id: EntityId, panel: WeakEntity<ConflictPanel>) {
        cx.default_global::<ConflictPanelRegistry>()
            .entries
            .insert(area_id, panel);
    }

    /// 查弱实体引用（升级可能失败 = 面板已释放）。
    pub fn lookup(cx: &App, area_id: EntityId) -> Option<WeakEntity<ConflictPanel>> {
        cx.try_global::<ConflictPanelRegistry>()
            .and_then(|registry| registry.entries.get(&area_id).cloned())
    }

    /// 查已升级的面板实体（横幅读取冲突状态 / 切换面板签用）。
    pub fn entity(cx: &App, area_id: EntityId) -> Option<Entity<ConflictPanel>> {
        Self::lookup(cx, area_id).and_then(|weak| weak.upgrade())
    }

    /// 解除某标签的映射。
    pub fn detach(cx: &mut App, area_id: EntityId) {
        if cx.has_global::<ConflictPanelRegistry>() {
            cx.global_mut::<ConflictPanelRegistry>()
                .entries
                .remove(&area_id);
        }
    }
}

/// 点击冲突横幅时切换到所属标签的冲突面板（若面板尚未构建则静默忽略）。
pub fn activate_conflict_panel(
    area: Option<&WeakEntity<DockArea>>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(area) = area.and_then(|area| area.upgrade()) else {
        return;
    };
    let Some(panel_entity) = ConflictPanelRegistry::entity(cx, area.entity_id()) else {
        return;
    };
    let panel_id = gpui_kit::component::dock::PanelId::from(panel_entity.entity_id());
    area.update(cx, |area, cx| area.select_panel(panel_id, window, cx));
}

/// 点击 PR 徽标时切换到所属标签的 PR 面板（若面板尚未构建则静默忽略；
/// `select_panel` 对未知/已显示标签是幂等的）。
pub fn activate_pr_panel(area: Option<&WeakEntity<DockArea>>, window: &mut Window, cx: &mut App) {
    let Some(area) = area.and_then(|area| area.upgrade()) else {
        return;
    };
    let Some(panel_entity_id) = PrPanelRegistry::lookup(cx, area.entity_id()) else {
        return;
    };
    let panel_id = gpui_kit::component::dock::PanelId::from(panel_entity_id);
    area.update(cx, |area, cx| area.select_panel(panel_id, window, cx));
}

// ---------------------------------------------------------------------------
// 仓库列表面板注册表（#87；测试与跨面板定位用）
// ---------------------------------------------------------------------------

/// DockArea EntityId → RepoListPanel 弱实体（每标签一份；面板恢复 / 默认
/// 装配时 attach，窗口释放时 detach）。
#[derive(Default)]
pub struct RepoListPanelRegistry {
    entries: std::collections::HashMap<EntityId, WeakEntity<RepoListPanel>>,
}

impl gpui_kit::Global for RepoListPanelRegistry {}

impl RepoListPanelRegistry {
    pub fn attach(cx: &mut App, area_id: EntityId, panel: WeakEntity<RepoListPanel>) {
        cx.default_global::<RepoListPanelRegistry>()
            .entries
            .insert(area_id, panel);
    }

    pub fn lookup(cx: &App, area_id: EntityId) -> Option<WeakEntity<RepoListPanel>> {
        cx.try_global::<RepoListPanelRegistry>()
            .and_then(|registry| registry.entries.get(&area_id).cloned())
    }

    pub fn entity(cx: &App, area_id: EntityId) -> Option<Entity<RepoListPanel>> {
        Self::lookup(cx, area_id).and_then(|weak| weak.upgrade())
    }

    pub fn detach(cx: &mut App, area_id: EntityId) {
        if cx.has_global::<RepoListPanelRegistry>() {
            cx.global_mut::<RepoListPanelRegistry>()
                .entries
                .remove(&area_id);
        }
    }
}

// ---------------------------------------------------------------------------
// 批量操作面板注册表（#89；测试与跨面板定位用）
// ---------------------------------------------------------------------------

/// DockArea EntityId → BatchPanel 弱实体（每标签一份；面板恢复 / 默认
/// 装配时 attach，窗口释放时 detach）。
#[derive(Default)]
pub struct BatchPanelRegistry {
    entries: std::collections::HashMap<EntityId, WeakEntity<BatchPanel>>,
}

impl gpui_kit::Global for BatchPanelRegistry {}

impl BatchPanelRegistry {
    /// 记录某标签的批量面板。
    pub fn attach(cx: &mut App, area_id: EntityId, panel: WeakEntity<BatchPanel>) {
        cx.default_global::<BatchPanelRegistry>()
            .entries
            .insert(area_id, panel);
    }

    /// 查弱实体引用。
    pub fn lookup(cx: &App, area_id: EntityId) -> Option<WeakEntity<BatchPanel>> {
        cx.try_global::<BatchPanelRegistry>()
            .and_then(|registry| registry.entries.get(&area_id).cloned())
    }

    /// 查已升级面板实体。
    pub fn entity(cx: &App, area_id: EntityId) -> Option<Entity<BatchPanel>> {
        Self::lookup(cx, area_id).and_then(|weak| weak.upgrade())
    }

    /// 解除某标签的映射。
    pub fn detach(cx: &mut App, area_id: EntityId) {
        if cx.has_global::<BatchPanelRegistry>() {
            cx.global_mut::<BatchPanelRegistry>()
                .entries
                .remove(&area_id);
        }
    }
}

// ---------------------------------------------------------------------------
// Sidebar（左 dock；#17：分支 / 远程 / 标签树）
// ---------------------------------------------------------------------------

pub struct SidebarPanel {
    focus: FocusHandle,
    view: Option<SidebarView>,
    /// 无会话时的占位说明（注册表未命中 / 仓库打开失败的透出）。
    placeholder: SharedString,
}

impl SidebarPanel {
    /// 面板构建的正式入口：按 DockArea EntityId 从注册表取该标签的会话
    /// （与 [`CommitListPanel::for_area`] 同一装配纪律）。
    pub fn for_area(
        window: &mut Window,
        cx: &mut Context<Self>,
        area_id: Option<EntityId>,
    ) -> Self {
        let entry = area_id
            .and_then(|id| SessionRegistry::lookup(cx, id))
            .unwrap_or_default();
        Self::with_entry(window, cx, entry, None)
    }

    /// 面板构建入口（带所属 DockArea 弱引用；默认装配 / 恢复 builder 用）。
    pub fn for_area_in_area(
        window: &mut Window,
        cx: &mut Context<Self>,
        area_id: Option<EntityId>,
        area: Option<WeakEntity<DockArea>>,
    ) -> Self {
        let entry = area_id
            .and_then(|id| SessionRegistry::lookup(cx, id))
            .unwrap_or_default();
        Self::with_entry(window, cx, entry, area)
    }

    /// 以显式会话构建（测试注入 / 特殊装配路径用）。
    pub fn with_session(
        window: &mut Window,
        cx: &mut Context<Self>,
        session: std::sync::Arc<CommitGraphSession>,
    ) -> Self {
        Self::with_entry(
            window,
            cx,
            SessionEntry {
                session: Some(session),
                error: None,
                diff: None,
            },
            None,
        )
    }

    fn with_entry(
        window: &mut Window,
        cx: &mut Context<Self>,
        entry: SessionEntry,
        area: Option<WeakEntity<DockArea>>,
    ) -> Self {
        let focus = cx.focus_handle();
        match entry.session {
            Some(session) => {
                let mut view = SidebarView::new(session, window, cx);
                view.set_area(area.clone());
                Self {
                    focus,
                    view: Some(view),
                    placeholder: SharedString::from(""),
                }
            }
            None => Self {
                focus,
                view: None,
                placeholder: SharedString::from(
                    entry
                        .error
                        .unwrap_or_else(|| "Sidebar：未连接仓库会话（#17）".to_string()),
                ),
            },
        }
    }

    /// Sidebar 视图（会话已连接时）。
    pub fn sidebar_view(&self) -> Option<&SidebarView> {
        self.view.as_ref()
    }

    /// Sidebar 视图（可变；刷新/过滤/跳转入口，测试与泵共用）。
    pub fn sidebar_view_mut(&mut self) -> Option<&mut SidebarView> {
        self.view.as_mut()
    }
}

impl BasePanel for SidebarPanel {
    fn panel_name(&self) -> &'static str {
        SIDEBAR_PANEL
    }
}

impl DockPanel for SidebarPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if self.view.is_some() {
            SharedString::from("Sidebar · 分支 / 远程 / 标签")
        } else {
            SharedString::from("Sidebar · 未连接仓库")
        }
    }
}

impl EventEmitter<PanelEvent> for SidebarPanel {}
impl Focusable for SidebarPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for SidebarPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        match self.view.as_mut() {
            Some(view) => view.render(cx),
            None => v_flex()
                .size_full()
                .text_color(cx.theme().foreground)
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(self.placeholder.clone()),
                ),
        }
    }
}

// ---------------------------------------------------------------------------
// CommitList（center；#18：真正的 Commit Graph 视图，接 RepoSession）
// ---------------------------------------------------------------------------

/// 中心区 Commit Graph 面板（issue #18）。面板名冻结为 `CommitListPanel`
///（持久化契约）；内容实现见 [`CommitGraphView`]（泳道 + 跳转 + 流式快照）。
pub struct CommitListPanel {
    focus: FocusHandle,
    graph: Option<CommitGraphView>,
    /// 无会话时的占位说明（注册表未命中 / 仓库打开失败的透出）。
    placeholder: SharedString,
}

impl CommitListPanel {
    /// 不查注册表的构建（测试与无仓库上下文路径）：占位视图。
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_entry(window, cx, SessionEntry::default(), None)
    }

    /// 以显式会话构建（测试注入 / 特殊装配路径用）。
    pub fn with_session(
        window: &mut Window,
        cx: &mut Context<Self>,
        session: std::sync::Arc<CommitGraphSession>,
    ) -> Self {
        Self::with_entry(
            window,
            cx,
            SessionEntry {
                session: Some(session),
                error: None,
                diff: None,
            },
            None,
        )
    }

    /// 以显式会话 + Diff 桥构建（分列视图 #50 的焦点列复用 Commit Graph +
    /// Diff 视图：两块面板共享同一会话与选中广播桥）。
    pub fn with_session_and_diff(
        window: &mut Window,
        cx: &mut Context<Self>,
        session: std::sync::Arc<CommitGraphSession>,
        diff: std::sync::Arc<DiffBridge>,
    ) -> Self {
        Self::with_entry(
            window,
            cx,
            SessionEntry {
                session: Some(session),
                error: None,
                diff: Some(diff),
            },
            None,
        )
    }

    /// 面板构建的正式入口：按 DockArea EntityId 从注册表取该标签的会话。
    /// 两条装配路径都经此收口——
    /// - 默认布局（`install_default_layout`）：area 实体 id 直查；
    /// - 布局恢复（`register_workbench_panels` 的 builder）：经
    ///   `PanelBuildContext::dock_area` 解析 id 后同查。
    pub fn for_area(
        window: &mut Window,
        cx: &mut Context<Self>,
        area_id: Option<EntityId>,
    ) -> Self {
        let entry = area_id
            .and_then(|id| SessionRegistry::lookup(cx, id))
            .unwrap_or_default();
        Self::with_entry(window, cx, entry, None)
    }

    /// 面板构建入口（带所属 DockArea 弱引用；默认装配 / 恢复 builder 用）。
    pub fn for_area_in_area(
        window: &mut Window,
        cx: &mut Context<Self>,
        area_id: Option<EntityId>,
        area: Option<WeakEntity<DockArea>>,
    ) -> Self {
        let entry = area_id
            .and_then(|id| SessionRegistry::lookup(cx, id))
            .unwrap_or_default();
        Self::with_entry(window, cx, entry, area)
    }

    fn with_entry(
        window: &mut Window,
        cx: &mut Context<Self>,
        entry: SessionEntry,
        area: Option<WeakEntity<DockArea>>,
    ) -> Self {
        let focus = cx.focus_handle();
        match (entry.session, entry.diff) {
            (Some(session), diff) => {
                // Diff 桥的选中广播（issue #19）：无桥（旧测试路径）时退化为
                // 默认空 hub（发布静默丢弃）。
                let hub = diff
                    .as_ref()
                    .map(|bridge| bridge.hub().clone())
                    .unwrap_or_default();
                Self {
                    focus,
                    graph: Some(CommitGraphView::new(session, hub, area.clone(), window, cx)),
                    placeholder: SharedString::from(""),
                }
            }
            (None, _) => Self {
                focus,
                graph: None,
                placeholder: SharedString::from(
                    entry
                        .error
                        .unwrap_or_else(|| "Commit Graph：未连接仓库会话（#18）".to_string()),
                ),
            },
        }
    }

    /// Commit Graph 视图（会话已连接时）。
    pub fn graph_view(&self) -> Option<&CommitGraphView> {
        self.graph.as_ref()
    }

    /// Commit Graph 视图（可变；刷新/跳转入口，测试与泵共用）。
    pub fn graph_view_mut(&mut self) -> Option<&mut CommitGraphView> {
        self.graph.as_mut()
    }
}

impl BasePanel for CommitListPanel {
    fn panel_name(&self) -> &'static str {
        COMMIT_LIST_PANEL
    }
}

impl DockPanel for CommitListPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if self.graph.is_some() {
            SharedString::from("Commits · Commit Graph")
        } else {
            SharedString::from("Commits · 未连接仓库")
        }
    }
}

impl EventEmitter<PanelEvent> for CommitListPanel {}
impl Focusable for CommitListPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for CommitListPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        match self.graph.as_mut() {
            Some(view) => view.render(cx),
            None => v_flex()
                .size_full()
                .text_color(cx.theme().foreground)
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(self.placeholder.clone()),
                ),
        }
    }
}

// ---------------------------------------------------------------------------
// Diff（底 dock tab；#19：只读 Diff 视图，接 DiffBridge）
// ---------------------------------------------------------------------------

/// 底部 Diff 面板（issue #19）。面板名冻结为 `DiffPanel`（持久化契约）；
/// 内容实现见 [`DiffPanelView`]（文件列表 + 只读 Diff + 取消旧任务 +
/// 大 diff 降级），以独立 GPUI 实体持有（泵/订阅需要实体上下文）。
pub struct DiffPanel {
    focus: FocusHandle,
    view: Option<Entity<DiffPanelView>>,
    /// 无会话/桥时的占位说明（注册表未命中 / 仓库打开失败的透出）。
    placeholder: SharedString,
}

impl DiffPanel {
    /// 不查注册表的构建（测试与无仓库上下文路径）：占位视图。
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            view: None,
            placeholder: SharedString::from("Diff：未连接仓库会话（#19）"),
        }
    }

    /// 以显式条目构建（测试注入 / 特殊装配路径用）。
    pub fn with_entry(window: &mut Window, cx: &mut Context<Self>, entry: SessionEntry) -> Self {
        let focus = cx.focus_handle();
        match (entry.session, entry.diff) {
            (Some(session), Some(bridge)) => Self {
                focus,
                view: Some(cx.new(|cx| DiffPanelView::new(session, bridge, window, cx))),
                placeholder: SharedString::from(""),
            },
            _ => Self {
                focus,
                view: None,
                placeholder: SharedString::from(
                    entry
                        .error
                        .unwrap_or_else(|| "Diff：未连接仓库会话（#19）".to_string()),
                ),
            },
        }
    }

    /// 面板构建的正式入口：按 DockArea EntityId 从注册表取该标签的会话与
    /// Diff 桥（与 [`CommitListPanel::for_area`] 同一装配纪律）。
    pub fn for_area(
        window: &mut Window,
        cx: &mut Context<Self>,
        area_id: Option<EntityId>,
    ) -> Self {
        let entry = area_id
            .and_then(|id| SessionRegistry::lookup(cx, id))
            .unwrap_or_default();
        Self::with_entry(window, cx, entry)
    }

    /// Diff 面板视图实体（会话已连接时；测试与 bench 泵共用）。
    pub fn diff_view(&self) -> Option<&Entity<DiffPanelView>> {
        self.view.as_ref()
    }

    /// Diff 面板视图实体（可变入口）。
    pub fn diff_view_mut(&mut self) -> Option<&mut Entity<DiffPanelView>> {
        self.view.as_mut()
    }
}

impl BasePanel for DiffPanel {
    fn panel_name(&self) -> &'static str {
        DIFF_PANEL
    }
}

impl DockPanel for DiffPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if self.view.is_some() {
            SharedString::from("Diff · 只读 Diff")
        } else {
            SharedString::from("Diff · 未连接仓库")
        }
    }
}

impl EventEmitter<PanelEvent> for DiffPanel {}
impl Focusable for DiffPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for DiffPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        match self.view.as_ref() {
            Some(view) => view.update(cx, |view, cx| view.render(cx)),
            None => v_flex()
                .size_full()
                .text_color(cx.theme().foreground)
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(self.placeholder.clone()),
                ),
        }
    }
}

// ---------------------------------------------------------------------------
// Status（底 dock tab；#20：工作区 status 文件列表 + watcher 刷新）
// ---------------------------------------------------------------------------

/// 底部 Status 面板（issue #20）。面板名冻结为 `StatusPanel`（持久化契约）；
/// 内容实现见 [`StatusView`]（已暂存 / 未暂存 / 未跟踪 / 冲突分组 + 虚拟
/// List + watcher 防抖刷新 + 手动刷新）。
pub struct StatusPanel {
    focus: FocusHandle,
    view: Option<StatusView>,
    /// 无会话时的占位说明（注册表未命中 / 仓库打开失败的透出）。
    placeholder: SharedString,
}

impl StatusPanel {
    /// 不查注册表的构建（无仓库上下文路径）：占位视图。
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            view: None,
            placeholder: SharedString::from("Status：未连接仓库会话（#20）"),
        }
    }

    /// 以显式会话构建（测试注入 / 特殊装配路径用）。
    pub fn with_session(
        window: &mut Window,
        cx: &mut Context<Self>,
        session: std::sync::Arc<CommitGraphSession>,
    ) -> Self {
        Self::with_entry(
            window,
            cx,
            SessionEntry {
                session: Some(session),
                error: None,
                diff: None,
            },
        )
    }

    /// 面板构建的正式入口：按 DockArea EntityId 从注册表取该标签的会话
    /// （与 [`SidebarPanel::for_area`] 同一装配纪律）。
    pub fn for_area(
        window: &mut Window,
        cx: &mut Context<Self>,
        area_id: Option<EntityId>,
    ) -> Self {
        let entry = area_id
            .and_then(|id| SessionRegistry::lookup(cx, id))
            .unwrap_or_default();
        Self::with_entry(window, cx, entry)
    }

    fn with_entry(window: &mut Window, cx: &mut Context<Self>, entry: SessionEntry) -> Self {
        let focus = cx.focus_handle();
        match entry.session {
            Some(session) => Self {
                focus,
                view: Some(StatusView::new(session, window, cx)),
                placeholder: SharedString::from(""),
            },
            None => Self {
                focus,
                view: None,
                placeholder: SharedString::from(
                    entry
                        .error
                        .unwrap_or_else(|| "Status：未连接仓库会话（#20）".to_string()),
                ),
            },
        }
    }

    /// Status 视图（会话已连接时）。
    pub fn status_view(&self) -> Option<&StatusView> {
        self.view.as_ref()
    }

    /// Status 视图（可变；刷新/轮询/切换后端入口，测试与泵共用）。
    pub fn status_view_mut(&mut self) -> Option<&mut StatusView> {
        self.view.as_mut()
    }
}

impl BasePanel for StatusPanel {
    fn panel_name(&self) -> &'static str {
        STATUS_PANEL
    }
}

impl DockPanel for StatusPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if self.view.is_some() {
            SharedString::from("Status · 工作区")
        } else {
            SharedString::from("Status · 未连接仓库")
        }
    }
}

impl EventEmitter<PanelEvent> for StatusPanel {}
impl Focusable for StatusPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for StatusPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        match self.view.as_mut() {
            Some(view) => view.render(cx),
            None => v_flex()
                .size_full()
                .text_color(cx.theme().foreground)
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(self.placeholder.clone()),
                ),
        }
    }
}

// ---------------------------------------------------------------------------
// Commit / Amend（底 dock tab；#96：暂存列表 + 信息编辑框 + 提交/Amend）
// ---------------------------------------------------------------------------

/// 底部提交 / Amend 面板（issue #96）。面板名冻结为 `CommitPanel`（持久化
/// 契约）；内容实现见 [`CommitView`]（暂存列表 + 多行信息编辑 + 提交 /
/// Amend / allow-empty / 签名覆盖 + 钩子输出 / 草稿保留）。
pub struct CommitPanel {
    focus: FocusHandle,
    view: Option<CommitView>,
    /// 无会话时的占位说明（未连接仓库 → 禁用提交并提示）。
    placeholder: SharedString,
}

impl CommitPanel {
    /// 无仓库上下文的构建（测试用）：仅提示，不提供可提交控件。
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            view: None,
            placeholder: SharedString::from("提交：未连接仓库会话（不可提交）——请先打开仓库标签"),
        }
    }

    /// 以显式会话构建（测试注入 / 特殊装配路径用）。
    pub fn with_session(
        window: &mut Window,
        cx: &mut Context<Self>,
        session: std::sync::Arc<CommitGraphSession>,
    ) -> Self {
        Self::with_entry(
            window,
            cx,
            SessionEntry {
                session: Some(session),
                error: None,
                diff: None,
            },
        )
    }

    /// 面板构建的正式入口：按 DockArea EntityId 从注册表取该标签的会话
    /// （与 [`StatusPanel::for_area`] 同一装配纪律；切换标签即切换目标仓库）。
    pub fn for_area(
        window: &mut Window,
        cx: &mut Context<Self>,
        area_id: Option<EntityId>,
    ) -> Self {
        let entry = area_id
            .and_then(|id| SessionRegistry::lookup(cx, id))
            .unwrap_or_default();
        Self::with_entry(window, cx, entry)
    }

    fn with_entry(window: &mut Window, cx: &mut Context<Self>, entry: SessionEntry) -> Self {
        let focus = cx.focus_handle();
        match entry.session {
            Some(session) => Self {
                focus,
                view: Some(CommitView::new(session, window, cx)),
                placeholder: SharedString::from(""),
            },
            None => Self {
                focus,
                view: None,
                placeholder: SharedString::from(
                    entry
                        .error
                        .unwrap_or_else(|| "提交：未连接仓库会话（不可提交）".to_string()),
                ),
            },
        }
    }

    /// 提交视图（会话已连接时）。
    pub fn commit_view(&self) -> Option<&CommitView> {
        self.view.as_ref()
    }

    /// 提交视图（可变；编辑/提交/轮询入口，测试与泵共用）。
    pub fn commit_view_mut(&mut self) -> Option<&mut CommitView> {
        self.view.as_mut()
    }
}

impl BasePanel for CommitPanel {
    fn panel_name(&self) -> &'static str {
        COMMIT_PANEL
    }
}

impl DockPanel for CommitPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if self.view.is_some() {
            SharedString::from("提交 · Commit / Amend")
        } else {
            SharedString::from("提交 · 未连接仓库")
        }
    }
}

impl EventEmitter<PanelEvent> for CommitPanel {}
impl Focusable for CommitPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for CommitPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        match self.view.as_mut() {
            Some(view) => view.render(cx),
            None => v_flex()
                .size_full()
                .text_color(cx.theme().foreground)
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from("commit-placeholder")))
                        .test_support()
                        .aria_label(self.placeholder.clone())
                        .px_2()
                        .py_1()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(self.placeholder.clone()),
                ),
        }
    }
}

// ---------------------------------------------------------------------------
// 冲突解决（底 dock tab；#94：三方可视化 + 逐 hunk + 显式 Continue/Abort）
// ---------------------------------------------------------------------------

/// 底部冲突解决面板（issue #94 / #29 UI 部分）。面板名冻结为
/// `ConflictPanel`（持久化契约）；内容实现见 [`ConflictView`]。
pub struct ConflictPanel {
    focus: FocusHandle,
    view: Option<ConflictView>,
    /// 无会话时的占位说明（未连接仓库 → 提示并禁用操作）。
    placeholder: SharedString,
}

impl ConflictPanel {
    /// 无仓库上下文的构建（测试用）：仅提示，不提供冲突操作。
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            view: None,
            placeholder: SharedString::from("冲突：未连接仓库会话（#94）——请先打开仓库标签"),
        }
    }

    /// 以显式会话构建（测试注入 / 特殊装配路径用）。
    pub fn with_session(
        window: &mut Window,
        cx: &mut Context<Self>,
        session: std::sync::Arc<CommitGraphSession>,
    ) -> Self {
        Self::with_entry(
            window,
            cx,
            SessionEntry {
                session: Some(session),
                error: None,
                diff: None,
            },
        )
    }

    /// 面板构建的正式入口：按 DockArea EntityId 从注册表取该标签的会话
    /// （与 [`CommitPanel::for_area`] 同一装配纪律；切换标签即切换仓库）。
    pub fn for_area(
        window: &mut Window,
        cx: &mut Context<Self>,
        area_id: Option<EntityId>,
    ) -> Self {
        let entry = area_id
            .and_then(|id| SessionRegistry::lookup(cx, id))
            .unwrap_or_default();
        Self::with_entry(window, cx, entry)
    }

    fn with_entry(window: &mut Window, cx: &mut Context<Self>, entry: SessionEntry) -> Self {
        let focus = cx.focus_handle();
        match entry.session {
            Some(session) => Self {
                focus,
                view: Some(ConflictView::new(session, window, cx)),
                placeholder: SharedString::from(""),
            },
            None => Self {
                focus,
                view: None,
                placeholder: SharedString::from(
                    entry
                        .error
                        .unwrap_or_else(|| "冲突：未连接仓库会话（#94）".to_string()),
                ),
            },
        }
    }

    /// 冲突视图（会话已连接时）。
    pub fn conflict_view(&self) -> Option<&ConflictView> {
        self.view.as_ref()
    }

    /// 冲突视图（可变；选择/刷新/动作/轮询入口，测试与泵共用）。
    pub fn conflict_view_mut(&mut self) -> Option<&mut ConflictView> {
        self.view.as_mut()
    }
}

impl BasePanel for ConflictPanel {
    fn panel_name(&self) -> &'static str {
        CONFLICT_PANEL
    }
}

impl DockPanel for ConflictPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        match self.view.as_ref() {
            Some(view) => match view.operation_kind() {
                Some(kind) => SharedString::from(format!("冲突 · {}", kind.label())),
                None if !view.entries().is_empty() => {
                    SharedString::from(format!("冲突 · {} 个文件", view.entries().len()))
                }
                None => SharedString::from("冲突 · 无进行中操作"),
            },
            None => SharedString::from("冲突 · 未连接仓库"),
        }
    }
}

impl EventEmitter<PanelEvent> for ConflictPanel {}
impl Focusable for ConflictPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for ConflictPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        match self.view.as_mut() {
            Some(view) => view.render(cx),
            None => v_flex()
                .size_full()
                .text_color(cx.theme().foreground)
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from("conflict-placeholder")))
                        .test_support()
                        .aria_label(self.placeholder.clone())
                        .px_2()
                        .py_1()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(self.placeholder.clone()),
                )
                .into_any_element(),
        }
    }
}

// ---------------------------------------------------------------------------
// 默认布局
// ---------------------------------------------------------------------------

/// 装配默认布局：center=CommitList / GitHub PR 双签、left dock=Sidebar /
/// 仓库列表双签、bottom dock=Diff/Status/Commit/Conflict 四签。运行时与
/// GPUI 测试共用，保证「默认布局 ⇔ 持久化默认结构」单一事实来源。
pub fn install_default_layout(
    area: &mut DockArea,
    window: &mut Window,
    cx: &mut Context<DockArea>,
) {
    // 面板按 area 实体 id 从注册表取该标签的会话（WorkbenchView::build_tab
    // 已 attach；直接调用 install_default_layout 的测试路径注册表为空 → 占位）。
    let area_id = cx.entity().entity_id();
    let area_weak = cx.weak_entity();
    let sidebar_entity = cx.new(|cx| {
        SidebarPanel::for_area_in_area(window, cx, Some(area_id), Some(area_weak.clone()))
    });
    let commits_entity = cx.new(|cx| {
        CommitListPanel::for_area_in_area(window, cx, Some(area_id), Some(area_weak.clone()))
    });
    let pr_entity =
        cx.new(|cx| PullRequestPanel::for_area(window, cx, Some(area_id), Some(area_weak.clone())));
    PrPanelRegistry::attach(cx, area_id, pr_entity.entity_id());
    let sidebar = panel_handle(sidebar_entity);
    let repo_list_entity = cx.new(|cx| RepoListPanel::new(window, cx));
    RepoListPanelRegistry::attach(cx, area_id, repo_list_entity.downgrade());
    let repo_list = panel_handle(repo_list_entity);
    let repo_list_id = repo_list.panel_id(cx);
    let commits = panel_handle(commits_entity);
    let pr = panel_handle(pr_entity);
    let diff = panel_handle(cx.new(|cx| DiffPanel::for_area(window, cx, Some(area_id))));
    let status = panel_handle(cx.new(|cx| StatusPanel::for_area(window, cx, Some(area_id))));
    let commit = panel_handle(cx.new(|cx| CommitPanel::for_area(window, cx, Some(area_id))));
    let conflict_entity = cx.new(|cx| ConflictPanel::for_area(window, cx, Some(area_id)));
    ConflictPanelRegistry::attach(cx, area_id, conflict_entity.downgrade());
    let conflict = panel_handle(conflict_entity);
    let batch_entity =
        cx.new(|cx| BatchPanel::for_area(window, cx, Some(area_id), Some(area_weak.clone())));
    BatchPanelRegistry::attach(cx, area_id, batch_entity.downgrade());
    let batch = panel_handle(batch_entity);
    let status_id = status.panel_id(cx);
    let conflict_id = conflict.panel_id(cx);
    let batch_id = batch.panel_id(cx);

    area.set_center(
        DockLayout::tabs()
            .panel_view(commits, cx)
            .panel_view(pr, cx),
        window,
        cx,
    );
    area.set_dock(
        DockPlacement::Left,
        DockLayout::tabs()
            .panel_view(sidebar, cx)
            .panel_view(repo_list, cx),
        window,
        cx,
    );
    area.set_dock(
        DockPlacement::Bottom,
        DockLayout::tabs()
            .panel_view(diff, cx)
            .panel_view(status, cx)
            .panel_view(commit, cx)
            .panel_view(conflict, cx)
            .panel_view(batch, cx),
        window,
        cx,
    );
    area.set_dock_size(DockPlacement::Left, LEFT_DOCK_SIZE, window, cx);
    area.set_dock_size(DockPlacement::Bottom, BOTTOM_DOCK_SIZE, window, cx);
    // CLI 传入 --workspace-root 等场景：默认切到仓库列表并加宽左 dock，
    // 让仓库行（名称 / 路径 / 多个 chips）有足够展示宽度。
    if cx.has_global::<RepoListAutoFocus>() {
        area.set_dock_size(DockPlacement::Left, px(440.0), window, cx);
        area.select_panel(repo_list_id, window, cx);
    }
    // status bench：默认展开 Status 签并加高底 dock，保证面板真正布局/渲染
    //（虚拟列表滚动需要实测可视区高度）；非 bench 路径保持默认形状。
    if cx.has_global::<StatusBenchRun>() {
        area.set_dock_size(DockPlacement::Bottom, px(360.0), window, cx);
        area.select_panel(status_id, window, cx);
    }
    // 冲突演示/截图模式：展开底 dock 并选中冲突面板。
    if cx.has_global::<ConflictDemoRun>() {
        area.set_dock_size(DockPlacement::Bottom, px(460.0), window, cx);
        area.select_panel(conflict_id, window, cx);
    }
    // 批量演示/截图模式：展开底 dock 并选中批量操作面板。
    if cx.has_global::<BatchDemoRun>() {
        area.set_dock_size(DockPlacement::Bottom, px(620.0), window, cx);
        area.select_panel(batch_id, window, cx);
    }
}

/// 注册五个面板的恢复 builder。必须在任何 `DockArea::load` 之前调用
/// （进程内一次即可，builder 注册进全局 PanelRegistry）。
pub fn register_workbench_panels(cx: &mut App) {
    register_panel(cx, SIDEBAR_PANEL, |_ctx, window, cx| {
        // 布局恢复路径：经 PanelBuildContext 拿到所属 DockArea，再查注册表。
        let area_weak = _ctx.dock_area();
        let area_id = area_weak.upgrade().map(|area| area.entity_id());
        panel_handle(
            cx.new(|cx| SidebarPanel::for_area_in_area(window, cx, area_id, Some(area_weak))),
        )
    });
    register_panel(cx, REPO_LIST_PANEL, |ctx, window, cx| {
        let area_weak = ctx.dock_area();
        let area_id = area_weak.upgrade().map(|area| area.entity_id());
        let entity = cx.new(|cx| RepoListPanel::new(window, cx));
        if let Some(area_id) = area_id {
            RepoListPanelRegistry::attach(cx, area_id, entity.downgrade());
        }
        panel_handle(entity)
    });
    register_panel(cx, COMMIT_LIST_PANEL, |_ctx, window, cx| {
        // 布局恢复路径：经 PanelBuildContext 拿到所属 DockArea，再查注册表。
        let area_weak = _ctx.dock_area();
        let area_id = area_weak.upgrade().map(|area| area.entity_id());
        panel_handle(
            cx.new(|cx| CommitListPanel::for_area_in_area(window, cx, area_id, Some(area_weak))),
        )
    });
    register_panel(cx, PR_PANEL, |ctx, window, cx| {
        let area_weak = ctx.dock_area();
        let area_id = area_weak.upgrade().map(|area| area.entity_id());
        let entity = cx.new(|cx| PullRequestPanel::for_area(window, cx, area_id, Some(area_weak)));
        if let Some(area_id) = area_id {
            PrPanelRegistry::attach(cx, area_id, entity.entity_id());
        }
        panel_handle(entity)
    });
    register_panel(cx, DIFF_PANEL, |_ctx, window, cx| {
        // 布局恢复路径：经 PanelBuildContext 拿到所属 DockArea，再查注册表。
        let area_id = _ctx.dock_area().upgrade().map(|area| area.entity_id());
        panel_handle(cx.new(|cx| DiffPanel::for_area(window, cx, area_id)))
    });
    register_panel(cx, STATUS_PANEL, |_ctx, window, cx| {
        let area_id = _ctx.dock_area().upgrade().map(|area| area.entity_id());
        panel_handle(cx.new(|cx| StatusPanel::for_area(window, cx, area_id)))
    });
    register_panel(cx, COMMIT_PANEL, |_ctx, window, cx| {
        let area_id = _ctx.dock_area().upgrade().map(|area| area.entity_id());
        panel_handle(cx.new(|cx| CommitPanel::for_area(window, cx, area_id)))
    });
    register_panel(cx, CONFLICT_PANEL, |_ctx, window, cx| {
        let area_id = _ctx.dock_area().upgrade().map(|area| area.entity_id());
        let entity = cx.new(|cx| ConflictPanel::for_area(window, cx, area_id));
        if let Some(area_id) = area_id {
            ConflictPanelRegistry::attach(cx, area_id, entity.downgrade());
        }
        panel_handle(entity)
    });
    register_panel(cx, BATCH_PANEL, |ctx, window, cx| {
        let area_weak = ctx.dock_area();
        let area_id = area_weak.upgrade().map(|area| area.entity_id());
        let entity = cx.new(|cx| BatchPanel::for_area(window, cx, area_id, Some(area_weak)));
        if let Some(area_id) = area_id {
            BatchPanelRegistry::attach(cx, area_id, entity.downgrade());
        }
        panel_handle(entity)
    });
}

/// 默认布局对应的最小持久化结构（供测试断言；与 install_default_layout
/// 的装配一一对应：center TabPanel[Commit, PR]、left 2 签、bottom 5 签）。
pub fn expected_default_shape() -> serde_json::Value {
    json!({
        "center": { "panel_name": "StackPanel" },
        "panels": [COMMIT_LIST_PANEL, PR_PANEL, SIDEBAR_PANEL, REPO_LIST_PANEL, DIFF_PANEL, STATUS_PANEL, COMMIT_PANEL, CONFLICT_PANEL, BATCH_PANEL],
        "center_tabs": [COMMIT_LIST_PANEL, PR_PANEL],
        "left_tabs": [SIDEBAR_PANEL, REPO_LIST_PANEL],
        "bottom_tabs": [DIFF_PANEL, STATUS_PANEL, COMMIT_PANEL, CONFLICT_PANEL, BATCH_PANEL],
    })
}
