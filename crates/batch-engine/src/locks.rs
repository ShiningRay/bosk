//! 锁与并发闸门：
//! - [`RepoLocks`]：每仓库互斥 + 每 gitdir 串行（同一 `RepoGroup` / linked
//!   worktree 共享 commondir 时锁键相同）；两把锁一次性原子获取，避免死锁；
//! - 内部 [`Semaphore`]：全局并发上限（默认 [`crate::DEFAULT_MAX_CONCURRENCY`]）。

use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use task_scheduler::CancelToken;

use crate::layout::RepoLayout;

#[derive(Debug, Default)]
struct LockState {
    held: HashSet<String>,
}

#[derive(Debug, Default)]
struct LockInner {
    state: Mutex<LockState>,
    changed: Condvar,
}

/// 每仓库 + 每 gitdir 的进程内锁表（可跨批量运行共享）。
#[derive(Debug, Clone, Default)]
pub struct RepoLocks {
    inner: Arc<LockInner>,
}

impl RepoLocks {
    /// 新建空锁表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 可取消地获取仓库互斥锁与 gitdir 串行锁。取消返回 `None`。
    ///
    /// 锁键顺序：先仓库键、后 gitdir 键；两个键在同一临界区内同时占用。
    /// 等待用 2ms 轮询 + 取消令牌检查，避免取消请求被阻塞锁拖延。
    pub fn acquire(&self, layout: &RepoLayout, cancel: &CancelToken) -> Option<RepoLockGuard> {
        let repo_key = format!("repo:{}", layout.repo_key);
        let gitdir_key = format!("gitdir:{}", layout.lock_key);
        loop {
            if cancel.is_cancelled() {
                return None;
            }
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.held.contains(&repo_key) || state.held.contains(&gitdir_key) {
                let _ = self
                    .inner
                    .changed
                    .wait_timeout(state, Duration::from_millis(2))
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            }
            state.held.insert(repo_key.clone());
            state.held.insert(gitdir_key.clone());
            drop(state);
            return Some(RepoLockGuard {
                inner: self.inner.clone(),
                repo_key,
                gitdir_key,
            });
        }
    }
}

/// 持有仓库锁 + gitdir 锁的 RAII 守卫；drop 时释放并唤醒等待者。
#[derive(Debug)]
pub struct RepoLockGuard {
    inner: Arc<LockInner>,
    repo_key: String,
    gitdir_key: String,
}

impl Drop for RepoLockGuard {
    fn drop(&mut self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.held.remove(&self.repo_key);
        state.held.remove(&self.gitdir_key);
        drop(state);
        self.inner.changed.notify_all();
    }
}

/// 内部全局并发信号量（无阻塞 try_acquire，由调度协调线程驱动）。
#[derive(Debug)]
pub(crate) struct Semaphore {
    permits: Arc<Mutex<usize>>,
}

impl Semaphore {
    pub(crate) fn new(permits: usize) -> Self {
        Self {
            permits: Arc::new(Mutex::new(permits)),
        }
    }

    pub(crate) fn try_acquire(&self) -> Option<SemaphorePermit> {
        let mut permits = self
            .permits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *permits == 0 {
            return None;
        }
        *permits -= 1;
        drop(permits);
        Some(SemaphorePermit {
            permits: self.permits.clone(),
        })
    }
}

/// 并发名额守卫；drop 时归还名额。
#[derive(Debug)]
pub(crate) struct SemaphorePermit {
    permits: Arc<Mutex<usize>>,
}

impl Drop for SemaphorePermit {
    fn drop(&mut self) {
        let mut permits = self
            .permits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *permits = permits.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    fn layout(repo_key: &str, lock_key: &str) -> RepoLayout {
        RepoLayout {
            repo: std::path::PathBuf::from(repo_key),
            gitdir: std::path::PathBuf::new(),
            common_dir: std::path::PathBuf::new(),
            repo_key: repo_key.to_string(),
            lock_key: lock_key.to_string(),
        }
    }

    #[test]
    fn repo_and_gitdir_keys_are_mutually_exclusive_and_cancellable() {
        let locks = RepoLocks::new();
        let first = layout("repo-a", "common-gitdir");
        let guard = locks
            .acquire(&first, &CancelToken::new())
            .expect("acquire first");

        // 同仓库（即便 gitdir 键不同）必须互斥。
        let same_repo = locks.clone();
        let (tx, rx) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let guard = same_repo.acquire(&layout("repo-a", "other-gitdir"), &CancelToken::new());
            let _ = tx.send(guard.is_some());
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "same repo must wait"
        );
        drop(guard);
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
        waiter.join().unwrap();

        // 不同仓库但共享 gitdir（linked worktree）也必须互斥。
        let guard = locks
            .acquire(&first, &CancelToken::new())
            .expect("reacquire");
        let shared_gitdir = locks.clone();
        let (tx, rx) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let guard =
                shared_gitdir.acquire(&layout("repo-b", "common-gitdir"), &CancelToken::new());
            let _ = tx.send(guard.is_some());
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "same gitdir must wait"
        );
        drop(guard);
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
        waiter.join().unwrap();

        // 等待中的取消请求返回 None（可取消，不卡死）。
        let guard = locks
            .acquire(&first, &CancelToken::new())
            .expect("reacquire");
        let cancelled_token = CancelToken::new();
        let cancel_probe = cancelled_token.clone();
        let wait_locks = locks.clone();
        let thread_handle =
            thread::spawn(move || wait_locks.acquire(&first, &cancel_probe).is_some());
        thread::sleep(Duration::from_millis(20));
        cancelled_token.cancel();
        assert!(!thread_handle.join().unwrap());
        drop(guard);
    }
}
