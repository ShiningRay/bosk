//! Bosk Phase 0 Day 1–2 构建冒烟壳子：一个窗口 + 一个文本输入框。
//! 验证点：GPUI/GPUI Kit 渲染、窗口标题、Windows 中文拼音 IME 组合与上屏
//! （docs/plan.md §7 Phase 0 Day 1–2）。

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::ActiveTheme;
use gpui_kit::TaskExt as _;
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, TitlebarOptions, Window, WindowOptions, div,
};

const WINDOW_TITLE: &str = "Bosk Phase 0";

struct AppView {
    input: Entity<InputState>,
    _subscription: Subscription,
}

impl AppView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("IME 冒烟：ni hao → 你好"));
        let subscription = cx.subscribe_in(&input, window, |this, _state, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                // 输入框内容变化（含 IME 上屏）后请求重绘。
                let _ = &this.input;
                cx.notify();
            }
        });
        Self {
            input,
            _subscription: subscription,
        }
    }
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .p_4()
            .gap_3()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(SharedString::from(
                "Bosk Phase 0 — GPUI 冒烟（一个窗口 + 一个文本输入框）",
            ))
            .child(Input::new(&self.input))
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some(WINDOW_TITLE.into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| AppView::new(window, cx))
            })
            .detach_and_log_err(cx);
        });
}
