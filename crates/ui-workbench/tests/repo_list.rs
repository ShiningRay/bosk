//! 仓库列表面板核心测试（issue #87）：真实目録 + fixture 仓库组扫描、
//! ScanCache 落盘 / 重载、过滤 / 分组 / 排序、watcher 2s 防抖增量重扫、
//! 状态刷新合并限频与强制刷新。

mod repo_list_support;

use std::fs;
use std::time::{Duration, Instant};

use repo_list_support::{
    Fixture, TempDir, find_entry, init_repo, remove_tree, same_path, wait_hub_repos, wait_until,
};
use ui_workbench::{
    RemoveRepoOutcome, RepoListOptions, RepoListRow, RepoSort, RepoStatusPhase, RootScanPhase,
    StatusRefreshGate, WORKSPACES_FILE_NAME, WorkspaceHub, WorkspaceHubConfig, WorkspaceStore,
    build_repo_projection, workspace_cache_path,
};
use workspace_scan::{DEFAULT_RESCAN_DEBOUNCE, RepoKind, ScanCache};

// ---------------------------------------------------------------------------
// 1) 真实 fixture 仓库组：显示 / 关联 / 缓存 / 持久化 / 过滤分组排序
// ---------------------------------------------------------------------------

#[test]
fn hub_scans_real_fixture_shows_status_submodules_worktrees_and_cache() {
    let fixture = Fixture::new("fixture");
    let config = fixture.config();
    let hub = WorkspaceHub::with_config(fixture.state_dir.clone(), config.clone());

    assert!(
        hub.add_root(&fixture.ws).expect("add workspace root"),
        "首次添加应成功"
    );
    assert!(
        !hub.add_root(&fixture.ws).expect("duplicate add"),
        "重复添加同一根应返回 false"
    );

    let snapshot = wait_hub_repos(&hub, fixture.expected_repo_count(), Duration::from_secs(30));
    assert_eq!(snapshot.roots.len(), 1);
    let root = &snapshot.roots[0];
    assert_eq!(root.phase, RootScanPhase::Ready);
    assert!(!root.from_cache, "首次扫描后来自真实扫描而非缓存");
    assert_eq!(root.repo_count, 5);
    assert_eq!(root.worktree_count, 1);
    let stats = root.stats.as_ref().expect("scan stats");
    assert!(stats.bare_skipped >= 1, "bare 默认排除：{stats:?}");
    assert!(stats.dirs_pruned >= 1, "node_modules 应被剪枝：{stats:?}");
    assert!(root.last_scan_ms.is_some());
    assert!(!root.watch_active, "测试配置关闭 watcher");

    let entries = snapshot.entries();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    for expected in ["alpha", "beta", "gamma", "main", "main-wt"] {
        assert!(names.contains(&expected), "缺少仓库 {expected}：{names:?}");
    }
    for absent in ["sub", "bare.git", "pruned-repo", "inner-repo"] {
        assert!(
            !names.contains(&absent),
            "不应进入主列表：{absent}；实际 {names:?}"
        );
    }

    // alpha：真实 upstream ahead/behind + dirty 工作区。
    let alpha = find_entry(&entries, "alpha");
    assert_eq!(alpha.kind, RepoKind::Repo);
    assert_eq!(alpha.rel_path_display, "alpha");
    assert_eq!(alpha.group_dir, "");
    assert_eq!(alpha.status.phase, RepoStatusPhase::Ready);
    assert_eq!(alpha.status.branch.as_deref(), Some("main"));
    assert!(!alpha.status.detached);
    assert_eq!(alpha.status.ahead, Some(1), "本地领先 1 个提交");
    assert_eq!(alpha.status.behind, Some(1), "落后远端 1 个提交");
    assert_eq!(alpha.status.dirty, Some(2), "modified + untracked");
    assert!(alpha.accessible_label().contains("ahead 1 behind 1"));
    assert!(alpha.accessible_label().contains("dirty 2"));

    // beta：apps/ 子目录 + feature/x 分支。
    let beta = find_entry(&entries, "beta");
    assert_eq!(beta.rel_path_display, "apps/beta");
    assert_eq!(beta.group_dir, "apps");
    assert_eq!(beta.status.branch.as_deref(), Some("feature/x"));
    assert_eq!(beta.status.dirty, Some(0));
    assert_eq!(beta.status.ahead, None, "无 remote 仓库不显示 ahead/behind");

    // gamma：嵌套目录。
    let gamma = find_entry(&entries, "gamma");
    assert_eq!(gamma.rel_path_display, "group/deep/gamma");
    assert_eq!(gamma.group_dir, "group/deep");
    assert_eq!(gamma.status.branch.as_deref(), Some("main"));

    // main：submodule 关联（不进主列表但行内展示）。
    let main = find_entry(&entries, "main");
    assert_eq!(main.submodules, vec!["libs/sub".to_string()]);
    assert!(main.accessible_label().contains("submodules libs/sub"));
    assert!(
        fixture.main.join("libs/sub/.git").is_file(),
        "夹具真实存在 submodule .git 文件"
    );

    // main-wt：linked worktree 标注与主仓关联。
    let wt = find_entry(&entries, "main-wt");
    assert_eq!(wt.kind, RepoKind::Worktree);
    assert!(
        same_path(
            wt.worktree_of.as_deref().expect("worktree main"),
            &fixture.main
        ),
        "worktree_of 应指向 main 主仓"
    );
    assert_eq!(wt.status.branch.as_deref(), Some("wt-branch"));
    assert!(wt.accessible_label().contains("worktree"));

    // ScanCache 已写盘且与扫描配置 / 根匹配。
    let cache_path = workspace_cache_path(&fixture.state_dir, &fixture.ws);
    assert!(cache_path.is_file(), "缓存文件应存在：{cache_path:?}");
    let cache = ScanCache::load(&cache_path).expect("load scan cache");
    assert!(cache.is_valid_for(&fixture.ws, &config.scan_config));
    assert_eq!(cache.repos.len(), 5);
    assert!(cache.timestamp_unix_secs > 0);

    // workspaces.json 持久化根列表。
    assert!(fixture.state_dir.join(WORKSPACES_FILE_NAME).is_file());
    let store = WorkspaceStore::load(&fixture.state_dir).expect("load workspaces.json");
    assert_eq!(store.roots.len(), 1);
    assert!(same_path(&store.roots[0], &fixture.ws));
    assert!(store.excluded.is_empty());

    // 过滤（名称 / 路径，大小写不敏感）。
    let by_name = build_repo_projection(
        &entries,
        &RepoListOptions {
            query: "GAMMA".to_string(),
            ..RepoListOptions::default()
        },
    );
    assert_eq!(by_name.matched_repos, 1);
    assert_eq!(by_name.total_repos, 5);
    assert!(matches!(&by_name.rows[0], RepoListRow::Repo(e) if e.name == "gamma"));
    let by_path = build_repo_projection(
        &entries,
        &RepoListOptions {
            query: "apps/".to_string(),
            ..RepoListOptions::default()
        },
    );
    assert_eq!(by_path.matched_repos, 1);
    assert!(matches!(&by_path.rows[0], RepoListRow::Repo(e) if e.name == "beta"));
    let by_name_path = build_repo_projection(
        &entries,
        &RepoListOptions {
            query: "group/deep".to_string(),
            ..RepoListOptions::default()
        },
    );
    assert_eq!(by_name_path.matched_repos, 1);
    assert!(matches!(&by_name_path.rows[0], RepoListRow::Repo(e) if e.name == "gamma"));

    // 按目录分组。
    let grouped = build_repo_projection(
        &entries,
        &RepoListOptions {
            group_by_dir: true,
            sort: RepoSort::Name,
            ..RepoListOptions::default()
        },
    );
    assert_eq!(grouped.group_count, 3);
    assert_eq!(grouped.rows.len(), 8, "3 个分组头 + 5 个仓库行");
    let groups: Vec<(String, usize)> = grouped
        .rows
        .iter()
        .filter_map(|row| match row {
            RepoListRow::Group(group) => Some((group.label.clone(), group.count)),
            _ => None,
        })
        .collect();
    assert_eq!(
        groups,
        vec![
            ("ws".to_string(), 3),
            ("ws/apps".to_string(), 1),
            ("ws/group/deep".to_string(), 1),
        ]
    );
    let grouped_names: Vec<&str> = grouped
        .rows
        .iter()
        .filter_map(|row| match row {
            RepoListRow::Repo(entry) => Some(entry.name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        grouped_names,
        vec!["alpha", "main", "main-wt", "beta", "gamma"]
    );

    // 排序：名称 / 路径 / 状态。
    let sorted = |sort: RepoSort| -> Vec<String> {
        build_repo_projection(
            &entries,
            &RepoListOptions {
                sort,
                ..RepoListOptions::default()
            },
        )
        .rows
        .iter()
        .filter_map(|row| match row {
            RepoListRow::Repo(entry) => Some(entry.name.clone()),
            _ => None,
        })
        .collect()
    };
    assert_eq!(
        sorted(RepoSort::Name),
        vec!["alpha", "beta", "gamma", "main", "main-wt"]
    );
    assert_eq!(
        sorted(RepoSort::Path),
        vec!["alpha", "beta", "gamma", "main", "main-wt"]
    );
    assert_eq!(
        sorted(RepoSort::Status).first().map(String::as_str),
        Some("alpha"),
        "dirty 最多的 alpha 排最前"
    );

    // 重开 hub：从 ScanCache 立即恢复（from_cache），不启动扫描线程也能读到。
    let restored_config = WorkspaceHubConfig {
        watch_enabled: false,
        status_enabled: false,
        ..config.clone()
    };
    let restored = WorkspaceHub::with_config(fixture.state_dir.clone(), restored_config);
    let cached_snapshot = restored.snapshot();
    assert_eq!(cached_snapshot.repos.len(), 5, "构造时已读缓存");
    assert_eq!(cached_snapshot.roots.len(), 1);
    assert!(cached_snapshot.roots[0].from_cache);
    assert_eq!(cached_snapshot.roots[0].phase, RootScanPhase::Ready);
    let restored_names: Vec<String> = cached_snapshot
        .entries()
        .iter()
        .map(|entry| entry.name.clone())
        .collect();
    assert!(restored_names.contains(&"alpha".to_string()));
    assert!(
        cached_snapshot
            .repos
            .iter()
            .all(|repo| { repo.status.phase == RepoStatusPhase::Disabled })
    );

    drop(restored);
    drop(hub);
}

// ---------------------------------------------------------------------------
// 2) watcher 2s 防抖增量重扫：新增 / 删除仓库后列表与缓存更新
// ---------------------------------------------------------------------------

#[test]
fn watcher_rescan_updates_repo_list_and_cache_after_add_and_remove() {
    assert_eq!(
        DEFAULT_RESCAN_DEBOUNCE,
        Duration::from_secs(2),
        "workspace-scan 默认防抖窗口为 2s"
    );
    let temp = TempDir::new("watch");
    let root = temp.join("ws");
    fs::create_dir_all(&root).expect("ws");
    let one = root.join("one");
    init_repo(&one);
    let state_dir = temp.join("state");
    let config = WorkspaceHubConfig {
        watch_enabled: true,
        rescan_debounce: DEFAULT_RESCAN_DEBOUNCE,
        status_refresh_min_interval: Duration::from_millis(100),
        ..WorkspaceHubConfig::default()
    };
    assert_eq!(config.rescan_debounce, Duration::from_secs(2));
    let hub = WorkspaceHub::with_config(state_dir.clone(), config);
    assert!(hub.add_root(&root).expect("add root"));
    wait_hub_repos(&hub, 1, Duration::from_secs(25));
    assert!(hub.root_watch_active(&root), "根目录 watcher 应已启动");

    // 新增仓库 two：watcher 批次 → RescanDebouncer 2s → rescan。
    let started_add = Instant::now();
    let two = root.join("two");
    init_repo(&two);
    wait_until("watcher adds repo two", Duration::from_secs(30), || {
        let snap = hub.snapshot();
        !snap.scanning
            && snap.repos.len() == 2
            && snap.repos.iter().any(|repo| repo.repo.name == "two")
    });
    let add_elapsed = started_add.elapsed();
    wait_hub_repos(&hub, 2, Duration::from_secs(20));
    assert!(
        add_elapsed >= Duration::from_millis(1800),
        "2s 防抖应生效（实测 {add_elapsed:?}）"
    );
    let snap = hub.snapshot();
    let root_snap = &snap.roots[0];
    let diff = root_snap.last_diff.expect("新增后应记录 ScanDiff 摘要");
    assert_eq!(diff.added, 1, "diff: {diff:?}");
    assert_eq!(diff.removed, 0);
    let cache_path = workspace_cache_path(&state_dir, &root);
    wait_until("cache has 2 repos", Duration::from_secs(5), || {
        ScanCache::load(&cache_path)
            .map(|cache| cache.repos.len() == 2)
            .unwrap_or(false)
    });

    // 删除仓库 one：增量重扫后从列表与缓存消失。
    remove_tree(&one).expect("remove repo one");
    wait_until("watcher removes repo one", Duration::from_secs(30), || {
        let snap = hub.snapshot();
        !snap.scanning
            && snap.repos.len() == 1
            && snap.repos.iter().all(|repo| repo.repo.name == "two")
    });
    wait_hub_repos(&hub, 1, Duration::from_secs(20));
    let snap = hub.snapshot();
    let diff = snap.roots[0].last_diff.expect("删除后 diff 摘要");
    assert_eq!(diff.removed, 1, "diff: {diff:?}");
    assert_eq!(diff.added, 0);
    wait_until("cache has 1 repo", Duration::from_secs(5), || {
        ScanCache::load(&cache_path)
            .map(|cache| cache.repos.len() == 1)
            .unwrap_or(false)
    });
    drop(hub);
}

// ---------------------------------------------------------------------------
// 3) 状态刷新合并限频 + 强制刷新绕过限频
// ---------------------------------------------------------------------------

#[test]
fn status_refresh_coalesces_auto_requests_and_force_bypasses_interval() {
    let temp = TempDir::new("status-gate");
    let root = temp.join("ws");
    let solo = root.join("solo");
    init_repo(&solo);
    let state_dir = temp.join("state");
    let config = WorkspaceHubConfig {
        watch_enabled: false,
        status_enabled: true,
        status_refresh_min_interval: Duration::from_millis(700),
        ..WorkspaceHubConfig::default()
    };
    let hub = WorkspaceHub::with_config(state_dir, config);
    assert!(hub.add_root(&root).expect("add root"));
    wait_hub_repos(&hub, 1, Duration::from_secs(20));
    let starts_initial = hub.status_refresh_starts();
    assert_eq!(starts_initial, 1, "首扫触发一次状态加载");

    // 强制刷新一次并把限频起点刷新为“刚发生”。
    hub.request_status_refresh(Some(vec![solo.clone()]), true);
    wait_until("forced refresh done", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        hub.status_refresh_starts() == starts_initial + 1
            && !snap.status_running
            && snap.statuses_pending == 0
    });
    let base_starts = hub.status_refresh_starts();
    let dirty_of = |hub: &WorkspaceHub| -> Option<u32> {
        hub.snapshot()
            .repos
            .iter()
            .find(|repo| repo.repo.name == "solo")
            .and_then(|repo| repo.status.dirty)
    };
    assert_eq!(dirty_of(&hub), Some(0));

    // 限频窗口内连续两次自动刷新请求：不立即启动，合并为窗口后的一次启动。
    fs::write(solo.join("dirty-one.txt"), "one\n").expect("write dirty file");
    hub.request_status_refresh(Some(vec![solo.clone()]), false);
    hub.request_status_refresh(Some(vec![solo.clone()]), false);
    assert_eq!(
        hub.status_refresh_starts(),
        base_starts,
        "两次自动请求在限频窗口内应合并延后，不立即启动"
    );
    wait_until(
        "coalesced refresh runs once",
        Duration::from_secs(10),
        || {
            let snap = hub.snapshot();
            !snap.status_running && snap.statuses_pending == 0 && dirty_of(&hub) == Some(1)
        },
    );
    assert_eq!(
        hub.status_refresh_starts(),
        base_starts + 1,
        "合并后的两次请求只触发一次状态刷新"
    );

    // 再次写入文件，仅发起非强制请求：立即观察不到启动（限频仍生效）。
    fs::write(solo.join("dirty-two.txt"), "two\n").expect("write dirty file 2");
    hub.request_status_refresh(Some(vec![solo.clone()]), false);
    assert_eq!(
        hub.status_refresh_starts(),
        base_starts + 1,
        "自动请求落在限频窗口内不立即启动"
    );
    // 强制刷新绕过限频：立即启动并更新 dirty 计数。
    hub.request_status_refresh(Some(vec![solo.clone()]), true);
    wait_until(
        "forced refresh bypasses interval",
        Duration::from_secs(10),
        || {
            let snap = hub.snapshot();
            !snap.status_running && snap.statuses_pending == 0 && dirty_of(&hub) == Some(2)
        },
    );
    assert_eq!(
        hub.status_refresh_starts(),
        base_starts + 2,
        "强制刷新立即启动并覆盖前面的自动待执行请求"
    );
}

// ---------------------------------------------------------------------------
// 4) 从 Workspace 移除：仓库排除持久化 + 根自身是仓库时移除整个根
// ---------------------------------------------------------------------------

#[test]
fn remove_repo_excludes_persistently_and_removes_root_when_repo_is_root() {
    let temp = TempDir::new("remove");
    let root = temp.join("ws");
    let one = root.join("one");
    init_repo(&one);
    let state_dir = temp.join("state");
    let config = WorkspaceHubConfig {
        watch_enabled: false,
        status_enabled: false,
        ..WorkspaceHubConfig::default()
    };
    let hub = WorkspaceHub::with_config(state_dir.clone(), config.clone());
    assert!(hub.add_root(&root).expect("add root"));
    wait_hub_repos(&hub, 1, Duration::from_secs(20));

    assert_eq!(hub.remove_repo(&one), RemoveRepoOutcome::Excluded);
    let snap = hub.snapshot();
    assert!(snap.repos.is_empty(), "被移除仓库立即从列表快照消失");
    assert_eq!(snap.excluded_count, 1);
    let store = WorkspaceStore::load(&state_dir).expect("store");
    assert!(store.is_excluded(&one));
    assert_eq!(store.roots.len(), 1, "排除单个仓库不移除整个根");
    assert!(one.is_dir(), "不删除磁盘目录");

    // 重开 hub：排除项持久化且缓存报告中的该仓库仍被过滤。
    let reopened = WorkspaceHub::with_config(state_dir.clone(), config.clone());
    let restored = reopened.snapshot();
    assert_eq!(restored.roots.len(), 1, "缓存报告仍加载");
    assert!(restored.repos.is_empty(), "重开后排除仓库仍不显示");
    drop(reopened);
    drop(hub);

    // Workspace 根自身是仓库：右键移除应移除整个根。
    let temp2 = TempDir::new("remove-root");
    let repo_root = temp2.join("solo-root");
    init_repo(&repo_root);
    let state2 = temp2.join("state");
    let hub2 = WorkspaceHub::with_config(state2.clone(), config);
    assert!(hub2.add_root(&repo_root).expect("add repo as root"));
    wait_hub_repos(&hub2, 1, Duration::from_secs(20));
    assert_eq!(hub2.remove_repo(&repo_root), RemoveRepoOutcome::RemovedRoot);
    let snap = hub2.snapshot();
    assert!(snap.roots.is_empty(), "移除根后不再有 Workspace 根");
    assert!(snap.repos.is_empty());
    let store2 = WorkspaceStore::load(&state2).expect("store2");
    assert!(store2.roots.is_empty(), "根列表持久化移除");
}

// ---------------------------------------------------------------------------
// 5) 纯模型：10k 行过滤 / 分组性能与默认常量
// ---------------------------------------------------------------------------

#[test]
fn ten_thousand_rows_filter_group_sort_stays_fast() {
    use ui_workbench::{
        REPO_LIST_ROW_HEIGHT, RepoEntry, RepoStatusInfo, RepoStatusPhase,
        STATUS_REFRESH_MIN_INTERVAL, display_path,
    };
    let entries: Vec<RepoEntry> = (0..10_000)
        .map(|ix| {
            let rel = format!("group-{:02}/repo-{ix:05}", ix % 100);
            let root = std::path::PathBuf::from("/ws");
            RepoEntry {
                path: root.join(&rel),
                rel_path: std::path::PathBuf::from(&rel),
                rel_path_display: display_path(std::path::Path::new(&rel)),
                name: format!("repo-{ix:05}"),
                kind: RepoKind::Repo,
                is_bare: false,
                worktree_of: None,
                workspace_root: root,
                workspace_name: "ws".to_string(),
                group_dir: format!("group-{:02}", ix % 100),
                submodules: Vec::new(),
                status: RepoStatusInfo {
                    phase: RepoStatusPhase::Ready,
                    branch: Some("main".to_string()),
                    dirty: Some((ix % 7) as u32),
                    ahead: Some(0),
                    behind: Some(0),
                    ..RepoStatusInfo::default()
                },
            }
        })
        .collect();

    let started = Instant::now();
    let filtered = build_repo_projection(
        &entries,
        &RepoListOptions {
            query: "repo-0999".to_string(),
            group_by_dir: true,
            sort: RepoSort::Status,
        },
    );
    let filter_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(filtered.matched_repos, 10, "repo-0999x 共 10 条");
    assert_eq!(filtered.group_count, 10);
    assert!(
        filter_ms < 250.0,
        "10k 行过滤分组应快，实测 {filter_ms:.2}ms"
    );

    let started = Instant::now();
    let grouped = build_repo_projection(
        &entries,
        &RepoListOptions {
            group_by_dir: true,
            sort: RepoSort::Name,
            ..RepoListOptions::default()
        },
    );
    let group_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(grouped.rows.len(), 10_100, "100 分组头 + 10k 行");
    assert_eq!(grouped.group_count, 100);
    assert!(group_ms < 500.0, "10k 行分组应快，实测 {group_ms:.2}ms");
    eprintln!(
        "REPOLIST_MODEL_BENCH rows=10000 groups=100 filter_ms={filter_ms:.2} group_ms={group_ms:.2}"
    );
    assert_eq!(REPO_LIST_ROW_HEIGHT, 40.0);
    assert_eq!(STATUS_REFRESH_MIN_INTERVAL, Duration::from_secs(1));
    let gate = StatusRefreshGate::new(STATUS_REFRESH_MIN_INTERVAL);
    assert_eq!(gate.min_interval(), Duration::from_secs(1));
}
