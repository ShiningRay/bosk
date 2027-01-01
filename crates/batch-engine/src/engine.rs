//! 批量操作引擎：预检 / dry-run / 调度 / 执行 / 取消 / 重试失败项。
//!
//! 调度不变式（docs/plan.md §10.4 / §10.9）：
//! - **选择集隔离**：只读取并执行 `BatchRequest::tasks` 列出的仓库；
//! - **每仓库互斥 + 每 gitdir 串行**：调度器跟踪 in-flight gitdir 键（规范化
//!   commondir，主仓与 linked worktree 同键），worker 进入执行前再获取
//!   [`RepoLocks`]（可跨并发批量运行串行化同一 gitdir）；
//! - **全局并发上限**：协调线程通过 [`Semaphore`] 限制同时在飞任务数
//!   （默认 [`DEFAULT_MAX_CONCURRENCY`] = 6，可配）；
//! - **可取消**：`BatchRunHandle::cancel()` 取消 `task-scheduler` 的在途任务
//!   句柄（`git-engine` 进程树被终止）并把未启动任务标为 Cancelled；
//! - **事件限频**：所有事件经 `Throttle` 批流（33ms 窗口，≤30 次/秒）；
//! - **凭据**：每次批量运行创建新的 [`HostCredentialBroker`]（同 host
//!   缓存 + single-flight），底层走 `git-engine` 的 `GIT_ASKPASS` 桥；
//! - **批量三不**：不 prune/不删除、不隐式 force、不触碰选择集外仓库。

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use git_engine::remote::{
    CredentialProvider, FetchOptions, GitRemote, PullOptions, PushOptions, RemoteError,
    RemoteEvent, RemoteOutcome, RunOptions,
};
use task_scheduler::{CancelToken, Outcome, Priority, Scheduler, TaskHandle};

use crate::credentials::HostCredentialBroker;
use crate::events::{BatchEvent, DEFAULT_EVENT_WINDOW, EventPump};
use crate::layout::{RepoLayout, resolve_repo_layout};
use crate::local::{LocalOutcome, LocalRunOptions, run_git_local};
use crate::locks::{RepoLocks, Semaphore};
use crate::operation::{
    AUTOSTASH_POP_ARGS, AUTOSTASH_PUSH_ARGS, DEFAULT_REMOTE, GitCommand, Operation, PUSH_REFSPEC,
    STASH_ARGS, STATUS_ARGS, autostash_plan, plan_with_config,
};
use crate::outcome::{BatchOutcome, BatchReport, BatchStatus, BatchSummary};
use crate::precheck::{
    DirtyPolicy, Precheck, PrecheckDecision, PrecheckError, PrecheckIssue, PrecheckOutcome,
    PrecheckRow, classify_repo, evaluate_precheck,
};
use crate::push_sync::{
    PushSyncOptions, PushSyncOutcome, push_with_autosync as run_push_with_autosync,
};
use crate::push_sync_config::PushSyncConfig;
use crate::request::{BatchRequest, BatchTask};
use crate::sync::{SyncClassification, SyncOptions, SyncOutcome, sync_repo};

/// 默认全局并发上限（plan §10.4：默认 4–8，可配）。
pub const DEFAULT_MAX_CONCURRENCY: usize = 6;
/// 默认单条 git 网络命令超时。
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(300);
/// 日志捕获上限（超出截断并标注；保留可展开日志的主体）。
const MAX_LOG_BYTES: usize = 512 * 1024;

#[derive(Default)]
struct EngineConfig {
    git_binary: String,
    extra_config: Vec<(String, String)>,
    max_concurrency: usize,
    timeout: Option<Duration>,
    event_window: Duration,
    credential_provider: Option<Arc<dyn CredentialProvider>>,
}

impl fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineConfig")
            .field("git_binary", &self.git_binary)
            .field("extra_config", &self.extra_config)
            .field("max_concurrency", &self.max_concurrency)
            .field("timeout", &self.timeout)
            .field("event_window", &self.event_window)
            .field("credential_provider", &self.credential_provider.is_some())
            .finish()
    }
}

struct EngineInner {
    config: Arc<EngineConfig>,
    scheduler: Arc<Scheduler>,
    locks: RepoLocks,
}

/// 批量引擎构造器。
pub struct BatchEngineBuilder {
    config: EngineConfig,
}

impl Default for BatchEngineBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl BatchEngineBuilder {
    /// 默认配置：`git`、并发 6、300s 命令超时、33ms 事件窗口、无凭据提供者。
    pub fn new() -> Self {
        Self {
            config: EngineConfig {
                git_binary: "git".into(),
                extra_config: Vec::new(),
                max_concurrency: DEFAULT_MAX_CONCURRENCY,
                timeout: Some(DEFAULT_COMMAND_TIMEOUT),
                event_window: DEFAULT_EVENT_WINDOW,
                credential_provider: None,
            },
        }
    }

    /// 覆盖 git 可执行入口（默认 `git`）。
    pub fn git_binary(mut self, binary: impl Into<String>) -> Self {
        self.config.git_binary = binary.into();
        self
    }

    /// 追加 `-c key=value` 配置（如清空 credential.helper 隔离系统 GCM）。
    pub fn extra_git_config(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.config.extra_config.push((key.into(), value.into()));
        self
    }

    /// 全局并发上限（至少 1；默认 6）。
    pub fn max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.config.max_concurrency = max_concurrency.max(1);
        self
    }

    /// 单条 git 命令超时（`None` = 不限时，取消令牌仍是出口）。
    pub fn timeout(mut self, timeout: Option<Duration>) -> Self {
        self.config.timeout = timeout;
        self
    }

    /// 事件批流窗口（默认 33ms；实际回调另受滚动 1 秒 ≤30 次约束）。
    pub fn event_window(mut self, window: Duration) -> Self {
        self.config.event_window = window;
        self
    }

    /// 底层凭据提供者；每次批量运行会为它包一层新的每主机缓存/串行代理。
    pub fn credential_provider(mut self, provider: Arc<dyn CredentialProvider>) -> Self {
        self.config.credential_provider = Some(provider);
        self
    }

    /// 构建引擎（启动 `task-scheduler` 工作池）。
    pub fn build(self) -> io::Result<BatchEngine> {
        let mut config = self.config;
        if config.max_concurrency == 0 {
            config.max_concurrency = 1;
        }
        if config.event_window.is_zero() {
            config.event_window = Duration::from_millis(1);
        }
        let workers = config.max_concurrency;
        let scheduler = Scheduler::builder()
            .workers(workers)
            .thread_name_prefix("batch-engine")
            .build()?;
        Ok(BatchEngine {
            inner: Arc::new(EngineInner {
                config: Arc::new(config),
                scheduler: Arc::new(scheduler),
                locks: RepoLocks::new(),
            }),
        })
    }
}

/// 预检表 / dry-run 报告（逐任务一行，命令精确列出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DryRunReport {
    /// 逐任务预检与计划行（顺序与请求一致）。
    pub rows: Vec<PrecheckRow>,
}

impl DryRunReport {
    /// 行数。
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// 批量操作引擎（克隆共享同一工作池与锁表）。
#[derive(Clone)]
pub struct BatchEngine {
    inner: Arc<EngineInner>,
}

impl fmt::Debug for BatchEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchEngine")
            .field("config", &self.inner.config)
            .field("locks", &self.inner.locks)
            .finish_non_exhaustive()
    }
}

impl BatchEngine {
    /// 构造器。
    pub fn builder() -> BatchEngineBuilder {
        BatchEngineBuilder::new()
    }

    /// 默认配置引擎。
    pub fn new() -> io::Result<Self> {
        Self::builder().build()
    }

    /// 当前并发上限。
    pub fn max_concurrency(&self) -> usize {
        self.inner.config.max_concurrency
    }

    /// 当前事件窗口。
    pub fn event_window(&self) -> Duration {
        self.inner.config.event_window
    }

    /// 单仓库预检（真实 git status + gitdir 状态文件；只读）。
    pub fn precheck(&self, repo: &Path) -> Result<Precheck, PrecheckError> {
        let layout = resolve_repo_layout(repo);
        let cancel = CancelToken::new();
        let config = &self.inner.config;
        match classify_repo(
            repo,
            &layout,
            &config.git_binary,
            &config.extra_config,
            config.timeout,
            &cancel,
        ) {
            PrecheckOutcome::Ready(precheck) => Ok(precheck),
            PrecheckOutcome::Failed(message) => Err(PrecheckError { message }),
            PrecheckOutcome::Cancelled => Err(PrecheckError {
                message: "precheck cancelled".into(),
            }),
        }
    }

    /// 预检表 + dry-run 命令列表（不执行任何写操作）。
    pub fn dry_run(&self, request: &BatchRequest) -> DryRunReport {
        let config = &self.inner.config;
        let cancel = CancelToken::new();
        let mut rows = Vec::with_capacity(request.tasks.len());
        for task in &request.tasks {
            let layout = resolve_repo_layout(&task.repo);
            let outcome = classify_repo(
                &task.repo,
                &layout,
                &config.git_binary,
                &config.extra_config,
                config.timeout,
                &cancel,
            );
            rows.push(row_from_precheck(task, outcome, &config.extra_config));
        }
        DryRunReport { rows }
    }

    /// 同步运行一次批量请求。
    pub fn run(&self, request: &BatchRequest) -> BatchReport {
        match self.start(request.clone(), |_| {}) {
            Ok(handle) => handle.wait(),
            Err(err) => failed_spawn_report(request, &err.to_string()),
        }
    }

    /// 带事件回调的同步运行。
    pub fn run_with_events<F>(&self, request: &BatchRequest, on_events: F) -> BatchReport
    where
        F: FnMut(Vec<BatchEvent>) + Send + 'static,
    {
        match self.start(request.clone(), on_events) {
            Ok(handle) => handle.wait(),
            Err(err) => failed_spawn_report(request, &err.to_string()),
        }
    }

    /// 启动异步批量运行，返回可取消句柄。
    ///
    /// `on_events` 在独立事件泵线程被调用，每次收到一批事件（限频 ≤30 次/秒）。
    pub fn start<F>(&self, request: BatchRequest, on_events: F) -> io::Result<BatchRunHandle>
    where
        F: FnMut(Vec<BatchEvent>) + Send + 'static,
    {
        let config = self.inner.config.clone();
        let scheduler = self.inner.scheduler.clone();
        let locks = self.inner.locks.clone();
        let pump = EventPump::new(config.event_window, on_events)?;
        let (wake_tx, wake_rx) = mpsc::channel::<Wake>();
        let (report_tx, report_rx) = mpsc::channel::<BatchReport>();
        let cancel = CancelToken::new();
        let fallback_request = request.clone();
        let broker = config
            .credential_provider
            .as_ref()
            .map(|provider| Arc::new(HostCredentialBroker::new(provider.clone())));
        let context = CoordContext {
            request,
            config,
            scheduler,
            locks,
            broker,
            pump,
            wake_rx,
            cancel: cancel.clone(),
        };
        let coordinator = thread::Builder::new()
            .name("batch-engine-coordinator".into())
            .spawn(move || {
                let report = run_coordinator(context);
                let _ = report_tx.send(report);
            })?;
        Ok(BatchRunHandle {
            cancel,
            wake_tx,
            report_rx: Some(report_rx),
            coordinator: Some(coordinator),
            finished: false,
            fallback_request,
        })
    }

    /// 仅重试上一次报告中状态为 `Failed` 的任务（保留逐仓操作与策略；
    /// `Skipped` / `Cancelled` 不重试）。
    pub fn retry_failed(&self, report: &BatchReport) -> BatchReport {
        let mut tasks = Vec::new();
        for (index, outcome) in report.outcomes.iter().enumerate() {
            if outcome.is_failed()
                && let Some(task) = report.request.tasks.get(index)
            {
                tasks.push(task.clone());
            }
        }
        let request = BatchRequest::from_tasks(tasks);
        self.run(&request)
    }

    /// 对单个仓库执行推送自动同步（docs/plan.md §10.11 B / issue #60）。
    ///
    /// 策略来自 `config`（全局默认 ← 仓库级覆盖）；git 可执行入口、超时、
    /// 额外 `-c` 配置与凭据提供者复用本引擎配置。
    pub fn push_with_autosync(&self, repo: &Path, config: &PushSyncConfig) -> PushSyncOutcome {
        let mut options = PushSyncOptions::from_config(config, repo);
        options.git_binary = self.inner.config.git_binary.clone();
        options.extra_config = self.inner.config.extra_config.clone();
        options.timeout = self.inner.config.timeout;
        options.credential_provider = self.inner.config.credential_provider.clone();
        run_push_with_autosync(repo, &options)
    }
}

#[derive(Debug, Clone, Copy)]
enum Wake {
    Cancel,
}

/// 可取消的批量运行句柄（`cancel()` 终止在途 git 进程树并把未启动项标 Cancelled）。
pub struct BatchRunHandle {
    cancel: CancelToken,
    wake_tx: Sender<Wake>,
    report_rx: Option<Receiver<BatchReport>>,
    coordinator: Option<JoinHandle<()>>,
    finished: bool,
    fallback_request: BatchRequest,
}

impl fmt::Debug for BatchRunHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchRunHandle")
            .field("cancelled", &self.cancel.is_cancelled())
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl BatchRunHandle {
    /// 请求取消（幂等）：取消在途任务句柄、标记排队项 Cancelled，并唤醒协调线程。
    pub fn cancel(&self) {
        self.cancel.cancel();
        let _ = self.wake_tx.send(Wake::Cancel);
    }

    /// 共享取消令牌克隆。
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// 是否已请求取消。
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// 等待批量运行结束并取回报告（会先刷出已排队事件）。
    pub fn wait(mut self) -> BatchReport {
        if let Some(coordinator) = self.coordinator.take() {
            let _ = coordinator.join();
        }
        self.finished = true;
        match self.report_rx.take() {
            Some(rx) => rx.recv().unwrap_or_else(|_| {
                failed_spawn_report(
                    &self.fallback_request,
                    "batch coordinator ended without a report",
                )
            }),
            None => failed_spawn_report(
                &self.fallback_request,
                "batch report channel already consumed",
            ),
        }
    }
}

impl Drop for BatchRunHandle {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel();
            if let Some(coordinator) = self.coordinator.take() {
                let _ = coordinator.join();
            }
        }
    }
}

struct CoordContext {
    request: BatchRequest,
    config: Arc<EngineConfig>,
    scheduler: Arc<Scheduler>,
    locks: RepoLocks,
    broker: Option<Arc<HostCredentialBroker>>,
    pump: EventPump,
    wake_rx: Receiver<Wake>,
    cancel: CancelToken,
}

#[derive(Clone)]
struct PendingTask {
    index: usize,
    task: BatchTask,
    layout: RepoLayout,
    commands: Vec<GitCommand>,
    auto_stash: bool,
    precheck_duration: Duration,
}

struct ActiveTask {
    handle: TaskHandle<BatchOutcome>,
    permit: crate::locks::SemaphorePermit,
    lock_key: String,
    task: BatchTask,
    started: Instant,
}

fn row_from_precheck(
    task: &BatchTask,
    outcome: PrecheckOutcome,
    extra_config: &[(String, String)],
) -> PrecheckRow {
    match outcome {
        PrecheckOutcome::Ready(precheck) => {
            let decision = evaluate_precheck(&task.operation, &precheck, &task.policy);
            let commands = commands_for_decision(task, &decision, extra_config);
            PrecheckRow {
                repo: task.repo.clone(),
                operation: task.operation.clone(),
                precheck: Some(precheck),
                error: None,
                decision,
                commands,
            }
        }
        PrecheckOutcome::Failed(message) => {
            let message = git_engine::redact_url_credentials(&message);
            PrecheckRow {
                repo: task.repo.clone(),
                operation: task.operation.clone(),
                precheck: None,
                error: Some(message.clone()),
                decision: PrecheckDecision::Fail {
                    error: format!("precheck failed: {message}"),
                    issues: Vec::new(),
                },
                commands: Vec::new(),
            }
        }
        PrecheckOutcome::Cancelled => PrecheckRow {
            repo: task.repo.clone(),
            operation: task.operation.clone(),
            precheck: None,
            error: Some("cancelled".into()),
            decision: PrecheckDecision::Fail {
                error: "precheck cancelled".into(),
                issues: Vec::new(),
            },
            commands: Vec::new(),
        },
    }
}

fn commands_for_decision(
    task: &BatchTask,
    decision: &PrecheckDecision,
    extra_config: &[(String, String)],
) -> Vec<GitCommand> {
    match decision {
        PrecheckDecision::Run => plan_with_config(&task.operation, extra_config),
        PrecheckDecision::RunWithAutoStash { .. } => {
            if matches!(task.operation, Operation::Sync) {
                plan_with_config(&task.operation, extra_config)
            } else {
                autostash_plan(&task.operation, extra_config)
            }
        }
        PrecheckDecision::Skip { .. } | PrecheckDecision::Fail { .. } => Vec::new(),
    }
}

fn run_coordinator(ctx: CoordContext) -> BatchReport {
    let CoordContext {
        request,
        config,
        scheduler,
        locks,
        broker,
        mut pump,
        wake_rx,
        cancel,
    } = ctx;
    let run_started = Instant::now();
    let total = request.tasks.len();
    pump.emit(BatchEvent::RunStarted { total });
    let mut outcomes: Vec<Option<BatchOutcome>> = (0..total).map(|_| None).collect();
    let mut pending: VecDeque<PendingTask> = VecDeque::new();

    // 1) 逐仓预检（可取消；默认跳过并标注原因，逐仓策略可改选）。
    for (index, task) in request.tasks.iter().enumerate() {
        if cancel.is_cancelled() {
            let outcome = cancelled_outcome(task, Duration::ZERO, "cancelled before precheck");
            pump.emit(BatchEvent::Finished {
                outcome: outcome.clone(),
            });
            outcomes[index] = Some(outcome);
            continue;
        }
        let layout = resolve_repo_layout(&task.repo);
        let started = Instant::now();
        let precheck_outcome = classify_repo(
            &task.repo,
            &layout,
            &config.git_binary,
            &config.extra_config,
            config.timeout,
            &cancel,
        );
        let precheck_duration = started.elapsed();

        if matches!(precheck_outcome, PrecheckOutcome::Cancelled) {
            let outcome = cancelled_outcome(task, precheck_duration, "cancelled during precheck");
            pump.emit(BatchEvent::Finished {
                outcome: outcome.clone(),
            });
            outcomes[index] = Some(outcome);
            continue;
        }

        let row = row_from_precheck(task, precheck_outcome, &config.extra_config);
        let decision = row.decision.clone();
        pump.emit(BatchEvent::Prechecked { row });
        if decision.is_runnable() {
            pending.push_back(PendingTask {
                index,
                task: task.clone(),
                layout,
                commands: commands_for_decision(task, &decision, &config.extra_config),
                auto_stash: matches!(decision, PrecheckDecision::RunWithAutoStash { .. }),
                precheck_duration,
            });
        } else {
            let (status, log, sync_classification, issues) = match decision {
                PrecheckDecision::Skip { reason, issues } => (
                    BatchStatus::Skipped {
                        reason: reason.clone(),
                    },
                    reason,
                    if issues
                        .iter()
                        .any(|issue| matches!(issue, PrecheckIssue::Dirty { .. }))
                    {
                        SyncClassification::SkippedDirty
                    } else if issues
                        .iter()
                        .any(|issue| matches!(issue, PrecheckIssue::NoUpstream))
                    {
                        SyncClassification::SkippedNoUpstream
                    } else {
                        SyncClassification::SkippedPrecheck
                    },
                    issues,
                ),
                PrecheckDecision::Fail { error, issues } => (
                    BatchStatus::Failed {
                        error: error.clone(),
                    },
                    error,
                    SyncClassification::Failed,
                    issues,
                ),
                PrecheckDecision::Run | PrecheckDecision::RunWithAutoStash { .. } => {
                    unreachable!("runnable decision handled above")
                }
            };
            let rebase = issues.iter().find_map(|issue| match issue {
                PrecheckIssue::InProgress(kind) => Some(*kind),
                _ => None,
            });
            let notes: Vec<String> = issues.iter().map(ToString::to_string).collect();
            let sync = if matches!(task.operation, Operation::Sync) {
                Some(SyncOutcome::from_precheck_skip(
                    task.repo.clone(),
                    sync_classification,
                    if notes.is_empty() {
                        vec![log.clone()]
                    } else {
                        notes
                    },
                    log.clone(),
                    precheck_duration,
                    rebase,
                ))
            } else {
                None
            };
            let outcome = BatchOutcome {
                repo: task.repo.clone(),
                operation: task.operation.clone(),
                status,
                duration: precheck_duration,
                log: redact(&log),
                sync,
            };
            pump.emit(BatchEvent::Finished {
                outcome: outcome.clone(),
            });
            outcomes[index] = Some(outcome);
        }
    }

    // 2) 调度循环：每仓库/每 gitdir 互斥 + 全局并发上限 + 取消。
    let semaphore = Semaphore::new(config.max_concurrency);
    let mut active: BTreeMap<usize, ActiveTask> = BTreeMap::new();
    let mut locked_gitdirs: HashSet<String> = HashSet::new();
    let mut drained_on_cancel = false;

    loop {
        if cancel.is_cancelled() && !drained_on_cancel {
            drained_on_cancel = true;
            for pending_task in pending.drain(..) {
                let outcome = cancelled_outcome(
                    &pending_task.task,
                    pending_task.precheck_duration,
                    "cancelled before start",
                );
                pump.emit(BatchEvent::Finished {
                    outcome: outcome.clone(),
                });
                outcomes[pending_task.index] = Some(outcome);
            }
            for active_task in active.values() {
                active_task.handle.cancel();
            }
        }

        if !drained_on_cancel {
            let mut cursor = 0usize;
            while cursor < pending.len() {
                if active.len() >= config.max_concurrency {
                    break;
                }
                if locked_gitdirs.contains(&pending[cursor].layout.lock_key) {
                    cursor += 1;
                    continue;
                }
                let Some(permit) = semaphore.try_acquire() else {
                    break;
                };
                let pending_task = pending.remove(cursor).expect("cursor in bounds");
                locked_gitdirs.insert(pending_task.layout.lock_key.clone());
                let task_for_worker = pending_task.clone();
                let config_worker = config.clone();
                let locks_worker = locks.clone();
                let broker_worker = broker.clone();
                let handle = scheduler.spawn(Priority::Background, move |token| {
                    execute_task(
                        &config_worker,
                        &locks_worker,
                        broker_worker.as_ref(),
                        &task_for_worker,
                        &token,
                    )
                });
                pump.emit(BatchEvent::Started {
                    repo: pending_task.task.repo.clone(),
                    operation: pending_task.task.operation.clone(),
                    commands: pending_task.commands.clone(),
                });
                active.insert(
                    pending_task.index,
                    ActiveTask {
                        handle,
                        permit,
                        lock_key: pending_task.layout.lock_key.clone(),
                        task: pending_task.task.clone(),
                        started: Instant::now(),
                    },
                );
            }
        }

        // 回收已结束的 worker（try_recv 非阻塞；取消的排队任务也会得到 Cancelled）。
        let indices: Vec<usize> = active.keys().copied().collect();
        for index in indices {
            let resolved = {
                let Some(entry) = active.get(&index) else {
                    continue;
                };
                match entry.handle.try_recv() {
                    Ok(Outcome::Completed(outcome)) => Some(outcome),
                    Ok(Outcome::Cancelled) => Some(cancelled_outcome(
                        &entry.task,
                        entry.started.elapsed(),
                        "cancelled",
                    )),
                    Ok(Outcome::Panicked(message)) => Some(failed_outcome(
                        &entry.task,
                        entry.started.elapsed(),
                        format!("task panicked: {message}"),
                    )),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => Some(failed_outcome(
                        &entry.task,
                        entry.started.elapsed(),
                        "task result channel disconnected".into(),
                    )),
                }
            };
            if let Some(outcome) = resolved {
                let entry = active.remove(&index).expect("active entry exists");
                locked_gitdirs.remove(&entry.lock_key);
                drop(entry.permit);
                pump.emit(BatchEvent::Finished {
                    outcome: outcome.clone(),
                });
                outcomes[index] = Some(outcome);
            }
        }

        if active.is_empty() && (pending.is_empty() || drained_on_cancel) {
            break;
        }
        match wake_rx.recv_timeout(Duration::from_millis(5)) {
            Ok(Wake::Cancel) => {
                if !cancel.is_cancelled() {
                    cancel.cancel();
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => thread::sleep(Duration::from_millis(5)),
        }
    }

    for (index, slot) in outcomes.iter_mut().enumerate() {
        if slot.is_none() {
            let outcome = cancelled_outcome(
                &request.tasks[index],
                Duration::ZERO,
                "cancelled before result was recorded",
            );
            pump.emit(BatchEvent::Finished {
                outcome: outcome.clone(),
            });
            *slot = Some(outcome);
        }
    }
    let final_outcomes: Vec<BatchOutcome> = outcomes
        .into_iter()
        .map(|slot| slot.expect("all outcome slots filled above"))
        .collect();
    let summary = BatchSummary::from_outcomes(&final_outcomes);
    let elapsed = run_started.elapsed();
    pump.emit(BatchEvent::RunFinished {
        summary: summary.clone(),
    });
    pump.finish();
    BatchReport {
        request,
        outcomes: final_outcomes,
        summary,
        elapsed,
    }
}

fn execute_task(
    config: &EngineConfig,
    locks: &RepoLocks,
    broker: Option<&Arc<HostCredentialBroker>>,
    pending: &PendingTask,
    token: &CancelToken,
) -> BatchOutcome {
    let task = &pending.task;
    if token.is_cancelled() {
        return cancelled_outcome(task, Duration::ZERO, "cancelled before start");
    }
    let started = Instant::now();
    let Some(_lock_guard) = locks.acquire(&pending.layout, token) else {
        return cancelled_outcome(
            task,
            started.elapsed(),
            "cancelled while waiting for repository/gitdir lock",
        );
    };
    let mut log = String::new();
    let (status, sync) = if matches!(task.operation, Operation::Sync) {
        execute_sync(config, broker, task, pending.auto_stash, token, &mut log)
    } else if pending.auto_stash && matches!(task.operation, Operation::Pull { .. }) {
        (
            execute_autostash_pull(config, broker, task, &pending.commands, token, &mut log),
            None,
        )
    } else {
        (
            execute_plain(config, broker, task, &pending.commands, token, &mut log),
            None,
        )
    };
    BatchOutcome {
        repo: task.repo.clone(),
        operation: task.operation.clone(),
        status,
        duration: started.elapsed(),
        log: redact(&log),
        sync,
    }
}

fn execute_sync(
    config: &EngineConfig,
    broker: Option<&Arc<HostCredentialBroker>>,
    task: &BatchTask,
    auto_stash: bool,
    token: &CancelToken,
    log: &mut String,
) -> (BatchStatus, Option<SyncOutcome>) {
    let mut options = SyncOptions::new()
        .dirty_policy(if auto_stash {
            DirtyPolicy::AutoStash
        } else {
            DirtyPolicy::Skip
        })
        .git_binary(config.git_binary.clone())
        .timeout(config.timeout)
        .cancel(token.clone());
    for (key, value) in &config.extra_config {
        options = options.extra_git_config(key.clone(), value.clone());
    }
    if let Some(broker) = broker {
        options = options.credential_provider(Arc::clone(broker) as Arc<dyn CredentialProvider>);
    }
    let outcome = sync_repo(&task.repo, &options);
    append_log(log, &outcome.log);
    let status = match outcome.classification {
        SyncClassification::Synced
        | SyncClassification::FastForwarded
        | SyncClassification::Rebased
        | SyncClassification::Aborted => BatchStatus::Success,
        SyncClassification::SkippedDirty
        | SyncClassification::SkippedNoUpstream
        | SyncClassification::SkippedPrecheck => BatchStatus::Skipped {
            reason: outcome.summary(),
        },
        SyncClassification::Conflict
        | SyncClassification::AuthFailed
        | SyncClassification::PushRejected
        | SyncClassification::Failed => BatchStatus::Failed {
            error: redact(&outcome.summary()),
        },
        SyncClassification::Cancelled => BatchStatus::Cancelled,
    };
    (status, Some(outcome))
}

fn execute_plain(
    config: &EngineConfig,
    broker: Option<&Arc<HostCredentialBroker>>,
    task: &BatchTask,
    commands: &[GitCommand],
    token: &CancelToken,
    log: &mut String,
) -> BatchStatus {
    match &task.operation {
        Operation::Fetch | Operation::Pull { .. } | Operation::Push { .. } => {
            if let Some(command) = commands.first() {
                append_log(log, &format!("$ {}", command));
            }
            let remote = build_remote(config, broker, &task.repo);
            run_remote(&remote, &task.operation, config, token, log)
        }
        Operation::Status | Operation::Stash => {
            if let Some(command) = commands.first() {
                append_log(log, &format!("$ {}", command));
            }
            let args: &[&str] = if matches!(task.operation, Operation::Status) {
                STATUS_ARGS
            } else {
                STASH_ARGS
            };
            run_local_op(config, &task.repo, args, token, log)
        }
        Operation::Sync => BatchStatus::Failed {
            error: "internal: sync operation reached plain runner".into(),
        },
    }
}

fn execute_autostash_pull(
    config: &EngineConfig,
    broker: Option<&Arc<HostCredentialBroker>>,
    task: &BatchTask,
    commands: &[GitCommand],
    token: &CancelToken,
    log: &mut String,
) -> BatchStatus {
    let opts = LocalRunOptions {
        git_binary: &config.git_binary,
        extra_config: &config.extra_config,
        timeout: config.timeout,
        cancel: token,
    };
    let push_command = commands.first().cloned().unwrap_or_else(|| {
        GitCommand::new(AUTOSTASH_PUSH_ARGS.iter().copied()).with_extra_config(&config.extra_config)
    });
    append_log(log, &format!("$ {push_command}"));
    let saved = match run_git_local(&task.repo, AUTOSTASH_PUSH_ARGS, &opts) {
        LocalOutcome::Exited {
            success: true,
            stdout,
            stderr,
            ..
        } => {
            append_log(log, &stdout);
            append_log(log, &stderr);
            let no_changes = stdout.contains("No local changes to save")
                || stderr.contains("No local changes to save");
            if no_changes {
                append_log(log, "auto-stash: no local changes to save");
            }
            !no_changes
        }
        LocalOutcome::Exited {
            success: false,
            code,
            stdout,
            stderr,
        } => {
            append_log(log, &stdout);
            append_log(log, &stderr);
            let error = format!(
                "auto-stash push failed (exit {code:?}): {}",
                local_detail(&stdout, &stderr)
            );
            append_log(log, &error);
            return BatchStatus::Failed {
                error: redact(&error),
            };
        }
        LocalOutcome::Cancelled => return BatchStatus::Cancelled,
        LocalOutcome::TimedOut { timeout } => {
            return BatchStatus::Failed {
                error: format!("auto-stash push timed out after {timeout:?}"),
            };
        }
        LocalOutcome::SpawnError(message) => {
            return BatchStatus::Failed {
                error: redact(&format!("auto-stash push spawn failed: {message}")),
            };
        }
    };

    if let Some(pull_command) = commands.get(1) {
        append_log(log, &format!("$ {pull_command}"));
    }
    let remote = build_remote(config, broker, &task.repo);
    let pull_status = run_remote(&remote, &task.operation, config, token, log);
    match pull_status {
        BatchStatus::Success => {
            if !saved {
                return BatchStatus::Success;
            }
            let pop_command = commands.get(2).cloned().unwrap_or_else(|| {
                GitCommand::new(AUTOSTASH_POP_ARGS.iter().copied())
                    .with_extra_config(&config.extra_config)
            });
            append_log(log, &format!("$ {pop_command}"));
            match run_git_local(&task.repo, AUTOSTASH_POP_ARGS, &opts) {
                LocalOutcome::Exited {
                    success: true,
                    stdout,
                    stderr,
                    ..
                } => {
                    append_log(log, &stdout);
                    append_log(log, &stderr);
                    append_log(log, "auto-stash restored");
                    BatchStatus::Success
                }
                LocalOutcome::Exited {
                    success: false,
                    code,
                    stdout,
                    stderr,
                } => {
                    append_log(log, &stdout);
                    append_log(log, &stderr);
                    let error = format!(
                        "pull succeeded but auto-stash pop failed (stash retained, exit {code:?}): {}",
                        local_detail(&stdout, &stderr)
                    );
                    append_log(log, &error);
                    BatchStatus::Failed {
                        error: redact(&error),
                    }
                }
                LocalOutcome::Cancelled => {
                    append_log(log, "auto-stash retained after cancellation during pop");
                    BatchStatus::Cancelled
                }
                LocalOutcome::TimedOut { timeout } => BatchStatus::Failed {
                    error: format!(
                        "auto-stash pop timed out after {timeout:?}; stash retained (git stash list)"
                    ),
                },
                LocalOutcome::SpawnError(message) => BatchStatus::Failed {
                    error: redact(&format!(
                        "auto-stash pop spawn failed: {message}; stash retained (git stash list)"
                    )),
                },
            }
        }
        other => {
            if saved {
                append_log(
                    log,
                    "auto-stash retained after unsuccessful pull (git stash list)",
                );
            }
            other
        }
    }
}

fn build_remote(
    config: &EngineConfig,
    broker: Option<&Arc<HostCredentialBroker>>,
    repo: &Path,
) -> GitRemote {
    let mut remote = GitRemote::open(repo).with_git_binary(config.git_binary.clone());
    for (key, value) in &config.extra_config {
        remote = remote.with_extra_config(key.clone(), value.clone());
    }
    if let Some(broker) = broker {
        remote = remote.with_credential_provider(Arc::clone(broker) as Arc<dyn CredentialProvider>);
    }
    remote
}

fn run_remote(
    remote: &GitRemote,
    operation: &Operation,
    config: &EngineConfig,
    token: &CancelToken,
    log: &mut String,
) -> BatchStatus {
    let run = RunOptions {
        cancel: token.clone(),
        timeout: config.timeout,
        poll_interval: Duration::from_millis(10),
    };
    let result = {
        let mut on_event = |event: RemoteEvent| match event {
            RemoteEvent::Progress(progress) => append_log(log, &progress.raw),
            RemoteEvent::Log(line) => append_log(log, &line),
        };
        match operation {
            Operation::Fetch => remote.fetch(
                FetchOptions {
                    remote: DEFAULT_REMOTE.into(),
                    refspec: None,
                    prune: false,
                    all_remotes: false,
                },
                &run,
                &mut on_event,
            ),
            Operation::Pull { strategy } => remote.pull(
                PullOptions {
                    remote: DEFAULT_REMOTE.into(),
                    branch: None,
                    strategy: *strategy,
                    autostash: false,
                },
                &run,
                &mut on_event,
            ),
            Operation::Push { force_with_lease } => remote.push(
                PushOptions {
                    remote: DEFAULT_REMOTE.into(),
                    branch: PUSH_REFSPEC.into(),
                    remote_branch: None,
                    set_upstream: false,
                    force_with_lease: *force_with_lease,
                },
                &run,
                &mut on_event,
            ),
            _ => {
                return BatchStatus::Failed {
                    error: "internal: non-remote operation reached remote runner".into(),
                };
            }
        }
    };
    match result {
        Ok(outcome) if outcome.is_success() => {
            append_log(log, &format!("result: {}", outcome.kind()));
            BatchStatus::Success
        }
        Ok(outcome) => {
            let message = remote_outcome_message(&outcome);
            let error = redact(&format!("{}: {message}", outcome.kind()));
            append_log(log, &format!("result: {error}"));
            BatchStatus::Failed { error }
        }
        Err(RemoteError::Cancelled) => BatchStatus::Cancelled,
        Err(error) => {
            let error = redact(&error.to_string());
            append_log(log, &format!("error: {error}"));
            BatchStatus::Failed { error }
        }
    }
}

fn run_local_op(
    config: &EngineConfig,
    repo: &Path,
    args: &[&str],
    token: &CancelToken,
    log: &mut String,
) -> BatchStatus {
    let opts = LocalRunOptions {
        git_binary: &config.git_binary,
        extra_config: &config.extra_config,
        timeout: config.timeout,
        cancel: token,
    };
    match run_git_local(repo, args, &opts) {
        LocalOutcome::Exited {
            success: true,
            stdout,
            stderr,
            ..
        } => {
            append_log(log, &stdout);
            append_log(log, &stderr);
            BatchStatus::Success
        }
        LocalOutcome::Exited {
            success: false,
            code,
            stdout,
            stderr,
        } => {
            append_log(log, &stdout);
            append_log(log, &stderr);
            let command = args.first().copied().unwrap_or("git");
            let error = format!(
                "git {command} failed (exit {code:?}): {}",
                local_detail(&stdout, &stderr)
            );
            append_log(log, &error);
            BatchStatus::Failed {
                error: redact(&error),
            }
        }
        LocalOutcome::Cancelled => BatchStatus::Cancelled,
        LocalOutcome::TimedOut { timeout } => BatchStatus::Failed {
            error: format!("git command timed out after {timeout:?}"),
        },
        LocalOutcome::SpawnError(message) => BatchStatus::Failed {
            error: redact(&format!("failed to spawn git: {message}")),
        },
    }
}

fn remote_outcome_message(outcome: &RemoteOutcome) -> String {
    match outcome {
        RemoteOutcome::Rejected { message }
        | RemoteOutcome::AuthFailed { message }
        | RemoteOutcome::Conflict { message } => message.clone(),
        _ => outcome.kind().to_string(),
    }
}

fn local_detail(stdout: &str, stderr: &str) -> String {
    for text in [stderr, stdout] {
        for line in text.lines() {
            let line = line.trim();
            if !line.is_empty() {
                return truncate_chars(line, 300);
            }
        }
    }
    "no output".into()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn append_log(log: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    if log.len() >= MAX_LOG_BYTES {
        return;
    }
    let remaining = MAX_LOG_BYTES - log.len();
    if text.len() <= remaining {
        log.push_str(text);
        if !text.ends_with('\n') {
            log.push('\n');
        }
    } else {
        let mut end = remaining;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        log.push_str(&text[..end]);
        log.push_str("\n…(log truncated)\n");
    }
}

fn redact(text: &str) -> String {
    git_engine::redact_url_credentials(text)
}

fn cancelled_outcome(task: &BatchTask, duration: Duration, log: &str) -> BatchOutcome {
    BatchOutcome {
        repo: task.repo.clone(),
        operation: task.operation.clone(),
        status: BatchStatus::Cancelled,
        duration,
        log: redact(log),
        sync: None,
    }
}

fn failed_outcome(task: &BatchTask, duration: Duration, error: String) -> BatchOutcome {
    let error = redact(&error);
    BatchOutcome {
        repo: task.repo.clone(),
        operation: task.operation.clone(),
        status: BatchStatus::Failed {
            error: error.clone(),
        },
        duration,
        log: error,
        sync: None,
    }
}

fn failed_spawn_report(request: &BatchRequest, error: &str) -> BatchReport {
    let error = redact(error);
    let outcomes: Vec<BatchOutcome> = request
        .tasks
        .iter()
        .map(|task| BatchOutcome {
            repo: task.repo.clone(),
            operation: task.operation.clone(),
            status: BatchStatus::Failed {
                error: error.clone(),
            },
            duration: Duration::ZERO,
            log: error.clone(),
            sync: None,
        })
        .collect();
    let summary = BatchSummary::from_outcomes(&outcomes);
    BatchReport {
        request: request.clone(),
        outcomes,
        summary,
        elapsed: Duration::ZERO,
    }
}
