//! 统一错误模型（issue #10：错误类型带上下文）。
//!
//! [`EngineError`] 携带四元信息：错误类别 [`EngineErrorKind`]（程序化匹配）、
//! `context`（发生位置，`&'static str`）、`message`（含底层错误串）。gix 的
//! 错误不进入公开 API，一律在此处消化为自有类型。

use std::fmt;

/// 错误类别：调用方可按类别做程序化分流（如 `Cancelled` 静默收尾）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineErrorKind {
    /// 打开/发现仓库失败（路径不存在、非 git 仓库、权限不足）。
    RepoOpen,
    /// HEAD 解析失败（unborn 之外的真实异常）。
    HeadResolve,
    /// refs 枚举/读取失败。
    RefsRead,
    /// revision walk 启动失败（线程 spawn、walk 初始化）。
    WalkStart,
    /// walk 过程中读提交失败。
    WalkRead,
    /// 对象不存在（OID 指向的对象缺失）。
    ObjectMissing,
    /// 对象读取/解码失败。
    ObjectRead,
    /// 路径参数非法（空段、`.`/`..`、反斜杠、NUL）。
    PathInvalid,
    /// 明确不支持（如 sha256 仓库）。
    Unsupported,
    /// 参数非法（Oid 解析等）。
    InvalidInput,
    /// cat-file 池等待句柄或子进程无进展超时（issue #11）。
    Timeout,
    /// cat-file 子进程 spawn 失败、意外退出或协议失步（issue #11）。
    ProcessFailed,
    /// 读取被取消：接收端断开或显式 [`CommitStream::cancel`](crate::CommitStream::cancel)。
    Cancelled,
}

/// 引擎统一错误：类别 + 静态上下文 + 动态消息（含底层错误）。
#[derive(Debug, Clone)]
pub struct EngineError {
    pub kind: EngineErrorKind,
    pub context: &'static str,
    pub message: String,
}

impl EngineError {
    pub(crate) fn new(
        kind: EngineErrorKind,
        context: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            context,
            message: message.into(),
        }
    }

    pub(crate) fn wrap(
        kind: EngineErrorKind,
        context: &'static str,
        err: impl fmt::Display,
    ) -> Self {
        Self::new(kind, context, err.to_string())
    }

    /// 读取是否因取消而中断（含接收端断开导致的发送失败）。
    pub fn is_cancelled(&self) -> bool {
        self.kind == EngineErrorKind::Cancelled
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "git-engine {}: {} ({:?})",
            self.context, self.message, self.kind
        )
    }
}

impl std::error::Error for EngineError {}

/// [`EngineError`] 版 `Result` 别名。
pub type EngineResult<T> = Result<T, EngineError>;

pub(crate) fn cancelled_send() -> EngineError {
    EngineError::new(
        EngineErrorKind::Cancelled,
        "send batch",
        "receiver dropped; reader stopped",
    )
}
