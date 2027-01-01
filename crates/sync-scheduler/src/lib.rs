//! sync-scheduler：Bosk 的定时 fetch / 定时更新调度器（docs/plan.md §10.12，
//! 需求⑩ issue #61；§10.11 A 定时更新，需求⑨ issue #60）。
//!
//! 在 #61 的定时 fetch 基础设施上叠加了 #60 的定时更新动作：
//! `FetchOnly`（默认，只 fetch 不改工作区）与 `QuickSync`（到点复用
//! batch-engine 的 Quick Sync 守护状态机）。
//!
//! # 职责
//! - **配置**（[`config`]）：全局启用开关、间隔（5/15/30/60 分钟预设 +
//!   自定义秒数）、`auto_prune`、可选 remote 列表、动作（`FetchOnly` /
//!   `QuickSync`），以及仓库级覆盖；
//!   持久化到 `<state-dir>/fetch-schedule.json`（默认平台应用数据目录下的
//!   `bosk/`），带版本字段，缺失 / 损坏 / 版本不匹配回退默认。
//! - **调度核**（[`core`]）：可注入时钟的确定性状态机。多仓库按 stagger
//!   窗错峰；机器休眠 / 时钟跳跃后不风暴、合并为一次近期错峰执行；每
//!   gitdir（含 linked worktree 共享的 commondir）串行锁 + 全局并发上限；
//!   失败退避 30s → 2min → 5min（封顶，成功后重置）；无 remote 的仓库
//!   标注 `Skipped(NoRemote)`；离线时 `Skipped(Offline)` 并退避。
//! - **动作**（[`driver`]）：通过 [`git_engine::remote::GitRemote::fetch`]
//!   执行 `git fetch --all --prune`（或按配置仅 fetch 指定 remote）；
//!   只更新远端引用与远程跟踪分支，**不改工作区、不修改本地分支**。
//!   错误文案经 `redact_url_credentials` 脱敏，绝不回显凭据。
//! - **运行时**（[`runtime`]）：后台计时线程 + [`task_scheduler::Scheduler`]
//!   工作线程池；同步阻塞的 git fetch 全在后台线程执行；drop / [`runtime::SyncScheduler::stop`]
//!   触发 [`CancelToken`] 取消并 join 计时线程与工作线程。
//! - **状态**（[`status`]）：每仓库 [`FetchStatus`]（`last_attempt_at` /
//!   `last_success_at` / `outcome` / `next_due`）内存快照 API，供后续 UI
//!   状态行与 #60 定时更新消费；扩展 [`UpdateStatus`]（`Updated(n)` /
//!   `UpToDate` / `Synced` / `Rebased` / `Conflict` / `Skipped(reason)` /
//!   `Failed(reason)`）；可选写入 `<state-dir>/fetch-status.json` 与
//!   `<state-dir>/update-status.json`。
//!
//! # 用法
//! ```no_run
//! use std::path::PathBuf;
//! use std::sync::Arc;
//! use sync_scheduler::{ScheduleStore, SchedulerOptions, SyncScheduler};
//!
//! # fn main() -> std::io::Result<()> {
//! let store = ScheduleStore::new("path/to/state-dir");
//! let loaded = store.load();
//! let scheduler = SyncScheduler::builder()
//!     .config(loaded.config)
//!     .repos(vec![PathBuf::from("path/to/repo")])
//!     .options(SchedulerOptions::default())
//!     .store(store)
//!     .build()?;
//! // 任意线程（UI 线程）读状态快照：
//! let statuses = scheduler.statuses();
//! # let _ = statuses;
//! scheduler.stop(); // 或 drop 自动停止
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod clock;
pub mod config;
pub mod core;
pub mod driver;
pub mod runtime;
pub mod status;

pub use clock::{Clock, ManualClock, SystemClock, TimestampMs};
pub use config::{
    CONFIG_VERSION, ConfigLoadIssue, FetchScheduleConfig, GlobalSchedule, Interval,
    LEGACY_CONFIG_VERSIONS, LoadedConfig, PRESET_INTERVALS_MINUTES, RepoOverride, ResolvedPolicy,
    SCHEDULE_FILE_NAME, STATUS_FILE_NAME, ScheduleAction, ScheduleStore, default_state_dir,
};
pub use core::{
    BACKOFF_MS, DEFAULT_JUMP_THRESHOLD, DEFAULT_MAX_CONCURRENCY, DEFAULT_POLL_INTERVAL,
    DEFAULT_STAGGER_WINDOW, DispatchTask, RepoLayout, ScheduleCore, SchedulerOptions, TickResult,
    backoff_ms_for_failures, resolve_repo_layout,
};
pub use driver::{
    AlwaysOnline, BatchQuickSyncDriver, Connectivity, FetchDriver, FetchRequest, GitFetchDriver,
    QuickSyncDriver, failure_from_remote_error,
};
pub use runtime::{StatusCallback, SyncScheduler, SyncSchedulerBuilder};
pub use status::{
    FailureKind, FailureReason, FetchOutcome, FetchStatus, PersistedStatusFile,
    PersistedUpdateStatusFile, SkipReason, UPDATE_STATUS_FILE_NAME, UPDATE_STATUS_VERSION,
    UpdateOutcome, UpdateStatus,
};
pub use task_scheduler::CancelToken;
