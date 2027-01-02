//! Multi-account credential index tests: in-memory TokenStore plus an optional
//! ignored real OS keychain smoke test.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use github::{
    ACCOUNTS_INDEX_VERSION, AccountManager, GITHUB_ACCOUNTS_FILE, GITHUB_KEYCHAIN_SERVICE,
    GitHubError, GitHubHost, KeyringTokenStore, MemoryTokenStore, SecretToken, TokenStore,
    load_host_token, multi_account_keychain_account, save_host_token,
};
use serde_json::Value;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    root: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "bosk-github-accounts-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create temp root");
        Self { root }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn index_json(path: &Path) -> Value {
    let raw = fs::read_to_string(path).expect("read account index");
    serde_json::from_str(&raw).expect("parse account index JSON")
}

#[test]
fn add_list_load_remove_roundtrip_and_index_has_no_token() {
    let temp = TempDir::new("roundtrip");
    let state_dir = temp.root.join("state");
    let store = MemoryTokenStore::new();
    let manager = AccountManager::in_state_dir(&store, &state_dir);
    assert_eq!(manager.index_path(), state_dir.join(GITHUB_ACCOUNTS_FILE));
    assert!(manager.list_accounts().unwrap().is_empty());

    let dotcom = GitHubHost::github_com();
    let ghe = GitHubHost::parse("ghe.example.com").unwrap();
    let token_a = SecretToken::new("ghp_secret_alpha_123");
    let token_b = SecretToken::new("ghp_secret_beta_456");
    let token_c = SecretToken::new("ghp_secret_ghe_789");

    let added_a = manager
        .add_account_with_id(&dotcom, "alice", Some(7), &token_a)
        .unwrap();
    assert_eq!(added_a.host, "github.com");
    assert_eq!(added_a.login, "alice");
    assert_eq!(added_a.account_id, Some(7));
    manager.add_account(&dotcom, "bob", &token_b).unwrap();
    manager.add_account(&ghe, "alice", &token_c).unwrap();

    let accounts = manager.list_accounts().unwrap();
    assert_eq!(accounts.len(), 3);
    assert_eq!(accounts[0].host, "ghe.example.com");
    assert_eq!(accounts[0].login, "alice");
    assert_eq!(accounts[1].host, "github.com");
    assert_eq!(accounts[1].login, "alice");
    assert_eq!(accounts[1].account_id, Some(7));
    assert_eq!(accounts[2].host, "github.com");
    assert_eq!(accounts[2].login, "bob");
    assert_eq!(accounts[2].account_id, None);
    assert_eq!(
        accounts[1].keychain_account(),
        multi_account_keychain_account("github.com", "alice")
    );

    // Index JSON only holds metadata; no token ever lands in the file.
    let index_path = manager.index_path().to_path_buf();
    let raw = fs::read_to_string(&index_path).unwrap();
    for secret in [
        "ghp_secret_alpha_123",
        "ghp_secret_beta_456",
        "ghp_secret_ghe_789",
        "ghp_",
        "token",
        "secret",
    ] {
        assert!(!raw.contains(secret), "index leaked {secret:?}: {raw}");
    }
    let json = index_json(&index_path);
    assert_eq!(json["version"], Value::from(ACCOUNTS_INDEX_VERSION));
    let accounts_json = json["accounts"].as_array().unwrap();
    assert_eq!(accounts_json.len(), 3);
    for account in accounts_json {
        let object = account.as_object().unwrap();
        for key in object.keys() {
            assert!(
                matches!(key.as_str(), "host" | "login" | "account_id"),
                "unexpected key in account index: {key}"
            );
        }
        assert!(object.contains_key("host"));
        assert!(object.contains_key("login"));
        assert!(!object.contains_key("token"));
    }
    let alice_dotcom = accounts_json
        .iter()
        .find(|account| account["host"] == "github.com" && account["login"] == "alice")
        .unwrap();
    assert_eq!(alice_dotcom["account_id"], Value::from(7));
    let bob_dotcom = accounts_json
        .iter()
        .find(|account| account["host"] == "github.com" && account["login"] == "bob")
        .unwrap();
    assert!(!bob_dotcom.as_object().unwrap().contains_key("account_id"));

    assert_eq!(
        manager
            .load_account_token(&dotcom, "alice")
            .unwrap()
            .unwrap()
            .expose(),
        "ghp_secret_alpha_123"
    );
    assert_eq!(
        manager
            .load_account_token(&dotcom, "bob")
            .unwrap()
            .unwrap()
            .expose(),
        "ghp_secret_beta_456"
    );
    assert_eq!(
        manager
            .load_account_token(&ghe, "alice")
            .unwrap()
            .unwrap()
            .expose(),
        "ghp_secret_ghe_789"
    );
    assert!(
        manager
            .load_account_token(&dotcom, "carol")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .load(
                GITHUB_KEYCHAIN_SERVICE,
                &multi_account_keychain_account("github.com", "alice")
            )
            .unwrap()
            .map(|secret| secret.expose().to_owned()),
        Some("ghp_secret_alpha_123".to_owned())
    );

    // Re-adding the same host/login rotates the token and keeps metadata.
    let rotated = SecretToken::new("ghp_rotated_alpha_000");
    manager.add_account(&dotcom, "alice", &rotated).unwrap();
    assert_eq!(manager.list_accounts().unwrap().len(), 3);
    let accounts = manager.list_accounts().unwrap();
    let alice = accounts
        .iter()
        .find(|account| account.host == "github.com" && account.login == "alice")
        .unwrap();
    assert_eq!(alice.account_id, Some(7));
    assert_eq!(
        manager
            .load_account_token(&dotcom, "alice")
            .unwrap()
            .unwrap()
            .expose(),
        "ghp_rotated_alpha_000"
    );
    let raw_after_rotate = fs::read_to_string(&index_path).unwrap();
    assert!(!raw_after_rotate.contains("ghp_rotated_alpha_000"));
    assert!(!raw_after_rotate.contains("ghp_secret_alpha_123"));

    // A fresh manager over the same index file + store sees the same metadata.
    let reopened = AccountManager::new(&store, &index_path);
    assert_eq!(reopened.list_accounts().unwrap(), accounts);
    assert_eq!(
        reopened
            .load_account_token(&dotcom, "alice")
            .unwrap()
            .unwrap()
            .expose(),
        "ghp_rotated_alpha_000"
    );

    // Remove one account: keychain token + index entry only for that login.
    assert!(reopened.remove_account(&dotcom, "alice").unwrap());
    assert!(
        reopened
            .load_account_token(&dotcom, "alice")
            .unwrap()
            .is_none()
    );
    assert!(!reopened.remove_account(&dotcom, "alice").unwrap());
    let remaining = reopened.list_accounts().unwrap();
    assert_eq!(remaining.len(), 2);
    assert!(
        remaining
            .iter()
            .all(|account| !(account.host == "github.com" && account.login == "alice"))
    );
    assert_eq!(
        reopened
            .load_account_token(&dotcom, "bob")
            .unwrap()
            .unwrap()
            .expose(),
        "ghp_secret_beta_456"
    );
    assert_eq!(
        reopened
            .load_account_token(&ghe, "alice")
            .unwrap()
            .unwrap()
            .expose(),
        "ghp_secret_ghe_789"
    );

    // Forget all: every indexed keychain token is removed and index is cleared.
    assert_eq!(reopened.forget_all().unwrap(), 2);
    assert!(reopened.list_accounts().unwrap().is_empty());
    assert!(
        reopened
            .load_account_token(&dotcom, "bob")
            .unwrap()
            .is_none()
    );
    assert!(
        reopened
            .load_account_token(&ghe, "alice")
            .unwrap()
            .is_none()
    );
    let cleared = index_json(&index_path);
    assert_eq!(cleared["version"], Value::from(ACCOUNTS_INDEX_VERSION));
    assert!(cleared["accounts"].as_array().unwrap().is_empty());
    assert_eq!(reopened.forget_all().unwrap(), 0);
}

#[test]
fn forget_all_clears_legacy_host_tokens_and_inputs_are_validated() {
    let temp = TempDir::new("legacy-validation");
    let store = MemoryTokenStore::new();
    let manager = AccountManager::new(&store, temp.root.join("accounts.json"));
    let dotcom = GitHubHost::github_com();
    let ghe = GitHubHost::parse("ghe.example.com").unwrap();
    let token = SecretToken::new("ghp_valid_token");

    save_host_token(&store, &dotcom, &SecretToken::new("legacy-host-token")).unwrap();
    assert_eq!(
        load_host_token(&store, &dotcom).unwrap().unwrap().expose(),
        "legacy-host-token"
    );
    manager.add_account(&dotcom, "alice", &token).unwrap();
    assert_eq!(manager.forget_all().unwrap(), 1);
    assert!(load_host_token(&store, &dotcom).unwrap().is_none());
    assert!(
        manager
            .load_account_token(&dotcom, "alice")
            .unwrap()
            .is_none()
    );
    assert!(manager.list_accounts().unwrap().is_empty());

    for bad_login in ["", "   ", "bad/login", "bad login", "bad\nlogin"] {
        let error = manager.add_account(&dotcom, bad_login, &token);
        assert!(
            matches!(error, Err(GitHubError::Config(_))),
            "login {bad_login:?} should be rejected: {error:?}"
        );
        let error = manager.remove_account(&ghe, bad_login);
        assert!(matches!(error, Err(GitHubError::Config(_))));
        let error = manager.load_account_token(&ghe, bad_login);
        assert!(matches!(error, Err(GitHubError::Config(_))));
    }
    for empty in ["", "   "] {
        let error = manager.add_account(&dotcom, "valid-user", &SecretToken::new(empty));
        assert!(
            matches!(error, Err(GitHubError::Config(_))),
            "empty token should be rejected: {error:?}"
        );
    }
    assert!(manager.list_accounts().unwrap().is_empty());
    assert!(
        store
            .load(GITHUB_KEYCHAIN_SERVICE, "github.com/valid-user")
            .unwrap()
            .is_none()
    );
}

#[test]
fn corrupt_or_unsupported_index_is_rejected_without_overwriting() {
    let temp = TempDir::new("corrupt");
    let store = MemoryTokenStore::new();
    let index_path = temp.root.join("github-accounts.json");
    fs::write(&index_path, "{ not valid json\n").unwrap();
    let manager = AccountManager::new(&store, &index_path);
    let dotcom = GitHubHost::github_com();
    let token = SecretToken::new("ghp_should_not_be_saved");

    assert!(matches!(
        manager.list_accounts(),
        Err(GitHubError::Store(_))
    ));
    let error = manager.add_account(&dotcom, "alice", &token);
    assert!(matches!(error, Err(GitHubError::Store(_))));
    assert_eq!(
        fs::read_to_string(&index_path).unwrap(),
        "{ not valid json\n"
    );
    assert!(
        store
            .load(
                GITHUB_KEYCHAIN_SERVICE,
                &multi_account_keychain_account("github.com", "alice")
            )
            .unwrap()
            .is_none()
    );
    assert!(matches!(manager.forget_all(), Err(GitHubError::Store(_))));
    assert_eq!(
        fs::read_to_string(&index_path).unwrap(),
        "{ not valid json\n"
    );

    fs::write(&index_path, r#"{"version":99,"accounts":[]}"#).unwrap();
    assert!(matches!(
        manager.list_accounts(),
        Err(GitHubError::Store(_))
    ));
    assert_eq!(
        fs::read_to_string(&index_path).unwrap(),
        r#"{"version":99,"accounts":[]}"#
    );
}

#[test]
#[ignore = "manual smoke: writes temporary entries to the real OS keychain and deletes them"]
fn real_os_keychain_account_manager_smoke() {
    let temp = TempDir::new("keychain-smoke");
    let store = KeyringTokenStore::new();
    let manager = AccountManager::in_state_dir(&store, &temp.root);
    let host = GitHubHost::parse(&format!(
        "bosk-accounts-smoke-{}.invalid",
        std::process::id()
    ))
    .unwrap();
    let token = SecretToken::new("dummy-account-keychain-smoke-token");
    let record = manager
        .add_account_with_id(&host, "smoke-user", Some(7), &token)
        .unwrap();
    assert_eq!(record.host, host.name);
    assert_eq!(record.account_id, Some(7));

    let listed = manager.list_accounts().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].login, "smoke-user");
    let raw = fs::read_to_string(manager.index_path()).unwrap();
    assert!(!raw.contains("dummy-account-keychain-smoke-token"));
    assert!(!raw.contains("dummy-account"));
    assert_eq!(
        manager
            .load_account_token(&host, "smoke-user")
            .unwrap()
            .unwrap()
            .expose(),
        "dummy-account-keychain-smoke-token"
    );

    assert!(manager.remove_account(&host, "smoke-user").unwrap());
    assert!(
        manager
            .load_account_token(&host, "smoke-user")
            .unwrap()
            .is_none()
    );
    assert!(manager.list_accounts().unwrap().is_empty());

    manager.add_account(&host, "smoke-user", &token).unwrap();
    assert_eq!(manager.forget_all().unwrap(), 1);
    assert!(manager.list_accounts().unwrap().is_empty());
    assert!(
        manager
            .load_account_token(&host, "smoke-user")
            .unwrap()
            .is_none()
    );
}
