//! 流式提交读取：[`CommitStream`] 句柄、事件与聚合泵。
//!
//! 取消语义（issue #10）：① 接收端断开——通道 send 失败即停线程；
//! ② 显式 [`CommitStream::cancel`]——原子标记，读取线程在下一个提交边界
//!（逐提交检查）停止。两条路径都会置位 stopped 标志，宿主可用
//! [`CommitStream::wait_stopped`] 观察线程收尾。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crate::error::EngineError;
use crate::model::CommitRow;

/// 流事件：批量数据 / 完成 / 失败。
#[derive(Debug)]
pub enum StreamEvent {
    /// [`start_index`] 起的连续 [`rows`]（按行序）。
    Batch {
        start_index: usize,
        rows: Vec<CommitRow>,
    },
    /// 全部读取完成（engine 侧 walk 总耗时供埋点；`cutoff_applied` 透出
    /// generation cutoff 是否真实生效）。
    Done {
        total: usize,
        elapsed_ms: u128,
        cutoff_applied: bool,
    },
    Error(EngineError),
}

/// 聚合泵回调收到的事件（非 `Error` 路径）。
#[derive(Debug)]
pub enum DrainEvent {
    Batch {
        start_index: usize,
        rows: Vec<CommitRow>,
    },
    Done {
        total: usize,
        elapsed_ms: u128,
        cutoff_applied: bool,
    },
}

/// [`drain_available`] 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainOutcome {
    /// 通道已完结（Done/断开）。
    Finished,
    /// 仍有批次在路上，稍后再来。
    Pending,
    /// 读取失败/被取消，携带错误串。
    Failed(String),
}

/// 流式读取句柄：持有接收端与线程状态；drop 即取消（接收端断开路径）。
#[derive(Debug)]
pub struct CommitStream {
    rx: Receiver<StreamEvent>,
    stopped: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
}

impl CommitStream {
    pub(crate) fn new(
        rx: Receiver<StreamEvent>,
        stopped: Arc<AtomicBool>,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        Self {
            rx,
            stopped,
            cancel,
        }
    }

    /// 显式取消：读取线程在下一个提交边界停止（逐提交检查原子标记）。
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// 读取线程是否已退出（无论完成、失败还是取消）。
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// 线程退出标志的共享副本（宿主可自行轮询/Join 观测）。
    pub fn stopped_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stopped)
    }

    /// 阻塞等待线程退出；返回是否在超时前退出。
    pub fn wait_stopped(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !self.is_stopped() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }

    /// 放弃接收端（断开路径：producer 下一次 send 失败即停线程）。
    pub fn into_receiver(self) -> Receiver<StreamEvent> {
        let Self { rx, .. } = self;
        rx
    }
}

/// 非阻塞取走当前可用的事件（UI 每次唤醒调用一次；每聚合一批只 notify 一次）。
pub fn drain_available(
    stream: &CommitStream,
    mut on_event: impl FnMut(DrainEvent),
) -> DrainOutcome {
    loop {
        match stream.rx.try_recv() {
            Ok(StreamEvent::Batch { start_index, rows }) => {
                on_event(DrainEvent::Batch { start_index, rows })
            }
            Ok(StreamEvent::Done {
                total,
                elapsed_ms,
                cutoff_applied,
            }) => {
                on_event(DrainEvent::Done {
                    total,
                    elapsed_ms,
                    cutoff_applied,
                });
                return DrainOutcome::Finished;
            }
            Err(TryRecvError::Disconnected) => return DrainOutcome::Finished,
            Err(TryRecvError::Empty) => return DrainOutcome::Pending,
            Ok(StreamEvent::Error(err)) => return DrainOutcome::Failed(err.to_string()),
        }
    }
}
