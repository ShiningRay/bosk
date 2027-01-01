//! workspace-scan：Bosk 的目录扫描与仓库发现核心（docs/plan.md §10.2 / issue #49）。
//!
//! 能力范围（无 UI）：
//! - 从扫描根并行遍历；发现仓库根即停止下探（天然排除其内部嵌套仓库与
//!   submodule 工作树），结果确定性排序；
//! - `.git` 目录 → 普通仓库；`.git` 文件首行 `gitdir: <path>` 纯路径解析：
//!   `<main>/.git/worktrees/...` → linked worktree，`<main>/.git/modules/...` →
//!   submodule（不进 `repos` 列表，记入 [`RepoGroup::submodules`]），其它 →
//!   普通仓库并保留 `gitdir`（可用 [`verify_toplevel_with_git`] 复核）；
//!   bare 仓库默认排除（[`ScanConfig::include_bare`] 可开）；
//! - 环防护：Unix `(dev, ino)` 集合，Windows 规范真实路径集合（符号链接/
//!   junction 解析目标）；默认剪枝清单 + 自定义 glob；可配深度上限与并发；
//! - 归组 [`RepoGroup`] 与跳过计数 [`ScanStats`]；
//! - JSON 缓存 [`ScanCache`]（版本 + Unix 时间戳，load/save）；
//! - 增量重扫：外部 watcher 把事件交给 [`RescanDebouncer`]（默认 2s 防抖），
//!   到期后调用 [`WorkspaceScanner::rescan`] 得到 [`ScanDiff`]。
//!
//! 扫描路径全程不 spawn 进程；[`verify_toplevel_with_git`] 是调用方可选复核 API。

#![forbid(unsafe_code)]

mod cache;
mod config;
mod debounce;
mod detect;
mod error;
mod glob;
mod identity;
mod model;
mod path_util;
mod scan;

pub use cache::{CACHE_VERSION, ScanCache};
pub use config::{
    DEFAULT_PRUNE_DIRS, DEFAULT_RESCAN_DEBOUNCE, ScanConfig, default_concurrency,
};
pub use debounce::RescanDebouncer;
pub use detect::{
    GitFileError, GitFileKind, parse_gitdir_contents, verify_toplevel_with_git,
};
pub use error::{ScanError, ScanResult};
pub use model::{
    DiscoveredRepo, IncrementalScan, RepoChange, RepoGroup, RepoKind, ScanDiff, ScanReport,
    ScanStats,
};
pub use scan::WorkspaceScanner;
