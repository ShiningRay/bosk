//! 提交失败模型与到 [`git_engine::WriteError`] 的映射。

use std::fmt;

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
