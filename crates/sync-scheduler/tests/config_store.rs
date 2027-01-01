//! 配置读写 roundtrip、损坏/缺失/版本回退与仓库级覆盖合并测试。

mod common;

use std::fs;
use std::path::Path;

use common::TempRoot;
use sync_scheduler::{
    CONFIG_VERSION, ConfigLoadIssue, FailureKind, FailureReason, FetchOutcome, FetchScheduleConfig,
    FetchStatus, GlobalSchedule, Interval, RepoOverride, SCHEDULE_FILE_NAME, STATUS_FILE_NAME,
    ScheduleAction, ScheduleStore, SkipReason,
};

#[test]
fn interval_presets_and_custom_values() {
    assert_eq!(Interval::preset_minutes(5), Some(Interval::MIN_5));
    assert_eq!(Interval::preset_minutes(15), Some(Interval::MIN_15));
    assert_eq!(Interval::preset_minutes(30), Some(Interval::MIN_30));
    assert_eq!(Interval::preset_minutes(60), Some(Interval::MIN_60));
    assert_eq!(Interval::preset_minutes(7), None);
    assert!(Interval::MIN_5.is_preset());
    assert_eq!(Interval::MIN_5.preset_minutes_value(), Some(5));
    assert_eq!(Interval::MIN_5.seconds(), 300);
    assert_eq!(Interval::MIN_5.as_millis(), 300_000);

    let custom = Interval::from_seconds(42).expect("custom interval");
    assert!(!custom.is_preset());
    assert_eq!(custom.seconds(), 42);
    assert_eq!(custom.preset_minutes_value(), None);
    assert!(Interval::from_seconds(0).is_err());
}

#[test]
fn config_roundtrip_through_store() {
    let root = TempRoot::new("config-roundtrip");
    let store = ScheduleStore::new(root.join("state"));
    assert_eq!(
        store.config_path(),
        root.join("state").join(SCHEDULE_FILE_NAME)
    );
    assert_eq!(
        store.status_path(),
        root.join("state").join(STATUS_FILE_NAME)
    );

    let mut config = FetchScheduleConfig::new(GlobalSchedule {
        enabled: true,
        interval: Interval::MIN_30,
        auto_prune: true,
        remotes: vec!["origin".into(), "upstream".into()],
        action: ScheduleAction::FetchOnly,
    });
    let repo_a = root.join("repos").join("alpha");
    let repo_b = root.join("repos").join("beta");
    config.set_repo_override(
        &repo_a,
        RepoOverride {
            enabled: Some(false),
            interval: Some(Interval::from_seconds(120).expect("interval")),
            auto_prune: None,
            remotes: None,
            action: None,
        },
    );
    config.set_repo_override(
        &repo_b,
        RepoOverride {
            enabled: Some(true),
            interval: Some(Interval::MIN_5),
            auto_prune: Some(false),
            remotes: Some(vec!["origin".into()]),
            action: Some(ScheduleAction::QuickSync),
        },
    );

    store.save(&config).expect("save config");
    let raw = fs::read_to_string(store.config_path()).expect("read config json");
    assert!(
        raw.contains(&format!("\"version\": {CONFIG_VERSION}")),
        "{raw}"
    );
    assert!(raw.contains("\"interval\": 1800"), "{raw}");
    assert!(raw.contains("\"action\": \"quick_sync\""), "{raw}");

    let loaded = store.load();
    assert!(!loaded.recovered(), "unexpected issue: {:?}", loaded.issue);
    assert!(loaded.issue.is_none());
    assert_eq!(loaded.config, config);
    assert_eq!(loaded.config.version, CONFIG_VERSION);
    assert_eq!(loaded.config.global.interval, Interval::MIN_30);
    assert_eq!(loaded.config.resolve(&repo_a).interval.seconds(), 120);
    assert!(!loaded.config.resolve(&repo_a).enabled);
    assert_eq!(loaded.config.resolve(&repo_b).interval, Interval::MIN_5);
    assert_eq!(
        loaded.config.resolve(&repo_b).remotes,
        vec!["origin".to_string()]
    );
    assert_eq!(
        loaded.config.resolve(&repo_b).action,
        ScheduleAction::QuickSync
    );
    assert_eq!(
        loaded.config.resolve(&repo_a).action,
        ScheduleAction::FetchOnly
    );
}

#[test]
fn missing_config_falls_back_to_defaults() {
    let root = TempRoot::new("config-missing");
    let store = ScheduleStore::new(root.join("nonexistent-state"));
    let loaded = store.load();
    assert_eq!(loaded.config, FetchScheduleConfig::default());
    assert!(loaded.recovered());
    assert_eq!(loaded.issue, Some(ConfigLoadIssue::Missing));
    // 默认值：启用、15 分钟、不 prune、全部 remote。
    assert!(loaded.config.global.enabled);
    assert_eq!(loaded.config.global.interval, Interval::MIN_15);
    assert!(!loaded.config.global.auto_prune);
    assert!(loaded.config.global.remotes.is_empty());
    assert_eq!(loaded.config.global.action, ScheduleAction::FetchOnly);
}

#[test]
fn legacy_version_1_config_loads_with_fetch_only_default_and_upgrades_on_save() {
    let root = TempRoot::new("config-legacy-v1");
    let store = ScheduleStore::new(root.join("state"));
    fs::create_dir_all(store.state_dir()).expect("create state dir");
    let repo = root.join("repo");
    let key = sync_scheduler::config::repo_key(&repo);
    let json = format!(
        r#"{{"version":1,"global":{{"enabled":true,"interval":300,"auto_prune":true,"remotes":["origin"]}},"repos":{{"{key}":{{"enabled":false,"interval":120}}}}}}"#
    );
    fs::write(store.config_path(), json).expect("write v1 config");

    let loaded = store.load();
    assert!(!loaded.recovered(), "unexpected issue: {:?}", loaded.issue);
    assert!(loaded.issue.is_none());
    assert_eq!(loaded.config.version, CONFIG_VERSION);
    assert_eq!(loaded.config.global.action, ScheduleAction::FetchOnly);
    assert_eq!(loaded.config.global.interval, Interval::MIN_5);
    assert!(loaded.config.global.auto_prune);
    let resolved = loaded.config.resolve(&repo);
    assert!(!resolved.enabled);
    assert_eq!(resolved.interval.seconds(), 120);
    assert_eq!(resolved.action, ScheduleAction::FetchOnly);

    // 保存后写入当前 schema 版本 2 与 action 字段，重新加载完全一致。
    store.save(&loaded.config).expect("save upgraded config");
    let raw = fs::read_to_string(store.config_path()).expect("read saved config");
    assert!(raw.contains("\"version\": 2"), "{raw}");
    assert!(raw.contains("\"action\": \"fetch_only\""), "{raw}");
    let reloaded = store.load();
    assert!(reloaded.issue.is_none());
    assert_eq!(reloaded.config, loaded.config);
}

#[test]
fn schedule_action_roundtrip_and_repo_override_merge() {
    let root = TempRoot::new("config-action");
    let store = ScheduleStore::new(root.join("state"));
    let mut config = FetchScheduleConfig::new(GlobalSchedule {
        enabled: true,
        interval: Interval::MIN_15,
        auto_prune: false,
        remotes: Vec::new(),
        action: ScheduleAction::QuickSync,
    });
    let fetch_repo = root.join("fetch-only");
    let inherit_repo = root.join("inherit");
    config.set_repo_override(
        &fetch_repo,
        RepoOverride {
            action: Some(ScheduleAction::FetchOnly),
            ..RepoOverride::default()
        },
    );
    store.save(&config).expect("save action config");
    let raw = fs::read_to_string(store.config_path()).expect("read config");
    assert!(raw.contains("\"action\": \"quick_sync\""), "{raw}");
    assert!(raw.contains("\"action\": \"fetch_only\""), "{raw}");
    let loaded = store.load();
    assert!(loaded.issue.is_none());
    assert_eq!(loaded.config, config);
    assert_eq!(
        loaded.config.resolve(&fetch_repo).action,
        ScheduleAction::FetchOnly
    );
    assert_eq!(
        loaded.config.resolve(&inherit_repo).action,
        ScheduleAction::QuickSync
    );

    // 空覆盖（仅 action Some）不被当作空；清空后删除。
    assert!(
        loaded
            .config
            .repos
            .contains_key(&sync_scheduler::config::repo_key(&fetch_repo))
    );
}

#[test]
fn corrupt_config_falls_back_to_defaults() {
    let root = TempRoot::new("config-corrupt");
    let store = ScheduleStore::new(root.join("state"));
    fs::create_dir_all(store.state_dir()).expect("create state dir");

    fs::write(store.config_path(), b"{ this is not json").expect("write corrupt");
    let loaded = store.load();
    assert_eq!(loaded.config, FetchScheduleConfig::default());
    assert!(loaded.recovered());
    assert!(matches!(loaded.issue, Some(ConfigLoadIssue::Corrupt(_))));

    // 语义非法（interval = 0）同样回退默认。
    fs::write(
        store.config_path(),
        br#"{"version":1,"global":{"enabled":true,"interval":0,"auto_prune":false,"remotes":[]},"repos":{}}"#,
    )
    .expect("write zero interval");
    let loaded = store.load();
    assert_eq!(loaded.config, FetchScheduleConfig::default());
    assert!(matches!(loaded.issue, Some(ConfigLoadIssue::Corrupt(_))));
}

#[test]
fn unsupported_version_falls_back_to_defaults() {
    let root = TempRoot::new("config-version");
    let store = ScheduleStore::new(root.join("state"));
    fs::create_dir_all(store.state_dir()).expect("create state dir");
    fs::write(
        store.config_path(),
        br#"{"version":99,"global":{"enabled":false,"interval":300,"auto_prune":true,"remotes":[]},"repos":{}}"#,
    )
    .expect("write version 99");
    let loaded = store.load();
    assert_eq!(loaded.config, FetchScheduleConfig::default());
    assert!(loaded.recovered());
    assert_eq!(loaded.issue, Some(ConfigLoadIssue::UnsupportedVersion(99)));
}

#[test]
fn repo_overrides_merge_with_global_defaults() {
    let mut config = FetchScheduleConfig::default();
    config.global.enabled = true;
    config.global.interval = Interval::MIN_30;
    config.global.auto_prune = false;
    config.global.remotes = vec!["origin".into()];

    let disabled = Path::new("/tmp/repo-disabled");
    let custom = Path::new("/tmp/repo-custom");
    let remotes = Path::new("/tmp/repo-remotes");
    let plain = Path::new("/tmp/repo-plain");

    config.set_repo_override(
        disabled,
        RepoOverride {
            enabled: Some(false),
            ..RepoOverride::default()
        },
    );
    config.set_repo_override(
        custom,
        RepoOverride {
            interval: Some(Interval::from_seconds(45).expect("interval")),
            auto_prune: Some(true),
            ..RepoOverride::default()
        },
    );
    config.set_repo_override(
        remotes,
        RepoOverride {
            remotes: Some(vec!["upstream".into()]),
            ..RepoOverride::default()
        },
    );

    let resolved_disabled = config.resolve(disabled);
    assert!(!resolved_disabled.enabled);
    assert_eq!(resolved_disabled.interval, Interval::MIN_30);
    assert_eq!(resolved_disabled.remotes, vec!["origin".to_string()]);

    let resolved_custom = config.resolve(custom);
    assert!(resolved_custom.enabled);
    assert_eq!(resolved_custom.interval.seconds(), 45);
    assert!(resolved_custom.auto_prune);
    assert_eq!(resolved_custom.remotes, vec!["origin".to_string()]);

    assert_eq!(
        config.resolve(remotes).remotes,
        vec!["upstream".to_string()]
    );
    let resolved_plain = config.resolve(plain);
    assert!(resolved_plain.enabled);
    assert_eq!(resolved_plain.interval, Interval::MIN_30);
    assert!(!resolved_plain.auto_prune);
    assert_eq!(resolved_plain.remotes, vec!["origin".to_string()]);

    // 全局禁用压过仓库级启用。
    config.global.enabled = false;
    config.set_repo_override(
        plain,
        RepoOverride {
            enabled: Some(true),
            ..RepoOverride::default()
        },
    );
    assert!(!config.resolve(plain).enabled);

    // 清空覆盖后回归全局。
    config.global.enabled = true;
    assert!(config.clear_repo_override(disabled).is_some());
    assert!(config.resolve(disabled).enabled);
    // 空覆盖等价于删除。
    assert!(
        config
            .set_repo_override(plain, RepoOverride::default())
            .is_some()
    );
    assert!(
        !config
            .repos
            .contains_key(&sync_scheduler::config::repo_key(plain))
    );
}

#[test]
fn status_file_roundtrip_is_redacted() {
    let root = TempRoot::new("status-roundtrip");
    let store = ScheduleStore::new(root.join("state"));
    assert!(store.load_status().expect("missing status ok").is_none());

    let statuses = vec![
        FetchStatus {
            repo: root.join("repo-a"),
            gitdir: root.join("repo-a").join(".git"),
            last_attempt_at: Some(1_000),
            last_success_at: Some(1_000),
            outcome: Some(FetchOutcome::Updated),
            next_due: Some(901_000),
            consecutive_failures: 0,
        },
        FetchStatus {
            repo: root.join("repo-b"),
            gitdir: root.join("repo-b").join(".git"),
            last_attempt_at: Some(2_000),
            last_success_at: None,
            outcome: Some(FetchOutcome::Skipped(SkipReason::NoRemote)),
            next_due: Some(902_000),
            consecutive_failures: 0,
        },
        FetchStatus {
            repo: root.join("repo-c"),
            gitdir: root.join("repo-c").join(".git"),
            last_attempt_at: Some(3_000),
            last_success_at: Some(1_000),
            outcome: Some(FetchOutcome::Failed(FailureReason::network(
                "fatal: unable to access 'https://alice:hunter2@example.com/r.git': Failed to connect",
            ))),
            next_due: Some(33_000),
            consecutive_failures: 1,
        },
    ];
    store
        .save_status(&statuses, Some(3_000))
        .expect("save status");
    let raw = fs::read_to_string(store.status_path()).expect("read status json");
    assert!(
        !raw.contains("hunter2"),
        "credential leaked into status json: {raw}"
    );
    assert!(
        !raw.contains("alice:"),
        "username leaked into status json: {raw}"
    );
    assert!(raw.contains("***@example.com"), "{raw}");

    let loaded = store
        .load_status()
        .expect("load status")
        .expect("status file exists");
    assert_eq!(loaded.version, sync_scheduler::status::STATUS_VERSION);
    assert_eq!(loaded.saved_at_ms, Some(3_000));
    assert_eq!(loaded.repos[0].outcome, Some(FetchOutcome::Updated));
    assert_eq!(
        loaded.repos[1].outcome,
        Some(FetchOutcome::Skipped(SkipReason::NoRemote))
    );
    match loaded.repos[2].outcome.as_ref().expect("outcome") {
        FetchOutcome::Failed(reason) => {
            assert_eq!(reason.kind(), FailureKind::Network);
            assert!(!reason.message().unwrap_or("").contains("hunter2"));
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}
