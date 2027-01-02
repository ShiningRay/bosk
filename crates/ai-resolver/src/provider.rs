//! 可插拔 AI provider（BYOK）。
//!
//! 内置实现：
//! - [`OpenAiCompatibleProvider`]：OpenAI / DeepSeek / Ollama 本地及其它
//!   OpenAI-compatible `POST {base_url}/chat/completions` 接口；
//! - [`AnthropicProvider`]：Anthropic Messages API `POST {base_url}/messages`
//!   （`x-api-key` + `anthropic-version`）。
//!
//! 安全：
//! - [`ProviderConfig`] 只含 `kind / base_url / model / api_key_ref`，**不含明文
//!   token**；API key 只从 OS keychain（[`CredentialStore`]）读取；
//! - 未配置 provider 或 keychain 缺少 key 时返回 [`AiError::NotConfigured`]；
//! - 请求固定 `temperature: 0`；token 只出现在请求头，不进入 URL / 错误消息 /
//!   `Debug` / `Display`；
//! - 模型返回内容必须通过 [`crate::schema::parse_and_validate`] 严格校验。

use std::sync::Arc;
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::{AUTHORIZATION, RETRY_AFTER};
use serde::Deserialize;
use serde_json::json;

use crate::credential::{AI_KEYCHAIN_SERVICE, CredentialStore, SecretString};
use crate::error::AiError;
use crate::schema::{ResolutionResponse, parse_and_validate};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_MAX_TOKENS: u32 = 2048;
const USER_AGENT_VALUE: &str = concat!("bosk-ai-resolver/", env!("CARGO_PKG_VERSION"));

/// 内置 provider 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    /// OpenAI（`https://api.openai.com/v1`）。
    OpenAi,
    /// DeepSeek（`https://api.deepseek.com/v1`）。
    DeepSeek,
    /// Ollama 本地（`http://localhost:11434/v1`，默认无需 API key）。
    Ollama,
    /// Anthropic Messages API（`https://api.anthropic.com/v1`）。
    Anthropic,
    /// 其它 OpenAI-compatible 服务（必须显式提供 `base_url`）。
    OpenAiCompatible,
}

impl ProviderKind {
    /// 展示用短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::DeepSeek => "DeepSeek",
            Self::Ollama => "Ollama (本地)",
            Self::Anthropic => "Anthropic",
            Self::OpenAiCompatible => "OpenAI-compatible",
        }
    }

    /// 稳定标识前缀（用于同意记录）。
    pub fn key(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::DeepSeek => "deepseek",
            Self::Ollama => "ollama",
            Self::Anthropic => "anthropic",
            Self::OpenAiCompatible => "openai-compatible",
        }
    }

    /// 默认 base URL（`OpenAiCompatible` 为空，必须由调用方配置）。
    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com/v1",
            Self::DeepSeek => "https://api.deepseek.com/v1",
            Self::Ollama => "http://localhost:11434/v1",
            Self::Anthropic => "https://api.anthropic.com/v1",
            Self::OpenAiCompatible => "",
        }
    }

    /// 是否必须持有 API key（Ollama 本地可无 key）。
    pub fn requires_api_key(self) -> bool {
        !matches!(self, Self::Ollama)
    }

    /// 是否使用 Anthropic Messages API。
    pub fn uses_anthropic_messages(self) -> bool {
        matches!(self, Self::Anthropic)
    }
}

/// Provider 配置（**不含明文 token**；`api_key_ref` 只是 keychain 引用名）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    /// provider 类型。
    pub kind: ProviderKind,
    /// API base URL（可配；OpenAI-compatible/Ollama 本地可指向自有地址）。
    pub base_url: String,
    /// 模型名。
    pub model: String,
    /// OS keychain 中的账号引用名（service 固定为 [`AI_KEYCHAIN_SERVICE`]）。
    pub api_key_ref: Option<String>,
}

impl ProviderConfig {
    /// 使用该类型的默认 base URL 构造配置（`api_key_ref = None`）。
    pub fn new(kind: ProviderKind, model: impl Into<String>) -> Self {
        Self {
            kind,
            base_url: kind.default_base_url().to_string(),
            model: model.into(),
            api_key_ref: None,
        }
    }

    /// 设置 base URL。
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// 设置 keychain 引用名（只保存引用，不保存明文）。
    pub fn with_api_key_ref(mut self, api_key_ref: impl Into<String>) -> Self {
        self.api_key_ref = Some(api_key_ref.into());
        self
    }

    /// 展示用 provider 名（用于「将发送约 N 行到 <provider>」）。
    pub fn provider_label(&self) -> String {
        self.kind.label().to_string()
    }

    /// 同意记录用的稳定 provider 标识；非默认 base URL 会带在 `@` 后，
    /// 避免用户切换自定义端点后沿用旧同意。
    pub fn provider_id(&self) -> String {
        let default = self.kind.default_base_url();
        if !default.is_empty() && self.base_url == default {
            self.kind.key().to_string()
        } else {
            format!(
                "{}@{}",
                self.kind.key(),
                self.base_url.trim_end_matches('/')
            )
        }
    }

    /// 计算实际请求端点（避免重复拼接 `/chat/completions` / `/messages`）。
    pub fn endpoint_url(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        if self.kind.uses_anthropic_messages() {
            if base.ends_with("/messages") {
                base.to_string()
            } else {
                format!("{base}/messages")
            }
        } else if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        }
    }

    /// 校验 base_url 与 model 非空。
    pub fn validate(&self) -> Result<(), AiError> {
        if self.base_url.trim().is_empty() {
            return Err(AiError::Config(format!(
                "{} 的 base_url 不能为空",
                self.kind.label()
            )));
        }
        if self.model.trim().is_empty() {
            return Err(AiError::Config(format!(
                "{} 的 model 不能为空",
                self.kind.label()
            )));
        }
        Ok(())
    }

    /// 从 OS keychain 读取 API key（Ollama 本地允许无 key 返回 `Ok(None)`）。
    pub fn load_api_key(
        &self,
        store: &dyn CredentialStore,
    ) -> Result<Option<SecretString>, AiError> {
        let reference = self
            .api_key_ref
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let Some(reference) = reference else {
            if self.kind.requires_api_key() {
                return Err(AiError::NotConfigured(format!(
                    "{} 未配置 api_key_ref（API key 只从 OS keychain 读取）",
                    self.kind.label()
                )));
            }
            return Ok(None);
        };
        let secret = store
            .load(AI_KEYCHAIN_SERVICE, reference)
            .map_err(|err| AiError::CredentialStore(err.to_string()))?;
        match secret {
            Some(value) if !value.trim().is_empty() => Ok(Some(SecretString::new(value))),
            _ => {
                if self.kind.requires_api_key() {
                    Err(AiError::NotConfigured(format!(
                        "OS keychain 中缺少 {} 的 API key（ref={reference}）",
                        self.kind.label()
                    )))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// 校验配置完整可用（base_url/model 非空且 keychain 中有必需 key）。
    pub fn check_ready(&self, store: &dyn CredentialStore) -> Result<(), AiError> {
        self.validate()?;
        self.load_api_key(store)?;
        Ok(())
    }
}

/// 发往 provider 的解决请求（temperature 固定 0）。
#[derive(Debug, Clone, PartialEq)]
pub struct ResolutionRequest {
    /// 系统提示词。
    pub system_prompt: String,
    /// 用户提示词（三方上下文）。
    pub user_prompt: String,
    /// 请求中的合法 hunk id 列表。
    pub hunk_ids: Vec<usize>,
    /// 采样温度（固定 0.0）。
    pub temperature: f32,
}

/// 发往 provider 的通用文本补全请求（提交信息生成等；temperature 固定 0）。
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionRequest {
    /// 系统提示词。
    pub system_prompt: String,
    /// 用户提示词。
    pub user_prompt: String,
    /// 采样温度（固定 0.0）。
    pub temperature: f32,
}

impl CompletionRequest {
    /// 构造 temperature 固定 0 的补全请求。
    pub fn new(system_prompt: impl Into<String>, user_prompt: impl Into<String>) -> Self {
        Self {
            system_prompt: system_prompt.into(),
            user_prompt: user_prompt.into(),
            temperature: 0.0,
        }
    }
}

/// provider 返回的原始文本补全结果（尚未做业务 schema 校验）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionResponse {
    /// 模型输出文本。
    pub content: String,
    /// provider 响应中报告的模型名（如有）。
    pub model: Option<String>,
}

/// 可插拔 provider 接口（BYOK）。
pub trait AiProvider: Send + Sync {
    /// 展示用 provider 名（用于同意与「将发送约 N 行到 <provider>」）。
    fn provider_label(&self) -> String;
    /// 发送请求并解析 / 校验结构化响应。
    fn resolve(&self, request: &ResolutionRequest) -> Result<ResolutionResponse, AiError>;
    /// 发送通用文本补全请求（提交信息生成等）。默认返回不支持，避免破坏旧插件。
    fn complete(&self, request: &CompletionRequest) -> Result<CompletionResponse, AiError> {
        let _ = request;
        Err(AiError::InvalidResponse(format!(
            "provider {} 不支持通用文本补全",
            self.provider_label()
        )))
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// 脱敏错误 / 响应文本：先直接替换 API key 明文，再套用通用脱敏规则。
fn sanitize_text(text: &str, key: Option<&SecretString>) -> String {
    let mut out = text.to_string();
    if let Some(secret) = key
        && !secret.is_empty()
    {
        out = out.replace(secret.expose(), "<redacted>");
    }
    let out = crash_reporting::redact(&out);
    truncate_chars(&out, 400)
}

fn describe_reqwest_error(err: &reqwest::Error, key: Option<&SecretString>) -> String {
    let mut message = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    sanitize_text(&message, key)
}

fn map_reqwest_error(err: reqwest::Error, key: Option<&SecretString>) -> AiError {
    let is_timeout = err.is_timeout();
    let message = describe_reqwest_error(&err, key);
    if is_timeout {
        AiError::Timeout(message)
    } else {
        AiError::Network(message)
    }
}

fn build_http_client(
    connect_timeout: Duration,
    request_timeout: Duration,
    key: Option<&SecretString>,
) -> Result<Client, AiError> {
    Client::builder()
        .user_agent(USER_AGENT_VALUE)
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .build()
        .map_err(|err| AiError::Network(sanitize_text(&err.to_string(), key)))
}

fn check_http_status(
    status: u16,
    retry_after: Option<u64>,
    body: &str,
    key: Option<&SecretString>,
) -> Result<(), AiError> {
    if status == 429 {
        return Err(AiError::RateLimited { retry_after });
    }
    if !(200..300).contains(&status) {
        return Err(AiError::Http {
            status,
            message: sanitize_text(body.trim(), key),
        });
    }
    Ok(())
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// OpenAI-compatible chat completions provider（OpenAI / DeepSeek / Ollama 本地）。
pub struct OpenAiCompatibleProvider {
    config: ProviderConfig,
    credentials: Arc<dyn CredentialStore>,
    connect_timeout: Duration,
    request_timeout: Duration,
}

impl OpenAiCompatibleProvider {
    /// 构造 provider（默认 15s 连接超时 / 60s 请求超时）。
    pub fn new(config: ProviderConfig, credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            config,
            credentials,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }

    /// 自定义连接 / 请求超时（测试超时映射用）。
    pub fn with_timeouts(mut self, connect_timeout: Duration, request_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.request_timeout = request_timeout;
        self
    }

    /// 当前配置。
    pub fn config(&self) -> &ProviderConfig {
        &self.config
    }
}

#[derive(Debug, Deserialize)]
struct OpenAiEnvelope {
    choices: Vec<OpenAiChoice>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    message: OpenAiMessage,
}

#[derive(Debug, Deserialize)]
struct OpenAiMessage {
    #[serde(default)]
    content: Option<String>,
}

impl AiProvider for OpenAiCompatibleProvider {
    fn provider_label(&self) -> String {
        self.config.provider_label()
    }

    fn resolve(&self, request: &ResolutionRequest) -> Result<ResolutionResponse, AiError> {
        let completion = self.complete(&CompletionRequest::new(
            request.system_prompt.clone(),
            request.user_prompt.clone(),
        ))?;
        let mut parsed = parse_and_validate(&completion.content, request)?;
        parsed.model = completion.model;
        Ok(parsed)
    }

    fn complete(&self, request: &CompletionRequest) -> Result<CompletionResponse, AiError> {
        self.config.validate()?;
        let key = self.config.load_api_key(self.credentials.as_ref())?;
        let client = build_http_client(self.connect_timeout, self.request_timeout, key.as_ref())?;
        let url = self.config.endpoint_url();
        let body = json!({
            "model": self.config.model,
            "temperature": 0,
            "stream": false,
            "messages": [
                { "role": "system", "content": request.system_prompt },
                { "role": "user", "content": request.user_prompt },
            ],
        });
        let mut builder = client.post(&url).json(&body);
        if let Some(secret) = &key {
            builder = builder.header(AUTHORIZATION, format!("Bearer {}", secret.expose()));
        }
        let response = builder
            .send()
            .map_err(|err| map_reqwest_error(err, key.as_ref()))?;
        let status = response.status().as_u16();
        let retry_after = parse_retry_after(response.headers());
        let text = response
            .text()
            .map_err(|err| map_reqwest_error(err, key.as_ref()))?;
        check_http_status(status, retry_after, &text, key.as_ref())?;

        let envelope: OpenAiEnvelope = serde_json::from_str(&text).map_err(|err| {
            AiError::InvalidResponse(format!(
                "OpenAI 兼容响应不是合法 JSON：{}",
                sanitize_text(&err.to_string(), key.as_ref())
            ))
        })?;
        let model = envelope.model;
        let content = envelope
            .choices
            .into_iter()
            .next()
            .and_then(|choice| choice.message.content)
            .ok_or_else(|| {
                AiError::InvalidResponse(
                    "OpenAI 兼容响应缺少 choices[0].message.content".to_string(),
                )
            })?;
        Ok(CompletionResponse { content, model })
    }
}

/// Anthropic Messages API provider。
pub struct AnthropicProvider {
    config: ProviderConfig,
    credentials: Arc<dyn CredentialStore>,
    connect_timeout: Duration,
    request_timeout: Duration,
}

impl AnthropicProvider {
    /// 构造 provider（默认 15s 连接超时 / 60s 请求超时）。
    pub fn new(config: ProviderConfig, credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            config,
            credentials,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }

    /// 自定义连接 / 请求超时。
    pub fn with_timeouts(mut self, connect_timeout: Duration, request_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.request_timeout = request_timeout;
        self
    }

    /// 当前配置。
    pub fn config(&self) -> &ProviderConfig {
        &self.config
    }
}

#[derive(Debug, Deserialize)]
struct AnthropicEnvelope {
    content: Vec<AnthropicBlock>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicBlock {
    #[serde(rename = "type", default)]
    block_type: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

impl AiProvider for AnthropicProvider {
    fn provider_label(&self) -> String {
        self.config.provider_label()
    }

    fn resolve(&self, request: &ResolutionRequest) -> Result<ResolutionResponse, AiError> {
        let completion = self.complete(&CompletionRequest::new(
            request.system_prompt.clone(),
            request.user_prompt.clone(),
        ))?;
        let mut parsed = parse_and_validate(&completion.content, request)?;
        parsed.model = completion.model;
        Ok(parsed)
    }

    fn complete(&self, request: &CompletionRequest) -> Result<CompletionResponse, AiError> {
        if !self.config.kind.uses_anthropic_messages() {
            return Err(AiError::Config(format!(
                "AnthropicProvider 只支持 Anthropic provider 类型，当前为 {}",
                self.config.kind.label()
            )));
        }
        self.config.validate()?;
        let key = self.config.load_api_key(self.credentials.as_ref())?;
        let client = build_http_client(self.connect_timeout, self.request_timeout, key.as_ref())?;
        let url = self.config.endpoint_url();
        let body = json!({
            "model": self.config.model,
            "max_tokens": ANTHROPIC_MAX_TOKENS,
            "temperature": 0,
            "system": request.system_prompt,
            "messages": [
                { "role": "user", "content": request.user_prompt },
            ],
        });
        let mut builder = client
            .post(&url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body);
        if let Some(secret) = &key {
            builder = builder.header("x-api-key", secret.expose());
        }
        let response = builder
            .send()
            .map_err(|err| map_reqwest_error(err, key.as_ref()))?;
        let status = response.status().as_u16();
        let retry_after = parse_retry_after(response.headers());
        let text = response
            .text()
            .map_err(|err| map_reqwest_error(err, key.as_ref()))?;
        check_http_status(status, retry_after, &text, key.as_ref())?;

        let envelope: AnthropicEnvelope = serde_json::from_str(&text).map_err(|err| {
            AiError::InvalidResponse(format!(
                "Anthropic 响应不是合法 JSON：{}",
                sanitize_text(&err.to_string(), key.as_ref())
            ))
        })?;
        let model = envelope.model;
        let content = envelope
            .content
            .into_iter()
            .find(|block| {
                block.block_type.as_deref().unwrap_or("text") == "text" && block.text.is_some()
            })
            .and_then(|block| block.text)
            .ok_or_else(|| {
                AiError::InvalidResponse("Anthropic 响应缺少 text 内容块".to_string())
            })?;
        Ok(CompletionResponse { content, model })
    }
}

/// 按配置创建内置 provider。
pub fn create_provider(
    config: &ProviderConfig,
    credentials: Arc<dyn CredentialStore>,
) -> Arc<dyn AiProvider> {
    if config.kind.uses_anthropic_messages() {
        Arc::new(AnthropicProvider::new(config.clone(), credentials))
    } else {
        Arc::new(OpenAiCompatibleProvider::new(config.clone(), credentials))
    }
}
