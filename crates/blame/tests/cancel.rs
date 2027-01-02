//! 取消语义：预取消不 spawn；大文件 blame 中途取消返回 Cancelled 并杀掉 git 进程树。

mod common;

use std::thread;
use std::time::{Duration, Instant};

use blame::{
    BlameErrorKind, BlameExecOptions, BlameOptions, CancelToken, blame_file_cancellable,
    blame_file_with,
};
use common::{TestRepo, assert_no_git_process};

#[test]
fn pre_cancelled_token_returns_cancelled_without_spawning() {
    let repo = TestRepo::new();
    let token = CancelToken::new();
    token.cancel();
    // 缺失的 git 二进制证明预先取消时没有尝试 spawn。
    let exec = BlameExecOptions {
        git_binary: "bosk-definitely-missing-git-binary".to_owned(),
        ..BlameExecOptions::default()
    };
    let err = blame_file_with(
        repo.path(),
        "whatever.txt",
        &BlameOptions::default(),
        &exec,
        &token,
    )
    .expect_err("pre-cancelled");
    assert_eq!(err.kind, BlameErrorKind::Cancelled, "{err:?}");
}

#[test]
fn cancel_mid_blame_returns_quickly_and_kills_git_tree() {
    let repo = TestRepo::new();
    let marker = format!(
        "cancel_blame_{}_{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    );
    // 真实 fast-import 历史：25,000 行 × 200 次修改，保证 blame 运行足够久；
    // 确保取消发生在子进程运行中途。
    repo.seed_blame_history(&marker, 25_000, 200);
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
        blame_file_cancellable(&repo_path, &file, &BlameOptions::default(), &worker_token)
    });

    // 50ms 后 worker 仍在运行（夹具 blame 约 0.5–1s+），此时取消保证是中途取消。
    thread::sleep(Duration::from_millis(50));
    assert!(
        !worker.is_finished(),
        "blame finished before cancel; enlarge the fixture"
    );
    let cancel_at = Instant::now();
    token.cancel();
    let result = worker.join().expect("blame worker thread");
    let returned_at = Instant::now();
    let cancel_latency = returned_at.saturating_duration_since(cancel_at);
    let elapsed = started.elapsed();

    let err = result.expect_err("cancelled blame should return error");
    assert_eq!(err.kind, BlameErrorKind::Cancelled, "{err:?}");
    assert!(
        cancel_latency < Duration::from_secs(2),
        "cancel latency too high: {cancel_latency:?} (elapsed {elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "cancelled blame should return promptly, elapsed {elapsed:?}"
    );
    assert_no_git_process(&marker, Duration::from_secs(5));
    eprintln!("cancel mid blame: elapsed={elapsed:?} cancel_latency={cancel_latency:?}");
}
