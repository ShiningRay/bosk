//! 推送自动同步配置 roundtrip、默认值、旧 schema 兼容与回退测试。

mod common;

use std::fs;

use batch_engine::{
    GlobalPushSync, PUSH_SYNC_CONFIG_FILE_NAME, PUSH_SYNC_CONFIG_VERSION, PushSyncConfig,
    PushSyncConfigIssue, PushSyncOptions, PushSyncStore, PushSyncStrategy, RepoPushSyncOverride,
};
use common::TempRoot;

#[test]
fn defaults_are_auto_rebase_without_force() {
    let config = PushSyncConfig::default();
    assert_eq!(config.version, PUSH_SYNC_CONFIG_VERSION);
    assert_eq!(config.global.strategy, PushSyncStrategy::AutoRebase);
    assert!(!config.global.allow_force_with_lease);
    assert!(config.repos.is_empty());
    let resolved = config.resolve(std::path::Path::new("/tmp/never-configured"));
    assert_eq!(resolved.strategy, PushSyncStrategy::AutoRebase);
    assert!(!resolved.allow_force_with_lease);

    let options = PushSyncOptions::default();
    assert_eq!(options.strategy, PushSyncStrategy::AutoRebase);
    assert!(!options.force_with_lease);
    assert_eq!(options.max_push_retries, 2);
}

#[test]
fn config_roundtrip_global_and_repo_overrides() {
    let root = TempRoot::new("push-sync-config");
    let store = PushSyncStore::new(root.join("state"));
    assert_eq!(
        store.config_path(),
        root.join("state").join(PUSH_SYNC_CONFIG_FILE_NAME)
    );

    let mut config = PushSyncConfig::new(GlobalPushSync {
        strategy: PushSyncStrategy::AutoMerge,
        allow_force_with_lease: false,
    });
    let repo_ask = root.join("repos").join("ask");
    let repo_never = root.join("repos").join("never");
    let repo_plain = root.join("repos").join("plain");
    config.set_repo_override(
        &repo_ask,
        RepoPushSyncOverride {
            strategy: Some(PushSyncStrategy::Ask),
            allow_force_with_lease: None,
        },
    );
    config.set_repo_override(
        &repo_never,
        RepoPushSyncOverride {
            strategy: Some(PushSyncStrategy::Never),
            allow_force_with_lease: Some(true),
        },
    );

    store.save(&config).expect("save push sync config");
    let raw = fs::read_to_string(store.config_path()).expect("read config json");
    assert!(raw.contains("\"version\": 1"), "{raw}");
    assert!(raw.contains("\"strategy\": \"auto_merge\""), "{raw}");
    assert!(raw.contains("\"strategy\": \"ask\""), "{raw}");
    assert!(raw.contains("\"strategy\": \"never\""), "{raw}");

    let loaded = store.load();
    assert!(!loaded.recovered(), "unexpected issue: {:?}", loaded.issue);
    assert!(loaded.issue.is_none());
    assert_eq!(loaded.config, config);
    assert_eq!(
        loaded.config.resolve(&repo_ask).strategy,
        PushSyncStrategy::Ask
    );
    assert!(!loaded.config.resolve(&repo_ask).allow_force_with_lease);
    let resolved_never = loaded.config.resolve(&repo_never);
    assert_eq!(resolved_never.strategy, PushSyncStrategy::Never);
    assert!(resolved_never.allow_force_with_lease);
    let resolved_plain = loaded.config.resolve(&repo_plain);
    assert_eq!(resolved_plain.strategy, PushSyncStrategy::AutoMerge);
    assert!(!resolved_plain.allow_force_with_lease);

    let options_never = PushSyncOptions::from_config(&loaded.config, &repo_never);
    assert_eq!(options_never.strategy, PushSyncStrategy::Never);
    assert!(options_never.force_with_lease);
    let options_plain = PushSyncOptions::from_config(&loaded.config, &repo_plain);
    assert_eq!(options_plain.strategy, PushSyncStrategy::AutoMerge);
    assert!(!options_plain.force_with_lease);

    // 清空覆盖回归全局；空覆盖等价删除。
    assert!(config.clear_repo_override(&repo_ask).is_some());
    assert!(config.resolve(&repo_ask).strategy == PushSyncStrategy::AutoMerge);
    assert!(
        config
            .set_repo_override(&repo_plain, RepoPushSyncOverride::default())
            .is_none()
    );
    assert!(config.repos.len() == 1);
}

#[test]
fn missing_corrupt_and_unsupported_version_fall_back_to_defaults() {
    let root = TempRoot::new("push-sync-config-fallback");
    let store = PushSyncStore::new(root.join("state"));

    let missing = store.load();
    assert_eq!(missing.config, PushSyncConfig::default());
    assert_eq!(missing.issue, Some(PushSyncConfigIssue::Missing));

    fs::create_dir_all(store.state_dir()).expect("create state dir");
    fs::write(store.config_path(), b"{ not json").expect("write corrupt");
    let corrupt = store.load();
    assert_eq!(corrupt.config, PushSyncConfig::default());
    assert!(matches!(
        corrupt.issue,
        Some(PushSyncConfigIssue::Corrupt(_))
    ));

    fs::write(
        store.config_path(),
        br#"{"version":99,"global":{"strategy":"auto_rebase","allow_force_with_lease":false},"repos":{}}"#,
    )
    .expect("write version 99");
    let unsupported = store.load();
    assert_eq!(unsupported.config, PushSyncConfig::default());
    assert_eq!(
        unsupported.issue,
        Some(PushSyncConfigIssue::UnsupportedVersion(99))
    );
}

#[test]
fn legacy_or_partial_schema_defaults_missing_fields() {
    let root = TempRoot::new("push-sync-config-legacy");
    let store = PushSyncStore::new(root.join("state"));
    fs::create_dir_all(store.state_dir()).expect("create state dir");

    // 旧文件缺少 global / repos 字段：全局默认 AutoRebase，仓库表为空。
    fs::write(store.config_path(), br#"{"version":1}"#).expect("write partial config");
    let loaded = store.load();
    assert!(loaded.issue.is_none(), "{:?}", loaded.issue);
    assert_eq!(loaded.config.version, PUSH_SYNC_CONFIG_VERSION);
    assert_eq!(loaded.config.global.strategy, PushSyncStrategy::AutoRebase);
    assert!(!loaded.config.global.allow_force_with_lease);
    assert!(loaded.config.repos.is_empty());

    // 缺少 allow_force_with_lease 时默认为 false；未知字段忽略。
    fs::write(
        store.config_path(),
        br#"{"version":1,"global":{"strategy":"never","future_field":true},"repos":{}}"#,
    )
    .expect("write partial global");
    let loaded = store.load();
    assert!(loaded.issue.is_none(), "{:?}", loaded.issue);
    assert_eq!(loaded.config.global.strategy, PushSyncStrategy::Never);
    assert!(!loaded.config.global.allow_force_with_lease);
}
