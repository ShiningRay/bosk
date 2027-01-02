//! 与 `task-scheduler` 集成的定时更新检查。
//!
//! **只检查与提示，绝不自动下载、安装或重启**：定时器到期只调用
//! [`crate::Updater::check_with_cancel`]，把 [`CheckOutcome`] 封装成 [`UpdateEvent`]
//! 投递到 channel（或一次性任务 `TaskHandle`），由 UI 决定何时提示用户、何时显式下载/
//! 安装。支持 [`task_scheduler::CancelToken`] 取消与线程干净退出。

use std::{
    sync::Arc,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use task_scheduler::{CancelToken, Outcome, Priority, Scheduler, TaskHandle};

use crate::{
    Updater,
    config::UpdaterConfig,
    error::UpdaterError,
    manifest::{CheckOutcome, UpdateAvailable},
    rollout::{NotInRollout, RollbackDirective, UpdateBlocked},
};

/// 定时更新检查投递给 UI 的事件。
// 与 `CheckOutcome` 一致：保留未装箱载荷让调用方直接匹配字段；事件仅在 UI 侧短暂持有。
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateEvent {
    /// 一轮后台检查开始。
    CheckStarted,
    /// 发现新版本（仅提示，未下载未安装）。
    UpdateAvailable(UpdateAvailable),
    /// 已是最新版本。
    UpToDate,
    /// 有新版本但未命中灰度发布（不下载不安装）。
    NotInRollout(NotInRollout),
    /// 有新版本但处于版本冻结期（不下载不安装）。
    Frozen(UpdateBlocked),
    /// 当前版本已被撤回（yanked），需回滚到旧版本备份/安全版本。
    RollbackRequired(RollbackDirective),
    /// 检查失败（网络/超时/解析等错误消息）。
    CheckFailed(String),
}

/// 提交一次一次性检查任务到已有的 [`task_scheduler::Scheduler`] 工作池。
///
/// 返回的 [`TaskHandle`] 支持 `.cancel()`（drop 默认也取消）与 `.join()`；
/// 取消令牌贯穿 manifest HTTP 请求。
pub fn schedule_check_once(
    config: UpdaterConfig,
    pool: &Scheduler,
    priority: Priority,
) -> TaskHandle<Result<CheckOutcome, UpdaterError>> {
    pool.spawn(priority, move |token| {
        let updater = Updater::new(config)?;
        updater.check_with_cancel(&token)
    })
}

/// 后台周期更新检查器（内部使用 `task_scheduler::Scheduler` 执行检查任务）。
///
/// - `start` 仅在 `auto_check_enabled == true` 时启动计时线程；为 false 时不做任何请求。
/// - 到期只在池上运行 `check`，绝不调用 `download` 或 `install`。
/// - Drop / `stop()` 取消当前在跑的检查并 join 计时线程。
pub struct PeriodicUpdateChecker {
    stop_token: CancelToken,
    timer_handle: Option<JoinHandle<()>>,
    rx: mpsc::Receiver<UpdateEvent>,
    pool: Arc<Scheduler>,
    enabled: bool,
}

impl PeriodicUpdateChecker {
    /// 启动周期检查器。
    ///
    /// - `auto_check_enabled`：通常传 `settings.auto_check`；为 false 时返回的对象 `is_running()`
    ///   为 false 且不发任何请求。
    /// - `interval`：两轮检查之间的间隔（若为 0 自动夹到至少 50ms 防忙循环）。
    /// - `initial_delay`：首次检查前的延迟（便于应用启动稳定后再查）。
    pub fn start(
        config: UpdaterConfig,
        auto_check_enabled: bool,
        interval: Duration,
        initial_delay: Duration,
    ) -> Result<Self, UpdaterError> {
        config.validate()?;
        let pool = Arc::new(
            Scheduler::builder()
                .workers(1)
                .thread_name_prefix("bosk-update-check-worker")
                .build()
                .map_err(UpdaterError::Io)?,
        );
        let stop_token = CancelToken::new();
        let (tx, rx) = mpsc::channel::<UpdateEvent>();

        let mut timer_handle = None;
        if auto_check_enabled {
            let token_for_thread = stop_token.clone();
            let pool_for_thread = pool.clone();
            let interval = interval.max(Duration::from_millis(50));
            timer_handle = Some(
                thread::Builder::new()
                    .name("bosk-update-check-timer".to_string())
                    .spawn(move || {
                        if !sleep_interruptible(initial_delay, &token_for_thread) {
                            return;
                        }
                        while !token_for_thread.is_cancelled() {
                            if tx.send(UpdateEvent::CheckStarted).is_err() {
                                break;
                            }
                            let cfg = config.clone();
                            let handle =
                                pool_for_thread.spawn(Priority::Background, move |task_token| {
                                    let updater = Updater::new(cfg)?;
                                    updater.check_with_cancel(&task_token)
                                });
                            // 定时线程把结果取回转发给 UI 事件 channel；同时把 task_token
                            // 绑定到 stop_token，停止定时器时立即取消进行中的 HTTP 请求。
                            let stop_watch = token_for_thread.clone();
                            let result: Result<CheckOutcome, UpdaterError> = loop {
                                if stop_watch.is_cancelled() {
                                    handle.cancel();
                                }
                                match handle.try_recv() {
                                    Ok(outcome) => match outcome {
                                        Outcome::Completed(r) => break r,
                                        Outcome::Cancelled => break Err(UpdaterError::Cancelled),
                                        Outcome::Panicked(msg) => {
                                            break Err(UpdaterError::Transport {
                                                context: "定时检查任务 panic".to_string(),
                                                message: msg,
                                            });
                                        }
                                    },
                                    Err(mpsc::TryRecvError::Empty) => {
                                        thread::sleep(Duration::from_millis(20));
                                    }
                                    Err(mpsc::TryRecvError::Disconnected) => {
                                        break Err(UpdaterError::Transport {
                                            context: "定时检查任务通道断开".to_string(),
                                            message: "worker channel disconnected".to_string(),
                                        });
                                    }
                                }
                            };

                            if token_for_thread.is_cancelled() {
                                break;
                            }
                            let event = match result {
                                Ok(CheckOutcome::UpdateAvailable(u)) => {
                                    UpdateEvent::UpdateAvailable(u)
                                }
                                Ok(CheckOutcome::UpToDate) => UpdateEvent::UpToDate,
                                Ok(CheckOutcome::NotInRollout(n)) => UpdateEvent::NotInRollout(n),
                                Ok(CheckOutcome::Frozen(b)) => UpdateEvent::Frozen(b),
                                Ok(CheckOutcome::RollbackRequired(d)) => {
                                    UpdateEvent::RollbackRequired(d)
                                }
                                Err(UpdaterError::Cancelled) => {
                                    if token_for_thread.is_cancelled() {
                                        break;
                                    }
                                    UpdateEvent::CheckFailed("检查被取消".to_string())
                                }
                                Err(e) => UpdateEvent::CheckFailed(e.to_string()),
                            };
                            if tx.send(event).is_err() {
                                break;
                            }
                            if !sleep_interruptible(interval, &token_for_thread) {
                                break;
                            }
                        }
                    })
                    .map_err(UpdaterError::Io)?,
            );
        }

        Ok(Self {
            stop_token,
            timer_handle,
            rx,
            pool,
            enabled: auto_check_enabled,
        })
    }

    /// 计时线程是否在运行（`auto_check_enabled=false` 时为 false）。
    pub fn is_running(&self) -> bool {
        self.enabled && self.timer_handle.is_some()
    }

    /// 底层取消令牌（调用 `cancel()` 可立即停止）。
    pub fn cancel_token(&self) -> CancelToken {
        self.stop_token.clone()
    }

    /// 非阻塞取一个事件。
    pub fn try_recv(&self) -> Result<UpdateEvent, mpsc::TryRecvError> {
        self.rx.try_recv()
    }

    /// 带超时等待一个事件。
    pub fn recv_timeout(&self, timeout: Duration) -> Result<UpdateEvent, mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    /// 停止定时器并回收线程与工作池。
    pub fn stop(mut self) {
        self.stop_internal();
    }

    fn stop_internal(&mut self) {
        self.stop_token.cancel();
        if let Some(handle) = self.timer_handle.take() {
            let _ = handle.join();
        }
        self.pool.shutdown();
    }
}

impl Drop for PeriodicUpdateChecker {
    fn drop(&mut self) {
        self.stop_internal();
    }
}

fn sleep_interruptible(duration: Duration, token: &CancelToken) -> bool {
    let deadline = std::time::Instant::now() + duration;
    while std::time::Instant::now() < deadline {
        if token.is_cancelled() {
            return false;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        thread::sleep(remaining.min(Duration::from_millis(50)));
    }
    !token.is_cancelled()
}

/// 检查 `Outcome` 辅助转换（供调用方处理一次性 TaskHandle 结果）。
pub fn outcome_into_result<T>(outcome: Outcome<T>) -> Result<Option<T>, UpdaterError> {
    match outcome {
        Outcome::Completed(v) => Ok(Some(v)),
        Outcome::Cancelled => Ok(None),
        Outcome::Panicked(msg) => Err(UpdaterError::Transport {
            context: "task-scheduler 任务 panic".to_string(),
            message: msg,
        }),
    }
}
