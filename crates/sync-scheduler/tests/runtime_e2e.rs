//! 运行时端到端测试：真实 git + 本地 bare 远端 + 可注入时钟/驱动。
//!
//! 覆盖 issue #61 验收：
//! - 到点自动 fetch：remote-tracking ref 更新，工作区与本地分支不变；
//! - 无 remote 仓库跳过并标注 `Skipped(NoRemote)`；
//! - 同 gitdir（linked worktree）串行 + 全局并发上限；
//! - 失败退避经运行时完整链路（注入驱动）；
//! - drop / stop 取消 in-flight、计时线程退出且无残留；
//! - 可选状态 JSON 持久化与配置保存；真实 git 的 `--all --prune` 与指定 remote。

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use common::{
    Fixture, TempRoot, file_url, git, init_repo_with_commit, local_branch_refs, rev_parse,
    wait_until, worktree_snapshot,
};
use sync_scheduler::{
    CancelToken, Clock, Connectivity, FailureKind, FailureReason, FetchDriver, FetchOutcome,
    FetchRequest, FetchScheduleConfig, FetchStatus, GitFetchDriver, GlobalSchedule, Interval,
    ManualClock, ScheduleStore, SchedulerOptions, SkipReason, SyncScheduler, SystemClock,
};

const T0: i64 = 1_700_000_000_000;

fn config(interval: Interval, auto_prune: bool) -> FetchScheduleConfig {
    FetchScheduleConfig::new(GlobalSchedule {
        enabled: true,
        interval,
        auto_prune,
        remotes: Vec::new(),
        action: sync_scheduler::ScheduleAction::FetchOnly,
    })
}

fn fast_options(jump_threshold: Duration) -> SchedulerOptions {
    SchedulerOptions {
        max_concurrency: 2,
        stagger_window: Duration::ZERO,
        jump_threshold,
        poll_interval: Duration::from_millis(20),
        persist_status: false,
    }
}

fn git_succeeds(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

#[test]
fn scheduled_fetch_updates_remote_tracking_ref_and_keeps_worktree_and_local_branches() {
    let fx = Fixture::new("e2e-scheduled");
    let state = TempRoot::new("e2e-scheduled-state");
    let store = ScheduleStore::new(state.path.clone());

    let initial_head = rev_parse(&fx.local, "HEAD");
    let initial_origin_main = rev_parse(&fx.local, "refs/remotes/origin/main");
    let initial_worktree = worktree_snapshot(&fx.local);
    let initial_branches = local_branch_refs(&fx.local);
    assert_eq!(initial_head, initial_origin_main);

    // 模拟别人推送：本地尚未 fetch，remote-tracking ref 仍指向旧提交。
    let upstream_one =
        fx.upstream_commit("upstream-1.txt", "first upstream change\n", "upstream one");
    assert_ne!(upstream_one, initial_origin_main);

    let clock = Arc::new(ManualClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let observed = Arc::new(Mutex::new(Vec::<FetchStatus>::new()));
    let observed_for_cb = observed.clone();
    let options = SchedulerOptions {
        persist_status: true,
        ..fast_options(Duration::from_secs(3600))
    };
    let scheduler = SyncScheduler::builder()
        .config(config(Interval::MIN_5, false))
        .repos(vec![fx.local.clone()])
        .options(options)
        .clock(clock_dyn)
        .driver(Arc::new(GitFetchDriver::new()))
        .store(store.clone())
        .on_status(Arc::new(move |status: &FetchStatus| {
            observed_for_cb
                .lock()
                .expect("status callback mutex")
                .push(status.clone());
        }))
        .build()
        .expect("build scheduler");

    // 初始 due = T0（单仓 stagger 0）：计时线程自动派发，不需要 wake。
    assert!(
        wait_until(Duration::from_secs(20), || {
            scheduler
                .status(&fx.local)
                .and_then(|status| status.outcome)
                .is_some()
        }),
        "scheduled fetch did not complete; status={:?}",
        scheduler.status(&fx.local)
    );
    let status = scheduler.status(&fx.local).expect("status");
    assert_eq!(status.outcome, Some(FetchOutcome::Updated));
    assert_eq!(status.last_attempt_at, Some(T0));
    assert_eq!(status.last_success_at, Some(T0));
    assert_eq!(status.consecutive_failures, 0);
    assert_eq!(status.next_due, Some(T0 + 300_000));

    // 远端引用更新；工作区、本地分支、HEAD 均不变。
    assert_eq!(
        rev_parse(&fx.local, "refs/remotes/origin/main"),
        upstream_one
    );
    assert_eq!(rev_parse(&fx.local, "HEAD"), initial_head);
    assert_eq!(local_branch_refs(&fx.local), initial_branches);
    assert_eq!(worktree_snapshot(&fx.local), initial_worktree);
    assert!(!fx.local.join("upstream-1.txt").exists());
    assert!(
        git(&fx.local, &["status", "--porcelain"]).trim().is_empty(),
        "fetch must not dirty the worktree"
    );

    // 可选状态 JSON：落盘且含 Updated 结果。
    let persisted = store
        .load_status()
        .expect("read status file")
        .expect("status file exists");
    assert_eq!(persisted.repos.len(), 1);
    assert_eq!(persisted.repos[0].repo, fx.local);
    assert_eq!(persisted.repos[0].outcome, Some(FetchOutcome::Updated));

    // 第二轮：先确认未到周期不 fetch，到点自动 fetch 新提交。
    let upstream_two =
        fx.upstream_commit("upstream-2.txt", "second upstream change\n", "upstream two");
    clock.advance_ms(4 * 60 * 1000); // T0 + 4min，未到 5min 周期
    scheduler.wake();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        scheduler.status(&fx.local).expect("status").last_attempt_at,
        Some(T0),
        "must not fetch before next_due"
    );
    assert_eq!(
        rev_parse(&fx.local, "refs/remotes/origin/main"),
        upstream_one
    );

    clock.advance_ms(60 * 1000); // T0 + 5min = next_due
    scheduler.wake();
    assert!(
        wait_until(Duration::from_secs(20), || {
            scheduler
                .status(&fx.local)
                .is_some_and(|status| status.last_success_at == Some(T0 + 300_000))
        }),
        "scheduled fetch did not fire at next_due; status={:?}",
        scheduler.status(&fx.local)
    );
    let status = scheduler.status(&fx.local).expect("status");
    assert_eq!(status.outcome, Some(FetchOutcome::Updated));
    assert_eq!(status.next_due, Some(T0 + 600_000));
    assert_eq!(
        rev_parse(&fx.local, "refs/remotes/origin/main"),
        upstream_two
    );
    assert_eq!(rev_parse(&fx.local, "HEAD"), initial_head);
    assert_eq!(local_branch_refs(&fx.local), initial_branches);
    assert_eq!(worktree_snapshot(&fx.local), initial_worktree);
    assert!(!observed.lock().expect("observed").is_empty());

    scheduler.stop();
    assert!(scheduler.is_stopped());
    scheduler.stop(); // 幂等
}

#[test]
fn no_remote_repo_is_skipped_without_backoff_or_status_file_when_disabled() {
    let root = TempRoot::new("e2e-no-remote");
    let repo = root.join("repo");
    init_repo_with_commit(&repo);
    let worktree = worktree_snapshot(&repo);
    let branches = local_branch_refs(&repo);
    let head = rev_parse(&repo, "HEAD");

    let state = TempRoot::new("e2e-no-remote-state");
    let store = ScheduleStore::new(state.path.clone());
    let clock = Arc::new(ManualClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let scheduler = SyncScheduler::builder()
        .config(config(Interval::MIN_5, false))
        .repos(vec![repo.clone()])
        .options(fast_options(Duration::from_secs(3600)))
        .clock(clock_dyn)
        .driver(Arc::new(GitFetchDriver::new()))
        .store(store.clone())
        .build()
        .expect("build scheduler");

    assert!(
        wait_until(Duration::from_secs(20), || {
            scheduler
                .status(&repo)
                .and_then(|status| status.outcome)
                .is_some()
        }),
        "no-remote repo did not reach a skipped status; status={:?}",
        scheduler.status(&repo)
    );
    let status = scheduler.status(&repo).expect("status");
    assert_eq!(
        status.outcome,
        Some(FetchOutcome::Skipped(SkipReason::NoRemote))
    );
    assert_eq!(status.consecutive_failures, 0);
    assert_eq!(status.last_attempt_at, Some(T0));
    assert_eq!(status.last_success_at, None);
    assert_eq!(status.next_due, Some(T0 + 300_000));
    assert_eq!(rev_parse(&repo, "HEAD"), head);
    assert_eq!(local_branch_refs(&repo), branches);
    assert_eq!(worktree_snapshot(&repo), worktree);
    assert!(
        !store.status_path().exists(),
        "persist_status defaults to false; status file must not be written"
    );
    scheduler.stop();
}

/// 注入驱动：记录并发与每 gitdir 并发，可阻塞直到释放。
#[derive(Default)]
struct ProbeInner {
    active_total: usize,
    max_total: usize,
    active_by_gitdir: HashMap<String, usize>,
    max_by_gitdir: HashMap<String, usize>,
    calls: Vec<PathBuf>,
    release: bool,
}

#[derive(Default)]
struct ProbeState {
    inner: Mutex<ProbeInner>,
    cv: Condvar,
}

struct ProbeDriver {
    state: Arc<ProbeState>,
    cancel_observed: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
}

impl FetchDriver for ProbeDriver {
    fn fetch(&self, request: &FetchRequest, cancel: &CancelToken) -> FetchOutcome {
        let lock_key = sync_scheduler::resolve_repo_layout(&request.repo).lock_key;
        {
            let mut inner = self.state.inner.lock().expect("probe mutex");
            inner.calls.push(request.repo.clone());
            inner.active_total += 1;
            inner.max_total = inner.max_total.max(inner.active_total);
            let active_for_gitdir = {
                let entry = inner.active_by_gitdir.entry(lock_key.clone()).or_insert(0);
                *entry += 1;
                *entry
            };
            let max_entry = inner.max_by_gitdir.entry(lock_key.clone()).or_insert(0);
            *max_entry = (*max_entry).max(active_for_gitdir);
            self.active.fetch_add(1, Ordering::SeqCst);
            self.state.cv.notify_all();
            while !inner.release && !cancel.is_cancelled() {
                let (guard, _) = self
                    .state
                    .cv
                    .wait_timeout(inner, Duration::from_millis(10))
                    .expect("probe wait");
                inner = guard;
            }
        }
        if cancel.is_cancelled() {
            self.cancel_observed.store(true, Ordering::SeqCst);
            self.active.fetch_sub(1, Ordering::SeqCst);
            let mut inner = self.state.inner.lock().expect("probe mutex");
            inner.active_total -= 1;
            inner
                .active_by_gitdir
                .entry(lock_key.clone())
                .and_modify(|count| *count -= 1);
            self.state.cv.notify_all();
            return FetchOutcome::Failed(FailureReason::cancelled());
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        let mut inner = self.state.inner.lock().expect("probe mutex");
        inner.active_total -= 1;
        inner
            .active_by_gitdir
            .entry(lock_key)
            .and_modify(|count| *count -= 1);
        self.state.cv.notify_all();
        FetchOutcome::Updated
    }
}

#[test]
fn runtime_serializes_same_gitdir_worktrees_and_caps_global_concurrency() {
    let root = TempRoot::new("e2e-concurrency");
    let main = root.join("a-main");
    let wt = root.join("b-wt");
    let other = root.join("c-other");
    init_repo_with_commit(&main);
    init_repo_with_commit(&other);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            wt.to_str().expect("utf8 worktree path"),
        ],
    );

    let probe = Arc::new(ProbeState::default());
    let cancel_observed = Arc::new(AtomicBool::new(false));
    let active = Arc::new(AtomicUsize::new(0));
    let driver = Arc::new(ProbeDriver {
        state: probe.clone(),
        cancel_observed: cancel_observed.clone(),
        active: active.clone(),
    });
    let clock = Arc::new(ManualClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let options = SchedulerOptions {
        max_concurrency: 2,
        stagger_window: Duration::ZERO,
        jump_threshold: Duration::from_secs(3600),
        poll_interval: Duration::from_millis(20),
        persist_status: false,
    };
    let scheduler = SyncScheduler::builder()
        .config(config(Interval::MIN_5, false))
        .repos(vec![main.clone(), wt.clone(), other.clone()])
        .options(options)
        .clock(clock_dyn)
        .driver(driver)
        .build()
        .expect("build scheduler");
    scheduler.wake();

    // 首轮：并发 2，工作树与主仓同 gitdir 只能运行其中一个。
    let blocked = wait_until(Duration::from_secs(10), || {
        let inner = probe.inner.lock().expect("probe mutex");
        inner.calls.len() == 2 && inner.active_total == 2
    });
    assert!(
        blocked,
        "expected exactly two blocked fetch calls; state={:?}",
        {
            let inner = probe.inner.lock().expect("probe mutex");
            (inner.calls.clone(), inner.active_total)
        }
    );
    {
        let inner = probe.inner.lock().expect("probe mutex");
        assert_eq!(inner.max_total, 2);
        let main_layout = sync_scheduler::resolve_repo_layout(&main);
        let wt_layout = sync_scheduler::resolve_repo_layout(&wt);
        assert_eq!(main_layout.lock_key, wt_layout.lock_key);
        let main_active = inner
            .active_by_gitdir
            .get(&main_layout.lock_key)
            .copied()
            .unwrap_or(0);
        assert_eq!(
            main_active, 1,
            "main and linked worktree must never run concurrently"
        );
        let calls = inner.calls.clone();
        assert!(calls.contains(&main) || calls.contains(&wt));
        assert!(calls.contains(&other));
        assert_eq!(
            calls.iter().filter(|path| *path == &wt).count()
                + calls.iter().filter(|path| *path == &main).count(),
            1
        );
    }

    // 释放阻塞：其余仓库随后完成，任何时刻同 gitdir 并发不超过 1、全局不超过 2。
    {
        let mut inner = probe.inner.lock().expect("probe mutex");
        inner.release = true;
        probe.cv.notify_all();
    }
    assert!(
        wait_until(Duration::from_secs(10), || {
            [&main, &wt, &other].iter().all(|repo| {
                scheduler
                    .status(repo)
                    .is_some_and(|status| status.outcome == Some(FetchOutcome::Updated))
            })
        }),
        "all repos should finish; statuses={:?}",
        scheduler.statuses()
    );
    {
        let inner = probe.inner.lock().expect("probe mutex");
        assert!(
            inner.max_total <= 2,
            "global concurrency exceeded: {}",
            inner.max_total
        );
        assert!(
            inner.max_by_gitdir.values().all(|max| *max <= 1),
            "same gitdir ran concurrently: {:?}",
            inner.max_by_gitdir
        );
        for repo in [&main, &wt, &other] {
            assert_eq!(inner.calls.iter().filter(|path| *path == repo).count(), 1);
        }
    }
    assert!(active.load(Ordering::SeqCst) == 0);
    assert!(!cancel_observed.load(Ordering::SeqCst));
    scheduler.stop();
}

/// 总是失败（带 URL 凭据，用于断言脱敏）的注入驱动。
struct FailingDriver {
    attempts: Arc<AtomicUsize>,
}

impl FetchDriver for FailingDriver {
    fn fetch(&self, _request: &FetchRequest, _cancel: &CancelToken) -> FetchOutcome {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        FetchOutcome::Failed(FailureReason::network(
            "fatal: unable to access 'https://user:hunter2@example.com/repo.git': Failed to connect",
        ))
    }
}

struct FlagConnectivity(Arc<AtomicBool>);

impl Connectivity for FlagConnectivity {
    fn is_online(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

struct CountingSuccessDriver {
    attempts: Arc<AtomicUsize>,
}

impl FetchDriver for CountingSuccessDriver {
    fn fetch(&self, _request: &FetchRequest, _cancel: &CancelToken) -> FetchOutcome {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        FetchOutcome::Updated
    }
}

#[test]
fn runtime_offline_connectivity_skips_without_calling_driver_then_recovers() {
    let root = TempRoot::new("e2e-offline");
    let repo = root.join("repo");
    let clock = Arc::new(ManualClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let online = Arc::new(AtomicBool::new(false));
    let scheduler = SyncScheduler::builder()
        .config(config(Interval::MIN_5, false))
        .repos(vec![repo.clone()])
        .options(fast_options(Duration::from_secs(3600)))
        .clock(clock_dyn)
        .driver(Arc::new(CountingSuccessDriver {
            attempts: attempts.clone(),
        }))
        .connectivity(Arc::new(FlagConnectivity(online.clone())))
        .build()
        .expect("build scheduler");

    assert!(wait_until(Duration::from_secs(10), || {
        scheduler
            .status(&repo)
            .is_some_and(|status| status.outcome.is_some())
    }));
    let status = scheduler.status(&repo).expect("status");
    assert_eq!(
        status.outcome,
        Some(FetchOutcome::Skipped(SkipReason::Offline))
    );
    assert_eq!(status.consecutive_failures, 1);
    assert_eq!(status.next_due, Some(T0 + 30_000));
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        0,
        "offline must not call driver"
    );

    online.store(true, Ordering::SeqCst);
    clock.advance_ms(30_000);
    scheduler.wake();
    assert!(wait_until(Duration::from_secs(10), || {
        scheduler
            .status(&repo)
            .is_some_and(|status| status.outcome == Some(FetchOutcome::Updated))
    }));
    let status = scheduler.status(&repo).expect("status");
    assert_eq!(status.consecutive_failures, 0);
    assert_eq!(status.last_success_at, Some(T0 + 30_000));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    scheduler.stop();
}

#[test]
fn runtime_network_failure_backs_off_30s_then_2min_and_redacts_credentials() {
    let root = TempRoot::new("e2e-backoff");
    let repo = root.join("repo");
    let clock = Arc::new(ManualClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let scheduler = SyncScheduler::builder()
        .config(config(Interval::MIN_5, false))
        .repos(vec![repo.clone()])
        .options(fast_options(Duration::from_secs(3600)))
        .clock(clock_dyn)
        .driver(Arc::new(FailingDriver {
            attempts: attempts.clone(),
        }))
        .build()
        .expect("build scheduler");

    assert!(wait_until(Duration::from_secs(10), || {
        scheduler
            .status(&repo)
            .is_some_and(|status| status.outcome.is_some())
    }));
    let status = scheduler.status(&repo).expect("status");
    assert_eq!(status.consecutive_failures, 1);
    assert_eq!(status.next_due, Some(T0 + 30_000));
    assert_eq!(status.last_attempt_at, Some(T0));
    match status.outcome.as_ref().expect("outcome") {
        FetchOutcome::Failed(reason) => {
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
            .status(&repo)
            .is_some_and(|status| status.consecutive_failures == 2)
    }));
    let status = scheduler.status(&repo).expect("status");
    assert_eq!(status.next_due, Some(T0 + 30_000 + 120_000));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    scheduler.stop();
}

struct CountingClock {
    inner: ManualClock,
    calls: AtomicUsize,
}

impl CountingClock {
    fn new(now_ms: i64) -> Self {
        Self {
            inner: ManualClock::new(now_ms),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Clock for CountingClock {
    fn now_ms(&self) -> i64 {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.now_ms()
    }
}

/// 阻塞直到取消的驱动（用于验证 stop / drop 取消与线程回收）。
struct BlockingDriver {
    entered: Arc<AtomicUsize>,
    cancel_observed: Arc<AtomicBool>,
}

impl FetchDriver for BlockingDriver {
    fn fetch(&self, _request: &FetchRequest, cancel: &CancelToken) -> FetchOutcome {
        self.entered.fetch_add(1, Ordering::SeqCst);
        while !cancel.is_cancelled() {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.cancel_observed.store(true, Ordering::SeqCst);
        FetchOutcome::Failed(FailureReason::cancelled())
    }
}

#[test]
fn stop_cancels_inflight_fetch_and_is_idempotent() {
    let root = TempRoot::new("e2e-stop");
    let repo = root.join("repo");
    let clock = Arc::new(CountingClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let entered = Arc::new(AtomicUsize::new(0));
    let cancel_observed = Arc::new(AtomicBool::new(false));
    let scheduler = SyncScheduler::builder()
        .config(config(Interval::MIN_5, false))
        .repos(vec![repo.clone()])
        .options(fast_options(Duration::from_secs(3600)))
        .clock(clock_dyn)
        .driver(Arc::new(BlockingDriver {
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
    assert!(
        cancel_observed.load(Ordering::SeqCst),
        "stop must cancel in-flight fetch via CancelToken"
    );
    // stop 返回后计时线程已 join：不再调用时钟。
    let calls_after_stop = clock.calls();
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        clock.calls(),
        calls_after_stop,
        "timer thread must exit before stop() returns"
    );
    scheduler.stop(); // 幂等
    assert!(
        scheduler
            .set_config(config(Interval::MIN_5, false))
            .is_err()
    );
}

#[test]
fn drop_cancels_inflight_and_leaves_no_timer_thread() {
    let root = TempRoot::new("e2e-drop");
    let repo = root.join("repo");
    let clock = Arc::new(CountingClock::new(T0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let entered = Arc::new(AtomicUsize::new(0));
    let cancel_observed = Arc::new(AtomicBool::new(false));
    {
        let scheduler = SyncScheduler::builder()
            .config(config(Interval::MIN_5, false))
            .repos(vec![repo.clone()])
            .options(fast_options(Duration::from_secs(3600)))
            .clock(clock_dyn)
            .driver(Arc::new(BlockingDriver {
                entered: entered.clone(),
                cancel_observed: cancel_observed.clone(),
            }))
            .build()
            .expect("build scheduler");
        scheduler.wake();
        assert!(wait_until(Duration::from_secs(10), || {
            entered.load(Ordering::SeqCst) >= 1
        }));
        drop(scheduler);
    }
    assert!(
        cancel_observed.load(Ordering::SeqCst),
        "Drop must cancel in-flight fetch"
    );
    let calls_after_drop = clock.calls();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        clock.calls(),
        calls_after_drop,
        "timer thread must have exited when Drop returns"
    );
}

#[test]
fn set_config_persists_to_store_and_scheduler_uses_system_clock_default() {
    let state = TempRoot::new("e2e-config-store");
    let store = ScheduleStore::new(state.path.clone());
    let scheduler = SyncScheduler::builder()
        .config(FetchScheduleConfig::default())
        .repos(Vec::new())
        .options(SchedulerOptions {
            max_concurrency: 1,
            stagger_window: Duration::ZERO,
            jump_threshold: Duration::from_secs(30),
            poll_interval: Duration::from_millis(20),
            persist_status: false,
        })
        .clock(Arc::new(SystemClock))
        .store(store.clone())
        .build()
        .expect("build scheduler");
    let mut updated = config(Interval::MIN_30, true);
    updated.global.remotes = vec!["origin".into()];
    scheduler.set_config(updated.clone()).expect("set config");
    assert!(store.config_path().exists());
    let loaded = store.load();
    assert!(loaded.issue.is_none());
    assert_eq!(loaded.config, updated);
    assert_eq!(scheduler.config(), updated);
    assert!(scheduler.status_path().is_some());
    // 默认 SystemClock 可读（非零 Unix epoch 毫秒）。
    assert!(scheduler.statuses().is_empty());
    scheduler.stop();
}

#[test]
fn git_driver_fetches_all_remotes_prunes_and_honors_remote_filter() {
    let fx = Fixture::new("driver-all-prune");
    let initial_head = rev_parse(&fx.local, "HEAD");
    let initial_worktree = worktree_snapshot(&fx.local);
    let initial_branches = local_branch_refs(&fx.local);

    // 上游创建并推送一个分支；空请求 remotes = 全部 remote（--all）。
    git(&fx.seed, &["branch", "gone"]);
    git(&fx.seed, &["push", "-q", "origin", "gone"]);
    let driver = GitFetchDriver::new().with_timeout(Some(Duration::from_secs(30)));
    let cancel = CancelToken::new();
    let request = FetchRequest {
        repo: fx.local.clone(),
        gitdir: fx.local.join(".git"),
        auto_prune: true,
        remotes: Vec::new(),
    };
    let outcome = driver.fetch(&request, &cancel);
    assert_eq!(outcome, FetchOutcome::Updated);
    assert!(git_succeeds(
        &fx.local,
        &["rev-parse", "--verify", "refs/remotes/origin/gone"]
    ));

    // 上游删除分支；auto_prune=true 的下一次 fetch 移除 stale remote-tracking ref。
    git(&fx.seed, &["push", "-q", "origin", "--delete", "gone"]);
    let outcome = driver.fetch(&request, &cancel);
    assert_eq!(outcome, FetchOutcome::Updated);
    assert!(!git_succeeds(
        &fx.local,
        &["rev-parse", "--verify", "refs/remotes/origin/gone"]
    ));
    assert_eq!(rev_parse(&fx.local, "HEAD"), initial_head);
    assert_eq!(local_branch_refs(&fx.local), initial_branches);
    assert_eq!(worktree_snapshot(&fx.local), initial_worktree);

    // 按配置仅 fetch 指定 remote。
    let upstream = fx.upstream_commit(
        "specific.txt",
        "specific remote\n",
        "specific remote commit",
    );
    let specific_request = FetchRequest {
        repo: fx.local.clone(),
        gitdir: fx.local.join(".git"),
        auto_prune: false,
        remotes: vec!["origin".into()],
    };
    let outcome = driver.fetch(&specific_request, &cancel);
    assert_eq!(outcome, FetchOutcome::Updated);
    assert_eq!(rev_parse(&fx.local, "refs/remotes/origin/main"), upstream);
    let outcome = driver.fetch(&specific_request, &cancel);
    assert_eq!(outcome, FetchOutcome::UpToDate);

    // 指定不存在的 remote：与无 remote 同样标注跳过。
    let missing = FetchRequest {
        remotes: vec!["does-not-exist".into()],
        ..specific_request
    };
    assert_eq!(
        driver.fetch(&missing, &cancel),
        FetchOutcome::Skipped(SkipReason::NoRemote)
    );
    assert_eq!(rev_parse(&fx.local, "HEAD"), initial_head);
    assert_eq!(local_branch_refs(&fx.local), initial_branches);
    assert_eq!(worktree_snapshot(&fx.local), initial_worktree);

    // 多 remote 场景（--all）：验证本地 bare 第二远端与指定 remote 列表。
    let second_bare = fx.root.join("second.git");
    std::fs::create_dir_all(&second_bare).expect("second bare dir");
    git(&second_bare, &["init", "--bare", "-q", "-b", "main"]);
    let second_seed = fx.root.join("second-seed");
    init_repo_with_commit(&second_seed);
    git(
        &second_seed,
        &[
            "remote",
            "add",
            "origin",
            second_bare.to_str().expect("utf8"),
        ],
    );
    git(&second_seed, &["push", "-q", "-u", "origin", "main"]);
    let second_head = rev_parse(&second_seed, "HEAD");
    git(
        &fx.local,
        &["remote", "add", "second", &file_url(&second_bare)],
    );
    let all_request = FetchRequest {
        repo: fx.local.clone(),
        gitdir: fx.local.join(".git"),
        auto_prune: true,
        remotes: Vec::new(),
    };
    let outcome = driver.fetch(&all_request, &cancel);
    assert_eq!(outcome, FetchOutcome::Updated);
    assert_eq!(
        rev_parse(&fx.local, "refs/remotes/second/main"),
        second_head
    );
    // 只 fetch origin 时不再碰 second。
    let second_seed_head = rev_parse(&second_seed, "HEAD");
    write_commit(&second_seed, "second2.txt", "second change\n", "second two");
    git(&second_seed, &["push", "-q", "origin", "main"]);
    let pushed_second = rev_parse(&second_seed, "HEAD");
    assert_ne!(second_seed_head, pushed_second);
    let origin_only = FetchRequest {
        remotes: vec!["origin".into()],
        ..all_request.clone()
    };
    let _ = driver.fetch(&origin_only, &cancel);
    assert_eq!(
        rev_parse(&fx.local, "refs/remotes/second/main"),
        second_head,
        "specified remote fetch must not touch the other remote"
    );
}

fn write_commit(repo: &Path, file: &str, content: &str, message: &str) -> String {
    common::write_file(repo, file, content);
    common::commit_all(repo, message)
}
