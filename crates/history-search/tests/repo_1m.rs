//! repo-1m（1,000,000 commits）大仓实测（默认 `#[ignore]`，需要本机夹具）。
//!
//! 运行（release 下计时更接近实际）：
//! ```text
//! $env:BOSK_REPO_1M = 'C:\Users\ShiningRay\bench-fixtures\repo-1m'
//! cargo test --release -p history-search --test repo_1m -- --ignored --nocapture
//! ```
//! 夹具缺省路径为 `C:\Users\ShiningRay\bench-fixtures\repo-1m`，可用
//! `BOSK_REPO_1M` 覆盖。普通 CI（无该夹具）不会运行这些测试。

use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use history_search::{
    CancelToken, Pickaxe, SearchError, SearchOutcome, SearchQuery, search_repo, search_repo_collect,
};
use task_scheduler::{Outcome, Priority, Scheduler};

const DEFAULT_REPO_1M: &str = r"C:\Users\ShiningRay\bench-fixtures\repo-1m";

fn repo_1m() -> PathBuf {
    let path = std::env::var_os("BOSK_REPO_1M")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_REPO_1M));
    assert!(
        path.join(".git").is_dir(),
        "repo-1m fixture not found at {} (set BOSK_REPO_1M)",
        path.display()
    );
    path
}

fn unique_marker(label: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("bosk_{label}_{}_{nanos}", std::process::id())
}

#[cfg(windows)]
fn git_pids_with_marker(marker: &str) -> Vec<u32> {
    let script = format!(
        "Get-CimInstance Win32_Process -Filter \"Name='git.exe'\" | Where-Object {{ $_.CommandLine -like '*{marker}*' }} | ForEach-Object {{ $_.ProcessId }}"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output();
    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[cfg(unix)]
fn git_pids_with_marker(marker: &str) -> Vec<u32> {
    let output = Command::new("pgrep").args(["-f", marker]).output();
    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn wait_for_process(marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while git_pids_with_marker(marker).is_empty() {
        assert!(
            Instant::now() < deadline,
            "git process with marker {marker} never appeared"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn assert_no_process(marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = git_pids_with_marker(marker);
        if remaining.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "git process(es) still alive after cancel: {remaining:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "requires repo-1m fixture (set BOSK_REPO_1M)"]
fn repo_1m_author_search() {
    let repo = repo_1m();
    let query = SearchQuery::new().author("Bosk Bench").limit(500);
    let token = CancelToken::new();
    let started = Instant::now();
    let collected = search_repo_collect(&repo, &query, &token).expect("author search");
    let elapsed = started.elapsed();
    let SearchOutcome::Completed(summary) = collected.outcome else {
        panic!("expected Completed, got cancelled");
    };
    assert_eq!(collected.hits.len(), 500);
    assert_eq!(summary.total_returned, 500);
    assert!(
        summary.truncated,
        "1M commits all match --author=Bosk Bench"
    );
    for hit in &collected.hits {
        assert_eq!(hit.author, "Bosk Bench");
        assert_eq!(hit.email, "bench@bosk.local");
        assert_eq!(hit.oid.len(), 40);
        assert!(!hit.date.is_empty());
        assert!(!hit.subject.is_empty());
    }
    eprintln!(
        "repo-1m author: hits={} truncated={} duration={:?} wall={:?}",
        summary.total_returned, summary.truncated, summary.duration, elapsed
    );
}

#[test]
#[ignore = "requires repo-1m fixture (set BOSK_REPO_1M)"]
fn repo_1m_message_grep_and_path_filter() {
    let repo = repo_1m();
    let token = CancelToken::new();

    let grep_query = SearchQuery::new().message("update").limit(500);
    let started = Instant::now();
    let grep = search_repo_collect(&repo, &grep_query, &token).expect("grep search");
    let grep_elapsed = started.elapsed();
    let SearchOutcome::Completed(grep_summary) = grep.outcome else {
        panic!("grep search should complete");
    };
    assert_eq!(grep.hits.len(), 500);
    assert_eq!(grep_summary.total_returned, 500);
    assert!(grep_summary.truncated);
    assert!(grep.hits.iter().all(|hit| hit.subject.contains("update")));
    eprintln!(
        "repo-1m grep: hits={} truncated={} duration={:?} wall={:?}",
        grep_summary.total_returned, grep_summary.truncated, grep_summary.duration, grep_elapsed
    );

    let path_query = SearchQuery::new()
        .message("update")
        .path("src/module_00")
        .limit(500);
    let started = Instant::now();
    let filtered = search_repo_collect(&repo, &path_query, &token).expect("grep+path search");
    let filtered_elapsed = started.elapsed();
    let SearchOutcome::Completed(filtered_summary) = filtered.outcome else {
        panic!("grep+path search should complete");
    };
    assert_eq!(filtered.hits.len(), 500);
    assert_eq!(filtered_summary.total_returned, 500);
    assert!(filtered_summary.truncated);
    assert!(
        filtered
            .hits
            .iter()
            .all(|hit| hit.subject.contains("update"))
    );
    eprintln!(
        "repo-1m grep+path(src/module_00): hits={} truncated={} duration={:?} wall={:?}",
        filtered_summary.total_returned,
        filtered_summary.truncated,
        filtered_summary.duration,
        filtered_elapsed
    );
}

#[test]
#[ignore = "requires repo-1m fixture (set BOSK_REPO_1M)"]
fn repo_1m_pickaxe_s_search() {
    let repo = repo_1m();
    let token = CancelToken::new();
    let query = SearchQuery::new()
        .pickaxe(Pickaxe::S("中文内容文件用于检验编码转换".to_owned()))
        .limit(50);
    let started = Instant::now();
    let collected = search_repo_collect(&repo, &query, &token).expect("pickaxe -S search");
    let elapsed = started.elapsed();
    let SearchOutcome::Completed(summary) = collected.outcome else {
        panic!("pickaxe search should complete");
    };
    assert_eq!(collected.hits.len(), 50);
    assert_eq!(summary.total_returned, 50);
    assert!(summary.truncated);
    assert!(summary.duration <= elapsed);
    eprintln!(
        "repo-1m pickaxe -S (zh content): hits={} truncated={} duration={:?} wall={:?}",
        summary.total_returned, summary.truncated, summary.duration, elapsed
    );
}

#[test]
#[ignore = "requires repo-1m fixture (set BOSK_REPO_1M)"]
fn repo_1m_cancel_after_100ms_kills_git_tree() {
    let repo = repo_1m();
    let marker = unique_marker("repo1m_cancel");
    // 内容不存在于夹具：git 必须扫描全部 1M 提交的 diff，直到被取消。
    let query = SearchQuery::new().pickaxe_s(marker.clone()).limit(500);
    let token = CancelToken::new();
    let worker_token = token.clone();
    let (tx, rx) = mpsc::channel::<(Result<SearchOutcome, SearchError>, Instant)>();
    let worker_repo = repo.clone();
    let worker_query = query.clone();
    let worker = thread::spawn(move || {
        let outcome = search_repo(&worker_repo, &worker_query, &worker_token, |_hit| {});
        let returned_at = Instant::now();
        let _ = tx.send((outcome, returned_at));
    });

    wait_for_process(&marker);
    thread::sleep(Duration::from_millis(100));
    let cancel_at = Instant::now();
    token.cancel();
    worker.join().expect("search worker thread");
    let (outcome, returned_at) = rx.recv().expect("worker outcome");
    let latency = returned_at.saturating_duration_since(cancel_at);
    let summary = match outcome.expect("cancelled search returns outcome") {
        SearchOutcome::Cancelled(summary) => summary,
        other => panic!("expected Cancelled, got {other:?}"),
    };
    assert_eq!(summary.total_returned, 0);
    assert!(
        latency < Duration::from_secs(2),
        "cancel latency too high: {latency:?}"
    );
    assert_no_process(&marker);
    eprintln!(
        "repo-1m cancel: returned={} truncated={} duration={:?} cancel_latency={:?} leftover_git=0",
        summary.total_returned, summary.truncated, summary.duration, latency
    );
}

#[test]
#[ignore = "requires repo-1m fixture (set BOSK_REPO_1M)"]
fn repo_1m_scheduler_background_search_can_cancel() {
    let repo = repo_1m();
    let marker = unique_marker("repo1m_scheduler_cancel");
    let query = SearchQuery::new().pickaxe_s(marker.clone()).limit(500);
    let scheduler = Scheduler::builder().workers(1).build().expect("scheduler");
    let started = Instant::now();
    let handle = scheduler.spawn(Priority::Interactive, move |token: CancelToken| {
        search_repo(&repo, &query, &token, |_hit| {})
    });
    wait_for_process(&marker);
    thread::sleep(Duration::from_millis(100));
    let cancel_at = Instant::now();
    handle.cancel_token().cancel();
    let joined = handle.join();
    let returned_at = Instant::now();
    let latency = returned_at.saturating_duration_since(cancel_at);
    let outcome = match joined {
        Outcome::Completed(Ok(outcome)) => outcome,
        other => panic!("expected Completed(Ok(Cancelled)), got {other:?}"),
    };
    let summary = match outcome {
        SearchOutcome::Cancelled(summary) => summary,
        other => panic!("expected SearchOutcome::Cancelled, got {other:?}"),
    };
    assert_eq!(summary.total_returned, 0);
    assert!(latency < Duration::from_secs(2), "latency {latency:?}");
    assert_no_process(&marker);
    eprintln!(
        "repo-1m scheduler cancel: returned={} duration={:?} cancel_latency={:?} wall={:?} leftover_git=0",
        summary.total_returned,
        summary.duration,
        latency,
        started.elapsed()
    );
}
