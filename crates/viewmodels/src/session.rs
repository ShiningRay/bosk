//! RepoSession：每仓一个会话实体（docs/plan.md §6.1「ViewModel / Session
//! Layer」；GitHub issue #15）。
//!
//! - 持有仓库路径 + `Arc<dyn GitEngine>` + [`task_scheduler::Scheduler`]；
//! - commit list / diff 的当前快照与订阅（回调或 channel）；
//! - 后台批处理事件经 [`task_scheduler::Notifier`] 合并后统一 notify
//!   （限频 ≤ 60 次/秒，每次通知携带最新 revision）；
//! - 仓库关闭/取消语义：drop 会话即取消其任务（pump 句柄 drop 即取消、
//!   当前 diff epoch 失效、调度器关停取消排队任务并等待在跑任务收尾）。
//!
//! 回调约定：回调在 notifier 线程执行，必须快速返回且不得再同步回调本会话
//! 的阻塞接口；GPUI 场景应经 channel（[`RepoSession::subscribe_channel`]）
//! 转回主线程后统一 `cx.notify()`。

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use git_engine::{CommitQuery, CommitStream, EngineResult, GitEngine, StreamEvent};
use task_scheduler::{
    Batch, CancelToken, Epoch, Notifier, Outcome, Priority, Scheduler, TaskHandle, TaskStatus,
};

use crate::commit_list::{CommitListModel, CommitListSnapshot};
use crate::diff::{DiffModel, DiffState, DiffTarget};

/// 默认通知窗口：17ms → 1000/17 ≈ 58.8 次/秒，**严格满足** plan §6.1
/// 「限频 ≤ 60 次/秒」（16ms 的 leading-edge 节流最坏可达 62.5 次/秒）。
pub const DEFAULT_NOTIFY_WINDOW: Duration = Duration::from_millis(17);

/// revision 事件合并函数（保持最大值：会话 revision 全局单调递增，
/// 多生产者乱序到达时最终交付的仍是最新 revision）。
pub fn merge_revision(acc: &mut u64, event: u64) {
    if event > *acc {
        *acc = event;
    }
}

/// 一次限频合并后交付的变更通知。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangeNotice {
    /// 本批合并时的最新会话 revision（变更计数器，单调递增）。
    pub revision: u64,
    /// 本批合并掉的原始事件数（≥ 1）。
    pub events: u64,
}

/// 变更回调（在 notifier 线程执行；须快速返回，转发主线程请走 channel）。
pub type ChangeCallback = Arc<dyn Fn(&ChangeNotice) + Send + Sync + 'static>;

type SubscriberMap = Mutex<HashMap<u64, ChangeCallback>>;

/// 订阅句柄：drop 即退订。
pub struct Subscription {
    id: u64,
    map: Weak<SubscriberMap>,
}

impl fmt::Debug for Subscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscription")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(map) = self.map.upgrade()
            && let Ok(mut guards) = map.lock()
        {
            guards.remove(&self.id);
        }
    }
}

/// 会话配置。
#[derive(Clone, Debug)]
pub struct RepoSessionConfig {
    /// 通知合并窗口（默认 [`DEFAULT_NOTIFY_WINDOW`]，严格 ≤60 次回调/秒）。
    pub notify_window: Duration,
    /// 调度器 worker 数（`None` = [`std::thread::available_parallelism`]，最少 1）。
    pub workers: Option<usize>,
}

impl Default for RepoSessionConfig {
    fn default() -> Self {
        Self {
            notify_window: DEFAULT_NOTIFY_WINDOW,
            workers: None,
        }
    }
}

/// 会话内部状态。
///
/// 字段按声明顺序 drop：显式 [`Drop::drop`] 先取消 pump 句柄与 diff epoch，
/// 随后 scheduler 字段关停（取消排队任务、等待在跑任务收尾）、notifier
/// 线程 join——保证「drop 会话即取消其任务」。
struct SessionInner<D> {
    engine: Arc<dyn GitEngine>,
    /// 打开时的仓库路径快照（来自 [`GitEngine::repo_path`]）。
    repo_path: PathBuf,
    scheduler: Scheduler,
    revision: Arc<AtomicU64>,
    commits: CommitListModel,
    diff: Arc<DiffModel<D>>,
    notifier: Arc<Notifier<u64>>,
    subscribers: Arc<SubscriberMap>,
    next_subscriber_id: AtomicU64,
    pump: Mutex<Option<TaskHandle<()>>>,
    current_epoch: Mutex<Option<Epoch>>,
}

impl<D> Drop for SessionInner<D> {
    fn drop(&mut self) {
        // ① 使当前 diff epoch 失效：新 begin 会取消旧令牌，运行中的加载任务
        //    在下一个安全点尽快退出，其结果不再投递。
        self.diff.cancel();
        // ② 先取消 pump（drop 句柄即取消），必须在 scheduler 字段 drop 之前：
        //    否则 scheduler 关停的 join 会与尚未被取消的 pump 互相等待。
        self.pump
            .lock()
            .expect("viewmodels: pump mutex poisoned")
            .take();
    }
}

/// RepoSession：一个已打开仓库的运行时会话（issue #15）。
///
/// cheap 可克隆（`Arc` 共享内部状态）。泛型 `D` 是 diff 载荷类型（默认 `()`）。
pub struct RepoSession<D = ()> {
    inner: Arc<SessionInner<D>>,
}

impl<D> Clone for RepoSession<D> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<D> fmt::Debug for RepoSession<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RepoSession")
            .field("repo_path", &self.inner.repo_path)
            .field("revision", &self.inner.revision.load(Ordering::Acquire))
            .finish()
    }
}

impl RepoSession<()> {
    /// 打开仓库并创建会话（默认配置；diff 载荷为 `()`）。
    pub fn open_repo(path: impl AsRef<Path>) -> EngineResult<Self> {
        let engine = git_engine::open(path)?;
        Ok(Self::with_engine(Arc::new(engine)))
    }

    /// 打开仓库并创建会话（指定配置）。
    pub fn open_repo_with_config(
        path: impl AsRef<Path>,
        config: RepoSessionConfig,
    ) -> EngineResult<Self> {
        let engine = git_engine::open(path)?;
        Ok(Self::with_engine_and_config(Arc::new(engine), config))
    }
}

impl<D: Send + Sync + 'static> RepoSession<D> {
    /// 以已有引擎创建会话（默认配置）。
    pub fn with_engine(engine: Arc<dyn GitEngine>) -> Self {
        Self::with_engine_and_config(engine, RepoSessionConfig::default())
    }

    /// 以已有引擎创建会话（指定配置）。
    pub fn with_engine_and_config(engine: Arc<dyn GitEngine>, config: RepoSessionConfig) -> Self {
        let scheduler = Scheduler::builder()
            .workers(config.workers.unwrap_or_else(default_workers))
            .build()
            .expect("viewmodels: spawn scheduler workers");
        let subscribers: Arc<SubscriberMap> = Arc::new(Mutex::new(HashMap::new()));
        let notifier = {
            let subs = Arc::downgrade(&subscribers);
            Notifier::with_window(
                config.notify_window,
                merge_revision,
                move |batch: Batch<u64>| {
                    // 会话已关闭（订阅表已释放）→ 静默丢弃。
                    let Some(map) = subs.upgrade() else {
                        return;
                    };
                    let notice = ChangeNotice {
                        revision: batch.value,
                        events: batch.events,
                    };
                    // 先取走回调列表再执行：回调里再订阅/退订不会与派发互相等锁。
                    let callbacks: Vec<ChangeCallback> = map
                        .lock()
                        .map(|guards| guards.values().cloned().collect())
                        .unwrap_or_default();
                    for callback in callbacks {
                        callback(&notice);
                    }
                },
            )
            .expect("viewmodels: spawn notifier thread")
        };
        Self {
            inner: Arc::new(SessionInner {
                repo_path: engine.repo_path().to_path_buf(),
                engine,
                scheduler,
                revision: Arc::new(AtomicU64::new(0)),
                commits: CommitListModel::new(),
                diff: Arc::new(DiffModel::new()),
                notifier: Arc::new(notifier),
                subscribers,
                next_subscriber_id: AtomicU64::new(0),
                pump: Mutex::new(None),
                current_epoch: Mutex::new(None),
            }),
        }
    }

    /// 引擎句柄。
    pub fn engine(&self) -> &Arc<dyn GitEngine> {
        &self.inner.engine
    }

    /// 打开时的仓库路径。
    pub fn repo_path(&self) -> &Path {
        &self.inner.repo_path
    }

    /// 会话内任务调度器（commit 流泵、diff 加载都提交到这里）。
    pub fn scheduler(&self) -> &Scheduler {
        &self.inner.scheduler
    }

    /// 通知合并窗口。
    pub fn notify_window(&self) -> Duration {
        self.inner.notifier.window()
    }

    /// 会话级 revision（变更计数器，单调递增；通知里携带的就是它）。
    pub fn revision(&self) -> u64 {
        self.inner.revision.load(Ordering::Acquire)
    }

    /// commit list 模型（手动喂数用；常规路径走 [`Self::start_commit_stream`]）。
    pub fn commits(&self) -> &CommitListModel {
        &self.inner.commits
    }

    /// diff 模型。
    pub fn diff(&self) -> &DiffModel<D> {
        &self.inner.diff
    }

    /// commit list 当前快照（不可变）。
    pub fn commit_snapshot(&self) -> CommitListSnapshot {
        self.inner.commits.snapshot()
    }

    /// diff 当前状态快照（不可变）。
    pub fn diff_snapshot(&self) -> DiffState<D> {
        self.inner.diff.snapshot()
    }

    /// 订阅变更（回调在 notifier 线程；drop 返回的 [`Subscription`] 即退订）。
    pub fn subscribe(
        &self,
        callback: impl Fn(&ChangeNotice) + Send + Sync + 'static,
    ) -> Subscription {
        let id = self
            .inner
            .next_subscriber_id
            .fetch_add(1, Ordering::Relaxed);
        self.inner
            .subscribers
            .lock()
            .expect("viewmodels: subscribers mutex poisoned")
            .insert(id, Arc::new(callback));
        Subscription {
            id,
            map: Arc::downgrade(&self.inner.subscribers),
        }
    }

    /// 订阅变更并以无界 channel 转发（GPUI 桥接的推荐入口；消费方必须
    /// 及时排空，否则通知积压在 channel 里——限频合并仍在 notifier 侧生效）。
    pub fn subscribe_channel(&self) -> (Receiver<ChangeNotice>, Subscription) {
        let (tx, rx) = channel();
        let subscription = self.subscribe(move |notice| {
            let _ = tx.send(*notice);
        });
        (rx, subscription)
    }

    /// 主动推送一次变更通知（用户操作后手动触发；revision 单调 +1）。
    pub fn notify_change(&self) {
        self.push_revision();
    }

    /// 开始后台流式读取提交（[`GitEngine::stream_commits`] → 模型 → 限频
    /// notify）。已有流在跑时先取消旧泵；模型先 reset。
    pub fn start_commit_stream(&self, query: CommitQuery) -> EngineResult<()> {
        let stream = self.inner.engine.stream_commits(query)?;
        self.pump_stream(stream);
        Ok(())
    }

    /// 注入已打开的提交流并启动后台泵（上一条流的接收端断开即停线程）。
    pub fn pump_stream(&self, stream: CommitStream) {
        self.inner.commits.reset();
        self.push_revision();
        self.pump_receiver(stream.into_receiver());
    }

    /// 注入原始事件接收端（测试/自定义生产者；drop 发送端即结束泵）。
    pub fn pump_receiver(&self, rx: Receiver<StreamEvent>) {
        let commits = self.inner.commits.clone();
        let notifier = Arc::clone(&self.inner.notifier);
        let revision = Arc::clone(&self.inner.revision);
        let handle = self
            .inner
            .scheduler
            .spawn(Priority::Background, move |token| {
                run_commit_pump(rx, token, commits, notifier, &revision);
            });
        *self
            .inner
            .pump
            .lock()
            .expect("viewmodels: pump mutex poisoned") = Some(handle);
    }

    /// 请求一次 diff（issue #15 / plan §6.3.2：切换 commit 即取消旧任务，
    /// 旧结果即使算完也不投递）。
    ///
    /// `load` 在会话调度器上以 Interactive 优先级执行；其参数是本 epoch 的
    /// 取消令牌（被更新的请求取代或会话关闭时触发，应在安全点观察早退）。
    /// 返回句柄供 join 观测投递结果。
    pub fn request_diff(
        &self,
        target: DiffTarget,
        load: impl FnOnce(&CancelToken) -> D + Send + 'static,
    ) -> DiffRequestHandle {
        let epoch = self.inner.diff.request(target);
        *self
            .inner
            .current_epoch
            .lock()
            .expect("viewmodels: diff epoch mutex poisoned") = Some(epoch.clone());
        let diff_model = Arc::clone(&self.inner.diff);
        let epoch_id = epoch.id;
        let epoch_token = epoch.token;
        let handle = self
            .inner
            .scheduler
            .spawn(Priority::Interactive, move |token| {
                // 协作式取消：会话关闭（调度器取消）或本 epoch 被取代都尽快退出。
                if token.is_cancelled() || epoch_token.is_cancelled() {
                    return (epoch_id, false);
                }
                let payload = load(&epoch_token);
                // 落地前最后校验：epoch 已被取代则旧结果不投递（LatestSlot::is_current）。
                let applied = diff_model.complete(epoch_id, payload);
                (epoch_id, applied)
            });
        DiffRequestHandle {
            epoch: epoch_id,
            handle,
        }
    }

    /// 取消当前 diff 请求（回到 Idle；运行中的加载任务收到取消令牌）。
    pub fn cancel_diff(&self) {
        self.inner
            .current_epoch
            .lock()
            .expect("viewmodels: diff epoch mutex poisoned")
            .take();
        self.inner.diff.cancel();
    }

    /// bump 会话 revision 并推入限频合并器。
    fn push_revision(&self) {
        let revision = self.inner.revision.fetch_add(1, Ordering::Relaxed) + 1;
        self.inner.notifier.notify(revision);
    }
}

/// `workers: None` 时的默认 worker 数（可用并行度，最少 1）。
fn default_workers() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// 通知侧的 revision 推送（泵线程用）。
fn push_revision(notifier: &Notifier<u64>, revision: &AtomicU64) {
    notifier.notify(revision.fetch_add(1, Ordering::Relaxed) + 1);
}

/// 后台提交流泵：阻塞收流 → 批量应用进模型 → revision 事件进限频合并器。
/// （Notifier 线程按窗口合并后统一回调订阅者——UI 每窗口至多一次刷新。）
fn run_commit_pump(
    rx: Receiver<StreamEvent>,
    token: CancelToken,
    commits: CommitListModel,
    notifier: Arc<Notifier<u64>>,
    revision: &AtomicU64,
) {
    /// 无事件等待间隔（同时是取消响应延迟上限）。
    const IDLE_POLL: Duration = Duration::from_millis(50);
    loop {
        if token.is_cancelled() {
            return;
        }
        match rx.recv_timeout(IDLE_POLL) {
            Ok(StreamEvent::Batch { start_index, rows }) => {
                if commits.apply_batch(start_index, rows) {
                    push_revision(&notifier, revision);
                }
                // 非阻塞排空积压：多批合并进模型，尽量少推 revision 事件。
                loop {
                    match rx.try_recv() {
                        Ok(StreamEvent::Batch { start_index, rows }) => {
                            if commits.apply_batch(start_index, rows) {
                                push_revision(&notifier, revision);
                            }
                        }
                        Ok(StreamEvent::Done { .. }) => {
                            if commits.mark_complete() {
                                push_revision(&notifier, revision);
                            }
                            return;
                        }
                        Ok(StreamEvent::Error(err)) => {
                            if commits.mark_error(err.to_string()) {
                                push_revision(&notifier, revision);
                            }
                            return;
                        }
                        Err(_) => break,
                    }
                }
            }
            Ok(StreamEvent::Done { .. }) => {
                if commits.mark_complete() {
                    push_revision(&notifier, revision);
                }
                return;
            }
            Ok(StreamEvent::Error(err)) => {
                if commits.mark_error(err.to_string()) {
                    push_revision(&notifier, revision);
                }
                return;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// [`RepoSession::request_diff`] 的投递结果语义。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffRequestOutcome {
    /// 结果已投递进 DiffModel（状态 Ready）。
    Applied {
        /// 投递的 epoch。
        epoch: task_scheduler::EpochId,
    },
    /// 结果被丢弃：本 epoch 已被更新的请求取代（旧结果即使算完也不投递）。
    Superseded {
        /// 被丢弃结果的 epoch。
        epoch: task_scheduler::EpochId,
    },
    /// 任务被取消（未算完、排队中被取消或会话已关闭）。
    Cancelled,
    /// 任务 panic；携带 panic 消息。
    Panicked(String),
}

/// [`RepoSession::request_diff`] 的句柄：join 观测投递结果；**drop 即取消**
/// 任务（想在会话生命周期内继续跑请 [`DiffRequestHandle::detach`]）。
pub struct DiffRequestHandle {
    epoch: task_scheduler::EpochId,
    handle: TaskHandle<(task_scheduler::EpochId, bool)>,
}

impl fmt::Debug for DiffRequestHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiffRequestHandle")
            .field("epoch", &self.epoch)
            .field("status", &self.handle.status())
            .finish()
    }
}

impl DiffRequestHandle {
    /// 本请求的 epoch 编号。
    pub fn epoch(&self) -> task_scheduler::EpochId {
        self.epoch
    }

    /// 阻塞到任务结束并取回投递结果。
    pub fn join(&self) -> DiffRequestOutcome {
        Self::map(self.handle.join())
    }

    /// 带超时的 [`DiffRequestHandle::join`]。
    pub fn join_timeout(&self, timeout: Duration) -> Result<DiffRequestOutcome, RecvTimeoutError> {
        self.handle.join_timeout(timeout).map(Self::map)
    }

    /// 请求取消任务（幂等）。
    pub fn cancel(&self) {
        self.handle.cancel();
    }

    /// 任务状态（非阻塞）。
    pub fn status(&self) -> TaskStatus {
        self.handle.status()
    }

    /// 豁免 drop-取消：句柄 drop 后任务继续执行。
    pub fn detach(self) {
        self.handle.detach();
    }

    fn map(outcome: Outcome<(task_scheduler::EpochId, bool)>) -> DiffRequestOutcome {
        match outcome {
            Outcome::Completed((epoch, true)) => DiffRequestOutcome::Applied { epoch },
            Outcome::Completed((epoch, false)) => DiffRequestOutcome::Superseded { epoch },
            Outcome::Cancelled => DiffRequestOutcome::Cancelled,
            Outcome::Panicked(message) => DiffRequestOutcome::Panicked(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    use super::*;
    use crate::commit_list::CommitListStatus;
    use crate::testutil::{TestRepo, oid_hex, row_of};

    fn test_session(name: &str) -> (TestRepo, RepoSession<String>) {
        let repo = TestRepo::new(name);
        let session = RepoSession::with_engine(repo.engine());
        (repo, session)
    }

    fn wait_for_snapshot(
        session: &RepoSession<String>,
        pred: impl Fn(&CommitListSnapshot) -> bool,
        timeout: Duration,
    ) -> CommitListSnapshot {
        let start = Instant::now();
        loop {
            let snap = session.commit_snapshot();
            if pred(&snap) {
                return snap;
            }
            assert!(
                start.elapsed() < timeout,
                "等待快照条件超时：total_seen={} status={:?}",
                snap.total_seen(),
                snap.status()
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn deterministic_throttle_delivers_at_most_60_per_second() {
        // 与 RepoSession 完全相同的合并路径：merge_revision + 注入时钟的
        // Throttle（确定性，无真实线程）。模拟 2 秒内每 8ms 一次 revision
        // 事件（≈125 事件/秒到达率）。
        let throttle = task_scheduler::Throttle::with_window(DEFAULT_NOTIFY_WINDOW, merge_revision);
        let mut now_ms = 0u64;
        let mut deliveries = 0u64;
        let mut delivered_events = 0u64;
        let mut last_delivered_revision = 0u64;
        let mut last_fire_ms: Option<u64> = None;
        for event in 1..=250u64 {
            throttle.push(event);
            now_ms += 8;
            while let Some(batch) = throttle.poll_due(now_ms) {
                deliveries += 1;
                delivered_events += batch.events;
                assert!(
                    batch.value >= last_delivered_revision,
                    "交付 revision 必须单调"
                );
                last_delivered_revision = batch.value;
                if let Some(previous_fire) = last_fire_ms {
                    assert!(
                        now_ms.saturating_sub(previous_fire) >= 16,
                        "交付间隔不得小于一个窗口"
                    );
                }
                last_fire_ms = Some(now_ms);
            }
        }
        // 冲刷尾批。
        now_ms += u64::try_from(DEFAULT_NOTIFY_WINDOW.as_millis()).unwrap();
        while let Some(batch) = throttle.poll_due(now_ms) {
            deliveries += 1;
            delivered_events += batch.events;
            last_delivered_revision = batch.value;
        }
        assert!(
            deliveries <= 121,
            "限频违约：模拟 2 秒内交付 {deliveries} 次（上限 60/s + 首批）"
        );
        assert!(deliveries >= 2, "应有多次交付（{deliveries} 次）");
        assert_eq!(delivered_events, 250, "合并不得丢事件");
        assert_eq!(last_delivered_revision, 250, "最终交付的是最新 revision");
        assert_eq!(throttle.pending_events(), 0);
    }

    #[test]
    fn session_notify_rate_is_bounded_realtime() {
        let (_repo, session) = test_session("notify-rate");
        let hits = Arc::new(AtomicU64::new(0));
        let events_sum = Arc::new(AtomicU64::new(0));
        let revisions = Arc::new(Mutex::new(Vec::new()));
        let _subscription;
        {
            let (hits, events_sum, revisions) = (
                Arc::clone(&hits),
                Arc::clone(&events_sum),
                Arc::clone(&revisions),
            );
            // 订阅句柄必须持有：drop 即退订。
            _subscription = session.subscribe(move |notice: &ChangeNotice| {
                hits.fetch_add(1, Ordering::Relaxed);
                events_sum.fetch_add(notice.events, Ordering::Relaxed);
                revisions
                    .lock()
                    .expect("revisions lock")
                    .push(notice.revision);
            });
        }

        // 后台线程快速灌入 40 批 × 50 行 + Done。
        let (tx, rx) = mpsc::channel::<StreamEvent>();
        let t0 = Instant::now();
        let producer = thread::spawn(move || {
            for batch in 0..40usize {
                let start = batch * 50;
                let _ = tx.send(StreamEvent::Batch {
                    start_index: start,
                    rows: (start..start + 50).map(row_of).collect(),
                });
            }
            let _ = tx.send(StreamEvent::Done {
                total: 2000,
                elapsed_ms: 5,
                cutoff_applied: false,
            });
        });
        // 事件全部入队后再启动泵：保证按序批量合并（单生产者有序流的确定性）。
        session.pump_receiver(rx);

        let snapshot = wait_for_snapshot(
            &session,
            CommitListSnapshot::is_complete,
            Duration::from_secs(5),
        );
        producer.join().expect("producer thread");
        // 让 notifier 线程交付完最后一批合并事件。
        thread::sleep(Duration::from_millis(300));

        let deliveries = hits.load(Ordering::Relaxed);
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let window_ms = session.notify_window().as_millis() as u64;
        assert!(deliveries >= 1, "至少交付一次");
        assert!(
            deliveries * window_ms <= elapsed_ms + 2 * window_ms,
            "限频违约：{elapsed_ms}ms 内交付 {deliveries} 次（窗口 {window_ms}ms）"
        );
        // 事件一个不丢：40 批 + 1 次 complete（pump_receiver 路径无 reset）。
        assert_eq!(events_sum.load(Ordering::Relaxed), 41);
        // 通知里的 revision 单调不减，最终等于会话 revision。
        let revisions = revisions.lock().expect("revisions lock").clone();
        assert!(revisions.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(*revisions.last().expect("至少一条通知"), session.revision());
        // 最终快照包含全部事件。
        assert_eq!(snapshot.total_seen(), 2000);
        assert_eq!(snapshot.len(), 2000);
        assert_eq!(snapshot.revision(), session.revision());
    }

    #[test]
    fn pump_receiver_feeds_model_and_notifies() {
        let (_repo, session) = test_session("pump-events");
        let (rx, _subscription) = session.subscribe_channel();
        let (tx, event_rx) = mpsc::channel::<StreamEvent>();
        // 事件先全部入队再启动泵：按序合并（与真实 stream_commits 单生产者
        // 有序流一致），revision 演进完全确定。
        tx.send(StreamEvent::Batch {
            start_index: 0,
            rows: (0..10).map(row_of).collect(),
        })
        .expect("send batch 1");
        tx.send(StreamEvent::Batch {
            start_index: 10,
            rows: (10..25).map(row_of).collect(),
        })
        .expect("send batch 2");
        tx.send(StreamEvent::Done {
            total: 25,
            elapsed_ms: 1,
            cutoff_applied: false,
        })
        .expect("send done");
        drop(tx);
        session.pump_receiver(event_rx);

        let snapshot = wait_for_snapshot(
            &session,
            CommitListSnapshot::is_complete,
            Duration::from_secs(5),
        );
        assert_eq!(snapshot.total_seen(), 25);
        assert_eq!(snapshot.len(), 25);
        assert_eq!(snapshot.window_start(), 0);
        assert_eq!(snapshot.row(24).map(|r| r.subject.as_str()), Some("row 24"));
        // 模型 revision 与会话 revision 同步演进（2 批 + complete；
        // pump_receiver 路径不做 reset，从 0 起计）。
        assert_eq!(snapshot.revision(), 3);
        assert_eq!(session.revision(), 3);

        // channel 订阅收到限频后的通知（合并可能少于事件数，但至少 1 条，
        // 且最终 revision 是最新的）。
        let mut last: Option<ChangeNotice> = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Ok(notice) = rx.recv_timeout(Duration::from_millis(100)) {
            if let Some(previous) = last {
                assert!(notice.revision >= previous.revision, "通知 revision 单调");
            }
            last = Some(notice);
            assert!(Instant::now() < deadline, "通知流未收敛");
        }
        let last = last.expect("至少收到一条通知");
        assert_eq!(last.revision, session.revision());
        assert!(last.events >= 1);
    }

    #[test]
    fn pump_error_event_marks_model_error() {
        let (_repo, session) = test_session("pump-error");
        let (tx, rx) = mpsc::channel::<StreamEvent>();
        session.pump_receiver(rx);
        tx.send(StreamEvent::Batch {
            start_index: 0,
            rows: (0..5).map(row_of).collect(),
        })
        .expect("send batch");
        tx.send(StreamEvent::Error(git_engine::EngineError {
            kind: git_engine::EngineErrorKind::ObjectRead,
            context: "walk",
            message: "boom".to_string(),
        }))
        .expect("send error");
        drop(tx);

        let snapshot = wait_for_snapshot(
            &session,
            CommitListSnapshot::is_error,
            Duration::from_secs(5),
        );
        assert_eq!(snapshot.total_seen(), 5);
        match snapshot.status() {
            CommitListStatus::Error(message) => assert!(message.contains("boom")),
            other => panic!("expected error status, got {other:?}"),
        }
    }

    #[test]
    fn latest_slot_switch_cancels_old_task_and_rejects_stale_result() {
        let (_repo, session) = test_session("latest-slot");
        let t1 = DiffTarget::Commit(oid_hex(1));
        let t2 = DiffTarget::Commit(oid_hex(2));

        let slow = session.request_diff(t1.clone(), |token: &CancelToken| {
            // 分片睡眠观察取消令牌（切换 commit 即取消旧任务）。
            for _ in 0..200 {
                if token.is_cancelled() {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            "slow".to_string()
        });
        thread::sleep(Duration::from_millis(30));
        let switch_at = Instant::now();
        let fast = session.request_diff(t2.clone(), |_token| "fast".to_string());
        assert!(fast.epoch() > slow.epoch(), "epoch 单调递增");

        let outcome1 = slow.join();
        assert!(
            switch_at.elapsed() < Duration::from_millis(120),
            "旧任务应随切换尽快退出（实际 {:?}）",
            switch_at.elapsed()
        );
        assert_eq!(
            outcome1,
            DiffRequestOutcome::Superseded {
                epoch: slow.epoch()
            },
            "旧结果即使算完也不投递"
        );
        assert_eq!(
            fast.join(),
            DiffRequestOutcome::Applied {
                epoch: fast.epoch()
            }
        );

        match session.diff_snapshot() {
            DiffState::Ready(snapshot) => {
                assert_eq!(*snapshot.target(), t2);
                assert_eq!(snapshot.payload().as_str(), "fast");
                assert_eq!(snapshot.epoch(), fast.epoch());
            }
            other => panic!("expected ready, got {other:?}"),
        }
    }

    #[test]
    fn diff_slot_works_with_scheduler_spawn_latest() {
        let (_repo, session) = test_session("spawn-latest");
        let handle =
            session
                .scheduler()
                .spawn_latest(session.diff().slot(), Priority::Normal, |_token| 7i32);
        let stale_epoch = handle.epoch();
        // 同一槽位上 begin（request）→ 取消该任务。
        let _epoch = session.diff().request(DiffTarget::Commit(oid_hex(9)));
        assert_eq!(handle.join(), Outcome::Cancelled);
        assert!(!session.diff().slot().is_current(stale_epoch));
    }

    #[test]
    fn dropping_session_cancels_running_diff_task() {
        let (_repo, session) = test_session("drop-cancels");
        let handle = session.request_diff(DiffTarget::Commit(oid_hex(3)), |token: &CancelToken| {
            for _ in 0..200 {
                if token.is_cancelled() {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            "unused".to_string()
        });
        thread::sleep(Duration::from_millis(30));
        let drop_at = Instant::now();
        drop(session);
        let outcome = handle
            .join_timeout(Duration::from_secs(2))
            .expect("join before timeout");
        assert!(
            drop_at.elapsed() < Duration::from_millis(150),
            "会话 drop 后任务应尽快退出（实际 {:?}）",
            drop_at.elapsed()
        );
        assert!(
            matches!(
                outcome,
                DiffRequestOutcome::Superseded { .. } | DiffRequestOutcome::Cancelled
            ),
            "结果不得投递（任务被取消/取代）：{outcome:?}"
        );
    }

    #[test]
    fn subscribers_get_monotonic_revisions_and_can_unsubscribe() {
        let (_repo, session) = test_session("subscribe");
        let hits1 = Arc::new(AtomicU64::new(0));
        let hits2 = Arc::new(AtomicU64::new(0));
        let revisions = Arc::new(Mutex::new(Vec::new()));
        let _subscription2;
        let subscription1;
        {
            let (hits1, revisions) = (Arc::clone(&hits1), Arc::clone(&revisions));
            subscription1 = session.subscribe(move |notice: &ChangeNotice| {
                hits1.fetch_add(1, Ordering::Relaxed);
                revisions
                    .lock()
                    .expect("revisions lock")
                    .push(notice.revision);
            });
        }
        {
            let hits2 = Arc::clone(&hits2);
            // 订阅句柄必须持有：drop 即退订。
            _subscription2 = session.subscribe(move |_notice: &ChangeNotice| {
                hits2.fetch_add(1, Ordering::Relaxed);
            });
        }

        // 连续两次变更合并为一个批次（限频合并语义）：两个订阅者各收到
        // 一条合并通知（events == 2，revision 为最新值）。
        session.notify_change();
        session.notify_change();
        let deadline = Instant::now() + Duration::from_secs(2);
        while hits1.load(Ordering::Relaxed) < 1 {
            assert!(Instant::now() < deadline, "通知未送达");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(hits1.load(Ordering::Relaxed), 1);
        assert_eq!(hits2.load(Ordering::Relaxed), 1);

        // 订阅 1 退订：后续通知只有订阅 2 收到。
        drop(subscription1);
        session.notify_change();
        let deadline = Instant::now() + Duration::from_secs(2);
        while hits2.load(Ordering::Relaxed) < 2 {
            assert!(Instant::now() < deadline, "退订后通知未送达订阅 2");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(hits1.load(Ordering::Relaxed), 1, "退订后不得再收到通知");
        assert_eq!(hits2.load(Ordering::Relaxed), 2);

        // 会话 revision 单调：订阅 1 在退订前收到的通知单调不减，且其最后
        // 一条携带当时最新的 revision（=2；第三次变更发生在退订之后）。
        let revisions = revisions.lock().expect("revisions lock").clone();
        assert!(revisions.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(revisions.last().copied().expect("有通知"), 2);
        assert_eq!(session.revision(), 3);
    }
}
