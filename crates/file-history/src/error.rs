//! 文件历史错误模型：类别 + 静态上下文 + 动态消息（含 git stderr）。
//!
//! 调用方按 [`FileHistoryErrorKind`] 做程序化分流；取消返回
//! [`FileHistoryErrorKind::Cancelled`]，空仓库返回
//! [`FileHistoryErrorKind::EmptyRepository`]，路径没有任何提交历史返回
//! [`FileHistoryErrorKind::PathNotFound`]。

use std::fmt;

/// 错误类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileHistoryErrorKind {
    /// 仓库路径或文件路径非法：不是合法 UTF-8、为空或含 NUL。
    InvalidPath,
    /// 选项非法：`limit = 0` 或 `limit + 1` 溢出。
    InvalidOptions,
    /// revision / commit 非法：为空、含 NUL 或以 `-` 开头（防止被 git 当成选项）。
    InvalidRevision,
    /// 目标路径不是 git 仓库（不存在、不是目录、不在仓库内）。
    NotARepository,
    /// 目标路径在选定历史中没有任何提交（不存在、未提交或不在该 revision 下）。
    PathNotFound,
    /// 仓库尚无任何提交（unborn HEAD）。
    EmptyRepository,
    /// 找不到配置的 git 可执行文件（spawn 返回 `NotFound`）。
    GitNotFound,
    /// 子进程或读取线程启动失败。
    SpawnFailed,
    /// git 子进程以非零状态退出（非仓库、空仓库、revision 或对象错误等）。
    ProcessFailed,
    /// git 输出无法按约定记录格式解析。
    MalformedOutput,
    /// 被 [`CancelToken`](crate::CancelToken) 取消（进程树已终止并回收）。
    Cancelled,
    /// 管道读取、等待子进程等 IO 错误。
    Io,
}

/// 文件历史错误：类别 + 静态上下文 + 动态消息（可附带截断的 git stderr）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHistoryError {
    /// 错误类别（程序化分流）。
    pub kind: FileHistoryErrorKind,
    /// 发生位置（如 `spawn git log` / `git log`）。
    pub context: &'static str,
    /// 可读消息（含底层错误或 stderr 摘要）。
    pub message: String,
    /// git 子进程 stderr 原文（若有；最多保留 64 KiB）。
    pub stderr: Option<String>,
}

impl FileHistoryError {
    pub(crate) fn new(
        kind: FileHistoryErrorKind,
        context: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            context,
            message: message.into(),
            stderr: None,
        }
    }

    pub(crate) fn with_stderr(
        kind: FileHistoryErrorKind,
        context: &'static str,
        message: impl Into<String>,
        stderr: String,
    ) -> Self {
        let stderr = stderr.trim().to_owned();
        Self {
            kind,
            context,
            message: message.into(),
            stderr: if stderr.is_empty() {
                None
            } else {
                Some(stderr)
            },
        }
    }

    pub(crate) fn invalid_path(message: impl Into<String>) -> Self {
        Self::new(FileHistoryErrorKind::InvalidPath, "validate path", message)
    }

    pub(crate) fn invalid_options(message: impl Into<String>) -> Self {
        Self::new(
            FileHistoryErrorKind::InvalidOptions,
            "validate options",
            message,
        )
    }

    pub(crate) fn invalid_revision(message: impl Into<String>) -> Self {
        Self::new(
            FileHistoryErrorKind::InvalidRevision,
            "validate revision",
            message,
        )
    }

    pub(crate) fn path_not_found(path: &str) -> Self {
        Self::new(
            FileHistoryErrorKind::PathNotFound,
            "git log",
            format!("no commits found for path '{path}'"),
        )
    }

    pub(crate) fn cancelled() -> Self {
        Self::new(
            FileHistoryErrorKind::Cancelled,
            "git log",
            "operation cancelled",
        )
    }
}

impl fmt::Display for FileHistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "file-history {}: {} ({:?})",
            self.context, self.message, self.kind
        )
    }
}

impl std::error::Error for FileHistoryError {}

/// 将 git 非零退出时的 stderr 归类。
///
/// 注意：损坏对象（`fatal: bad object ...` / `fatal: unable to read tree ...`）
/// 属于 `ProcessFailed`，不能误判成 revision 错误。
pub(crate) fn classify_stderr(stderr: &str) -> FileHistoryErrorKind {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("not a git repository")
        || lower.contains("cannot change to")
        || lower.contains("not a working tree")
    {
        FileHistoryErrorKind::NotARepository
    } else if lower.contains("does not have any commits yet")
        || lower.contains("bad default revision 'head'")
    {
        FileHistoryErrorKind::EmptyRepository
    } else if lower.contains("bad revision")
        || lower.contains("unknown revision")
        || lower.contains("not a valid object name")
        || lower.contains("invalid object name")
        || lower.contains("ambiguous argument")
    {
        FileHistoryErrorKind::InvalidRevision
    } else if lower.contains("no such path")
        || (lower.contains("pathspec") && lower.contains("did not match"))
    {
        FileHistoryErrorKind::PathNotFound
    } else {
        FileHistoryErrorKind::ProcessFailed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_repository_empty_revision_and_object_errors() {
        for stderr in [
            "fatal: not a git repository (or any of the parent directories): .git",
            "fatal: cannot change to 'missing': No such file or directory",
            "fatal: not a working tree",
        ] {
            assert_eq!(
                classify_stderr(stderr),
                FileHistoryErrorKind::NotARepository,
                "stderr={stderr:?}"
            );
        }
        for stderr in [
            "fatal: your current branch 'main' does not have any commits yet",
            "fatal: bad default revision 'HEAD'",
        ] {
            assert_eq!(
                classify_stderr(stderr),
                FileHistoryErrorKind::EmptyRepository,
                "stderr={stderr:?}"
            );
        }
        for stderr in [
            "fatal: bad revision 'no-such-rev'",
            "fatal: ambiguous argument 'nope': unknown revision or path not in the working tree.",
            "fatal: Not a valid object name nope",
        ] {
            assert_eq!(
                classify_stderr(stderr),
                FileHistoryErrorKind::InvalidRevision,
                "stderr={stderr:?}"
            );
        }
        for stderr in [
            "error: Could not read 1111111111111111111111111111111111111111\nfatal: bad object HEAD",
            "fatal: unable to read tree 2222222222222222222222222222222222222222",
            "fatal: unable to read corrupt object",
        ] {
            assert_eq!(
                classify_stderr(stderr),
                FileHistoryErrorKind::ProcessFailed,
                "stderr={stderr:?}"
            );
        }
    }
}
