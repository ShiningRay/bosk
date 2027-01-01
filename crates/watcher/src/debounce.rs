//! 防抖合并缓冲：固定窗口（首事件触发、到期整批交付），窗口内事件按类
//! 合并、路径去重。纯逻辑、无 IO——单测可免真实文件系统确定性验证。

use std::time::{Duration, Instant};

use crate::batch::ChangeBatch;
use crate::classify::ClassifiedEvent;

/// 固定窗口缓冲。
#[derive(Debug)]
pub(crate) struct DebounceBuffer {
    window: Duration,
    max_paths: usize,
    batch: ChangeBatch,
    deadline: Option<Instant>,
}

impl DebounceBuffer {
    pub(crate) fn new(window: Duration, max_paths: usize) -> Self {
        Self {
            window,
            max_paths,
            batch: ChangeBatch::new(max_paths),
            deadline: None,
        }
    }

    /// 合并一批分类事件；首个事件启动窗口（deadline = now + window）。
    /// 后续事件只入批，不延长窗口——保证相邻批次交付间隔 >= 窗口宽度。
    pub(crate) fn ingest(&mut self, events: &[ClassifiedEvent], now: Instant) {
        if self.deadline.is_none() && !events.is_empty() {
            self.deadline = Some(now + self.window);
        }
        for event in events {
            self.batch.ingest(event, now);
        }
    }

    /// 当前窗口截止时刻（无挂起批次时为 None）。
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// 窗口是否已到（含纯噪音窗口：到期即关闭，flush 返回 None）。
    pub(crate) fn should_flush(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|d| now >= d)
    }

    /// 交付并重置。空批返回 None（窗口照常关闭）。
    pub(crate) fn flush(&mut self, now: Instant) -> Option<ChangeBatch> {
        let mut batch = std::mem::replace(&mut self.batch, ChangeBatch::new(self.max_paths));
        batch.mark_flushed(now);
        self.deadline = None;
        if batch.is_empty() { None } else { Some(batch) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::classify::ChangeClass;

    fn wt(path: &str) -> ClassifiedEvent {
        ClassifiedEvent {
            class: ChangeClass::Worktree,
            rel_path: Some(path.to_string()),
        }
    }

    fn refs() -> ClassifiedEvent {
        ClassifiedEvent {
            class: ChangeClass::Refs,
            rel_path: None,
        }
    }

    #[test]
    fn multiple_events_merge_into_one_batch() {
        let mut buf = DebounceBuffer::new(Duration::from_millis(500), 64);
        let t0 = Instant::now();
        buf.ingest(&[wt("a.rs"), wt("b.rs"), wt("c.rs")], t0);
        buf.ingest(&[wt("a.rs"), wt("d.rs")], t0 + Duration::from_millis(100));
        buf.ingest(&[refs()], t0 + Duration::from_millis(200));

        assert!(!buf.should_flush(t0 + Duration::from_millis(499)));
        assert!(buf.should_flush(t0 + Duration::from_millis(500)));
        let batch = buf
            .flush(t0 + Duration::from_millis(500))
            .expect("one batch");
        let paths: Vec<&str> = batch.worktree_paths().iter().collect();
        assert_eq!(
            paths,
            ["a.rs", "b.rs", "c.rs", "d.rs"],
            "dedup + insertion order"
        );
        assert!(batch.refs_changed());
        assert_eq!(batch.raw_event_count(), 6);
        let spanned = batch.flushed_at().unwrap() - batch.first_event_at().unwrap();
        assert_eq!(spanned, Duration::from_millis(500));
    }

    #[test]
    fn window_does_not_extend_with_late_events() {
        let mut buf = DebounceBuffer::new(Duration::from_millis(500), 64);
        let t0 = Instant::now();
        buf.ingest(&[wt("a")], t0);
        // 窗口内持续来事件也不推迟交付（间隔 >= 窗口的来源）。
        buf.ingest(&[wt("b")], t0 + Duration::from_millis(490));
        assert!(buf.should_flush(t0 + Duration::from_millis(500)));
        let batch = buf.flush(t0 + Duration::from_millis(500)).unwrap();
        assert_eq!(batch.worktree_paths().len(), 2);
    }

    #[test]
    fn flush_resets_and_next_window_starts_clean() {
        let mut buf = DebounceBuffer::new(Duration::from_millis(500), 64);
        let t0 = Instant::now();
        buf.ingest(&[wt("a")], t0);
        assert!(buf.flush(t0 + Duration::from_millis(500)).is_some());
        assert!(buf.deadline().is_none());
        assert!(
            buf.flush(t0 + Duration::from_millis(600)).is_none(),
            "no pending batch"
        );
        // 新窗口从新事件重新起算。
        buf.ingest(&[wt("z")], t0 + Duration::from_millis(700));
        assert_eq!(buf.deadline(), Some(t0 + Duration::from_millis(1200)));
    }

    #[test]
    fn noise_only_window_flushes_nothing() {
        let mut buf = DebounceBuffer::new(Duration::from_millis(500), 64);
        let t0 = Instant::now();
        buf.ingest(
            &[ClassifiedEvent {
                class: ChangeClass::Noise,
                rel_path: None,
            }],
            t0,
        );
        assert!(buf.should_flush(t0 + Duration::from_millis(500)));
        assert!(buf.flush(t0 + Duration::from_millis(500)).is_none());
        // 纯噪音窗口到期即关闭：不清窗会让 worker 以零超时 busy-spin。
        assert!(buf.deadline().is_none());
    }
}
