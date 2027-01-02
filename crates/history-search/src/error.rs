//! 历史搜索错误模型：类别 + 静态上下文 + 动态消息（含 git stderr）。
//!
//! 调用方按 [`SearchErrorKind`] 做程序化分流；取消不进入错误通道，而是以
//! [`SearchOutcome::Cancelled`](crate::SearchOutcome::Cancelled) 返回。

use std::fmt;

/// 错误类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchErrorKind {
    /// 查询参数非法（空查询、limit 为 0、空模式、含 NUL 等），在 spawn 前拒绝。
    InvalidQuery,
    /// 目标路径不是 git 仓库（不存在、不是目录、不在仓库内）。
    NotARepository,
    /// git 报告非法正则（`--grep` / `--author` 正则模式或 `-G`）。
    InvalidRegex,
    /// 找不到配置的 git 可执行文件（spawn 返回 `NotFound`）。
    GitNotFound,
    /// 子进程或读取线程启动失败。
    SpawnFailed,
    /// git 子进程以非零状态退出（非正则、非仓库错误）。
    ProcessFailed,
    /// git 输出无法按约定记录格式解析。
    MalformedOutput,
    /// 管道/等待等 IO 错误。
    Io,
}

/// 历史搜索错误：类别 + 静态上下文 + 动态消息（可附带截断的 git stderr）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchError {
    /// 错误类别（程序化分流）。
    pub kind: SearchErrorKind,
    /// 发生位置（如 `spawn git log` / `git log`）。
    pub context: &'static str,
    /// 可读消息（含底层错误或 stderr 摘要）。
    pub message: String,
    /// git 子进程 stderr 原文（若有；最多保留 64 KiB）。
    pub stderr: Option<String>,
}

impl SearchError {
    pub(crate) fn new(
        kind: SearchErrorKind,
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
        kind: SearchErrorKind,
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
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "history-search {}: {} ({:?})",
            self.context, self.message, self.kind
        )
    }
}

impl std::error::Error for SearchError {}
