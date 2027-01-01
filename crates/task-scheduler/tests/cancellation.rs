//! 取消语义（issue #14）：drop-取消、detach 豁免、运行中取消抑制结果、排队中取消不执行、令牌协作。

mod common;

use std::sync::mpsc;
use std::time::{Duration, Instant};

use task_scheduler::{Outcome, Priority, Scheduler, TaskHandle, TaskStatus};

use common::{Gate, wait_until};

fn one_worker_pool() -> Scheduler {
    Scheduler::builder().workers(1).build().unwrap()
}

/// 提交一个占住 worker 直到 gate 放行的任务。
fn hold_worker(pool: &Scheduler, gate: Gate) -> TaskHandle<u8> {
    pool.spawn(Priority::Background, move |_| {
        gate.wait_open();
        0
    })
}

#[test]
fn drop_of_handle_cancels_queued_task() {
    let pool = one_worker_pool();
    let gate = Gate::new();
    let holder = hold_worker(&pool, gate.clone());
    assert!(wait_until(Duration::from_secs(5), || pool.stats().running == 1));

    let (tx, rx) = mpsc::channel::<()>();
    let doomed = pool.spawn(Priority::Normal, move |_| {
        let _ = tx.send(());
        1u8
    });
    drop(doomed); // drop 即取消（默认语义）

    gate.open();
    assert_eq!(holder.join(), Outcome::Completed(0));
    // 任务从未执行：标记通道收不到任何东西（超时或发送端已随任务被丢弃）。
    if let Ok(()) = rx.recv_timeout(Duration::from_millis(300)) {
        panic!("被 drop 取消的排队任务不应执行");
    }
}

#[test]
fn explicit_cancel_of_queued_task_reports_cancelled() {
    let pool = one_worker_pool();
    let gate = Gate::new();
    let holder = hold_worker(&pool, gate.clone());
    assert!(wait_until(Duration::from_secs(5), || pool.stats().running == 1));

    let doomed = pool.spawn(Priority::Normal, |_| 1u8);
    doomed.cancel();
    assert_eq!(
        doomed.status(),
        TaskStatus::Cancelled,
        "排队中取消应同步可见"
    );

    gate.open();
    assert_eq!(holder.join(), Outcome::Completed(0));
    assert_eq!(doomed.join(), Outcome::Cancelled);
}

#[test]
fn cancel_while_running_suppresses_result() {
    let pool = Scheduler::builder().workers(2).build().unwrap();
    let gate = Gate::new();
    let (started_tx, started_rx) = mpsc::channel::<Result<(), task_scheduler::Cancelled>>();

    let handle = pool.spawn(Priority::Normal, {
        let gate = gate.clone();
        move |token| {
            let _ = started_tx.send(token.check());
            gate.wait_open();
            42u32 // 闭包最终算出了值……
        }
    });

    assert_eq!(
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(()),
        "任务应已启动且令牌未取消"
    );
    handle.cancel();
    gate.open();
    // ……但取消后结果不再投递，必须被抑制为 Cancelled。
    assert_eq!(handle.join(), Outcome::Cancelled);
    assert_eq!(handle.status(), TaskStatus::Cancelled);
}

#[test]
fn detach_lets_task_finish() {
    let pool = one_worker_pool();
    let gate = Gate::new();
    let holder = hold_worker(&pool, gate.clone());
    assert!(wait_until(Duration::from_secs(5), || pool.stats().running == 1));

    let (tx, rx) = mpsc::channel::<()>();
    let freed = pool.spawn(Priority::Normal, move |_| {
        let _ = tx.send(());
        1u8
    });
    freed.detach(); // 豁免 drop-取消

    gate.open();
    assert_eq!(holder.join(), Outcome::Completed(0));
    rx.recv_timeout(Duration::from_secs(5))
        .expect("detach 后任务应执行");
}

#[test]
fn cancel_token_is_cooperative_and_prompt() {
    let pool = one_worker_pool();
    let handle = pool.spawn(Priority::Normal, |token| {
        let mut spins = 0u64;
        while !token.is_cancelled() {
            std::hint::spin_loop();
            spins += 1;
        }
        spins
    });
    let started = Instant::now();
    handle.cancel();
    let outcome = handle
        .join_timeout(Duration::from_secs(5))
        .expect("协作取消应很快返回");
    assert!(matches!(outcome, Outcome::Cancelled));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "取消到收尾应在远小于超时的时间内完成"
    );
}

#[test]
fn cancel_token_shareable_across_threads() {
    let pool = one_worker_pool();
    let gate = Gate::new();
    let handle = pool.spawn(Priority::Normal, {
        let gate = gate.clone();
        move |token| {
            gate.wait_open();
            token.is_cancelled()
        }
    });
    let external = handle.cancel_token();
    assert!(!external.is_cancelled());
    external.cancel();
    assert!(handle.cancel_token().is_cancelled());
    gate.open();
    assert_eq!(handle.join(), Outcome::Completed(true));
}
