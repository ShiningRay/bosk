//! 微基准（issue #14 验证证据）：
//! 1. 提交 1,000 个任务的总吞吐；
//! 2. 协作取消延迟（token 轮询任务，20 次取均值/最差）；
//! 3. 可取消子进程的取消延迟（10ms 轮询）；
//! 4. 限频合并器在持续事件流下的回调率（默认 16ms 窗口）。
//!
//! 运行：`cargo run --release -p task-scheduler --example bench`

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use task_scheduler::{
    Batch, CancelToken, Notifier, Outcome, Priority, Scheduler, SubprocessOutcome, run_cancelable,
};

fn main() {
    let cpus = std::thread::available_parallelism().map(|count| count.get()).unwrap_or(0);
    println!("== task-scheduler micro bench (cpus={cpus}) ==");

    // 1) 提交 1,000 个任务的完成耗时
    {
        let pool = Scheduler::builder().build().unwrap();
        let started = Instant::now();
        let handles: Vec<_> = (0..1_000usize)
            .map(|i| pool.spawn(Priority::Normal, move |_| i * 2))
            .collect();
        let mut completed = 0usize;
        let mut sum = 0u64;
        for handle in handles {
            if let Outcome::Completed(value) = handle.join() {
                completed += 1;
                sum += value as u64;
            }
        }
        let elapsed = started.elapsed();
        println!(
            "throughput : {completed}/1000 tasks in {elapsed:?} ({:.0} tasks/s, sum={sum})",
            completed as f64 / elapsed.as_secs_f64()
        );
    }

    // 2) 协作取消延迟 ×20
    {
        let pool = Scheduler::builder().workers(4).build().unwrap();
        let mut total = Duration::ZERO;
        let mut worst = Duration::ZERO;
        for _ in 0..20 {
            let handle = pool.spawn(Priority::Normal, |token| {
                while !token.is_cancelled() {
                    std::hint::spin_loop();
                }
            });
            let started = Instant::now();
            handle.cancel();
            assert!(matches!(handle.join(), Outcome::Cancelled));
            let elapsed = started.elapsed();
            total += elapsed;
            worst = worst.max(elapsed);
        }
        println!(
            "cancel     : spin-task avg {:?} / worst {:?} (20 trials, cancel() -> join())",
            total / 20,
            worst
        );
    }

    // 3) 可取消子进程：取消 → 进程树终止 → 返回
    {
        let token = CancelToken::new();
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", "ping -n 60 127.0.0.1"]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", "sleep 60"]);
            command
        };
        command.stdout(Stdio::null());
        command.stderr(Stdio::null());
        let canceller = {
            let token = token.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(150));
                token.cancel();
            })
        };
        let started = Instant::now();
        let outcome = run_cancelable(&token, &mut command).unwrap();
        let elapsed = started.elapsed();
        canceller.join().unwrap();
        let kind = match outcome {
            SubprocessOutcome::Cancelled { .. } => "cancelled",
            SubprocessOutcome::Exited(_) => "exited",
        };
        println!(
            "proc-cancel: {kind} {elapsed:?} after cancel@150ms (poll interval 10ms)"
        );
    }

    // 4) 限频合并器：持续 1s 事件流的回调率
    {
        let callbacks = Arc::new(AtomicU64::new(0));
        let events = Arc::new(AtomicU64::new(0));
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
        let started = Instant::now();
        let mut pushed = 0u64;
        while started.elapsed() < Duration::from_secs(1) {
            notifier.notify(1);
            pushed += 1;
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && events.load(Ordering::Relaxed) < pushed {
            thread::sleep(Duration::from_millis(5));
        }
        let callback_count = callbacks.load(Ordering::Relaxed);
        let delivered = events.load(Ordering::Relaxed);
        drop(notifier);
        println!(
            "notifier   : {pushed} events -> {callback_count} callbacks in 1s (window 16ms, theoretical max ≈ 62/s), delivered={delivered}"
        );
    }
}
