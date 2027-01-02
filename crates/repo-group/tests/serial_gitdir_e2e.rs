//! 同 gitdir 串行断言（真实 git 临时仓库）：并发提交两个任务到同一 gitdir
//! （主仓 + linked worktree 共享 commondir）→ 执行区间不重叠、最大并发 = 1；
//! 不同 gitdir 相互独立；管理器与跨 worktree 批量操作遵守已持有的 gitdir 锁。

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::{TestEnv, build_submodule_group};
use repo_group::{
    GitExecutor, GitOptions, RepoGroup, RepoGroupLock, SubmoduleManager, WorktreeManager,
    gitdir_lock_key, run_git_across_worktrees,
};

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

#[test]
fn concurrent_tasks_on_same_gitdir_do_not_overlap() {
    let env = TestEnv::new();
    let fixture = build_submodule_group(&env);
    assert_eq!(
        gitdir_lock_key(&fixture.main),
        gitdir_lock_key(&fixture.linked_worktree),
        "main and linked worktree must share the commondir lock key"
    );

    let lock = RepoGroupLock::new();
    let executor = GitExecutor::with_lock(lock.clone(), GitOptions::new());
    let barrier = Arc::new(Barrier::new(3));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let events: Arc<Mutex<Vec<(String, Instant, Instant)>>> = Arc::new(Mutex::new(Vec::new()));

    let mut handles = Vec::new();
    for (label, repo_path) in [
        ("main", fixture.main.clone()),
        ("linked", fixture.linked_worktree.clone()),
    ] {
        let executor = executor.clone();
        let barrier = barrier.clone();
        let active = active.clone();
        let max_active = max_active.clone();
        let events = events.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            executor.serialized(&repo_path, |git| {
                let start = Instant::now();
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(120));
                active.fetch_sub(1, Ordering::SeqCst);
                let end = Instant::now();
                events.lock().unwrap().push((label.to_owned(), start, end));
                // 串行区内执行真实 git 命令（管理器用的同一条路径）。
                let output = git
                    .run_checked(&args(&["rev-parse", "--git-dir"]))
                    .expect("git rev-parse --git-dir");
                assert_eq!(output.exit_code, Some(0));
                assert!(!output.stdout.trim().is_empty());
            });
        }));
    }
    barrier.wait();
    for handle in handles {
        handle.join().expect("join task thread");
    }

    assert_eq!(
        max_active.load(Ordering::SeqCst),
        1,
        "two tasks on the same gitdir must never run concurrently"
    );
    let mut events = events.lock().unwrap().clone();
    events.sort_by_key(|event| event.1);
    assert_eq!(events.len(), 2);
    assert!(
        events[0].2 <= events[1].1,
        "task time intervals must not overlap: {events:?}"
    );
    assert!(
        lock.held_keys().is_empty(),
        "lock must be released after tasks finish"
    );
}

#[test]
fn different_gitdirs_can_run_concurrently() {
    let env = TestEnv::new();
    let repo_a = env.init_repo("repo-a");
    env.commit_file(&repo_a, "a.txt", "a\n", "a");
    let repo_b = env.init_repo("repo-b");
    env.commit_file(&repo_b, "b.txt", "b\n", "b");
    assert_ne!(gitdir_lock_key(&repo_a), gitdir_lock_key(&repo_b));

    let lock = RepoGroupLock::new();
    let gate = Arc::new((Mutex::new(0usize), Condvar::new()));
    let mut handles = Vec::new();
    for repo in [repo_a, repo_b] {
        let lock = lock.clone();
        let gate = gate.clone();
        handles.push(thread::spawn(move || lock.run(&repo, || rendezvous(&gate))));
    }
    for handle in handles {
        assert!(
            handle.join().expect("join task thread"),
            "tasks on different gitdirs must be able to run at the same time"
        );
    }
    assert!(lock.held_keys().is_empty());
}

fn rendezvous(gate: &(Mutex<usize>, Condvar)) -> bool {
    let (mutex, condvar) = gate;
    let mut count = mutex.lock().unwrap();
    *count += 1;
    condvar.notify_all();
    let deadline = Instant::now() + Duration::from_secs(10);
    while *count < 2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let (guard, _timeout) = condvar.wait_timeout(count, remaining).unwrap();
        count = guard;
    }
    *count >= 2
}

#[test]
fn managers_and_worktree_batch_wait_for_held_gitdir_lock() {
    let env = TestEnv::new();
    let fixture = build_submodule_group(&env);
    let lock = RepoGroupLock::new();
    let executor = GitExecutor::with_lock(lock.clone(), GitOptions::new());
    let group = RepoGroup::discover_with(&fixture.main, &executor).expect("discover group");
    assert_eq!(group.worktrees.len(), 2);

    let guard = lock.acquire(&fixture.main);
    assert_eq!(lock.held_keys(), vec![gitdir_lock_key(&fixture.main)]);

    let (tx, rx) = mpsc::channel::<(&'static str, Result<String, String>)>();

    let tx1 = tx.clone();
    let main1 = fixture.main.clone();
    let exec1 = executor.clone();
    let wt_handle = thread::spawn(move || {
        let result = WorktreeManager::with_executor(main1, exec1)
            .list()
            .map(|entries| format!("worktrees={}", entries.len()))
            .map_err(|error| error.to_string());
        let _ = tx1.send(("worktree-list", result));
    });

    let tx2 = tx.clone();
    let main2 = fixture.main.clone();
    let exec2 = executor.clone();
    let sub_handle = thread::spawn(move || {
        let result = SubmoduleManager::with_executor(main2, exec2)
            .status()
            .map(|entries| format!("submodules={}", entries.len()))
            .map_err(|error| error.to_string());
        let _ = tx2.send(("submodule-status", result));
    });

    let tx3 = tx.clone();
    let exec3 = executor.clone();
    let group3 = group.clone();
    let batch_handle = thread::spawn(move || {
        let outcomes = run_git_across_worktrees(
            &group3,
            &exec3,
            &args(&["rev-parse", "--abbrev-ref", "HEAD"]),
        );
        let result = if outcomes.iter().all(|outcome| outcome.result.is_ok()) {
            Ok(format!("batch={}", outcomes.len()))
        } else {
            Err("batch item failed".to_owned())
        };
        let _ = tx3.send(("worktree-batch", result));
    });
    drop(tx);

    // 锁被持有时，三个任务都不得完成。
    thread::sleep(Duration::from_millis(120));
    assert!(
        rx.try_recv().is_err(),
        "managers/batch must block while the gitdir lock is held"
    );
    assert_eq!(lock.held_keys().len(), 1);

    drop(guard);
    let mut seen = BTreeMap::new();
    for _ in 0..3 {
        let (label, result) = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("task completes after lock release");
        seen.insert(label, result.expect("task result"));
    }
    assert_eq!(
        seen.get("worktree-list").map(String::as_str),
        Some("worktrees=2")
    );
    assert_eq!(
        seen.get("submodule-status").map(String::as_str),
        Some("submodules=1")
    );
    assert_eq!(
        seen.get("worktree-batch").map(String::as_str),
        Some("batch=2")
    );
    wt_handle.join().expect("join worktree list");
    sub_handle.join().expect("join submodule status");
    batch_handle.join().expect("join worktree batch");
    assert!(lock.held_keys().is_empty());

    // run_for_group 使用同一 gitdir 锁键。
    let count = lock.run_for_group(&group, || group.worktrees.len());
    assert_eq!(count, 2);
    assert!(lock.held_keys().is_empty());
}
