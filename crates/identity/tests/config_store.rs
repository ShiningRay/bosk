mod common;

use std::fs;
use std::path::PathBuf;

use common::TempRoot;
use identity::{
    CONFIG_VERSION, ConfigLoadIssue, DirRule, HostAccount, IDENTITIES_FILE_NAME, IdentityConfig,
    IdentityProfile, IdentityStore, RemoteRule, SigningConfig, SigningFormat,
};

fn full_config(key_path: PathBuf) -> IdentityConfig {
    IdentityConfig {
        version: CONFIG_VERSION,
        profiles: vec![
            IdentityProfile::new("work", "Work")
                .with_user("Work User", "work@example.com")
                .with_signing(SigningConfig::new(
                    SigningFormat::Ssh,
                    Some("~/.ssh/id_work.pub".to_string()),
                ))
                .with_ssh_key(key_path)
                .with_host_account("github.com", "work-login")
                .with_credential_account("github-work"),
            IdentityProfile::new("personal", "Personal")
                .with_user("Personal User", "personal@example.com"),
        ],
        default_profile: Some("personal".to_string()),
        dir_rules: vec![DirRule {
            pattern: "~/work/**".to_string(),
            profile: "work".to_string(),
        }],
        remote_rules: vec![RemoteRule {
            pattern: "git@github.com:work-org/**".to_string(),
            profile: "work".to_string(),
        }],
    }
}

#[test]
fn identity_config_roundtrips_with_state_dir_override() {
    let root = TempRoot::new("config-roundtrip");
    let state_dir = root.join("custom-state");
    let key_path = root.join("keys").join("id_work");
    let store = IdentityStore::new(&state_dir);
    assert_eq!(store.state_dir(), state_dir);
    assert_eq!(store.config_path(), state_dir.join(IDENTITIES_FILE_NAME));

    // 缺失文件：回退默认 + Missing。
    let missing = store.load();
    assert!(missing.recovered());
    assert_eq!(missing.issue, Some(ConfigLoadIssue::Missing));
    assert_eq!(missing.config, IdentityConfig::default());

    let config = full_config(key_path.clone());
    store.save(&config).expect("save config");
    assert!(store.config_path().is_file());

    let loaded = store.load();
    assert!(!loaded.recovered());
    assert_eq!(loaded.issue, None);
    assert_eq!(loaded.config, config);
    assert_eq!(loaded.config.version, CONFIG_VERSION);
    assert_eq!(loaded.config.default_profile.as_deref(), Some("personal"));
    let work = loaded.config.profile_by_id("work").expect("work profile");
    assert_eq!(work.ssh_key.as_deref(), Some(key_path.as_path()));
    assert_eq!(
        work.host_account,
        Some(HostAccount::new("github.com", "work-login"))
    );
    assert_eq!(work.credential_account.as_deref(), Some("github-work"));
    assert_eq!(
        work.signing.as_ref().map(|s| s.format),
        Some(SigningFormat::Ssh)
    );
    assert_eq!(loaded.config.dir_rules.len(), 1);
    assert_eq!(loaded.config.remote_rules.len(), 1);
    assert!(loaded.config.validation_issues().is_empty());
}

#[test]
fn corrupt_mismatched_and_unreadable_config_falls_back_without_panic() {
    let root = TempRoot::new("config-corrupt");
    let state_dir = root.join("state");
    let store = IdentityStore::new(&state_dir);
    fs::create_dir_all(&state_dir).unwrap();
    let path = store.config_path();

    // JSON 损坏。
    fs::write(&path, "{ not valid json").unwrap();
    let loaded = store.load();
    assert!(loaded.recovered());
    assert!(matches!(loaded.issue, Some(ConfigLoadIssue::Corrupt(_))));
    assert_eq!(loaded.config, IdentityConfig::default());

    // 类型不符（profiles 不是数组）同样回退。
    fs::write(&path, r#"{"version":1,"profiles":"oops"}"#).unwrap();
    let loaded = store.load();
    assert!(matches!(loaded.issue, Some(ConfigLoadIssue::Corrupt(_))));
    assert_eq!(loaded.config, IdentityConfig::default());

    // 版本不匹配。
    fs::write(&path, r#"{"version":99}"#).unwrap();
    let loaded = store.load();
    assert_eq!(loaded.issue, Some(ConfigLoadIssue::UnsupportedVersion(99)));
    assert_eq!(loaded.config, IdentityConfig::default());

    // I/O 失败（路径被目录占用）。
    fs::remove_file(&path).unwrap();
    fs::create_dir_all(&path).unwrap();
    let loaded = store.load();
    assert!(loaded.recovered());
    assert!(matches!(loaded.issue, Some(ConfigLoadIssue::Io(_))));
    assert_eq!(loaded.config, IdentityConfig::default());

    // 修复后正常加载。
    fs::remove_dir_all(&path).unwrap();
    store
        .save(&full_config(root.join("keys").join("id_work")))
        .unwrap();
    assert!(store.load().issue.is_none());
}

#[test]
fn identities_json_never_contains_private_key_contents_or_passphrase() {
    let root = TempRoot::new("config-security");
    let key_path = root.join("keys").join("id_work");
    let synthetic_key = "-----BEGIN OPENSSH PRIVATE KEY-----\nSYNTHETIC-KEY-MATERIAL-DO-NOT-LEAK\n-----END OPENSSH PRIVATE KEY-----\n";
    root.write("keys/id_work", synthetic_key);
    let state_dir = root.join("state");
    let store = IdentityStore::new(&state_dir);
    let config = full_config(key_path);
    store.save(&config).expect("save config");

    let raw = fs::read_to_string(store.config_path()).expect("read identities.json");
    // 只保存 key 路径；不含 key 内容或 passphrase 字段/值。
    assert!(raw.contains("id_work"), "key path should be persisted");
    assert!(!raw.contains("BEGIN OPENSSH PRIVATE KEY"));
    assert!(!raw.contains("SYNTHETIC-KEY-MATERIAL"));
    assert!(!raw.contains("passphrase"));
    assert!(!raw.contains("private_key"));
    assert!(!raw.contains("key_content"));

    let value: serde_json::Value = serde_json::from_str(&raw).expect("parse identities.json");
    let work = &value["profiles"][0];
    assert!(work.get("passphrase").is_none());
    assert!(work.get("private_key").is_none());
    assert!(work.get("key_content").is_none());
    assert!(work["ssh_key"].is_string());
    assert!(work["signing"]["key"].is_string());
    assert_eq!(work["host_account"]["host"].as_str(), Some("github.com"));
}
