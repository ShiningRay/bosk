//! batch-engine：Bosk 批量操作引擎（docs/plan.md §10.4 需求④ issue #51 +
//! §10.5 需求⑤ Quick Sync issue #52）。
//!
//! 纯逻辑 / CLI 调度层（无 UI），复用本仓既有 crate（零新增第三方依赖）：
//! - **Operation 精确命令计划**：`Fetch` / `Pull { strategy }` /
//!   `Push { force_with_lease }` / `Sync`（Quick Sync，issue #52）/ `Status` / `Stash`；
//!   [`Operation::plan`] 返回 dry-run 同构的 argv 序列；
//! - **Quick Sync 守护状态机**：[`sync_repo`] / [`continue_sync`] /
//!   [`abort_sync`]——命名 stash（`autobak:<时间戳>`）→ `pull --rebase` →
//!   仅本地领先才 push（被拒 fetch → rebase 重试 ≤2 次，绝不 force）→
//!   `stash pop`；rebase 冲突时不 pop stash 并持久化冲突状态；
//! - **预检分类器**：真实 git 检测 `dirty` / `detached_head` /
//!   `in_progress`（rebase-merge、rebase-apply、MERGE_HEAD、CHERRY_PICK_HEAD、
//!   REVERT_HEAD 等）/ `no_upstream` / `submodule_dirty`，默认跳过并标注原因，
//!   支持逐仓库改选策略（如 dirty → Skip / AutoStash / Fail）；
//! - **调度**：每仓库互斥 + 按 gitdir 加锁（linked worktree 共享 commondir）
//!   + 全局并发上限（默认 6，可配）+ 可取消句柄（`task-scheduler`）+
//!     限频事件批流（33ms 窗口，≤30 次/秒）；
//! - **凭据**：每次运行一个每主机缓存 + single-flight 的
//!   [`HostCredentialBroker`]（包装 `git_engine::remote::CredentialProvider`），
//!   `GIT_TERMINAL_PROMPT=0` 与 `GIT_ASKPASS` 走 `git-engine` 已有机制；
//! - **结果**：逐仓库×操作 [`BatchOutcome`]，汇总、重试失败项与 CSV 导出；
//! - **批量三不**：不删除任何东西（无 prune/clean/stash drop）、不隐式
//!   force-push、绝不触碰选择集之外的仓库。
//!
//! # 快速示例
//! ```no_run
//! use batch_engine::{
//!     BatchEngine, BatchRequest, DirtyPolicy, Operation, PullStrategy,
//! };
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let engine = BatchEngine::builder().max_concurrency(4).build()?;
//! let request = BatchRequest::new(
//!     Operation::Pull { strategy: PullStrategy::Rebase },
//!     vec!["C:/work/repo-a", "C:/work/repo-b"],
//! )
//! .with_dirty_policy("C:/work/repo-a", DirtyPolicy::AutoStash);
//!
//! let dry_run = engine.dry_run(&request);
//! println!("{dry_run:?}");
//! let report = engine.run(&request);
//! println!("{}", report.to_csv());
//! let retried = engine.retry_failed(&report);
//! # let _ = retried;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod credentials;
mod engine;
mod events;
mod layout;
mod local;
mod locks;
mod operation;
mod outcome;
mod precheck;
mod push_sync;
mod push_sync_config;
mod request;
mod sync;

pub use credentials::{CredentialBrokerStats, HostCredentialBroker, host_from_prompt};
pub use engine::{
    BatchEngine, BatchEngineBuilder, BatchRunHandle, DEFAULT_COMMAND_TIMEOUT,
    DEFAULT_MAX_CONCURRENCY, DryRunReport,
};
pub use events::{BatchEvent, DEFAULT_EVENT_WINDOW, MAX_EVENT_CALLBACKS_PER_SECOND};
pub use layout::{RepoLayout, normalize_path_key, resolve_repo_layout};
pub use locks::{RepoLockGuard, RepoLocks};
pub use operation::{
    AUTOSTASH_MESSAGE, DEFAULT_REMOTE, GitCommand, Operation, PUSH_REFSPEC, PullStrategy,
    STASH_MESSAGE, SYNC_STASH_MESSAGE_PREFIX, SYNC_STASH_MESSAGE_TEMPLATE, plan,
};
pub use outcome::{BatchOutcome, BatchReport, BatchStatus, BatchSummary};
pub use precheck::{
    DirtyPolicy, InProgress, IssuePolicy, Precheck, PrecheckDecision, PrecheckError, PrecheckIssue,
    PrecheckRow, RepoPolicy, evaluate_precheck, precheck_repo,
};
pub use push_sync::{
    PUSH_SYNC_STATE_FILE, PushSyncClassification, PushSyncOptions, PushSyncOutcome, PushSyncState,
    continue_push_with_autosync, push_sync_state, push_sync_state_path, push_with_autosync,
};
pub use push_sync_config::{
    GlobalPushSync, LoadedPushSyncConfig, PUSH_SYNC_CONFIG_FILE_NAME, PUSH_SYNC_CONFIG_VERSION,
    PushSyncConfig, PushSyncConfigIssue, PushSyncStore, PushSyncStrategy, RepoPushSyncOverride,
    ResolvedPushSync, push_repo_key,
};
pub use request::{BatchRequest, BatchTask};
pub use sync::{
    DEFAULT_MAX_PUSH_RETRIES, SYNC_STATE_FILE, SyncClassification, SyncOptions, SyncOutcome,
    SyncStash, SyncState, abort_sync, continue_sync, sync_repo, sync_state, sync_state_path,
};
