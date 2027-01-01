//! 定时更新（issue #60 / docs/plan.md §10.11 A）运行时与真实 git 集成测试。
//!
//! 覆盖：
//! - `action = QuickSync` 到点执行 Quick Sync（dirty → 命名 stash → pull --rebase
//!   → 仅领先才 push → stash pop），worktree 恢复且远端线性更新；
//! - `action = FetchOnly` 仅 fetch，不改工作区与本地分支（并报告新提交数）；
//! - 跳过条件：进行中 rebase / 无 remote / 无 upstream（不进入退避、不 stash）；
//! - QuickSync 冲突：不 pop stash、标 Conflict、持久化状态、不推送；
//! - 失败退避 30s → 2min（可注入时钟 + 注入 QuickSync 驱动）；
//! - stop / drop 取消进行中的 QuickSync 任务。

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use batch_engine::{SyncState, sync_state, sync_state_path};
use common::{
    Fixture, TempRoot, git, init_repo_with_commit, rev_parse, wait_until, worktree_snapshot,
    write_file,
};
use sync_scheduler::{
    CancelToken, Clock, FailureKind, FetchOutcome, FetchRequest, FetchScheduleConfig,
    GitFetchDriver, GlobalSchedule, Interval, ManualClock, QuickSyncDriver, ScheduleAction,
    ScheduleStore, SchedulerOptions, SkipReason, SyncScheduler, UPDATE_STATUS_VERSION,
    UpdateOutcome,
};

const T0: i64 = 1_700_000_000_000;

fn action_config(action: ScheduleAction) -> FetchScheduleConfig {
    FetchScheduleConfig::new(GlobalSchedule {
        enabled: true,
        interval: Interval::MIN_5,
        auto_prune: false,
        remotes: Vec::new(),
        action,
    })
}

fn fast_options() -> SchedulerOptions {
    SchedulerOptions {
        max_concurrency: 3,
        stagger_window: Duration::ZERO,
        jump_threshold: Duration::from_secs(3600),
        poll_interval: Duration::from_millis(20),
        persist_status: false,
    }
}

fn read_file(path: &std::path::Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
        .replace("\r\n", "\n")
}

#[test]
fn quick_sync_action_runs_dirty_stash_rebase_push_pop() {
    let fx = Fixture::new("update-quick-sync");
    let local_oid = fx.local_commit("local.txt", "local work\n", "local work");
    let upstream_oid = fx.upstream_commit("upstream.txt", "upstream work\n", "upstream work");
    write_file(&fx.local, "shared.txt", "dirty shared\n");
    write_file(&fx.local, "notes.txt", "untracked note\n");
    let dirty_worktree = worktree_snapshot(&fx.local);

    let clock = Arc::new(ManualClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let scheduler = SyncScheduler::builder()
        .config(action_config(ScheduleAction::QuickSync))
        .repos(vec![fx.local.clone()])
        .options(fast_options())
        .clock(clock_dyn)
        .driver(Arc::new(GitFetchDriver::new()))
        .build()
        .expect("build scheduler");

    assert!(
        wait_until(Duration::from_secs(30), || {
            scheduler
                .update_status(&fx.local)
                .and_then(|status| status.outcome)
                .is_some()
        }),
        "scheduled QuickSync did not complete; update={:?} fetch={:?}",
        scheduler.update_status(&fx.local),
        scheduler.status(&fx.local)
    );
    let status = scheduler.update_status(&fx.local).expect("update status");
    assert_eq!(status.action, ScheduleAction::QuickSync);
    assert_eq!(
        status.outcome,
        Some(UpdateOutcome::Rebased),
        "unexpected outcome {:?}",
        status.outcome
    );
    assert_eq!(status.last_attempt_at, Some(T0));
    assert_eq!(status.last_success_at, Some(T0));
    assert_eq!(status.consecutive_failures, 0);
    assert_eq!(status.next_due, Some(T0 + 300_000));
    // 兼容视图也报告成功映射。
    assert!(scheduler.status(&fx.local).is_some());

    // 远端线性历史：本地提交被 rebase 到 upstream 之上并推送，无 merge commit。
    let new_head = rev_parse(&fx.local, "HEAD");
    assert_ne!(new_head, local_oid, "local commit was rebased");
    assert_eq!(rev_parse(&fx.bare, "refs/heads/main"), new_head);
    let parents = git(&fx.local, &["rev-list", "--parents", "-1", "HEAD"]);
    let parts: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(parts.len(), 2, "linear history expected: {parents}");
    assert_eq!(parts[1], upstream_oid);
    assert_eq!(
        git(&fx.bare, &["rev-list", "--count", "--merges", "main"]).trim(),
        "0"
    );

    // 工作区：dirty tracked 与 untracked 改动完整恢复，命名 stash 已 pop。
    assert_eq!(read_file(&fx.local.join("shared.txt")), "dirty shared\n");
    assert_eq!(read_file(&fx.local.join("notes.txt")), "untracked note\n");
    assert_eq!(read_file(&fx.local.join("local.txt")), "local work\n");
    assert_eq!(read_file(&fx.local.join("upstream.txt")), "upstream work\n");
    assert_eq!(git(&fx.local, &["stash", "list"]).trim(), "");
    assert_eq!(
        worktree_snapshot(&fx.local).len(),
        dirty_worktree.len() + 1,
        "dirty files preserved plus the newly pulled upstream.txt"
    );
    assert_eq!(sync_state(&fx.local), SyncState::Idle);
    assert!(!sync_state_path(&fx.local).exists());
    scheduler.stop();
}

#[test]
fn fetch_only_action_only_fetches_and_never_touches_worktree_or_branch() {
    let fx = Fixture::new("update-fetch-only");
    let initial_head = rev_parse(&fx.local, "HEAD");
    let upstream_oid = fx.upstream_commit("upstream.txt", "upstream work\n", "upstream work");
    write_file(&fx.local, "shared.txt", "dirty shared\n");
    write_file(&fx.local, "notes.txt", "untracked note\n");
    let dirty_worktree = worktree_snapshot(&fx.local);

    let clock = Arc::new(ManualClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let state = TempRoot::new("update-fetch-only-state");
    let store = ScheduleStore::new(state.path.clone());
    let scheduler = SyncScheduler::builder()
        .config(action_config(ScheduleAction::FetchOnly))
        .repos(vec![fx.local.clone()])
        .options(SchedulerOptions {
            persist_status: true,
            ..fast_options()
        })
        .clock(clock_dyn)
        .driver(Arc::new(GitFetchDriver::new()))
        .store(store.clone())
        .build()
        .expect("build scheduler");

    assert!(
        wait_until(Duration::from_secs(30), || {
            scheduler
                .update_status(&fx.local)
                .and_then(|status| status.outcome)
                .is_some()
        }),
        "scheduled fetch-only did not complete"
    );
    let status = scheduler.update_status(&fx.local).expect("update status");
    assert_eq!(status.action, ScheduleAction::FetchOnly);
    assert_eq!(status.outcome, Some(UpdateOutcome::Updated(1)));
    assert_eq!(status.last_success_at, Some(T0));
    assert_eq!(status.next_due, Some(T0 + 300_000));
    assert_eq!(
        scheduler.status(&fx.local).and_then(|s| s.outcome),
        Some(FetchOutcome::Updated)
    );

    // 远端引用更新；HEAD、本地分支、工作区完全不变；不产生 stash。
    assert_eq!(
        rev_parse(&fx.local, "refs/remotes/origin/main"),
        upstream_oid
    );
    assert_eq!(rev_parse(&fx.local, "HEAD"), initial_head);
    assert_eq!(
        git(&fx.local, &["rev-parse", "refs/heads/main"]).trim(),
        initial_head
    );
    assert_eq!(worktree_snapshot(&fx.local), dirty_worktree);
    assert!(!fx.local.join("upstream.txt").exists());
    assert_eq!(git(&fx.local, &["stash", "list"]).trim(), "");

    // 可选状态持久化：update-status.json 含 QuickSync/FetchOnly 富结果。
    assert!(wait_until(Duration::from_secs(5), || {
        store.update_status_path().exists()
    }));
    let persisted = store
        .load_update_status()
        .expect("read update status")
        .expect("update status file exists");
    assert_eq!(persisted.version, UPDATE_STATUS_VERSION);
    assert_eq!(persisted.repos.len(), 1);
    assert_eq!(persisted.repos[0].repo, fx.local);
    assert_eq!(persisted.repos[0].action, ScheduleAction::FetchOnly);
    assert_eq!(persisted.repos[0].outcome, Some(UpdateOutcome::Updated(1)));
    scheduler.stop();
}

#[test]
fn quick_sync_skips_in_progress_no_remote_and_no_upstream_without_backoff() {
    let fx = Fixture::new("update-skips");
    let local_conflict_oid =
        fx.local_commit("shared.txt", "local version\n", "local conflicting change");
    fx.upstream_commit(
        "shared.txt",
        "upstream version\n",
        "upstream conflicting change",
    );
    git(&fx.local, &["fetch", "-q", "origin"]);
    // 手动触发一个真实 rebase 冲突，留下 .git/rebase-merge 进行中状态。
    let output = Command::new("git")
        .arg("-C")
        .arg(&fx.local)
        .args(["rebase", "origin/main"])
        .output()
        .expect("spawn git rebase");
    assert!(
        !output.status.success(),
        "expected conflicting rebase fixture to fail"
    );
    assert!(fx.local.join(".git").join("rebase-merge").is_dir());
    assert!(read_file(&fx.local.join("shared.txt")).contains("<<<<<<<"));

    let no_remote = fx.root.join("no-remote");
    init_repo_with_commit(&no_remote);
    let no_remote_head = rev_parse(&no_remote, "HEAD");
    let no_remote_worktree = worktree_snapshot(&no_remote);

    let no_upstream = fx.root.join("no-upstream");
    init_repo_with_commit(&no_upstream);
    git(
        &no_upstream,
        &[
            "remote",
            "add",
            "origin",
            fx.bare.to_str().expect("utf8 bare"),
        ],
    );
    let no_upstream_head = rev_parse(&no_upstream, "HEAD");
    let no_upstream_worktree = worktree_snapshot(&no_upstream);

    let clock = Arc::new(ManualClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let scheduler = SyncScheduler::builder()
        .config(action_config(ScheduleAction::QuickSync))
        .repos(vec![
            fx.local.clone(),
            no_remote.clone(),
            no_upstream.clone(),
        ])
        .options(fast_options())
        .clock(clock_dyn)
        .driver(Arc::new(GitFetchDriver::new()))
        .build()
        .expect("build scheduler");

    assert!(
        wait_until(Duration::from_secs(30), || {
            [&fx.local, &no_remote, &no_upstream].iter().all(|repo| {
                scheduler
                    .update_status(repo)
                    .and_then(|status| status.outcome)
                    .is_some()
            })
        }),
        "skip-status repos did not complete; updates={:?}",
        scheduler.update_statuses()
    );
    let snapshots = scheduler.update_statuses();
    let find = |repo: &PathBuf| {
        snapshots
            .iter()
            .find(|status| &status.repo == repo)
            .cloned()
            .expect("status for repo")
    };
    let in_progress = find(&fx.local);
    assert_eq!(
        in_progress.outcome,
        Some(UpdateOutcome::Skipped(SkipReason::InProgress))
    );
    let no_remote_status = find(&no_remote);
    assert_eq!(
        no_remote_status.outcome,
        Some(UpdateOutcome::Skipped(SkipReason::NoRemote))
    );
    let no_upstream_status = find(&no_upstream);
    assert_eq!(
        no_upstream_status.outcome,
        Some(UpdateOutcome::Skipped(SkipReason::NoUpstream))
    );
    for status in [&in_progress, &no_remote_status, &no_upstream_status] {
        assert_eq!(status.consecutive_failures, 0, "{status:?}");
        assert_eq!(status.last_success_at, None, "{status:?}");
        assert_eq!(status.last_attempt_at, Some(T0), "{status:?}");
        assert_eq!(status.next_due, Some(T0 + 300_000), "{status:?}");
    }

    // 进行中的 rebase 未被破坏，也没有 stash。
    assert!(fx.local.join(".git").join("rebase-merge").is_dir());
    assert_eq!(
        git(&fx.local, &["rev-parse", "refs/heads/main"]).trim(),
        local_conflict_oid
    );
    assert_eq!(git(&fx.local, &["stash", "list"]).trim(), "");
    assert!(read_file(&fx.local.join("shared.txt")).contains("<<<<<<<"));
    assert_eq!(rev_parse(&no_remote, "HEAD"), no_remote_head);
    assert_eq!(worktree_snapshot(&no_remote), no_remote_worktree);
    assert_eq!(rev_parse(&no_upstream, "HEAD"), no_upstream_head);
    assert_eq!(worktree_snapshot(&no_upstream), no_upstream_worktree);
    scheduler.stop();
}

#[test]
fn quick_sync_conflict_keeps_stash_unpopped_marks_conflict_and_does_not_push() {
    let fx = Fixture::new("update-conflict");
    fx.upstream_commit("tracked.txt", "base tracked\n", "add tracked file");
    git(&fx.local, &["pull", "-q", "--ff-only", "origin", "main"]);
    let _local_oid = fx.local_commit("shared.txt", "local version\n", "local conflicting change");
    let upstream_oid = fx.upstream_commit(
        "shared.txt",
        "upstream version\n",
        "upstream conflicting change",
    );
    write_file(&fx.local, "tracked.txt", "dirty tracked\n");
    write_file(&fx.local, "notes.txt", "untracked scratch\n");

    let clock = Arc::new(ManualClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let scheduler = SyncScheduler::builder()
        .config(action_config(ScheduleAction::QuickSync))
        .repos(vec![fx.local.clone()])
        .options(fast_options())
        .clock(clock_dyn)
        .driver(Arc::new(GitFetchDriver::new()))
        .build()
        .expect("build scheduler");

    assert!(
        wait_until(Duration::from_secs(30), || {
            scheduler
                .update_status(&fx.local)
                .and_then(|status| status.outcome)
                .is_some()
        }),
        "conflicting QuickSync did not finish; update={:?}",
        scheduler.update_status(&fx.local)
    );
    let status = scheduler.update_status(&fx.local).expect("update status");
    assert_eq!(status.outcome, Some(UpdateOutcome::Conflict));
    assert_eq!(status.action, ScheduleAction::QuickSync);
    assert_eq!(status.last_attempt_at, Some(T0));
    assert_eq!(status.last_success_at, None);
    assert_eq!(status.consecutive_failures, 0);
    assert_eq!(status.next_due, Some(T0 + 300_000));

    // 冲突停止：远端未推送，rebase 仍在进行，stash 保留且未 pop。
    assert_eq!(rev_parse(&fx.bare, "refs/heads/main"), upstream_oid);
    assert!(fx.local.join(".git").join("rebase-merge").is_dir());
    assert!(read_file(&fx.local.join("shared.txt")).contains("<<<<<<<"));
    let stash_list = git(&fx.local, &["stash", "list"]);
    assert!(
        stash_list.contains("autobak:"),
        "named stash retained: {stash_list}"
    );
    assert_eq!(stash_list.lines().count(), 1, "{stash_list}");
    // 脏 tracked 改动与未跟踪文件仍在 stash 中（未 pop 回工作区）。
    assert_eq!(read_file(&fx.local.join("tracked.txt")), "base tracked\n");
    assert!(!fx.local.join("notes.txt").exists());
    match sync_state(&fx.local) {
        SyncState::Conflict { stash, rebase } => {
            assert!(stash.is_some(), "stash recorded in persisted state");
            assert_eq!(rebase, batch_engine::InProgress::RebaseMerge);
        }
        other => panic!("expected persisted Conflict state, got {other:?}"),
    }
    assert!(sync_state_path(&fx.local).exists());
    scheduler.stop();
}

struct FailingSyncDriver {
    attempts: Arc<AtomicUsize>,
}

impl QuickSyncDriver for FailingSyncDriver {
    fn quick_sync(&self, _request: &FetchRequest, _cancel: &CancelToken) -> UpdateOutcome {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        UpdateOutcome::Failed(sync_scheduler::FailureReason::network(
            "fatal: unable to access 'https://user:hunter2@example.com/repo.git': Failed to connect",
        ))
    }
}

#[test]
fn quick_sync_runtime_failure_backs_off_30s_then_2min_and_redacts_credentials() {
    let root = TempRoot::new("update-backoff");
    let repo = root.join("repo");
    let clock = Arc::new(ManualClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let scheduler = SyncScheduler::builder()
        .config(action_config(ScheduleAction::QuickSync))
        .repos(vec![repo.clone()])
        .options(fast_options())
        .clock(clock_dyn)
        .driver(Arc::new(GitFetchDriver::new()))
        .sync_driver(Arc::new(FailingSyncDriver {
            attempts: attempts.clone(),
        }))
        .build()
        .expect("build scheduler");

    assert!(wait_until(Duration::from_secs(10), || {
        scheduler
            .update_status(&repo)
            .is_some_and(|status| status.outcome.is_some())
    }));
    let status = scheduler.update_status(&repo).expect("update status");
    assert_eq!(status.consecutive_failures, 1);
    assert_eq!(status.next_due, Some(T0 + 30_000));
    match status.outcome.as_ref().expect("outcome") {
        UpdateOutcome::Failed(reason) => {
            assert_eq!(reason.kind(), FailureKind::Network);
            let text = format!("{reason} {:?}", reason.message());
            assert!(!text.contains("hunter2"), "{text}");
            assert!(!text.contains("user:"), "{text}");
        }
        other => panic!("unexpected outcome {other:?}"),
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 1);

    // 29s 后不重试；30s 到点重试，第二次失败退避 2min。
    clock.advance_ms(29_000);
    scheduler.wake();
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    clock.advance_ms(1_000);
    scheduler.wake();
    assert!(wait_until(Duration::from_secs(10), || {
        scheduler
            .update_status(&repo)
            .is_some_and(|status| status.consecutive_failures == 2)
    }));
    let status = scheduler.update_status(&repo).expect("update status");
    assert_eq!(status.next_due, Some(T0 + 30_000 + 120_000));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    scheduler.stop();
}

struct BlockingSyncDriver {
    entered: Arc<AtomicUsize>,
    cancel_observed: Arc<AtomicBool>,
}

impl QuickSyncDriver for BlockingSyncDriver {
    fn quick_sync(&self, _request: &FetchRequest, cancel: &CancelToken) -> UpdateOutcome {
        self.entered.fetch_add(1, Ordering::SeqCst);
        while !cancel.is_cancelled() {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.cancel_observed.store(true, Ordering::SeqCst);
        UpdateOutcome::Failed(sync_scheduler::FailureReason::cancelled())
    }
}

#[test]
fn stop_and_drop_cancel_inflight_quick_sync() {
    let root = TempRoot::new("update-cancel");
    let repo = root.join("repo");
    let entered = Arc::new(AtomicUsize::new(0));
    let cancel_observed = Arc::new(AtomicBool::new(false));
    {
        let clock = Arc::new(ManualClock::new(T0));
        let clock_dyn: Arc<dyn Clock> = clock.clone();
        let scheduler = SyncScheduler::builder()
            .config(action_config(ScheduleAction::QuickSync))
            .repos(vec![repo.clone()])
            .options(fast_options())
            .clock(clock_dyn)
            .driver(Arc::new(GitFetchDriver::new()))
            .sync_driver(Arc::new(BlockingSyncDriver {
                entered: entered.clone(),
                cancel_observed: cancel_observed.clone(),
            }))
            .build()
            .expect("build scheduler");
        scheduler.wake();
        assert!(wait_until(Duration::from_secs(10), || {
            entered.load(Ordering::SeqCst) >= 1
        }));
        scheduler.stop();
        assert!(scheduler.is_stopped());
        assert!(cancel_observed.load(Ordering::SeqCst));
        scheduler.stop();
    }

    // Drop 同样取消进行中的 QuickSync。
    let entered_drop = Arc::new(AtomicUsize::new(0));
    let cancel_drop = Arc::new(AtomicBool::new(false));
    {
        let clock = Arc::new(ManualClock::new(T0));
        let clock_dyn: Arc<dyn Clock> = clock.clone();
        let scheduler = SyncScheduler::builder()
            .config(action_config(ScheduleAction::QuickSync))
            .repos(vec![repo.clone()])
            .options(fast_options())
            .clock(clock_dyn)
            .driver(Arc::new(GitFetchDriver::new()))
            .sync_driver(Arc::new(BlockingSyncDriver {
                entered: entered_drop.clone(),
                cancel_observed: cancel_drop.clone(),
            }))
            .build()
            .expect("build scheduler");
        scheduler.wake();
        assert!(wait_until(Duration::from_secs(10), || {
            entered_drop.load(Ordering::SeqCst) >= 1
        }));
    }
    assert!(
        cancel_drop.load(Ordering::SeqCst),
        "Drop must cancel in-flight QuickSync"
    );
}
