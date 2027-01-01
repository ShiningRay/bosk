//! 认证：OAuth 2.0 Device Flow / Fine-grained PAT / `gh` CLI token。
//!
//! ## Device Flow（docs/plan.md §10.14）
//! `POST /login/device/code`（client_id + scope）→ 显示 `user_code` 与
//! `verification_uri` → 轮询 `POST /login/oauth/access_token`
//! （`grant_type=urn:ietf:params:oauth:grant-type:device_code`）。完整处理
//! `authorization_pending`、`slow_down`（interval += 5s）、`expired_token`、
//! `access_denied`、`incorrect_client_credentials`；默认 900s 过期。
//!
//! ## GitHub App User Access Token（8h）
//! 本版只预留 [`AuthMethod::GitHubAppUser`] 枚举与说明：GitHub App 的 user
//! access token 有效期 8 小时，可用 Device Flow 获取并由 refresh token 续期；
//! 该流程不阻塞 P1 的 OAuth App Device Flow，接口留给后续接入。

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};

use crate::client::{GitHubClient, build_http_client, json_parse_error, unix_now};
use crate::error::{DeviceFlowError, GitHubError};
use crate::host::GitHubHost;
use crate::models::AuthenticatedUser;
use crate::secret::{SecretToken, redact_text, truncate_chars};
use crate::store::TokenStore;

/// 配置 OAuth App client_id 的环境变量（settings 未填时的回退）。
pub const DEFAULT_CLIENT_ID_ENV: &str = "BOSK_GITHUB_CLIENT_ID";
/// Device Flow 默认 scope（私有仓库读 PR + 读取用户 login）。
pub const DEFAULT_DEVICE_FLOW_SCOPES: &str = "repo read:user";
/// GitHub Device Flow 设备码默认有效期（秒）。
pub const DEVICE_FLOW_DEFAULT_EXPIRES_IN: u64 = 900;
/// GitHub Device Flow 默认轮询间隔（秒）。
pub const DEVICE_FLOW_DEFAULT_INTERVAL: u64 = 5;
/// `slow_down` 时 interval 增加量（秒，GitHub 规范）。
pub const SLOW_DOWN_INCREMENT_SECS: u64 = 5;
/// 默认 `gh` 可执行文件名。
pub const GH_CLI_DEFAULT_PROGRAM: &str = "gh";

const DEVICE_CODE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// 认证方式（settings 只存它的字符串元数据，不存 token）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    DeviceFlow,
    Pat,
    GhCli,
    /// 预留：GitHub App User Access Token（8h 短命；后续接入刷新）。
    GitHubAppUser,
}

impl AuthMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeviceFlow => "device_flow",
            Self::Pat => "pat",
            Self::GhCli => "gh_cli",
            Self::GitHubAppUser => "github_app_user",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "device_flow" => Some(Self::DeviceFlow),
            "pat" => Some(Self::Pat),
            "gh_cli" => Some(Self::GhCli),
            "github_app_user" => Some(Self::GitHubAppUser),
            _ => None,
        }
    }

    /// UI 展示用标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::DeviceFlow => "OAuth Device Flow",
            Self::Pat => "Fine-grained PAT",
            Self::GhCli => "gh CLI",
            Self::GitHubAppUser => "GitHub App User Token (8h)",
        }
    }
}

/// 解析 OAuth App client_id：settings 显式值优先，其次环境变量
/// `BOSK_GITHUB_CLIENT_ID`；都没有时返回可读配置错误（无内置真实 OAuth App）。
pub fn resolve_client_id(configured: &str, env_value: Option<&str>) -> Result<String, GitHubError> {
    let configured = configured.trim();
    if !configured.is_empty() {
        return Ok(configured.to_string());
    }
    if let Some(value) = env_value.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok(value.to_string());
    }
    Err(GitHubError::Config(format!(
        "未配置 GitHub OAuth App client_id：请在 Accounts 设置中填写，或设置环境变量 {DEFAULT_CLIENT_ID_ENV}"
    )))
}

/// 读取环境变量版的 [`resolve_client_id`]。
pub fn resolve_client_id_from_env(configured: &str) -> Result<String, GitHubError> {
    let env_value = std::env::var(DEFAULT_CLIENT_ID_ENV).ok();
    resolve_client_id(configured, env_value.as_deref())
}

/// Device Flow 发起响应（`/login/device/code`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceFlowStart {
    pub device_code: SecretToken,
    pub user_code: String,
    pub verification_uri: String,
    /// 完整验证 URL（`verification_uri_complete`，若服务端返回）。
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    pub interval: u64,
}

/// 单次轮询结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceFlowPoll {
    /// `authorization_pending`：继续轮询。
    Pending,
    /// `slow_down`：interval 增加 5s 后继续。
    SlowDown,
    /// 拿到 access token。
    Authorized(DeviceToken),
}

/// Device Flow 成功返回的 token（Debug 自动脱敏）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceToken {
    pub access_token: SecretToken,
    pub token_type: String,
    pub scope: Option<String>,
    pub expires_in: Option<u64>,
}

/// 可注入时钟（测试用虚拟时钟；生产 [`SystemClock`]）。
pub trait DeviceFlowClock {
    fn sleep(&mut self, duration: Duration);
}

/// 真实时钟。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl DeviceFlowClock for SystemClock {
    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[derive(Debug, Deserialize)]
struct DeviceCodeWire {
    device_code: Option<String>,
    user_code: Option<String>,
    verification_uri: Option<String>,
    verification_uri_complete: Option<String>,
    expires_in: Option<u64>,
    interval: Option<u64>,
    error: Option<String>,
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AccessTokenWire {
    access_token: Option<String>,
    token_type: Option<String>,
    scope: Option<String>,
    expires_in: Option<u64>,
    error: Option<String>,
    error_description: Option<String>,
}

/// OAuth Device Flow 客户端。
pub struct DeviceFlow {
    host: GitHubHost,
    client_id: String,
    scopes: String,
    http: Client,
}

impl std::fmt::Debug for DeviceFlow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceFlow")
            .field("host", &self.host)
            .field("client_id", &self.client_id)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl DeviceFlow {
    /// 构造 Device Flow 客户端；`client_id` 为空返回 [`GitHubError::Config`]。
    pub fn new(
        host: GitHubHost,
        client_id: impl Into<String>,
        scopes: impl Into<String>,
    ) -> Result<Self, GitHubError> {
        let client_id = client_id.into();
        if client_id.trim().is_empty() {
            return Err(GitHubError::Config(format!(
                "GitHub OAuth App client_id 不能为空（可用环境变量 {DEFAULT_CLIENT_ID_ENV}）"
            )));
        }
        Ok(Self {
            host,
            client_id: client_id.trim().to_string(),
            scopes: scopes.into(),
            http: build_http_client()?,
        })
    }

    /// `POST /login/device/code`。
    pub fn start(&self) -> Result<DeviceFlowStart, GitHubError> {
        let form = [
            ("client_id", self.client_id.as_str()),
            ("scope", self.scopes.as_str()),
        ];
        let response = self
            .http
            .post(self.host.device_code_url())
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .map_err(|err| GitHubError::Network(format!("Device Flow 发起失败：{err}")))?;
        let status = response.status().as_u16();
        let body = response
            .bytes()
            .map_err(|err| GitHubError::Network(format!("Device Flow 响应读取失败：{err}")))?;
        if status == 429 {
            return Err(GitHubError::RateLimited { reset_at: None });
        }
        if status >= 500 {
            return Err(GitHubError::Http {
                status,
                message: "GitHub Device Flow 服务端错误".to_string(),
            });
        }
        let wire: DeviceCodeWire = serde_json::from_slice(&body)
            .map_err(|err| json_parse_error(&err, None))?;
        if let Some(error) = wire.error.as_deref() {
            return Err(oauth_error(error, wire.error_description.as_deref(), None));
        }
        let Some(device_code) = wire.device_code else {
            return Err(GitHubError::Json(
                "Device Flow 响应缺少 device_code".to_string(),
            ));
        };
        let Some(user_code) = wire.user_code else {
            return Err(GitHubError::Json(
                "Device Flow 响应缺少 user_code".to_string(),
            ));
        };
        let verification_uri = wire
            .verification_uri
            .unwrap_or_else(|| self.host.verification_uri());
        Ok(DeviceFlowStart {
            device_code: SecretToken::new(device_code),
            user_code,
            verification_uri,
            verification_uri_complete: wire.verification_uri_complete,
            expires_in: wire
                .expires_in
                .filter(|value| *value > 0)
                .unwrap_or(DEVICE_FLOW_DEFAULT_EXPIRES_IN),
            interval: wire
                .interval
                .filter(|value| *value > 0)
                .unwrap_or(DEVICE_FLOW_DEFAULT_INTERVAL),
        })
    }

    /// 单次轮询 `POST /login/oauth/access_token`。
    pub fn poll_once(
        &self,
        device_code: &SecretToken,
    ) -> Result<DeviceFlowPoll, GitHubError> {
        let form = [
            ("client_id", self.client_id.as_str()),
            ("device_code", device_code.expose()),
            ("grant_type", DEVICE_CODE_GRANT_TYPE),
        ];
        let response = self
            .http
            .post(self.host.access_token_url())
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .map_err(|err| {
                GitHubError::Network(redact_text(
                    &format!("Device Flow 轮询失败：{err}"),
                    Some(device_code),
                ))
            })?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok());
        let body = response
            .bytes()
            .map_err(|err| {
                GitHubError::Network(redact_text(
                    &format!("Device Flow 轮询响应读取失败：{err}"),
                    Some(device_code),
                ))
            })?;
        if status == 429 {
            return Err(GitHubError::RateLimited {
                reset_at: retry_after.map(|secs| unix_now().saturating_add(secs)),
            });
        }
        if status >= 500 {
            return Err(GitHubError::Http {
                status,
                message: "GitHub OAuth 服务端错误".to_string(),
            });
        }
        let wire: AccessTokenWire = serde_json::from_slice(&body)
            .map_err(|err| json_parse_error(&err, Some(device_code)))?;
        if let Some(error) = wire.error.as_deref() {
            return match error {
                "authorization_pending" => Ok(DeviceFlowPoll::Pending),
                "slow_down" => Ok(DeviceFlowPoll::SlowDown),
                "expired_token" => Err(GitHubError::DeviceFlow(DeviceFlowError::ExpiredToken)),
                "access_denied" => Err(GitHubError::DeviceFlow(DeviceFlowError::AccessDenied)),
                "incorrect_client_credentials" | "incorrect_client_id" | "unauthorized_client" => {
                    Err(GitHubError::DeviceFlow(
                        DeviceFlowError::IncorrectClientCredentials,
                    ))
                }
                other => Err(oauth_error(
                    other,
                    wire.error_description.as_deref(),
                    Some(device_code),
                )),
            };
        }
        let Some(access_token) = wire.access_token else {
            return Err(GitHubError::Json(
                "access_token 响应缺少 access_token 与 error".to_string(),
            ));
        };
        Ok(DeviceFlowPoll::Authorized(DeviceToken {
            access_token: SecretToken::new(access_token),
            token_type: wire.token_type.unwrap_or_else(|| "bearer".to_string()),
            scope: wire.scope,
            expires_in: wire.expires_in,
        }))
    }

    /// 完整等待流程（真实时钟）。
    pub fn wait(&self, start: &DeviceFlowStart) -> Result<DeviceToken, GitHubError> {
        self.wait_with_clock(start, &mut SystemClock)
    }

    /// 完整等待流程（可注入时钟，测试无真实等待）。
    ///
    /// 首次轮询前等待 `interval`；`authorization_pending` 继续等待；
    /// `slow_down` 把 interval 增加 5s；超过 `expires_in`（默认 900s）返回
    /// [`DeviceFlowError::Timeout`]。
    pub fn wait_with_clock(
        &self,
        start: &DeviceFlowStart,
        clock: &mut dyn DeviceFlowClock,
    ) -> Result<DeviceToken, GitHubError> {
        let expires_in = if start.expires_in == 0 {
            DEVICE_FLOW_DEFAULT_EXPIRES_IN
        } else {
            start.expires_in
        };
        let mut interval = start.interval.max(1);
        let mut elapsed = 0u64;
        loop {
            if elapsed >= expires_in {
                return Err(GitHubError::DeviceFlow(DeviceFlowError::Timeout {
                    waited_secs: elapsed,
                }));
            }
            if elapsed.saturating_add(interval) > expires_in {
                let remaining = expires_in - elapsed;
                clock.sleep(Duration::from_secs(remaining));
                return Err(GitHubError::DeviceFlow(DeviceFlowError::Timeout {
                    waited_secs: expires_in,
                }));
            }
            clock.sleep(Duration::from_secs(interval));
            elapsed += interval;
            match self.poll_once(&start.device_code)? {
                DeviceFlowPoll::Pending => {}
                DeviceFlowPoll::SlowDown => {
                    interval = interval.saturating_add(SLOW_DOWN_INCREMENT_SECS);
                }
                DeviceFlowPoll::Authorized(token) => return Ok(token),
            }
        }
    }
}

fn oauth_error(
    code: &str,
    description: Option<&str>,
    secret: Option<&SecretToken>,
) -> GitHubError {
    let message = description
        .map(|text| truncate_chars(&redact_text(text, secret), 300))
        .unwrap_or_default();
    GitHubError::DeviceFlow(match code {
        "access_denied" => DeviceFlowError::AccessDenied,
        "expired_token" => DeviceFlowError::ExpiredToken,
        "incorrect_client_credentials" | "incorrect_client_id" | "unauthorized_client"
        | "device_flow_disabled" => DeviceFlowError::IncorrectClientCredentials,
        other => DeviceFlowError::Other {
            code: other.to_string(),
            message,
        },
    })
}

/// 校验 token（`GET /user`）；401 → [`GitHubError::AuthExpired`]。
pub fn validate_token(
    host: &GitHubHost,
    token: SecretToken,
) -> Result<AuthenticatedUser, GitHubError> {
    let client = GitHubClient::with_token(host.clone(), token)?;
    client.get_authenticated_user()
}

/// Fine-grained PAT 连接：先 `GET /user` 校验，成功后才写 keychain。
pub fn connect_with_pat(
    store: &dyn TokenStore,
    host: &GitHubHost,
    token: SecretToken,
) -> Result<AuthenticatedUser, GitHubError> {
    let user = validate_token(host, token.clone())?;
    crate::store::save_host_token(store, host, &token)?;
    Ok(user)
}

/// Device Flow token 连接：校验 `GET /user` → 写 keychain。
pub fn connect_with_device_token(
    store: &dyn TokenStore,
    host: &GitHubHost,
    token: DeviceToken,
) -> Result<AuthenticatedUser, GitHubError> {
    let user = validate_token(host, token.access_token.clone())?;
    crate::store::save_host_token(store, host, &token.access_token)?;
    Ok(user)
}

/// `gh` CLI 封装（只调用 `gh auth token`；不打印 token）。
#[derive(Debug, Clone)]
pub struct GhCli {
    program: PathBuf,
}

impl Default for GhCli {
    fn default() -> Self {
        Self::new()
    }
}

impl GhCli {
    pub fn new() -> Self {
        Self {
            program: PathBuf::from(GH_CLI_DEFAULT_PROGRAM),
        }
    }

    /// 注入 fake / 自定义 `gh` 可执行路径（测试或自定义安装位置）。
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
        }
    }

    pub fn program(&self) -> &std::path::Path {
        &self.program
    }

    /// 运行 `gh auth token`，返回去空白后的 token。
    ///
    /// 失败时不回显 stdout / stderr 原文（避免任何 token 泄漏），只给退出码。
    pub fn auth_token(&self) -> Result<SecretToken, GitHubError> {
        let output = Command::new(&self.program)
            .args(["auth", "token"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|err| {
                GitHubError::GhCli(format!(
                    "无法运行 `{} auth token`：{err}",
                    self.program.display()
                ))
            })?;
        if !output.status.success() {
            return Err(GitHubError::GhCli(format!(
                "`{} auth token` 失败（退出码 {:?}）；请先运行 `gh auth login`",
                self.program.display(),
                output.status.code()
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let token = stdout.trim();
        if token.is_empty() {
            return Err(GitHubError::GhCli(
                "`gh auth token` 输出为空；请先运行 `gh auth login`".to_string(),
            ));
        }
        if token.chars().any(char::is_whitespace) {
            return Err(GitHubError::GhCli("`gh auth token` 输出格式无效".to_string()));
        }
        Ok(SecretToken::new(token))
    }
}

/// 从 `gh CLI` 连接：取 token → `GET /user` 校验 → 写 keychain。
pub fn connect_with_gh_cli(
    store: &dyn TokenStore,
    host: &GitHubHost,
    gh: &GhCli,
) -> Result<AuthenticatedUser, GitHubError> {
    let token = gh.auth_token()?;
    let user = validate_token(host, token.clone())?;
    crate::store::save_host_token(store, host, &token)?;
    Ok(user)
}
