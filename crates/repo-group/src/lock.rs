//! 按 gitdir（共享 commondir）串行的进程内锁表。
//!
//! 同一 `RepoGroup` 的主仓与所有 linked worktree 共享同一个 commondir，
//! 因此得到相同的锁键；不同仓库/独立 submodule 的 gitdir 各自独立，可并发。

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::model::RepoGroup;
use crate::path_util::{key_from_path, resolve_common_gitdir};

/// 计算仓库的每-gitdir 串行锁键（规范化 commondir 路径）。
pub fn gitdir_lock_key(repo: &Path) -> String {
    key_from_path(&resolve_common_gitdir(repo))
}

#[derive(Debug, Default)]
struct LockState {
    held: HashSet<String>,
}

#[derive(Debug, Default)]
struct LockInner {
    state: Mutex<LockState>,
    changed: Condvar,
}

/// 按 gitdir 串行的可共享锁表（克隆共享同一把锁）。
///
/// 用法：
/// - [`RepoGroupLock::run`] / [`RepoGroupLock::run_for_group`] 把一段任务包在
///   gitdir 串行区内；
/// - [`crate::GitExecutor::serialized`] 在持有锁的期间提供 [`crate::LockedRepo`]
///   执行一条或多条 git 命令。
#[derive(Debug, Clone, Default)]
pub struct RepoGroupLock {
    inner: Arc<LockInner>,
}

impl RepoGroupLock {
    /// 新建空锁表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 进程级共享锁表：所有默认构造的管理器/执行器共用，保证同一进程内
    /// 同一 gitdir 的 git 任务默认串行。
    pub fn global() -> Self {
        static GLOBAL: OnceLock<RepoGroupLock> = OnceLock::new();
        GLOBAL.get_or_init(RepoGroupLock::new).clone()
    }

    /// 获取仓库对应 gitdir 的串行守卫；同键任务在此阻塞直到前一个守卫释放。
    pub fn acquire(&self, repo: &Path) -> GitdirLockGuard {
        self.acquire_key(gitdir_lock_key(repo))
    }

    /// 在 gitdir 串行区内执行任务。
    pub fn run<T>(&self, repo: &Path, task: impl FnOnce() -> T) -> T {
        let _guard = self.acquire(repo);
        task()
    }

    /// 在 [`RepoGroup`] 主仓对应 gitdir 的串行区内执行任务。
    pub fn run_for_group<T>(&self, group: &RepoGroup, task: impl FnOnce() -> T) -> T {
        let _guard = self.acquire(&group.main);
        task()
    }

    /// 当前已被持有的锁键快照（按字典序，诊断/测试用）。
    pub fn held_keys(&self) -> Vec<String> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut keys: Vec<String> = state.held.iter().cloned().collect();
        keys.sort();
        keys
    }

    fn acquire_key(&self, key: String) -> GitdirLockGuard {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.held.contains(&key) {
            state = self
                .inner
                .changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        state.held.insert(key.clone());
        drop(state);
        GitdirLockGuard {
            inner: self.inner.clone(),
            key,
        }
    }
}

/// 持有 gitdir 串行锁的 RAII 守卫；drop 时释放并唤醒等待者。
#[derive(Debug)]
pub struct GitdirLockGuard {
    inner: Arc<LockInner>,
    key: String,
}

impl GitdirLockGuard {
    /// 本守卫持有的锁键（规范化 commondir 路径）。
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for GitdirLockGuard {
    fn drop(&mut self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.held.remove(&self.key);
        drop(state);
        self.inner.changed.notify_all();
    }
}
