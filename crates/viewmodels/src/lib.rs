//! viewmodels — Bosk Phase 1 的 ViewModel / Session 层（docs/plan.md §6.1
//! 「ViewModel / Session Layer」、§6.3 核心视图与性能设计；GitHub issue #15）。
//!
//! 每个打开的仓库一个 [`RepoSession`] 实体：只保存「当前可视窗口需要的切片 +
//! 元数据索引」，不持有全量历史对象；接收后台批处理事件，合并后统一限频
//! 通知（默认 ≤ 60 次/秒）。本 crate **不依赖 gpui**：纯数据 + 回调层，
//! GPUI Entity 包装由上层 crate 完成（回调转发主线程后统一 `cx.notify()`）。
//!
//! # 模块
//! - [`commit_list`]：[`CommitListModel`](commit_list::CommitListModel) /
//!   [`CommitListSnapshot`](commit_list::CommitListSnapshot)——窗口化提交列表
//!   （只保留已加载窗口，容量有界），不可变快照 + revision 变更计数器 +
//!   loading/complete/error 状态；后台 chunk 事件批量应用（append/merge）。
//! - [`diff`]：[`DiffModel`](diff::DiffModel)——选中 commit/file 的 diff 状态机
//!   （Idle / Loading / Ready / Error），经 [`task_scheduler::LatestSlot`] epoch
//!   令牌实现「切换 commit 即取消旧任务，旧结果即使算完也不投递」。
//! - [`session`]：[`RepoSession`](session::RepoSession)——持有仓库路径 +
//!   `Arc<dyn GitEngine>` + [`task_scheduler::Scheduler`]；commit list / diff 的
//!   当前快照与订阅（回调或 channel）；后台批处理事件经
//!   [`task_scheduler::Notifier`]（限频 ≤60 次/秒）合并后统一 notify（每次
//!   携带最新 revision）；drop 会话取消其任务。
//!
//! # 示例
//! ```no_run
//! use std::sync::Arc;
//!
//! use git_engine::{open, CommitQuery, GitEngine};
//! use viewmodels::{ChangeNotice, DiffTarget, RepoSession};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let engine: Arc<dyn GitEngine> = Arc::new(open("some/repo")?);
//! let session = RepoSession::<()>::with_engine(engine);
//!
//! // 订阅限频通知（≤60 次/秒；GPUI 侧经 channel 转回主线程后统一 cx.notify()）
//! let _subscription = session.subscribe(|notice: &ChangeNotice| {
//!     let _ = (notice.revision, notice.events);
//! });
//!
//! // 后台流式灌入提交（GitEngine::stream_commits 的 chunk 事件 → 模型 → 限频 notify）
//! session.start_commit_stream(CommitQuery::default())?;
//! let snapshot = session.commit_snapshot();
//! let _ = (snapshot.revision(), snapshot.total_seen(), snapshot.is_complete());
//!
//! // diff 状态机：切换目标即取消旧任务（LatestSlot epoch 令牌）
//! if let Some(row) = snapshot.row(0) {
//!     let handle = session.request_diff(DiffTarget::Commit(row.oid), |_token| ());
//!     let _ = handle;
//! }
//! let _ = session.diff_snapshot();
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod commit_list;
pub mod diff;
pub mod session;

#[cfg(test)]
pub(crate) mod testutil;

pub use commit_list::{
    CommitListModel, CommitListSnapshot, CommitListStatus, DEFAULT_COMMIT_WINDOW,
};
pub use diff::{DiffModel, DiffSnapshot, DiffState, DiffTarget};
pub use session::{
    ChangeCallback, ChangeNotice, DEFAULT_NOTIFY_WINDOW, DiffRequestHandle, DiffRequestOutcome,
    RepoSession, RepoSessionConfig, Subscription, merge_revision,
};
