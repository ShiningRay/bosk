//! 秘密值包装：token 永不进入 `Debug` / `Display`，也不进入错误消息。

use std::fmt;

/// 包装 token 等秘密字符串；`Debug` / `Display` 恒为 `<redacted>`。
///
/// 只有显式调用 [`SecretToken::expose`] 才能取到明文（用于 `Authorization`
/// 请求头或写入 OS keychain）。任何错误/日志路径都不得调用 `expose`。
#[derive(Clone, PartialEq, Eq)]
pub struct SecretToken(String);

impl SecretToken {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// 取明文（仅限构造请求头 / 写入 keychain；**绝不**用于日志或错误）。
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl From<String> for SecretToken {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretToken {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken(<redacted>)")
    }
}

impl fmt::Display for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// 把文本中出现的秘密值替换为 `<redacted>`（错误消息 / 服务端回显兜底）。
pub fn redact_text(text: &str, secret: Option<&SecretToken>) -> String {
    match secret {
        Some(secret) if !secret.expose().is_empty() => {
            text.replace(secret.expose(), "<redacted>")
        }
        _ => text.to_string(),
    }
}

/// 按字符截断，避免把超长响应体塞进错误消息。
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}
