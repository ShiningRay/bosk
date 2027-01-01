mod common;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use common::{TempWorkspace, same_path};
use workspace_scan::{
    CACHE_VERSION, DEFAULT_RESCAN_DEBOUNCE, RepoKind, RescanDebouncer, ScanCache, ScanConfig,
    ScanError, WorkspaceScanner,
};

fn config() -> ScanConfig {
    // 刻意与 default_concurrency() 不同：4 核机器（如 ubuntu-latest runner）
    // 的默认并发就是 4，否则会与 ScanConfig::default() 相等，导致下方
    //「配置不匹配使缓存失效」断言在 4 核机器上失败。
    let default_concurrency = workspace_scan::default_concurrency();
    let concurrency = if default_concurrency == 4 { 3 } else { 4 };
    ScanConfig {
        concurrency,
        ..ScanConfig::default()
    }
}

#[test]
fn cache_roundtrip_saves_version_timestamp_and_reports() {
    let ws = TempWorkspace::new("cache");
    ws.mk_git_dir_repo("a");
    ws.mk_git_dir_repo("b");
    let cfg = config();
    let scanner = WorkspaceScanner::new(cfg.clone());
    let report = scanner.scan(&ws.root).unwrap();

    let cache = ScanCache::now(&report, &cfg);
    assert_eq!(cache.version, CACHE_VERSION);
    assert!(cache.timestamp_unix_secs > 0);
    let path = ws.path("state/scan-cache.json");
    cache.save(&path).unwrap();
    let loaded = ScanCache::load(&path).unwrap();
    assert_eq!(loaded, cache);
    assert_eq!(loaded.to_report(), report);
    assert!(loaded.is_valid_for(&ws.root, &cfg));
    assert!(!loaded.is_valid_for(&ws.root, &ScanConfig::default()));
    assert_eq!(loaded.repo_keys().len(), 2);

    // 配置不匹配时 load_if_valid 返回 None。
    let other_cfg = ScanConfig {
        include_bare: true,
        ..cfg.clone()
    };
    assert!(
        ScanCache::load_if_valid(&path, &ws.root, &other_cfg)
            .unwrap()
            .is_none()
    );
    assert!(
        ScanCache::load_if_valid(&path, &ws.root, &cfg)
            .unwrap()
            .is_some()
    );

    // 版本不兼容。
    let mut json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    json["version"] = serde_json::json!(CACHE_VERSION + 1);
    let bad_version_path = ws.path("state/bad-version.json");
    fs::write(&bad_version_path, serde_json::to_vec(&json).unwrap()).unwrap();
    assert!(matches!(
        ScanCache::load(&bad_version_path),
        Err(ScanError::UnsupportedCacheVersion { .. })
    ));

    // 损坏 JSON。
    let corrupt_path = ws.path("state/corrupt.json");
    fs::write(&corrupt_path, "{not json").unwrap();
    assert!(matches!(
        ScanCache::load(&corrupt_path),
        Err(ScanError::CacheParse { .. })
    ));
}

#[test]
fn incremental_rescan_tracks_added_removed_and_changed_repos() {
    let ws = TempWorkspace::new("incremental");
    ws.mk_git_dir_repo("a");
    ws.mk_git_dir_repo("b");
    let scanner = WorkspaceScanner::new(config());
    let first = scanner.scan(&ws.root).unwrap();
    assert_eq!(first.repos.len(), 2);

    // 增加 c、删除 b。
    ws.mk_git_dir_repo("c");
    fs::remove_dir_all(ws.path("b")).unwrap();
    let second = scanner.rescan(&ws.root, &first).unwrap();
    let added: Vec<String> = second
        .diff
        .added
        .iter()
        .map(|repo| repo.name.clone())
        .collect();
    let removed: Vec<String> = second
        .diff
        .removed
        .iter()
        .map(|repo| repo.name.clone())
        .collect();
    assert_eq!(added, vec!["c".to_string()]);
    assert_eq!(removed, vec!["b".to_string()]);
    assert!(second.diff.changed.is_empty());
    assert!(second.diff.groups_changed);
    assert_eq!(
        second
            .report
            .repos
            .iter()
            .map(|repo| repo.name.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "c"]
    );
    assert!(
        second
            .report
            .groups
            .iter()
            .any(|group| same_path(&group.main, &ws.path("a")))
    );
    assert!(
        second
            .report
            .groups
            .iter()
            .all(|group| !same_path(&group.main, &ws.path("b")))
    );

    // 改：把 a 从普通仓库改为指向 m 的 linked worktree，并新增主仓 m。
    fs::remove_dir_all(ws.path("a").join(".git")).unwrap();
    ws.write("a/.git", "gitdir: ../m/.git/worktrees/a\n");
    ws.mk_git_dir_repo("m");
    let third = scanner.rescan(&ws.root, &second.report).unwrap();
    assert_eq!(third.diff.added.len(), 1);
    assert_eq!(third.diff.added[0].name, "m");
    assert!(third.diff.removed.is_empty());
    assert_eq!(third.diff.changed.len(), 1);
    let change = &third.diff.changed[0];
    assert_eq!(change.before.kind, RepoKind::Repo);
    assert_eq!(change.after.kind, RepoKind::Worktree);
    assert!(same_path(
        change.after.worktree_of.as_deref().unwrap(),
        &ws.path("m")
    ));
    let group_m = third
        .report
        .groups
        .iter()
        .find(|group| same_path(&group.main, &ws.path("m")))
        .unwrap();
    assert_eq!(group_m.worktrees.len(), 1);
    assert!(same_path(&group_m.worktrees[0], &ws.path("a")));
    // 旧 a 主仓组已消失。
    assert!(
        third
            .report
            .groups
            .iter()
            .all(|group| !same_path(&group.main, &ws.path("a")))
    );

    // 无变化重扫：diff 为空。
    let fourth = scanner.rescan(&ws.root, &third.report).unwrap();
    assert!(fourth.diff.is_empty());
}

#[test]
fn debouncer_defaults_to_two_seconds_and_coalesces_events() {
    assert_eq!(DEFAULT_RESCAN_DEBOUNCE, Duration::from_secs(2));
    let mut debouncer = RescanDebouncer::default();
    assert_eq!(debouncer.window(), Duration::from_secs(2));
    let t0 = Instant::now();
    debouncer.record_event(Path::new("x/a"), t0);
    assert!(debouncer.is_pending());
    assert_eq!(debouncer.pending_path_count(), 1);
    assert!(
        debouncer
            .poll_due(t0 + Duration::from_millis(1999))
            .is_none()
    );
    let due = debouncer
        .poll_due(t0 + Duration::from_secs(2))
        .expect("due at 2s");
    assert_eq!(due, vec![std::path::PathBuf::from("x/a")]);
    assert!(!debouncer.is_pending());
    assert!(debouncer.poll_due(t0 + Duration::from_secs(3)).is_none());

    // 尾沿防抖：后续事件推后截止时间；路径合并去重。
    debouncer.record_event(Path::new("x/a"), t0);
    debouncer.record_event(Path::new("x/b"), t0 + Duration::from_millis(1000));
    debouncer.record_event(Path::new("x/a"), t0 + Duration::from_millis(1500));
    assert_eq!(debouncer.pending_event_count(), 3);
    assert!(
        debouncer
            .poll_due(t0 + Duration::from_millis(2500))
            .is_none()
    );
    let due = debouncer
        .poll_due(t0 + Duration::from_millis(3500))
        .expect("due 2s after last event");
    assert_eq!(
        due,
        vec![
            std::path::PathBuf::from("x/a"),
            std::path::PathBuf::from("x/b")
        ]
    );
    assert_eq!(debouncer.pending_event_count(), 0);
}

#[test]
fn external_watcher_entry_point_rescans_after_debounce() {
    let ws = TempWorkspace::new("watcher-entry");
    ws.mk_git_dir_repo("one");
    let scanner = WorkspaceScanner::new(ScanConfig {
        concurrency: 2,
        ..ScanConfig::default()
    });
    let initial = scanner.scan(&ws.root).unwrap();
    let mut debouncer = RescanDebouncer::new(Duration::from_millis(10));
    let t0 = Instant::now();
    ws.mk_git_dir_repo("two");
    debouncer.record_event(ws.path("two"), t0);
    assert!(debouncer.poll_due(t0).is_none());
    let paths = debouncer
        .poll_due(t0 + Duration::from_millis(10))
        .expect("debounced paths");
    assert_eq!(paths.len(), 1);
    let outcome = scanner.rescan(&ws.root, &initial).unwrap();
    assert_eq!(outcome.diff.added.len(), 1);
    assert_eq!(outcome.diff.added[0].name, "two");
}
