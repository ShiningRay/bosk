mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use common::{TempWorkspace, same_path};
use workspace_scan::{
    RepoKind, ScanConfig, WorkspaceScanner, verify_toplevel_with_git,
};

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git executable");
    assert!(
        output.status.success(),
        "git {:?} failed in {}: {}",
        args,
        cwd.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init_repo_with_commit(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.email", "fixture@example.com"]);
    git(dir, &["config", "user.name", "Fixture"]);
    fs::write(dir.join("README.md"), "fixture\n").unwrap();
    git(dir, &["add", "README.md"]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

#[test]
fn real_git_worktree_submodule_and_bare_are_classified() {
    let ws = TempWorkspace::new("real-git");
    init_repo_with_commit(&ws.path("sub-origin"));
    init_repo_with_commit(&ws.path("main"));
    git(
        &ws.path("main"),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            "../sub-origin",
            "libs/sub",
        ],
    );
    git(&ws.path("main"), &["commit", "-q", "-m", "add submodule"]);
    git(
        &ws.path("main"),
        &["worktree", "add", "-q", "../main-wt", "-b", "wt-branch"],
    );
    git(&ws.root, &["init", "--bare", "-q", "bare.git"]);

    // git 生成的 .git 文件形态断言（确认夹具真实）。
    let wt_dot_git = fs::read_to_string(ws.path("main-wt/.git")).unwrap();
    assert!(wt_dot_git.starts_with("gitdir:"));
    let sub_dot_git = fs::read_to_string(ws.path("main/libs/sub/.git")).unwrap();
    assert!(sub_dot_git.starts_with("gitdir:"));

    let scanner = WorkspaceScanner::new(ScanConfig {
        concurrency: 4,
        ..ScanConfig::default()
    });
    let report = scanner.scan(&ws.root).unwrap();
    let names: Vec<&str> = report.repos.iter().map(|repo| repo.name.as_str()).collect();
    assert!(names.contains(&"main"));
    assert!(names.contains(&"main-wt"));
    assert!(names.contains(&"sub-origin"));
    assert!(!names.contains(&"bare.git"));
    assert!(!names.contains(&"sub"));
    assert_eq!(report.stats.bare_skipped, 1);

    let worktree = report
        .repos
        .iter()
        .find(|repo| repo.name == "main-wt")
        .unwrap();
    assert_eq!(worktree.kind, RepoKind::Worktree);
    assert!(same_path(
        worktree.worktree_of.as_deref().unwrap(),
        &ws.path("main")
    ));
    let group = report
        .groups
        .iter()
        .find(|group| same_path(&group.main, &ws.path("main")))
        .unwrap();
    assert_eq!(group.worktrees.len(), 1);
    assert!(same_path(&group.worktrees[0], &ws.path("main-wt")));

    // 直接对 submodule 工作树扫描：.git 指向 main/.git/modules/...，不进仓库列表。
    let sub_report = scanner.scan(&ws.path("main/libs/sub")).unwrap();
    assert!(sub_report.repos.is_empty());
    assert_eq!(sub_report.groups.len(), 1);
    assert!(same_path(&sub_report.groups[0].main, &ws.path("main")));
    assert_eq!(sub_report.groups[0].submodules.len(), 1);
    assert!(same_path(
        &sub_report.groups[0].submodules[0],
        &ws.path("main/libs/sub")
    ));

    // bare 可配置纳入。
    let bare_report = WorkspaceScanner::new(ScanConfig {
        include_bare: true,
        concurrency: 2,
        ..ScanConfig::default()
    })
    .scan(&ws.root)
    .unwrap();
    let bare = bare_report
        .repos
        .iter()
        .find(|repo| repo.name == "bare.git")
        .expect("bare included");
    assert!(bare.is_bare);

    // 可选 git rev-parse --show-toplevel 复核 API。
    let toplevel = verify_toplevel_with_git(&ws.path("main")).unwrap();
    assert!(same_path(&toplevel, &ws.path("main")));
    let wt_toplevel = verify_toplevel_with_git(&ws.path("main-wt")).unwrap();
    assert!(same_path(&wt_toplevel, &ws.path("main-wt")));
}
