//! GPUI 实体级测试（issue #63 验收：Preferences 快捷键派发）：
//! `Ctrl+,` / `Cmd+,` 经 keymap → OpenPreferences 动作 → 根视图处理器，
//! 全程走 gpui 测试输入（绕过 OS 层）——真机上宿主环境有全局热键在系统层
//! 吞掉合成的 Ctrl+, / Ctrl+1，无法作为应用侧证据；对话框打开的真实交互
//! 由真机截图留档（shots/02…08）。

use gpui_kit::component::Root;
use gpui_kit::{AppContext as _, TestAppContext, VisualContext as _};
use ui_workbench::{
    LayoutStore, SettingsGlobal, SettingsStore, WorkbenchView, preferences_key_bindings,
    register_workbench_panels, tab_action_bindings,
};

fn setup<'a>(
    cx: &'a mut TestAppContext,
) -> (
    gpui_kit::Entity<WorkbenchView>,
    &'a mut gpui_kit::VisualTestContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        cx.bind_keys(tab_action_bindings());
        cx.bind_keys(preferences_key_bindings());
        register_workbench_panels(cx);
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(std::env::temp_dir().join("bosk-binding-test-state"), None),
        });
    });

    let mut view = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let workbench = cx.new(|cx| {
            WorkbenchView::new(
                LayoutStore::new(std::env::temp_dir().join("bosk-binding-test-layout")),
                Vec::new(),
                None,
                window,
                cx,
            )
        });
        view = Some(workbench.clone());
        Root::new(workbench, window, cx)
    });
    (view.expect("workbench view captured"), cx)
}

#[gpui_kit::test]
fn ctrl_comma_dispatches_open_preferences(cx: &mut TestAppContext) {
    let (view, cx) = setup(cx);

    cx.update(|_, cx| {
        assert_eq!(view.read(cx).preferences_opens, 0);
    });

    // Windows/Linux 平台修饰键是 Ctrl（`cmd-,` 绑定仅对 macOS 生效，
    // Windows 测试环境不合成 platform 修饰键，故只断言 Ctrl 路径）。
    cx.simulate_keystrokes("ctrl-,");
    cx.update(|_, cx| {
        assert_eq!(
            view.read(cx).preferences_opens, 1,
            "Ctrl+, must dispatch OpenPreferences through the keymap"
        );
    });
}
