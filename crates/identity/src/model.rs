//! 身份档案模型（docs/plan.md §10.16）。
//!
//! 安全红线：模型没有私钥内容 / passphrase 字段；`ssh_key` 只保存私钥**路径**，
//! 签名配置只保存 key 标识或公钥/凭证引用。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// 身份档案：一组 git 提交身份与连接身份。
///
/// `id` 是稳定标识（同时用作 `identities/<id>.gitconfig` 文件名与绑定值），
/// `name` 是 UI 显示名。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityProfile {
    /// 稳定标识（建议只使用 ASCII 字母、数字、`.`、`_`、`-`）。
    pub id: String,
    /// 显示名。
    #[serde(default)]
    pub name: String,
    /// git `user.name`。
    #[serde(default)]
    pub user_name: String,
    /// git `user.email`。
    #[serde(default)]
    pub user_email: String,
    /// 提交签名配置占位（接 issue #69）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing: Option<SigningConfig>,
    /// 私钥路径；`None` 表示跟随系统 `~/.ssh/config` 与 ssh-agent。
    /// **绝不保存私钥内容或 passphrase**。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_key: Option<PathBuf>,
    /// host 账号（host/login，接 issue #65）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_account: Option<HostAccount>,
    /// HTTPS 凭据账号占位（只保存账号标签/引用，不保存 token/password）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_account: Option<String>,
}

impl IdentityProfile {
    /// 创建只有 id / 显示名的空档案。
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            user_name: String::new(),
            user_email: String::new(),
            signing: None,
            ssh_key: None,
            host_account: None,
            credential_account: None,
        }
    }

    /// 设置 git `user.name` / `user.email`。
    pub fn with_user(
        mut self,
        user_name: impl Into<String>,
        user_email: impl Into<String>,
    ) -> Self {
        self.user_name = user_name.into();
        self.user_email = user_email.into();
        self
    }

    /// 设置私钥路径（只存路径）。
    pub fn with_ssh_key(mut self, path: impl Into<PathBuf>) -> Self {
        self.ssh_key = Some(path.into());
        self
    }

    /// 设置提交签名配置占位。
    pub fn with_signing(mut self, signing: SigningConfig) -> Self {
        self.signing = Some(signing);
        self
    }

    /// 设置 host 账号。
    pub fn with_host_account(mut self, host: impl Into<String>, login: impl Into<String>) -> Self {
        self.host_account = Some(HostAccount::new(host, login));
        self
    }

    /// 设置 HTTPS 凭据账号标签（不保存密钥）。
    pub fn with_credential_account(mut self, account: impl Into<String>) -> Self {
        self.credential_account = Some(account.into());
        self
    }
}

/// 提交签名配置占位（GPG / SSH signing，具体执行由 issue #69 接入）。
///
/// 只保存签名格式与 key 标识/公钥引用，**不保存私钥内容或 passphrase**。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SigningConfig {
    /// 签名格式。
    pub format: SigningFormat,
    /// GPG key id / fingerprint 或 SSH 签名公钥路径/引用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl SigningConfig {
    /// 创建签名配置。
    pub fn new(format: SigningFormat, key: Option<String>) -> Self {
        Self { format, key }
    }
}

/// 提交签名格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SigningFormat {
    /// GPG 签名。
    Gpg,
    /// SSH 签名。
    Ssh,
}

impl SigningFormat {
    /// 小写字符串形式（与 JSON 序列化一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gpg => "gpg",
            Self::Ssh => "ssh",
        }
    }

    /// 解析小写字符串形式。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "gpg" => Some(Self::Gpg),
            "ssh" => Some(Self::Ssh),
            _ => None,
        }
    }
}

/// host 账号（GitHub / GitLab host + login，接 issue #65）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAccount {
    /// 主机名，如 `github.com`。
    pub host: String,
    /// 登录名。
    pub login: String,
}

impl HostAccount {
    /// 创建 host 账号。
    pub fn new(host: impl Into<String>, login: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            login: login.into(),
        }
    }
}

/// 稳定 profile id 校验：用于同步文件名与绑定值，限制为安全 slug。
pub fn is_valid_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && id != ".."
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}
