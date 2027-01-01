//! 可注入时钟的确定性调度核（docs/plan.md §10.12「调度 / 跳过与退避」）。
//!
//! [`ScheduleCore`] 不拥有线程，也不读系统时钟：调用方显式传入 `now_ms`
//! 与 `online`，拿回本次应派发的 [`DispatchTask`]，完成后回灌
//! [`ScheduleCore::complete`]。生产环境由 [`crate::runtime::SyncScheduler`]
//! 的计时线程驱动；测试可用手动时间戳直接驱动，无需真实等待。
//!
//! # 调度语义
//! - **间隔网格 + 错峰**：每个仓库在 `anchor + offset + k * interval` 的
//!   网格上运行；`offset` 按仓库 key 排序后在 stagger 窗口内均匀分布
//!   （窗口不超过最小生效间隔），避免多仓库同一时刻 fetch 风暴。
//! - **休眠/唤醒（时钟跳跃）**：相邻两次 tick 的时间差超过
//!   `jump_threshold`（默认 30s；正常计时线程每秒 poll 一次）视为机器
//!   休眠或时钟回拨：所有仓库重新锚定到 `now + offset`，错峰到近期的
//!   stagger 窗口内，每个仓库只执行一次，不按错过的周期数补跑风暴。
//! - **每 gitdir 串行 + 全局并发**：同一 `commondir`（RepoGroup 共享对象
//!   库，含 linked worktree）同时最多一个 in-flight fetch；全局 in-flight
//!   数不超过 `max_concurrency`（信号量）。
//! - **退避**：失败或离线跳过按 30s → 2min → 5min 递增（封顶），成功
//!   （Updated / UpToDate）或 `Skipped(NoRemote)` 重置；退避期不占网格。
//! - **无 remote**：驱动返回 `Skipped(NoRemote)`，不视为失败、不退避，
//!   下个正常间隔再探测。

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::clock::TimestampMs;
use crate::config::{FetchScheduleConfig, Interval, ScheduleAction, repo_key};
use crate::driver::FetchRequest;
use crate::status::{FetchOutcome, FetchStatus, SkipReason, UpdateOutcome, UpdateStatus};

/// 网络失败退避序列（毫秒）：30s → 2min → 5min，封顶 5min。
pub const BACKOFF_MS: [TimestampMs; 3] = [30_000, 120_000, 300_000];
/// 全局并发上限默认值（对齐 plan §10.4：默认 4–8 可配）。
pub const DEFAULT_MAX_CONCURRENCY: usize = 4;
/// 默认错峰窗口。
pub const DEFAULT_STAGGER_WINDOW: Duration = Duration::from_secs(30);
/// 默认休眠/时钟跳跃判定阈值。
pub const DEFAULT_JUMP_THRESHOLD: Duration = Duration::from_secs(30);
/// 计时线程默认最长 poll 间隔（用于在长间隔下仍能及时识别时钟跳跃）。
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(1000);

/// 给定连续失败次数返回退避时长（毫秒）：1→30s，2→2min，3+→5min。
pub fn backoff_ms_for_failures(failures: u32) -> TimestampMs {
    let index = failures.saturating_sub(1).min(BACKOFF_MS.len() as u32 - 1) as usize;
    BACKOFF_MS[index]
}

/// 调度器可调选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulerOptions {
    /// 全局并发上限（信号量容量，至少 1）。
    pub max_concurrency: usize,
    /// 多仓库错峰窗口（0 = 不错峰，测试可用）。
    pub stagger_window: Duration,
    /// 相邻 tick 时间差超过该阈值即视为休眠/时钟跳跃。
    pub jump_threshold: Duration,
    /// 计时线程最长睡眠粒度（正常运行时 tick 间隔不超过它）。
    pub poll_interval: Duration,
    /// 是否把上次结果写入 `<state-dir>/fetch-status.json`。
    pub persist_status: bool,
}

impl Default for SchedulerOptions {
    fn default() -> Self {
        Self {
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            stagger_window: DEFAULT_STAGGER_WINDOW,
            jump_threshold: DEFAULT_JUMP_THRESHOLD,
            poll_interval: DEFAULT_POLL_INTERVAL,
            persist_status: false,
        }
    }
}

impl SchedulerOptions {
    /// 修正非法值：并发至少 1、poll 至少 1ms。
    pub fn normalized(mut self) -> Self {
        self.max_concurrency = self.max_concurrency.max(1);
        if self.poll_interval.is_zero() {
            self.poll_interval = Duration::from_millis(1);
        }
        self
    }
}

/// 解析出的仓库布局：gitdir、共享对象库 commondir 与锁 key。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoLayout {
    /// 仓库工作区路径（注册时的路径）。
    pub repo: PathBuf,
    /// 该仓库的 gitdir（普通仓库 `<repo>/.git`；linked worktree 为
    /// `<main>/.git/worktrees/<name>`）。
    pub gitdir: PathBuf,
    /// 共享对象库目录（普通仓库 = gitdir；worktree = commondir 指向的
    /// 主仓 `.git`）。
    pub common_dir: PathBuf,
    /// 每 gitdir 串行锁的 key（规范化 commondir 路径）。
    pub lock_key: String,
}

/// 解析仓库的 `.git`（目录 / 文件 / bare）并计算 gitdir、commondir 与锁 key。
///
/// 不 spawn 进程（纯路径解析，符合 plan §10.2「worktree `.git` 文件做纯
/// 路径解析」）；`commondir` 解析保证主仓与 linked worktree 共享同一个
/// gitdir 锁（plan §10.9 红线 4）。
pub fn resolve_repo_layout(repo: &Path) -> RepoLayout {
    let repo_path = repo.to_path_buf();
    let dot_git = repo_path.join(".git");
    let gitdir_raw = if dot_git.is_file() {
        parse_gitdir_file(&dot_git)
            .map(|target| {
                if target.is_absolute() {
                    target
                } else {
                    repo_path.join(target)
                }
            })
            .unwrap_or(dot_git)
    } else if dot_git.is_dir() {
        dot_git
    } else if repo_path.join("HEAD").is_file() && repo_path.join("objects").is_dir() {
        // bare 仓库：gitdir 即仓库目录。
        repo_path.clone()
    } else {
        dot_git
    };
    let gitdir = canonical_or_abs(&gitdir_raw, &repo_path);
    let common_raw = match fs::read_to_string(gitdir.join("commondir")) {
        Ok(text) => {
            let trimmed = text.trim();
            let relative = PathBuf::from(trimmed);
            if relative.is_absolute() {
                relative
            } else {
                gitdir.join(relative)
            }
        }
        Err(_) => gitdir.clone(),
    };
    let common_dir = canonical_or_abs(&common_raw, &gitdir);
    let lock_key = normalize_lock_key(&common_dir);
    RepoLayout {
        repo: repo_path,
        gitdir,
        common_dir,
        lock_key,
    }
}

fn parse_gitdir_file(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("gitdir:") {
            let value = rest.trim();
            if !value.is_empty() {
                return Some(PathBuf::from(value));
            }
        }
    }
    None
}

fn canonical_or_abs(path: &Path, base: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        canonical
    } else if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn normalize_lock_key(common_dir: &Path) -> String {
    let mut key = common_dir.to_string_lossy().replace('\\', "/");
    while key.len() > 1 && key.ends_with('/') {
        key.pop();
    }
    #[cfg(windows)]
    {
        key = key.to_ascii_lowercase();
    }
    key
}

/// 一次到点 fetch 的派发任务（由运行时交给后台工作线程）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchTask {
    /// 本次尝试的唯一编号（完成时回灌 `complete`）。
    pub attempt_id: u64,
    /// 仓库工作区路径。
    pub repo: PathBuf,
    /// 解析出的 gitdir。
    pub gitdir: PathBuf,
    /// 传给 [`crate::driver::FetchDriver`] 的请求。
    pub request: FetchRequest,
    /// 该仓库本次到期的计划时间。
    pub scheduled_due_ms: TimestampMs,
    /// 实际派发时间（tick 的 `now_ms`）。
    pub dispatched_at_ms: TimestampMs,
    /// 本次到点动作（`FetchOnly` 走 fetch 驱动；`QuickSync` 走 Quick Sync 状态机）。
    pub action: ScheduleAction,
}

/// 一次 [`ScheduleCore::tick`] 的产出。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickResult {
    /// 应派发到后台线程的 fetch 任务。
    pub dispatches: Vec<DispatchTask>,
    /// 本 tick 内直接更新的状态（离线跳过、时钟跳跃重排等），供回调/持久化。
    pub status_updates: Vec<FetchStatus>,
    /// 与 `status_updates` 对应的定时更新状态快照。
    pub update_status_updates: Vec<UpdateStatus>,
}

#[derive(Debug)]
struct RepoState {
    key: String,
    layout: RepoLayout,
    anchor_ms: TimestampMs,
    offset_ms: TimestampMs,
    next_due_ms: Option<TimestampMs>,
    in_flight: Option<u64>,
    status: FetchStatus,
    update_status: UpdateStatus,
}

/// 确定性调度核（见模块文档）。
#[derive(Debug)]
pub struct ScheduleCore {
    config: FetchScheduleConfig,
    options: SchedulerOptions,
    repos: Vec<RepoState>,
    last_tick_ms: TimestampMs,
    next_attempt_id: u64,
}

impl ScheduleCore {
    /// 构造调度核并注册初始仓库（立即计算错峰与首次 due）。
    pub fn new(
        config: FetchScheduleConfig,
        options: SchedulerOptions,
        repos: &[PathBuf],
        now_ms: TimestampMs,
    ) -> Self {
        let options = options.normalized();
        let mut core = Self {
            config,
            options,
            repos: Vec::new(),
            last_tick_ms: now_ms,
            next_attempt_id: 1,
        };
        core.replace_repos(repos, now_ms);
        core
    }

    /// 替换仓库集合（保留既有仓库的状态与失败计数；新仓库从 `now_ms` 起错峰）。
    pub fn set_repos(&mut self, repos: &[PathBuf], now_ms: TimestampMs) {
        self.replace_repos(repos, now_ms);
        self.last_tick_ms = now_ms;
    }

    fn replace_repos(&mut self, repos: &[PathBuf], now_ms: TimestampMs) {
        let mut existing: BTreeMap<String, RepoState> = self
            .repos
            .drain(..)
            .map(|state| (state.key.clone(), state))
            .collect();
        let mut wanted: BTreeMap<String, PathBuf> = BTreeMap::new();
        for path in repos {
            let key = repo_key(path);
            wanted.entry(key).or_insert_with(|| path.clone());
        }
        let mut next_repos = Vec::with_capacity(wanted.len());
        for (key, path) in wanted {
            if let Some(mut state) = existing.remove(&key) {
                state.layout = resolve_repo_layout(&path);
                state.status.repo = state.layout.repo.clone();
                state.status.gitdir = state.layout.gitdir.clone();
                state.update_status.repo = state.layout.repo.clone();
                state.update_status.gitdir = state.layout.gitdir.clone();
                next_repos.push(state);
            } else {
                let layout = resolve_repo_layout(&path);
                let action = self.config.resolve_key(&key).action;
                let status = FetchStatus {
                    repo: layout.repo.clone(),
                    gitdir: layout.gitdir.clone(),
                    last_attempt_at: None,
                    last_success_at: None,
                    outcome: None,
                    next_due: None,
                    consecutive_failures: 0,
                };
                let update_status = UpdateStatus {
                    repo: layout.repo.clone(),
                    gitdir: layout.gitdir.clone(),
                    action,
                    last_attempt_at: None,
                    last_success_at: None,
                    outcome: None,
                    next_due: None,
                    consecutive_failures: 0,
                };
                next_repos.push(RepoState {
                    key,
                    layout,
                    anchor_ms: now_ms,
                    offset_ms: 0,
                    next_due_ms: None,
                    in_flight: None,
                    status,
                    update_status,
                });
            }
        }
        self.repos = next_repos;
        self.reanchor_and_schedule(now_ms);
    }

    /// 应用新配置（重新计算错峰与到期时间；保留历史状态）。
    pub fn set_config(&mut self, config: FetchScheduleConfig, now_ms: TimestampMs) {
        self.config = config;
        self.reanchor_and_schedule(now_ms);
        self.last_tick_ms = now_ms;
    }

    /// 当前配置。
    pub fn config(&self) -> &FetchScheduleConfig {
        &self.config
    }

    /// 当前选项。
    pub fn options(&self) -> &SchedulerOptions {
        &self.options
    }

    /// 所有仓库状态快照（按仓库 key 排序）。
    pub fn statuses(&self) -> Vec<FetchStatus> {
        self.repos.iter().map(|repo| repo.status.clone()).collect()
    }

    /// 单个仓库状态快照。
    pub fn status_for(&self, repo: &Path) -> Option<FetchStatus> {
        let key = repo_key(repo);
        self.repos
            .iter()
            .find(|state| keys_match(&state.key, &key))
            .map(|state| state.status.clone())
    }

    /// 所有仓库定时更新状态快照（按仓库 key 排序）。
    pub fn update_statuses(&self) -> Vec<UpdateStatus> {
        self.repos
            .iter()
            .map(|repo| repo.update_status.clone())
            .collect()
    }

    /// 单个仓库定时更新状态快照。
    pub fn update_status_for(&self, repo: &Path) -> Option<UpdateStatus> {
        let key = repo_key(repo);
        self.repos
            .iter()
            .find(|state| keys_match(&state.key, &key))
            .map(|state| state.update_status.clone())
    }

    /// 下一次需要唤醒的时间（无 in-flight 时取所有已启用仓库的最小 due；
    /// 有 in-flight 时返回 `None`——由完成消息唤醒，避免忙等）。
    pub fn next_wake_ms(&self, _now_ms: TimestampMs) -> Option<TimestampMs> {
        if self.repos.iter().any(|repo| repo.in_flight.is_some()) {
            return None;
        }
        self.repos.iter().filter_map(|repo| repo.next_due_ms).min()
    }

    /// 推进调度核到 `now_ms`：识别时钟跳跃、派发到期的 fetch（受每 gitdir
    /// 串行锁与全局并发上限约束）、处理离线跳过。
    pub fn tick(&mut self, now_ms: TimestampMs, online: bool) -> TickResult {
        let mut result = TickResult::default();
        let jump_threshold_ms = duration_ms(self.options.jump_threshold);
        let jumped = now_ms.abs_diff(self.last_tick_ms) > jump_threshold_ms.unsigned_abs();
        if jumped {
            self.handle_clock_jump(now_ms, &mut result.status_updates);
        }
        self.last_tick_ms = now_ms;

        let mut due: Vec<(TimestampMs, String, usize)> = self
            .repos
            .iter()
            .enumerate()
            .filter_map(|(index, repo)| match repo.next_due_ms {
                Some(due_ms) if repo.in_flight.is_none() && due_ms <= now_ms => {
                    Some((due_ms, repo.key.clone(), index))
                }
                _ => None,
            })
            .collect();
        due.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

        let mut in_flight = self
            .repos
            .iter()
            .filter(|repo| repo.in_flight.is_some())
            .count();
        let mut locked_gitdirs: HashSet<String> = self
            .repos
            .iter()
            .filter(|repo| repo.in_flight.is_some())
            .map(|repo| repo.layout.lock_key.clone())
            .collect();

        for (due_ms, _key, index) in due {
            let policy = self.config.resolve_key(&self.repos[index].key);
            if !policy.enabled {
                self.repos[index].next_due_ms = None;
                self.repos[index].status.next_due = None;
                continue;
            }
            if self.repos[index].in_flight.is_some() {
                continue;
            }
            if !online {
                let update =
                    self.apply_outcome(index, UpdateOutcome::Skipped(SkipReason::Offline), now_ms);
                result.status_updates.push(update.to_fetch_status());
                result.update_status_updates.push(update);
                continue;
            }
            if in_flight >= self.options.max_concurrency {
                break;
            }
            if locked_gitdirs.contains(&self.repos[index].layout.lock_key) {
                continue;
            }
            let attempt_id = self.next_attempt_id;
            self.next_attempt_id = self.next_attempt_id.saturating_add(1);
            self.repos[index].in_flight = Some(attempt_id);
            let lock_key = self.repos[index].layout.lock_key.clone();
            locked_gitdirs.insert(lock_key);
            in_flight += 1;
            let request = FetchRequest {
                repo: self.repos[index].layout.repo.clone(),
                gitdir: self.repos[index].layout.gitdir.clone(),
                auto_prune: policy.auto_prune,
                remotes: policy.remotes,
            };
            result.dispatches.push(DispatchTask {
                attempt_id,
                repo: request.repo.clone(),
                gitdir: request.gitdir.clone(),
                request,
                scheduled_due_ms: due_ms,
                dispatched_at_ms: now_ms,
                action: policy.action,
            });
        }
        result
    }

    /// 回灌一次 fetch 的结果（按 `attempt_id` 匹配 in-flight 仓库）。
    /// 返回更新后的状态快照；未知/已移除的 attempt 返回 `None`。
    pub fn complete(
        &mut self,
        attempt_id: u64,
        outcome: FetchOutcome,
        now_ms: TimestampMs,
    ) -> Option<FetchStatus> {
        self.complete_update(
            attempt_id,
            UpdateOutcome::from_fetch_outcome(outcome),
            now_ms,
        )
        .map(|update| update.to_fetch_status())
    }

    /// 回灌一次到点更新（fetch / QuickSync 统一结果）。返回更新后的
    /// [`UpdateStatus`]；未知/已移除的 attempt 返回 `None`。
    pub fn complete_update(
        &mut self,
        attempt_id: u64,
        outcome: UpdateOutcome,
        now_ms: TimestampMs,
    ) -> Option<UpdateStatus> {
        let index = self
            .repos
            .iter()
            .position(|repo| repo.in_flight == Some(attempt_id))?;
        self.repos[index].in_flight = None;
        Some(self.apply_outcome(index, outcome, now_ms))
    }

    fn apply_outcome(
        &mut self,
        index: usize,
        outcome: UpdateOutcome,
        now_ms: TimestampMs,
    ) -> UpdateStatus {
        let key = self.repos[index].key.clone();
        let anchor_ms = self.repos[index].anchor_ms;
        let offset_ms = self.repos[index].offset_ms;
        let policy = self.config.resolve_key(&key);
        let interval_ms = policy.interval.as_millis().max(1);
        let outcome = outcome.redacted();
        let mut update = self.repos[index].update_status.clone();
        update.action = policy.action;
        update.last_attempt_at = Some(now_ms);
        let next_due = match &outcome {
            UpdateOutcome::Updated(_)
            | UpdateOutcome::UpToDate
            | UpdateOutcome::Synced
            | UpdateOutcome::Rebased => {
                update.last_success_at = Some(now_ms);
                update.consecutive_failures = 0;
                if policy.enabled {
                    Some(next_grid_after(anchor_ms, offset_ms, interval_ms, now_ms))
                } else {
                    None
                }
            }
            UpdateOutcome::Skipped(
                SkipReason::NoRemote
                | SkipReason::NoUpstream
                | SkipReason::InProgress
                | SkipReason::Dirty
                | SkipReason::Precheck,
            ) => {
                // 无 remote / 无 upstream / 进行中操作不是网络失败：不进入退避，
                // 按正常网格再探测。
                update.consecutive_failures = 0;
                if policy.enabled {
                    Some(next_grid_after(anchor_ms, offset_ms, interval_ms, now_ms))
                } else {
                    None
                }
            }
            UpdateOutcome::Skipped(SkipReason::Disabled) => None,
            UpdateOutcome::Skipped(SkipReason::Offline) | UpdateOutcome::Failed(_) => {
                update.consecutive_failures = update.consecutive_failures.saturating_add(1);
                let backoff = backoff_ms_for_failures(update.consecutive_failures);
                if policy.enabled {
                    Some(now_ms.saturating_add(backoff))
                } else {
                    None
                }
            }
            UpdateOutcome::Conflict => {
                // 冲突不是网络失败：不进入退避，按正常网格再探测；状态保留 Conflict
                // 供 UI/冲突面板消费。
                if policy.enabled {
                    Some(next_grid_after(anchor_ms, offset_ms, interval_ms, now_ms))
                } else {
                    None
                }
            }
        };
        update.outcome = Some(outcome);
        update.next_due = next_due;
        self.repos[index].next_due_ms = next_due;
        self.repos[index].update_status = update.clone();
        let mut status = self.repos[index].status.clone();
        status.last_attempt_at = update.last_attempt_at;
        status.last_success_at = update.last_success_at;
        status.outcome = update.outcome.as_ref().map(UpdateOutcome::to_fetch_outcome);
        status.next_due = next_due;
        status.consecutive_failures = update.consecutive_failures;
        self.repos[index].status = status;
        update
    }

    fn handle_clock_jump(&mut self, now_ms: TimestampMs, updates: &mut Vec<FetchStatus>) {
        self.recompute_offsets();
        for repo in &mut self.repos {
            let policy = self.config.resolve_key(&repo.key);
            repo.anchor_ms = now_ms;
            repo.update_status.action = policy.action;
            if policy.enabled {
                if matches!(
                    repo.status.outcome,
                    Some(FetchOutcome::Skipped(SkipReason::Disabled))
                ) {
                    repo.status.outcome = None;
                }
                if matches!(
                    repo.update_status.outcome,
                    Some(UpdateOutcome::Skipped(SkipReason::Disabled))
                ) {
                    repo.update_status.outcome = None;
                }
                let due = now_ms.saturating_add(repo.offset_ms);
                repo.next_due_ms = Some(due);
                repo.status.next_due = Some(due);
                repo.update_status.next_due = Some(due);
            } else {
                repo.next_due_ms = None;
                repo.status.next_due = None;
                repo.status.outcome = Some(FetchOutcome::Skipped(SkipReason::Disabled));
                repo.update_status.next_due = None;
                repo.update_status.outcome = Some(UpdateOutcome::Skipped(SkipReason::Disabled));
            }
            updates.push(repo.status.clone());
        }
    }

    fn reanchor_and_schedule(&mut self, now_ms: TimestampMs) {
        self.recompute_offsets();
        for repo in &mut self.repos {
            let policy = self.config.resolve_key(&repo.key);
            repo.anchor_ms = now_ms;
            repo.update_status.action = policy.action;
            if policy.enabled {
                if matches!(
                    repo.status.outcome,
                    Some(FetchOutcome::Skipped(SkipReason::Disabled))
                ) {
                    repo.status.outcome = None;
                }
                if matches!(
                    repo.update_status.outcome,
                    Some(UpdateOutcome::Skipped(SkipReason::Disabled))
                ) {
                    repo.update_status.outcome = None;
                }
                let due = now_ms.saturating_add(repo.offset_ms);
                repo.next_due_ms = Some(due);
                repo.status.next_due = Some(due);
                repo.update_status.next_due = Some(due);
            } else {
                repo.next_due_ms = None;
                repo.status.next_due = None;
                repo.status.outcome = Some(FetchOutcome::Skipped(SkipReason::Disabled));
                repo.update_status.next_due = None;
                repo.update_status.outcome = Some(UpdateOutcome::Skipped(SkipReason::Disabled));
            }
        }
    }

    fn recompute_offsets(&mut self) {
        let min_interval_ms = self
            .repos
            .iter()
            .filter(|repo| self.config.resolve_key(&repo.key).enabled)
            .map(|repo| self.config.resolve_key(&repo.key).interval.as_millis())
            .min()
            .unwrap_or_else(|| Interval::DEFAULT.as_millis())
            .max(1);
        let window_ms = duration_ms(self.options.stagger_window)
            .min(min_interval_ms)
            .max(0);
        let count = self.repos.len();
        for (index, repo) in self.repos.iter_mut().enumerate() {
            let offset = if count <= 1 {
                0
            } else {
                ((index as i128 * window_ms as i128) / count as i128) as TimestampMs
            };
            repo.offset_ms = offset;
        }
    }
}

fn duration_ms(duration: Duration) -> TimestampMs {
    TimestampMs::try_from(duration.as_millis()).unwrap_or(TimestampMs::MAX)
}

fn next_grid_after(
    anchor_ms: TimestampMs,
    offset_ms: TimestampMs,
    interval_ms: TimestampMs,
    now_ms: TimestampMs,
) -> TimestampMs {
    let base = anchor_ms.saturating_add(offset_ms);
    if now_ms < base {
        return base;
    }
    let elapsed = now_ms.saturating_sub(base);
    let steps = elapsed / interval_ms.max(1) + 1;
    base.saturating_add(steps.saturating_mul(interval_ms.max(1)))
}

#[cfg(windows)]
fn keys_match(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

#[cfg(not(windows))]
fn keys_match(left: &str, right: &str) -> bool {
    left == right
}
