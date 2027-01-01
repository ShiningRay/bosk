//! 生命周期：notify listener + 防抖 worker 线程都在 [`RepoWatcher`] 掌控
//! 内——stop / drop 关闭监听并 join 线程（幂等），不泄漏线程（issue #13）。

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use notify::Watcher;

use crate::batch::ChangeBatch;
use crate::classify::{ChangeClass, ClassifiedEvent, PathClassifier};
use crate::config::WatchConfig;
use crate::debounce::DebounceBuffer;
use crate::error::{WatchError, WatchResult};

/// worker 空闲轮询间隔：stop 延迟上界；同时也是无挂起窗口时的 recv_timeout。
const IDLE_POLL: Duration = Duration::from_millis(200);

/// 主线程 → worker 的控制信号。
enum Control {
    Stop,
}

/// 一个仓库的监听句柄。drop 即停止（join 线程），[`RepoWatcher::stop`]
/// 可重复调用（幂等）。
///
/// 交付通道：[`RepoWatcher::new`] 返回 `(handle, Receiver<ChangeBatch>)`；
/// 停止后通道关闭（recv 返回 `Disconnected`），消费者可据此收尾。
#[derive(Debug)]
pub struct RepoWatcher {
    shared: Arc<WatcherShared>,
}

#[derive(Debug)]
struct WatcherShared {
    stop_flag: Arc<AtomicBool>,
    control_tx: Mutex<Option<Sender<Control>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl RepoWatcher {
    /// 以默认配置监听一个仓库。
    pub fn new(root: impl Into<PathBuf>) -> WatchResult<(Self, Receiver<ChangeBatch>)> {
        Self::with_config(root, WatchConfig::default())
    }

    /// 以自定义配置监听一个仓库。
    ///
    /// notify listener 在调用线程完成注册（失败直接返回），随后连同事件
    /// 通道一并移入 worker 线程。
    pub fn with_config(
        root: impl Into<PathBuf>,
        config: WatchConfig,
    ) -> WatchResult<(Self, Receiver<ChangeBatch>)> {
        config.validate()?;
        let root_in = root.into();
        let root = root_in.canonicalize().map_err(|source| WatchError::Io {
            path: root_in,
            source,
        })?;
        let git_dir = resolve_git_dir(&root);

        let classifier = Arc::new(PathClassifier::new(
            root.clone(),
            git_dir.clone(),
            config.prune_dirs.clone(),
        ));

        let (event_tx, event_rx) = mpsc::channel::<notify::Result<notify::Event>>();
        let (control_tx, control_rx) = mpsc::channel::<Control>();
        let (batch_tx, batch_rx) = mpsc::channel::<ChangeBatch>();

        // listener 在调用线程建立：watch 注册失败不吞进线程。
        let mut listener =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                // 消费对端（worker）存活期间必收；worker 退出后静默丢弃。
                let _ = event_tx.send(res);
            })?;
        listener.watch(&root, notify::RecursiveMode::Recursive)?;
        if let Some(git_dir) = &git_dir
            && !git_dir.starts_with(&root)
        {
            // linked worktree：主仓 gitdir 在仓库根之外，单独监听。
            listener.watch(git_dir, notify::RecursiveMode::Recursive)?;
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);
        let handle = std::thread::Builder::new()
            .name("bosk-watcher".into())
            .spawn(move || {
                run_worker(
                    classifier,
                    config,
                    listener,
                    event_rx,
                    control_rx,
                    batch_tx,
                    worker_stop,
                );
            })
            .map_err(WatchError::Thread)?;

        let watcher = Self {
            shared: Arc::new(WatcherShared {
                stop_flag,
                control_tx: Mutex::new(Some(control_tx)),
                worker: Mutex::new(Some(handle)),
            }),
        };
        Ok((watcher, batch_rx))
    }

    /// 停止监听并等待 worker 线程退出；幂等，可从任意线程调用。
    pub fn stop(&self) {
        if self.shared.stop_flag.swap(true, Ordering::AcqRel) {
            // 已停止（或正在停止）：负责 join 的那次调用会完成等待。
            return;
        }
        // 唤醒 worker（其 recv_timeout 最长 IDLE_POLL / 窗口余量，保证及时退出）。
        let control_tx = self
            .shared
            .control_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(control_tx) = control_tx {
            let _ = control_tx.send(Control::Stop);
        }
        let worker = self
            .shared
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = worker {
            // join 等待线程真正退出：stop/drop 返回后不残留 watcher 线程。
            let _ = handle.join();
        }
    }
}

impl Drop for RepoWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 解析真实 gitdir：`.git` 目录直接用；`.git` 文件（linked worktree）读
/// `gitdir:` 指针；解析失败降级为 None（只监听工作区）。
fn resolve_git_dir(root: &std::path::Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return match dot_git.canonicalize() {
            Ok(canonical) => Some(canonical),
            Err(_) => Some(dot_git),
        };
    }
    if dot_git.is_file() {
        let pointer = std::fs::read_to_string(&dot_git).ok()?;
        for line in pointer.lines() {
            let Some(target) = line.strip_prefix("gitdir:") else {
                continue;
            };
            let target = target.trim();
            if target.is_empty() {
                continue;
            }
            let path = PathBuf::from(target);
            let path = if path.is_absolute() {
                path
            } else {
                root.join(path)
            };
            return path.canonicalize().ok();
        }
    }
    None
}

/// worker 主体：持有 notify listener，循环「分类入批 → 到期整批交付」。
/// 退出路径：stop 信号 / 控制通道断开 / 事件通道断开。退出即隐式 drop
/// listener（释放 OS 监听句柄）与 batch_tx（消费者看到 Disconnected）。
fn run_worker(
    classifier: Arc<PathClassifier>,
    config: WatchConfig,
    _listener: notify::RecommendedWatcher,
    event_rx: Receiver<notify::Result<notify::Event>>,
    control_rx: Receiver<Control>,
    batch_tx: Sender<ChangeBatch>,
    stop_flag: Arc<AtomicBool>,
) {
    let mut buffer = DebounceBuffer::new(config.debounce, config.max_paths);
    loop {
        // 1. 停止检查（标志位 + 控制通道）。
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        match control_rx.try_recv() {
            Ok(Control::Stop) | Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {}
        }

        // 2. 窗口到期：整批交付（交付间隔 >= 窗口宽度，见 DebounceBuffer）。
        let now = Instant::now();
        if buffer.should_flush(now)
            && let Some(batch) = buffer.flush(now)
        {
            // 消费者退出后发送失败：静默停投，线程照常运行到 stop。
            let _ = batch_tx.send(batch);
        }

        // 3. 收事件：有挂起窗口则最多等到窗口到期，否则 IDLE_POLL。
        let now = Instant::now();
        let timeout = match buffer.deadline() {
            Some(deadline) => deadline.saturating_duration_since(now),
            None => IDLE_POLL,
        };
        match event_rx.recv_timeout(timeout) {
            Ok(Ok(event)) => {
                eprintln!(
                    "[watcher-debug] kind={:?} paths={:?}",
                    event.kind, event.paths
                );
                // Access（只读触碰）不算变更。
                if matches!(event.kind, notify::EventKind::Access(_)) {
                    continue;
                }
                let now = Instant::now();
                if event.paths.is_empty() {
                    // 无路径事件（个别后端）：保守计一次无法定位的 worktree 变化。
                    buffer.ingest(
                        &[ClassifiedEvent {
                            class: ChangeClass::Worktree,
                            rel_path: None,
                        }],
                        now,
                    );
                    continue;
                }
                let classified: Vec<ClassifiedEvent> = event
                    .paths
                    .iter()
                    .map(|path| classifier.classify(path))
                    .collect();
                buffer.ingest(&classified, now);
            }
            Ok(Err(_backend_error)) => {
                // 单条后端错误（如缓冲溢出）：丢该条，继续监听。
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// 便捷入口：默认配置监听一个仓库。
pub fn watch_repo(root: impl Into<PathBuf>) -> WatchResult<(RepoWatcher, Receiver<ChangeBatch>)> {
    RepoWatcher::new(root)
}
