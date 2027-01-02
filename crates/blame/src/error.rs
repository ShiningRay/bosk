//! blame 错误模型：类别 + 静态上下文 + 动态消息（含 git stderr）。
//!
//! 调用方按 [`BlameErrorKind`] 做程序化分流；取消返回
//! [`BlameErrorKind::Cancelled`]，二进制文件返回 [`BlameErrorKind::BinaryFile`]。

use std::fmt;

/// 错误类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlameErrorKind {
    /// 仓库路径不是合法 UTF-8 / 为空 / 含 NUL，或目标路径非法。
    InvalidPath,
    /// revision 为空、含 NUL 或以 `-` 开头（防止被 git 当成选项）。
    InvalidRevision,
    /// 行范围非法（0 行、起点大于终点）。
    InvalidRange,
    /// 目标路径不是 git 仓库（不存在、不是目录、不在仓库内）。
    NotARepository,
    /// 目标文件在指定 revision / 仓库中不存在（或位于仓库外）。
    PathNotFound,
    /// 被 blame 的内容中出现 NUL 字节，按二进制文件拒绝。
    BinaryFile,
    /// 找不到配置的 git 可执行文件（spawn 返回 `NotFound`）。
    GitNotFound,
    /// 子进程或读取线程启动失败。
    SpawnFailed,
    /// git 子进程以非零状态退出（非仓库、路径、范围或 revision 错误）。
    ProcessFailed,
    /// git 输出无法按 `--line-porcelain` 约定格式解析。
    MalformedOutput,
    /// 被 [`CancelToken`](crate::CancelToken) 取消（进程树已终止并回收）。
    Cancelled,
    /// 管道读取、等待子进程等 IO 错误。
    Io,
}

/// blame 错误：类别 + 静态上下文 + 动态消息（可附带截断的 git stderr）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameError {
    /// 错误类别（程序化分流）。
    pub kind: BlameErrorKind,
    /// 发生位置（如 `spawn git blame` / `git blame`）。
    pub context: &'static str,
    /// 可读消息（含底层错误或 stderr 摘要）。
    pub message: String,
    /// git 子进程 stderr 原文（若有；最多保留 64 KiB）。
    pub stderr: Option<String>,
}

impl BlameError {
    pub(crate) fn new(
        kind: BlameErrorKind,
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
        kind: BlameErrorKind,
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
        Self::new(BlameErrorKind::InvalidPath, "validate path", message)
    }

    pub(crate) fn invalid_revision(message: impl Into<String>) -> Self {
        Self::new(
            BlameErrorKind::InvalidRevision,
            "validate revision",
            message,
        )
    }

    pub(crate) fn invalid_range(message: impl Into<String>) -> Self {
        Self::new(BlameErrorKind::InvalidRange, "validate line range", message)
    }

    pub(crate) fn cancelled() -> Self {
        Self::new(
            BlameErrorKind::Cancelled,
            "git blame",
            "operation cancelled",
        )
    }

    pub(crate) fn binary() -> Self {
        Self::new(
            BlameErrorKind::BinaryFile,
            "parse git blame output",
            "file appears to be binary (NUL byte in blamed content)",
        )
    }
}

impl fmt::Display for BlameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "blame {}: {} ({:?})",
            self.context, self.message, self.kind
        )
    }
}

impl std::error::Error for BlameError {}

/// 将 git 非零退出时的 stderr 归类。
pub(crate) fn classify_stderr(stderr: &str) -> BlameErrorKind {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("not a git repository")
        || lower.contains("cannot change to")
        || lower.contains("not a working tree")
    {
        BlameErrorKind::NotARepository
    } else if lower.contains("no such path")
        || lower.contains("does not exist in")
        || lower.contains("exists on disk, but not in")
        || lower.contains("is outside repository")
        || (lower.contains("pathspec") && lower.contains("did not match"))
    {
        BlameErrorKind::PathNotFound
    } else if (lower.contains("has only") && lower.contains("lines"))
        || lower.contains("invalid line range")
        || lower.contains("range specifier")
    {
        BlameErrorKind::InvalidRange
    } else if lower.contains("bad revision")
        || lower.contains("unknown revision")
        || lower.contains("not a valid object name")
        || lower.contains("invalid object name")
        || lower.contains("ambiguous argument")
    {
        BlameErrorKind::InvalidRevision
    } else {
        BlameErrorKind::ProcessFailed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_repository_path_range_and_revision_errors() {
        for stderr in [
            "fatal: not a git repository (or any of the parent directories): .git",
            "fatal: cannot change to 'missing': No such file or directory",
            "fatal: not a working tree",
        ] {
            assert_eq!(
                classify_stderr(stderr),
                BlameErrorKind::NotARepository,
                "stderr={stderr:?}"
            );
        }
        for stderr in [
            "fatal: no such path 'nope.txt' in HEAD",
            "fatal: path 'a.txt' does not exist in 'HEAD'",
            "fatal: 'outside.txt' is outside repository at '/tmp/repo'",
            "error: pathspec 'nope' did not match any file(s) known to git",
        ] {
            assert_eq!(
                classify_stderr(stderr),
                BlameErrorKind::PathNotFound,
                "stderr={stderr:?}"
            );
        }
        for stderr in [
            "fatal: file big.txt has only 2 lines",
            "fatal: invalid line range",
        ] {
            assert_eq!(
                classify_stderr(stderr),
                BlameErrorKind::InvalidRange,
                "stderr={stderr:?}"
            );
        }
        for stderr in [
            "fatal: bad revision 'nonexistentrev'",
            "fatal: ambiguous argument 'nope': unknown revision or path not in the working tree.",
            "fatal: Not a valid object name nope",
        ] {
            assert_eq!(
                classify_stderr(stderr),
                BlameErrorKind::InvalidRevision,
                "stderr={stderr:?}"
            );
        }
        assert_eq!(
            classify_stderr("fatal: unable to read corrupt object"),
            BlameErrorKind::ProcessFailed
        );
    }
}
