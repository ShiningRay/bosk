//! 「最新任务」槽位（issue #14 / plan §6.3：切换 commit 即取消旧任务）。
//!
//! [`LatestSlot`] 是 epoch 令牌的薄封装：`begin()` 取消并遗忘当前任务、返回新 epoch；
//! [`Scheduler::spawn_latest`](crate::Scheduler::spawn_latest) 把 epoch 与任务句柄绑定，
//! 保证旧 epoch 的结果即使已算完也不会经 join 投递出去。
//! 也可脱离线程池单独使用（`begin()` + `is_current()`），用于结果落地前的最后校验。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::cancel::CancelToken;
use crate::pool::{Outcome, TaskCanceller, TaskHandle, TaskStatus};
use std::sync::mpsc::RecvTimeoutError;

/// epoch 序号（单调递增）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EpochId(u64);

impl EpochId {
    /// 数值（观测/日志用）。
    pub fn value(self) -> u64 {
        self.0
    }
}

/// [`LatestSlot::begin`] 的票据：新 epoch 的取消令牌。
#[derive(Clone, Debug)]
pub struct Epoch {
    /// 新 epoch 编号。
    pub id: EpochId,
    /// 新任务的取消令牌（前一个 epoch 的令牌在 begin 时已被取消）。
    pub token: CancelToken,
}

#[derive(Default)]
pub(crate) struct SlotState {
    epoch: u64,
    current: Option<CurrentTask>,
}

/// 当前 epoch 的取消凭据：令牌（begin 即有）+ 可选的已注册任务取消器。
struct CurrentTask {
    id: EpochId,
    token: CancelToken,
    canceller: Option<TaskCanceller>,
}

/// 最新任务槽位：新任务开始时自动取消上一个任务（cheap、可克隆）。
#[derive(Clone, Default)]
pub struct LatestSlot {
    inner: Arc<Mutex<SlotState>>,
}

impl LatestSlot {
    /// 新槽位（epoch 从 0 起）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 开始新一轮：取消并遗忘当前任务，返回新 epoch 票据。
    pub fn begin(&self) -> Epoch {
        let mut state = self
            .inner
            .lock()
            .expect("task-scheduler: latest slot mutex poisoned");
        if let Some(previous) = state.current.take() {
            // 取消令牌覆盖「尚未注册句柄」的窗口；取消器再把任务单元格一并置为取消。
            previous.token.cancel();
            if let Some(canceller) = previous.canceller {
                canceller.cancel();
            }
        }
        state.epoch += 1;
        let token = CancelToken::new();
        state.current = Some(CurrentTask {
            id: EpochId(state.epoch),
            token: token.clone(),
            canceller: None,
        });
        Epoch {
            id: EpochId(state.epoch),
            token,
        }
    }

    /// 当前 epoch 是否仍是 `id`（旧结果是否仍可接受）。
    pub fn is_current(&self, id: EpochId) -> bool {
        self.inner
            .lock()
            .map(|state| state.epoch == id.0)
            .unwrap_or(false)
    }

    /// 当前 epoch 编号。
    pub fn current_epoch(&self) -> EpochId {
        self.inner
            .lock()
            .map(|state| EpochId(state.epoch))
            .unwrap_or(EpochId(0))
    }

    /// 仅当 `id` 仍是当前 epoch 时注册取消器（与 `begin` 串行化）。
    pub(crate) fn register(&self, id: EpochId, canceller: TaskCanceller) -> bool {
        let mut state = self
            .inner
            .lock()
            .expect("task-scheduler: latest slot mutex poisoned");
        match state.current.as_mut() {
            Some(current) if current.id == id => {
                current.canceller = Some(canceller);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn clone_inner(&self) -> Arc<Mutex<SlotState>> {
        self.inner.clone()
    }
}

/// [`Scheduler::spawn_latest`](crate::Scheduler::spawn_latest) 的句柄：
/// join 时会过滤「已过期 epoch」的结果（映射为 [`Outcome::Cancelled`]）。
pub struct LatestHandle<T> {
    inner: Arc<Mutex<SlotState>>,
    epoch: EpochId,
    handle: TaskHandle<T>,
}

impl<T> LatestHandle<T> {
    pub(crate) fn new(inner: Arc<Mutex<SlotState>>, epoch: EpochId, handle: TaskHandle<T>) -> Self {
        Self {
            inner,
            epoch,
            handle,
        }
    }

    /// epoch 编号。
    pub fn epoch(&self) -> EpochId {
        self.epoch
    }

    /// 底层任务句柄（取消/状态/令牌等）。
    pub fn task(&self) -> &TaskHandle<T> {
        &self.handle
    }

    /// join，并保证旧 epoch 的完成结果不被投递（报 [`Outcome::Cancelled`]）。
    pub fn join(&self) -> Outcome<T> {
        match self.handle.join() {
            Outcome::Completed(_) if !self.is_current() => Outcome::Cancelled,
            outcome => outcome,
        }
    }

    /// 带超时的 [`LatestHandle::join`]（同样过滤旧 epoch 结果）。
    pub fn join_timeout(&self, timeout: Duration) -> Result<Outcome<T>, RecvTimeoutError> {
        self.handle
            .join_timeout(timeout)
            .map(|outcome| match outcome {
                Outcome::Completed(_) if !self.is_current() => Outcome::Cancelled,
                other => other,
            })
    }

    /// 取消该任务。
    pub fn cancel(&self) {
        self.handle.cancel();
    }

    /// 任务状态。
    pub fn status(&self) -> TaskStatus {
        self.handle.status()
    }

    fn is_current(&self) -> bool {
        self.inner
            .lock()
            .map(|state| state.epoch == self.epoch.0)
            .unwrap_or(false)
    }
}
