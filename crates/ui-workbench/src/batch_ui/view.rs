//! 批量操作面板的 GPUI 视图（底 dock 标签页 `BatchPanel`）。
//!
//! - 仓库选择来自 #87 `WorkspaceHub` 快照（扫描结果）+ 活动标签仓库；
//! - 预检表与结果表均使用 GPUI Kit `DataTable`（虚拟滚动）；
//! - 运行 / 预检 / 重试均走后台线程，面板泵把 `batch-engine` 限频事件流
//!   排入模型并刷新表（主线程无 git IO）；
//! - 可展开每仓日志、导出 CSV、打开冲突面板（#94）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::component::dock::{BasePanel, DockArea, Panel as DockPanel, PanelEvent};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _,
    WeakEntity, Window, div, px, rgb,
};

use batch_engine::{DirtyPolicy, IssuePolicy, Operation};

use super::model::{
    BatchPhase, BatchUiConfig, BatchUiModel, IssueKind, OperationChoice, PrecheckDisplayRow,
    ResultDisplayRow, default_csv_path, dirty_policy_label, issue_policy_label,
};
use crate::commit_graph::SessionRegistry;
use crate::panels::activate_conflict_panel;
use crate::repo_list::{WorkspaceHub, WorkspaceHubGlobal};

/// 面板名（持久化契约，冻结）。
pub const BATCH_PANEL: &str = "BatchPanel";

/// `--batch-demo` 真机演示/截图模式：默认布局展开底 dock 并选中批量面板
/// （`auto = true` 时面板自动全选已扫描仓库、预检并运行一次 Fetch/Pull
/// 以便截图展示完整预检表与结果表）。
#[derive(Debug, Clone, Copy)]
pub struct BatchDemoRun {
    /// 窗口保持毫秒数（与其它 demo 模式一致，仅作演示标记）。
    pub hold_ms: u64,
    /// 是否自动执行「全选 → dry-run → 运行」。
    pub auto: bool,
}

impl gpui_kit::Global for BatchDemoRun {}

/// 面板泵：忙时 20ms，空闲 120ms；面板释放即退出。
fn spawn_batch_pump(window: &mut Window, cx: &mut Context<BatchPanel>) {
    cx.spawn_in(window, async move |this, cx| {
        loop {
            let busy = this.update_in(cx, |panel, _window, cx| {
                panel.batch_view_mut().poll(cx);
                panel.batch_view().model.is_busy()
            });
            let busy = match busy {
                Ok(busy) => busy,
                Err(_) => return,
            };
            cx.background_executor()
                .timer(if busy {
                    Duration::from_millis(20)
                } else {
                    Duration::from_millis(120)
                })
                .await;
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// DataTable delegates
// ---------------------------------------------------------------------------

struct BatchPrecheckDelegate {
    shared: Arc<Mutex<Vec<PrecheckDisplayRow>>>,
    weak_panel: WeakEntity<BatchPanel>,
}

impl TableDelegate for BatchPrecheckDelegate {
    fn columns_count(&self, _: &App) -> usize {
        4
    }

    fn rows_count(&self, _: &App) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("repo", "仓库").width(px(170.0)),
            1 => Column::new("issues", "预检分类（五类）").width(px(280.0)),
            2 => Column::new("decision", "决策 / 跳过原因").width(px(220.0)),
            _ => Column::new("policy", "逐仓策略（点击切换）").width(px(230.0)),
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let guard = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let row = guard.get(row_ix)?;
        let label = match col_ix {
            0 => format!("{} ({})", row.repo_name, row.repo_display),
            1 => {
                if row.issues.is_empty() {
                    "clean".to_string()
                } else {
                    row.issues.join("; ")
                }
            }
            2 => {
                if row.decision_detail.is_empty() {
                    row.decision.clone()
                } else {
                    format!("{}: {}", row.decision, row.decision_detail)
                }
            }
            _ => row
                .policy_chips
                .iter()
                .map(|(_, label)| label.clone())
                .collect::<Vec<_>>()
                .join("; "),
        };
        Some(SharedString::from(label))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let row = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(row_ix)
            .cloned();
        let Some(row) = row else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let border = theme.border;
        let amber: Hsla = rgb(0xe5b445).into();
        let green: Hsla = rgb(0x2fbf71).into();
        let red: Hsla = rgb(0xef6e5e).into();
        let blue: Hsla = rgb(0x4c8bf5).into();
        match col_ix {
            0 => div()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_size(px(11.0))
                .text_color(foreground)
                .child(SharedString::from(row.repo_name.clone()))
                .into_any_element(),
            1 => {
                if row.issues.is_empty() {
                    div()
                        .text_size(px(10.0))
                        .text_color(green)
                        .child("clean")
                        .into_any_element()
                } else {
                    let mut chips = h_flex().flex_wrap().gap_1();
                    for issue in &row.issues {
                        chips = chips.child(
                            div()
                                .flex_none()
                                .px_1()
                                .rounded_sm()
                                .border_1()
                                .border_color(amber)
                                .text_size(px(9.5))
                                .text_color(amber)
                                .child(SharedString::from(issue.clone())),
                        );
                    }
                    chips.into_any_element()
                }
            }
            2 => {
                let color = match row.decision.as_str() {
                    "Run" => green,
                    "RunWithAutoStash" => blue,
                    "Fail" => red,
                    _ => amber,
                };
                v_flex()
                    .min_w_0()
                    .gap_0()
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(color)
                            .child(SharedString::from(row.decision.clone())),
                    )
                    .when(!row.decision_detail.is_empty(), |this| {
                        this.child(
                            div()
                                .text_size(px(9.5))
                                .text_color(muted)
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(SharedString::from(row.decision_detail.clone())),
                        )
                    })
                    .into_any_element()
            }
            _ => {
                if row.policy_chips.is_empty() {
                    return div()
                        .text_size(px(10.0))
                        .text_color(muted)
                        .child("—")
                        .into_any_element();
                }
                let mut chips = h_flex().flex_wrap().gap_1();
                let failed = row.decision == "Fail";
                let colors = (
                    fg_color(failed, muted, foreground),
                    border,
                    theme.background,
                );
                for (kind, label) in &row.policy_chips {
                    let weak = self.weak_panel.clone();
                    let kind = *kind;
                    let id = match kind {
                        IssueKind::Dirty => {
                            SharedString::from(format!("batch-dirty-policy-{row_ix}"))
                        }
                        other => SharedString::from(format!(
                            "batch-issue-policy-{row_ix}-{}",
                            other.code()
                        )),
                    };
                    let label = SharedString::from(label.clone());
                    chips = chips.child(
                        div()
                            .id(ElementId::Name(id))
                            .test_support()
                            .aria_label(label.clone())
                            .flex_none()
                            .px_1()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(colors.1)
                            .text_size(px(9.5))
                            .text_color(if failed { amber } else { colors.0 })
                            .hover(|el| el.bg(rgb(0x1f2937)))
                            .on_click(move |_event, _window, cx: &mut App| {
                                if let Some(panel) = weak.upgrade() {
                                    panel.update(cx, |panel, cx| match kind {
                                        IssueKind::Dirty => panel.cycle_dirty_policy_at(row_ix, cx),
                                        other => panel.cycle_issue_policy_at(row_ix, other, cx),
                                    });
                                }
                            })
                            .child(label),
                    );
                }
                chips.into_any_element()
            }
        }
    }
}

fn fg_color(failed: bool, muted: Hsla, foreground: Hsla) -> Hsla {
    if failed { muted } else { foreground }
}

struct BatchResultDelegate {
    shared: Arc<Mutex<Vec<ResultDisplayRow>>>,
    weak_panel: WeakEntity<BatchPanel>,
}

impl TableDelegate for BatchResultDelegate {
    fn columns_count(&self, _: &App) -> usize {
        6
    }

    fn rows_count(&self, _: &App) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("repo", "仓库").width(px(170.0)),
            1 => Column::new("operation", "操作").width(px(120.0)),
            2 => Column::new("result", "结果").width(px(120.0)),
            3 => Column::new("duration", "耗时").width(px(85.0)),
            4 => Column::new("summary", "错误摘要").width(px(280.0)),
            _ => Column::new("log", "日志").width(px(80.0)),
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let guard = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let row = guard.get(row_ix)?;
        let label = match col_ix {
            0 => format!("{} ({})", row.repo_name, row.repo_display),
            1 => row.operation.clone(),
            2 => row.result.clone(),
            3 => row.duration.clone(),
            4 => row.summary.clone(),
            _ => {
                if row.log_expanded {
                    "收起日志".to_string()
                } else {
                    "展开日志".to_string()
                }
            }
        };
        Some(SharedString::from(label))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let row = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(row_ix)
            .cloned();
        let Some(row) = row else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let border = theme.border;
        let green: Hsla = rgb(0x2fbf71).into();
        let red: Hsla = rgb(0xef6e5e).into();
        let amber: Hsla = rgb(0xe5b445).into();
        let blue: Hsla = rgb(0x4c8bf5).into();
        match col_ix {
            0 => div()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_size(px(11.0))
                .text_color(foreground)
                .child(SharedString::from(row.repo_name.clone()))
                .into_any_element(),
            1 => div()
                .text_size(px(10.5))
                .text_color(foreground)
                .child(SharedString::from(row.operation.clone()))
                .into_any_element(),
            2 => {
                let color = match row.result.as_str() {
                    "success" | "synced" | "fast-forwarded" | "rebased" => green,
                    "failed" | "auth-failed" | "push-rejected" => red,
                    "conflict" => amber,
                    "skipped"
                    | "skipped-dirty"
                    | "skipped-no-upstream"
                    | "skipped-precheck"
                    | "cancelled"
                    | "aborted" => blue,
                    _ => foreground,
                };
                let mut text = row.result.clone();
                if row.is_live {
                    text.push_str(" …");
                }
                div()
                    .text_size(px(10.5))
                    .text_color(color)
                    .child(SharedString::from(text))
                    .into_any_element()
            }
            3 => div()
                .text_size(px(10.0))
                .text_color(muted)
                .child(SharedString::from(row.duration.clone()))
                .into_any_element(),
            4 => {
                let color = if row.summary.is_empty() {
                    muted
                } else if row.status_label == "failed" {
                    red
                } else {
                    amber
                };
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(10.0))
                    .text_color(color)
                    .child(SharedString::from(row.summary.clone()))
                    .into_any_element()
            }
            _ => {
                let weak = self.weak_panel.clone();
                let label = SharedString::from(if row.log_expanded { "收起" } else { "展开" });
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "batch-log-toggle-{row_ix}"
                    ))))
                    .test_support()
                    .aria_label(label.clone())
                    .flex_none()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(border)
                    .text_size(px(10.0))
                    .text_color(foreground)
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(move |_event, _window, cx: &mut App| {
                        if let Some(panel) = weak.upgrade() {
                            panel.update(cx, |panel, cx| panel.toggle_log_at(row_ix, cx));
                        }
                    })
                    .child(label)
                    .into_any_element()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// BatchView：面板内容
// ---------------------------------------------------------------------------

pub struct BatchView {
    model: BatchUiModel,
    hub: Option<Arc<WorkspaceHub>>,
    active_repo: Option<PathBuf>,
    seen_hub_revision: Option<u64>,
    context_synced: bool,
    precheck_shared: Arc<Mutex<Vec<PrecheckDisplayRow>>>,
    results_shared: Arc<Mutex<Vec<ResultDisplayRow>>>,
    precheck_table: Entity<TableState<BatchPrecheckDelegate>>,
    results_table: Entity<TableState<BatchResultDelegate>>,
    csv_input: Entity<InputState>,
    _csv_subscription: Subscription,
    area: Option<WeakEntity<DockArea>>,
    demo_phase: u8,
}

impl BatchView {
    fn new(
        window: &mut Window,
        cx: &mut Context<BatchPanel>,
        config: BatchUiConfig,
        hub: Option<Arc<WorkspaceHub>>,
        active_repo: Option<PathBuf>,
        area: Option<WeakEntity<DockArea>>,
    ) -> Self {
        let model = match BatchUiModel::new(config) {
            Ok(model) => model,
            Err(err) => {
                // 引擎初始化失败（极罕见）：用最小配置兜底并存错误提示。
                let mut model = BatchUiModel::new(BatchUiConfig::default())
                    .expect("batch engine default config must build");
                model.set_error(err);
                model
            }
        };
        let precheck_shared = Arc::new(Mutex::new(Vec::new()));
        let results_shared = Arc::new(Mutex::new(Vec::new()));
        let weak_panel = cx.weak_entity();
        let precheck_table = cx.new(|cx| {
            TableState::new(
                BatchPrecheckDelegate {
                    shared: Arc::clone(&precheck_shared),
                    weak_panel: weak_panel.clone(),
                },
                window,
                cx,
            )
            .col_resizable(true)
        });
        let results_table = cx.new(|cx| {
            TableState::new(
                BatchResultDelegate {
                    shared: Arc::clone(&results_shared),
                    weak_panel,
                },
                window,
                cx,
            )
            .col_resizable(true)
        });
        let csv_path = model.csv_path().to_string_lossy().into_owned();
        let csv_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(csv_path)
                .placeholder("CSV 导出路径")
        });
        let csv_subscription = cx.subscribe_in(
            &csv_input,
            window,
            |this, state, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    let path = state.read(cx).value().to_string();
                    this.view.model.set_csv_path(path);
                }
            },
        );
        let mut view = Self {
            model,
            hub,
            active_repo,
            seen_hub_revision: None,
            context_synced: false,
            precheck_shared,
            results_shared,
            precheck_table,
            results_table,
            csv_input,
            _csv_subscription: csv_subscription,
            area,
            demo_phase: 0,
        };
        // 初始同步一次上下文。
        view.sync_context_and_tables(cx);
        view
    }

    /// 模型只读访问。
    pub fn model(&self) -> &BatchUiModel {
        &self.model
    }

    /// 模型可变访问（测试注入/读取）。
    pub fn model_mut(&mut self) -> &mut BatchUiModel {
        &mut self.model
    }

    fn sync_context_and_tables(&mut self, cx: &mut Context<BatchPanel>) {
        if self.hub.is_none()
            && let Some(hub) = cx
                .try_global::<WorkspaceHubGlobal>()
                .and_then(|global| global.hub.clone())
        {
            if hub.revision() != 0 {
                hub.start();
            }
            self.hub = Some(hub);
        }
        let mut context_changed = false;
        if let Some(hub) = &self.hub {
            hub.start();
            let revision = hub.revision();
            if self.seen_hub_revision != Some(revision) {
                self.seen_hub_revision = Some(revision);
                let snapshot = hub.snapshot();
                let workspace_repos: Vec<PathBuf> = snapshot
                    .repos
                    .iter()
                    .map(|repo| repo.repo.path.clone())
                    .collect();
                self.model
                    .sync_context(self.active_repo.as_deref(), &workspace_repos);
                context_changed = true;
            }
        } else if !self.context_synced {
            self.context_synced = true;
            self.model.sync_context(self.active_repo.as_deref(), &[]);
            context_changed = true;
        }
        if context_changed {
            self.push_table_rows(cx);
        }
    }

    fn push_table_rows(&mut self, cx: &mut Context<BatchPanel>) {
        let precheck_rows = self.model.precheck_display_rows();
        let result_rows = self.model.result_display_rows();
        *self
            .precheck_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = precheck_rows;
        *self
            .results_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = result_rows;
        self.precheck_table
            .update(cx, |table, cx| table.refresh(cx));
        self.results_table.update(cx, |table, cx| table.refresh(cx));
    }

    /// 泵入口：同步 WorkspaceHub 仓库、排空后台消息、刷新表；
    /// 返回模型是否忙（面板泵据此决定轮询间隔）。
    pub fn poll(&mut self, cx: &mut Context<BatchPanel>) -> bool {
        self.sync_context_and_tables(cx);
        let changed = self.model.poll_worker();
        if changed {
            self.push_table_rows(cx);
            cx.notify();
        }
        self.maybe_demo_autopilot(cx);
        self.model.is_busy()
    }

    fn maybe_demo_autopilot(&mut self, cx: &mut Context<BatchPanel>) {
        let Some(demo) = cx.try_global::<BatchDemoRun>().cloned() else {
            return;
        };
        if !demo.auto {
            return;
        }
        if let Some(hub) = &self.hub
            && hub.snapshot().scanning
        {
            return;
        }
        if self.demo_phase == 0 && !self.model.available_repos().is_empty() && !self.model.is_busy()
        {
            self.model.select_all_available();
            self.model.set_operation(OperationChoice::PullRebase);
            if self.model.start_dry_run().is_ok() {
                self.demo_phase = 1;
                cx.notify();
            }
        } else if self.demo_phase == 1 && !self.model.is_busy() && self.model.dry_run().is_some() {
            if self.model.start_run().is_ok() {
                self.demo_phase = 2;
                cx.notify();
            }
        } else if self.demo_phase == 2 && !self.model.is_busy() && self.model.report().is_some() {
            self.demo_phase = 3;
        }
    }

    // -----------------------------------------------------------------------
    // 渲染
    // -----------------------------------------------------------------------

    pub fn render(&mut self, cx: &mut Context<BatchPanel>) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let background = cx.theme().background;
        let amber: Hsla = rgb(0xe5b445).into();
        let green: Hsla = rgb(0x2fbf71).into();
        let blue: Hsla = rgb(0x4c8bf5).into();
        let red: Hsla = rgb(0xef6e5e).into();

        let busy = self.model.is_busy();
        let selected_count = self.model.selected_repos().len();
        let available_count = self.model.available_count();
        let running = self.model.is_running();
        let can_cancel = running && !self.model.cancel_requested();
        let failed_count = self
            .model
            .report()
            .map_or(0, |report| report.failed_count());
        let has_report = self.model.report().is_some();
        let current_op = self.model.operation();
        let op_active_bg: Hsla = rgb(0x24304a).into();
        let repo_selected_bg: Hsla = rgb(0x16261d).into();
        let force_on_bg: Hsla = rgb(0x2a1f1a).into();

        // ---- 操作选择工具栏 ----
        let mut op_row = h_flex().flex_wrap().items_center().gap_1().w_full();
        op_row = op_row.child(
            div()
                .flex_none()
                .text_size(px(10.5))
                .text_color(muted)
                .child("操作："),
        );
        for op in OperationChoice::ALL {
            let active = op == current_op;
            let id = SharedString::from(format!("batch-op-{}", op.key()));
            let label = SharedString::from(op.label());
            op_row = op_row.child(
                div()
                    .id(ElementId::Name(id))
                    .test_support()
                    .aria_label(label.clone())
                    .flex_none()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(if active { blue } else { border })
                    .bg(if active { op_active_bg } else { background })
                    .text_size(px(10.5))
                    .text_color(if active { blue } else { muted })
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(cx.listener(move |panel, _event, _window, cx| {
                        panel.view.model.set_operation(op);
                        panel.view.push_table_rows(cx);
                        cx.notify();
                    }))
                    .child(label),
            );
        }

        // ---- 动作按钮 ----
        let mut action_row = h_flex().flex_wrap().items_center().gap_1().w_full();
        action_row = action_row
            .child(action_chip(
                "batch-dry-run",
                "预检 (dry-run)",
                !busy && selected_count > 0,
                false,
                ActionTone::Normal,
                cx,
                |panel, _window, cx| {
                    match panel.view.model.start_dry_run() {
                        Ok(()) => {
                            panel.view.model.set_notice("预检中…");
                        }
                        Err(err) => panel.view.model.set_error(err),
                    }
                    panel.view.push_table_rows(cx);
                    cx.notify();
                },
            ))
            .child(action_chip(
                "batch-run",
                "运行",
                !busy && selected_count > 0,
                false,
                ActionTone::Primary,
                cx,
                |panel, _window, cx| {
                    match panel.view.model.start_run() {
                        Ok(()) => {}
                        Err(err) => panel.view.model.set_error(err),
                    }
                    panel.view.push_table_rows(cx);
                    cx.notify();
                },
            ))
            .child(action_chip(
                "batch-cancel",
                "取消",
                can_cancel,
                false,
                ActionTone::Danger,
                cx,
                |panel, _window, cx| {
                    panel.view.model.cancel();
                    panel.view.push_table_rows(cx);
                    cx.notify();
                },
            ))
            .child(action_chip(
                "batch-retry-failed",
                format!("重试失败项 ({failed_count})"),
                !busy && failed_count > 0,
                false,
                ActionTone::Normal,
                cx,
                |panel, _window, cx| {
                    if let Err(err) = panel.view.model.retry_failed_async() {
                        panel.view.model.set_error(err);
                    }
                    panel.view.push_table_rows(cx);
                    cx.notify();
                },
            ))
            .child(action_chip(
                "batch-export-csv",
                "导出 CSV",
                !busy && has_report,
                false,
                ActionTone::Normal,
                cx,
                |panel, _window, cx| {
                    let path = panel.view.csv_input.read(cx).value().to_string();
                    if !path.trim().is_empty() {
                        panel.view.model.set_csv_path(path.trim());
                    }
                    if let Err(err) = panel.view.model.export_csv() {
                        panel.view.model.set_error(err);
                    }
                    panel.view.push_table_rows(cx);
                    cx.notify();
                },
            ));

        let three_no_text = "批量三不：不删除任何东西 · 不 force-push（除非该仓库显式开启 force-with-lease）· 绝不触碰选择集之外的仓库";
        let status_text = self.model.status_text();
        let notice_text = self.model.error().or(self.model.notice()).unwrap_or("");
        let notice_color = if self.model.error().is_some() {
            red
        } else {
            muted
        };

        let toolbar = v_flex()
            .w_full()
            .flex_none()
            .px_2()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(border)
            .child(op_row)
            .child(action_row)
            .child(
                div()
                    .id(ElementId::Name("batch-three-no".into()))
                    .test_support()
                    .aria_label(SharedString::from(three_no_text))
                    .w_full()
                    .text_size(px(10.0))
                    .text_color(amber)
                    .whitespace_normal()
                    .child(SharedString::from(three_no_text)),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .id(ElementId::Name("batch-status".into()))
                            .test_support()
                            .aria_label(SharedString::from(status_text.clone()))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(10.5))
                            .text_color(muted)
                            .child(SharedString::from(status_text)),
                    )
                    .child(
                        div()
                            .id(ElementId::Name("batch-notice".into()))
                            .test_support()
                            .aria_label(SharedString::from(notice_text.to_string()))
                            .max_w(px(360.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(10.5))
                            .text_color(notice_color)
                            .child(SharedString::from(notice_text.to_string())),
                    ),
            );

        // ---- 主体（可滚动） ----
        let mut body = v_flex()
            .id(ElementId::Name("batch-body".into()))
            .w_full()
            .flex_1()
            .min_h_0()
            .gap_2()
            .p_2()
            .overflow_y_scroll();

        // 仓库选择
        let mut repo_buttons = h_flex().flex_wrap().gap_1().items_center().w_full();
        if self.model.available_repos().is_empty() {
            repo_buttons = repo_buttons.child(div().text_size(px(10.5)).text_color(muted).child(
                "未发现 Workspace 仓库：在仓库列表面板添加 Workspace 根目录，或打开仓库标签。",
            ));
        } else {
            for (index, repo) in self
                .model
                .available_repos()
                .to_vec()
                .into_iter()
                .enumerate()
            {
                let selected = self.model.is_selected(&repo);
                let name = BatchUiModel::display_name(&repo);
                let path_display = crate::repo_list::display_path(&repo);
                let label = format!(
                    "{} {} — {}",
                    if selected { "☑" } else { "☐" },
                    name,
                    path_display
                );
                let text = if selected {
                    format!("☑ {name}")
                } else {
                    format!("☐ {name}")
                };
                repo_buttons = repo_buttons.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "batch-repo-toggle-{index}"
                        ))))
                        .test_support()
                        .aria_label(SharedString::from(label))
                        .flex_none()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(if selected { green } else { border })
                        .bg(if selected {
                            repo_selected_bg
                        } else {
                            background
                        })
                        .text_size(px(10.5))
                        .text_color(if selected { green } else { foreground })
                        .hover(|el| el.bg(rgb(0x1f2937)))
                        .on_click(cx.listener(move |panel, _event, _window, cx| {
                            panel.view.model.toggle_repo(&repo);
                            panel.view.push_table_rows(cx);
                            cx.notify();
                        }))
                        .child(SharedString::from(text)),
                );
            }
        }
        let mut repo_section = v_flex()
            .w_full()
            .gap_1()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .id(ElementId::Name("batch-selection-summary".into()))
                            .test_support()
                            .aria_label(SharedString::from(format!(
                                "仓库选择：已选 {selected_count} / 可用 {available_count}"
                            )))
                            .text_size(px(11.0))
                            .text_color(foreground)
                            .child(SharedString::from(format!(
                                "仓库选择（已选 {selected_count} / 可用 {available_count}）"
                            ))),
                    )
                    .child(small_chip(
                        "batch-select-all",
                        "全选",
                        !busy && available_count > 0,
                        cx,
                        |panel, cx| {
                            panel.view.model.select_all_available();
                            panel.view.push_table_rows(cx);
                        },
                    ))
                    .child(small_chip(
                        "batch-clear-selection",
                        "清空",
                        !busy && selected_count > 0,
                        cx,
                        |panel, cx| {
                            panel.view.model.clear_selection();
                            panel.view.push_table_rows(cx);
                        },
                    )),
            )
            .child(repo_buttons);

        if current_op == OperationChoice::Push {
            let mut force_row = h_flex().flex_wrap().gap_1().items_center().w_full().child(
                div()
                    .flex_none()
                    .text_size(px(10.5))
                    .text_color(amber)
                    .child(
                        "逐仓显式 force-with-lease（默认关；仅开启的仓库带 --force-with-lease）：",
                    ),
            );
            if selected_count == 0 {
                force_row = force_row.child(
                    div()
                        .text_size(px(10.0))
                        .text_color(muted)
                        .child("（先选择仓库）"),
                );
            }
            for (index, repo) in self.model.selected_repos().to_vec().into_iter().enumerate() {
                let on = self.model.force_with_lease(&repo);
                let name = BatchUiModel::display_name(&repo);
                let path_display = crate::repo_list::display_path(&repo);
                let label = format!(
                    "force-with-lease {} — {}：{}",
                    name,
                    path_display,
                    if on { "开" } else { "关" }
                );
                force_row = force_row.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "batch-force-{index}"
                        ))))
                        .test_support()
                        .aria_label(SharedString::from(label))
                        .flex_none()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(if on { amber } else { border })
                        .bg(if on { force_on_bg } else { background })
                        .text_size(px(10.0))
                        .text_color(if on { amber } else { muted })
                        .hover(|el| el.bg(rgb(0x1f2937)))
                        .on_click(cx.listener(move |panel, _event, _window, cx| {
                            panel.view.model.toggle_force_with_lease(&repo);
                            panel.view.push_table_rows(cx);
                            cx.notify();
                        }))
                        .child(SharedString::from(format!(
                            "{} {}",
                            if on {
                                "⚠ force-with-lease: ON"
                            } else {
                                "force-with-lease: off"
                            },
                            name
                        ))),
                );
            }
            repo_section = repo_section.child(force_row);
        }
        body = body.child(repo_section);

        // 预检表（DataTable）
        let precheck_count = self
            .precheck_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        let precheck_block = v_flex().w_full().gap_1().child(
            h_flex().w_full().gap_2().items_center().child(
                div()
                    .text_size(px(11.0))
                    .text_color(foreground)
                    .child(SharedString::from(format!(
                        "dry-run 预检表（batch-engine 分类器 + plan；{precheck_count} 行）"
                    ))),
            ),
        );
        let precheck_block = if precheck_count == 0 {
            precheck_block.child(
                div()
                    .id(ElementId::Name("batch-precheck-empty".into()))
                    .test_support()
                    .aria_label("尚未预检")
                    .text_size(px(10.5))
                    .text_color(muted)
                    .child("尚未预检：选择仓库与操作后点击「预检 (dry-run)」，将逐仓显示五类预检条件、默认跳过原因与可改策略。"),
            )
        } else {
            precheck_block.child(
                div()
                    .id(ElementId::Name("batch-precheck-table".into()))
                    .test_support()
                    .w_full()
                    .h(px(150.0))
                    .border_1()
                    .border_color(border)
                    .child(
                        DataTable::new(&self.precheck_table)
                            .stripe(true)
                            .bordered(false)
                            .with_size(Size::Small),
                    ),
            )
        };
        let commands_text = self.model.dry_run_commands_text();
        let precheck_block = precheck_block.child(
            div()
                .id(ElementId::Name("batch-dry-run-commands".into()))
                .test_support()
                .aria_label(SharedString::from(commands_text.clone()))
                .w_full()
                .max_h(px(80.0))
                .overflow_y_scroll()
                .p_1()
                .rounded_sm()
                .bg(rgb(0x111827))
                .border_1()
                .border_color(border)
                .text_size(px(9.5))
                .text_color(muted)
                .whitespace_normal()
                .child(SharedString::from(commands_text)),
        );
        body = body.child(precheck_block);

        // Quick Sync 冲突提示
        let conflicts = self.model.conflict_notices();
        if !conflicts.is_empty() {
            let labels = conflicts
                .iter()
                .map(|notice| {
                    format!(
                        "{} ({}) — {}",
                        notice.repo_display, notice.kind, notice.detail
                    )
                })
                .collect::<Vec<_>>()
                .join(" | ");
            let area = self.area.clone();
            body = body.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .id(ElementId::Name("batch-conflict-notice".into()))
                            .test_support()
                            .aria_label(SharedString::from(format!("Quick Sync 冲突：{labels}")))
                            .flex_1()
                            .min_w_0()
                            .text_size(px(10.5))
                            .text_color(amber)
                            .whitespace_normal()
                            .child(SharedString::from(format!("Quick Sync 冲突：{labels}"))),
                    )
                    .child(
                        div()
                            .id(ElementId::Name("batch-open-conflict".into()))
                            .test_support()
                            .aria_label("打开冲突面板")
                            .flex_none()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(amber)
                            .text_size(px(10.5))
                            .text_color(amber)
                            .hover(|el| el.bg(rgb(0x1f2937)))
                            .on_click(cx.listener(move |_panel, _event, window, cx| {
                                activate_conflict_panel(area.as_ref(), window, cx);
                                cx.notify();
                            }))
                            .child("打开冲突面板"),
                    ),
            );
        }

        // 结果表（DataTable）
        let result_count = self
            .results_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        let mut results_block = v_flex().w_full().gap_1().child(
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(foreground)
                        .child(SharedString::from(format!(
                            "结果表（DataTable：仓库 / 操作 / 结果 / 耗时 / 错误摘要 / 日志；{result_count} 行）"
                        ))),
                ),
        );
        if result_count == 0 {
            results_block = results_block.child(
                div()
                    .id(ElementId::Name("batch-results-empty".into()))
                    .test_support()
                    .aria_label("尚无结果")
                    .text_size(px(10.5))
                    .text_color(muted)
                    .child("尚无结果：点击「运行」后在后台线程执行（事件流 ≤30/s），结果在此逐仓显示。"),
            );
        } else {
            results_block = results_block.child(
                div()
                    .id(ElementId::Name("batch-results-table".into()))
                    .test_support()
                    .w_full()
                    .h(px(150.0))
                    .border_1()
                    .border_color(border)
                    .child(
                        DataTable::new(&self.results_table)
                            .stripe(true)
                            .bordered(false)
                            .with_size(Size::Small),
                    ),
            );
        }
        // 可展开日志
        let expanded_logs = self.model.expanded_logs();
        if !expanded_logs.is_empty() {
            let text = expanded_logs
                .iter()
                .map(|(repo, log)| {
                    let name = crate::repo_list::display_path(repo);
                    if log.trim().is_empty() {
                        format!("== {name} ==\n(无日志输出)")
                    } else {
                        format!("== {name} ==\n{log}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            results_block = results_block.child(
                div()
                    .id(ElementId::Name("batch-log-panel".into()))
                    .test_support()
                    .aria_label(SharedString::from(text.clone()))
                    .w_full()
                    .max_h(px(120.0))
                    .overflow_y_scroll()
                    .p_1()
                    .rounded_sm()
                    .bg(rgb(0x111827))
                    .border_1()
                    .border_color(border)
                    .text_size(px(9.5))
                    .text_color(muted)
                    .whitespace_normal()
                    .child(SharedString::from(text)),
            );
        }
        body = body.child(results_block);

        // CSV 导出路径输入
        body = body.child(
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .flex_none()
                        .text_size(px(10.5))
                        .text_color(muted)
                        .child("CSV 路径："),
                )
                .child(div().flex_1().min_w_0().child(Input::new(&self.csv_input))),
        );

        v_flex()
            .id(ElementId::Name("batch-panel".into()))
            .test_support()
            .size_full()
            .text_color(foreground)
            .child(toolbar)
            .child(body)
            .into_any_element()
    }
}

#[derive(Clone, Copy)]
enum ActionTone {
    Normal,
    Primary,
    Danger,
}

fn action_chip(
    id: &'static str,
    label: impl Into<SharedString>,
    enabled: bool,
    _active: bool,
    tone: ActionTone,
    cx: &mut Context<BatchPanel>,
    on_click: impl Fn(&mut BatchPanel, &mut Window, &mut Context<BatchPanel>) + 'static,
) -> AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let background = cx.theme().background;
    let label: SharedString = label.into();
    let accent: Hsla = match tone {
        ActionTone::Normal => rgb(0x4c8bf5).into(),
        ActionTone::Primary => rgb(0x2fbf71).into(),
        ActionTone::Danger => rgb(0xef6e5e).into(),
    };
    let tone_bg: Hsla = match tone {
        ActionTone::Normal => background,
        ActionTone::Primary => rgb(0x16261d).into(),
        ActionTone::Danger => rgb(0x2a1f1a).into(),
    };
    let text_color: Hsla = if enabled { accent } else { muted };
    let mut element = div()
        .id(ElementId::Name(SharedString::from(id)))
        .test_support()
        .aria_label(label.clone())
        .flex_none()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(if enabled { accent } else { border })
        .bg(tone_bg)
        .text_size(px(10.5))
        .text_color(text_color)
        .child(label);
    if enabled {
        element = element
            .hover(|el| el.bg(rgb(0x1f2937)))
            .on_click(cx.listener(move |panel, _event, window, cx| {
                on_click(panel, window, cx);
                cx.notify();
            }));
    }
    element.into_any_element()
}

fn small_chip(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    cx: &mut Context<BatchPanel>,
    on_click: impl Fn(&mut BatchPanel, &mut Context<BatchPanel>) + 'static,
) -> AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let foreground = cx.theme().foreground;
    let mut element = div()
        .id(ElementId::Name(SharedString::from(id)))
        .test_support()
        .aria_label(label)
        .flex_none()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .text_size(px(10.0))
        .text_color(if enabled { foreground } else { muted })
        .child(label);
    if enabled {
        element = element
            .hover(|el| el.bg(rgb(0x1f2937)))
            .on_click(cx.listener(move |panel, _event, _window, cx| {
                on_click(panel, cx);
                cx.notify();
            }));
    }
    element.into_any_element()
}

// ---------------------------------------------------------------------------
// BatchPanel（Dock 面板包装）
// ---------------------------------------------------------------------------

/// 底 dock 批量操作面板（issue #89 / docs/plan.md §10.4 UI 部分）。
pub struct BatchPanel {
    focus: FocusHandle,
    view: BatchView,
}

impl BatchPanel {
    /// 无仓库上下文的构建（测试/独立构建）：从全局 WorkspaceHub 取仓库列表。
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hub = cx
            .try_global::<WorkspaceHubGlobal>()
            .and_then(|global| global.hub.clone());
        Self::with_hub_and_active(hub, None, None, window, cx)
    }

    /// 测试注入：显式 WorkspaceHub 与活动仓库。
    pub fn with_hub_and_active(
        hub: Option<Arc<WorkspaceHub>>,
        active_repo: Option<PathBuf>,
        area: Option<WeakEntity<DockArea>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let view = BatchView::new(
            window,
            cx,
            BatchUiConfig {
                csv_path: default_csv_path(),
                ..BatchUiConfig::default()
            },
            hub,
            active_repo,
            area,
        );
        spawn_batch_pump(window, cx);
        Self { focus, view }
    }

    /// 正式装配入口：按 DockArea 取该标签的活动仓库与会话（多标签跟随活动仓库）。
    pub fn for_area(
        window: &mut Window,
        cx: &mut Context<Self>,
        area_id: Option<gpui_kit::EntityId>,
        area_weak: Option<WeakEntity<DockArea>>,
    ) -> Self {
        let active_repo = area_id
            .and_then(|id| SessionRegistry::lookup(cx, id))
            .and_then(|entry| entry.session)
            .map(|session| session.repo_path().to_path_buf());
        let hub = cx
            .try_global::<WorkspaceHubGlobal>()
            .and_then(|global| global.hub.clone());
        Self::with_hub_and_active(hub, active_repo, area_weak, window, cx)
    }

    /// 视图只读访问（测试/集成检查用）。
    pub fn batch_view(&self) -> &BatchView {
        &self.view
    }

    /// 视图可变访问（测试注入路径/手动泵）。
    pub fn batch_view_mut(&mut self) -> &mut BatchView {
        &mut self.view
    }

    /// 手动泵（测试用；生产由面板泵定期调用）。
    pub fn poll_background(&mut self, cx: &mut Context<Self>) {
        self.view.poll(cx);
    }

    // ---- 表格点击回调（DataTable delegate 调用） ----
    fn toggle_log_at(&mut self, row: usize, cx: &mut Context<Self>) {
        if self.view.model.toggle_log_at(row).is_some() {
            self.view.push_table_rows(cx);
            cx.notify();
        }
    }

    fn cycle_dirty_policy_at(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(repo) = self
            .view
            .model
            .precheck_display_rows()
            .get(row)
            .map(|row| row.repo.clone())
        else {
            return;
        };
        let next: DirtyPolicy = self.view.model.cycle_dirty_policy(&repo);
        self.view.model.set_notice(format!(
            "{}：dirty → {}",
            repo.display(),
            dirty_policy_label(next)
        ));
        self.view.push_table_rows(cx);
        cx.notify();
    }

    fn cycle_issue_policy_at(&mut self, row: usize, kind: IssueKind, cx: &mut Context<Self>) {
        let Some(repo) = self
            .view
            .model
            .precheck_display_rows()
            .get(row)
            .map(|row| row.repo.clone())
        else {
            return;
        };
        let next: IssuePolicy = self.view.model.cycle_issue_policy(&repo, kind);
        self.view.model.set_notice(format!(
            "{}：{} → {}",
            repo.display(),
            kind.code(),
            issue_policy_label(next)
        ));
        self.view.push_table_rows(cx);
        cx.notify();
    }
}

impl BasePanel for BatchPanel {
    fn panel_name(&self) -> &'static str {
        BATCH_PANEL
    }
}

impl DockPanel for BatchPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let phase = self.view.model.phase();
        let label = match phase {
            BatchPhase::Idle => {
                if let Some(report) = self.view.model.report() {
                    format!("批量操作 · {} 项", report.outcomes.len())
                } else {
                    "批量操作".to_string()
                }
            }
            BatchPhase::DryRunning => "批量操作 · 预检中".to_string(),
            BatchPhase::Running => {
                let (done, total) = self.view.model.progress();
                format!("批量操作 · 运行中 {done}/{total}")
            }
            BatchPhase::Retrying => "批量操作 · 重试中".to_string(),
        };
        SharedString::from(label)
    }
}

impl EventEmitter<PanelEvent> for BatchPanel {}

impl Focusable for BatchPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for BatchPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.view.render(cx)
    }
}

/// 将仓库路径转为展示名（供外部调用）。
pub fn batch_repo_display(path: &Path) -> String {
    crate::repo_list::display_path(path)
}

/// 返回 `Operation` 的展示名（测试辅助）。
pub fn operation_display(operation: &Operation) -> String {
    operation.to_string()
}
