mod common;

use common::{TempWorkspace, same_path};
use workspace_scan::{
    DEFAULT_PRUNE_DIRS, RepoKind, ScanConfig, ScanError, WorkspaceScanner, parse_gitdir_contents,
    GitFileKind,
};

struct Fixture {
    ws: TempWorkspace,
}

impl Fixture {
    fn build() -> Self {
        let mut ws = TempWorkspace::new("fixture");
        // 普通仓库 + 其内部嵌套仓库（发现仓库根即停止下探，nested 不应被发现）。
        ws.mk_git_dir_repo("alpha");
        ws.mk_git_dir_repo("alpha/nested");

        // 主仓 + 相对路径 .git 文件的 linked worktree。
        ws.mk_git_dir_repo("group/main");
        ws.write(
            "group/main-wt/.git",
            "gitdir: ../main/.git/worktrees/main-wt\n",
        );

        // submodule：.git 文件指向 <主仓>/.git/modules/...（不进 repos 列表）。
        ws.mkdir("group/main/.git/modules/libs/sub");
        ws.write(
            "detached-sub/.git",
            "gitdir: ../group/main/.git/modules/libs/sub\n",
        );

        // .git 文件指向其它路径 → 归为普通仓库，保留 gitdir。
        ws.write("linkrepo/.git", "gitdir: ../elsewhere/meta\n");

        // bare 仓库（默认排除，可配置纳入）。
        ws.mk_bare_repo("bare.git");

        // 默认剪枝清单下的目录（内部都有伪仓库）。
        for name in DEFAULT_PRUNE_DIRS {
            ws.mk_git_dir_repo(&format!("noise/{name}/hidden"));
        }

        // 自定义 glob 剪枝夹具。
        ws.mk_git_dir_repo("globskip/generated/hidden");
        ws.mk_git_dir_repo("globskip/ignored_me/hidden");
        ws.mk_git_dir_repo("globskip/keep");

        // 深度上限夹具：deep/d1/d2/d3/repo 的仓库深度为 5（根=0）。
        ws.mk_git_dir_repo("deep/d1/d2/d3/repo");

        // 符号链接/junction 环：cycle/back -> 扫描根自身。
        ws.mk_git_dir_repo("cycle/actual");
        ws.link_dir(&ws.root.clone(), &ws.path("cycle/back"))
            .expect("create directory symlink/junction");

        // 畸形 .git 文件：计数后继续下探（其中 real 是合法仓库）。
        ws.write("broken/.git", "this is not a gitdir file\n");
        ws.mk_git_dir_repo("broken/real");
        Self { ws }
    }
}

fn default_config() -> ScanConfig {
    ScanConfig {
        concurrency: 4,
        ..ScanConfig::default()
    }
}

#[test]
fn scans_fixture_repo_group_with_stop_descend_pruning_and_cycles() {
    let fixture = Fixture::build();
    let scanner = WorkspaceScanner::new(default_config());
    let report = scanner.scan(&fixture.ws.root).unwrap();

    let rels: Vec<String> = report
        .repos
        .iter()
        .map(|repo| repo.rel_path.to_string_lossy().replace('\\', "/"))
        .collect();

    // 普通仓库、worktree、其它 gitdir 文件仓库、深度内的仓库、畸形 .git 下的仓库。
    for expected in [
        "alpha",
        "group/main",
        "group/main-wt",
        "linkrepo",
        "globskip/generated/hidden",
        "globskip/ignored_me/hidden",
        "globskip/keep",
        "deep/d1/d2/d3/repo",
        "cycle/actual",
        "broken/real",
    ] {
        assert!(
            rels.iter().any(|rel| rel == expected),
            "missing repo {expected}; got {rels:?}"
        );
    }
    // 嵌套仓库不得被发现（发现仓库根即停止下探）。
    assert!(report.repos.iter().all(|repo| {
        let rel = repo.rel_path.to_string_lossy().replace('\\', "/");
        rel != "alpha/nested"
    }));
    // submodule 不进仓库列表。
    assert!(report.repos.iter().all(|repo| {
        let rel = repo.rel_path.to_string_lossy().replace('\\', "/");
        rel != "detached-sub"
    }));
    // 默认剪枝目录与 bare 默认排除。
    for name in DEFAULT_PRUNE_DIRS {
        let pruned_rel = format!("noise/{name}/hidden");
        assert!(rels.iter().all(|rel| rel != &pruned_rel));
    }
    assert!(report.repos.iter().all(|repo| !repo.is_bare));
    assert!(report.repos.iter().all(|repo| repo.name != "bare.git"));
    assert_eq!(report.stats.bare_skipped, 1);
    assert!(report.stats.dirs_pruned >= DEFAULT_PRUNE_DIRS.len() as u64);
    assert!(report.stats.symlink_cycles_skipped >= 1);
    assert_eq!(report.stats.malformed_git_files, 1);
    assert_eq!(report.stats.io_errors, 0);
    assert!(report.stats.dirs_scanned > 0);

    // worktree 标记与 worktree_of。
    let worktree = report
        .repos
        .iter()
        .find(|repo| repo.rel_path == std::path::Path::new("group").join("main-wt"))
        .expect("worktree repo");
    assert_eq!(worktree.kind, RepoKind::Worktree);
    let main = report
        .repos
        .iter()
        .find(|repo| repo.rel_path == std::path::Path::new("group").join("main"))
        .expect("main repo");
    assert_eq!(main.kind, RepoKind::Repo);
    assert_eq!(main.name, "main");
    assert!(same_path(
        worktree.worktree_of.as_deref().unwrap(),
        &fixture.ws.path("group/main")
    ));
    assert!(worktree.gitdir.is_none());

    // 其它 gitdir 文件 → 普通仓库 + 保留 gitdir。
    let linkrepo = report
        .repos
        .iter()
        .find(|repo| repo.name == "linkrepo")
        .unwrap();
    assert_eq!(linkrepo.kind, RepoKind::Repo);
    assert!(linkrepo.worktree_of.is_none());
    assert!(same_path(
        linkrepo.gitdir.as_deref().unwrap(),
        &fixture.ws.path("elsewhere/meta")
    ));

    // 归组：主仓关联 worktree 与 submodule。
    let main_group = report
        .groups
        .iter()
        .find(|group| same_path(&group.main, &fixture.ws.path("group/main")))
        .expect("main repo group");
    assert_eq!(main_group.worktrees.len(), 1);
    assert!(same_path(
        &main_group.worktrees[0],
        &fixture.ws.path("group/main-wt")
    ));
    assert_eq!(main_group.submodules.len(), 1);
    assert!(same_path(
        &main_group.submodules[0],
        &fixture.ws.path("detached-sub")
    ));

    // 符号链接环没有产生重复/失控遍历；结果确定性排序。
    let mut sorted = report.repos.clone();
    sorted.sort_by(|a, b| {
        common::path_key(&a.path).cmp(&common::path_key(&b.path))
    });
    assert_eq!(report.repos, sorted);
}

#[test]
fn scan_on_repo_root_reports_relative_empty_path() {
    let fixture = Fixture::build();
    let scanner = WorkspaceScanner::new(default_config());
    let report = scanner.scan(&fixture.ws.path("alpha")).unwrap();
    assert_eq!(report.repos.len(), 1);
    let repo = &report.repos[0];
    assert!(same_path(&repo.path, &fixture.ws.path("alpha")));
    assert_eq!(repo.rel_path, std::path::PathBuf::new());
    assert_eq!(repo.kind, RepoKind::Repo);
    assert_eq!(repo.name, "alpha");
    assert_eq!(report.groups.len(), 1);
    assert!(same_path(&report.groups[0].main, &fixture.ws.path("alpha")));
}

#[test]
fn custom_prune_globs_and_depth_limit() {
    let fixture = Fixture::build();
    let config = ScanConfig {
        custom_prune_globs: vec!["**/generated".into(), "ignored_*".into()],
        max_depth: Some(4),
        concurrency: 4,
        ..ScanConfig::default()
    };
    let scanner = WorkspaceScanner::new(config);
    let report = scanner.scan(&fixture.ws.root).unwrap();
    let rels: Vec<String> = report
        .repos
        .iter()
        .map(|repo| repo.rel_path.to_string_lossy().replace('\\', "/"))
        .collect();
    assert!(!rels.iter().any(|rel| rel.contains("generated")));
    assert!(!rels.iter().any(|rel| rel.contains("ignored_me")));
    assert!(rels.iter().any(|rel| rel == "globskip/keep"));
    // deep/d1/d2/d3/repo 深度为 5 > max_depth 4，不应被发现。
    assert!(!rels.iter().any(|rel| rel.contains("deep/d1/d2/d3/repo")));
    assert!(report.stats.dirs_depth_skipped >= 1);
}

#[test]
fn bare_repos_can_be_included_by_config() {
    let fixture = Fixture::build();
    let config = ScanConfig {
        include_bare: true,
        concurrency: 2,
        ..ScanConfig::default()
    };
    let report = WorkspaceScanner::new(config)
        .scan(&fixture.ws.root)
        .unwrap();
    assert_eq!(report.stats.bare_skipped, 0);
    let bare = report
        .repos
        .iter()
        .find(|repo| repo.name == "bare.git")
        .expect("bare repo included");
    assert!(bare.is_bare);
    assert_eq!(bare.kind, RepoKind::Repo);
    assert!(
        report
            .groups
            .iter()
            .any(|group| same_path(&group.main, &fixture.ws.path("bare.git")))
    );
    // bare 仓库根即停止下探：不进入其 objects/refs。
    assert!(
        report
            .repos
            .iter()
            .all(|repo| !repo.rel_path.to_string_lossy().contains("objects"))
    );
}

#[test]
fn parallel_and_single_thread_results_match() {
    let fixture = Fixture::build();
    let single = WorkspaceScanner::new(ScanConfig {
        concurrency: 1,
        ..ScanConfig::default()
    })
    .scan(&fixture.ws.root)
    .unwrap();
    let parallel = WorkspaceScanner::new(ScanConfig {
        concurrency: 8,
        ..ScanConfig::default()
    })
    .scan(&fixture.ws.root)
    .unwrap();
    assert_eq!(single.repos, parallel.repos);
    assert_eq!(single.groups, parallel.groups);
    assert_eq!(single.stats.dirs_scanned, parallel.stats.dirs_scanned);
    assert_eq!(single.stats.dirs_pruned, parallel.stats.dirs_pruned);
    assert_eq!(
        single.stats.dirs_depth_skipped,
        parallel.stats.dirs_depth_skipped
    );
    assert_eq!(
        single.stats.symlink_cycles_skipped,
        parallel.stats.symlink_cycles_skipped
    );
    assert_eq!(single.stats.bare_skipped, parallel.stats.bare_skipped);
}

#[test]
fn root_errors_are_reported() {
    let fixture = Fixture::build();
    let scanner = WorkspaceScanner::new(ScanConfig::default());
    let missing = fixture.ws.path("does-not-exist");
    assert!(matches!(
        scanner.scan(&missing),
        Err(ScanError::RootNotFound(path)) if path == missing
    ));
    let file = fixture.ws.write("plain.txt", "x");
    assert!(matches!(
        scanner.scan(&file),
        Err(ScanError::RootNotDirectory(path)) if path == file
    ));
}

#[test]
fn gitdir_file_classification_matches_parser() {
    let main = std::path::Path::new("/ws/main");
    assert_eq!(
        parse_gitdir_contents(
            main,
            &format!("gitdir: {}\n", main.join(".git/worktrees/wt").display())
        )
        .unwrap(),
        GitFileKind::Worktree {
            main: main.to_path_buf()
        }
    );
    assert_eq!(
        parse_gitdir_contents(
            main,
            &format!("gitdir: {}\n", main.join(".git/modules/sub").display())
        )
        .unwrap(),
        GitFileKind::Submodule {
            main: main.to_path_buf()
        }
    );
    match parse_gitdir_contents(main, "gitdir: /elsewhere/x\n").unwrap() {
        GitFileKind::Other { gitdir } => assert_eq!(gitdir, std::path::PathBuf::from("/elsewhere/x")),
        other => panic!("unexpected {other:?}"),
    }
}
