//! Token 存储：只进 OS keychain（keyring 4.2.0，与 git-engine 的
//! `KeyringCredentialStore` 同后端），绝不写入 settings JSON / 日志。

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

use crate::error::GitHubError;
use crate::host::GitHubHost;
use crate::secret::SecretToken;

/// keychain service 名（固定；账户名 = host）。
pub const GITHUB_KEYCHAIN_SERVICE: &str = "bosk.github";

/// 凭据存储失败（后端错误串不含 token 明文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError {
    pub backend: String,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "credential store backend: {}", self.backend)
    }
}

impl std::error::Error for StoreError {}

/// Token 存储抽象（生产：OS keychain；测试：内存实现）。
pub trait TokenStore: Send + Sync {
    fn save(&self, service: &str, account: &str, token: &SecretToken) -> Result<(), StoreError>;
    /// 无条目返回 `Ok(None)`。
    fn load(&self, service: &str, account: &str) -> Result<Option<SecretToken>, StoreError>;
    /// 条目不存在也视为成功（幂等删除）。
    fn delete(&self, service: &str, account: &str) -> Result<(), StoreError>;
}

/// OS keychain 实现（Windows Credential Manager / macOS Keychain /
/// Linux Secret Service；keyring 4.2.0 default features）。
#[derive(Debug, Default, Clone, Copy)]
pub struct KeyringTokenStore;

impl KeyringTokenStore {
    pub fn new() -> Self {
        Self
    }
}

impl TokenStore for KeyringTokenStore {
    fn save(&self, service: &str, account: &str, token: &SecretToken) -> Result<(), StoreError> {
        let entry = keyring::Entry::new(service, account).map_err(|err| StoreError {
            backend: err.to_string(),
        })?;
        entry
            .set_password(token.expose())
            .map_err(|err| StoreError {
                backend: err.to_string(),
            })
    }

    fn load(&self, service: &str, account: &str) -> Result<Option<SecretToken>, StoreError> {
        let entry = keyring::Entry::new(service, account).map_err(|err| StoreError {
            backend: err.to_string(),
        })?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(SecretToken::new(secret))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(StoreError {
                backend: err.to_string(),
            }),
        }
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), StoreError> {
        let entry = keyring::Entry::new(service, account).map_err(|err| StoreError {
            backend: err.to_string(),
        })?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(StoreError {
                backend: err.to_string(),
            }),
        }
    }
}

/// 进程内内存实现（测试 / 无 keychain 环境注入用）。
#[derive(Default)]
pub struct MemoryTokenStore(Mutex<HashMap<(String, String), String>>);

impl MemoryTokenStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl fmt::Debug for MemoryTokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let entries = self.0.lock().map(|map| map.len()).unwrap_or(0);
        f.debug_struct("MemoryTokenStore")
            .field("entries", &entries)
            .finish()
    }
}

impl TokenStore for MemoryTokenStore {
    fn save(&self, service: &str, account: &str, token: &SecretToken) -> Result<(), StoreError> {
        self.0
            .lock()
            .expect("memory token store mutex poisoned")
            .insert(
                (service.to_string(), account.to_string()),
                token.expose().to_string(),
            );
        Ok(())
    }

    fn load(&self, service: &str, account: &str) -> Result<Option<SecretToken>, StoreError> {
        Ok(self
            .0
            .lock()
            .expect("memory token store mutex poisoned")
            .get(&(service.to_string(), account.to_string()))
            .map(SecretToken::new))
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), StoreError> {
        self.0
            .lock()
            .expect("memory token store mutex poisoned")
            .remove(&(service.to_string(), account.to_string()));
        Ok(())
    }
}

/// 保存 host 对应 token 到 `service = bosk.github`、`account = host`。
pub fn save_host_token(
    store: &dyn TokenStore,
    host: &GitHubHost,
    token: &SecretToken,
) -> Result<(), GitHubError> {
    store
        .save(GITHUB_KEYCHAIN_SERVICE, host.keychain_account(), token)
        .map_err(|err| GitHubError::Store(err.to_string()))
}

/// 读取 host 对应 token（无条目返回 `Ok(None)`）。
pub fn load_host_token(
    store: &dyn TokenStore,
    host: &GitHubHost,
) -> Result<Option<SecretToken>, GitHubError> {
    store
        .load(GITHUB_KEYCHAIN_SERVICE, host.keychain_account())
        .map_err(|err| GitHubError::Store(err.to_string()))
}

/// 删除 host 对应 token（幂等）。
pub fn delete_host_token(store: &dyn TokenStore, host: &GitHubHost) -> Result<(), GitHubError> {
    store
        .delete(GITHUB_KEYCHAIN_SERVICE, host.keychain_account())
        .map_err(|err| GitHubError::Store(err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_roundtrip_and_redacted_debug() {
        let store = MemoryTokenStore::new();
        let host = GitHubHost::github_com();
        let token = SecretToken::new("ghp_super_secret_token");
        assert_eq!(load_host_token(&store, &host).unwrap(), None);
        save_host_token(&store, &host, &token).unwrap();
        assert_eq!(
            load_host_token(&store, &host).unwrap().unwrap().expose(),
            "ghp_super_secret_token"
        );
        let debug = format!("{store:?}");
        assert!(!debug.contains("ghp_super_secret_token"), "{debug}");
        delete_host_token(&store, &host).unwrap();
        assert_eq!(load_host_token(&store, &host).unwrap(), None);
        // 幂等删除。
        delete_host_token(&store, &host).unwrap();
    }

    #[test]
    fn hosts_use_separate_keychain_accounts() {
        let store = MemoryTokenStore::new();
        let dotcom = GitHubHost::github_com();
        let ghe = GitHubHost::parse("ghe.example.com").unwrap();
        save_host_token(&store, &dotcom, &SecretToken::new("tok-dotcom")).unwrap();
        assert_eq!(load_host_token(&store, &ghe).unwrap(), None);
        assert_eq!(
            load_host_token(&store, &dotcom).unwrap().unwrap().expose(),
            "tok-dotcom"
        );
    }

    #[test]
    #[ignore = "manual smoke: writes a temporary dummy entry to the real OS keychain and deletes it"]
    fn real_keyring_store_roundtrip_smoke() {
        let store = KeyringTokenStore::new();
        // 唯一 host 名避免碰到真实账号条目；测试结束删除。
        let host = GitHubHost::parse(&format!(
            "bosk-keyring-smoke-{}.invalid",
            std::process::id()
        ))
        .unwrap();
        let token = SecretToken::new("dummy-keychain-smoke-token");
        save_host_token(&store, &host, &token).unwrap();
        let loaded = load_host_token(&store, &host).unwrap().unwrap();
        assert_eq!(loaded.expose(), "dummy-keychain-smoke-token");
        delete_host_token(&store, &host).unwrap();
        assert!(load_host_token(&store, &host).unwrap().is_none());
    }
}
