//! Workbench 面板：Dock 里可拖拽/停靠/序列化的最小占位实现。
//!
//! 每个面板 = 实现 [`BasePanel`]（行为：panel_name 参与持久化）+
//! `gpui_kit::component::dock::Panel`（外观：标题栏文案）+ Render/Focusable。
//! 名称（"SidebarPanel" 等）写入布局 JSON，经
//! [`register_workbench_panels`] 的 builder 在恢复时重建——改名即断恢复，
//! 一经定稿不得更改。
//!
//! 后续挂载：#17 Sidebar、#18 Commit Graph、#19 Diff、#20 Status 分别
//! 替换这四个面板的内容实现；Dock 位置由布局 JSON 决定，不在面板内写死。

use gpui_kit::component::dock::{
    BasePanel, DockArea, DockLayout, DockPlacement, Panel as DockPanel, PanelEvent, panel_handle,
    register_panel,
};
use gpui_kit::component::list::List;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, Styled as _, Window, div, px, rgb,
};
use serde_json::json;

use crate::virtual_list::{PlaceholderRows, virtual_list_state, VirtualListDelegate};

/// 面板名（持久化契约，冻结）。
pub const SIDEBAR_PANEL: &str = "SidebarPanel";
pub const COMMIT_LIST_PANEL: &str = "CommitListPanel";
pub const DIFF_PANEL: &str = "DiffPanel";
pub const STATUS_PANEL: &str = "StatusPanel";

/// 默认 Dock 布局的区域尺寸（逻辑像素）。
pub const LEFT_DOCK_SIZE: Pixels = px(260.0);
pub const BOTTOM_DOCK_SIZE: Pixels = px(220.0);
/// 占位长列表行数：验证 10,000 行虚拟滚动（§8 R3）。
pub const PLACEHOLDER_ROW_COUNT: usize = 10_000;

// ---------------------------------------------------------------------------
// Sidebar（左 dock；#17 将替换内容）
// ---------------------------------------------------------------------------

pub struct SidebarPanel {
    focus: FocusHandle,
}

impl SidebarPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
        }
    }
}

impl BasePanel for SidebarPanel {
    fn panel_name(&self) -> &'static str {
        SIDEBAR_PANEL
    }
}

impl DockPanel for SidebarPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        SharedString::from("Sidebar · 仓库占位")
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
        let border = cx.theme().border;
        let branches = ["main", "phase1/workbench-shell", "origin/main", "v0.1.0"];
        let mut col = v_flex().size_full().gap_1().p_2().text_size(px(12.0));
        col = col.child(
            div()
                .text_color(muted)
                .text_size(px(11.0))
                .child("分支 / 引用占位（#17 Sidebar 挂载点）"),
        );
        for b in branches {
            col = col.child(
                h_flex()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .border_b_1()
                    .border_color(border)
                    .child(SharedString::from(b)),
            );
        }
        col = col.child(
            div()
                .mt_2()
                .text_color(muted)
                .text_size(px(11.0))
                .child("≤100 行静态列表允许非虚拟容器"),
        );
        col
    }
}

// ---------------------------------------------------------------------------
// CommitList（center；占位即 10,000 行虚拟列表，#18 Commit Graph 挂载点）
// ---------------------------------------------------------------------------

pub struct CommitListPanel {
    focus: FocusHandle,
    list: Entity<
        gpui_kit::component::list::ListState<VirtualListDelegate<PlaceholderRows>>,
    >,
}

impl CommitListPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            list: virtual_list_state(
                PlaceholderRows::new(PLACEHOLDER_ROW_COUNT),
                window,
                cx,
            ),
        }
    }
}

impl BasePanel for CommitListPanel {
    fn panel_name(&self) -> &'static str {
        COMMIT_LIST_PANEL
    }
}

impl DockPanel for CommitListPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        SharedString::from("Commits · 虚拟列表 10,000 行")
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
        v_flex()
            .size_full()
            .text_color(cx.theme().foreground)
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(format!(
                        "{PLACEHOLDER_ROW_COUNT} 行占位 · gpui-kit 虚拟 List（#18 Commit Graph 挂载点）"
                    ))),
            )
            .child(
                // 有约束高度：虚拟化裁剪的前提。
                div().flex_1().min_h_0().min_w_0().child(List::new(&self.list)),
            )
    }
}

// ---------------------------------------------------------------------------
// Diff（底 dock tab；#19 挂载点）
// ---------------------------------------------------------------------------

pub struct DiffPanel {
    focus: FocusHandle,
}

impl DiffPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
        }
    }
}

impl BasePanel for DiffPanel {
    fn panel_name(&self) -> &'static str {
        DIFF_PANEL
    }
}

impl DockPanel for DiffPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        SharedString::from("Diff 占位")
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
        let lines = [
            ("+", "@@ -1,3 +1,4 @@ src/lib.rs", rgb(0x2fbf71)),
            ("+", "pub fn workbench() -> Workbench {", rgb(0x2fbf71)),
            (" ", "    Workbench::default()", cx.theme().foreground.into()),
            ("-", "    // todo", rgb(0xef6e5e)),
            ("+", "    // workbench shell (issue #16)", rgb(0x2fbf71)),
        ];
        let mut col = v_flex().size_full().p_2().gap_0p5().text_size(px(12.0));
        col = col.child(
            div()
                .text_color(muted)
                .text_size(px(11.0))
                .child("Diff 占位（#19 将挂载 gpui-kit Diff 视图）"),
        );
        for (sign, text, color) in lines {
            col = col.child(
                h_flex()
                    .gap_2()
                    .child(div().w(px(12.0)).flex_none().text_color(color).child(sign))
                    .child(div().overflow_hidden().text_ellipsis().child(text)),
            );
        }
        col
    }
}

// ---------------------------------------------------------------------------
// Status（底 dock tab；#20 挂载点）
// ---------------------------------------------------------------------------

pub struct StatusPanel {
    focus: FocusHandle,
}

impl StatusPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
        }
    }
}

impl BasePanel for StatusPanel {
    fn panel_name(&self) -> &'static str {
        STATUS_PANEL
    }
}

impl DockPanel for StatusPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        SharedString::from("Status 占位")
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
        let files = [
            ("M", "crates/ui-workbench/src/lib.rs"),
            ("M", "crates/ui-workbench/src/workbench.rs"),
            ("A", "crates/ui-workbench/Cargo.toml"),
        ];
        let mut col = v_flex().size_full().p_2().gap_1().text_size(px(12.0));
        col = col.child(
            div()
                .text_color(muted)
                .text_size(px(11.0))
                .child("Status 占位（#20 将挂载工作区文件列表）"),
        );
        for (tag, path) in files {
            col = col.child(
                h_flex()
                    .gap_2()
                    .child(div().w(px(14.0)).flex_none().text_color(muted).child(tag))
                    .child(div().overflow_hidden().text_ellipsis().child(path)),
            );
        }
        col
    }
}

// ---------------------------------------------------------------------------
// 默认布局
// ---------------------------------------------------------------------------

/// 装配默认布局：center=CommitList、left dock=Sidebar、
/// bottom dock=Diff/Status 双签。运行时与 GPUI 测试共用，保证
/// 「默认布局 ⇔ 持久化默认结构」单一事实来源。
pub fn install_default_layout(
    area: &mut DockArea,
    window: &mut Window,
    cx: &mut Context<DockArea>,
) {
    let sidebar = panel_handle(cx.new(SidebarPanel::new));
    let commits = panel_handle(cx.new(|cx| CommitListPanel::new(window, cx)));
    let diff = panel_handle(cx.new(DiffPanel::new));
    let status = panel_handle(cx.new(StatusPanel::new));

    area.set_center(
        DockLayout::tabs().panel_view(commits, cx),
        window,
        cx,
    );
    area.set_dock(
        DockPlacement::Left,
        DockLayout::tabs().panel_view(sidebar, cx),
        window,
        cx,
    );
    area.set_dock(
        DockPlacement::Bottom,
        DockLayout::tabs()
            .panel_view(diff, cx)
            .panel_view(status, cx),
        window,
        cx,
    );
    area.set_dock_size(DockPlacement::Left, LEFT_DOCK_SIZE, window, cx);
    area.set_dock_size(DockPlacement::Bottom, BOTTOM_DOCK_SIZE, window, cx);
}

/// 注册四个面板的恢复 builder。必须在任何 `DockArea::load` 之前调用
/// （进程内一次即可，builder 注册进全局 PanelRegistry）。
pub fn register_workbench_panels(cx: &mut App) {
    register_panel(cx, SIDEBAR_PANEL, |_ctx, _window, cx| {
        panel_handle(cx.new(SidebarPanel::new))
    });
    register_panel(cx, COMMIT_LIST_PANEL, |_ctx, window, cx| {
        panel_handle(cx.new(|cx| CommitListPanel::new(window, cx)))
    });
    register_panel(cx, DIFF_PANEL, |_ctx, _window, cx| {
        panel_handle(cx.new(DiffPanel::new))
    });
    register_panel(cx, STATUS_PANEL, |_ctx, _window, cx| {
        panel_handle(cx.new(StatusPanel::new))
    });
}

/// 默认布局对应的最小持久化结构（供测试断言；与 install_default_layout
/// 的装配一一对应：center 1 TabPanel[Commit]、left 1、bottom 2 签）。
pub fn expected_default_shape() -> serde_json::Value {
    json!({
        "center": { "panel_name": "StackPanel" },
        "panels": [COMMIT_LIST_PANEL, SIDEBAR_PANEL, DIFF_PANEL, STATUS_PANEL],
        "bottom_tabs": [DIFF_PANEL, STATUS_PANEL],
    })
}
