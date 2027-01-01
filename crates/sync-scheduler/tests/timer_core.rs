//! 可注入时钟的调度核测试（issue #61 验收：间隔调度顺序、stagger、无
//! remote 跳过、失败退避 30s→2min→5min、成功重置、时钟跳跃不风暴、离线、
//! 每 gitdir 串行与全局并发上限）。全部通过手动时间戳驱动 `ScheduleCore`，
//! 不真实等待。

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{TempRoot, git, init_repo_with_commit};
use sync_scheduler::{
    DispatchTask, FailureReason, FetchOutcome, FetchScheduleConfig, FetchStatus, GlobalSchedule,
    Interval, RepoOverride, ScheduleAction, ScheduleCore, SchedulerOptions, SkipReason, TickResult,
    UpdateOutcome, backoff_ms_for_failures, resolve_repo_layout,
};

const T0: i64 = 1_700_000_000_000;

fn config_with_interval(interval: Interval) -> FetchScheduleConfig {
    FetchScheduleConfig::new(GlobalSchedule {
        enabled: true,
        interval,
        auto_prune: false,
        remotes: Vec::new(),
        action: sync_scheduler::ScheduleAction::FetchOnly,
    })
}

fn options(stagger_window: Duration, max_concurrency: usize) -> SchedulerOptions {
    SchedulerOptions {
        max_concurrency,
        stagger_window,
        jump_threshold: Duration::from_secs(30),
        poll_interval: Duration::from_millis(1000),
        persist_status: false,
    }
}

struct Rig {
    core: ScheduleCore,
    now: i64,
}

impl Rig {
    fn new(core: ScheduleCore, start: i64) -> Self {
        Self { core, now: start }
    }

    fn tick(&mut self, online: bool) -> TickResult {
        self.core.tick(self.now, online)
    }

    /// 直接跳到 `now + delta` 后只 tick 一次（用于模拟休眠/时钟跳跃或
    /// 精确命中到期点；delta 小于 jump_threshold 时等同正常推进）。
    fn jump_tick(&mut self, delta_ms: i64, online: bool) -> TickResult {
        self.now += delta_ms;
        self.core.tick(self.now, online)
    }

    /// 以 1s 步长推进（小于 jump_threshold = 30s，不触发跳跃检测）。
    fn advance(&mut self, delta_ms: i64, online: bool) -> Vec<DispatchTask> {
        let target = self.now + delta_ms;
        let mut dispatches = Vec::new();
        while self.now < target {
            let step = (target - self.now).min(1000);
            self.now += step;
            let tick = self.core.tick(self.now, online);
            dispatches.extend(tick.dispatches);
        }
        dispatches
    }

    fn complete(&mut self, task: &DispatchTask, outcome: FetchOutcome) -> FetchStatus {
        self.core
            .complete(task.attempt_id, outcome, self.now)
            .expect("attempt id still in flight")
    }

    fn status(&self, repo: &Path) -> FetchStatus {
        self.core.status_for(repo).expect("status for repo")
    }
}

#[test]
fn interval_scheduling_order_and_next_grid() {
    let root = TempRoot::new("core-interval");
    let repos = vec![root.join("a"), root.join("b"), root.join("c")];
    let interval = Interval::MIN_5;
    let core = ScheduleCore::new(
        config_with_interval(interval),
        options(Duration::from_secs(30), 4),
        &repos,
        T0,
    );
    let mut rig = Rig::new(core, T0);

    // stagger 30s / 3 repos = 0s, 10s, 20s。
    let initial: Vec<i64> = repos
        .iter()
        .map(|repo| rig.status(repo).next_due.expect("due") - T0)
        .collect();
    assert_eq!(initial, vec![0, 10_000, 20_000]);
    assert_eq!(rig.core.next_wake_ms(T0), Some(T0));

    // 0s: 只派发 a。
    let tick0 = rig.tick(true);
    assert_eq!(tick0.dispatches.len(), 1);
    assert_eq!(tick0.dispatches[0].repo, repos[0]);
    assert_eq!(
        rig.core.next_wake_ms(T0),
        None,
        "in-flight repo blocks wake hint"
    );
    let status = rig.complete(&tick0.dispatches[0], FetchOutcome::Updated);
    assert_eq!(status.outcome, Some(FetchOutcome::Updated));
    assert_eq!(status.last_attempt_at, Some(T0));
    assert_eq!(status.last_success_at, Some(T0));
    assert_eq!(status.next_due, Some(T0 + 300_000));
    // 下一个唤醒点是 b 的 10s 到期（a 的下一周期是 300s）。
    assert_eq!(rig.core.next_wake_ms(T0), Some(T0 + 10_000));

    // 9s 内无 due；10s 派发 b；20s 派发 c。
    assert!(rig.advance(9_000, true).is_empty());
    let b_tasks = rig.advance(1_000, true);
    assert_eq!(b_tasks.len(), 1);
    assert_eq!(b_tasks[0].repo, repos[1]);
    let status_b = rig.complete(&b_tasks[0], FetchOutcome::UpToDate);
    assert_eq!(status_b.outcome, Some(FetchOutcome::UpToDate));
    assert_eq!(status_b.last_success_at, Some(T0 + 10_000));
    assert_eq!(status_b.next_due, Some(T0 + 310_000));

    assert!(rig.advance(9_000, true).is_empty());
    let c_tasks = rig.advance(1_000, true);
    assert_eq!(c_tasks.len(), 1);
    assert_eq!(c_tasks[0].repo, repos[2]);
    let status_c = rig.complete(&c_tasks[0], FetchOutcome::Updated);
    assert_eq!(status_c.next_due, Some(T0 + 320_000));

    // 下一轮网格：a 在 300s，b 在 310s，c 在 320s，保持错峰。
    assert!(rig.advance(279_000, true).is_empty());
    let next_a = rig.advance(1_000, true);
    assert_eq!(next_a.len(), 1);
    assert_eq!(next_a[0].repo, repos[0]);
    rig.complete(&next_a[0], FetchOutcome::UpToDate);
    assert!(rig.advance(9_000, true).is_empty());
    let next_b = rig.advance(1_000, true);
    assert_eq!(next_b.len(), 1);
    assert_eq!(next_b[0].repo, repos[1]);
    rig.complete(&next_b[0], FetchOutcome::UpToDate);
    assert!(rig.advance(9_000, true).is_empty());
    let next_c = rig.advance(1_000, true);
    assert_eq!(next_c.len(), 1);
    assert_eq!(next_c[0].repo, repos[2]);
    rig.complete(&next_c[0], FetchOutcome::UpToDate);
}

#[test]
fn stagger_distribution_is_even_and_clamped_to_interval() {
    let root = TempRoot::new("core-stagger");
    let repos: Vec<PathBuf> = (0..4).map(|i| root.join(format!("repo-{i}"))).collect();

    // 30s 窗口 / 4 仓库 → 0, 7.5s, 15s, 22.5s。
    let core = ScheduleCore::new(
        config_with_interval(Interval::MIN_5),
        options(Duration::from_secs(30), 4),
        &repos,
        T0,
    );
    let offsets: Vec<i64> = repos
        .iter()
        .map(|repo| {
            core.status_for(repo)
                .expect("status")
                .next_due
                .expect("due")
                - T0
        })
        .collect();
    assert_eq!(offsets, vec![0, 7_500, 15_000, 22_500]);
    assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(*offsets.last().expect("last") < 30_000);

    // 自定义间隔 10s 小于 60s 窗口：窗口被夹到间隔内，错峰不超过一个周期。
    let core = ScheduleCore::new(
        config_with_interval(Interval::from_seconds(10).expect("interval")),
        options(Duration::from_secs(60), 4),
        &repos,
        T0,
    );
    let offsets: Vec<i64> = repos
        .iter()
        .map(|repo| {
            core.status_for(repo)
                .expect("status")
                .next_due
                .expect("due")
                - T0
        })
        .collect();
    assert_eq!(offsets, vec![0, 2_500, 5_000, 7_500]);
    assert!(*offsets.last().expect("last") < 10_000);

    // 窗口为 0：全部同一时刻到期，由并发上限约束同时派发数量。
    let mut core = ScheduleCore::new(
        config_with_interval(Interval::MIN_5),
        options(Duration::ZERO, 2),
        &repos,
        T0,
    );
    let tick = core.tick(T0, true);
    assert_eq!(tick.dispatches.len(), 2);
    for offset in core.statuses() {
        assert_eq!(offset.next_due, Some(T0));
    }
}

#[test]
fn no_remote_skip_is_not_backed_off() {
    let root = TempRoot::new("core-no-remote");
    let repo = root.join("lonely");
    let repos = vec![repo.clone()];
    let core = ScheduleCore::new(
        config_with_interval(Interval::MIN_5),
        options(Duration::from_secs(30), 4),
        &repos,
        T0,
    );
    let mut rig = Rig::new(core, T0);
    let tick = rig.tick(true);
    assert_eq!(tick.dispatches.len(), 1);
    let status = rig.complete(
        &tick.dispatches[0],
        FetchOutcome::Skipped(SkipReason::NoRemote),
    );
    assert_eq!(
        status.outcome,
        Some(FetchOutcome::Skipped(SkipReason::NoRemote))
    );
    assert_eq!(status.consecutive_failures, 0);
    assert_eq!(status.last_success_at, None);
    assert_eq!(status.next_due, Some(T0 + 300_000));

    // 下一个正常间隔再次探测，而不是 30s 退避。
    assert!(rig.advance(29_000, true).is_empty());
    assert!(rig.advance(270_000, true).is_empty());
    let again = rig.advance(1_000, true);
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].repo, repo);
}

#[test]
fn failure_backoff_sequence_caps_and_resets_on_success() {
    assert_eq!(backoff_ms_for_failures(1), 30_000);
    assert_eq!(backoff_ms_for_failures(2), 120_000);
    assert_eq!(backoff_ms_for_failures(3), 300_000);
    assert_eq!(backoff_ms_for_failures(4), 300_000);
    assert_eq!(backoff_ms_for_failures(99), 300_000);

    let root = TempRoot::new("core-backoff");
    let repo = root.join("repo");
    let repos = vec![repo.clone()];
    let core = ScheduleCore::new(
        config_with_interval(Interval::MIN_5),
        options(Duration::ZERO, 4),
        &repos,
        T0,
    );
    let mut rig = Rig::new(core, T0);
    let fail = || {
        FetchOutcome::Failed(FailureReason::network(
            "fatal: unable to access 'https://user:secret@example.com/r.git': Failed to connect",
        ))
    };

    // 第 1 次失败：30s。
    let first = rig.tick(true).dispatches;
    assert_eq!(first.len(), 1);
    let status = rig.complete(&first[0], fail());
    assert_eq!(status.consecutive_failures, 1);
    assert_eq!(status.next_due, Some(T0 + 30_000));
    let message = match status.outcome.as_ref().expect("outcome") {
        FetchOutcome::Failed(reason) => format!("{reason} {:?}", reason.message()),
        other => panic!("unexpected {other:?}"),
    };
    assert!(!message.contains("secret"), "{message}");
    assert!(!message.contains("user:"), "{message}");
    assert!(message.contains("***@example.com"), "{message}");

    // 29s 未到；30s 第 2 次失败：+2min。
    assert!(rig.advance(29_000, true).is_empty());
    let second = rig.advance(1_000, true);
    assert_eq!(second.len(), 1);
    let status = rig.complete(&second[0], fail());
    assert_eq!(status.consecutive_failures, 2);
    assert_eq!(status.next_due, Some(T0 + 30_000 + 120_000));

    // +2min 第 3 次失败：+5min。
    assert!(rig.advance(119_000, true).is_empty());
    let third = rig.advance(1_000, true);
    assert_eq!(third.len(), 1);
    let status = rig.complete(&third[0], fail());
    assert_eq!(status.consecutive_failures, 3);
    assert_eq!(status.next_due, Some(T0 + 150_000 + 300_000));

    // +5min 第 4 次失败：仍封顶 5min。
    assert!(rig.advance(299_000, true).is_empty());
    let fourth = rig.advance(1_000, true);
    assert_eq!(fourth.len(), 1);
    let status = rig.complete(&fourth[0], fail());
    assert_eq!(status.consecutive_failures, 4);
    assert_eq!(status.next_due, Some(T0 + 450_000 + 300_000));

    // 成功重置退避与连续失败计数，回到正常间隔网格（anchor=T0, 300s grid）。
    assert!(rig.advance(299_000, true).is_empty());
    let fifth = rig.advance(1_000, true);
    assert_eq!(fifth.len(), 1);
    let status = rig.complete(&fifth[0], FetchOutcome::Updated);
    assert_eq!(status.consecutive_failures, 0);
    assert_eq!(status.last_success_at, Some(T0 + 750_000));
    assert_eq!(status.next_due, Some(T0 + 900_000));

    // 下一次失败重新从 30s 起步。
    assert!(rig.advance(149_000, true).is_empty());
    let sixth = rig.advance(1_000, true);
    assert_eq!(sixth.len(), 1);
    let status = rig.complete(&sixth[0], fail());
    assert_eq!(status.consecutive_failures, 1);
    assert_eq!(status.next_due, Some(T0 + 900_000 + 30_000));
}

#[test]
fn clock_jump_after_sleep_reschedules_once_without_storm() {
    let root = TempRoot::new("core-jump");
    let repos: Vec<PathBuf> = (0..4).map(|i| root.join(format!("repo-{i}"))).collect();
    let interval = Interval::MIN_5;
    let core = ScheduleCore::new(
        config_with_interval(interval),
        options(Duration::from_secs(30), 4),
        &repos,
        T0,
    );
    let mut rig = Rig::new(core, T0);

    // 正常完成首轮（错峰 0/7.5/15/22.5s；1s 步长下在 0/8/15/23s 派发）。
    let mut first_round = Vec::new();
    first_round.extend(rig.tick(true).dispatches);
    assert_eq!(first_round.len(), 1);
    rig.complete(&first_round[0], FetchOutcome::Updated);
    for (advance_ms, expected_index) in [(8_000, 1usize), (7_000, 2), (8_000, 3)] {
        let tasks = rig.advance(advance_ms, true);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].repo, repos[expected_index]);
        rig.complete(&tasks[0], FetchOutcome::Updated);
    }
    let pre_sleep_now = rig.now;
    let pre_sleep_due: Vec<i64> = repos
        .iter()
        .map(|repo| rig.status(repo).next_due.expect("due"))
        .collect();
    assert!(pre_sleep_due.iter().all(|due| *due > pre_sleep_now));

    // 机器休眠 3 小时：直接跳时钟后单次 tick。
    let sleep_ms = 3 * 60 * 60 * 1000;
    let jump = rig.jump_tick(sleep_ms, true);
    let jump_now = pre_sleep_now + sleep_ms;
    assert_eq!(
        jump.dispatches.len(),
        1,
        "only offset 0 repo runs at wake tick"
    );
    assert_eq!(jump.dispatches[0].repo, repos[0]);
    let wake_due: Vec<i64> = repos
        .iter()
        .map(|repo| rig.status(repo).next_due.expect("due") - jump_now)
        .collect();
    assert_eq!(wake_due, vec![0, 7_500, 15_000, 22_500]);
    // 运行中的 repo0 完成后回到正常间隔网格（wake anchor + interval）。
    rig.complete(&jump.dispatches[0], FetchOutcome::Updated);
    assert_eq!(rig.status(&repos[0]).next_due, Some(jump_now + 300_000));

    // 醒来后 30s 窗口内每个仓库只执行一次，总计 3 次（repo0 已在 wake tick 执行）。
    let mut wake_dispatches = Vec::new();
    let mut cursor = 0;
    for step in [8_000i64, 7_000, 8_000] {
        let tasks = rig.advance(step, true);
        wake_dispatches.extend(tasks);
        cursor += step;
        let _ = cursor;
    }
    assert_eq!(wake_dispatches.len(), 3);
    let mut order: Vec<PathBuf> = wake_dispatches
        .iter()
        .map(|task| task.repo.clone())
        .collect();
    for task in &wake_dispatches {
        rig.complete(task, FetchOutcome::UpToDate);
    }
    order.sort();
    let mut expected = repos[1..].to_vec();
    expected.sort();
    assert_eq!(order, expected, "each remaining repo executes exactly once");

    // 醒来后不到一个完整间隔内不会再触发第二轮。
    assert!(rig.advance(200_000, true).is_empty());

    // 时钟回拨同样合并为一次近期错峰执行，不 panic、不风暴。
    let to_back = rig.now;
    let back = rig.jump_tick(-60 * 60 * 1000, true);
    let back_now = to_back - 60 * 60 * 1000;
    assert_eq!(back.dispatches.len(), 1);
    let back_due: Vec<i64> = repos
        .iter()
        .map(|repo| rig.status(repo).next_due.expect("due") - back_now)
        .collect();
    assert_eq!(back_due, vec![0, 7_500, 15_000, 22_500]);
}

#[test]
fn offline_tick_skips_with_backoff_and_recovers_online() {
    let root = TempRoot::new("core-offline");
    let repo = root.join("repo");
    let repos = vec![repo.clone()];
    let core = ScheduleCore::new(
        config_with_interval(Interval::MIN_5),
        options(Duration::ZERO, 4),
        &repos,
        T0,
    );
    let mut rig = Rig::new(core, T0);

    let offline = rig.tick(false);
    assert!(offline.dispatches.is_empty(), "offline must not dispatch");
    assert_eq!(offline.status_updates.len(), 1);
    let status = rig.status(&repo);
    assert_eq!(
        status.outcome,
        Some(FetchOutcome::Skipped(SkipReason::Offline))
    );
    assert_eq!(status.last_attempt_at, Some(T0));
    assert_eq!(status.last_success_at, None);
    assert_eq!(status.consecutive_failures, 1);
    assert_eq!(status.next_due, Some(T0 + 30_000));

    // 离线退避期间不派发。
    assert!(rig.advance(29_000, false).is_empty());
    // 恢复在线后到点派发并成功，退避重置。
    let online = rig.advance(1_000, true);
    assert_eq!(online.len(), 1);
    let status = rig.complete(&online[0], FetchOutcome::Updated);
    assert_eq!(status.consecutive_failures, 0);
    assert_eq!(status.last_success_at, Some(T0 + 30_000));
    assert_eq!(status.next_due, Some(T0 + 300_000));
}

#[test]
fn gitdir_lock_serializes_worktrees_and_global_concurrency_caps() {
    let root = TempRoot::new("core-gitdir");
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
            "linked-branch",
            wt.to_str().expect("utf8 worktree path"),
        ],
    );

    let main_layout = resolve_repo_layout(&main);
    let wt_layout = resolve_repo_layout(&wt);
    let other_layout = resolve_repo_layout(&other);
    assert_ne!(wt_layout.gitdir, main_layout.gitdir);
    assert_eq!(wt_layout.common_dir, main_layout.common_dir);
    assert_eq!(
        wt_layout.lock_key, main_layout.lock_key,
        "worktree shares repos' common gitdir lock"
    );
    assert_ne!(other_layout.lock_key, main_layout.lock_key);

    let repos = vec![main.clone(), wt.clone(), other.clone()];
    let core = ScheduleCore::new(
        config_with_interval(Interval::MIN_5),
        options(Duration::ZERO, 2),
        &repos,
        T0,
    );
    let mut rig = Rig::new(core, T0);

    // 三仓同时到期、并发上限 2：main 与 wt 同 gitdir 只能先派一个，另
    // 一个槽位给 other。
    let tick0 = rig.tick(true);
    let dispatched: Vec<PathBuf> = tick0
        .dispatches
        .iter()
        .map(|task| task.repo.clone())
        .collect();
    assert_eq!(dispatched, vec![main.clone(), other.clone()]);
    assert!(tick0.dispatches.iter().all(|task| task.repo != wt));

    // 两者仍在运行：不重复派发，也不越过并发上限。
    let tick1 = rig.jump_tick(1_000, true);
    assert!(tick1.dispatches.is_empty());

    // main 完成：释放 gitdir 锁与一个并发槽位，wt 才能在同一 tick 派发。
    rig.complete(&tick0.dispatches[0], FetchOutcome::Updated);
    let tick2 = rig.tick(true);
    assert_eq!(tick2.dispatches.len(), 1);
    assert_eq!(tick2.dispatches[0].repo, wt);
    assert_eq!(tick2.dispatches[0].gitdir, wt_layout.gitdir);

    // 全部完成后无遗漏。
    rig.complete(&tick2.dispatches[0], FetchOutcome::Updated);
    rig.complete(&tick0.dispatches[1], FetchOutcome::Updated);
    assert!(rig.tick(true).dispatches.is_empty());
    for repo in &repos {
        assert_eq!(rig.status(repo).last_success_at, Some(T0 + 1_000));
        assert_eq!(rig.status(repo).consecutive_failures, 0);
    }
}

#[test]
fn disabled_repos_are_skipped_and_config_changes_reschedule() {
    let root = TempRoot::new("core-disabled");
    let repo_a = root.join("a");
    let repo_b = root.join("b");
    let repos = vec![repo_a.clone(), repo_b.clone()];
    let mut config = config_with_interval(Interval::MIN_5);
    config.set_repo_override(
        &repo_b,
        RepoOverride {
            enabled: Some(false),
            ..RepoOverride::default()
        },
    );
    let core = ScheduleCore::new(config.clone(), options(Duration::ZERO, 4), &repos, T0);
    let mut rig = Rig::new(core, T0);

    let status_b = rig.status(&repo_b);
    assert_eq!(
        status_b.outcome,
        Some(FetchOutcome::Skipped(SkipReason::Disabled))
    );
    assert_eq!(status_b.next_due, None);
    let tick = rig.tick(true);
    assert_eq!(tick.dispatches.len(), 1);
    assert_eq!(tick.dispatches[0].repo, repo_a);
    rig.complete(&tick.dispatches[0], FetchOutcome::UpToDate);

    // 开启仓库级覆盖：重新调度并清除 Disabled 标注。
    config.clear_repo_override(&repo_b);
    rig.now += 1_000;
    rig.core.set_config(config.clone(), rig.now);
    let status_b = rig.status(&repo_b);
    assert_eq!(status_b.outcome, None);
    assert_eq!(status_b.next_due, Some(rig.now));
    let tick = rig.tick(true);
    let dispatched: Vec<PathBuf> = tick
        .dispatches
        .iter()
        .map(|task| task.repo.clone())
        .collect();
    assert!(dispatched.contains(&repo_a));
    assert!(dispatched.contains(&repo_b));

    // 全局关闭：全部禁用且不再派发。
    for task in &tick.dispatches {
        rig.complete(task, FetchOutcome::Updated);
    }
    config.global.enabled = false;
    rig.now += 1_000;
    rig.core.set_config(config.clone(), rig.now);
    for repo in &repos {
        let status = rig.status(repo);
        assert_eq!(
            status.outcome,
            Some(FetchOutcome::Skipped(SkipReason::Disabled))
        );
        assert_eq!(status.next_due, None);
    }
    assert!(rig.tick(true).dispatches.is_empty());
    assert_eq!(rig.core.next_wake_ms(rig.now), None);
}

fn quick_sync_config(interval: Interval) -> FetchScheduleConfig {
    FetchScheduleConfig::new(GlobalSchedule {
        enabled: true,
        interval,
        auto_prune: false,
        remotes: Vec::new(),
        action: ScheduleAction::QuickSync,
    })
}

#[test]
fn quick_sync_action_dispatch_outcomes_stagger_and_clock_jump() {
    let root = TempRoot::new("core-quick-sync");
    let repos: Vec<PathBuf> = (0..4).map(|i| root.join(format!("repo-{i}"))).collect();
    let mut config = quick_sync_config(Interval::MIN_5);
    config.set_repo_override(
        &repos[1],
        RepoOverride {
            action: Some(ScheduleAction::FetchOnly),
            ..RepoOverride::default()
        },
    );
    let core = ScheduleCore::new(config, options(Duration::from_secs(30), 4), &repos, T0);
    let mut rig = Rig::new(core, T0);

    // stagger 30s / 4 repos = 0s, 7.5s, 15s, 22.5s（与 fetch-only 完全一致）。
    let initial: Vec<i64> = repos
        .iter()
        .map(|repo| rig.status(repo).next_due.expect("due") - T0)
        .collect();
    assert_eq!(initial, vec![0, 7_500, 15_000, 22_500]);
    assert_eq!(
        rig.core
            .update_status_for(&repos[0])
            .expect("update")
            .action,
        ScheduleAction::QuickSync
    );
    assert_eq!(
        rig.core
            .update_status_for(&repos[1])
            .expect("update")
            .action,
        ScheduleAction::FetchOnly
    );

    // 0s: repo0 以 QuickSync 动作派发；冲突结果记录为 Conflict 并按正常网格再调度。
    let tick0 = rig.tick(true);
    assert_eq!(tick0.dispatches.len(), 1);
    let task0 = &tick0.dispatches[0];
    assert_eq!(task0.repo, repos[0]);
    assert_eq!(task0.action, ScheduleAction::QuickSync);
    let status0 = rig
        .core
        .complete_update(task0.attempt_id, UpdateOutcome::Conflict, T0)
        .expect("attempt in flight");
    assert_eq!(status0.action, ScheduleAction::QuickSync);
    assert_eq!(status0.outcome, Some(UpdateOutcome::Conflict));
    assert_eq!(status0.last_attempt_at, Some(T0));
    assert_eq!(status0.last_success_at, None);
    assert_eq!(status0.consecutive_failures, 0);
    assert_eq!(status0.next_due, Some(T0 + 300_000));
    assert_eq!(
        rig.status(&repos[0]).outcome,
        Some(FetchOutcome::Failed(FailureReason::other("conflict")))
    );

    // 7.5s: repo1 走 FetchOnly（仓库级覆盖），Updated(3) 计数保留。
    let tick1 = rig.advance(7_500, true);
    assert_eq!(tick1.len(), 1);
    assert_eq!(tick1[0].repo, repos[1]);
    assert_eq!(tick1[0].action, ScheduleAction::FetchOnly);
    let now1 = rig.now;
    let updated = rig
        .core
        .complete_update(tick1[0].attempt_id, UpdateOutcome::Updated(3), now1)
        .expect("attempt in flight");
    assert_eq!(updated.outcome, Some(UpdateOutcome::Updated(3)));
    assert_eq!(updated.last_success_at, Some(now1));
    assert_eq!(updated.consecutive_failures, 0);
    assert_eq!(updated.next_due, Some(now1 + 300_000));
    assert_eq!(
        rig.status(&repos[1]).outcome,
        Some(FetchOutcome::Updated),
        "FetchStatus compatibility view maps Updated(n) to Updated"
    );

    // 15s: repo2 QuickSync Rebased 成功，重置退避并按网格推进。
    let tick2 = rig.advance(7_500, true);
    assert_eq!(tick2.len(), 1);
    assert_eq!(tick2[0].repo, repos[2]);
    assert_eq!(tick2[0].action, ScheduleAction::QuickSync);
    let now2 = rig.now;
    let rebased = rig
        .core
        .complete_update(tick2[0].attempt_id, UpdateOutcome::Rebased, now2)
        .expect("attempt in flight");
    assert_eq!(rebased.outcome, Some(UpdateOutcome::Rebased));
    assert_eq!(rebased.last_success_at, Some(now2));
    assert_eq!(rebased.next_due, Some(now2 + 300_000));

    // 22.5s: repo3 QuickSync 遇到进行中 rebase → Skipped(InProgress)，不退避。
    let tick3 = rig.advance(7_500, true);
    assert_eq!(tick3.len(), 1);
    assert_eq!(tick3[0].repo, repos[3]);
    let now3 = rig.now;
    let skipped = rig
        .core
        .complete_update(
            tick3[0].attempt_id,
            UpdateOutcome::Skipped(SkipReason::InProgress),
            now3,
        )
        .expect("attempt in flight");
    assert_eq!(
        skipped.outcome,
        Some(UpdateOutcome::Skipped(SkipReason::InProgress))
    );
    assert_eq!(skipped.last_success_at, None);
    assert_eq!(skipped.consecutive_failures, 0);
    assert_eq!(skipped.next_due, Some(now3 + 300_000));

    // 时钟跳跃 3 小时：QuickSync 动作同样只补跑一次错峰（不风暴）。
    let pre_jump = rig.now;
    let sleep_ms = 3 * 60 * 60 * 1000;
    let jump = rig.jump_tick(sleep_ms, true);
    let wake_now = pre_jump + sleep_ms;
    assert_eq!(jump.dispatches.len(), 1);
    assert_eq!(jump.dispatches[0].repo, repos[0]);
    assert_eq!(jump.dispatches[0].action, ScheduleAction::QuickSync);
    let wake_due: Vec<i64> = repos
        .iter()
        .map(|repo| {
            rig.core
                .update_status_for(repo)
                .expect("update status")
                .next_due
                .expect("due")
                - wake_now
        })
        .collect();
    assert_eq!(wake_due, vec![0, 7_500, 15_000, 22_500]);
}

#[test]
fn quick_sync_failures_back_off_30s_2min_5min_and_reset_on_success() {
    let root = TempRoot::new("core-quick-sync-backoff");
    let repo = root.join("repo");
    let repos = vec![repo.clone()];
    let core = ScheduleCore::new(
        quick_sync_config(Interval::MIN_5),
        options(Duration::ZERO, 4),
        &repos,
        T0,
    );
    let mut rig = Rig::new(core, T0);
    let fail = || {
        UpdateOutcome::Failed(FailureReason::network(
            "fatal: unable to access 'https://user:secret@example.com/r.git': Failed to connect",
        ))
    };

    let first = rig.tick(true).dispatches;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].action, ScheduleAction::QuickSync);
    let status = rig
        .core
        .complete_update(first[0].attempt_id, fail(), T0)
        .expect("attempt in flight");
    assert_eq!(status.consecutive_failures, 1);
    assert_eq!(status.next_due, Some(T0 + 30_000));
    let message = format!("{:?}", status.outcome);
    assert!(!message.contains("secret"), "{message}");
    assert!(!message.contains("user:"), "{message}");
    assert!(message.contains("***@example.com"), "{message}");

    // 30s → 2min。
    assert!(rig.advance(29_000, true).is_empty());
    let second = rig.advance(1_000, true);
    assert_eq!(second.len(), 1);
    let status = rig
        .core
        .complete_update(second[0].attempt_id, fail(), rig.now)
        .expect("attempt in flight");
    assert_eq!(status.consecutive_failures, 2);
    assert_eq!(status.next_due, Some(T0 + 30_000 + 120_000));

    // 2min → 5min（封顶）。
    assert!(rig.advance(119_000, true).is_empty());
    let third = rig.advance(1_000, true);
    assert_eq!(third.len(), 1);
    let status = rig
        .core
        .complete_update(third[0].attempt_id, fail(), rig.now)
        .expect("attempt in flight");
    assert_eq!(status.consecutive_failures, 3);
    assert_eq!(status.next_due, Some(T0 + 30_000 + 120_000 + 300_000));

    // 成功（Synced）重置失败计数并回到正常间隔网格。
    assert!(rig.advance(299_000, true).is_empty());
    let fourth = rig.advance(1_000, true);
    assert_eq!(fourth.len(), 1);
    let success_at = rig.now;
    let status = rig
        .core
        .complete_update(fourth[0].attempt_id, UpdateOutcome::Synced, success_at)
        .expect("attempt in flight");
    assert_eq!(status.consecutive_failures, 0);
    assert_eq!(status.last_success_at, Some(success_at));
    assert_eq!(status.outcome, Some(UpdateOutcome::Synced));
    // 成功重置退避并回到原 anchor 的正常间隔网格（T0 + 2 * 5min）。
    assert_eq!(status.next_due, Some(T0 + 600_000));
    assert_eq!(success_at, T0 + 450_000);
}
