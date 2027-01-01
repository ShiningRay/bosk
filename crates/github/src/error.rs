//! 错误分类（docs/plan.md §10.14）：认证过期 / 速率限制 / 网络 / HTTP /
//! GraphQL / JSON / Device Flow / 配置 / keychain。
//!
//! 所有字符串字段在构造前已经过 token 脱敏（见 [`crate::secret::redact_text`]）；
//! `Debug` / `Display` 输出不包含 token 明文。

use std::fmt;

/// OAuth 2.0 Device Flow 终态错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceFlowError {
    /// 用户在浏览器中拒绝了授权（`access_denied`）。
    AccessDenied,
    /// `device_code` 过期（`expired_token`）。
    ExpiredToken,
    /// OAuth App 的 client_id 无效 / 未启用 Device Flow
    /// （`incorrect_client_credentials` / `unauthorized_client` /
    /// `device_flow_disabled`）。
    IncorrectClientCredentials,
    /// 本地等待超过 `expires_in`（默认 900 秒）仍未完成授权。
    Timeout { waited_secs: u64 },
    /// 其他 OAuth 错误码。
    Other { code: String, message: String },
}

impl fmt::Display for DeviceFlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AccessDenied => write!(f, "用户拒绝了 GitHub 授权（access_denied）"),
            Self::ExpiredToken => write!(f, "设备码已过期（expired_token），请重新开始登录"),
            Self::IncorrectClientCredentials => {
                write!(f, "OAuth App client_id 无效或未启用 Device Flow")
            }
            Self::Timeout { waited_secs } => {
                write!(f, "等待 GitHub 授权超时（已等待 {waited_secs}s）")
            }
            Self::Other { code, message } => {
                if message.is_empty() {
                    write!(f, "Device Flow 错误：{code}")
                } else {
                    write!(f, "Device Flow 错误：{code}（{message}）")
                }
            }
        }
    }
}

impl std::error::Error for DeviceFlowError {}

/// GitHub 认证 / API 客户端错误分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHubError {
    /// token 无效 / 已过期（HTTP 401）。
    AuthExpired,
    /// 主/次速率限制或 429；`reset_at` 为 Unix 时间戳（秒）。
    RateLimited { reset_at: Option<u64> },
    /// 网络层失败（连接、TLS、超时等）。
    Network(String),
    /// 非特殊状态的 HTTP 错误。
    Http { status: u16, message: String },
    /// GraphQL 响应带 `errors`。
    GraphQl { message: String },
    /// 响应体 JSON 解析失败或格式不符。
    Json(String),
    /// OAuth 2.0 Device Flow 终态错误。
    DeviceFlow(DeviceFlowError),
    /// 配置缺失 / 无效（client_id、host 等）。
    Config(String),
    /// OS keychain / 凭据存储失败。
    Store(String),
    /// `gh` CLI 取 token 失败。
    GhCli(String),
}

impl fmt::Display for GitHubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AuthExpired => write!(f, "GitHub 认证失效或 token 无效（HTTP 401）"),
            Self::RateLimited { reset_at } => match reset_at {
                Some(ts) => write!(f, "GitHub API 速率限制已触发（reset_at={ts}）"),
                None => write!(f, "GitHub API 速率限制已触发"),
            },
            Self::Network(message) => write!(f, "GitHub 网络请求失败：{message}"),
            Self::Http { status, message } => {
                if message.is_empty() {
                    write!(f, "GitHub API 返回 HTTP {status}")
                } else {
                    write!(f, "GitHub API 返回 HTTP {status}：{message}")
                }
            }
            Self::GraphQl { message } => write!(f, "GitHub GraphQL 错误：{message}"),
            Self::Json(message) => write!(f, "GitHub 响应 JSON 解析失败：{message}"),
            Self::DeviceFlow(err) => write!(f, "GitHub Device Flow 失败：{err}"),
            Self::Config(message) => write!(f, "GitHub 配置错误：{message}"),
            Self::Store(message) => write!(f, "GitHub 凭据存储失败：{message}"),
            Self::GhCli(message) => write!(f, "gh CLI 取 token 失败：{message}"),
        }
    }
}

impl std::error::Error for GitHubError {}
