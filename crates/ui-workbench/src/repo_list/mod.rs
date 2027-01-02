//! 仓库列表面板（issue #87 / docs/plan.md §10.2 UI 部分）。
//!
//! 模块划分：
//! - [`model`]：持久化（`<state-dir>/workspaces.json`）、缓存路径、过滤 /
//!   分组 / 排序纯模型、状态刷新限频门；
//! - [`hub`]：`WorkspaceHub` 多根扫描 / `ScanCache` / watcher 2s 防抖增量
//!   重扫 / 轻量状态并发加载与合并限频；
//! - [`view`]：`RepoListPanel`（Dock 左 dock 标签页）+ 虚拟列表行渲染 +
//!   过滤/分组/排序/右键菜单/添加目录 UI。

pub mod hub;
pub mod model;
pub mod view;

pub use hub::{
    RemoveRepoOutcome, RepoSnapshot, RootScanPhase, WorkspaceHub, WorkspaceRootSnapshot,
    WorkspaceSnapshot, ahead_behind_for_test, load_repo_status_for_test, workspace_cache_dir,
    workspace_cache_file_name,
};
pub use model::{
    DEFAULT_STATUS_WORKERS, GroupRow, REPO_LIST_ROW_HEIGHT, RepoEntry, RepoListOptions,
    RepoListProjection, RepoListRow, RepoRowAction, RepoSort, RepoStatusInfo, RepoStatusPhase,
    STATUS_REFRESH_MIN_INTERVAL, ScanDiffSummary, StatusGateDecision, StatusRefreshGate,
    WORKSPACE_CACHE_DIR, WORKSPACE_STATE_VERSION, WORKSPACES_FILE_NAME, WorkspaceHubConfig,
    WorkspaceStore, build_repo_projection, display_path, fnv1a64, normalize_absolute_path,
    path_key, row_element_id, workspace_cache_path, workspace_name,
};
pub use view::{
    REPO_LIST_PANEL, RepoListAutoFocus, RepoListPanel, RepoListRows, RepoListView,
    WorkspaceHubGlobal, install_workspace_hub, workspace_store_file,
};
