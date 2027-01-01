mod common;

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use batch_engine::{
    BatchEngine, BatchEvent, BatchRequest, BatchStatus, Operation, resolve_repo_layout,
};

use common::{StallServer, TempRoot, git, init_repo_with_commit};

fn repo_with_stalled_origin(root: &TempRoot, name: &str, url: &str) -> std::path::PathBuf {
    let repo = init_repo_with_commit(root, name);
    git(&repo, &["remote", "add", "origin", url]);
    repo
}

#[test]
fn same_gitdir_worktrees_share_lock_and_run_serially() {
    let root = TempRoot::new("same-gitdir");
    let server = StallServer::start();
    let main = init_repo_with_commit(&root, "main");
    git(&main, &["remote", "add", "origin", &server.url()]);
    let linked = root.join("linked");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked-branch",
            linked.to_str().unwrap(),
        ],
    );
    let main_layout = resolve_repo_layout(&main);
    let linked_layout = resolve_repo_layout(&linked);
    assert_eq!(
        main_layout.lock_key, linked_layout.lock_key,
        "linked worktree must share the commondir lock key"
    );
    assert_ne!(
        main_layout.gitdir, linked_layout.gitdir,
        "linked worktree has its own admin gitdir"
    );

    let engine = BatchEngine::builder()
        .max_concurrency(2)
        .timeout(None)
        .build()
        .unwrap();
    let request = BatchRequest::new(Operation::Fetch, vec![&main, &linked]);
    let handle = engine.start(request, |_| {}).unwrap();
    assert!(
        server.wait_until_active(1, Duration::from_secs(5)),
        "first fetch should connect to the stalled remote"
    );
    // 给第二个任务足够时间“如果未串行化就会启动并连接”。
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        server.max_connections(),
        1,
        "same gitdir worktrees must never have two concurrent git operations"
    );
    let started = Instant::now();
    handle.cancel();
    let report = handle.wait();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "cancel should be prompt"
    );
    assert_eq!(report.outcomes.len(), 2);
    assert!(
        report
            .outcomes
            .iter()
            .all(|o| matches!(o.status, BatchStatus::Cancelled)),
        "{:?}",
        report.outcomes
    );
    assert_eq!(report.summary.cancelled, 2);
}

#[test]
fn global_concurrency_limit_bounds_independent_repos() {
    let root = TempRoot::new("semaphore");
    let server = StallServer::start();
    let repos: Vec<_> = (0..5)
        .map(|i| repo_with_stalled_origin(&root, &format!("repo-{i}"), &server.url()))
        .collect();
    let engine = BatchEngine::builder()
        .max_concurrency(2)
        .timeout(None)
        .build()
        .unwrap();
    let request = BatchRequest::new(Operation::Fetch, repos.clone());
    let handle = engine.start(request, |_| {}).unwrap();
    assert!(
        server.wait_until_active(2, Duration::from_secs(5)),
        "two fetches should be in flight with max_concurrency=2"
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        server.max_connections(),
        2,
        "global semaphore must cap in-flight fetches at 2"
    );
    assert_eq!(server.active_connections(), 2);
    let started = Instant::now();
    handle.cancel();
    let report = handle.wait();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(report.outcomes.len(), 5);
    assert!(
        report
            .outcomes
            .iter()
            .all(|o| matches!(o.status, BatchStatus::Cancelled))
    );
    assert_eq!(report.summary.cancelled, 5);
}

#[test]
fn cancel_in_flight_task_marks_cancelled_and_is_prompt() {
    let root = TempRoot::new("cancel");
    let server = StallServer::start();
    let repo = repo_with_stalled_origin(&root, "repo", &server.url());
    let engine = BatchEngine::builder().timeout(None).build().unwrap();
    let request = BatchRequest::new(Operation::Fetch, vec![&repo]);
    let handle = engine.start(request, |_| {}).unwrap();
    assert!(server.wait_until_active(1, Duration::from_secs(5)));
    thread::sleep(Duration::from_millis(120));
    let started = Instant::now();
    handle.cancel();
    assert!(handle.is_cancelled());
    let report = handle.wait();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "cancel should kill in-flight git promptly"
    );
    assert_eq!(report.outcomes.len(), 1);
    assert!(matches!(report.outcomes[0].status, BatchStatus::Cancelled));
    assert_eq!(report.summary.cancelled, 1);
}

#[test]
fn pre_cancelled_batch_never_connects_to_remote() {
    let root = TempRoot::new("precancel");
    let server = StallServer::start();
    let repo = repo_with_stalled_origin(&root, "repo", &server.url());
    let engine = BatchEngine::builder().timeout(None).build().unwrap();
    let request = BatchRequest::new(Operation::Fetch, vec![&repo]);
    let handle = engine.start(request, |_| {}).unwrap();
    handle.cancel();
    let report = handle.wait();
    assert_eq!(report.summary.cancelled, 1);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        server.active_connections(),
        0,
        "already-cancelled batch must not spawn remote fetch"
    );
}

#[test]
fn event_stream_flushes_all_events_in_batches() {
    let root = TempRoot::new("events");
    let repos: Vec<_> = (0..3)
        .map(|i| init_repo_with_commit(&root, &format!("repo-{i}")))
        .collect();
    let batches: Arc<Mutex<Vec<Vec<BatchEvent>>>> = Arc::new(Mutex::new(Vec::new()));
    let batches_sink = batches.clone();
    let engine = BatchEngine::new().unwrap();
    let request = BatchRequest::new(Operation::Status, repos.clone());
    let report = engine.run_with_events(&request, move |batch| {
        batches_sink.lock().unwrap().push(batch);
    });
    assert_eq!(report.summary.succeeded, 3, "{:?}", report.outcomes);
    let batches = batches.lock().unwrap();
    assert!(!batches.is_empty());
    assert!(batches.len() <= batch_engine::MAX_EVENT_CALLBACKS_PER_SECOND);
    let events: Vec<BatchEvent> = batches.iter().flatten().cloned().collect();
    assert_eq!(
        events.len(),
        1 + 3 * 3 + 1,
        "RunStarted + per-repo 3 events + RunFinished"
    );
    assert!(matches!(
        events.first(),
        Some(BatchEvent::RunStarted { total: 3 })
    ));
    assert!(
        matches!(events.last(), Some(BatchEvent::RunFinished { summary }) if summary.succeeded == 3)
    );
    let prechecked = events
        .iter()
        .filter(|e| matches!(e, BatchEvent::Prechecked { .. }))
        .count();
    let started = events
        .iter()
        .filter(|e| matches!(e, BatchEvent::Started { .. }))
        .count();
    let finished = events
        .iter()
        .filter(|e| matches!(e, BatchEvent::Finished { .. }))
        .count();
    assert_eq!((prechecked, started, finished), (3, 3, 3));
}
