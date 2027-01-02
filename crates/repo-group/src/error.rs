//! 错误模型与 git 失败分类。

use std::fmt;
use std::path::PathBuf;

/// git 子进程失败的稳定分类（便于调用方按原因决定提示/重试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitErrorKind {
    /// git 可执行文件无法启动（未安装或路径错误）。
    Spawn,
    /// 目标目录不是 git 仓库（或仓库路径无法进入）。
    NotARepository,
    /// 仓库锁冲突（`index.lock` / `HEAD.lock` 等）。
    LockConflict,
    /// 权限拒绝或只读文件系统。
    Permission,
    /// git 正常执行但前置条件不满足（分支占用、脏工作树、引用不存在等）。
    Precondition,
    /// 远端/网络/认证失败。
    Network,
    /// 其他 git 失败。
    Other,
}

impl GitErrorKind {
    /// 稳定短标签（错误分类日志/断言用）。
    pub fn code(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::NotARepository => "not_a_repository",
            Self::LockConflict => "lock_conflict",
            Self::Permission => "permission",
            Self::Precondition => "precondition",
            Self::Network => "network",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for GitErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// `repo-group` 统一错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupError {
    /// 调用参数不合法（空名称、前导 `-`、NUL 等），在 spawn git 之前拒绝。
    InvalidInput {
        /// 失败原因。
        message: String,
    },
    /// git 命令执行失败。
    Git {
        /// 失败分类。
        kind: GitErrorKind,
        /// 实际执行的完整 argv（含 `git -C <repo>` 与 `-c` 配置）。
        argv: Vec<String>,
        /// 进程退出码（被信号终止时为 `None`）。
        exit_code: Option<i32>,
        /// 单行摘要消息（含分类/首条错误行）。
        message: String,
        /// 完整 stderr。
        stderr: String,
    },
    /// 本地文件系统读取失败（路径解析等）。
    Io {
        /// 相关路径。
        path: PathBuf,
        /// 失败原因。
        message: String,
    },
    /// git 输出无法按预期格式解析。
    Parse {
        /// 解析上下文（如 `"worktree list"`）。
        context: &'static str,
        /// 失败原因。
        message: String,
    },
    /// worktree 分支占用冲突：目标分支已被某 worktree 检出。
    BranchOccupied {
        /// 被占用的分支短名。
        branch: String,
        /// 占用该分支的 worktree 路径（来自 `git worktree list --porcelain`）。
        worktree_path: PathBuf,
    },
}

impl GroupError {
    /// 构造参数错误。
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::InvalidInput {
            message: message.into(),
        }
    }

    /// git 失败对应的分类；非 git 失败返回 `None`。
    pub fn git_kind(&self) -> Option<GitErrorKind> {
        match self {
            Self::Git { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    /// git 失败的完整 stderr；非 git 失败返回 `None`。
    pub fn stderr(&self) -> Option<&str> {
        match self {
            Self::Git { stderr, .. } => Some(stderr),
            _ => None,
        }
    }

    /// 是否为分支占用冲突。
    pub fn is_branch_occupied(&self) -> bool {
        matches!(self, Self::BranchOccupied { .. })
    }
}

impl fmt::Display for GroupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput { message } => write!(f, "invalid input: {message}"),
            Self::Git {
                kind,
                exit_code,
                message,
                ..
            } => {
                let code = exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "signal".into());
                write!(f, "git error [{}] (exit {code}): {message}", kind.code())
            }
            Self::Io { path, message } => {
                write!(f, "io error at {}: {message}", path.display())
            }
            Self::Parse { context, message } => {
                write!(f, "failed to parse {context}: {message}")
            }
            Self::BranchOccupied {
                branch,
                worktree_path,
            } => write!(
                f,
                "branch '{branch}' is already checked out in worktree {}",
                worktree_path.display()
            ),
        }
    }
}

impl std::error::Error for GroupError {}
