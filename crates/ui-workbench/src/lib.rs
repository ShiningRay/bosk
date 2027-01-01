//! ui-workbench：Bosk Phase 1 Workbench 壳层（issue #16）。
//!
//! 面板挂载状态：
//! - #18 Commit Graph → 中间 center 区（[`commit_graph`]：泳道 + 跳转 +
//!   viewmodels 流式快照；[`panels::CommitListPanel`] 的内容实现）
//! - #17 Sidebar → 左 dock 的 [`panels::SidebarPanel`]（占位）
//! - #19 Diff → 底 dock 的 [`panels::DiffPanel`]（占位）
//! - #20 Status → 底 dock 的 [`panels::StatusPanel`]（占位）
//!
//! # 虚拟化纪律（docs/plan.md §8 R3，硬性门禁）
//!
//! **超过 [`virtual_list::MAX_NON_VIRTUAL_ROWS`]（100）行的列表一律使用
//! [`virtual_list`] 封装的虚拟容器（gpui-kit 虚拟 List），禁止把大集合
//! 直接铺进普通 `div().children(...)`。** GPUI 的默认模型是「状态变 →
//! notify → 重跑视图构建」，非虚拟大列表会把帧率拖到 12fps（plan.md
//! §4.3 实测教训）。Code Review 以此为门禁。

pub mod commit_graph;
pub mod panels;
pub mod preferences;
pub mod settings;
pub mod state;
pub mod virtual_list;
pub mod workbench;

pub use commit_graph::{
    BenchRun, COMMIT_GRAPH_WINDOW, CommitGraphRows, CommitGraphSession, GraphModel, GraphShared,
    RefRow, SessionEntry, SessionRegistry,
};
pub use panels::{
    install_default_layout, register_workbench_panels, CommitListPanel, DiffPanel, SidebarPanel,
    StatusPanel,
};
pub use state::{LayoutStore, TabState, WorkbenchState, STATE_VERSION, default_state_dir};
pub use preferences::{SettingsGlobal, open_preferences, preferences_pages};
pub use settings::{SETTINGS_FILE_NAME, Settings, SettingsStore, keys as settings_keys};
pub use virtual_list::{virtual_list_state, PlaceholderRows, RowProvider, VirtualListDelegate};
pub use workbench::{
    ActivateRepoTab1, ActivateRepoTab2, ActivateRepoTab3, ActivateRepoTab4, ActivateRepoTab5,
    ActivateRepoTab6, ActivateRepoTab7, ActivateRepoTab8, ActivateRepoTab9, OpenPreferences,
    WINDOW_TITLE, WorkbenchView, default_repos, preferences_key_bindings, tab_action_bindings,
};
