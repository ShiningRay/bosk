//! 真实文件系统上的事件合并、三类分类与噪音忽略（issue #13 单测清单）。

mod common;

use std::time::Duration;

use common::{expect_batch, expect_silence, init_git_repo, start};
use watcher::WatchConfig;

const WINDOW: Duration = Duration::from_millis(500);
/// 单步等待：窗口若干倍，覆盖 Windows 文件事件延迟抖动。
const BATCH_WAIT: Duration = Duration::from_secs(3);
const SILENCE_WAIT: Duration = Duration::from_millis(1200);

fn config() -> WatchConfig {
    WatchConfig {
        debounce: WINDOW,
        ..WatchConfig::default()
    }
}

#[test]
fn window_merges_many_events_into_one_batch() {
    let repo = init_git_repo("merge");
    repo.mkdir("src");
    let (_watcher, rx) = start(repo.path(), config());

    // 窗口内 4 次写、3 个去重后路径 → 恰 1 批。
    repo.write("src/a.rs", "a");
    repo.write("src/b.rs", "b");
    repo.write("src/a.rs", "a2");
    repo.write("README.md", "readme");

    let batch = expect_batch(&rx, BATCH_WAIT);
    assert!(batch.worktree_changed());
    assert!(!batch.refs_changed() && !batch.index_changed());
    let paths: Vec<String> = batch.worktree_paths().iter().map(String::from).collect();
    // Windows 会额外给「目录自身」发事件（创建子文件时父目录 mtime 更新），
    // 断言按集合包含：三个目标文件必须齐、目录项只可能是 src。
    for required in ["README.md", "src/a.rs", "src/b.rs"] {
        assert!(
            paths.iter().any(|p| p == required),
            "missing {required} in {paths:?}"
        );
    }
    assert!(
        paths
            .iter()
            .all(|p| p == "src" || p.starts_with("src/") || p == "README.md"),
        "unexpected extra paths: {paths:?}"
    );
    assert!(
        batch.raw_event_count() >= 4,
        "raw events counted before dedup"
    );
    assert!(!batch.is_truncated());

    // 窗口关闭后没有新写入 → 不应再有任何批次。
    expect_silence(&rx, SILENCE_WAIT);
}

#[test]
fn refs_index_worktree_are_independent_signals() {
    let repo = init_git_repo("classify");
    repo.mkdir("src");
    let (_watcher, rx) = start(repo.path(), config());

    // ① refs：写分支 ref。
    repo.write(
        ".git/refs/heads/feature",
        "0123456789abcdef0123456789abcdef01234567\n",
    );
    let batch = expect_batch(&rx, BATCH_WAIT);
    assert!(batch.refs_changed(), "ref write must flag refs");
    assert!(!batch.index_changed() && !batch.worktree_changed());
    expect_silence(&rx, SILENCE_WAIT);

    // ② refs：写 packed-refs。
    repo.write(
        ".git/packed-refs",
        "# pack-refs with: peeled fully-peeled sorted \n",
    );
    let batch = expect_batch(&rx, BATCH_WAIT);
    assert!(batch.refs_changed());
    assert!(!batch.index_changed() && !batch.worktree_changed());
    expect_silence(&rx, SILENCE_WAIT);

    // ③ index：写 .git/index。
    repo.write(".git/index", "DIRC");
    let batch = expect_batch(&rx, BATCH_WAIT);
    assert!(batch.index_changed(), "index write must flag index");
    assert!(!batch.refs_changed() && !batch.worktree_changed());
    expect_silence(&rx, SILENCE_WAIT);

    // ④ worktree：带路径集合。
    repo.write("src/main.rs", "fn main() {}\n");
    let batch = expect_batch(&rx, BATCH_WAIT);
    assert!(batch.worktree_changed());
    assert_eq!(
        batch.worktree_paths().iter().collect::<Vec<_>>(),
        ["src/main.rs"]
    );
    assert!(!batch.refs_changed() && !batch.index_changed());
    expect_silence(&rx, SILENCE_WAIT);
}

#[test]
fn git_objects_locks_and_build_noise_are_ignored() {
    let repo = init_git_repo("noise");
    repo.mkdir(".git/objects/ab");
    repo.mkdir(".git/hooks");
    repo.mkdir("target/debug");
    repo.mkdir("node_modules/pkg");
    let (_watcher, rx) = start(repo.path(), config());

    repo.write(".git/objects/ab/cdef0123", "loose object bytes");
    repo.write(".git/index.lock", "lock jitter");
    repo.write(".git/refs/heads/main.lock", "ref lock jitter");
    repo.write(".git/COMMIT_EDITMSG", "not a state file");
    repo.write(".git/hooks/pre-commit.sample", "noise");
    repo.write("target/debug/artifact.bin", "build output");
    repo.write("node_modules/pkg/index.js", "dep output");

    expect_silence(&rx, SILENCE_WAIT);
}

#[test]
fn consecutive_flush_spacing_is_at_least_the_window() {
    let repo = init_git_repo("spacing");
    repo.mkdir("src");
    let (_watcher, rx) = start(repo.path(), config());

    // 持续写入 1.2s（间隔 30ms）：500ms 固定窗口 → 约 3 批，批间隔 >= 500ms。
    let deadline = std::time::Instant::now() + Duration::from_millis(1200);
    let mut i = 0u32;
    while std::time::Instant::now() < deadline {
        repo.write(&format!("src/churn_{i}.rs"), &i.to_string());
        i += 1;
        std::thread::sleep(Duration::from_millis(30));
    }

    let mut last_flush: Option<std::time::Instant> = None;
    let mut batches = 0usize;
    while let Ok(batch) = rx.recv_timeout(Duration::from_secs(2)) {
        let flushed = batch.flushed_at().expect("worker stamps flush time");
        if let Some(prev) = last_flush {
            let gap = flushed - prev;
            assert!(
                gap >= Duration::from_millis(500),
                "batch #{batches} gap {gap:?} < window 500ms"
            );
        }
        last_flush = Some(flushed);
        batches += 1;
    }
    assert!(
        (2..=8).contains(&batches),
        "1.2s @ 500ms window -> 2..=3 batches, got {batches}"
    );
}

#[test]
fn deleted_worktree_file_reports_change() {
    let repo = init_git_repo("delete");
    repo.mkdir("src");
    repo.write("src/gone.txt", "to be deleted");
    let (_watcher, rx) = start(repo.path(), config());

    std::fs::remove_file(repo.path().join("src/gone.txt")).expect("remove");
    let batch = expect_batch(&rx, BATCH_WAIT);
    assert!(batch.worktree_changed());
    // Remove 事件：相对路径仍应出现在集合里（affects_path 路径级判定）。
    assert!(batch.affects_path("src/gone.txt"));
}
