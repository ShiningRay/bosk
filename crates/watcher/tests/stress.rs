//! 50k 脏区压测（issue #13 / plan §6.4「工作区 50,000 文件下连续编译写入
//! 文件」）：连续写入 6s，断言刷新间隔 >= 500ms、批次数不爆炸（<= 2 批/s）、
//! 路径集有界。
//!
//! 夹具：默认 `C:\Users\ShiningRay\bench-fixtures\dirty-50k`（本机约定路径），
//! 可用环境变量 `BOSK_WATCHER_DIRTY50K` 覆盖；不存在时首跑自动生成
//! （git 仓库 + 50k 已跟踪文件 + 基线提交）。标记 `#[ignore]`——耗时
//! ~10s（首跑含夹具生成更长），显式运行：
//! `cargo test -p watcher --release -- --ignored --nocapture`

use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use watcher::{DEFAULT_MAX_PATHS, RepoWatcher};

const TOTAL_FILES: u64 = 50_000;
const FILES_PER_DIR: u64 = 250;
const WRITE_SECONDS: u64 = 6;
const WRITES_PER_ROUND: u64 = 500;
const ROUND_PAUSE_MS: u64 = 20;

fn fixture_root() -> PathBuf {
    if let Ok(from_env) = std::env::var("BOSK_WATCHER_DIRTY50K") {
        return PathBuf::from(from_env);
    }
    let canonical = PathBuf::from(r"C:\Users\ShiningRay\bench-fixtures\dirty-50k");
    if canonical.is_dir() {
        return canonical;
    }
    std::env::temp_dir().join("bosk-bench-dirty-50k")
}

fn rel_path(idx: u64) -> String {
    format!("d{:04}/file_{idx:05}.txt", idx / FILES_PER_DIR)
}

fn git_ok(root: &std::path::Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// 首跑生成夹具：git init + 50k 文件 + 基线提交（此后每轮只改文件 → 真脏区）。
fn ensure_fixture(root: &std::path::Path) {
    let has_baseline =
        root.join(".git").is_dir() && git_ok(root, &["rev-parse", "--verify", "HEAD"]);
    if has_baseline {
        return;
    }
    std::fs::create_dir_all(root).expect("create fixture dir");
    assert!(git_ok(root, &["init", "-q"]), "git init fixture");
    assert!(
        git_ok(root, &["config", "user.email", "bench@bosk.local"])
            && git_ok(root, &["config", "user.name", "bosk bench"]),
        "git config fixture"
    );
    println!(
        "generating {TOTAL_FILES} fixture files at {} ...",
        root.display()
    );
    for idx in 0..TOTAL_FILES {
        let path = root.join(rel_path(idx));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir fixture");
        }
        std::fs::write(path, format!("seed {idx}\n")).expect("write fixture file");
        if idx % 10_000 == 0 {
            println!("  {idx}/{TOTAL_FILES}");
        }
    }
    println!("baseline commit ...");
    assert!(git_ok(root, &["add", "-A"]), "git add fixture");
    assert!(
        git_ok(root, &["commit", "-q", "-m", "bench fixture baseline"]),
        "git commit fixture"
    );
}

#[test]
#[ignore = "50k 脏区压测：全程 ~10s（首跑含夹具生成）；显式 `cargo test -p watcher --release -- --ignored --nocapture`"]
fn stress_50k_dirty_area_batching() {
    let root = fixture_root();
    ensure_fixture(&root);

    let (watcher, rx) = RepoWatcher::new(&root).expect("watcher on fixture");
    let write_deadline = Instant::now() + Duration::from_secs(WRITE_SECONDS);

    // 写入线程：连续改写已跟踪文件（真脏区），轮转覆盖。
    let writer = std::thread::spawn(move || {
        let mut writes: u64 = 0;
        let mut round: u64 = 0;
        loop {
            if Instant::now() >= write_deadline {
                break;
            }
            for j in 0..WRITES_PER_ROUND {
                let idx = (round * WRITES_PER_ROUND + j) % TOTAL_FILES;
                let path = root.join(rel_path(idx));
                std::fs::write(path, format!("dirty {round}-{j}\n")).expect("dirty write");
                writes += 1;
            }
            round += 1;
            std::thread::sleep(Duration::from_millis(ROUND_PAUSE_MS));
        }
        writes
    });

    // 收批：写入结束后再宽限一个窗口 + 轮询余量。
    let mut batches: Vec<(Instant, usize, bool)> = Vec::new();
    let recv_deadline = write_deadline + Duration::from_millis(1600);
    loop {
        let now = Instant::now();
        if now >= recv_deadline {
            break;
        }
        match rx.recv_timeout(recv_deadline - now) {
            Ok(batch) => {
                let flushed = batch.flushed_at().expect("flush stamp");
                batches.push((flushed, batch.worktree_paths().len(), batch.is_truncated()));
            }
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => panic!("watcher died during stress"),
        }
    }
    let writes = writer.join().expect("writer thread");
    watcher.stop();

    assert!(
        !batches.is_empty(),
        "stress must produce at least one batch"
    );
    let gaps: Vec<Duration> = batches
        .windows(2)
        .map(|pair| pair[1].0 - pair[0].0)
        .collect();
    let min_gap = gaps.iter().min().copied();
    // plan §6.4：合并刷新间隔 >= 500ms（800ms 固定窗口实际保证 >= 800ms）。
    if let Some(min_gap) = min_gap {
        assert!(
            min_gap >= Duration::from_millis(500),
            "min refresh gap {min_gap:?} < 500ms"
        );
    }
    // 不爆炸：窗口 800ms → 理论 ~7.5 批/6s；放宽到 2 批/s 上限（=14）。
    let max_allowed = 2 * WRITE_SECONDS + 2;
    assert!(
        (batches.len() as u64) <= max_allowed,
        "batch count {} > {max_allowed}: per-file storm",
        batches.len()
    );
    for (_, paths, _) in &batches {
        assert!(*paths <= DEFAULT_MAX_PATHS, "path set unbounded");
    }

    let min_gap_ms = min_gap.map(|g| g.as_millis()).unwrap_or(0);
    let max_gap_ms = gaps.iter().map(|g| g.as_millis()).max().unwrap_or(0);
    let avg_gap_ms = if gaps.is_empty() {
        0
    } else {
        gaps.iter().map(|g| g.as_millis()).sum::<u128>() / gaps.len() as u128
    };
    let truncated_batches = batches
        .iter()
        .filter(|(_, _, truncated)| *truncated)
        .count();
    let paths_per_batch: Vec<usize> = batches.iter().map(|(_, paths, _)| *paths).collect();
    println!(
        "STRESS RESULT: writes={writes} batches={} min_gap_ms={min_gap_ms} \
         max_gap_ms={max_gap_ms} avg_gap_ms={avg_gap_ms} \
         truncated_batches={truncated_batches} paths_per_batch={paths_per_batch:?}",
        batches.len()
    );
}
