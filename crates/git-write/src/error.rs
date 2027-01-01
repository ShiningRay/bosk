//! 提交 / 分支失败模型与到 [`git_engine::WriteError`] 的映射。

use std::fmt;
use std::path::PathBuf;

use git_engine::{WriteError, WriteErrorKind};

/// 提交 / amend 失败。两种变体都保留用户原稿 `draft`，绝不因失败丢弃。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    /// git 钩子（`prepare-commit-msg` / `pre-commit` / `commit-msg` 等）以非零
    /// 退出码拒绝提交。
    ///
    /// `hook_output` 合并捕获 git 进程的 stdout 与 stderr（Git 会把钩子的
    /// stdout/stderr 都输出到自己的 stderr）；静默拒绝时为空串。
    /// `draft` 是调用方传入的原始消息（未做任何清理/截断）。
    Rejected { hook_output: String, draft: String },
    /// 其它失败（无暂存内容、index.lock 冲突、空消息、进程无法启动等）。
    /// `error` 保留映射后的 [`WriteErrorKind`] / stderr / exit_code，`draft`
    /// 仍是用户原稿。
    Failed {
        error: Box<WriteError>,
        draft: String,
    },
}

impl CommitError {
    /// 映射后的错误类别；[`CommitError::Rejected`] 恒为
    /// [`WriteErrorKind::HookRejected`]。
    pub fn kind(&self) -> WriteErrorKind {
        match self {
            Self::Rejected { .. } => WriteErrorKind::HookRejected,
            Self::Failed { error, .. } => error.kind,
        }
    }

    /// 用户原始消息草稿（失败时保留）。
    pub fn draft(&self) -> &str {
        match self {
            Self::Rejected { draft, .. } | Self::Failed { draft, .. } => draft,
        }
    }

    /// 钩子拒绝时捕获的输出；其它失败为 `None`。
    pub fn hook_output(&self) -> Option<&str> {
        match self {
            Self::Rejected { hook_output, .. } => Some(hook_output),
            Self::Failed { .. } => None,
        }
    }

    /// 是否由钩子拒绝导致。
    pub fn is_hook_rejected(&self) -> bool {
        matches!(self, Self::Rejected { .. })
    }

    /// 以引用形式取得映射后的 [`WriteError`]（克隆）。
    pub fn to_write_error(&self) -> WriteError {
        self.clone().into()
    }
}

impl From<CommitError> for WriteError {
    fn from(err: CommitError) -> Self {
        match err {
            CommitError::Rejected { hook_output, .. } => WriteError {
                kind: WriteErrorKind::HookRejected,
                context: "commit",
                message: "git hook rejected commit".to_owned(),
                lock_conflict: false,
                hook_rejected: Some(hook_output.clone()),
                exit_code: None,
                stderr: hook_output,
            },
            CommitError::Failed { error, .. } => *error,
        }
    }
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommitError::Rejected { draft, .. } => write!(
                f,
                "git-write commit rejected by hook (draft preserved: {} bytes)",
                draft.len()
            ),
            CommitError::Failed { error, draft } => {
                write!(f, "{error} (draft preserved: {} bytes)", draft.len())
            }
        }
    }
}

impl std::error::Error for CommitError {}

/// 分支操作失败（创建 / 删除 / 重命名 / checkout / 远端删除）。
///
/// 明确区分需要用户确认的脏工作区（[`BranchError::DirtyWorktree`]）、
/// worktree 分支占用（含占用路径）、当前分支删除与未合并分支拒绝；其余
/// git 失败保留映射后的 [`WriteError`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchError {
    /// 工作区有 staged / unstaged / untracked 变更，且调用方未设置
    /// `BranchOpOptions::allow_dirty`。HEAD 与工作区均未改动。
    DirtyWorktree { status: String },
    /// 目标分支已在其它 worktree 检出；`worktree_path` 是占用者路径。
    WorktreeOccupied {
        branch: String,
        worktree_path: PathBuf,
    },
    /// 试图删除当前 worktree 正在检出的分支（git 禁止，即使 force）。
    CurrentBranch { branch: String },
    /// 非强制删除（`-d`）被 git 拒绝：分支尚未完全合并；显式 `force=true`
    /// 才使用 `-D`。
    NotMerged { branch: String, stderr: String },
    /// 其它失败（非法/不存在的分支名、分支已存在、start 无效、lock 冲突、
    /// spawn 失败、远端拒绝等），已映射到 [`WriteErrorKind`]。
    Failed { error: Box<WriteError> },
}

impl BranchError {
    /// 映射后的错误类别；前四种显式变体均为
    /// [`WriteErrorKind::Precondition`]。
    pub fn kind(&self) -> WriteErrorKind {
        match self {
            Self::DirtyWorktree { .. }
            | Self::WorktreeOccupied { .. }
            | Self::CurrentBranch { .. }
            | Self::NotMerged { .. } => WriteErrorKind::Precondition,
            Self::Failed { error } => error.kind,
        }
    }

    /// 以拥有所有权的形式取得映射后的 [`WriteError`]。
    pub fn to_write_error(&self) -> WriteError {
        self.clone().into()
    }

    /// 占用冲突对应的 worktree 路径；其它变体为 `None`。
    pub fn worktree_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::WorktreeOccupied { worktree_path, .. } => Some(worktree_path),
            _ => None,
        }
    }

    /// 脏工作区时的 `git status --porcelain` 输出；其它变体为 `None`。
    pub fn dirty_status(&self) -> Option<&str> {
        match self {
            Self::DirtyWorktree { status } => Some(status),
            _ => None,
        }
    }
}

impl From<BranchError> for WriteError {
    fn from(err: BranchError) -> Self {
        match err {
            BranchError::DirtyWorktree { status } => {
                let entries = status
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .count();
                let first = status
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("dirty");
                WriteError {
                    kind: WriteErrorKind::Precondition,
                    context: "checkout",
                    message: format!(
                        "worktree is dirty ({entries} changed/untracked path(s)); checkout requires confirmation (allow_dirty=true): {first}"
                    ),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: None,
                    stderr: status,
                }
            }
            BranchError::WorktreeOccupied {
                branch,
                worktree_path,
            } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "branch",
                message: format!(
                    "branch '{branch}' is checked out in another worktree at {}",
                    worktree_path.display()
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            },
            BranchError::CurrentBranch { branch } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "branch delete",
                message: format!(
                    "cannot delete branch '{branch}': it is currently checked out in this worktree"
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            },
            BranchError::NotMerged { branch, stderr } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "branch delete",
                message: format!(
                    "branch '{branch}' is not fully merged; refusing non-force delete (use force=true / git branch -D to force)"
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr,
            },
            BranchError::Failed { error } => *error,
        }
    }
}

impl fmt::Display for BranchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirtyWorktree { status } => write!(
                f,
                "worktree is dirty ({} status line(s)); checkout requires confirmation",
                status
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .count()
            ),
            Self::WorktreeOccupied {
                branch,
                worktree_path,
            } => write!(
                f,
                "branch '{branch}' is checked out in another worktree at {}",
                worktree_path.display()
            ),
            Self::CurrentBranch { branch } => {
                write!(f, "cannot delete current branch '{branch}'")
            }
            Self::NotMerged { branch, .. } => {
                write!(
                    f,
                    "branch '{branch}' is not fully merged; force delete required"
                )
            }
            Self::Failed { error } => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for BranchError {}
