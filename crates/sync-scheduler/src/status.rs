//! 每仓库 fetch 结果与状态模型（docs/plan.md §10.12「结果与反馈」）。

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::clock::TimestampMs;

/// 跳过一次到点 fetch 的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// 仓库没有任何 remote（或配置指定的 remote 均不存在）。
    NoRemote,
    /// 离线（连接性探测为 false）；按退避重试。
    Offline,
    /// 配置禁用（全局关闭或仓库级禁用）。
    Disabled,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoRemote => "no-remote",
            Self::Offline => "offline",
            Self::Disabled => "disabled",
        })
    }
}

/// 失败类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// 网络类失败（不可达 / DNS / 连接超时等）。
    Network,
    /// 认证失败（凭据缺失/错误，错误文案已脱敏）。
    Auth,
    /// 单次 fetch 超时。
    Timeout,
    /// 被取消（停止调度器）。
    Cancelled,
    /// 其它 git / 环境错误（错误文案已脱敏）。
    Other,
}

/// 带类别与（已脱敏）摘要的失败原因。
///
/// `message` 只能经 [`FailureReason::network`] 等构造器写入——构造器统一
/// 过 [`git_engine::redact_url_credentials`]，保证 URL 里的 userinfo 凭据
/// 绝不进入状态快照 / 状态 JSON；序列化持久化后读回也保持脱敏。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureReason {
    kind: FailureKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl FailureReason {
    /// 网络失败（脱敏后保存）。
    pub fn network(message: impl Into<String>) -> Self {
        Self::with_message(FailureKind::Network, Some(message.into()))
    }

    /// 认证失败（脱敏后保存）。
    pub fn auth(message: impl Into<String>) -> Self {
        Self::with_message(FailureKind::Auth, Some(message.into()))
    }

    /// 超时。
    pub fn timeout() -> Self {
        Self {
            kind: FailureKind::Timeout,
            message: None,
        }
    }

    /// 已取消。
    pub fn cancelled() -> Self {
        Self {
            kind: FailureKind::Cancelled,
            message: None,
        }
    }

    /// 其它失败（脱敏后保存）。
    pub fn other(message: impl Into<String>) -> Self {
        Self::with_message(FailureKind::Other, Some(message.into()))
    }

    fn with_message(kind: FailureKind, message: Option<String>) -> Self {
        Self {
            kind,
            message: message.map(|m| git_engine::redact_url_credentials(&m)),
        }
    }

    /// 失败类别。
    pub fn kind(&self) -> FailureKind {
        self.kind
    }

    /// 脱敏后的摘要（可能为空）。
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    /// 是否属于可退避重试的失败（当前所有 `Failed` 都按同一退避序列）。
    pub fn is_cancelled(&self) -> bool {
        self.kind == FailureKind::Cancelled
    }

    fn redacted(&self) -> Self {
        Self {
            kind: self.kind,
            message: self
                .message
                .as_ref()
                .map(|m| git_engine::redact_url_credentials(m)),
        }
    }
}

impl fmt::Display for FailureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            FailureKind::Network => "network",
            FailureKind::Auth => "auth",
            FailureKind::Timeout => "timeout",
            FailureKind::Cancelled => "cancelled",
            FailureKind::Other => "other",
        };
        match &self.message {
            Some(message) if !message.is_empty() => write!(f, "{kind}: {message}"),
            _ => f.write_str(kind),
        }
    }
}

/// 一次到点 fetch 的结果（issue #61 规格的四态）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchOutcome {
    /// 取回了远端更新（远端引用 / 远程跟踪分支发生变化）。
    Updated,
    /// 远端无变化。
    UpToDate,
    /// 跳过（无 remote / 离线 / 禁用），附原因。
    Skipped(SkipReason),
    /// 失败，附已脱敏原因。
    Failed(FailureReason),
}

impl FetchOutcome {
    /// 是否成功完成一次 fetch（Updated / UpToDate）。
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Updated | Self::UpToDate)
    }

    /// 是否失败。
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failed(_))
    }

    /// 是否跳过。
    pub fn is_skipped(&self) -> bool {
        matches!(self, Self::Skipped(_))
    }

    /// 稳定短标签（状态行 / 日志用）。
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Updated => "updated",
            Self::UpToDate => "up-to-date",
            Self::Skipped(SkipReason::NoRemote) => "skipped:no-remote",
            Self::Skipped(SkipReason::Offline) => "skipped:offline",
            Self::Skipped(SkipReason::Disabled) => "skipped:disabled",
            Self::Failed(reason) => match reason.kind() {
                FailureKind::Network => "failed:network",
                FailureKind::Auth => "failed:auth",
                FailureKind::Timeout => "failed:timeout",
                FailureKind::Cancelled => "failed:cancelled",
                FailureKind::Other => "failed:other",
            },
        }
    }

    pub(crate) fn redacted(&self) -> Self {
        match self {
            Self::Failed(reason) => Self::Failed(reason.redacted()),
            other => other.clone(),
        }
    }
}

impl fmt::Display for FetchOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Updated => f.write_str("updated"),
            Self::UpToDate => f.write_str("up-to-date"),
            Self::Skipped(reason) => write!(f, "skipped({reason})"),
            Self::Failed(reason) => write!(f, "failed({reason})"),
        }
    }
}

/// 每仓库状态快照（供 UI 状态行 / #60 定时更新消费）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchStatus {
    /// 仓库工作区路径（注册时的路径）。
    pub repo: PathBuf,
    /// 解析出的 gitdir（linked worktree 指向 `.git/worktrees/<name>`）。
    pub gitdir: PathBuf,
    /// 最近一次到点尝试的时间（离线跳过也算一次尝试）。
    pub last_attempt_at: Option<TimestampMs>,
    /// 最近一次成功（Updated / UpToDate）的时间。
    pub last_success_at: Option<TimestampMs>,
    /// 最近结果；尚未尝试时为 `None`。
    pub outcome: Option<FetchOutcome>,
    /// 下次到期时间；禁用时为 `None`。
    pub next_due: Option<TimestampMs>,
    /// 连续失败次数（用于 30s → 2min → 5min 退避；成功后归零）。
    pub consecutive_failures: u32,
}

/// `<state-dir>/fetch-status.json` 的持久化形态（可选）。
pub const STATUS_VERSION: u32 = 1;

/// 可选持久化的上次结果快照文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedStatusFile {
    /// schema 版本（当前 [`STATUS_VERSION`]）。
    pub version: u32,
    /// 写入时间。
    pub saved_at_ms: Option<TimestampMs>,
    /// 各仓库状态（按仓库 key 排序）。
    pub repos: Vec<FetchStatus>,
}
