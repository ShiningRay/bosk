//! 批量任务事件与限频批流（`Throttle`，默认 33ms 窗口，≤30 次回调/秒）。
//!
//! 事件由协调线程推进 `Throttle<Vec<BatchEvent>>`；独立泵线程按窗口取出
//! 合并批次并调用用户回调（一次回调 = 一批事件），因此 UI 通知回调次数
//! 被限制在每秒 ≤30 次。另加滚动 1 秒预算守卫，严格保证任意 1 秒窗口内
//! 回调不超过 30 次（33ms 窗口名义上约 30.3 次/秒）。

use std::collections::VecDeque;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use task_scheduler::Throttle;

use crate::operation::{GitCommand, Operation};
use crate::outcome::{BatchOutcome, BatchSummary};
use crate::precheck::PrecheckRow;

/// 默认事件窗口（33ms，名义上限 ≈30 次/秒）。
pub const DEFAULT_EVENT_WINDOW: Duration = Duration::from_millis(33);
/// 任意滚动 1 秒内允许的最大回调次数。
pub const MAX_EVENT_CALLBACKS_PER_SECOND: usize = 30;

/// 批量任务事件（内部仍逐事件产生，经限频器合并成批后交给回调）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchEvent {
    /// 批量运行开始。
    RunStarted {
        /// 任务总数。
        total: usize,
    },
    /// 单个任务完成预检（含决策与 dry-run 命令；跳过/失败/占位随后会有
    /// `Finished`，可运行任务会在真正启动时收到 `Started`）。
    Prechecked {
        /// 预检行（即 dry-run 报告的对应行）。
        row: PrecheckRow,
    },
    /// 单个任务开始在 worker 执行。
    Started {
        /// 仓库路径。
        repo: PathBuf,
        /// 操作。
        operation: Operation,
        /// 将执行的精确命令序列。
        commands: Vec<GitCommand>,
    },
    /// 单个任务结束（成功/失败/跳过/取消）。
    Finished {
        /// 结果。
        outcome: BatchOutcome,
    },
    /// 批量运行结束（所有结果已产生）。
    RunFinished {
        /// 汇总。
        summary: BatchSummary,
    },
}

#[derive(Default)]
struct PumpSignal {
    stopped: AtomicBool,
    mutex: Mutex<()>,
    changed: Condvar,
}

/// 限频事件泵（内部使用）：`emit` 推事件，泵线程按窗口批回调。
pub(crate) struct EventPump {
    throttle: Arc<Throttle<Vec<BatchEvent>>>,
    signal: Arc<PumpSignal>,
    worker: Option<JoinHandle<()>>,
}

impl EventPump {
    pub(crate) fn new<F>(window: Duration, on_batch: F) -> io::Result<Self>
    where
        F: FnMut(Vec<BatchEvent>) + Send + 'static,
    {
        let window = if window.is_zero() {
            Duration::from_millis(1)
        } else {
            window
        };
        let throttle = Arc::new(Throttle::with_window(
            window,
            |acc: &mut Vec<BatchEvent>, event: Vec<BatchEvent>| acc.extend(event),
        ));
        let signal = Arc::new(PumpSignal::default());
        let throttle_thread = throttle.clone();
        let signal_thread = signal.clone();
        let worker = thread::Builder::new()
            .name("batch-engine-events".into())
            .spawn(move || pump_loop(throttle_thread, signal_thread, on_batch))?;
        Ok(Self {
            throttle,
            signal,
            worker: Some(worker),
        })
    }

    pub(crate) fn emit(&self, event: BatchEvent) {
        self.throttle.push(vec![event]);
        self.signal.changed.notify_all();
    }

    /// 停止接收新事件并刷出所有已排队事件（遵守限频），join 泵线程。
    pub(crate) fn finish(&mut self) {
        self.signal.stopped.store(true, Ordering::Release);
        self.signal.changed.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for EventPump {
    fn drop(&mut self) {
        self.finish();
    }
}

fn pump_loop<F>(throttle: Arc<Throttle<Vec<BatchEvent>>>, signal: Arc<PumpSignal>, mut on_batch: F)
where
    F: FnMut(Vec<BatchEvent>) + Send + 'static,
{
    let anchor = Instant::now();
    let mut deliveries: VecDeque<Instant> = VecDeque::new();
    loop {
        let stopped = signal.stopped.load(Ordering::Acquire);
        let now_instant = Instant::now();
        while deliveries
            .front()
            .is_some_and(|at| now_instant.duration_since(*at) >= Duration::from_secs(1))
        {
            deliveries.pop_front();
        }
        let budget_ok = deliveries.len() < MAX_EVENT_CALLBACKS_PER_SECOND;
        let pending = throttle.pending_events() > 0;

        if stopped {
            if !pending {
                break;
            }
            if !budget_ok {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            // 关闭时强制取走全部待发事件（一个合并批次），但仍受每秒预算约束。
            if let Some(batch) = throttle.poll_due(u64::MAX)
                && !batch.value.is_empty()
            {
                deliver(&mut on_batch, batch.value);
                deliveries.push_back(Instant::now());
            }
            continue;
        }

        if pending && budget_ok {
            let now_ms = u64::try_from(anchor.elapsed().as_millis()).unwrap_or(u64::MAX);
            if let Some(batch) = throttle.poll_due(now_ms) {
                if !batch.value.is_empty() {
                    deliver(&mut on_batch, batch.value);
                    deliveries.push_back(Instant::now());
                }
                continue;
            }
        }

        let wait = if pending {
            Duration::from_millis(1)
        } else {
            Duration::from_millis(5)
        };
        let guard = signal
            .mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = signal
            .changed
            .wait_timeout(guard, wait)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

fn deliver<F>(on_batch: &mut F, events: Vec<BatchEvent>)
where
    F: FnMut(Vec<BatchEvent>) + Send + 'static,
{
    // 用户回调 panic 不拖垮事件泵（事件已交付给回调，不重放）。
    let _ = catch_unwind(AssertUnwindSafe(|| on_batch(events)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn default_window_is_33ms_and_event_callback_rate_is_capped() {
        assert_eq!(DEFAULT_EVENT_WINDOW, Duration::from_millis(33));
        let stamps: Arc<Mutex<Vec<Instant>>> = Arc::new(Mutex::new(Vec::new()));
        let seen: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
        let stamps_sink = stamps.clone();
        let seen_sink = seen.clone();
        let mut pump = EventPump::new(Duration::from_millis(1), move |events| {
            stamps_sink.lock().unwrap().push(Instant::now());
            *seen_sink.lock().unwrap() += events.len();
        })
        .unwrap();
        // 45 个事件以 2ms 间隔送入，1ms 窗口下会形成足够多批次触发 30/s 预算。
        for i in 0..45usize {
            pump.emit(BatchEvent::RunStarted { total: i });
            thread::sleep(Duration::from_millis(2));
        }
        pump.finish();
        let stamps = stamps.lock().unwrap();
        assert!(*seen.lock().unwrap() == 45, "all events must be delivered");
        assert!(
            stamps.len() <= 31,
            "expected throttle/cap to coalesce callbacks: {}",
            stamps.len()
        );
        for (index, stamp) in stamps.iter().enumerate() {
            let in_window = stamps[..=index]
                .iter()
                .filter(|other| stamp.duration_since(**other) < Duration::from_secs(1))
                .count();
            assert!(
                in_window <= MAX_EVENT_CALLBACKS_PER_SECOND,
                "more than 30 callbacks in a rolling second: {in_window}"
            );
        }
    }
}
