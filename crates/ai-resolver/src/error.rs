//! AI 冲突合并错误分类。
//!
//! 所有错误都是结构化枚举，不携带 API key 明文（key 只在 provider 请求头与
//! keychain 中出现，错误消息经过脱敏）。

use std::fmt;
use std::path::PathBuf;

/// 上下文排除原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExcludeReason {
    /// 二进制文件（扩展名或内容含 NUL/控制字符）。
    Binary,
    /// 被配置排除的 lockfile（默认 `Cargo.lock` 等）。
    Lockfile,
    /// 生成文件（如压缩产物、source map、生成代码）。
    Generated,
}

impl ExcludeReason {
    /// 稳定短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::Lockfile => "lockfile",
            Self::Generated => "generated",
        }
    }
}

/// 提交信息生成被禁用的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisabledReason {
    /// 按提交路径算出的 diff 为空（含纯改信息的 amend / 空提交）。
    EmptyDiff,
}

impl fmt::Display for DisabledReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyDiff => f.write_str("这次提交没有任何变更（diff 为空）"),
        }
    }
}

impl fmt::Display for ExcludeReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// AI 冲突合并核心错误分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiError {
    /// provider 未配置 / 缺少 API key / 必需配置项为空；功能不可用。
    NotConfigured(String),
    /// 该仓库尚未同意向该 provider 发送冲突上下文。
    ConsentRequired {
        /// 调用方传入的仓库标识（通常是仓库路径）。
        repo_key: String,
        /// provider 标识（见 `ProviderConfig::provider_id`）。
        provider: String,
    },
    /// 文件 / 上下文超过字节上限（默认单文件 200KB、单次请求 200KB）。
    ContextTooLarge {
        /// 仓库相对路径。
        path: String,
        /// 实际大小或最小请求字节数。
        size: usize,
        /// 配置的上限。
        limit: usize,
    },
    /// 文件被上下文安全规则排除（二进制 / lockfile），不发送。
    Excluded {
        /// 仓库相对路径。
        path: String,
        /// 排除原因。
        reason: ExcludeReason,
    },
    /// provider 返回非成功 HTTP 状态（含 401）。
    Http {
        /// HTTP 状态码。
        status: u16,
        /// 已脱敏并截断的响应体摘要。
        message: String,
    },
    /// HTTP 429 速率限制；`retry_after` 来自 `Retry-After` 头（秒）。
    RateLimited {
        /// 服务端建议的等待秒数。
        retry_after: Option<u64>,
    },
    /// 请求或读取响应超时。
    Timeout(String),
    /// 网络层失败（连接、TLS、DNS 等）。
    Network(String),
    /// provider 响应结构不是合法 JSON 或缺少必要字段（如模型输出非 JSON）。
    InvalidResponse(String),
    /// 模型输出 JSON 解析成功但不符合严格 schema（如未知 hunk_id、越界 confidence）。
    SchemaValidation(String),
    /// OS keychain / 凭据存储失败。
    CredentialStore(String),
    /// 配置或请求构造错误。
    Config(String),
    /// 同意记录文件读写 / 格式错误。
    ConsentStore(String),
    /// 用户仅接受了部分 hunk，拒绝写入半成品。
    IncompleteResolution {
        /// 尚未被接受的 hunk id。
        missing_hunks: Vec<usize>,
    },
    /// 与 `conflict` crate 集成时的落盘 / 全部接受校验错误。
    Conflict(String),
    /// 本地文件读写失败。
    Io {
        /// 目标路径。
        path: PathBuf,
        /// 错误描述。
        message: String,
    },
    /// 功能被禁用（例如算出的 diff 为空）。
    Disabled(DisabledReason),
    /// git 只读子进程失败或无法执行。
    Git(String),
}

impl fmt::Display for AiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured(message) => write!(f, "AI provider 未配置或不可用：{message}"),
            Self::ConsentRequired { repo_key, provider } => write!(
                f,
                "仓库 {repo_key} 尚未同意向 provider {provider} 发送冲突上下文（需先显式同意）"
            ),
            Self::ContextTooLarge { path, size, limit } => write!(
                f,
                "文件 {path} 上下文过大：{size} 字节超过上限 {limit} 字节"
            ),
            Self::Excluded { path, reason } => {
                write!(f, "文件 {path} 已被上下文安全规则排除（{reason}）")
            }
            Self::Http { status, message } => {
                if message.is_empty() {
                    write!(f, "AI provider 返回 HTTP {status}")
                } else {
                    write!(f, "AI provider 返回 HTTP {status}：{message}")
                }
            }
            Self::RateLimited { retry_after } => match retry_after {
                Some(secs) => write!(f, "AI provider 触发速率限制（HTTP 429，建议等待 {secs}s）"),
                None => write!(f, "AI provider 触发速率限制（HTTP 429）"),
            },
            Self::Timeout(message) => write!(f, "AI provider 请求超时：{message}"),
            Self::Network(message) => write!(f, "AI provider 网络请求失败：{message}"),
            Self::InvalidResponse(message) => write!(f, "AI provider 响应无效：{message}"),
            Self::SchemaValidation(message) => write!(f, "AI 响应 schema 校验失败：{message}"),
            Self::CredentialStore(message) => write!(f, "AI 凭据存储失败：{message}"),
            Self::Config(message) => write!(f, "AI 配置错误：{message}"),
            Self::ConsentStore(message) => write!(f, "AI 同意记录错误：{message}"),
            Self::IncompleteResolution { missing_hunks } => {
                write!(f, "仍有 hunk 未被接受：{missing_hunks:?}")
            }
            Self::Conflict(message) => write!(f, "冲突解析错误：{message}"),
            Self::Io { path, message } => {
                write!(f, "读写 {} 失败：{message}", path.display())
            }
            Self::Disabled(reason) => write!(f, "AI 提交信息生成已禁用：{reason}"),
            Self::Git(message) => write!(f, "读取 git 提交上下文失败：{message}"),
        }
    }
}

impl std::error::Error for AiError {}
