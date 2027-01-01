//! 根目录 watcher 的可注入防抖器：外部 watcher（notify / crates/watcher 等）
//! 把路径事件喂给 [`RescanDebouncer`]，到期后调用
//! [`WorkspaceScanner::rescan`](crate::WorkspaceScanner::rescan) 做增量重扫。
//! 默认防抖窗口 2s（docs/plan.md §10.2）。
//!
//! 该类型是纯状态机（`now: Instant` 由调用方注入），不自带线程/监听器，
//! 便于外部 watcher 决定唤醒方式与测试确定性。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::config::DEFAULT_RESCAN_DEBOUNCE;

#[derive(Debug, Clone)]
pub struct RescanDebouncer {
    window: Duration,
    deadline: Option<Instant>,
    paths: BTreeSet<PathBuf>,
    pending_events: u64,
}

impl Default for RescanDebouncer {
    fn default() -> Self {
        Self::new(DEFAULT_RESCAN_DEBOUNCE)
    }
}

impl RescanDebouncer {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            deadline: None,
            paths: BTreeSet::new(),
            pending_events: 0,
        }
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    pub fn is_pending(&self) -> bool {
        self.deadline.is_some()
    }

    pub fn pending_path_count(&self) -> usize {
        self.paths.len()
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// 记录一次文件系统变更事件；尾沿防抖：每次事件把截止时间推后到
    /// `now + window`。
    pub fn record_event(&mut self, path: impl Into<PathBuf>, now: Instant) {
        self.paths.insert(path.into());
        self.pending_events = self.pending_events.saturating_add(1);
        self.deadline = Some(now + self.window);
    }

    /// 若已到截止时间则取走合并后的路径集并重置；否则返回 `None`。
    pub fn poll_due(&mut self, now: Instant) -> Option<Vec<PathBuf>> {
        let deadline = self.deadline?;
        if now < deadline {
            return None;
        }
        self.deadline = None;
        self.pending_events = 0;
        let paths = std::mem::take(&mut self.paths);
        Some(paths.into_iter().collect())
    }

    /// 已合并但尚未交付的事件总数（自上次交付后累计）。
    pub fn pending_event_count(&self) -> u64 {
        self.pending_events
    }
}
