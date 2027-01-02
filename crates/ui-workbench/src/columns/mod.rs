//! 分列式多仓库展示（issue #50 / docs/plan.md §10.1，v1.0 基础版）。
//!
//! - [`model`]：列集合 / 焦点分层 / Project 快照 / 加载轨迹计数；
//! - [`project`]：`projects.json` Project 持久化；
//! - [`scheduler`]：watcher 三档降频（焦点实时 / 可见 ≥2s 慢轮询防抖合并 /
//!   隐藏按需）；
//! - [`view`]：[`ColumnsView`] GPUI 视图（列头 chips / 拖拽列宽 / 折叠标签 /
//!   Project 保存切换 / 列级错误边界 / 非焦点列仅轻量状态）。

pub mod model;
pub mod projects;
pub mod scheduler;
pub mod view;

pub use model::{
    AddColumnResult, COLUMN_RESIZE_HANDLE_WIDTH, ColumnEntry, ColumnLoadEvent, ColumnLoadKind,
    ColumnLoadStats, ColumnModel, ColumnProject, ColumnTier, DEFAULT_COLUMN_WIDTH,
    DEFAULT_PROJECT_NAME, MAX_COLUMN_WIDTH, MAX_VISIBLE_COLUMNS, MIN_COLUMN_WIDTH, ProjectColumn,
    VISIBLE_POLL_INTERVAL, clamp_width,
};
pub use projects::{PROJECTS_FILE_NAME, PROJECTS_VERSION, ProjectStore, ProjectsFile};
pub use scheduler::{ColumnScheduler, RefreshReason, RefreshRequest, SlotStats};
pub use view::{ColumnsOptions, ColumnsView, load_restored_columns_mode, projects_file};
