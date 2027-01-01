//! 虚拟容器封装（docs/plan.md §8 R3）：业务层唯一允许的大列表入口。
//!
//! # 纪律（硬性门禁）
//!
//! **任何超过 [`MAX_NON_VIRTUAL_ROWS`]（100）行的集合一律走本模块的虚拟
//! List；禁止把大集合直接 `div().children(items.iter().map(...))` 铺进
//! 普通容器。** gpui 的状态模型是「变 → notify → 重跑整个视图构建」，
//! 非虚拟大列表实测会掉到 12fps（docs/plan.md §4.3）；虚拟 List 只为
//! 可视行 ± overscan 生成元素，滚动帧成本与总行数无关。
//!
//! 用法：
//! ```ignore
//! let list = virtual_list_state(MyRows { data }, window, cx);
//! // render 时：
//! div().flex_1().min_h_0().child(List::new(&list))
//! ```
//! 容器必须给虚拟列表一个**有约束的高度**（`flex_1().min_h_0()` 或固定
//! 高度），否则可视区高度不可测，虚拟化无从裁剪。

use gpui_kit::component::list::{ListDelegate, ListItem, ListState};
use gpui_kit::component::{ActiveTheme as _, IndexPath};
use gpui_kit::{
    AnyElement, App, Context, IntoElement as _, ParentElement as _, SharedString, Styled as _,
    Window,
};

/// 超过该行数的集合必须使用虚拟容器。预留小集合（一屏内几十行）直接
/// 铺 `div().children` 的余地；100 是当前约定的门禁线。
pub const MAX_NON_VIRTUAL_ROWS: usize = 100;

/// 虚拟列表的数据源。行数与每行渲染都按需查询，数据本体不进 UI 树。
pub trait RowProvider: 'static {
    /// 总行数（按 section=0 的单列表约定）。
    fn rows(&self, cx: &App) -> usize;
    /// 渲染第 `row` 行；只对可视行被调用。行高必须一致（虚拟 List 的
    /// 固定行高模式），行内元素自带固定高度。
    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement;
    /// 当前选中行（跳转高亮等）；默认无选择。
    fn selected_row(&self) -> Option<usize> {
        None
    }
    /// 点击选择回调（委托把 List 的选择写回数据源）；默认忽略。
    fn on_selected(&mut self, _row: Option<usize>) {}
    /// 点击选择回调（带 GPUI 上下文：可跨实体联动/唤醒，如 #19 的
    /// 文件列表 → Diff 面板）。默认忽略。
    fn on_selected_ctx(
        &mut self,
        _row: Option<usize>,
        _window: &mut Window,
        _cx: &mut Context<ListState<VirtualListDelegate<Self>>>,
    ) where
        Self: Sized,
    {
    }
}

/// [`RowProvider`] 到 gpui-kit [`ListDelegate`] 的适配器（本模块唯一
/// 允许的大列表实现路径）。
pub struct VirtualListDelegate<S: RowProvider> {
    source: S,
    selected: Option<usize>,
}

impl<S: RowProvider> VirtualListDelegate<S> {
    pub fn new(source: S) -> Self {
        Self {
            source,
            selected: None,
        }
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }
}

impl<S: RowProvider> ListDelegate for VirtualListDelegate<S> {
    type Item = ListItem;

    fn items_count(&self, _section: usize, cx: &App) -> usize {
        self.source.rows(cx)
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let element = self.source.render_row(ix.row, _cx);
        // 选择高亮以数据源为准（跳转写入数据源；点击经 on_selected 回写）。
        let selected = self.source.selected_row() == Some(ix.row);
        Some(
            ListItem::new(gpui_kit::ElementId::Name(SharedString::from(format!(
                "wl-row-{row}",
                row = ix.row
            ))))
            .selected(selected)
            .child(element),
        )
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix.map(|ix| ix.row);
        self.source.on_selected(self.selected);
        self.source.on_selected_ctx(self.selected, window, cx);
    }
}

/// 由任意 [`RowProvider`] 建一个虚拟 List 状态实体。
pub fn virtual_list_state<S: RowProvider>(
    source: S,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Entity<ListState<VirtualListDelegate<S>>> {
    gpui_kit::AppContext::new(cx, |cx| {
        ListState::new(VirtualListDelegate::new(source), window, cx)
    })
}

/// 占位长列表数据源：`count` 行「Row NNNNNN」，用于验证 10,000 行虚拟滚动。
pub struct PlaceholderRows {
    count: usize,
}

impl PlaceholderRows {
    pub fn new(count: usize) -> Self {
        Self { count }
    }
}

/// 单元测试可锚定的行文案（渲染与文案分离，测试不依赖 UI 构建环境）。
pub fn placeholder_row_text(row: usize) -> String {
    format!(
        "Row {row:06} — placeholder commit — virtual list row {row}",
        row = row + 1
    )
}

impl RowProvider for PlaceholderRows {
    fn rows(&self, _cx: &App) -> usize {
        self.count
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let text = placeholder_row_text(row);
        let muted = cx.theme().muted_foreground;
        gpui_kit::div()
            .h(gpui_kit::px(24.0))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_2()
            .child(
                gpui_kit::div()
                    .w(gpui_kit::px(72.0))
                    .flex_none()
                    .text_size(gpui_kit::px(12.0))
                    .text_color(muted)
                    .child(SharedString::from(format!("{}", row + 1))),
            )
            .child(
                gpui_kit::div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(gpui_kit::px(12.0))
                    .child(SharedString::from(text)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discipline_threshold_is_documented_and_strict() {
        // 门禁线：超过 100 行必须虚拟化。这里固化常量，防止无意放宽。
        assert_eq!(MAX_NON_VIRTUAL_ROWS, 100);
    }

    #[test]
    fn placeholder_rows_reports_requested_count() {
        // PlaceholderRows 不读 cx，行数即构造参数。
        assert_eq!(PlaceholderRows::new(10_000).count, 10_000);
        assert_eq!(PlaceholderRows::new(0).count, 0);
    }

    #[test]
    fn placeholder_row_text_is_stable_and_indexed() {
        assert_eq!(
            placeholder_row_text(0),
            "Row 000001 — placeholder commit — virtual list row 1"
        );
        assert_eq!(
            placeholder_row_text(9_999),
            "Row 010000 — placeholder commit — virtual list row 10000"
        );
    }
}
