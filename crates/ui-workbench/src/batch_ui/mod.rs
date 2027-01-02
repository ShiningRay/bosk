//! 批量操作 UI（issue #89 / docs/plan.md §10.4 / §10.5）。
//!
//! - [`model`]：无 GPUI 依赖的状态模型——仓库选择 / Operation 选择 /
//!   dry-run 预检表 / 后台运行与取消 / 结果与日志 / 重试失败项 / CSV /
//!   Quick Sync 冲突提示；直接复用 `batch-engine` 公开 API；
//! - [`view`]：GPUI 面板 [`BatchPanel`]（底 dock 标签页 `BatchPanel`）+
//!   预检表与结果表两个 GPUI Kit `DataTable` + 事件泵与「批量三不」提示。

pub mod model;
pub mod view;

pub use model::{
    BATCH_EVENT_CALLBACKS_PER_SECOND, BatchPhase, BatchUiConfig, BatchUiModel, ConflictNotice,
    IssueKind, OperationChoice, PrecheckDisplayRow, ResultDisplayRow, commands_for_decision,
    conflict_kind, default_csv_path, dirty_policy_label, issue_policy_label,
};
pub use view::{
    BATCH_PANEL, BatchDemoRun, BatchPanel, BatchView, batch_repo_display, operation_display,
};
