//! 生命周期：drop / stop 停止 listener 与后台线程并等待退出，不泄漏；
//! 重复 stop 幂等（issue #13）。

mod common;

use std::sync::mpsc::Receiver;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use common::{expect_batch, init_git_repo, init_plain_dir, start};
use watcher::{ChangeBatch, RepoWatcher, WatchConfig, WatchError};

const WINDOW: Duration = Duration::from_millis(500);
const BATCH_WAIT: Duration = Duration::from_secs(3);

fn config() -> WatchConfig {
    WatchConfig {
        debounce: WINDOW,
        ..WatchConfig::default()
    }
}

/// 停止后交付通道必然关闭（worker 退出时 drop batch_tx）——这是「线程
/// 确实退出」的可观测证据；join 在 stop/drop 内同步完成。
fn assert_disconnected(rx: &Receiver<ChangeBatch>, wait: Duration) {
    let started = Instant::now();
    match rx.recv_timeout(wait) {
        Err(RecvTimeoutError::Disconnected) => {
            eprintln!(
                "[test] worker exited after {}ms",
                started.elapsed().as_millis()
            );
        }
        Err(RecvTimeoutError::Timeout) => {
            panic!("worker did not exit within {wait:?} (thread leak?)");
        }
        Ok(_) => panic!("no batches expected after stop"),
    }
}

#[test]
fn drop_stops_worker_and_releases_channel() {
    let repo = init_git_repo("drop");
    repo.mkdir("src");
    let (watcher, rx) = start(repo.path(), config());

    // 先证明活着的 watcher 正常交付。
    repo.write("src/live.rs", "x");
    expect_batch(&rx, BATCH_WAIT);

    // drop 即停止并 join；随后通道关闭（无泄漏线程的可观测证据）。
    let started = Instant::now();
    drop(watcher);
    let drop_elapsed = started.elapsed();
    assert!(
        drop_elapsed < Duration::from_secs(5),
        "drop must not hang: {drop_elapsed:?}"
    );
    assert_disconnected(&rx, Duration::from_secs(5));
}

#[test]
fn stop_is_idempotent_and_waits_for_exit() {
    let repo = init_git_repo("idempotent");
    repo.mkdir("src");
    let (watcher, rx) = start(repo.path(), config());

    let started = Instant::now();
    watcher.stop();
    let first = started.elapsed();
    watcher.stop(); // 幂等：第二次立即返回。
    let second = started.elapsed();
    assert!(first < Duration::from_secs(5), "first stop: {first:?}");
    assert!(
        second - first < Duration::from_millis(50),
        "second stop must be a no-op"
    );
    assert_disconnected(&rx, Duration::from_secs(5));
    watcher.stop(); // 第三次同样安全。
}

#[test]
fn stop_during_pending_window_does_not_hang() {
    let repo = init_git_repo("stop-busy");
    repo.mkdir("src");
    let (watcher, rx) = start(repo.path(), config());

    // 制造挂起窗口后立即 stop：线程在窗口等待中收到停止信号并退出。
    repo.write("src/pending.rs", "x");
    let started = Instant::now();
    watcher.stop();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "stop while busy: {elapsed:?}"
    );
    assert_disconnected(&rx, Duration::from_secs(5));
}

#[test]
fn config_validation_rejects_out_of_range_window() {
    let bad_configs = [
        WatchConfig {
            debounce: Duration::from_millis(100),
            ..WatchConfig::default()
        },
        WatchConfig {
            debounce: Duration::from_millis(2000),
            ..WatchConfig::default()
        },
        WatchConfig {
            max_paths: 0,
            ..WatchConfig::default()
        },
    ];
    for bad in bad_configs {
        let err = RepoWatcher::with_config(".", bad).expect_err("must reject");
        assert!(matches!(err, WatchError::Config(_)), "got: {err:?}");
    }
    // 边界值合法：500ms 与 1000ms 均可成功启动并停止。
    for ok_ms in [500u64, 1000] {
        let config = WatchConfig {
            debounce: Duration::from_millis(ok_ms),
            ..WatchConfig::default()
        };
        let (watcher, _rx) =
            RepoWatcher::with_config(".", config).expect("edge value must be accepted");
        watcher.stop();
    }
}

#[test]
fn plain_directory_without_git_still_works() {
    let repo = init_plain_dir("plain");
    let (_watcher, rx) = start(repo.path(), config());
    repo.write("note.txt", "plain dir");
    let batch = expect_batch(&rx, BATCH_WAIT);
    assert!(batch.worktree_changed());
    assert!(!batch.refs_changed() && !batch.index_changed());
    assert_eq!(
        batch.worktree_paths().iter().collect::<Vec<_>>(),
        ["note.txt"]
    );
}
