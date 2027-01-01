//! 「最新任务」模式（issue #14 / plan §6.3：切换 commit 即取消旧任务，旧结果不投递）。

use std::sync::mpsc;
use std::time::Duration;

use task_scheduler::{LatestSlot, Outcome, Priority, Scheduler};

#[test]
fn begin_cancels_previous_epoch_token() {
    let slot = LatestSlot::new();
    let first = slot.begin();
    assert!(!first.token.is_cancelled());
    assert!(slot.is_current(first.id));

    let second = slot.begin();
    assert!(
        first.token.is_cancelled(),
        "begin 应取消上一个 epoch 的令牌"
    );
    assert!(!second.token.is_cancelled());
    assert!(!slot.is_current(first.id));
    assert!(slot.is_current(second.id));
    assert_eq!(slot.current_epoch(), second.id);
}

#[test]
fn epochs_increase_monotonically() {
    let slot = LatestSlot::default();
    let e1 = slot.begin();
    let e2 = slot.begin();
    let e3 = slot.begin();
    assert_eq!(e2.id.value(), e1.id.value() + 1);
    assert_eq!(e3.id.value(), e2.id.value() + 1);
}

#[test]
fn spawn_latest_cancels_running_previous() {
    let pool = Scheduler::builder().workers(2).build().unwrap();
    let slot = LatestSlot::new();
    let (started_tx, started_rx) = mpsc::channel::<()>();

    let old = pool.spawn_latest(&slot, Priority::Normal, move |token| {
        let _ = started_tx.send(());
        let mut spins = 0u64;
        while !token.is_cancelled() {
            std::hint::spin_loop();
            spins += 1;
        }
        spins
    });
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("旧任务应已启动");

    // 模拟「切换 commit」：新任务开始 → 旧任务自动取消。
    let new = pool.spawn_latest(&slot, Priority::Normal, |_| 7u32);
    assert_eq!(new.join(), Outcome::Completed(7));
    assert_eq!(old.join(), Outcome::Cancelled, "旧任务结果不得投递");
    assert!(!slot.is_current(old.epoch()));
}

#[test]
fn spawn_latest_filters_stale_completed_result() {
    let pool = Scheduler::builder().workers(2).build().unwrap();
    let slot = LatestSlot::new();

    // 旧任务可能已完成，但 join 在新 epoch 开始之后才发生：
    // 即使结果已完成并进入通道，过期 epoch 也必须过滤为 Cancelled。
    let old = pool.spawn_latest(&slot, Priority::Normal, |_| "old");
    let new = pool.spawn_latest(&slot, Priority::Normal, |_| "new");

    assert_eq!(old.join(), Outcome::Cancelled);
    assert_eq!(new.join(), Outcome::Completed("new"));
    assert!(slot.is_current(new.epoch()));
}

#[test]
fn latest_handle_cancel_and_status_delegate() {
    let pool = Scheduler::builder().workers(2).build().unwrap();
    let slot = LatestSlot::new();
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let handle = pool.spawn_latest(&slot, Priority::Normal, move |token| {
        let _ = started_tx.send(());
        while !token.is_cancelled() {
            std::hint::spin_loop();
        }
        1u8
    });
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    handle.cancel();
    assert_eq!(handle.join(), Outcome::Cancelled);
    assert_eq!(
        handle.task().status(),
        task_scheduler::TaskStatus::Cancelled
    );
    assert!(handle.task().cancel_token().is_cancelled());
}
