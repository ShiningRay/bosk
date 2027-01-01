//! 池基础行为：提交/join/状态、优先级调度、统计、关停、超时 join、默认 worker 数。

mod common;

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use task_scheduler::Outcome::Completed;
use task_scheduler::{Outcome, Priority, Scheduler, TaskStatus};

use common::{Gate, wait_until};

#[test]
fn join_returns_value_and_final_status() {
    let pool = Scheduler::builder().workers(2).build().unwrap();
    let handle = pool.spawn(Priority::Normal, |token| {
        token.check().unwrap();
        7
    });
    assert_eq!(handle.join(), Completed(7));
    assert_eq!(handle.status(), TaskStatus::Completed);
    assert!(!handle.join().is_panicked());
}

#[test]
fn interactive_beats_normal_beats_background() {
    let pool = Scheduler::builder().workers(1).build().unwrap();
    let gate = Gate::new();
    let (tx, rx) = mpsc::channel::<u32>();

    // 占住唯一 worker（Background：它必须最先被取走，因为此刻队列里只有它）。
    // 注意：句柄必须绑定存活——本池语义为「drop 句柄即取消」（issue #14）。
    let holder = pool.spawn(Priority::Background, {
        let gate = gate.clone();
        let tx = tx.clone();
        move |_| {
            gate.wait_open();
            let _ = tx.send(100);
            100
        }
    });
    assert!(
        wait_until(Duration::from_secs(5), || pool.stats().running == 1),
        "holder 应已占住 worker"
    );

    // 故意按「低→高」混杂顺序提交，优先级队列必须重排：同优先级 FIFO。
    // 句柄全部收进 Vec 存活到断言结束（drop 句柄即取消的池语义）。
    let submits: [(Priority, u32); 5] = [
        (Priority::Background, 1),
        (Priority::Interactive, 2),
        (Priority::Normal, 3),
        (Priority::Interactive, 4),
        (Priority::Background, 5),
    ];
    let mut handles = Vec::new();
    for (priority, mark) in submits {
        handles.push(pool.spawn(priority, {
            let tx = tx.clone();
            move |_| {
                let _ = tx.send(mark);
                mark
            }
        }));
    }

    gate.open();
    let mut order = Vec::new();
    for _ in 0..6 {
        order.push(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("所有任务都应完成"),
        );
    }
    drop(handles);
    assert_eq!(order[0], 100);
    assert_eq!(
        &order[1..],
        &[2, 4, 3, 1, 5],
        "Interactive 先于 Normal 先于 Background，同优先级按提交序（1 先于 5）"
    );
    drop(holder);
}

#[test]
fn stats_counts_completed_and_cancelled() {
    let pool = Scheduler::builder().workers(1).build().unwrap();

    let gate = Gate::new();
    let holder = pool.spawn(Priority::Background, {
        let gate = gate.clone();
        move |_| {
            gate.wait_open();
            0usize
        }
    });
    assert!(wait_until(Duration::from_secs(5), || pool.stats().running == 1));

    // 不能在 holder 占住 worker 时 join（会阻塞到放行），先收集句柄。
    let batch: Vec<_> = (0..3usize)
        .map(|i| pool.spawn(Priority::Normal, move |_| i))
        .collect();
    gate.open();
    assert_eq!(holder.join(), Completed(0));
    for (i, handle) in batch.into_iter().enumerate() {
        assert_eq!(handle.join(), Completed(i));
    }

    let stats = pool.stats();
    assert_eq!(stats.completed, 4);
    assert_eq!(stats.running, 0);
    assert_eq!(stats.queued, 0);

    // 取消统计：排队任务被取消后计入 cancelled。
    let gate2 = Gate::new();
    let holder2 = pool.spawn(Priority::Background, {
        let gate2 = gate2.clone();
        move |_| {
            gate2.wait_open();
            0usize
        }
    });
    assert!(wait_until(Duration::from_secs(5), || pool.stats().running == 1));
    let doomed = pool.spawn(Priority::Normal, |_| 9usize);
    doomed.cancel();
    gate2.open();
    assert_eq!(holder2.join(), Completed(0));
    assert_eq!(doomed.join(), Outcome::Cancelled);
    assert!(pool.stats().cancelled >= 1);
    assert_eq!(pool.stats().panicked, 0);
}

#[test]
fn join_timeout_times_out_then_completes() {
    let pool = Scheduler::builder().workers(1).build().unwrap();
    let gate = Gate::new();
    let handle = pool.spawn(Priority::Normal, {
        let gate = gate.clone();
        move |_| {
            gate.wait_open();
            1usize
        }
    });
    assert!(
        wait_until(Duration::from_secs(5), || pool.stats().running == 1),
        "任务应在运行中"
    );
    assert!(
        matches!(
            handle.join_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Timeout)
        ),
        "任务未放行时 join_timeout 应超时"
    );
    gate.open();
    assert_eq!(
        handle.join_timeout(Duration::from_secs(5)),
        Ok(Completed(1))
    );
}

#[test]
fn shutdown_cancels_queued_and_is_idempotent() {
    let pool = Scheduler::builder().workers(1).build().unwrap();
    let gate = Gate::new();
    // 先用 holder 占满唯一 worker，确保待测任务一定还在队列里：
    // 池关停只取消队列条目；若任务已被 worker 取走，闭包会自然跑完得到
    // Completed（ubuntu CI 上曾因此 flaky），与「关停应取消排队任务」的语义不符。
    let holder = pool.spawn(Priority::Background, {
        let gate = gate.clone();
        move |_| {
            gate.wait_open();
            0usize
        }
    });
    assert!(
        wait_until(Duration::from_secs(5), || pool.stats().running == 1),
        "holder 应已占住 worker"
    );
    let queued = pool.spawn(Priority::Normal, |_| 2usize);
    assert_eq!(pool.stats().queued, 1, "queued 应仍在队列中");

    // shutdown 先同步取消队列条目、再 join worker（等待 holder 结束）。
    // 在 worker 仍被 holder 占住时开始关停，等 queued 状态确认为 Cancelled
    // 再放行 holder，两种时序不再竞争。
    let stats = thread::scope(|scope| {
        let shutdown = scope.spawn(|| pool.shutdown());
        assert!(
            wait_until(Duration::from_secs(5), || {
                queued.status() == TaskStatus::Cancelled
            }),
            "关停应先取消队列中的任务"
        );
        gate.open();
        shutdown.join().unwrap()
    });
    assert_eq!(holder.join(), Completed(0));
    assert_eq!(queued.join(), Outcome::Cancelled, "关停应取消排队任务");
    assert!(stats.cancelled >= 1);

    // 幂等：再次关停不悬挂。
    pool.shutdown();
    // 关停后提交 → 立即按取消处理。
    let late = pool.spawn(Priority::Normal, |_| 3usize);
    assert_eq!(late.join(), Outcome::Cancelled);
}

#[test]
fn default_worker_count_matches_cpus() {
    let expected = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4)
        .max(1);
    let pool = Scheduler::builder().build().unwrap();
    assert_eq!(pool.worker_count(), expected);
}

#[test]
fn builder_options_smoke() {
    // thread_name 前缀与显式 worker 数的构建路径（冒烟：构建成功、任务可跑）。
    let pool = Scheduler::builder()
        .workers(2)
        .thread_name_prefix("custom-sched")
        .build()
        .unwrap();
    let handle = pool.spawn(Priority::Normal, |_| "ok");
    assert_eq!(handle.join(), Completed("ok"));
    assert_eq!(pool.worker_count(), 2);
}
