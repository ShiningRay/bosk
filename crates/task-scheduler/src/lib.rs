//! task-scheduler — Bosk Phase 1 任务调度层（docs/plan.md §6.1，GitHub issue #14）。
//!
//! 为 Phase 1 各消费方（#15 RepoSession/ViewModel、#13 watcher、#18/#19/#20 视图整合）
//! 提供公共底座：「工作线程池 + 可取消任务句柄 + 限频通知合并器」。
//! 纯 std 实现、零第三方依赖（plan §6.1：优先 std 线程池 + channel；未引入 tokio/smol，
//! 因此无需任何运行时的 `=` 精确锁定）。
//!
//! # 模块
//! - [`cancel`]：可克隆、cheap 的协作式取消令牌 [`CancelToken`]。
//! - [`pool`]：工作线程池 [`Scheduler`]（优先级队列调度、panic 隔离、统计）；
//!   提交返回 [`TaskHandle`]：`cancel()` / **drop 即取消** / `detach()` 豁免。
//! - [`latest`]：[`LatestSlot`]「最新任务」模式——新任务开始自动取消旧任务，
//!   旧结果即使算完也不投递（切换 commit 即取消）。
//! - [`subprocess`]：带取消的子进程辅助（取消时终止整棵进程树）。
//! - [`throttle`]：UI 通知限频合并器——[`Throttle`] 是可注入时钟的确定性核心，
//!   [`Notifier`] 是自带定时线程的即用包装（默认 16ms 窗口 ≈ ≤60 次回调/秒）。
//!
//! # 示例
//! ```no_run
//! use task_scheduler::{LatestSlot, Notifier, Priority, Scheduler};
//!
//! // 1) 线程池：提交返回句柄，drop 句柄即取消
//! let pool = Scheduler::builder().workers(4).build().unwrap();
//! let handle = pool.spawn(Priority::Interactive, |token| {
//!     // 长任务在安全点观察取消信号（切换 commit / 视图关闭等场景）
//!     let mut steps = 0;
//!     while !token.is_cancelled() && steps < 10 {
//!         steps += 1;
//!     }
//!     steps
//! });
//! // handle.cancel();  // 显式取消
//! // drop(handle);    // 或：drop 即取消（detach() 可豁免）
//!
//! // 2) 「最新任务」：新任务开始自动取消上一个（切换 commit 即取消）
//! let slot = LatestSlot::new();
//! let latest = pool.spawn_latest(&slot, Priority::Normal, |token| {
//!     let _ = &token;
//!     "diff-of-new-commit".to_string()
//! });
//! let _ = latest.join(); // Completed(_) / Cancelled（过期 epoch 的结果不投递）
//!
//! // 3) 限频通知：后台事件合并后一次回调（默认 16ms 窗口，≤60 次/秒）
//! let notifier = Notifier::new(
//!     |acc: &mut u64, event| *acc += event, // 合并函数
//!     |batch| {
//!         // 回调在 notifier 线程；转发主线程后统一 cx.notify()
//!         let _ = (batch.value, batch.events);
//!     },
//! )
//! .unwrap();
//! notifier.notify(1);
//!
//! drop(pool); // 取消排队任务、等待在跑任务收尾、worker 全部退出
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod cancel;
pub mod latest;
pub mod pool;
pub mod subprocess;
pub mod throttle;

pub use cancel::{CancelToken, Cancelled};
pub use latest::{Epoch, EpochId, LatestHandle, LatestSlot};
pub use pool::{
    Outcome, PanicEvent, PoolStats, Priority, Scheduler, SchedulerBuilder, TaskHandle, TaskStatus,
};
pub use subprocess::{
    DEFAULT_POLL_INTERVAL, SubprocessOutcome, kill_tree, run_cancelable,
    run_cancelable_with_interval,
};
pub use throttle::{Batch, DEFAULT_WINDOW, Notifier, Throttle};
