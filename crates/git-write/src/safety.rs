//! 写操作安全（issue #31）：`index.lock` 检测 / 重试 / 显式清理与失败不损坏不变量。
//!
//! 默认绝不自动删除 `index.lock`：只有调用方显式调用
//! [`remove_stale_index_lock`] 才会删除锁文件。写操作在 spawn git 之前先解析
//! 当前 worktree 的 `index.lock` 路径（`git rev-parse --git-path index.lock`，
//! linked worktree 解析到 `.git/worktrees/<name>/index.lock`）；存在即返回带
//! 路径与恢复建议的 [`WriteErrorKind::LockConflict`]。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use git_engine::{WriteError, WriteErrorKind};

use crate::error::{
    BranchError, CommitError, MergeRebaseError, ReflogError, StageError, StashError, TagError,
};
use crate::git;

/// 默认最大尝试次数（包含首次尝试）。
pub const DEFAULT_LOCK_RETRY_ATTEMPTS: u32 = 3;
/// 默认每次重试前的等待间隔。
pub const DEFAULT_LOCK_RETRY_BACKOFF: Duration = Duration::from_millis(100);

/// index.lock 冲突重试策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// 总尝试次数（包含首次尝试；0 按 1 处理）。
    pub attempts: u32,
    /// 两次尝试之间的固定等待间隔（`Duration::ZERO` 表示不等待）。
    pub backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: DEFAULT_LOCK_RETRY_ATTEMPTS,
            backoff: DEFAULT_LOCK_RETRY_BACKOFF,
        }
    }
}

impl RetryPolicy {
    /// 自定义尝试次数与等待间隔（`attempts == 0` 归一化为 1）。
    pub fn new(attempts: u32, backoff: Duration) -> Self {
        Self {
            attempts: attempts.max(1),
            backoff,
        }
    }

    /// 设置最大尝试次数（至少为 1）。
    pub fn with_attempts(mut self, attempts: u32) -> Self {
        self.attempts = attempts.max(1);
        self
    }

    /// 设置每次重试前的等待间隔。
    pub fn with_backoff(mut self, backoff: Duration) -> Self {
        self.backoff = backoff;
        self
    }
}

/// `retry_on_lock` 可重试错误分类接口。
pub trait LockConflictError {
    /// 是否属于 `index.lock` / 其它 git 锁冲突（仅此类错误会被重试）。
    fn is_lock_conflict(&self) -> bool;
    /// 重试耗尽后为最后的错误补充尝试次数信息（非锁错误原样返回）。
    fn with_retry_exhausted(self, attempts: u32) -> Self;
}

impl LockConflictError for WriteError {
    fn is_lock_conflict(&self) -> bool {
        self.kind == WriteErrorKind::LockConflict || self.lock_conflict
    }

    fn with_retry_exhausted(mut self, attempts: u32) -> Self {
        if self.is_lock_conflict() && attempts > 1 {
            self.message
                .push_str(&format!("; retry exhausted after {attempts} attempt(s)"));
        }
        self
    }
}

impl LockConflictError for CommitError {
    fn is_lock_conflict(&self) -> bool {
        self.kind() == WriteErrorKind::LockConflict
    }

    fn with_retry_exhausted(self, attempts: u32) -> Self {
        match self {
            Self::Failed { error, draft } => Self::Failed {
                error: Box::new(error.with_retry_exhausted(attempts)),
                draft,
            },
            Self::SigningFailed { kind, error, draft } => Self::SigningFailed {
                kind,
                error: Box::new(error.with_retry_exhausted(attempts)),
                draft,
            },
            Self::Rejected { .. } => self,
        }
    }
}

impl LockConflictError for BranchError {
    fn is_lock_conflict(&self) -> bool {
        self.kind() == WriteErrorKind::LockConflict
    }

    fn with_retry_exhausted(self, attempts: u32) -> Self {
        match self {
            Self::Failed { error } => Self::Failed {
                error: Box::new(error.with_retry_exhausted(attempts)),
            },
            other => other,
        }
    }
}

impl LockConflictError for MergeRebaseError {
    fn is_lock_conflict(&self) -> bool {
        self.kind() == WriteErrorKind::LockConflict
    }

    fn with_retry_exhausted(self, attempts: u32) -> Self {
        match self {
            Self::Failed { error } => Self::Failed {
                error: Box::new(error.with_retry_exhausted(attempts)),
            },
            other => other,
        }
    }
}

impl LockConflictError for StashError {
    fn is_lock_conflict(&self) -> bool {
        self.kind() == WriteErrorKind::LockConflict
    }

    fn with_retry_exhausted(self, attempts: u32) -> Self {
        match self {
            Self::Failed { error } => Self::Failed {
                error: Box::new(error.with_retry_exhausted(attempts)),
            },
            other => other,
        }
    }
}

impl LockConflictError for TagError {
    fn is_lock_conflict(&self) -> bool {
        self.kind() == WriteErrorKind::LockConflict
    }

    fn with_retry_exhausted(self, attempts: u32) -> Self {
        match self {
            Self::Failed { error } => Self::Failed {
                error: Box::new(error.with_retry_exhausted(attempts)),
            },
            Self::SigningFailed { kind, name, error } => Self::SigningFailed {
                kind,
                name,
                error: Box::new(error.with_retry_exhausted(attempts)),
            },
            other => other,
        }
    }
}

impl LockConflictError for ReflogError {
    fn is_lock_conflict(&self) -> bool {
        self.kind() == WriteErrorKind::LockConflict
    }

    fn with_retry_exhausted(self, attempts: u32) -> Self {
        match self {
            Self::Failed { error } => Self::Failed {
                error: Box::new(error.with_retry_exhausted(attempts)),
            },
            other => other,
        }
    }
}

impl LockConflictError for StageError {
    fn is_lock_conflict(&self) -> bool {
        self.kind() == WriteErrorKind::LockConflict
    }

    fn with_retry_exhausted(self, attempts: u32) -> Self {
        match self {
            Self::Failed { error } => Self::Failed {
                error: Box::new(error.with_retry_exhausted(attempts)),
            },
            other => other,
        }
    }
}

/// 遇到锁冲突时按 [`RetryPolicy`] 重试 `op`。
///
/// 仅当错误被 [`LockConflictError::is_lock_conflict`] 判定为锁冲突（例如
/// [`WriteErrorKind::LockConflict`]）时才等待 `policy.backoff` 后重试；其它
/// 错误立即返回、不重试。尝试次数耗尽返回最后一次错误，并在消息中附带
/// `retry exhausted after N attempt(s)`。该函数**不会**删除 `index.lock`。
pub fn retry_on_lock<T, E, F>(mut op: F, policy: RetryPolicy) -> Result<T, E>
where
    E: LockConflictError,
    F: FnMut() -> Result<T, E>,
{
    let attempts = policy.attempts.max(1);
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match op() {
            Ok(value) => return Ok(value),
            Err(error) => {
                if !error.is_lock_conflict() {
                    return Err(error);
                }
                if attempt >= attempts {
                    return Err(error.with_retry_exhausted(attempts));
                }
                if !policy.backoff.is_zero() {
                    std::thread::sleep(policy.backoff);
                }
            }
        }
    }
}

fn resolve_git_path(
    repo: &Path,
    path_name: &'static str,
    context: &'static str,
) -> Result<PathBuf, WriteError> {
    let capture = git::run_git_in(
        repo,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            path_name,
        ],
    )
    .map_err(|error| WriteError {
        kind: WriteErrorKind::Spawn,
        context,
        message: format!("failed to spawn git rev-parse --git-path {path_name}: {error}"),
        lock_conflict: false,
        hook_rejected: None,
        exit_code: None,
        stderr: String::new(),
    })?;
    // 兼容不支持 --path-format=absolute 的旧 git：退回相对路径输出。
    let capture = if capture.success {
        capture
    } else {
        git::run_git_in(repo, &["rev-parse", "--git-path", path_name]).map_err(|error| {
            WriteError {
                kind: WriteErrorKind::Spawn,
                context,
                message: format!("failed to spawn git rev-parse --git-path {path_name}: {error}"),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            }
        })?
    };
    if !capture.success {
        let summary = git::first_nonempty_line(&capture.stderr)
            .or_else(|| git::first_nonempty_line(&capture.stdout))
            .unwrap_or("no output");
        return Err(WriteError {
            kind: WriteErrorKind::Other,
            context,
            message: format!(
                "cannot resolve git path {path_name} for {}: {summary}",
                repo.display()
            ),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: capture.exit_code,
            stderr: capture.stderr,
        });
    }
    let raw = capture.stdout.trim();
    if raw.is_empty() {
        return Err(WriteError {
            kind: WriteErrorKind::Other,
            context,
            message: format!(
                "git rev-parse --git-path {path_name} returned empty output for {}",
                repo.display()
            ),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: capture.exit_code,
            stderr: capture.stderr,
        });
    }
    let path = PathBuf::from(raw);
    let path = if path.is_absolute() {
        path
    } else {
        repo.join(path)
    };
    Ok(git::normalize_native_path(path))
}

/// 解析当前仓库/worktree 的 `index.lock` 路径。
///
/// 使用 `git -C <repo> rev-parse --path-format=absolute --git-path index.lock`：
/// 普通仓库得到 `<repo>/.git/index.lock`，linked worktree 得到
/// `<common-git-dir>/worktrees/<name>/index.lock`（每个 worktree 有独立 index）。
/// 不支持 `--path-format=absolute` 的旧 git 退回相对输出并拼到 `repo` 上；
/// Windows 下统一为原生反斜杠显示形式。
pub fn index_lock_path(repo: &Path) -> Result<PathBuf, WriteError> {
    resolve_git_path(repo, "index.lock", "index lock detection")
}

/// 检测当前仓库/worktree 是否存在 `index.lock`；存在时返回解析后的完整路径。
pub fn detect_index_lock(repo: &Path) -> Option<PathBuf> {
    let path = index_lock_path(repo).ok()?;
    fs::symlink_metadata(&path).ok().map(|_| path)
}

/// 写操作前预检：先检查 `index.lock`（返回 `LockConflict`），再检查当前
/// worktree 的 index 文件 / gitdir 是否被标记只读（返回清晰的权限错误）。
pub(crate) fn preflight_write(repo: &Path, context: &'static str) -> Result<(), WriteError> {
    if let Some(path) = detect_index_lock(repo) {
        return Err(index_lock_error(&path, context));
    }
    let Ok(index_path) = resolve_git_path(repo, "index", context) else {
        // 不是 git 仓库 / 解析失败时交给后续 git 命令报原始错误。
        return Ok(());
    };
    if let Some(readonly) = readonly_path(&index_path) {
        return Err(readonly_repository_error(&readonly, context));
    }
    if let Some(git_dir) = index_path.parent()
        && let Some(readonly) = readonly_path(git_dir)
    {
        return Err(readonly_repository_error(&readonly, context));
    }
    Ok(())
}

fn readonly_path(path: &Path) -> Option<PathBuf> {
    let metadata = fs::metadata(path).ok()?;
    if metadata.permissions().readonly() {
        Some(path.to_path_buf())
    } else {
        None
    }
}

fn readonly_repository_error(path: &Path, context: &'static str) -> WriteError {
    WriteError {
        kind: WriteErrorKind::Other,
        context,
        message: format!(
            "git {context} blocked: permission denied / read-only repository at {}; git-write made no changes to index/HEAD/worktree. Clear the read-only attribute or restore write permission (chmod / ACL) on the git directory/index, then retry.",
            path.display()
        ),
        lock_conflict: false,
        hook_rejected: None,
        exit_code: None,
        stderr: String::new(),
    }
}

/// 构造带锁路径与恢复建议的 `LockConflict` 错误。
pub(crate) fn index_lock_error(lock_path: &Path, context: &'static str) -> WriteError {
    let shown = lock_path.display();
    WriteError {
        kind: WriteErrorKind::LockConflict,
        context,
        message: format!(
            "git {context} blocked: index.lock exists at {shown}; another git process may be using this repository (a running git command, IDE/GUI refresh, watcher or background fetch), or a crashed git process left a stale lock. Wait for active git operations to finish and confirm no git process is using this repository (check running git processes / `git status`), then manually remove the stale lock file if needed: {shown}. git-write never deletes index.lock automatically; remove_stale_index_lock must be called explicitly only after confirming the lock is stale."
        ),
        lock_conflict: true,
        hook_rejected: None,
        exit_code: None,
        stderr: String::new(),
    }
}

/// **显式**删除仓库的 `index.lock`（仅恢复流程使用）。
///
/// 风险：本函数不判断锁是否真的 stale，也不检查是否有其它 git/IDE 进程正在
/// 使用仓库；在另一个进程写入 index 时删除锁可能导致 index 损坏或并发写入
/// 交错。只应在调用方确认没有 git 操作进行中（检查进程列表、等待 IDE/后台
/// fetch 结束）后显式调用。返回被删除的锁路径；锁不存在时返回 `Ok(None)`。
/// 本 crate 的任何写操作与 [`retry_on_lock`] 都不会自动调用它。
pub fn remove_stale_index_lock(repo: &Path) -> Result<Option<PathBuf>, WriteError> {
    let path = index_lock_path(repo)?;
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            fs::remove_file(&path).map_err(|error| WriteError {
                kind: WriteErrorKind::Other,
                context: "remove stale index lock",
                message: format!(
                    "failed to remove stale index.lock at {}: {error}",
                    path.display()
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            })?;
            Ok(Some(path))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(WriteError {
            kind: WriteErrorKind::Other,
            context: "remove stale index lock",
            message: format!(
                "failed to inspect index.lock at {}: {error}",
                path.display()
            ),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: None,
            stderr: String::new(),
        }),
    }
}
