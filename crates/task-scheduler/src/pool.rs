//! 工作线程池与可取消任务句柄（docs/plan.md §6.1「任务调度」，issue #14）。
//!
//! - 可配置 worker 数（默认 = [`std::thread::available_parallelism`]，最少 1）；
//! - 提交任务返回 [`TaskHandle`]：`cancel()` 或直接 drop 句柄即取消（`detach()` 豁免）；
//! - 任务闭包收到 [`CancelToken`]（可克隆、cheap）做协作式取消；
//! - 优先级队列调度：[`Priority::Interactive`] > [`Priority::Normal`] > [`Priority::Background`]，
//!   同优先级按提交顺序（FIFO）；
//! - panic 隔离：任务 panic 不拖垮 worker（`catch_unwind`），以 [`Outcome::Panicked`]
//!   上报，并可通过 [`SchedulerBuilder::on_panic`] 观测、在 [`Scheduler::stats`] 计数；
//! - 取消后任务结果不再投递：即使闭包已算完，`join()` 也只得到 [`Outcome::Cancelled`]；
//! - [`Scheduler::spawn_latest`]：配合 [`LatestSlot`](crate::LatestSlot) 的「最新任务」模式
//!   （切换 commit 即取消旧任务）。

use std::any::Any;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::Ordering::AcqRel;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::cancel::CancelToken;
use crate::latest::{LatestHandle, LatestSlot};

/// 任务优先级：`Interactive > Normal > Background`（优先级队列调度）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    /// 后台批处理（预取、索引、统计），可被任何交互任务插队。
    Background,
    /// 常规任务。
    #[default]
    Normal,
    /// 用户正在等待的任务（切换 commit 后的 diff 等），最优先执行。
    Interactive,
}

impl Priority {
    /// 优先级名称（日志/观测用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Priority::Background => "background",
            Priority::Normal => "normal",
            Priority::Interactive => "interactive",
        }
    }
}

/// 任务结果（issue #14：取消后结果不再投递）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome<T> {
    /// 闭包正常完成。
    Completed(T),
    /// 任务被取消（排队中被取消 / 运行中取消后结果被丢弃 / 池已关停后提交）。
    Cancelled,
    /// 闭包 panic；携带 panic 消息。worker 与池本身不受影响。
    Panicked(String),
}

impl<T> Outcome<T> {
    /// 完成值；取消/panic 返回 `None`。
    pub fn ok(self) -> Option<T> {
        match self {
            Outcome::Completed(value) => Some(value),
            _ => None,
        }
    }

    /// 是否为取消结果。
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Outcome::Cancelled)
    }

    /// 是否为 panic 结果。
    pub fn is_panicked(&self) -> bool {
        matches!(self, Outcome::Panicked(_))
    }
}

/// 任务生命周期状态（非阻塞查询，观测用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    /// 已提交、尚未被 worker 取走。
    Queued,
    /// 正在 worker 上执行。
    Running,
    /// 正常完成。
    Completed,
    /// 已取消。
    Cancelled,
    /// 闭包 panic。
    Panicked,
}

// 任务状态机：排队 → 运行 → 完成/取消/panic。
const QUEUED: u8 = 0;
const RUNNING: u8 = 1;
const FINISHED: u8 = 2;
const CANCELLED: u8 = 3;
const PANICKED: u8 = 4;

/// 每任务状态单元格（`Arc` 共享：句柄侧与 worker 侧）。
///
/// 状态迁移是互斥的 CAS：`cancel()` 与「闭包算完投递结果」竞争，
/// 谁先赢谁定结局——取消赢则结果被抑制为 [`Outcome::Cancelled`]（值直接丢弃）。
#[derive(Debug)]
struct TaskCell(AtomicU8);

impl TaskCell {
    fn new() -> Self {
        Self(AtomicU8::new(QUEUED))
    }

    /// 排队 → 运行（worker 取到任务时）。已被取消则失败（任务不得运行）。
    fn take_over(&self) -> bool {
        self.0
            .compare_exchange(QUEUED, RUNNING, AcqRel, Acquire)
            .is_ok()
    }

    /// 排队/运行 → 取消（句柄、LatestSlot、池关停共用入口）。
    fn cancel(&self) -> bool {
        self.0
            .compare_exchange(QUEUED, CANCELLED, AcqRel, Acquire)
            .is_ok()
            || self
                .0
                .compare_exchange(RUNNING, CANCELLED, AcqRel, Acquire)
                .is_ok()
    }

    /// 运行 → 完成（赢者才能投递 `Completed`）。
    fn finish(&self) -> bool {
        self.0
            .compare_exchange(RUNNING, FINISHED, AcqRel, Acquire)
            .is_ok()
    }

    /// 运行 → panic（赢者才能投递 `Panicked`）。
    fn mark_panicked(&self) -> bool {
        self.0
            .compare_exchange(RUNNING, PANICKED, AcqRel, Acquire)
            .is_ok()
    }

    fn status(&self) -> TaskStatus {
        match self.0.load(Acquire) {
            QUEUED => TaskStatus::Queued,
            RUNNING => TaskStatus::Running,
            FINISHED => TaskStatus::Completed,
            CANCELLED => TaskStatus::Cancelled,
            _ => TaskStatus::Panicked,
        }
    }
}

/// 类型擦除的取消器（抹掉结果类型 `T`）：[`TaskHandle`]、[`LatestSlot`]、池关停共用。
#[derive(Clone)]
pub(crate) struct TaskCanceller {
    token: CancelToken,
    cell: Arc<TaskCell>,
}

impl TaskCanceller {
    pub(crate) fn cancel(&self) {
        // 先令牌后状态：让协作侧尽快看到信号，也保证排队任务被 worker 跳过。
        self.token.cancel();
        self.cell.cancel();
    }
}

/// 任务句柄：取消 + 取结果。
///
/// - [`TaskHandle::cancel`]：显式取消（幂等）；
/// - **drop 即取消**：句柄被 drop 时自动取消任务（`detach()` 豁免此行为）；
/// - [`TaskHandle::join`]：阻塞取回 [`Outcome`]（取消/panic 也照常返回）。
pub struct TaskHandle<T> {
    canceller: TaskCanceller,
    rx: Receiver<Outcome<T>>,
    detached: bool,
}

impl<T> TaskHandle<T> {
    /// 请求取消（幂等）：
    /// 排队中 → 任务不再执行；运行中 → 闭包自行观察 token 退出，
    /// 且最终结果不再投递（join 得到 [`Outcome::Cancelled`]）。
    pub fn cancel(&self) {
        self.canceller.cancel();
    }

    /// 任务内部持有的取消令牌克隆（可在其他线程触发同一取消）。
    pub fn cancel_token(&self) -> CancelToken {
        self.canceller.token.clone()
    }

    /// 当前状态（非阻塞）。
    pub fn status(&self) -> TaskStatus {
        self.canceller.cell.status()
    }

    /// 阻塞直到任务结束并取回结果。
    pub fn join(&self) -> Outcome<T> {
        match self.rx.recv() {
            Ok(outcome) => outcome,
            // 发送端不存在 = 任务从未入队（池已关停时提交）→ 按取消处理。
            Err(_) => Outcome::Cancelled,
        }
    }

    /// 带超时的 [`TaskHandle::join`]。
    pub fn join_timeout(&self, timeout: Duration) -> Result<Outcome<T>, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    /// 非阻塞取结果。
    pub fn try_recv(&self) -> Result<Outcome<T>, TryRecvError> {
        self.rx.try_recv()
    }

    /// 豁免 drop-取消：句柄 drop 后任务继续执行（若无人接收结果则结果被丢弃）。
    pub fn detach(mut self) {
        self.detached = true;
    }
}

impl<T> Drop for TaskHandle<T> {
    fn drop(&mut self) {
        if !self.detached {
            self.cancel();
        }
    }
}

/// panic 观测事件（[`SchedulerBuilder::on_panic`] 的回调参数）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanicEvent {
    /// 任务提交序号（池内单调递增）。
    pub task_seq: u64,
    /// panic 消息（`&str`/`String` payload；其他 payload 类型为占位说明）。
    pub message: String,
}

/// 池统计快照（观测用）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// 当前排队任务数。
    pub queued: usize,
    /// 正在执行的任务数。
    pub running: u64,
    /// 累计完成数。
    pub completed: u64,
    /// 累计取消数（含池关停时排队任务的取消）。
    pub cancelled: u64,
    /// 累计 panic 数。
    pub panicked: u64,
}

#[derive(Default)]
struct StatsAtomics {
    running: AtomicU64,
    completed: AtomicU64,
    cancelled: AtomicU64,
    panicked: AtomicU64,
}

type PanicObserver = Arc<dyn Fn(&PanicEvent) + Send + Sync + 'static>;

struct QueueState {
    heap: BinaryHeap<JobEntry>,
    next_seq: u64,
}

struct JobEntry {
    priority: Priority,
    seq: u64,
    cancel: TaskCanceller,
    job: Option<Box<dyn FnOnce() + Send + 'static>>,
}

impl PartialEq for JobEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for JobEntry {}

impl Ord for JobEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap 是最大堆：优先级高者先出；同优先级 seq 小（先提交）者先出。
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

impl PartialOrd for JobEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct PoolInner {
    queue: Mutex<QueueState>,
    idle: Condvar,
    workers: Mutex<Vec<JoinHandle<()>>>,
    shutdown: AtomicBool,
    stats: Arc<StatsAtomics>,
    on_panic: Option<PanicObserver>,
    worker_count: usize,
}

/// 任务调度器（工作线程池）。
///
/// drop 时：取消全部排队任务 → 等待在跑任务收尾 → worker 线程全部退出。
/// 也可显式 [`Scheduler::shutdown`]（幂等；之后提交的任务立即按取消处理）。
pub struct Scheduler {
    inner: Arc<PoolInner>,
}

impl Scheduler {
    /// 返回构造器。
    pub fn builder() -> SchedulerBuilder {
        SchedulerBuilder {
            workers: None,
            thread_name_prefix: "task-sched".to_string(),
            on_panic: None,
        }
    }

    /// 提交任务。返回 [`TaskHandle`]；drop 句柄即取消（`detach()` 豁免）。
    pub fn spawn<F, T>(&self, priority: Priority, task: F) -> TaskHandle<T>
    where
        F: FnOnce(CancelToken) -> T + Send + 'static,
        T: Send + 'static,
    {
        self.spawn_with_token(CancelToken::new(), priority, task)
    }

    /// 「最新任务」模式（issue #14 / plan §6.3：切换 commit 即取消旧任务）：
    /// 每次提交自动取消上一个仍在跑的任务，旧结果即使已算完也不投递。
    pub fn spawn_latest<F, T>(
        &self,
        slot: &LatestSlot,
        priority: Priority,
        task: F,
    ) -> LatestHandle<T>
    where
        F: FnOnce(CancelToken) -> T + Send + 'static,
        T: Send + 'static,
    {
        let epoch = slot.begin();
        let handle = self.spawn_with_token(epoch.token.clone(), priority, task);
        let registered = slot.register(epoch.id, handle.canceller.clone());
        if !registered {
            // 极端竞态：本 epoch 在注册前已被更新的 begin 取代 → 立即自取消。
            handle.cancel();
        }
        LatestHandle::new(slot.clone_inner(), epoch.id, handle)
    }

    /// 统计快照。
    pub fn stats(&self) -> PoolStats {
        let queued = self
            .inner
            .queue
            .lock()
            .map(|queue| queue.heap.len())
            .unwrap_or(0);
        let stats = &self.inner.stats;
        PoolStats {
            queued,
            running: stats.running.load(Relaxed),
            completed: stats.completed.load(Relaxed),
            cancelled: stats.cancelled.load(Relaxed),
            panicked: stats.panicked.load(Relaxed),
        }
    }

    /// 配置的 worker 数。
    pub fn worker_count(&self) -> usize {
        self.inner.worker_count
    }

    /// 关停（幂等）：取消全部排队任务，等待在跑任务结束后 worker 全部退出；
    /// 之后提交的任务立即按取消处理。
    pub fn shutdown(&self) -> PoolStats {
        self.shutdown_inner();
        self.stats()
    }

    fn shutdown_inner(&self) {
        {
            let queue = self
                .inner
                .queue
                .lock()
                .expect("task-scheduler: queue mutex poisoned");
            // flag 与排队取消在同一个锁临界区内完成，与提交路径互斥。
            self.inner.shutdown.store(true, Release);
            for entry in queue.heap.iter() {
                entry.cancel.cancel();
            }
        }
        self.inner.idle.notify_all();
        let handles = {
            let mut workers = self
                .inner
                .workers
                .lock()
                .expect("task-scheduler: workers mutex poisoned");
            std::mem::take(&mut *workers)
        };
        for handle in handles {
            // worker 自身 panic 属于内部缺陷，已被 catch_unwind 隔离为 Panicked 结果；
            // join 失败不向外传播，避免污染 Drop 路径。
            let _ = handle.join();
        }
    }

    fn spawn_with_token<F, T>(
        &self,
        token: CancelToken,
        priority: Priority,
        task: F,
    ) -> TaskHandle<T>
    where
        F: FnOnce(CancelToken) -> T + Send + 'static,
        T: Send + 'static,
    {
        let cell = Arc::new(TaskCell::new());
        let (tx, rx) = mpsc::channel::<Outcome<T>>();

        {
            let mut queue = self
                .inner
                .queue
                .lock()
                .expect("task-scheduler: queue mutex poisoned");
            if self.inner.shutdown.load(Acquire) {
                // 已关停：不入队；发送端随作用域一起丢弃，join 得到 Cancelled。
            } else {
                queue.next_seq += 1;
                let seq = queue.next_seq;
                let job = build_job(
                    seq,
                    task,
                    token.clone(),
                    cell.clone(),
                    tx,
                    self.inner.stats.clone(),
                    self.inner.on_panic.clone(),
                );
                queue.heap.push(JobEntry {
                    priority,
                    seq,
                    cancel: TaskCanceller {
                        token: token.clone(),
                        cell: cell.clone(),
                    },
                    job: Some(job),
                });
                drop(queue);
                self.inner.idle.notify_one();
            }
        }

        TaskHandle {
            canceller: TaskCanceller { token, cell },
            rx,
            detached: false,
        }
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// [`Scheduler`] 构造器。
pub struct SchedulerBuilder {
    workers: Option<usize>,
    thread_name_prefix: String,
    on_panic: Option<PanicObserver>,
}

impl SchedulerBuilder {
    /// worker 数（默认 CPU 逻辑核数，最少 1）。
    pub fn workers(mut self, workers: usize) -> Self {
        self.workers = Some(workers.max(1));
        self
    }

    /// worker 线程名前缀（默认 `task-sched`；实际名 `{prefix}-{n}`）。
    pub fn thread_name_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.thread_name_prefix = prefix.into();
        self
    }

    /// panic 观测回调（在 worker 线程调用；只做快照/计数，勿阻塞）。
    pub fn on_panic(mut self, on_panic: impl Fn(&PanicEvent) + Send + Sync + 'static) -> Self {
        self.on_panic = Some(Arc::new(on_panic));
        self
    }

    /// 构建并启动 worker 线程。
    pub fn build(self) -> io::Result<Scheduler> {
        ensure_panic_message_hook();
        let worker_count = self.workers.unwrap_or_else(default_worker_count).max(1);
        let inner = Arc::new(PoolInner {
            queue: Mutex::new(QueueState {
                heap: BinaryHeap::new(),
                next_seq: 0,
            }),
            idle: Condvar::new(),
            workers: Mutex::new(Vec::with_capacity(worker_count)),
            shutdown: AtomicBool::new(false),
            stats: Arc::new(StatsAtomics::default()),
            on_panic: self.on_panic,
            worker_count,
        });
        let scheduler = Scheduler {
            inner: inner.clone(),
        };
        for index in 0..worker_count {
            let inner = inner.clone();
            let name = format!("{}-{index}", self.thread_name_prefix);
            match thread::Builder::new()
                .name(name)
                .spawn(move || worker_loop(inner))
            {
                Ok(handle) => scheduler
                    .inner
                    .workers
                    .lock()
                    .expect("task-scheduler: workers mutex poisoned")
                    .push(handle),
                Err(err) => {
                    // 部分启动失败：关停已启动线程，避免泄漏。
                    scheduler.shutdown_inner();
                    return Err(err);
                }
            }
        }
        Ok(scheduler)
    }
}

fn default_worker_count() -> usize {
    std::thread::available_parallelism().map_or(4, |count| count.get())
}

fn worker_loop(inner: Arc<PoolInner>) {
    loop {
        let entry = {
            let mut queue = inner
                .queue
                .lock()
                .expect("task-scheduler: queue mutex poisoned");
            loop {
                match queue.heap.pop() {
                    Some(entry) => break entry,
                    None => {
                        if inner.shutdown.load(Acquire) {
                            return;
                        }
                        queue = inner
                            .idle
                            .wait(queue)
                            .expect("task-scheduler: queue condvar poisoned");
                    }
                }
            }
        };
        inner.stats.running.fetch_add(1, Relaxed);
        if let Some(job) = entry.job {
            job();
        }
        inner.stats.running.fetch_sub(1, Relaxed);
    }
}

/// 组装任务外壳：状态迁移 + panic 隔离 + 取消抑制 + 统计/观测。
#[allow(clippy::too_many_arguments)]
fn build_job<F, T>(
    seq: u64,
    task: F,
    token: CancelToken,
    cell: Arc<TaskCell>,
    tx: mpsc::Sender<Outcome<T>>,
    stats: Arc<StatsAtomics>,
    on_panic: Option<PanicObserver>,
) -> Box<dyn FnOnce() + Send + 'static>
where
    F: FnOnce(CancelToken) -> T + Send + 'static,
    T: Send + 'static,
{
    Box::new(move || {
        // 先清掉线程上残留的旧消息，保证 Err 分支读到的只可能是本次 panic 写入的。
        clear_thread_panic_message();
        // 排队期间被取消 → 任务不得运行，直接投递取消。
        if !cell.take_over() {
            stats.cancelled.fetch_add(1, Relaxed);
            let _ = tx.send(Outcome::Cancelled);
            return;
        }
        // panic 隔离：闭包 panic 不拖垮 worker（catch_unwind）。
        let produced = panic::catch_unwind(AssertUnwindSafe(move || task(token)));
        match produced {
            Ok(value) => {
                if cell.finish() {
                    stats.completed.fetch_add(1, Relaxed);
                    let _ = tx.send(Outcome::Completed(value));
                } else {
                    // 取消已生效：结果不再投递（丢弃 value）。
                    stats.cancelled.fetch_add(1, Relaxed);
                    let _ = tx.send(Outcome::Cancelled);
                }
            }
            Err(payload) => {
                let message = take_thread_panic_message()
                    // 降级路径：hook 被用户替换时（或本进程未装 hook）退回 payload 直转。
                    .or_else(|| Some(panic_message(&payload)))
                    .unwrap_or_else(|| "<non-string panic payload>".to_string());
                stats.panicked.fetch_add(1, Relaxed);
                if let Some(hook) = on_panic.as_ref() {
                    hook(&PanicEvent {
                        task_seq: seq,
                        message: message.clone(),
                    });
                }
                if cell.mark_panicked() {
                    let _ = tx.send(Outcome::Panicked(message));
                } else {
                    // panic 与取消竞争失败 → 按取消投递。
                    stats.cancelled.fetch_add(1, Relaxed);
                    let _ = tx.send(Outcome::Cancelled);
                }
            }
        }
    })
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

thread_local! {
    static LAST_PANIC_MESSAGE: RefCell<Option<String>> = const { RefCell::new(None) };
}

static PANIC_MESSAGE_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();

/// 安装「记录 panic 消息到线程本地」的全局 hook（懒安装一次，链式保留原 hook）。
///
/// 为什么需要：部分工具链在非尾位置的 `panic!("literal")` 产生的 payload 不是
/// `&str`/`String`（payload 直转会得到占位说明）；而 panic hook 的
/// `payload_as_str()` 总能给出格式化后的消息。我们只做记录，随后调用原 hook，
/// 因此默认的 stderr 打印与用户既有 hook 均不受影响。
/// 若用户在本模块之后调用 `panic::set_hook` 替换了我们的 hook，捕获会退化为
/// payload 直转（`Outcome::Panicked` 消息可能变成占位说明，但池行为不受影响）。
fn ensure_panic_message_hook() {
    PANIC_MESSAGE_HOOK_INSTALLED.get_or_init(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if let Some(text) = info.payload_as_str() {
                LAST_PANIC_MESSAGE.with(|slot| {
                    *slot.borrow_mut() = Some(text.to_string());
                });
            }
            previous(info);
        }));
    });
}

fn take_thread_panic_message() -> Option<String> {
    LAST_PANIC_MESSAGE.with(|slot| slot.borrow_mut().take())
}

fn clear_thread_panic_message() {
    let _ = take_thread_panic_message();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canceller() -> TaskCanceller {
        TaskCanceller {
            token: CancelToken::new(),
            cell: Arc::new(TaskCell::new()),
        }
    }

    #[test]
    fn task_cell_transitions() {
        let cell = TaskCell::new();
        assert_eq!(cell.status(), TaskStatus::Queued);
        assert!(cell.take_over());
        assert_eq!(cell.status(), TaskStatus::Running);
        assert!(cell.finish());
        assert_eq!(cell.status(), TaskStatus::Completed);
        assert!(!cell.cancel(), "完成后不可再取消");
        assert_eq!(cell.status(), TaskStatus::Completed);

        let cell = TaskCell::new();
        assert!(cell.cancel());
        assert!(!cell.take_over(), "已取消任务不得运行");
        assert_eq!(cell.status(), TaskStatus::Cancelled);

        let cell = TaskCell::new();
        assert!(cell.take_over());
        assert!(cell.mark_panicked());
        assert_eq!(cell.status(), TaskStatus::Panicked);
    }

    #[test]
    fn job_entry_priority_then_fifo() {
        let mut heap = BinaryHeap::new();
        let entry = |priority: Priority, seq: u64| JobEntry {
            priority,
            seq,
            cancel: canceller(),
            job: None,
        };
        heap.push(entry(Priority::Background, 1));
        heap.push(entry(Priority::Interactive, 2));
        heap.push(entry(Priority::Interactive, 3));
        heap.push(entry(Priority::Normal, 4));
        heap.push(entry(Priority::Background, 5));
        let order: Vec<(Priority, u64)> =
            std::iter::from_fn(|| heap.pop().map(|e| (e.priority, e.seq))).collect();
        assert_eq!(
            order,
            vec![
                (Priority::Interactive, 2),
                (Priority::Interactive, 3),
                (Priority::Normal, 4),
                (Priority::Background, 1),
                (Priority::Background, 5),
            ]
        );
    }
}
