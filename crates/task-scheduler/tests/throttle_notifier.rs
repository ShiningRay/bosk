//! 限频合并器集成测试：Notifier（真实时钟线程）的合并计数精确性与 ≤1 次/窗口的回调上界。
//!
//! 窗口语义与合并计数的**精确**断言在 `src/throttle.rs` 的单元测试中完成
//! （可注入时钟、完全确定性）；本文件验证带线程的真实路径。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use task_scheduler::{Batch, DEFAULT_WINDOW, Notifier};

#[derive(Default)]
struct SinkStats {
    callbacks: u64,
    events: u64,
    value_sum: u64,
}

/// 轮询等待条件成立（等待已确定会发生的事；断言本身不依赖 sleep 时序）。
fn wait_until(limit: Duration, mut check: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if check() {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn default_window_constant_is_16ms() {
    assert_eq!(DEFAULT_WINDOW, Duration::from_millis(16));
}

#[test]
fn notifier_merges_burst_and_counts_events_exactly() {
    let stats = Arc::new(Mutex::new(SinkStats::default()));
    let notifier = Notifier::with_window(
        Duration::from_millis(20),
        |acc: &mut u64, event| *acc += event,
        {
            let stats = stats.clone();
            move |batch: Batch<u64>| {
                let mut sink = stats.lock().unwrap();
                sink.callbacks += 1;
                sink.events += batch.events;
                sink.value_sum += batch.value;
            }
        },
    )
    .unwrap();
    assert_eq!(notifier.window(), Duration::from_millis(20));

    // 一轮爆发：200 个事件在毫秒级内推完。
    let push_started = Instant::now();
    for event in 1..=200u64 {
        notifier.notify(event);
    }
    let push_elapsed = push_started.elapsed();

    let delivered = wait_until(Duration::from_secs(5), || {
        stats.lock().unwrap().events == 200
    });
    assert!(delivered, "全部 200 个事件必须被交付（合并计数精确）");

    let sink = stats.lock().unwrap();
    assert_eq!(sink.value_sum, 20_100, "合并值必须精确");
    assert!(sink.callbacks >= 1);
    // 限频上界（确定性不等式）：每窗口至多一次回调。
    // 推送仅耗时毫秒级，却只有少量回调 —— 合并生效。
    let push_ms = u64::try_from(push_elapsed.as_millis()).unwrap_or(u64::MAX);
    assert!(
        sink.callbacks <= push_ms / 20 + 2,
        "回调数 {} 必须满足 ≤ 推送时长 {}ms / 窗口 20ms + 2",
        sink.callbacks,
        push_ms
    );
    assert!(
        sink.callbacks < 200,
        "200 个事件的爆发不应产生 200 次回调（限频合并失效）"
    );
}

#[test]
fn notifier_rate_stays_within_window_bound_under_load() {
    let callbacks = Arc::new(AtomicU64::new(0));
    let events = Arc::new(AtomicU64::new(0));

    // 默认窗口路径（16ms）。
    let notifier = Notifier::new(
        |acc: &mut u64, event| *acc += event,
        {
            let callbacks = callbacks.clone();
            let events = events.clone();
            move |batch: Batch<u64>| {
                callbacks.fetch_add(1, Ordering::Relaxed);
                events.fetch_add(batch.events, Ordering::Relaxed);
            }
        },
    )
    .unwrap();

    // 持续 300ms 全速推事件。
    let started = Instant::now();
    let mut pushed = 0u64;
    while started.elapsed() < Duration::from_millis(300) {
        notifier.notify(1);
        pushed += 1;
    }

    let delivered = wait_until(Duration::from_secs(5), || {
        events.load(Ordering::Relaxed) == pushed
    });
    assert!(delivered, "持续流下事件交付数必须精确等于推送数");

    let callback_count = callbacks.load(Ordering::Relaxed);
    assert!(callback_count >= 1);
    // 16ms 窗口的理论上界：300ms / 16ms ≈ 19 次 + 起始/收尾裕量。
    assert!(
        callback_count <= 25,
        "300ms 内回调 {callback_count} 次超出 16ms 窗口的限频上界（≈19+裕量）"
    );
    assert!(
        pushed > callback_count * 10,
        "事件数应远大于回调数（合并生效）：pushed={pushed}, callbacks={callback_count}"
    );
}

#[test]
fn notifier_drop_joins_worker_promptly() {
    let started = Instant::now();
    {
        let notifier = Notifier::new(
            |acc: &mut u64, event| *acc += event,
            |_batch: Batch<u64>| {},
        )
        .unwrap();
        notifier.notify(1);
    } // drop：关停 + join
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "drop 应及时关停通知线程"
    );
}
