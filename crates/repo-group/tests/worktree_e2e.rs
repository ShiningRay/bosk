//! Worktree 端到端测试（真实 git 临时仓库）：列表解析（locked/prunable/
//! detached/bare）、add（已有/新建分支/起点）、remove、prune、lock/unlock、
//! 分支占用冲突、跨 worktree 批量操作、RepoGroup 发现与扫描模型互转。

mod common;

use std::fs;
use std::path::Path;

use common::{TestEnv, build_submodule_group, native_text, same_path};
use repo_group::{
    GitErrorKind, GitExecutor, GitOptions, GroupError, RepoGroup, RepoGroupLock, SubmoduleState,
    WorktreeAddOptions, WorktreeInfo, WorktreeManager, for_each_worktree, gitdir_lock_key,
    run_git_across_worktrees,
};

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

fn manager_for(main: &Path) -> WorktreeManager {
    WorktreeManager::with_executor(
        main.to_path_buf(),
        GitExecutor::with_lock(RepoGroupLock::new(), GitOptions::new()),
    )
}

fn find_entry<'a>(entries: &'a [WorktreeInfo], path: &Path) -> &'a WorktreeInfo {
    entries
        .iter()
        .find(|entry| same_path(&entry.path, path))
        .unwrap_or_else(|| panic!("no worktree entry for {}", path.display()))
}

fn has_entry(entries: &[WorktreeInfo], path: &Path) -> bool {
    entries.iter().any(|entry| same_path(&entry.path, path))
}

#[test]
fn worktree_list_add_lock_occupancy_remove_prune_roundtrip() {
    let env = TestEnv::new();
    let main = env.init_repo("main");
    let first_commit = env.commit_file(&main, "root.txt", "root\n", "first");
    let head = env.commit_file(&main, "second.txt", "second\n", "second");
    let manager = manager_for(&main);

    // 初始列表：只有主 worktree。
    let entries = manager.list().expect("list initial worktrees");
    assert_eq!(entries.len(), 1);
    let main_entry = &entries[0];
    assert!(same_path(&main_entry.path, &main));
    assert_eq!(main_entry.branch.as_deref(), Some("main"));
    assert_eq!(main_entry.head.as_deref(), Some(head.as_str()));
    assert!(!main_entry.bare);
    assert!(!main_entry.detached);
    assert_eq!(main_entry.locked, None);
    assert_eq!(main_entry.prunable, None);
    assert!(!main_entry.is_locked());
    assert!(!main_entry.is_prunable());

    // add：-b 新建分支。
    let wt1 = env.path("wt-feature");
    let add_new = WorktreeAddOptions::new_branch(wt1.clone(), "feature/x");
    let expected_argv = manager.add_argv(&add_new).expect("add argv");
    let outcome = manager.add(&add_new).expect("add new branch worktree");
    assert_eq!(outcome.argv, expected_argv);
    assert!(wt1.is_dir());
    assert_eq!(env.read_file(&wt1, "root.txt").trim(), "root");

    // add：已有分支。
    env.git(&main, &["branch", "idle"]);
    let wt2 = env.path("wt-idle");
    manager
        .add(&WorktreeAddOptions::existing_branch(wt2.clone(), "idle"))
        .expect("add existing branch worktree");
    assert!(wt2.is_dir());

    // add：新建分支 + 起点。
    let wt3 = env.path("wt-old");
    manager
        .add(&WorktreeAddOptions::new_branch_from(
            wt3.clone(),
            "old-line",
            "HEAD~1",
        ))
        .expect("add new branch worktree from HEAD~1");

    let entries = manager.list().expect("list after adds");
    assert_eq!(entries.len(), 4);
    assert_eq!(find_entry(&entries, &main).branch.as_deref(), Some("main"));
    let wt1_entry = find_entry(&entries, &wt1);
    assert_eq!(wt1_entry.branch.as_deref(), Some("feature/x"));
    assert_eq!(wt1_entry.head.as_deref(), Some(head.as_str()));
    assert!(!wt1_entry.detached);
    let wt2_entry = find_entry(&entries, &wt2);
    assert_eq!(wt2_entry.branch.as_deref(), Some("idle"));
    let wt3_entry = find_entry(&entries, &wt3);
    assert_eq!(wt3_entry.branch.as_deref(), Some("old-line"));
    assert_eq!(wt3_entry.head.as_deref(), Some(first_commit.as_str()));

    // 分支占用冲突标注。
    let occupant = manager
        .branch_occupant("feature/x")
        .expect("query occupant")
        .expect("feature/x is occupied");
    assert_eq!(occupant.branch, "feature/x");
    assert!(same_path(&occupant.path, &wt1));
    assert_eq!(occupant.head.as_deref(), Some(head.as_str()));
    assert_eq!(occupant.locked, None);
    let occupants = manager.branch_occupants().expect("list occupants");
    let mut branches: Vec<&str> = occupants.iter().map(|o| o.branch.as_str()).collect();
    branches.sort_unstable();
    assert_eq!(branches, vec!["feature/x", "idle", "main", "old-line"]);
    assert_eq!(manager.branch_occupant("no-such-branch").unwrap(), None);

    // 已有分支被占用：add 预检拒绝并给出占用信息，不创建目录。
    let wt_conflict = env.path("wt-conflict");
    let conflict = manager
        .add(&WorktreeAddOptions::existing_branch(
            wt_conflict.clone(),
            "feature/x",
        ))
        .expect_err("occupied branch must be rejected");
    match &conflict {
        GroupError::BranchOccupied {
            branch,
            worktree_path,
        } => {
            assert_eq!(branch, "feature/x");
            assert!(same_path(worktree_path, &wt1));
        }
        other => panic!("expected BranchOccupied, got {other:?}"),
    }
    assert!(conflict.is_branch_occupied());
    assert!(!wt_conflict.exists());
    // 新建分支与已占用分支重名同样拒绝。
    let conflict_new = manager
        .add(&WorktreeAddOptions::new_branch(wt_conflict.clone(), "main"))
        .expect_err("new branch matching occupied main must be rejected");
    assert!(matches!(conflict_new, GroupError::BranchOccupied { .. }));
    assert!(!wt_conflict.exists());

    // lock（带 reason）/ unlock / lock（无 reason）。
    let lock_outcome = manager
        .lock(&wt1, Some("hold for review"))
        .expect("lock with reason");
    assert_eq!(
        lock_outcome.argv,
        manager.lock_argv(&wt1, Some("hold for review")).unwrap()
    );
    let entries = manager.list().expect("list after lock");
    let wt1_entry = find_entry(&entries, &wt1);
    assert_eq!(wt1_entry.locked.as_deref(), Some("hold for review"));
    assert_eq!(wt1_entry.lock_reason(), Some("hold for review"));
    assert!(wt1_entry.is_locked());
    let occupant = manager.branch_occupant("feature/x").unwrap().unwrap();
    assert_eq!(occupant.locked.as_deref(), Some("hold for review"));

    manager.unlock(&wt1).expect("unlock");
    let entries = manager.list().expect("list after unlock");
    assert_eq!(find_entry(&entries, &wt1).locked, None);

    manager.lock(&wt1, None).expect("lock without reason");
    let entries = manager.list().expect("list after lock no reason");
    let wt1_entry = find_entry(&entries, &wt1);
    assert_eq!(wt1_entry.locked.as_deref(), Some(""));
    assert!(wt1_entry.is_locked());
    manager.unlock(&wt1).expect("unlock again");

    // remove：干净的 linked worktree。
    let remove_outcome = manager.remove(&wt2).expect("remove clean worktree");
    assert_eq!(remove_outcome.argv, manager.remove_argv(&wt2).unwrap());
    assert!(!wt2.exists());
    let entries = manager.list().expect("list after remove");
    assert!(!has_entry(&entries, &wt2));

    // remove：脏 worktree 被拒绝（无 force），目录保留。
    env.write_file(&wt3, "root.txt", "dirty in worktree\n");
    let dirty_err = manager
        .remove(&wt3)
        .expect_err("dirty worktree removal must be rejected without force");
    assert_eq!(dirty_err.git_kind(), Some(GitErrorKind::Precondition));
    assert!(wt3.is_dir());
    assert!(has_entry(&manager.list().unwrap(), &wt3));
    env.git(&wt3, &["checkout", "--", "root.txt"]);
    manager
        .remove(&wt3)
        .expect("remove clean worktree after restore");
    assert!(!wt3.exists());

    // prune：手工删除 worktree 目录后列表标 prunable，prune 清理记录。
    let wt_prune = env.path("wt-prune");
    manager
        .add(&WorktreeAddOptions::new_branch(
            wt_prune.clone(),
            "prune-me",
        ))
        .expect("add worktree to prune");
    fs::remove_dir_all(&wt_prune).expect("delete worktree dir manually");
    let entries = manager.list().expect("list with missing worktree dir");
    let prune_entry = find_entry(&entries, &wt_prune);
    assert!(prune_entry.is_prunable());
    assert!(
        prune_entry
            .prunable
            .as_deref()
            .is_some_and(|reason| !reason.is_empty()),
        "prunable reason expected, got {:?}",
        prune_entry.prunable
    );
    let prune_outcome = manager.prune().expect("prune stale worktree records");
    assert_eq!(prune_outcome.argv, manager.prune_argv());
    let entries = manager.list().expect("list after prune");
    assert!(!has_entry(&entries, &wt_prune));
    // 分支本身保留（prune 只清理 worktree 记录）。
    env.git(&main, &["rev-parse", "--verify", "refs/heads/prune-me"]);

    // detached worktree 列表解析。
    let wt_detached = env.path("wt-detached");
    env.git(
        &main,
        &[
            "worktree",
            "add",
            "--detach",
            "--",
            &native_text(&wt_detached),
            &first_commit,
        ],
    );
    let entries = manager.list().expect("list with detached worktree");
    let detached_entry = find_entry(&entries, &wt_detached);
    assert!(detached_entry.detached);
    assert_eq!(detached_entry.branch, None);
    assert_eq!(detached_entry.head.as_deref(), Some(first_commit.as_str()));
    manager
        .remove(&wt_detached)
        .expect("remove detached worktree");
    assert!(!wt_detached.exists());

    // bare 仓库的 worktree list 解析（bare 条目没有 HEAD/branch 行）。
    let bare = env.init_bare("bare-for-list.git");
    let bare_entries = manager_for(&bare).list().expect("list bare repo worktree");
    assert_eq!(bare_entries.len(), 1);
    let bare_entry = &bare_entries[0];
    assert!(same_path(&bare_entry.path, &bare));
    assert!(bare_entry.bare);
    assert_eq!(bare_entry.branch, None);
    assert_eq!(bare_entry.head, None);
    assert!(!bare_entry.detached);
    assert_eq!(bare_entry.locked, None);
    assert_eq!(bare_entry.prunable, None);
}

#[test]
fn repo_group_discover_matches_git_and_converts_to_scan_model() {
    let env = TestEnv::new();
    let fixture = build_submodule_group(&env);
    let lock = RepoGroupLock::new();
    let executor = GitExecutor::with_lock(lock.clone(), GitOptions::new());

    let group = RepoGroup::discover_with(&fixture.main, &executor).expect("discover group");
    assert!(same_path(&group.main, &fixture.main));
    assert_eq!(group.worktrees.len(), 2);
    let main_entry = group.main_worktree().expect("main worktree present");
    assert_eq!(main_entry.branch.as_deref(), Some("main"));
    assert_eq!(
        main_entry.head.as_deref(),
        Some(fixture.add_sub_commit.as_str())
    );
    let linked: Vec<&WorktreeInfo> = group.linked_worktrees().collect();
    assert_eq!(linked.len(), 1);
    assert!(same_path(&linked[0].path, &fixture.linked_worktree));
    assert_eq!(linked[0].branch.as_deref(), Some("feature/x"));
    let by_branch = group
        .worktree_for_branch("feature/x")
        .expect("worktree for feature/x");
    assert!(same_path(&by_branch.path, &fixture.linked_worktree));

    assert_eq!(group.submodules.len(), 1);
    let submodule = group.submodule("sub").expect("submodule entry");
    assert_eq!(submodule.sha, fixture.sub_v2);
    assert_eq!(submodule.state, SubmoduleState::Clean);
    assert!(!submodule.uninitialized);
    assert!(!submodule.modified);
    assert!(!submodule.conflict());
    assert!(submodule.describe.is_some());

    // 主仓与 linked worktree 共享同一 gitdir 锁键。
    assert_eq!(group.gitdir_lock_key(), gitdir_lock_key(&fixture.main));
    assert_eq!(
        gitdir_lock_key(&fixture.main),
        gitdir_lock_key(&fixture.linked_worktree)
    );

    // 与 workspace-scan 模型互转（路径经规范化后逐项一致）。
    let scan_group = group.to_scan_group();
    assert!(same_path(&scan_group.main, &fixture.main));
    assert_eq!(scan_group.worktrees.len(), 1);
    assert!(same_path(
        &scan_group.worktrees[0],
        &fixture.linked_worktree
    ));
    assert_eq!(scan_group.submodules.len(), 1);
    assert!(same_path(
        &scan_group.submodules[0],
        &fixture.main.join("sub")
    ));

    let rediscovered =
        RepoGroup::from_scan_group_with(&scan_group, &executor).expect("discover from scan group");
    assert!(same_path(&rediscovered.main, &fixture.main));
    assert_eq!(rediscovered.worktrees.len(), 2);
    assert_eq!(rediscovered.submodules.len(), 1);
    assert_eq!(rediscovered.submodules[0].path, "sub");
    assert_eq!(rediscovered.submodules[0].sha, fixture.sub_v2);
    assert!(lock.held_keys().is_empty());
}

#[test]
fn worktree_cross_worktree_batch_operations() {
    let env = TestEnv::new();
    let fixture = build_submodule_group(&env);
    let lock = RepoGroupLock::new();
    let executor = GitExecutor::with_lock(lock.clone(), GitOptions::new());
    let manager = WorktreeManager::with_executor(fixture.main.clone(), executor.clone());

    let wt_extra = env.path("wt-extra");
    manager
        .add(&WorktreeAddOptions::new_branch(
            wt_extra.clone(),
            "topic/extra",
        ))
        .expect("add second linked worktree");

    let group = RepoGroup::discover_with(&fixture.main, &executor).expect("discover group");
    assert_eq!(group.worktrees.len(), 3);

    // 对全部 worktree 执行同一条 git 只读命令。
    let outcomes = run_git_across_worktrees(
        &group,
        &executor,
        &args(&["rev-parse", "--abbrev-ref", "HEAD"]),
    );
    assert_eq!(outcomes.len(), 3);
    let mut branches = Vec::new();
    for outcome in &outcomes {
        let output = outcome.result.as_ref().expect("batch command succeeds");
        assert_eq!(output.exit_code, Some(0));
        assert_eq!(output.argv[0], "git");
        assert_eq!(output.argv[1], "-C");
        assert_eq!(output.argv[2], outcome.worktree.path.to_string_lossy());
        branches.push(output.stdout.trim().to_owned());
    }
    branches.sort();
    assert_eq!(
        branches,
        vec![
            "feature/x".to_owned(),
            "main".to_owned(),
            "topic/extra".to_owned()
        ]
    );
    let main_outcome = outcomes
        .iter()
        .find(|outcome| same_path(&outcome.worktree.path, &fixture.main))
        .expect("main worktree outcome");
    assert_eq!(main_outcome.result.as_ref().unwrap().stdout.trim(), "main");
    let linked_outcome = outcomes
        .iter()
        .find(|outcome| same_path(&outcome.worktree.path, &fixture.linked_worktree))
        .expect("linked worktree outcome");
    assert_eq!(
        linked_outcome.result.as_ref().unwrap().stdout.trim(),
        "feature/x"
    );
    let extra_outcome = outcomes
        .iter()
        .find(|outcome| same_path(&outcome.worktree.path, &wt_extra))
        .expect("extra worktree outcome");
    assert_eq!(
        extra_outcome.result.as_ref().unwrap().stdout.trim(),
        "topic/extra"
    );

    // 通用闭包批量操作：单条目失败不影响其他条目。
    let custom = for_each_worktree(&group, &executor, |worktree, git| {
        let output = git.run_checked(&args(&["rev-parse", "HEAD"]))?;
        if worktree.branch.as_deref() == Some("feature/x") {
            return Err(GroupError::invalid("intentional per-worktree failure"));
        }
        Ok(output.stdout.trim().to_owned())
    });
    assert_eq!(custom.len(), 3);
    let failures = custom
        .iter()
        .filter(|outcome| outcome.result.is_err())
        .count();
    assert_eq!(failures, 1);
    for outcome in &custom {
        if outcome.worktree.branch.as_deref() == Some("feature/x") {
            assert!(matches!(
                outcome.result,
                Err(GroupError::InvalidInput { .. })
            ));
        } else {
            assert_eq!(
                outcome
                    .result
                    .as_ref()
                    .expect("other worktrees succeed")
                    .as_str(),
                fixture.add_sub_commit.as_str()
            );
        }
    }
    assert_eq!(
        custom
            .iter()
            .filter(|outcome| outcome.worktree.branch.as_deref() != Some("feature/x"))
            .count(),
        2
    );
    assert!(lock.held_keys().is_empty());
}
