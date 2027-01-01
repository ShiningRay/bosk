//! 窗口化提交列表模型（docs/plan.md §6.1「只保存当前可视窗口需要的切片」、
//! §6.3.1 窗口化泳道布局的喂数端；GitHub issue #15）。
//!
//! - **窗口有界**：只保留已加载窗口（容量可配、默认
//!   [`DEFAULT_COMMIT_WINDOW`]），超过容量从最旧一端淘汰；不持有全量历史对象。
//! - **不可变快照**：[`CommitListSnapshot`] 行数据在 `Arc<[CommitRow]>` 内，
//!   `clone()` 便宜；`snapshot()` 在锁内一次定格拷贝——读取方拿到的快照
//!   之后永不改变，并发更新下不撕裂。
//! - **变更计数器**：模型内容/状态每次可见变化 revision 单调 +1。
//! - **批处理合并**：[`CommitListModel::apply_batch`] 支持连续追加、
//!   重叠修复（重复投递幂等）、乱序缓冲（空洞补齐后冲刷）。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use git_engine::CommitRow;

/// 默认窗口容量（10 万行；plan §6.3.1「10 万提交列表常驻内存控制在几十 MB」）。
pub const DEFAULT_COMMIT_WINDOW: usize = 100_000;

/// 提交列表状态（快照内携带；loading → complete / error）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitListStatus {
    /// 流式读取进行中（或尚未开始）。
    Loading,
    /// 全部读取完成。
    Complete,
    /// 读取失败，携带错误消息。
    Error(Arc<str>),
}

impl CommitListStatus {
    /// 是否 Complete。
    pub fn is_complete(&self) -> bool {
        matches!(self, Self::Complete)
    }

    /// 是否 Loading。
    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }

    /// 是否 Error。
    pub fn is_error(&self) -> bool {
        matches!(self, Self::Error(_))
    }
}

/// 提交列表不可变快照（issue #15：不可变快照 + 变更计数器）。
///
/// `clone()` 只是 Arc 引用计数 +1；快照一经取出即定格——模型后续更新
/// 不影响已取出的快照，读取方在并发更新下不会读到撕裂数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitListSnapshot {
    rows: Arc<[CommitRow]>,
    window_start: usize,
    total_seen: usize,
    revision: u64,
    status: CommitListStatus,
}

impl CommitListSnapshot {
    /// 窗口内的行（顺序 == 已加载窗口的行序，绝对索引从 [`Self::window_start`] 起）。
    pub fn rows(&self) -> &[CommitRow] {
        &self.rows
    }

    /// 按绝对索引取行（0 == 历史最新一条；已被窗口淘汰或尚未加载的索引返回 `None`）。
    pub fn row(&self, index: usize) -> Option<&CommitRow> {
        self.rows.get(index.checked_sub(self.window_start)?)
    }

    /// 窗口首行的绝对索引。
    pub fn window_start(&self) -> usize {
        self.window_start
    }

    /// 已连续摄入的总行数（可能远大于窗口内行数；淘汰不影响该计数）。
    pub fn total_seen(&self) -> usize {
        self.total_seen
    }

    /// 窗口内行数（≤ 容量）。
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// 窗口是否为空。
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// 产生本快照时的模型 revision（变更计数器，单调递增）。
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// 快照状态。
    pub fn status(&self) -> &CommitListStatus {
        &self.status
    }

    /// 读取是否完成。
    pub fn is_complete(&self) -> bool {
        self.status.is_complete()
    }

    /// 是否读取中。
    pub fn is_loading(&self) -> bool {
        self.status.is_loading()
    }

    /// 是否失败。
    pub fn is_error(&self) -> bool {
        self.status.is_error()
    }
}

/// 模型内部状态（锁保护；所有变更在单一临界区内完成，保证快照一致性）。
#[derive(Debug)]
struct ModelState {
    rows: Vec<CommitRow>,
    /// `rows[0]` 的绝对索引（窗口淘汰后前移）。
    window_start: usize,
    /// 已连续摄入的总行数。
    total_seen: usize,
    revision: u64,
    status: CommitListStatus,
    /// 乱序批次缓冲（key == 批次起始绝对索引；空洞补齐后按序冲刷）。
    /// 单生产者有序流（stream_commits）不会用到；容量受窗口容量约束。
    out_of_order: BTreeMap<usize, Vec<CommitRow>>,
}

impl ModelState {
    /// 当前连续末端（下一批的期望 start_index）。
    fn next_index(&self) -> usize {
        self.window_start + self.rows.len()
    }
}

/// 窗口化提交列表模型（issue #15：CommitListModel）。
///
/// cheap 可克隆（`Arc` 共享状态），全部方法 `&self`：流泵线程与 UI 侧
/// 可各持一份克隆并发调用（内部互斥）。
#[derive(Debug)]
pub struct CommitListModel {
    capacity: usize,
    state: Arc<Mutex<ModelState>>,
}

impl Clone for CommitListModel {
    fn clone(&self) -> Self {
        Self {
            capacity: self.capacity,
            state: Arc::clone(&self.state),
        }
    }
}

impl Default for CommitListModel {
    fn default() -> Self {
        Self::new()
    }
}

impl CommitListModel {
    /// 默认容量（[`DEFAULT_COMMIT_WINDOW`]）。
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_COMMIT_WINDOW)
    }

    /// 指定窗口容量（必须 > 0；超过容量的最旧行被淘汰）。
    pub fn with_capacity(capacity: usize) -> Self {
        assert!(capacity > 0, "commit window capacity must be > 0");
        Self {
            capacity,
            state: Arc::new(Mutex::new(ModelState {
                rows: Vec::new(),
                window_start: 0,
                total_seen: 0,
                revision: 0,
                status: CommitListStatus::Loading,
                out_of_order: BTreeMap::new(),
            })),
        }
    }

    /// 窗口容量。
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 当前 revision（变更计数器，单调递增）。
    pub fn revision(&self) -> u64 {
        self.lock().revision
    }

    /// 定格当前窗口为不可变快照（锁内一次拷贝；之后模型更新不影响该快照）。
    pub fn snapshot(&self) -> CommitListSnapshot {
        let state = self.lock();
        CommitListSnapshot {
            rows: Arc::from(state.rows.as_slice()),
            window_start: state.window_start,
            total_seen: state.total_seen,
            revision: state.revision,
            status: state.status.clone(),
        }
    }

    /// 按绝对索引取行（克隆；已被窗口淘汰或尚未加载的索引返回 `None`）。
    pub fn row(&self, index: usize) -> Option<CommitRow> {
        let state = self.lock();
        state
            .rows
            .get(index.checked_sub(state.window_start)?)
            .cloned()
    }

    /// 应用一批提交（append/merge 后台事件，issue #15）。
    ///
    /// - `start_index == 当前连续末端` → 连续追加，随后冲刷乱序缓冲；
    /// - 与已加载窗口重叠 → 重叠区按位替换（重复投递幂等）；
    /// - `start_index` 落后于窗口首行且整批已被淘汰 → 忽略；
    /// - `start_index` 超前（有空洞）→ 缓冲，待空洞补齐后冲刷（缓冲总量
    ///   受窗口容量约束，超出丢最旧一批；单生产者有序流不会触发）。
    ///
    /// 返回「可见内容是否变化」（调用方可据此决定是否 push revision 事件；
    /// 纯缓冲不改变可见内容，返回 false）。
    pub fn apply_batch(&self, start_index: usize, rows: Vec<CommitRow>) -> bool {
        let mut state = self.lock();
        apply_locked(&mut state, self.capacity, start_index, rows)
    }

    /// 标记读取完成（幂等；状态从非 Complete 变为 Complete 时返回 true）。
    pub fn mark_complete(&self) -> bool {
        let mut state = self.lock();
        if state.status.is_complete() {
            return false;
        }
        state.status = CommitListStatus::Complete;
        state.revision += 1;
        true
    }

    /// 标记读取失败（相同错误消息重复标记不重复计数；状态变化返回 true）。
    pub fn mark_error(&self, message: impl Into<Arc<str>>) -> bool {
        let message = message.into();
        let mut state = self.lock();
        if let CommitListStatus::Error(existing) = &state.status
            && **existing == *message
        {
            return false;
        }
        state.status = CommitListStatus::Error(message);
        state.revision += 1;
        true
    }

    /// 清空窗口、乱序缓冲与计数，状态回到 Loading（开始新一轮流式读取前调用）。
    pub fn reset(&self) {
        let mut state = self.lock();
        state.rows.clear();
        state.window_start = 0;
        state.total_seen = 0;
        state.out_of_order.clear();
        state.status = CommitListStatus::Loading;
        state.revision += 1;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ModelState> {
        self.state
            .lock()
            .expect("viewmodels: commit list mutex poisoned")
    }
}

/// 前置条件：调用方已持有状态锁（见 [`CommitListModel::apply_batch`] 文档）。
fn apply_locked(
    state: &mut ModelState,
    capacity: usize,
    start_index: usize,
    rows: Vec<CommitRow>,
) -> bool {
    if rows.is_empty() {
        return false;
    }
    let end_index = start_index + rows.len();
    let next = state.next_index();
    let mut changed = false;

    // 1) 重叠修复：批次落在已加载窗口 [window_start, next) 内的部分按位替换。
    let repair_lo = start_index.max(state.window_start);
    let repair_hi = end_index.min(next);
    if repair_lo < repair_hi {
        let offset = repair_lo - state.window_start;
        for (i, row) in rows[(repair_lo - start_index)..(repair_hi - start_index)]
            .iter()
            .enumerate()
        {
            if &state.rows[offset + i] != row {
                state.rows[offset + i] = row.clone();
                changed = true;
            }
        }
    }

    if end_index > next {
        if start_index <= next {
            // 2) 连续追加（含重叠批次伸出窗口末端的新尾部）。
            let tail_start = next - start_index;
            state.rows.extend_from_slice(&rows[tail_start..]);
            // 3) 冲刷乱序缓冲中现已连续的批次。
            loop {
                let next = state.window_start + state.rows.len();
                match state.out_of_order.first_entry() {
                    Some(entry) if *entry.key() == next => {
                        let (_, buffered) = entry.remove_entry();
                        state.rows.extend(buffered);
                    }
                    _ => break,
                }
            }
            changed = true;
        } else {
            // 4) 未来批次（有空洞）：缓冲；缓冲总量受窗口容量约束。
            let buffered_total: usize = state.out_of_order.values().map(Vec::len).sum();
            if buffered_total + rows.len() > capacity
                && let Some(oldest) = state.out_of_order.keys().next().copied()
            {
                state.out_of_order.remove(&oldest);
            }
            state.out_of_order.insert(start_index, rows);
            // 缓冲对快照不可见 → 不计 revision、不算可见变化。
            return false;
        }
    }

    // 5) 计数与窗口裁剪（淘汰最旧行；内存不随历史无限增长）。
    state.total_seen = state.total_seen.max(state.next_index());
    if state.rows.len() > capacity {
        let excess = state.rows.len() - capacity;
        state.rows.drain(..excess);
        state.window_start += excess;
        changed = true;
    }
    if changed {
        state.revision += 1;
    }
    changed
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use super::*;
    use crate::testutil::row_of;

    fn rows(range: std::ops::Range<usize>) -> Vec<CommitRow> {
        range.map(row_of).collect()
    }

    #[test]
    fn apply_batches_build_contiguous_window() {
        let model = CommitListModel::with_capacity(64);
        assert_eq!(model.revision(), 0);
        assert!(model.apply_batch(0, rows(0..10)));
        assert!(model.apply_batch(10, rows(10..25)));
        let snap = model.snapshot();
        assert_eq!(snap.len(), 25);
        assert_eq!(snap.total_seen(), 25);
        assert_eq!(snap.window_start(), 0);
        assert_eq!(snap.revision(), 2);
        assert_eq!(snap.row(0).map(|r| r.subject.as_str()), Some("row 0"));
        assert_eq!(snap.row(24).map(|r| r.subject.as_str()), Some("row 24"));
        assert!(snap.row(25).is_none());
        assert!(snap.is_loading());
        assert!(!snap.is_complete());
    }

    #[test]
    fn out_of_order_batches_fill_gap_then_flush() {
        let model = CommitListModel::with_capacity(64);
        // 先到未来批次（空洞 0..5），对快照不可见、不计可见变化。
        assert!(!model.apply_batch(5, rows(5..8)));
        assert!(model.snapshot().is_empty());
        assert_eq!(model.snapshot().total_seen(), 0);
        // 补齐空洞后一次性冲刷。
        assert!(model.apply_batch(0, rows(0..5)));
        let snap = model.snapshot();
        assert_eq!(snap.len(), 8);
        assert_eq!(snap.total_seen(), 8);
        assert_eq!(snap.window_start(), 0);
        assert_eq!(snap.row(7).map(|r| r.subject.as_str()), Some("row 7"));
    }

    #[test]
    fn overlap_redelivery_replaces_rows_in_place() {
        let model = CommitListModel::with_capacity(64);
        model.apply_batch(0, rows(0..10));
        // 重叠投递（0..12，其中 0..10 与窗口重叠）：重叠区替换、尾部追加。
        assert!(model.apply_batch(0, rows(0..12)));
        let snap = model.snapshot();
        assert_eq!(snap.len(), 12);
        assert_eq!(snap.total_seen(), 12);
        // 完全落在窗口内的重复投递：内容相同 → 无可见变化（幂等，不计 revision）。
        let before = model.snapshot();
        assert!(!model.apply_batch(0, rows(0..10)));
        let after = model.snapshot();
        assert_eq!(before.rows(), after.rows());
        assert_eq!(after.revision(), before.revision());
        // 整批已被窗口淘汰 → 忽略。
        let trimmed = CommitListModel::with_capacity(4);
        trimmed.apply_batch(0, rows(0..10));
        assert!(!trimmed.apply_batch(0, rows(0..2)));
        assert_eq!(trimmed.snapshot().window_start(), 6);
    }

    #[test]
    fn window_capacity_trims_oldest_rows() {
        let model = CommitListModel::with_capacity(5);
        assert!(model.apply_batch(0, rows(0..12)));
        let snap = model.snapshot();
        assert_eq!(snap.len(), 5);
        assert_eq!(snap.window_start(), 7);
        assert_eq!(snap.total_seen(), 12);
        assert!(snap.row(6).is_none(), "已淘汰的绝对索引取不到");
        assert!(snap.row(7).is_some());
        assert_eq!(snap.row(11).map(|r| r.subject.as_str()), Some("row 11"));
    }

    #[test]
    fn reset_clears_window_and_bumps_revision() {
        let model = CommitListModel::with_capacity(16);
        model.apply_batch(0, rows(0..10));
        model.mark_complete();
        let before = model.snapshot();
        assert!(before.is_complete());
        model.reset();
        let after = model.snapshot();
        assert!(after.is_empty());
        assert_eq!(after.total_seen(), 0);
        assert_eq!(after.window_start(), 0);
        assert!(after.is_loading());
        assert!(after.revision() > before.revision());
    }

    #[test]
    fn mark_complete_and_mark_error_transitions() {
        let model = CommitListModel::with_capacity(16);
        model.apply_batch(0, rows(0..3));
        assert!(model.mark_complete());
        assert!(!model.mark_complete(), "幂等");
        assert!(model.snapshot().is_complete());
        assert!(model.mark_error("boom"));
        assert!(!model.mark_error("boom"), "相同错误消息不重复计数");
        assert!(model.mark_error("different"));
        let snap = model.snapshot();
        match snap.status() {
            CommitListStatus::Error(message) => assert_eq!(&**message, "different"),
            other => panic!("expected error status, got {other:?}"),
        }
    }

    #[test]
    fn snapshot_is_consistent_under_concurrent_updates() {
        let model = Arc::new(CommitListModel::with_capacity(512));
        const BATCHES: usize = 100;
        const BATCH_ROWS: usize = 100;

        let writer_model = Arc::clone(&model);
        let writer = thread::spawn(move || {
            for batch in 0..BATCHES {
                let start = batch * BATCH_ROWS;
                writer_model.apply_batch(start, rows(start..start + BATCH_ROWS));
            }
            writer_model.mark_complete();
        });

        let reader_model = Arc::clone(&model);
        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop);
        let reader = thread::spawn(move || {
            let mut last_revision = 0u64;
            let mut checks = 0u64;
            while !reader_stop.load(Ordering::Relaxed) {
                let snap = reader_model.snapshot();
                // revision 单调不减。
                assert!(snap.revision() >= last_revision, "revision 必须单调递增");
                last_revision = snap.revision();
                // 窗口有界。
                assert!(snap.len() <= 512);
                // 每个快照都是确定性序列的连续片段——并发更新下不撕裂。
                for (i, row) in snap.rows().iter().enumerate() {
                    assert_eq!(*row, row_of(snap.window_start() + i));
                }
                checks += 1;
            }
            checks
        });

        writer.join().expect("writer thread");
        stop.store(true, Ordering::Relaxed);
        let checks = reader.join().expect("reader thread");
        assert!(checks > 10, "读取方应完成足够多次快照校验（{checks} 次）");

        let snap = model.snapshot();
        assert!(snap.is_complete());
        assert_eq!(snap.total_seen(), BATCHES * BATCH_ROWS);
        assert_eq!(snap.len(), 512);
        assert_eq!(snap.window_start(), BATCHES * BATCH_ROWS - 512);
        assert_eq!(snap.revision(), (BATCHES + 1) as u64);
    }
}
