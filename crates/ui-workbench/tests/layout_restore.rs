//! GPUI 实体级往返测试（issue #16 验收：布局 JSON 持久化 + 恢复后结构一致）：
//! 默认 Dock 布局 → dump → JSON → load（经 PanelRegistry 重建面板）→ dump，
//! 两次 dump 必须完全一致；并断言默认形状（center/left/bottom + 面板名）。

use gpui_kit::component::dock::{
    DockArea, DockAreaState, DockPlacement, DockSkin, DockState, PanelInfo,
};
use gpui_kit::{AppContext as _, TestAppContext, VisualContext as _};
use ui_workbench::{STATE_VERSION, install_default_layout, register_workbench_panels};

#[gpui_kit::test]
fn default_layout_dumps_and_restores_identically(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        register_workbench_panels(cx);
    });

    let (area, cx) = cx.add_window_view(|window, cx| {
        let skin = DockSkin::new(cx);
        let mut area = DockArea::new("roundtrip", Some(STATE_VERSION as usize), window, cx)
            .with_renderer(skin);
        install_default_layout(&mut area, window, cx);
        area
    });

    // dump → JSON → parse：serde 层往返。
    let dumped = cx.update_entity(&area, |area, cx| area.dump(cx));
    let json = serde_json::to_string_pretty(&dumped).unwrap();
    let parsed: DockAreaState = serde_json::from_str(&json).unwrap();

    // load（重建面板实体）→ 再 dump：恢复后结构一致。
    cx.update_window_entity(&area, |area, window, cx| {
        area.load(parsed, window, cx)
            .expect("layout file must load");
    });
    let restored = cx.update_entity(&area, |area, cx| area.dump(cx));
    assert_eq!(
        restored, dumped,
        "load(json(dump)) must reproduce the same layout structure"
    );

    // 默认形状：center=CommitList/PR 双签、left=Sidebar/RepoList、
    // bottom=Diff/Status/Commit/Conflict/Batch 五签、
    // 三个 dock 全开、版本号随布局走。
    assert_eq!(restored.version, Some(STATE_VERSION as usize));
    assert_eq!(restored.center.panel_name, "StackPanel");
    assert_eq!(restored.center.children.len(), 1);
    assert_eq!(restored.center.children[0].panel_name, "TabPanel");
    assert_eq!(
        restored.center.children[0]
            .children
            .iter()
            .map(|c| c.panel_name.as_str())
            .collect::<Vec<_>>(),
        vec!["CommitListPanel", "PullRequestPanel"],
        "center dock holds Commit Graph and GitHub PR as two tabs (#66)"
    );
    assert_eq!(restored.center.children[0].info.active_index(), Some(0));
    let left = restored.left_dock.expect("left dock persisted");
    assert!(left.open());
    assert_eq!(left.panel().children[0].panel_name, "SidebarPanel");
    let bottom = restored.bottom_dock.expect("bottom dock persisted");
    assert!(bottom.open());
    assert_eq!(
        bottom
            .panel()
            .children
            .iter()
            .map(|c| c.panel_name.as_str())
            .collect::<Vec<_>>(),
        vec![
            "DiffPanel",
            "StatusPanel",
            "CommitPanel",
            "ConflictPanel",
            "BatchPanel",
        ],
        "bottom dock holds Diff, Status, Commit, Conflict and Batch as five tabs"
    );
    assert_eq!(bottom.panel().info.active_index(), Some(0));
    assert!(json.contains("\"left_dock\"") && json.contains("\"bottom_dock\""));
}

/// 恢复的标签组活动签也被保留：把 bottom 的活动签切到 Status（index 1）
/// 再走一遍 dump→load→dump。
#[gpui_kit::test]
fn active_tab_index_survives_roundtrip(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        register_workbench_panels(cx);
    });

    let (area, cx) = cx.add_window_view(|window, cx| {
        let skin = DockSkin::new(cx);
        let mut area = DockArea::new("roundtrip-active", Some(STATE_VERSION as usize), window, cx)
            .with_renderer(skin);
        install_default_layout(&mut area, window, cx);
        area
    });

    // 从持久化数据侧驱动：把 bottom 组的活动签改成 Status（index 1）再 load。
    let mut state = cx.update_entity(&area, |area, cx| area.dump(cx));
    let bottom = state.bottom_dock.as_mut().expect("bottom dock persisted");
    let mut panel = bottom.panel().clone();
    panel.info = PanelInfo::tabs(1);
    let (placement, size, open) = (bottom.placement(), bottom.size(), bottom.open());
    assert_eq!(placement, DockPlacement::Bottom);
    *bottom = DockState::new(panel, placement, size, open);
    let json = serde_json::to_string(&state).unwrap();
    let parsed: DockAreaState = serde_json::from_str(&json).unwrap();
    cx.update_window_entity(&area, |area, window, cx| {
        area.load(parsed, window, cx).unwrap();
    });
    let restored = cx.update_entity(&area, |area, cx| area.dump(cx));
    assert_eq!(
        restored.bottom_dock.unwrap().panel().info.active_index(),
        Some(1),
        "active tab index survives a dump/load roundtrip"
    );
}
