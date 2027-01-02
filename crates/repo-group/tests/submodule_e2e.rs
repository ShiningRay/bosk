//! Submodule 端到端测试（真实 git 临时仓库 + 本地 bare 远端）：
//! status 解析（uninitialized/modified）、init、update（递归深度/--depth）、
//! sync、deinit、指针变更视图、跨仓库批量 update（选择集隔离）。

mod common;

use std::fs;

use common::{TestEnv, build_nested_submodule_fixture, build_submodule_group, file_url, same_path};
use repo_group::{
    GitErrorKind, GitExecutor, GitOptions, GroupError, RepoGroup, RepoGroupLock, SubmoduleManager,
    SubmoduleState, SubmoduleUpdateOptions, batch_update_groups, batch_update_submodules,
};

fn file_protocol_executor() -> GitExecutor {
    GitExecutor::with_lock(
        RepoGroupLock::new(),
        GitOptions::new().with_config("protocol.file.allow", "always"),
    )
}

#[test]
fn submodule_status_init_update_deinit_roundtrip() {
    let env = TestEnv::new();
    let fixture = build_submodule_group(&env);
    let executor = file_protocol_executor();
    let manager = SubmoduleManager::with_executor(fixture.main.clone(), executor.clone());

    // 初始：已初始化、干净。
    let status = manager.status().expect("status");
    assert_eq!(status.len(), 1);
    let info = &status[0];
    assert_eq!(info.path, "sub");
    assert_eq!(info.sha, fixture.sub_v2);
    assert_eq!(info.state, SubmoduleState::Clean);
    assert!(!info.uninitialized);
    assert!(!info.modified);
    assert!(!info.conflict());
    assert!(info.describe.is_some(), "describe expected: {info:?}");

    // 检出旧提交 → 前缀 '+'（modified），sha 为当前检出提交。
    let sub_worktree = fixture.main.join("sub");
    env.git(&sub_worktree, &["checkout", "-q", &fixture.sub_v1]);
    let status = manager.status().expect("status modified");
    assert_eq!(status.len(), 1);
    let info = &status[0];
    assert_eq!(info.path, "sub");
    assert_eq!(info.sha, fixture.sub_v1);
    assert_eq!(info.state, SubmoduleState::Modified);
    assert!(!info.uninitialized);
    assert!(info.modified);
    assert!(!info.conflict());

    // update 恢复到父仓 index 记录的提交。
    let update_options = SubmoduleUpdateOptions::new().with_path("sub");
    let update_outcome = manager.update(&update_options).expect("update submodule");
    assert_eq!(
        update_outcome.argv,
        manager.update_argv(&update_options).unwrap()
    );
    let status = manager.status().expect("status after update");
    assert_eq!(status[0].state, SubmoduleState::Clean);
    assert_eq!(status[0].sha, fixture.sub_v2);
    assert!(!status[0].modified);
    assert_eq!(env.read_file(&sub_worktree, "a.txt").trim(), "sub v2");

    // deinit：工作树有本地修改时必须拒绝（无 -f/--force），分类为 Precondition。
    env.write_file(&sub_worktree, "a.txt", "dirty local change\n");
    let deinit_err = manager
        .deinit(&["sub".into()])
        .expect_err("deinit must refuse locally modified submodule without force");
    assert_eq!(deinit_err.git_kind(), Some(GitErrorKind::Precondition));
    assert!(
        deinit_err
            .stderr()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("local modifications"),
        "stderr should mention local modifications: {deinit_err:?}"
    );
    assert!(sub_worktree.join("a.txt").exists());

    // 恢复本地修改后 deinit 成功 → 前缀 '-'（uninitialized），sha 为 index 记录。
    env.git(&sub_worktree, &["checkout", "--", "a.txt"]);
    let deinit_outcome = manager
        .deinit(&["sub".into()])
        .expect("deinit clean submodule");
    assert_eq!(
        deinit_outcome.argv,
        manager.deinit_argv(&["sub".into()]).unwrap()
    );
    let status = manager.status().expect("status uninitialized");
    assert_eq!(status.len(), 1);
    let info = &status[0];
    assert_eq!(info.path, "sub");
    assert_eq!(info.sha, fixture.sub_v2);
    assert_eq!(info.state, SubmoduleState::Uninitialized);
    assert!(info.uninitialized);
    assert!(!info.modified);
    assert_eq!(info.describe, None);
    assert!(!sub_worktree.join("a.txt").exists());

    // init 注册配置（不检出），随后 update 检出。
    let init_outcome = manager.init(&["sub".into()]).expect("init submodule");
    assert_eq!(
        init_outcome.argv,
        manager.init_argv(&["sub".into()]).unwrap()
    );
    assert_eq!(
        env.git(&fixture.main, &["config", "--get", "submodule.sub.url"])
            .trim(),
        file_url(&fixture.sub_bare)
    );
    manager
        .update(&SubmoduleUpdateOptions::new())
        .expect("update all submodules after init");
    let status = manager.status().expect("status after init+update");
    assert_eq!(status[0].state, SubmoduleState::Clean);
    assert_eq!(status[0].sha, fixture.sub_v2);
    assert_eq!(env.read_file(&sub_worktree, "a.txt").trim(), "sub v2");

    // deinit --all（无 force）→ 未初始化。
    let deinit_all_outcome = manager.deinit_all().expect("deinit --all");
    assert_eq!(deinit_all_outcome.argv, manager.deinit_all_argv());
    let status = manager.status().expect("status after deinit --all");
    assert_eq!(status[0].state, SubmoduleState::Uninitialized);
    assert!(status[0].uninitialized);
    assert!(!sub_worktree.join("a.txt").exists());
}

#[test]
fn submodule_sync_updates_local_config_url() {
    let env = TestEnv::new();
    let fixture = build_submodule_group(&env);
    let manager = SubmoduleManager::with_executor(
        fixture.main.clone(),
        GitExecutor::with_lock(RepoGroupLock::new(), GitOptions::new()),
    );
    let old_url = file_url(&fixture.sub_bare);
    assert_eq!(
        env.git(&fixture.main, &["config", "--get", "submodule.sub.url"])
            .trim(),
        old_url
    );
    let new_url = "file:///bosk-test-sync-target.invalid/sub.git";
    env.git(
        &fixture.main,
        &["config", "-f", ".gitmodules", "submodule.sub.url", new_url],
    );
    let sync_outcome = manager
        .sync(false, &["sub".into()])
        .expect("submodule sync");
    assert_eq!(
        sync_outcome.argv,
        manager.sync_argv(false, &["sub".into()]).unwrap()
    );
    assert_eq!(
        env.git(&fixture.main, &["config", "--get", "submodule.sub.url"])
            .trim(),
        new_url
    );
}

#[test]
fn submodule_pointer_changes_between_two_commits() {
    let env = TestEnv::new();
    let sub_work = env.init_repo("sub-work");
    let sub_v1 = env.commit_file(&sub_work, "a.txt", "sub v1\n", "sub v1");
    let sub_bare = env.init_bare("sub-origin.git");
    env.push_branch(&sub_work, &sub_bare, "main");

    let main = env.init_repo("main");
    let before = env.commit_file(&main, "root.txt", "root\n", "initial");
    let sub_url = file_url(&sub_bare);
    env.git(
        &main,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub_url,
            "sub",
        ],
    );
    env.git(&main, &["commit", "-q", "-m", "add sub"]);
    let add_commit = env.head(&main);

    // 远端 submodule 前进到 v2，父仓更新 gitlink 并提交。
    let sub_v2 = env.commit_file(&sub_work, "a.txt", "sub v2\n", "sub v2");
    env.push_branch(&sub_work, &sub_bare, "main");
    let sub_worktree = main.join("sub");
    env.git(
        &sub_worktree,
        &["-c", "protocol.file.allow=always", "fetch", "-q", "origin"],
    );
    env.git(&sub_worktree, &["checkout", "-q", "origin/main"]);
    assert_eq!(
        env.git(&sub_worktree, &["rev-parse", "HEAD"]).trim(),
        sub_v2
    );
    env.git(&main, &["add", "--", "sub"]);
    env.git(&main, &["commit", "-q", "-m", "bump sub to v2"]);
    let bump_commit = env.head(&main);
    let normal_commit = env.commit_file(&main, "other.txt", "other\n", "unrelated change");

    let manager = SubmoduleManager::with_executor(
        main.clone(),
        GitExecutor::with_lock(RepoGroupLock::new(), GitOptions::new()),
    );

    // 旧 v1 → 新 v2：旧/新 SHA 与目标提交标题正确。
    let changes = manager
        .pointer_changes(&add_commit, &bump_commit)
        .expect("pointer changes");
    assert_eq!(changes.len(), 1);
    let change = &changes[0];
    assert_eq!(change.path, "sub");
    assert_eq!(change.old_sha, sub_v1);
    assert_eq!(change.new_sha, sub_v2);
    assert_eq!(change.old_summary.as_deref(), Some("sub v1"));
    assert_eq!(change.new_summary.as_deref(), Some("sub v2"));
    assert!(change.is_modified());
    assert!(!change.is_added());
    assert!(!change.is_removed());

    // 未新增 submodule 之前 → add 提交：新增，旧 SHA 全 0、旧标题 None。
    let added = manager
        .pointer_changes(&before, &add_commit)
        .expect("pointer changes for added submodule");
    assert_eq!(added.len(), 1);
    let added_change = &added[0];
    assert_eq!(added_change.path, "sub");
    assert_eq!(added_change.old_sha, "0".repeat(added_change.old_sha.len()));
    assert_eq!(added_change.new_sha, sub_v1);
    assert_eq!(added_change.old_summary, None);
    assert_eq!(added_change.new_summary.as_deref(), Some("sub v1"));
    assert!(added_change.is_added());

    // 指针未变化的两个提交 → 空列表。
    let unchanged = manager
        .pointer_changes(&bump_commit, &normal_commit)
        .expect("no pointer changes");
    assert!(unchanged.is_empty());

    // 删除 submodule：新 SHA 全 0、新标题 None。
    env.git(&main, &["rm", "-q", "--", "sub"]);
    env.git(&main, &["commit", "-q", "-m", "remove sub"]);
    let remove_commit = env.head(&main);
    let removed = manager
        .pointer_changes(&bump_commit, &remove_commit)
        .expect("pointer changes for removed submodule");
    assert_eq!(removed.len(), 1);
    let removed_change = &removed[0];
    assert_eq!(removed_change.path, "sub");
    assert_eq!(removed_change.old_sha, sub_v2);
    assert_eq!(
        removed_change.new_sha,
        "0".repeat(removed_change.new_sha.len())
    );
    assert_eq!(removed_change.old_summary.as_deref(), Some("sub v2"));
    assert_eq!(removed_change.new_summary, None);
    assert!(removed_change.is_removed());
}

#[test]
fn submodule_update_recursion_depth_and_shallow_clone() {
    let env = TestEnv::new();
    let fixture = build_nested_submodule_fixture(&env);
    let sub_gitlink = env
        .git(&fixture.main, &["rev-parse", "HEAD:sub"])
        .trim()
        .to_owned();

    // 父仓推到 bare 后克隆两份：submodule 均为未初始化。
    let main_bare = env.init_bare("main-origin.git");
    env.push_branch(&fixture.main, &main_bare, "main");
    let clone_shallow = env.clone_repo(&main_bare, "clone-shallow");
    let clone_recursive = env.clone_repo(&main_bare, "clone-recursive");
    let executor = file_protocol_executor();

    // 浅克隆 + 非递归：只更新顶层 submodule，且 --depth 1 生效；嵌套层保持未初始化。
    let top_shallow = SubmoduleManager::with_executor(clone_shallow.clone(), executor.clone());
    let before = top_shallow.status().expect("status before update");
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].path, "sub");
    assert_eq!(before[0].sha, sub_gitlink);
    assert_eq!(before[0].state, SubmoduleState::Uninitialized);
    assert!(before[0].uninitialized);

    let shallow_options = SubmoduleUpdateOptions::new().with_depth(1);
    let shallow_outcome = top_shallow
        .update(&shallow_options)
        .expect("non-recursive shallow update");
    assert_eq!(
        shallow_outcome.argv,
        top_shallow.update_argv(&shallow_options).unwrap()
    );
    let after = top_shallow.status().expect("status after shallow update");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].path, "sub");
    assert_eq!(after[0].sha, sub_gitlink);
    assert_eq!(after[0].state, SubmoduleState::Clean);
    assert!(!after[0].uninitialized);
    let shallow_flag = env
        .git(
            &clone_shallow.join("sub"),
            &["rev-parse", "--is-shallow-repository"],
        )
        .trim()
        .to_owned();
    assert_eq!(
        shallow_flag, "true",
        "--depth 1 must create shallow submodule"
    );

    let nested_in_shallow =
        SubmoduleManager::with_executor(clone_shallow.join("sub"), executor.clone());
    let nested_status = nested_in_shallow.status().expect("status nested");
    assert_eq!(nested_status.len(), 1);
    assert_eq!(nested_status[0].path, "nested");
    assert_eq!(nested_status[0].state, SubmoduleState::Uninitialized);
    assert!(nested_status[0].uninitialized);
    assert!(
        !clone_shallow
            .join("sub")
            .join("nested")
            .join("n.txt")
            .exists(),
        "non-recursive update must not initialize nested submodule"
    );

    // 递归 update：顶层与嵌套层都被检出。
    let top_recursive = SubmoduleManager::with_executor(clone_recursive.clone(), executor.clone());
    let before = top_recursive
        .status()
        .expect("status before recursive update");
    assert!(before[0].uninitialized);
    let recursive_options = SubmoduleUpdateOptions::new().with_recursive(true);
    let recursive_outcome = top_recursive
        .update(&recursive_options)
        .expect("recursive update");
    assert_eq!(
        recursive_outcome.argv,
        top_recursive.update_argv(&recursive_options).unwrap()
    );
    assert_eq!(
        top_recursive.status().expect("status top after recursive")[0].state,
        SubmoduleState::Clean
    );
    let nested_after =
        SubmoduleManager::with_executor(clone_recursive.join("sub"), executor.clone());
    let nested_status = nested_after
        .status()
        .expect("nested status after recursive");
    assert_eq!(nested_status.len(), 1);
    assert_eq!(nested_status[0].path, "nested");
    assert_eq!(nested_status[0].sha, fixture.nested_sha);
    assert_eq!(nested_status[0].state, SubmoduleState::Clean);
    assert!(!nested_status[0].uninitialized);
    assert_eq!(
        env.read_file(&clone_recursive.join("sub").join("nested"), "n.txt")
            .trim(),
        "nested v1"
    );
    let shallow_flag = env
        .git(
            &clone_recursive.join("sub"),
            &["rev-parse", "--is-shallow-repository"],
        )
        .trim()
        .to_owned();
    assert_eq!(shallow_flag, "false");
}

#[test]
fn batch_update_submodules_respects_selection_set() {
    let env = TestEnv::new();
    let fixture = build_submodule_group(&env);
    let main_bare = env.init_bare("main-origin.git");
    env.push_branch(&fixture.main, &main_bare, "main");
    let clone_a = env.clone_repo(&main_bare, "clone-a");
    let clone_b = env.clone_repo(&main_bare, "clone-b");
    let clone_c = env.clone_repo(&main_bare, "clone-c");
    let executor = file_protocol_executor();

    let group_a = RepoGroup::discover_with(&clone_a, &executor).expect("discover clone-a");
    let group_b = RepoGroup::discover_with(&clone_b, &executor).expect("discover clone-b");
    let group_c = RepoGroup::discover_with(&clone_c, &executor).expect("discover clone-c");
    assert_eq!(group_a.submodules.len(), 1);
    assert!(group_a.submodules[0].uninitialized);
    assert!(group_b.submodules[0].uninitialized);
    assert!(group_c.submodules[0].uninitialized);

    let options = SubmoduleUpdateOptions::new();
    let outcomes = batch_update_groups(&[group_a.clone(), group_b.clone()], &executor, &options);
    assert_eq!(outcomes.len(), 2);
    for (outcome, expected_repo) in outcomes.iter().zip([&group_a.main, &group_b.main]) {
        assert!(same_path(&outcome.repo, expected_repo));
        let result = outcome.result.as_ref().expect("batch update succeeds");
        let expected_argv = SubmoduleManager::with_executor(outcome.repo.clone(), executor.clone())
            .update_argv(&options)
            .unwrap();
        assert_eq!(result.argv, expected_argv);
        let status = SubmoduleManager::with_executor(outcome.repo.clone(), executor.clone())
            .status()
            .expect("status after batch update");
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].path, "sub");
        assert_eq!(status[0].state, SubmoduleState::Clean);
        assert!(!status[0].uninitialized);
    }

    // 选择集之外的 clone-c 完全未被触碰。
    let status_c = SubmoduleManager::with_executor(clone_c.clone(), executor.clone())
        .status()
        .expect("status clone-c");
    assert_eq!(status_c.len(), 1);
    assert_eq!(status_c[0].state, SubmoduleState::Uninitialized);
    assert!(status_c[0].uninitialized);
    assert!(!clone_c.join("sub").join("a.txt").exists());

    // 显式选择集（Vec<PathBuf>）+ 单仓库失败不影响其他仓库。
    let not_a_repo = env.path("not-a-repo");
    fs::create_dir_all(&not_a_repo).expect("create non-repo dir");
    let outcomes =
        batch_update_submodules(&[clone_a.clone(), not_a_repo.clone()], &executor, &options);
    assert_eq!(outcomes.len(), 2);
    assert!(same_path(&outcomes[0].repo, &clone_a));
    assert!(outcomes[0].result.is_ok());
    assert!(same_path(&outcomes[1].repo, &not_a_repo));
    let error = outcomes[1].result.as_ref().expect_err("non-repo must fail");
    assert!(matches!(
        error,
        GroupError::Git {
            kind: GitErrorKind::NotARepository,
            ..
        }
    ));
}
