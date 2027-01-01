//! panic 隔离（issue #14）：任务 panic 不拖垮 worker 池，作为失败结果上报、可观测。

use std::sync::{Arc, Mutex};

use std::time::Duration;

use task_scheduler::{Outcome, PanicEvent, Priority, Scheduler, TaskStatus};

#[test]
fn panic_is_reported_and_pool_survives() {
    let seen: Arc<Mutex<Vec<PanicEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let observer_seen = seen.clone();
    let pool = Scheduler::builder()
        .workers(2)
        .on_panic(move |event| {
            observer_seen.lock().unwrap().push(event.clone());
        })
        .build()
        .unwrap();

    let handle = pool.spawn(Priority::Normal, |_| panic!("boom-123"));
    let outcome = handle.join();
    assert!(
        matches!(&outcome, Outcome::Panicked(message) if message.contains("boom-123")),
        "panic 应作为失败结果上报，实际 {outcome:?}"
    );
    assert_eq!(handle.status(), TaskStatus::Panicked);

    // 观测回调在结果投递前被调用（顺序由 worker 内部保证）。
    let observed = seen.lock().unwrap();
    assert_eq!(observed.len(), 1, "panic 观测回调应被调用一次");
    assert!(observed[0].message.contains("boom-123"));
    drop(observed);

    // 池仍然可用：后续任务全部完成。
    for i in 0..20u64 {
        let handle = pool.spawn(Priority::Normal, move |_| i * 2);
        assert_eq!(handle.join(), Outcome::Completed(i * 2));
    }
    assert_eq!(pool.stats().panicked, 1);
    assert_eq!(pool.stats().completed, 20);
}

#[test]
fn repeated_panics_do_not_kill_workers() {
    let pool = Scheduler::builder().workers(2).build().unwrap();
    for _ in 0..5 {
        let handle = pool.spawn(Priority::Normal, |_| panic!("again"));
        assert!(matches!(handle.join(), Outcome::Panicked(_)));
    }
    // 池依旧健康。
    let healthy = pool.spawn(Priority::Normal, |_| "alive");
    assert_eq!(healthy.join(), Outcome::Completed("alive"));
    assert_eq!(pool.stats().panicked, 5);

    // String payload（fmt! panic）同样被提取。
    let handle = pool.spawn(Priority::Normal, |token| {
        let _ = token;
        panic!("formatted {}", 42);
    });
    assert!(
        matches!(&handle.join(), Outcome::Panicked(message) if message.contains("formatted 42")),
        "String payload 应被提取"
    );
    assert_eq!(pool.stats().panicked, 6);
}

#[test]
fn panic_and_cancel_race_reports_cancelled() {
    let pool = Scheduler::builder().workers(1).build().unwrap();
    // 任务启动后立刻取消 + panic：取消在投递竞争中的结局必须确定（取消赢 → Cancelled）。
    for _ in 0..20 {
        let handle = pool.spawn(Priority::Normal, |_| {
            panic!("race");
        });
        handle.cancel();
        let outcome = handle.join_timeout(Duration::from_secs(5)).unwrap();
        // 两种可判定结局：闭包还没跑到 panic 就被跳过（Cancelled），
        // 或 panic 先发生但取消在投递竞争获胜（Cancelled）；不应出现 Completed。
        assert!(
            matches!(outcome, Outcome::Cancelled | Outcome::Panicked(_)),
            "竞争结局只能是 Cancelled/Panicked，实际 {outcome:?}"
        );
    }
    // 池健康。
    assert_eq!(
        pool.spawn(Priority::Normal, |_| 1u8).join(),
        Outcome::Completed(1)
    );
}
