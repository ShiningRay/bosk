//! 取消语义：预取消不 spawn；大历史中途取消返回 Cancelled 并杀掉 git 进程树。

mod common;

use std::thread;
use std::time::{Duration, Instant};

use common::{TestRepo, assert_no_git_process};
use file_history::{
    CancelToken, FileHistoryErrorKind, FileHistoryExecOptions, FileHistoryOptions,
    file_history_cancellable, file_history_with,
};

#[test]
fn pre_cancelled_token_returns_cancelled_without_spawning() {
    let repo = TestRepo::new();
    let token = CancelToken::new();
    token.cancel();
    // 缺失的 git 二进制证明预先取消时没有尝试 spawn。
    let exec = FileHistoryExecOptions {
        git_binary: "bosk-definitely-missing-git-binary".to_owned(),
        ..FileHistoryExecOptions::default()
    };
    let err = file_history_with(
        repo.path(),
        "whatever.txt",
        &FileHistoryOptions::default(),
        &exec,
        &token,
    )
    .expect_err("pre-cancelled");
    assert_eq!(err.kind, FileHistoryErrorKind::Cancelled, "{err:?}");
}

#[test]
fn cancel_mid_history_returns_quickly_and_kills_git_tree() {
    let repo = TestRepo::new();
    let marker = format!(
        "cancel_file_history_{}_{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    );
    // 真实 fast-import 历史：50,000 次修改同一文件，保证 git log 运行足够久；
    // 确保取消发生在子进程运行中途。
    repo.seed_file_history(&marker, 50_000);
    assert!(
        repo.path().join(&marker).is_file(),
        "seeded marker file missing: {}",
        repo.path().join(&marker).display()
    );

    let token = CancelToken::new();
    let repo_path = repo.path().to_path_buf();
    let file = marker.clone();
    let worker_token = token.clone();
    let started = Instant::now();
    let worker = thread::spawn(move || {
        file_history_cancellable(
            &repo_path,
            &file,
            &FileHistoryOptions::default(),
            &worker_token,
        )
    });

    // 25ms 后 worker 仍在运行（夹具 git log 需要更久），此时取消保证是中途取消。
    thread::sleep(Duration::from_millis(25));
    assert!(
        !worker.is_finished(),
        "file history finished before cancel; enlarge the fixture"
    );
    let cancel_at = Instant::now();
    token.cancel();
    let result = worker.join().expect("file history worker thread");
    let cancel_latency = Instant::now().saturating_duration_since(cancel_at);
    let elapsed = started.elapsed();

    let err = result.expect_err("cancelled file history should return error");
    assert_eq!(err.kind, FileHistoryErrorKind::Cancelled, "{err:?}");
    assert!(
        cancel_latency < Duration::from_secs(2),
        "cancel latency too high: {cancel_latency:?} (elapsed {elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "cancelled file history should return promptly, elapsed {elapsed:?}"
    );
    assert_no_git_process(&marker, Duration::from_secs(5));
    eprintln!("cancel mid file history: elapsed={elapsed:?} cancel_latency={cancel_latency:?}");
}
