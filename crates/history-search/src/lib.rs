//! history-search：Bosk 历史搜索核心（`docs/plan.md` §7 Phase 4、issue #44
//! 核心部分）。
//!
//! 在仓库历史上按作者、路径、提交消息文本/正则、内容 `-S` pickaxe 或
//! `-G` diff 正则搜索；一律通过系统 `git` CLI 的 `git log` 子进程执行，
//! 参数以 argv 数组传递（绝不拼 shell 字符串）。
//!
//! # 能力
//! - **查询模型**：[`SearchQuery`] 组合 `author` / `paths` / `message` /
//!   `pickaxe`（[`Pickaxe::S`] / [`Pickaxe::G`]）/ `regex` / `all_refs` /
//!   `limit`（默认 [`DEFAULT_LIMIT`] = 500）。至少一个过滤条件；空查询、
//!   `limit = 0`、空模式、含 NUL 在 spawn 前以
//!   [`SearchErrorKind::InvalidQuery`] 拒绝。
//! - **执行**：[`search_repo`] / [`search_repo_with`] 启动 `git -C <repo> log`
//!   （`--format` + `-z` + `--date-order` + `--max-count=<limit+1>` + 条件），
//!   后台读取线程按 NUL 切分记录，调用线程逐条回调 [`SearchHit`]；不会一次
//!   载入全量输出。
//! - **取消**：传入 [`CancelToken`]（`task-scheduler`）；任意线程触发取消后，
//!   终止整棵 git 进程树（Unix 进程组 / Windows `taskkill /T /F`），回收子
//!   进程与读取线程并返回 [`SearchOutcome::Cancelled`]。取消前已回调的命中
//!   数保留在 [`SearchSummary`] 中。
//! - **截断**：git 侧多取一条（`--max-count=limit+1`）；实际命中超过
//!   `limit` 时只回调前 `limit` 条并把 [`SearchSummary::truncated`] 置真。
//! - **错误分类**：[`SearchErrorKind`] 区分 `InvalidQuery`、`NotARepository`、
//!   `InvalidRegex`（git 报非法正则）、`GitNotFound`、`SpawnFailed`、
//!   `ProcessFailed`、`MalformedOutput` 与 `Io`；空仓库/空结果是正常完成。
//! - **精确 argv**：[`search_argv`] 公开与执行完全一致的参数序列，便于日志、
//!   dry-run 与测试断言。
//!
//! # 后台执行示例
//! ```no_run
//! use std::sync::mpsc;
//! use history_search::{CancelToken, SearchQuery, search_repo};
//! use task_scheduler::{Priority, Scheduler};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let scheduler = Scheduler::builder().workers(1).build()?;
//! let query = SearchQuery::new()
//!     .message("fix")
//!     .path("src/lib.rs")
//!     .limit(200);
//! let (tx, rx) = mpsc::channel();
//! let handle = scheduler.spawn(Priority::Interactive, move |token: CancelToken| {
//!     search_repo("some/repo", &query, &token, |hit| {
//!         let _ = tx.send(hit);
//!     })
//! });
//! // 切换查询时：handle.cancel();（token 取消 → git 进程树被终止）
//! // 工作线程里：while let Ok(hit) = rx.try_recv() { /* 批量 append + notify */ }
//! # let _ = handle;
//! # Ok(())
//! # }
//! ```
//!
//! # 边界
//! 本 crate 只提供后台搜索核心 API，不包含 UI 搜索面板/结果虚拟列表；
//! 不修改既有 crate、根 `Cargo.toml`、`docs/` 或 `LICENSE`。

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;
mod query;
mod search;

pub use error::{SearchError, SearchErrorKind};
pub use query::{DEFAULT_LIMIT, Pickaxe, RECORD_FORMAT, SearchQuery, search_argv};
pub use search::{
    CollectedSearch, DEFAULT_POLL_INTERVAL, SearchHit, SearchOptions, SearchOutcome, SearchSummary,
    search_repo, search_repo_collect, search_repo_collect_with, search_repo_with,
};
pub use task_scheduler::CancelToken;
