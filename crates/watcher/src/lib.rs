//! watcher：Bosk 的文件监听层（docs/plan.md §6.1「Watcher 层」、§6.2
//! 「文件监听」行；对应 issue #13）。
//!
//! # 职责
//! - **监听对象**：仓库工作区（递归）+ `.git` 状态文件（HEAD、refs/、
//!   packed-refs、index、MERGE_HEAD 等）。linked worktree（`.git` 为文件）
//!   时额外监听其真实 gitdir。
//! - **噪音排除**：`.git/objects/**` 临时写、`*.lock` 抖动、`.git` 内非
//!   状态文件（COMMIT_EDITMSG、hooks、config 等）、工作区构建噪音目录
//!   （target/node_modules/build/dist/.cache/vendor，可配）。
//! - **事件分类**：每条原始事件归为 [`ChangeClass::Refs`]（HEAD/refs/
//!   packed-refs 等）、[`ChangeClass::Index`]（.git/index）、
//!   [`ChangeClass::Worktree`]（附仓库相对路径）或 [`ChangeClass::Noise`]。
//! - **防抖合并**：默认 800ms 窗口（可配 500–1000ms）内全部事件合并为一个
//!   [`ChangeBatch`]，窗口内重复路径去重，路径集有界（超界置 truncated），
//!   经 `std::sync::mpsc` 交给消费者（#15 RepoSession / #20 消费）。
//! - **路径级增量失效**：[`CacheInvalidator`] 登记每个缓存键依赖的路径与
//!   refs/index 依赖，`ChangeBatch` 到达后只返回受影响的键。
//! - **生命周期**：[`RepoWatcher`] drop / [`RepoWatcher::stop`] 时停止
//!   notify listener 并 join 后台线程（幂等），不泄漏线程。
//!
//! # 用法
//! ```no_run
//! use std::sync::mpsc::Receiver;
//! use std::time::Duration;
//! use watcher::{CacheDeps, CacheInvalidator, ChangeBatch, watch_repo};
//!
//! # fn main() -> watcher::WatchResult<()> {
//! let (watcher, rx): (_, Receiver<ChangeBatch>) = watch_repo("some/repo")?;
//!
//! // status 缓存逐路径登记：index 变了全失效，worktree 只失效对应路径。
//! let mut invalidator: CacheInvalidator<&'static str> = CacheInvalidator::new();
//! invalidator.register("status:src/main.rs", CacheDeps {
//!     paths: vec!["src/main.rs".into()],
//!     index: true,
//!     refs: false,
//! });
//!
//! for batch in rx {
//!     if batch.refs_changed() {
//!         // 刷新 HEAD/分支/历史……
//!     }
//!     if batch.index_changed() {
//!         // status 全量重算或走 CacheInvalidator……
//!     }
//!     for path in batch.worktree_paths().iter() {
//!         // 只重算 path 相关的 status/diff 行……
//!         let _ = path;
//!     }
//!     if batch.is_truncated() {
//!         // 路径集超界：本次按全量刷新处理。
//!     }
//! }
//! watcher.stop(); // 显式停止；不调用则 drop 时自动停止（幂等）。
//! # std::thread::sleep(Duration::from_millis(1));
//! # Ok(())
//! # }
//! ```
//!
//! # 边界（issue #13 范围）
//! - 只做「监听 + 分类 + 防抖 + 失效判定」，不读 git 数据（status/diff
//!   计算属于 git-engine / viewmodels）；
//! - 单仓库一实例；多仓库多实例（#20 多仓库调度另行编排）；
//! - 单消费者 channel；多消费者需求由上层自行分发。

pub mod batch;
pub mod classify;
pub mod config;
pub(crate) mod debounce;
pub mod error;
pub mod watch;

pub use batch::{BoundedPathSet, CacheDeps, CacheInvalidator, ChangeBatch};
pub use classify::{ChangeClass, ClassifiedEvent, PathClassifier};
pub use config::{
    WatchConfig, DEFAULT_DEBOUNCE, DEFAULT_MAX_PATHS, DEFAULT_PRUNE_DIRS, MAX_DEBOUNCE,
    MIN_DEBOUNCE,
};
pub use error::{WatchError, WatchResult};
pub use watch::{RepoWatcher, watch_repo};
