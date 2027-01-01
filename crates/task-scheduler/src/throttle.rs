//! UI 通知限频合并器（docs/plan.md §6.1：后台批处理事件合并后统一回调，限频 ≤60 次/秒）。
//!
//! 两层设计：
//! - [`Throttle`]：纯逻辑核心。时间由调用方注入（`now_ms` 为调用方维护的单调毫秒钟），
//!   可做完全确定性的单元测试（窗口内只回调一次、合并计数精确），也可脱离线程手动驱动；
//! - [`Notifier`]：自带定时线程 + 真实时钟的即用包装；`notify()` 合并事件，
//!   线程按窗口到期一次性回调 sink。默认窗口 [`DEFAULT_WINDOW`]（16ms ≈ ≤60 次回调/秒；
//!   需严格 ≤60/s 可把窗口配为 17ms）。
//!
//! 回调发生在 notifier 线程；GPUI 场景由 sink 自行经 channel 转回主线程后统一 `cx.notify()`。

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 默认通知窗口：16ms（规格口径 ≈ ≤60 次回调/秒）。
pub const DEFAULT_WINDOW: Duration = Duration::from_millis(16);

type MergeFn<T> = Arc<dyn Fn(&mut T, T) + Send + Sync + 'static>;

/// 一次到期交付的合并批次。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch<T> {
    /// 合并后的事件值（由合并函数归并）。
    pub value: T,
    /// 本批合并的原始事件数量（≥ 1）。
    pub events: u64,
}

struct ThrottleState<T> {
    pending: Option<T>,
    pending_events: u64,
    next_fire_ms: u64,
}

impl<T> Default for ThrottleState<T> {
    fn default() -> Self {
        // next_fire_ms = 0：首个批次在首个 poll/notify 时立即触发（leading edge）。
        Self {
            pending: None,
            pending_events: 0,
            next_fire_ms: 0,
        }
    }
}

/// 限频合并核心（时间注入、可确定性测试）。
///
/// 时间由调用方在 `poll_due(now_ms)` 注入（`now_ms` 为调用方维护的单调毫秒时间戳）：
/// `push` 把事件合并进当前批次；`poll_due` 在窗口到期时一次性取走合并结果
/// （每窗口至多一批），可脱离线程手动驱动、完全确定性测试。
pub struct Throttle<T> {
    window_ms: u64,
    state: Mutex<ThrottleState<T>>,
    idle: Condvar,
    merge: MergeFn<T>,
}

impl<T> Throttle<T> {
    /// 默认窗口（16ms）。
    pub fn new(merge: impl Fn(&mut T, T) + Send + Sync + 'static) -> Self {
        Self::with_window(DEFAULT_WINDOW, merge)
    }

    /// 指定窗口。
    pub fn with_window(
        window: Duration,
        merge: impl Fn(&mut T, T) + Send + Sync + 'static,
    ) -> Self {
        Self {
            window_ms: u64::try_from(window.as_millis()).unwrap_or(u64::MAX),
            state: Mutex::new(ThrottleState::default()),
            idle: Condvar::new(),
            merge: Arc::new(merge),
        }
    }

    /// 推入事件（合并进当前批次）。
    pub fn push(&self, event: T) {
        let mut state = self
            .state
            .lock()
            .expect("task-scheduler: throttle mutex poisoned");
        match state.pending.take() {
            Some(mut pending) => {
                (self.merge.as_ref())(&mut pending, event);
                state.pending = Some(pending);
            }
            None => state.pending = Some(event),
        }
        state.pending_events += 1;
        drop(state);
        self.idle.notify_all();
    }

    /// 窗口到期则取走合并批次，否则 `None`（不等待）。
    pub fn poll_due(&self, now_ms: u64) -> Option<Batch<T>> {
        let mut state = self
            .state
            .lock()
            .expect("task-scheduler: throttle mutex poisoned");
        Self::poll_locked(&mut state, self.window_ms, now_ms)
    }

    /// 尚未交付的已合并事件数。
    pub fn pending_events(&self) -> u64 {
        self.state
            .lock()
            .map(|state| state.pending_events)
            .unwrap_or(0)
    }

    /// 配置窗口。
    pub fn window(&self) -> Duration {
        Duration::from_millis(self.window_ms)
    }

    /// 前置条件：调用方已持有 `state` 锁。到期（now ≥ next_fire 且有 pending）才取走。
    fn poll_locked(state: &mut ThrottleState<T>, window_ms: u64, now_ms: u64) -> Option<Batch<T>> {
        if state.pending.is_none() || now_ms < state.next_fire_ms {
            return None;
        }
        let value = state.pending.take()?;
        let events = std::mem::take(&mut state.pending_events);
        state.next_fire_ms = now_ms.saturating_add(window_ms);
        Some(Batch { value, events })
    }
}

/// 真实时钟（锚定 Notifier 创建时刻的单调毫秒）。
struct RealClock {
    anchor: Instant,
}

impl RealClock {
    fn new() -> Self {
        Self {
            anchor: Instant::now(),
        }
    }

    fn tick_ms(&self) -> u64 {
        u64::try_from(self.anchor.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// 即用型限频通知器：自带定时线程（真实时钟），`notify()` 合并、窗口到期一次回调。
///
/// drop 时关停线程并 join（不会悬挂超过一个窗口 + 一次回调）。
pub struct Notifier<T: Send + 'static> {
    core: Arc<Throttle<T>>,
    shutdown: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl<T: Send + 'static> Notifier<T> {
    /// 默认窗口（16ms）。
    pub fn new(
        merge: impl Fn(&mut T, T) + Send + Sync + 'static,
        sink: impl FnMut(Batch<T>) + Send + 'static,
    ) -> io::Result<Self> {
        Self::with_window(DEFAULT_WINDOW, merge, sink)
    }

    /// 指定窗口。
    pub fn with_window(
        window: Duration,
        merge: impl Fn(&mut T, T) + Send + Sync + 'static,
        sink: impl FnMut(Batch<T>) + Send + 'static,
    ) -> io::Result<Self> {
        let core = Arc::new(Throttle::with_window(window, merge));
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker = {
            let core = core.clone();
            let shutdown = shutdown.clone();
            thread::Builder::new()
                .name("task-scheduler-notifier".to_string())
                .spawn(move || notifier_worker(core, shutdown, sink))?
        };
        Ok(Self {
            core,
            shutdown,
            worker: Some(worker),
        })
    }

    /// 推入事件（合并；由定时线程按窗口回调 sink）。
    pub fn notify(&self, event: T) {
        self.core.push(event);
    }

    /// 尚未交付的已合并事件数。
    pub fn pending_events(&self) -> u64 {
        self.core.pending_events()
    }

    /// 配置窗口。
    pub fn window(&self) -> Duration {
        self.core.window()
    }
}

fn notifier_worker<T: Send + 'static>(
    core: Arc<Throttle<T>>,
    shutdown: Arc<AtomicBool>,
    mut sink: impl FnMut(Batch<T>) + Send + 'static,
) {
    let clock = RealClock::new();
    loop {
        let batch = {
            let mut state = core
                .state
                .lock()
                .expect("task-scheduler: throttle mutex poisoned");
            loop {
                if shutdown.load(Ordering::Acquire) {
                    return;
                }
                let now_ms = clock.tick_ms();
                if let Some(batch) = Throttle::poll_locked(&mut state, core.window_ms, now_ms) {
                    break batch;
                }
                if state.pending.is_some() {
                    // 有 pending：睡到窗口边界（也随时被新 push 提前唤醒）。
                    let wait = Duration::from_millis(state.next_fire_ms.saturating_sub(now_ms));
                    let (guard, _timed_out) = core
                        .idle
                        .wait_timeout(state, wait)
                        .expect("task-scheduler: throttle condvar poisoned");
                    state = guard;
                } else {
                    // 无 pending：挂起等待下一次 push。
                    state = core
                        .idle
                        .wait(state)
                        .expect("task-scheduler: throttle condvar poisoned");
                }
            }
        };
        // 锁外回调：sink 里做转发/转发失败都不影响合并器本身。
        sink(batch);
    }
}

impl<T: Send + 'static> Drop for Notifier<T> {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.core.idle.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum_throttle(window_ms: u64) -> Throttle<u64> {
        Throttle::with_window(Duration::from_millis(window_ms), |acc, event| *acc += event)
    }

    #[test]
    fn default_window_is_16ms() {
        let throttle = Throttle::new(|acc: &mut u64, event| *acc += event);
        assert_eq!(throttle.window(), Duration::from_millis(16));
    }

    #[test]
    fn fires_once_per_window_and_merges() {
        let throttle = sum_throttle(16);
        for event in 1..=5u64 {
            throttle.push(event);
        }
        let batch = throttle.poll_due(0).expect("第一批应在窗口起点立即触发");
        assert_eq!(batch.value, 15);
        assert_eq!(batch.events, 5);
        // 窗口内重复 poll 不再触发
        assert!(throttle.poll_due(1).is_none());
        assert!(throttle.poll_due(15).is_none());
        // 窗口内新事件合并；窗口边界一次性触发
        for event in [3u64, 4, 5] {
            throttle.push(event);
        }
        assert!(throttle.poll_due(15).is_none());
        let batch = throttle.poll_due(16).expect("窗口到期应触发一次");
        assert_eq!(batch.value, 12);
        assert_eq!(batch.events, 3);
        assert!(throttle.poll_due(16).is_none());
        // 下一个窗口
        throttle.push(6);
        let batch = throttle.poll_due(32).unwrap();
        assert_eq!((batch.value, batch.events), (6, 1));
    }

    #[test]
    fn merged_event_total_is_exact_across_windows() {
        let throttle = sum_throttle(16);
        let mut delivered_events = 0u64;
        let mut delivered_sum = 0u64;
        let mut now = 0u64;
        for event in 1..=1000u64 {
            throttle.push(event);
            if event % 100 == 0 {
                now += 16;
            }
            while let Some(batch) = throttle.poll_due(now) {
                delivered_events += batch.events;
                delivered_sum += batch.value;
            }
        }
        now += 16;
        while let Some(batch) = throttle.poll_due(now) {
            delivered_events += batch.events;
            delivered_sum += batch.value;
        }
        assert_eq!(delivered_events, 1000, "事件合并数量必须精确");
        assert_eq!(delivered_sum, 500_500, "合并值必须精确");
        assert_eq!(throttle.pending_events(), 0);
    }

    #[test]
    fn zero_window_fires_every_poll_with_pending() {
        let throttle = sum_throttle(0);
        throttle.push(1);
        assert!(throttle.poll_due(5).is_some());
        throttle.push(2);
        assert!(throttle.poll_due(5).is_some());
    }
}
