//! Diff 状态机模型（docs/plan.md §6.3.2「选中 commit 后立即取消上一个未完成的
//! diff 任务（generation/epoch 令牌，防止快速点击提交时旧结果覆盖新结果）」；
//! GitHub issue #15）。
//!
//! 取消语义由 [`task_scheduler::LatestSlot`] 承担：
//! - [`DiffModel::request`] 经 `LatestSlot::begin` 取消并遗忘当前 epoch，
//!   返回的 [`Epoch`] 携带新任务的取消令牌（加载闭包在安全点观察）；
//! - [`DiffModel::complete`] / [`DiffModel::fail`] 只在 epoch 仍是当前时投递
//!   （`LatestSlot::is_current`）——旧结果即使算完也不落进模型。

use std::fmt;
use std::sync::{Arc, Mutex};

use git_engine::Oid;
use task_scheduler::{Epoch, EpochId, LatestSlot};

/// diff 目标（选中 commit 或 commit 内单个文件）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffTarget {
    /// 整个提交（全部变更）。
    Commit(Oid),
    /// 提交内的单个文件。
    File {
        /// 提交 oid。
        commit: Oid,
        /// 仓库内路径（正斜杠分隔）。
        path: String,
    },
}

impl fmt::Display for DiffTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Commit(oid) => write!(f, "commit {oid}"),
            Self::File { commit, path } => write!(f, "{commit}:{path}"),
        }
    }
}

/// 就绪后的不可变 diff 快照（payload 由上层定义：patch、文件列表等任意
/// `Send + Sync` 数据；`Arc` 共享，clone 便宜且不要求 `D: Clone`）。
#[derive(Debug)]
pub struct DiffSnapshot<D = ()> {
    target: DiffTarget,
    epoch: EpochId,
    revision: u64,
    payload: Arc<D>,
}

impl<D> Clone for DiffSnapshot<D> {
    fn clone(&self) -> Self {
        Self {
            target: self.target.clone(),
            epoch: self.epoch,
            revision: self.revision,
            payload: Arc::clone(&self.payload),
        }
    }
}

impl<D> DiffSnapshot<D> {
    /// 该结果对应的 diff 目标。
    pub fn target(&self) -> &DiffTarget {
        &self.target
    }

    /// 产生该结果的 epoch（可与 [`DiffModel::current_epoch`] 对照判断新旧）。
    pub fn epoch(&self) -> EpochId {
        self.epoch
    }

    /// 产生该结果时的模型 revision（变更计数器，单调递增）。
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// diff 数据。
    pub fn payload(&self) -> &Arc<D> {
        &self.payload
    }
}

/// Diff 模型的可观察状态（快照）。
///
/// 状态机：`Idle → Loading → Ready | Error`；新的 request（或 cancel）会让
/// 旧 epoch 失效——Loading 中途被切换不产生 Ready。
#[derive(Debug)]
pub enum DiffState<D = ()> {
    /// 无请求。
    Idle,
    /// 加载中（携带目标与请求时的 revision）。
    Loading {
        /// 正在加载的目标。
        target: DiffTarget,
        /// 请求时刻的 revision。
        revision: u64,
    },
    /// 就绪（不可变快照）。
    Ready(DiffSnapshot<D>),
    /// 加载失败。
    Error {
        /// 失败的目标。
        target: DiffTarget,
        /// 请求时刻的 revision。
        revision: u64,
        /// 错误消息。
        message: Arc<str>,
    },
}

impl<D> Clone for DiffState<D> {
    fn clone(&self) -> Self {
        match self {
            Self::Idle => Self::Idle,
            Self::Loading { target, revision } => Self::Loading {
                target: target.clone(),
                revision: *revision,
            },
            Self::Ready(snapshot) => Self::Ready(snapshot.clone()),
            Self::Error {
                target,
                revision,
                message,
            } => Self::Error {
                target: target.clone(),
                revision: *revision,
                message: Arc::clone(message),
            },
        }
    }
}

#[derive(Debug)]
struct DiffInner<D> {
    state: DiffState<D>,
    revision: u64,
    /// 当前 epoch 的目标（`request` 设置、投递/取消时清除；供投递时回填 target）。
    pending: Option<(EpochId, DiffTarget)>,
}

/// Diff 状态机模型（cheap 可克隆不必需——本体即 `&self` 线程安全）。
///
/// 泛型 `D` 是 diff 载荷类型（默认 `()`；#18/#19 视图可换为
/// diff-core 的 patch 类型等）。
pub struct DiffModel<D = ()> {
    slot: LatestSlot,
    state: Mutex<DiffInner<D>>,
}

impl<D> fmt::Debug for DiffModel<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.lock();
        f.debug_struct("DiffModel")
            .field("epoch", &self.slot.current_epoch())
            .field("revision", &inner.revision)
            .finish()
    }
}

impl<D: Send + Sync + 'static> Default for DiffModel<D> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D> DiffModel<D> {
    /// 新模型（Idle）。
    pub fn new() -> Self {
        Self {
            slot: LatestSlot::new(),
            state: Mutex::new(DiffInner {
                state: DiffState::Idle,
                revision: 0,
                pending: None,
            }),
        }
    }

    /// 模型内部使用的最新任务槽位（供 [`task_scheduler::Scheduler::spawn_latest`]
    /// 等高级用法复用同一 epoch 序列）。
    pub fn slot(&self) -> &LatestSlot {
        &self.slot
    }

    /// 当前 epoch 编号。
    pub fn current_epoch(&self) -> EpochId {
        self.slot.current_epoch()
    }

    /// 当前 revision（变更计数器，单调递增）。
    pub fn revision(&self) -> u64 {
        self.lock().revision
    }

    /// 开始一次新的 diff 请求：经 [`LatestSlot::begin`] 取消并遗忘当前 epoch
    /// （旧任务的取消令牌随即触发），状态 → Loading。
    /// 返回 [`Epoch`]：`token` 供加载闭包做协作式取消，`id` 供
    /// [`Self::complete`] / [`Self::fail`] 投递。
    pub fn request(&self, target: DiffTarget) -> Epoch {
        let epoch = self.slot.begin();
        let mut inner = self.lock();
        inner.revision += 1;
        inner.pending = Some((epoch.id, target.clone()));
        inner.state = DiffState::Loading {
            target,
            revision: inner.revision,
        };
        epoch
    }

    /// 投递结果：仅当 `epoch` 仍是当前 epoch 时接受（旧结果即使算完也不投递）
    /// → Ready。返回是否投递。
    pub fn complete(&self, epoch: EpochId, payload: D) -> bool {
        if !self.slot.is_current(epoch) {
            return false;
        }
        let mut inner = self.lock();
        let Some((pending_epoch, target)) = inner.pending.take() else {
            return false;
        };
        if pending_epoch != epoch {
            // 极端竞态（正常不存在）：回填 pending，保持不变。
            inner.pending = Some((pending_epoch, target));
            return false;
        }
        inner.revision += 1;
        inner.state = DiffState::Ready(DiffSnapshot {
            target,
            epoch,
            revision: inner.revision,
            payload: Arc::new(payload),
        });
        true
    }

    /// 投递失败：仅当 `epoch` 仍是当前 epoch 时接受 → Error。返回是否投递。
    pub fn fail(&self, epoch: EpochId, message: impl Into<Arc<str>>) -> bool {
        if !self.slot.is_current(epoch) {
            return false;
        }
        let message = message.into();
        let mut inner = self.lock();
        let Some((pending_epoch, target)) = inner.pending.take() else {
            return false;
        };
        if pending_epoch != epoch {
            inner.pending = Some((pending_epoch, target));
            return false;
        }
        inner.revision += 1;
        inner.state = DiffState::Error {
            target,
            revision: inner.revision,
            message,
        };
        true
    }

    /// 取消当前请求并回到 Idle（使当前 epoch 失效，运行中的加载任务收到取消
    /// 令牌；其结果不再投递）。无进行中的请求时为 no-op（返回 false）。
    pub fn cancel(&self) -> bool {
        let mut inner = self.lock();
        if matches!(inner.state, DiffState::Idle) {
            return false;
        }
        self.slot.begin(); // 取消并遗忘当前 epoch
        inner.pending = None;
        inner.revision += 1;
        inner.state = DiffState::Idle;
        true
    }

    /// 当前状态快照（Ready 分支只克隆 `Arc`，便宜）。
    pub fn snapshot(&self) -> DiffState<D> {
        self.lock().state.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DiffInner<D>> {
        self.state
            .lock()
            .expect("viewmodels: diff model mutex poisoned")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::oid_hex;

    fn commit_target(i: usize) -> DiffTarget {
        DiffTarget::Commit(oid_hex(i))
    }

    #[test]
    fn idle_to_loading_to_ready() {
        let model: DiffModel<String> = DiffModel::new();
        assert!(matches!(model.snapshot(), DiffState::Idle));
        assert_eq!(model.revision(), 0);

        let epoch = model.request(commit_target(1));
        match model.snapshot() {
            DiffState::Loading { target, revision } => {
                assert_eq!(target, commit_target(1));
                assert_eq!(revision, 1);
            }
            other => panic!("expected loading, got {other:?}"),
        }

        assert!(model.complete(epoch.id, "patch".to_string()));
        match model.snapshot() {
            DiffState::Ready(snap) => {
                assert_eq!(*snap.target(), commit_target(1));
                assert_eq!(snap.epoch(), epoch.id);
                assert_eq!(snap.revision(), 2);
                assert_eq!(snap.payload().as_str(), "patch");
            }
            other => panic!("expected ready, got {other:?}"),
        }
    }

    #[test]
    fn stale_completion_is_rejected() {
        let model: DiffModel<String> = DiffModel::new();
        let epoch1 = model.request(commit_target(1));
        let epoch2 = model.request(commit_target(2));
        assert!(epoch2.id > epoch1.id, "epoch 单调递增");
        // 旧 epoch 的结果即使算完也不投递。
        assert!(!model.complete(epoch1.id, "old".to_string()));
        assert!(matches!(model.snapshot(), DiffState::Loading { .. }));
        assert!(model.complete(epoch2.id, "new".to_string()));
        match model.snapshot() {
            DiffState::Ready(snap) => assert_eq!(snap.payload().as_str(), "new"),
            other => panic!("expected ready, got {other:?}"),
        }
    }

    #[test]
    fn fail_marks_error_and_stale_fail_is_rejected() {
        let model: DiffModel<String> = DiffModel::new();
        let epoch1 = model.request(commit_target(1));
        let epoch2 = model.request(commit_target(2));
        assert!(!model.fail(epoch1.id, "old boom"));
        assert!(model.fail(epoch2.id, "boom"));
        match model.snapshot() {
            DiffState::Error {
                target, message, ..
            } => {
                assert_eq!(target, commit_target(2));
                assert_eq!(&*message, "boom");
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn cancel_returns_to_idle_and_rejects_pending_results() {
        let model: DiffModel<String> = DiffModel::new();
        let epoch = model.request(commit_target(1));
        assert!(model.cancel());
        assert!(!model.cancel(), "Idle 时 cancel 为 no-op");
        assert!(matches!(model.snapshot(), DiffState::Idle));
        // 取消后旧结果不再投递。
        assert!(!model.complete(epoch.id, "late".to_string()));
    }

    #[test]
    fn epochs_are_monotonic_across_requests() {
        let model: DiffModel = DiffModel::new();
        let e1 = model.request(commit_target(1));
        let e2 = model.request(commit_target(2));
        let e3 = model.request(commit_target(3));
        assert!(e2.id > e1.id);
        assert!(e3.id > e2.id);
        assert_eq!(model.current_epoch(), e3.id);
        assert!(model.slot().is_current(e3.id));
        assert!(!model.slot().is_current(e1.id));
    }

    #[test]
    fn file_target_display() {
        let file = DiffTarget::File {
            commit: oid_hex(7),
            path: "src/lib.rs".to_string(),
        };
        assert_eq!(
            file.to_string(),
            format!("{}:src/lib.rs", oid_hex(7))
        );
        assert_eq!(DiffTarget::Commit(oid_hex(7)).to_string(), format!("commit {}", oid_hex(7)));
    }
}
