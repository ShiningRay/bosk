//! 10 万提交流式读取基准（issue #10 验收项）。
//!
//! 用法（release 跑）：
//! ```text
//! cargo run --release -p git-engine --example stream_bench -- <repo-path> [--count N] [--retain] [--chunk N]
//! ```
//!
//! - 默认不保留行：接收端只计数，衡量纯流式吞吐；峰值 RSS 由外部
//!   `Get-Process` 采样（见任务报告）。
//! - `--retain`：把全部行留在内存，用于对照「流式 vs 全量物化」的内存差。
//! - 输出 `BENCH key=value` 行；walk 内部耗时取 `Done.elapsed_ms`。

use std::path::PathBuf;
use std::time::Instant;

use git_engine::{CommitQuery, DrainOutcome, GitEngine, drain_available, open};

fn main() {
    let mut repo: Option<PathBuf> = None;
    let mut count = 100_000usize;
    let mut chunk = git_engine::CHUNK_SIZE;
    let mut retain = false;
    let mut argv = std::env::args().skip(1);
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "--count" => count = argv.next().and_then(|v| v.parse().ok()).expect("--count N"),
            "--chunk" => chunk = argv.next().and_then(|v| v.parse().ok()).expect("--chunk N"),
            "--retain" => retain = true,
            other => repo = Some(PathBuf::from(other)),
        }
    }
    let repo = repo.expect("usage: stream_bench <repo-path> [--count N] [--retain] [--chunk N]");
    println!(
        "BENCH repo={} count={count} chunk={chunk} retain={retain}",
        repo.display()
    );

    let t0 = Instant::now();
    let engine = open(&repo).expect("open repo");
    println!("BENCH open_ms={:.1}", t0.elapsed().as_secs_f64() * 1000.0);

    let query = CommitQuery {
        max_count: count,
        chunk_size: chunk,
        ..Default::default()
    };
    let stream = engine.stream_commits(query).expect("stream_commits");

    let t_stream = Instant::now();
    let mut rows_total = 0usize;
    let mut batches = 0usize;
    let mut retained: Vec<git_engine::CommitRow> = Vec::new();
    let mut first_batch_ms: Option<f64> = None;
    let mut engine_walk_ms: Option<u128> = None;
    let mut cutoff_applied = false;
    loop {
        let outcome = drain_available(&stream, |event| match event {
            git_engine::DrainEvent::Batch { rows, .. } => {
                if first_batch_ms.is_none() {
                    first_batch_ms = Some(t_stream.elapsed().as_secs_f64() * 1000.0);
                }
                batches += 1;
                rows_total += rows.len();
                if retain {
                    retained.extend(rows);
                }
            }
            git_engine::DrainEvent::Done {
                total,
                elapsed_ms,
                cutoff_applied: applied,
            } => {
                assert_eq!(total, rows_total, "Done.total 与接收计数一致");
                engine_walk_ms = Some(elapsed_ms);
                cutoff_applied = applied;
            }
        });
        match outcome {
            DrainOutcome::Finished => break,
            DrainOutcome::Failed(msg) => {
                eprintln!("ENGINE ERROR {msg}");
                std::process::exit(1);
            }
            // 接收端 1ms 轮询：producer 每 chunk 数 ms 一批，轮询开销可忽略。
            DrainOutcome::Pending => std::thread::sleep(std::time::Duration::from_millis(1)),
        }
    }
    let wall_ms = t_stream.elapsed().as_secs_f64() * 1000.0;
    println!("BENCH first_batch_ms={:.1}", first_batch_ms.unwrap_or(0.0));
    println!("BENCH engine_walk_ms={}", engine_walk_ms.unwrap_or(0));
    println!("BENCH wall_ms={wall_ms:.1}");
    println!("BENCH rows={rows_total} batches={batches} cutoff_applied={cutoff_applied}");
    if wall_ms > 0.0 {
        println!(
            "BENCH rows_per_sec={:.0}",
            rows_total as f64 / (wall_ms / 1000.0)
        );
    }
    let retained_bytes = if retain {
        retained
            .iter()
            .map(|r| r.subject.len() + r.author.len() + 48 * (1 + r.parents.len()))
            .sum::<usize>()
    } else {
        0
    };
    println!(
        "BENCH retained_rows={} retained_estimate_mb={:.1}",
        retained.len(),
        retained_bytes as f64 / (1024.0 * 1024.0)
    );
    println!("BENCH done");
}
