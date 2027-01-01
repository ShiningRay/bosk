//! 后台运行时：计时线程 + 工作线程池（docs/plan.md §10.12「调度 / 不阻塞 UI」）。
//!
//! - 计时线程按 `poll_interval` 上限定期醒来（另由完成/唤醒/停止消息即时
//!   唤醒），读注入时钟、调用 [`ScheduleCore::tick`]，把到期任务提交给
//!   [`task_scheduler::Scheduler`] 工作池（线程数 = 全局并发上限）。
//! - 同步阻塞的 git fetch 只在工作线程执行，调用方线程（UI）只接触内存
//!   状态快照 / 回调，不等待网络。
//! - [`SyncScheduler::stop`]（以及 `Drop`）取消全局 [`CancelToken`]、停止
//!   计时线程并 join 工作池——drop 返回后无计时线程 / 工作线程残留。
//! - 可选把状态快照写入 `<state-dir>/fetch-status.json`（`persist_status`）。

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use task_scheduler::{CancelToken, Priority, Scheduler};

use crate::clock::{Clock, SystemClock, TimestampMs};
use crate::config::{FetchScheduleConfig, ScheduleAction, ScheduleStore};
use crate::core::{DispatchTask, ScheduleCore, SchedulerOptions};
use crate::driver::{
    AlwaysOnline, BatchQuickSyncDriver, Connectivity, FetchDriver, GitFetchDriver, QuickSyncDriver,
};
use crate::status::{FailureReason, FetchStatus, UpdateOutcome, UpdateStatus};

/// 状态变化回调（在计时线程或调用 `set_config`/`set_repos` 的线程上触发；
/// 实现应快速、非阻塞，例如转发 UI 刷新）。
pub type StatusCallback = Arc<dyn Fn(&FetchStatus) + Send + Sync>;

struct Completion {
    attempt_id: u64,
    outcome: UpdateOutcome,
    finished_at_ms: TimestampMs,
}

enum Control {
    Wake,
    Stop,
    Completion(Completion),
}

/// [`SyncScheduler`] 构造器。
pub struct SyncSchedulerBuilder {
    config: FetchScheduleConfig,
    repos: Vec<PathBuf>,
    options: SchedulerOptions,
    clock: Arc<dyn Clock>,
    driver: Arc<dyn FetchDriver>,
    sync_driver: Arc<dyn QuickSyncDriver>,
    connectivity: Arc<dyn Connectivity>,
    store: Option<ScheduleStore>,
    on_status: Option<StatusCallback>,
}

impl Default for SyncSchedulerBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncSchedulerBuilder {
    /// 默认配置（15 分钟、启用、无仓库、系统时钟、真实 git 驱动）。
    pub fn new() -> Self {
        Self {
            config: FetchScheduleConfig::default(),
            repos: Vec::new(),
            options: SchedulerOptions::default(),
            clock: Arc::new(SystemClock),
            driver: Arc::new(GitFetchDriver::new()),
            sync_driver: Arc::new(BatchQuickSyncDriver::new()),
            connectivity: Arc::new(AlwaysOnline),
            store: None,
            on_status: None,
        }
    }

    /// 配置（全局 + 仓库覆盖）。
    pub fn config(mut self, config: FetchScheduleConfig) -> Self {
        self.config = config;
        self
    }

    /// 注册仓库路径集合。
    pub fn repos(mut self, repos: Vec<PathBuf>) -> Self {
        self.repos = repos;
        self
    }

    /// 调度选项（并发、错峰窗口、跳跃阈值、轮询粒度、状态持久化开关）。
    pub fn options(mut self, options: SchedulerOptions) -> Self {
        self.options = options;
        self
    }

    /// 注入时钟（测试用 [`crate::clock::ManualClock`]）。
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// 注入 fetch 驱动（测试用脚本化驱动；默认 [`GitFetchDriver`]）。
    pub fn driver(mut self, driver: Arc<dyn FetchDriver>) -> Self {
        self.driver = driver;
        self
    }

    /// 注入 Quick Sync 驱动（测试用脚本化驱动；默认复用 batch-engine）。
    pub fn sync_driver(mut self, sync_driver: Arc<dyn QuickSyncDriver>) -> Self {
        self.sync_driver = sync_driver;
        self
    }

    /// 注入连接性探测（离线状态处理）。
    pub fn connectivity(mut self, connectivity: Arc<dyn Connectivity>) -> Self {
        self.connectivity = connectivity;
        self
    }

    /// 配置/状态持久化存储（`<state-dir>`）；设置后 `set_config` 会保存配置，
    /// 且在 `persist_status` 开启时写状态快照。
    pub fn store(mut self, store: ScheduleStore) -> Self {
        self.store = Some(store);
        self
    }

    /// 每次状态变化回调。
    pub fn on_status(mut self, callback: StatusCallback) -> Self {
        self.on_status = Some(callback);
        self
    }

    /// 启动计时线程与工作池。
    pub fn build(self) -> io::Result<SyncScheduler> {
        let options = self.options.normalized();
        let started_at = self.clock.now_ms();
        let core = ScheduleCore::new(self.config, options.clone(), &self.repos, started_at);
        let workers = Arc::new(
            Scheduler::builder()
                .workers(options.max_concurrency)
                .thread_name_prefix("sync-fetch")
                .build()?,
        );
        let (tx, rx) = mpsc::channel();
        let cancel = CancelToken::new();
        let core = Arc::new(Mutex::new(core));
        let timer = {
            let core = core.clone();
            let clock = self.clock.clone();
            let driver = self.driver.clone();
            let sync_driver = self.sync_driver.clone();
            let connectivity = self.connectivity.clone();
            let workers = workers.clone();
            let store = self.store.clone();
            let on_status = self.on_status.clone();
            let tx_for_timer = tx.clone();
            let cancel_for_timer = cancel.clone();
            let timer_options = options.clone();
            thread::Builder::new()
                .name("sync-scheduler-timer".into())
                .spawn(move || {
                    timer_loop(
                        TimerContext {
                            core,
                            clock,
                            driver,
                            sync_driver,
                            connectivity,
                            workers,
                            tx: tx_for_timer,
                            store,
                            on_status,
                            options: timer_options,
                            cancel: cancel_for_timer,
                        },
                        rx,
                    );
                })?
        };
        Ok(SyncScheduler {
            core,
            clock: self.clock,
            tx,
            cancel,
            workers,
            timer: Mutex::new(Some(timer)),
            stopped: AtomicBool::new(false),
            store: self.store,
            options,
        })
    }
}

/// 定时 fetch 后台运行时（见模块文档）。
pub struct SyncScheduler {
    core: Arc<Mutex<ScheduleCore>>,
    clock: Arc<dyn Clock>,
    tx: Sender<Control>,
    cancel: CancelToken,
    workers: Arc<Scheduler>,
    timer: Mutex<Option<JoinHandle<()>>>,
    stopped: AtomicBool,
    store: Option<ScheduleStore>,
    options: SchedulerOptions,
}

impl std::fmt::Debug for SyncScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncScheduler")
            .field("stopped", &self.stopped.load(Ordering::SeqCst))
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl SyncScheduler {
    /// 构造器。
    pub fn builder() -> SyncSchedulerBuilder {
        SyncSchedulerBuilder::new()
    }

    /// 当前配置（克隆）。
    pub fn config(&self) -> FetchScheduleConfig {
        let core = self.lock_core();
        core.config().clone()
    }

    /// 全部仓库状态快照（按仓库 key 排序）。
    pub fn statuses(&self) -> Vec<FetchStatus> {
        let core = self.lock_core();
        core.statuses()
    }

    /// 单仓库状态快照。
    pub fn status(&self, repo: &Path) -> Option<FetchStatus> {
        let core = self.lock_core();
        core.status_for(repo)
    }

    /// 全部仓库定时更新状态快照（按仓库 key 排序）。
    pub fn update_statuses(&self) -> Vec<UpdateStatus> {
        let core = self.lock_core();
        core.update_statuses()
    }

    /// 单仓库定时更新状态快照。
    pub fn update_status(&self, repo: &Path) -> Option<UpdateStatus> {
        let core = self.lock_core();
        core.update_status_for(repo)
    }

    /// 替换配置；若配置了 [`ScheduleStore`]，同步写回 `fetch-schedule.json`。
    pub fn set_config(&self, config: FetchScheduleConfig) -> io::Result<()> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "sync scheduler is stopped",
            ));
        }
        let now = self.clock.now_ms();
        {
            let mut core = self.lock_core();
            core.set_config(config.clone(), now);
        }
        if let Some(store) = &self.store {
            store.save(&config)?;
        }
        self.wake();
        Ok(())
    }

    /// 替换仓库集合（保留既有仓库状态；新仓库按错峰窗口分配首次 due）。
    pub fn set_repos(&self, repos: &[PathBuf]) -> io::Result<()> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "sync scheduler is stopped",
            ));
        }
        let now = self.clock.now_ms();
        {
            let mut core = self.lock_core();
            core.set_repos(repos, now);
        }
        self.wake();
        Ok(())
    }

    /// 立即唤醒计时线程重新评估到期任务（注入时钟 / 手动驱动测试用）。
    pub fn wake(&self) {
        let _ = self.tx.send(Control::Wake);
    }

    /// 停止调度器（幂等）：取消进行中的 fetch、停止并 join 计时线程、关停
    /// 工作线程池。`Drop` 也会调用它。
    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancel.cancel();
        let _ = self.tx.send(Control::Stop);
        let timer = self
            .timer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = timer {
            let _ = handle.join();
        }
        self.workers.shutdown();
    }

    /// 是否已停止。
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// 生效的调度选项（已归一并用于运行时）。
    pub fn options(&self) -> &SchedulerOptions {
        &self.options
    }

    /// 状态文件路径（若配置了存储）。
    pub fn status_path(&self) -> Option<PathBuf> {
        self.store.as_ref().map(ScheduleStore::status_path)
    }

    /// 定时更新状态文件路径（若配置了存储）。
    pub fn update_status_path(&self) -> Option<PathBuf> {
        self.store.as_ref().map(ScheduleStore::update_status_path)
    }

    fn lock_core(&self) -> std::sync::MutexGuard<'_, ScheduleCore> {
        self.core
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for SyncScheduler {
    fn drop(&mut self) {
        self.stop();
    }
}

struct TimerContext {
    core: Arc<Mutex<ScheduleCore>>,
    clock: Arc<dyn Clock>,
    driver: Arc<dyn FetchDriver>,
    sync_driver: Arc<dyn QuickSyncDriver>,
    connectivity: Arc<dyn Connectivity>,
    workers: Arc<Scheduler>,
    tx: Sender<Control>,
    store: Option<ScheduleStore>,
    on_status: Option<StatusCallback>,
    options: SchedulerOptions,
    cancel: CancelToken,
}

fn timer_loop(context: TimerContext, rx: Receiver<Control>) {
    let poll_ms = u64::try_from(context.options.poll_interval.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    loop {
        if context.cancel.is_cancelled() {
            break;
        }
        // 先吸收所有已到达消息（完成 / 唤醒 / 停止）。
        let mut stop = false;
        loop {
            match rx.try_recv() {
                Ok(Control::Stop) => {
                    stop = true;
                    break;
                }
                Ok(Control::Wake) => {}
                Ok(Control::Completion(completion)) => {
                    apply_completion(&context, completion);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    stop = true;
                    break;
                }
            }
        }
        if stop || context.cancel.is_cancelled() {
            break;
        }

        let now_ms = context.clock.now_ms();
        let online = context.connectivity.is_online();
        let (dispatches, updates, next_wake) = {
            let mut core = lock_core(&context.core);
            let tick = core.tick(now_ms, online);
            let next_wake = core.next_wake_ms(now_ms);
            (tick.dispatches, tick.status_updates, next_wake)
        };
        if !updates.is_empty() {
            if let Some(callback) = &context.on_status {
                for status in &updates {
                    callback(status);
                }
            }
            persist_status(
                &context.core,
                context.store.as_ref(),
                context.options.persist_status,
                now_ms,
            );
        }
        for task in dispatches {
            spawn_task(&context, task);
        }

        let wait_ms = match next_wake {
            Some(due) => u64::try_from(due.saturating_sub(now_ms))
                .unwrap_or(0)
                .min(poll_ms)
                .max(1),
            None => poll_ms,
        };
        match rx.recv_timeout(Duration::from_millis(wait_ms)) {
            Ok(Control::Stop) => break,
            Ok(Control::Wake) => continue,
            Ok(Control::Completion(completion)) => apply_completion(&context, completion),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn spawn_task(context: &TimerContext, task: DispatchTask) {
    let driver = context.driver.clone();
    let sync_driver = context.sync_driver.clone();
    let clock = context.clock.clone();
    let cancel = context.cancel.clone();
    let tx = context.tx.clone();
    let attempt_id = task.attempt_id;
    let request = task.request;
    let action = task.action;
    let handle = context
        .workers
        .spawn(Priority::Background, move |_pool_token| {
            let outcome = if cancel.is_cancelled() {
                UpdateOutcome::Failed(FailureReason::cancelled())
            } else {
                match catch_unwind(AssertUnwindSafe(|| match action {
                    ScheduleAction::FetchOnly => driver.update(&request, &cancel),
                    ScheduleAction::QuickSync => sync_driver.quick_sync(&request, &cancel),
                })) {
                    Ok(outcome) => outcome,
                    Err(_) => UpdateOutcome::Failed(FailureReason::other("update driver panicked")),
                }
            };
            let finished_at_ms = clock.now_ms();
            let _ = tx.send(Control::Completion(Completion {
                attempt_id,
                outcome,
                finished_at_ms,
            }));
        });
    handle.detach();
}

fn apply_completion(context: &TimerContext, completion: Completion) {
    let status = {
        let mut core = lock_core(&context.core);
        let update = core.complete_update(
            completion.attempt_id,
            completion.outcome,
            completion.finished_at_ms,
        );
        update.and_then(|update| core.status_for(&update.repo))
    };
    let Some(status) = status else {
        return;
    };
    if let Some(callback) = &context.on_status {
        callback(&status);
    }
    persist_status(
        &context.core,
        context.store.as_ref(),
        context.options.persist_status,
        completion.finished_at_ms,
    );
}

fn persist_status(
    core: &Arc<Mutex<ScheduleCore>>,
    store: Option<&ScheduleStore>,
    enabled: bool,
    saved_at_ms: TimestampMs,
) {
    if !enabled {
        return;
    }
    let Some(store) = store else {
        return;
    };
    let statuses = {
        let core = lock_core(core);
        core.statuses()
    };
    let _ = store.save_status(&statuses, Some(saved_at_ms));
    let updates = {
        let core = lock_core(core);
        core.update_statuses()
    };
    let _ = store.save_update_status(&updates, Some(saved_at_ms));
}

fn lock_core(core: &Arc<Mutex<ScheduleCore>>) -> std::sync::MutexGuard<'_, ScheduleCore> {
    core.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
