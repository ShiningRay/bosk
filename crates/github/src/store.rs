//! Token 存储：只进 OS keychain（keyring 4.2.0，与 git-engine 的
//! `KeyringCredentialStore` 同后端），绝不写入 settings JSON / 日志。

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::GitHubError;
use crate::host::GitHubHost;
use crate::secret::SecretToken;

/// keychain service 名（固定；账户名 = host）。
pub const GITHUB_KEYCHAIN_SERVICE: &str = "bosk.github";

/// 多账号索引文件名（位于 `<state-dir>` 下；只存元数据，不含 token）。
pub const GITHUB_ACCOUNTS_FILE: &str = "github-accounts.json";

/// 多账号索引 JSON 版本。
pub const ACCOUNTS_INDEX_VERSION: u32 = 1;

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

/// 多账号 keychain account 名：`<host>/<login>`。
///
/// host 与 login 都校验不含 `/`，所以该值与旧版单账号的 `account = host`
/// 不冲突，也能按 host + login 唯一定位多个账号。
pub fn multi_account_keychain_account(host: &str, login: &str) -> String {
    format!("{host}/{login}")
}

/// GitHub 账号元数据（**不含 token**；token 只进 OS keychain）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    /// 规范化 host 名（如 `github.com` 或 `ghe.example.com`）。
    pub host: String,
    /// 账号 login（同一 host 可多个）。
    pub login: String,
    /// 服务端账号 id（可选，仅元数据）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<u64>,
}

impl AccountRecord {
    pub fn new(host: impl Into<String>, login: impl Into<String>, account_id: Option<u64>) -> Self {
        Self {
            host: host.into(),
            login: login.into(),
            account_id,
        }
    }

    /// 该账号在 keychain 中使用的 account 名。
    pub fn keychain_account(&self) -> String {
        multi_account_keychain_account(&self.host, &self.login)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct AccountsIndexFile {
    version: u32,
    accounts: Vec<AccountRecord>,
}

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// 多账号凭据管理器：账号索引（仅元数据 JSON）与 OS keychain 配合。
///
/// - `add_account`：token 只写 keychain（service = [`GITHUB_KEYCHAIN_SERVICE`]，
///   account = `<host>/<login>`），索引只写 `host` / `login` / `account_id`；
/// - `list_accounts`：只返回元数据，按 host/login 排序；
/// - `remove_account`：删 keychain 条目 + 索引记录（幂等）；
/// - `forget_all`：删除索引中所有账号的 keychain token（含同 host 旧版
///   `account = host` 条目），再写回空索引。
///
/// 索引文件损坏或版本不符时返回错误且不覆盖原文件；keychain 后端不可枚举，
/// 不在索引里的孤儿 keychain 条目无法被 `forget_all` 发现。
pub struct AccountManager<'a> {
    store: &'a dyn TokenStore,
    index_path: PathBuf,
}

impl<'a> AccountManager<'a> {
    /// 使用显式索引文件路径（测试 / 自定义 state dir）。
    pub fn new(store: &'a dyn TokenStore, index_path: impl Into<PathBuf>) -> Self {
        Self {
            store,
            index_path: index_path.into(),
        }
    }

    /// 索引文件为 `<state_dir>/github-accounts.json`。
    pub fn in_state_dir(store: &'a dyn TokenStore, state_dir: &Path) -> Self {
        Self::new(store, state_dir.join(GITHUB_ACCOUNTS_FILE))
    }

    pub fn index_path(&self) -> &Path {
        &self.index_path
    }

    /// 列出账号元数据（不含 token），按 host/login 不区分大小写排序。
    pub fn list_accounts(&self) -> Result<Vec<AccountRecord>, GitHubError> {
        let mut accounts = self.read_accounts()?;
        sort_accounts(&mut accounts);
        Ok(accounts)
    }

    /// 添加或更新账号：token 只进入 keychain，索引只写元数据。
    pub fn add_account(
        &self,
        host: &GitHubHost,
        login: &str,
        token: &SecretToken,
    ) -> Result<AccountRecord, GitHubError> {
        self.add_account_with_id(host, login, None, token)
    }

    /// 同 [`AccountManager::add_account`]，可附带服务端账号 id 元数据。
    pub fn add_account_with_id(
        &self,
        host: &GitHubHost,
        login: &str,
        account_id: Option<u64>,
        token: &SecretToken,
    ) -> Result<AccountRecord, GitHubError> {
        let login = validate_login(login)?;
        if token.is_empty() {
            return Err(GitHubError::Config("GitHub token 不能为空".to_string()));
        }
        let mut accounts = self.read_accounts()?;
        let account_name = multi_account_keychain_account(&host.name, &login);
        self.store
            .save(GITHUB_KEYCHAIN_SERVICE, &account_name, token)
            .map_err(|err| GitHubError::Store(err.to_string()))?;
        let mut record = AccountRecord::new(host.name.clone(), login.clone(), account_id);
        if let Some(existing) = accounts
            .iter_mut()
            .find(|account| account.host.eq_ignore_ascii_case(&host.name) && account.login == login)
        {
            if record.account_id.is_none() {
                record.account_id = existing.account_id;
            }
            *existing = record.clone();
        } else {
            accounts.push(record.clone());
        }
        sort_accounts(&mut accounts);
        if let Err(error) = self.write_accounts(&accounts) {
            // 回滚刚写入的 keychain 条目，避免索引与 keychain 不一致。
            let _ = self.store.delete(GITHUB_KEYCHAIN_SERVICE, &account_name);
            return Err(error);
        }
        Ok(record)
    }

    /// 读取某 host/login 的 token（无条目返回 `Ok(None)`）。
    pub fn load_account_token(
        &self,
        host: &GitHubHost,
        login: &str,
    ) -> Result<Option<SecretToken>, GitHubError> {
        let login = validate_login(login)?;
        let account_name = multi_account_keychain_account(&host.name, &login);
        self.store
            .load(GITHUB_KEYCHAIN_SERVICE, &account_name)
            .map_err(|err| GitHubError::Store(err.to_string()))
    }

    /// 删除指定 host/login 的 keychain token 与索引记录。
    ///
    /// 返回是否从索引移除了记录；keychain 删除是幂等的。先删 keychain 再写
    /// 索引：索引写失败时宁可留下元数据残留，也不留下明文 token。
    pub fn remove_account(&self, host: &GitHubHost, login: &str) -> Result<bool, GitHubError> {
        let login = validate_login(login)?;
        let mut accounts = self.read_accounts()?;
        let before = accounts.len();
        accounts.retain(|account| {
            !(account.host.eq_ignore_ascii_case(&host.name) && account.login == login)
        });
        let removed = accounts.len() != before;
        let account_name = multi_account_keychain_account(&host.name, &login);
        self.store
            .delete(GITHUB_KEYCHAIN_SERVICE, &account_name)
            .map_err(|err| GitHubError::Store(err.to_string()))?;
        if removed {
            self.write_accounts(&accounts)?;
        }
        Ok(removed)
    }

    /// 忘记所有已索引账号的凭据并清空索引；返回移除的账号记录数。
    ///
    /// 同时删除索引中每个 host 对应的旧版单账号 keychain 条目
    /// （`account = host`）。索引为空时也会写回空索引（幂等）。
    pub fn forget_all(&self) -> Result<usize, GitHubError> {
        let accounts = self.read_accounts()?;
        let mut legacy_hosts = HashSet::new();
        for account in &accounts {
            let account_name = account.keychain_account();
            self.store
                .delete(GITHUB_KEYCHAIN_SERVICE, &account_name)
                .map_err(|err| GitHubError::Store(err.to_string()))?;
            legacy_hosts.insert(account.host.to_ascii_lowercase());
        }
        for host in legacy_hosts {
            self.store
                .delete(GITHUB_KEYCHAIN_SERVICE, &host)
                .map_err(|err| GitHubError::Store(err.to_string()))?;
        }
        self.write_accounts(&[])?;
        Ok(accounts.len())
    }

    fn read_accounts(&self) -> Result<Vec<AccountRecord>, GitHubError> {
        let bytes = match fs::read(&self.index_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(GitHubError::Store(format!(
                    "读取账号索引 {} 失败：{error}",
                    self.index_path.display()
                )));
            }
        };
        let file: AccountsIndexFile = serde_json::from_slice(&bytes).map_err(|error| {
            GitHubError::Store(format!(
                "账号索引 {} 不是有效 JSON：{error}",
                self.index_path.display()
            ))
        })?;
        if file.version != ACCOUNTS_INDEX_VERSION {
            return Err(GitHubError::Store(format!(
                "账号索引 {} 版本 {} 不受支持（期望 {}）",
                self.index_path.display(),
                file.version,
                ACCOUNTS_INDEX_VERSION
            )));
        }
        Ok(file.accounts)
    }

    fn write_accounts(&self, accounts: &[AccountRecord]) -> Result<(), GitHubError> {
        if let Some(parent) = self.index_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|error| {
                GitHubError::Store(format!(
                    "创建账号索引目录 {} 失败：{error}",
                    parent.display()
                ))
            })?;
        }
        let file = AccountsIndexFile {
            version: ACCOUNTS_INDEX_VERSION,
            accounts: accounts.to_vec(),
        };
        let mut text = serde_json::to_string_pretty(&file)
            .map_err(|error| GitHubError::Store(format!("序列化账号索引失败：{error}")))?;
        text.push('\n');
        let temp_path = self.temp_sibling_path();
        fs::write(&temp_path, text.as_bytes()).map_err(|error| {
            GitHubError::Store(format!(
                "写入账号索引临时文件 {} 失败：{error}",
                temp_path.display()
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(error) = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600)) {
                let _ = fs::remove_file(&temp_path);
                return Err(GitHubError::Store(format!("设置账号索引权限失败：{error}")));
            }
        }
        if let Err(error) = fs::rename(&temp_path, &self.index_path) {
            let _ = fs::remove_file(&temp_path);
            return Err(GitHubError::Store(format!(
                "原子替换账号索引 {} 失败：{error}",
                self.index_path.display()
            )));
        }
        Ok(())
    }

    fn temp_sibling_path(&self) -> PathBuf {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let file_name = self
            .index_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| GITHUB_ACCOUNTS_FILE.to_string());
        let temp_name = format!(".{file_name}.tmp-{}-{id}", std::process::id());
        match self.index_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(temp_name),
            _ => PathBuf::from(temp_name),
        }
    }
}

fn validate_login(login: &str) -> Result<String, GitHubError> {
    let login = login.trim();
    if login.is_empty()
        || login.contains('/')
        || login
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(GitHubError::Config(format!(
            "无效的 GitHub login：{login:?}"
        )));
    }
    Ok(login.to_string())
}

fn sort_accounts(accounts: &mut [AccountRecord]) {
    accounts.sort_by(|left, right| {
        left.host
            .to_ascii_lowercase()
            .cmp(&right.host.to_ascii_lowercase())
            .then_with(|| {
                left.login
                    .to_ascii_lowercase()
                    .cmp(&right.login.to_ascii_lowercase())
            })
            .then_with(|| left.login.cmp(&right.login))
    });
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
