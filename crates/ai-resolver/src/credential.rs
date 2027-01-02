//! OS keychain 凭据抽象与秘密值包装。
//!
//! 与 `crates/git-engine/src/remote.rs` 的 `CredentialStore` 形状保持一致：
//! `save` / `load` / `delete`，`load` 无条目返回 `Ok(None)`，`delete` 幂等。
//! 生产实现使用 `keyring = "=4.2.0"`（Windows Credential Manager / macOS
//! Keychain / Linux secret service）。
//!
//! **红线**：API key 只从 OS keychain 读取；`ProviderConfig` 只保存引用名
//! （`api_key_ref`），不含明文 token；秘密值包装的 `Debug` / `Display` 恒为
//! `<redacted>`。

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

use crate::error::AiError;

/// keychain service 名（与 GitHub 账号的 `bosk.github` 分开）。
pub const AI_KEYCHAIN_SERVICE: &str = "bosk.ai-resolver";

/// 凭据存储后端错误（不含也不应含凭据明文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialStoreError {
    /// 后端错误描述。
    pub backend: String,
}

impl fmt::Display for CredentialStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "credential store backend: {}", self.backend)
    }
}

impl std::error::Error for CredentialStoreError {}

/// OS keychain 存储抽象（存 AI provider API key；不落日志）。
pub trait CredentialStore: Send + Sync {
    /// 写入秘密值。
    fn save(&self, service: &str, account: &str, secret: &str) -> Result<(), CredentialStoreError>;
    /// 读取秘密值；无条目返回 `Ok(None)`。
    fn load(&self, service: &str, account: &str) -> Result<Option<String>, CredentialStoreError>;
    /// 删除条目；条目不存在也视为成功（幂等删除）。
    fn delete(&self, service: &str, account: &str) -> Result<(), CredentialStoreError>;
}

/// 进程内内存实现（测试与"本次会话缓存"兜底）。
#[derive(Default)]
pub struct MemoryCredentialStore(Mutex<HashMap<(String, String), String>>);

impl MemoryCredentialStore {
    /// 空存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 预置一个条目的存储。
    pub fn with_secret(service: &str, account: &str, secret: &str) -> Self {
        let store = Self::new();
        store
            .save(service, account, secret)
            .expect("memory credential store save cannot fail");
        store
    }
}

impl CredentialStore for MemoryCredentialStore {
    fn save(&self, service: &str, account: &str, secret: &str) -> Result<(), CredentialStoreError> {
        self.0
            .lock()
            .expect("memory credential store mutex poisoned")
            .insert(
                (service.to_string(), account.to_string()),
                secret.to_string(),
            );
        Ok(())
    }

    fn load(&self, service: &str, account: &str) -> Result<Option<String>, CredentialStoreError> {
        Ok(self
            .0
            .lock()
            .expect("memory credential store mutex poisoned")
            .get(&(service.to_string(), account.to_string()))
            .cloned())
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), CredentialStoreError> {
        self.0
            .lock()
            .expect("memory credential store mutex poisoned")
            .remove(&(service.to_string(), account.to_string()));
        Ok(())
    }
}

/// [`CredentialStore`] 的 OS keychain 实现（keyring crate，精确锁 `=4.2.0`）。
pub struct KeyringCredentialStore;

impl KeyringCredentialStore {
    /// 构造 OS keychain 存储。
    pub fn new() -> Self {
        Self
    }
}

impl Default for KeyringCredentialStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CredentialStore for KeyringCredentialStore {
    fn save(&self, service: &str, account: &str, secret: &str) -> Result<(), CredentialStoreError> {
        let entry = keyring::Entry::new(service, account).map_err(|err| CredentialStoreError {
            backend: err.to_string(),
        })?;
        entry
            .set_password(secret)
            .map_err(|err| CredentialStoreError {
                backend: err.to_string(),
            })
    }

    fn load(&self, service: &str, account: &str) -> Result<Option<String>, CredentialStoreError> {
        let entry = keyring::Entry::new(service, account).map_err(|err| CredentialStoreError {
            backend: err.to_string(),
        })?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(CredentialStoreError {
                backend: err.to_string(),
            }),
        }
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), CredentialStoreError> {
        let entry = keyring::Entry::new(service, account).map_err(|err| CredentialStoreError {
            backend: err.to_string(),
        })?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(CredentialStoreError {
                backend: err.to_string(),
            }),
        }
    }
}

/// 包装 API key 等秘密字符串；`Debug` / `Display` 恒为 `<redacted>`。
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    /// 包装明文秘密值。
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// 取明文（仅限构造请求头；**绝不**用于日志或错误）。
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// 是否为空串。
    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// 将 API key 写入 OS keychain（service = [`AI_KEYCHAIN_SERVICE`]）。
pub fn save_api_key(
    store: &dyn CredentialStore,
    api_key_ref: &str,
    secret: &str,
) -> Result<(), AiError> {
    store
        .save(AI_KEYCHAIN_SERVICE, api_key_ref, secret)
        .map_err(|err| AiError::CredentialStore(err.to_string()))
}

/// 从 OS keychain 删除 API key（幂等）。
pub fn delete_api_key(store: &dyn CredentialStore, api_key_ref: &str) -> Result<(), AiError> {
    store
        .delete(AI_KEYCHAIN_SERVICE, api_key_ref)
        .map_err(|err| AiError::CredentialStore(err.to_string()))
}
