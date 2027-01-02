//! 真实 git 临时仓库端到端测试：merge（ff / --no-ff / up-to-date / --ff-only /
//! 冲突暂停-解决-继续 / abort）、rebase（成功 / 冲突暂停-continue-abort 三路径 /
//! 连续两次冲突）、操作前保护（dirty / 进行中）、continue/abort 状态校验与
//! argv 精确断言（无 force、无 shell 拼接）。

mod common;

use common::TestRepo;
use conflict::{
    OperationKind, RebaseKind, apply_resolution, detect_conflict_state, list_conflicts,
    stage_resolved,
};
use git_engine::WriteErrorKind;
use git_write::{
    GitCliWriteEngine, MergeOptions, MergeRebaseError, MergeResult, MergeStatus, MergeStrategy,
    RebaseOptions, RebaseResult, TodoItem,
};

fn engine_for(repo: &TestRepo) -> GitCliWriteEngine {
    GitCliWriteEngine::new(repo.path()).with_temp_dir(repo.tmp_dir())
}

/// 构造冲突夹具：base 提交 `shared.txt`，`feature` 与 `main` 各自修改同一行。
/// 返回 `(repo, base_oid, feature_oid, main_oid)`，当前检出 `main`。
fn conflict_repo() -> (TestRepo, String, String, String) {
    let repo = TestRepo::new_on_main();
    repo.commit_file("shared.txt", "line1\nbase\nline3\n", "base");
    let base = repo.head();
    repo.git(&["switch", "-q", "-c", "feature"]);
    let feature = repo.commit_file("shared.txt", "line1\nfeature\nline3\n", "feature change");
    repo.git(&["switch", "-q", "main"]);
    let main = repo.commit_file("shared.txt", "line1\nmain\nline3\n", "main change");
    (repo, base, feature.to_string(), main.to_string())
}

fn expect_merge_conflict(result: MergeResult) -> git_write::ConflictInfo {
    match result {
        MergeResult::Conflict(info) => info,
        MergeResult::Clean(success) => panic!("expected conflict, got clean {success:?}"),
    }
}

fn expect_rebase_conflict(result: RebaseResult) -> git_write::ConflictInfo {
    match result {
        RebaseResult::Conflict(info) => info,
        RebaseResult::Completed(success) => panic!("expected conflict, got completed {success:?}"),
    }
}

fn expect_failed(err: MergeRebaseError) -> git_engine::WriteError {
    match err {
        MergeRebaseError::Failed { error } => *error,
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[test]
fn merge_fast_forward_moves_head_and_keeps_linear_history() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo.git(&["switch", "-q", "-c", "feature"]);
    let feature = repo.commit_file("b.txt", "feature\n", "feature");
    repo.git(&["switch", "-q", "main"]);
    let main_before = repo.head_oid();
    let engine = engine_for(&repo);

    let result = engine
        .merge_branch("feature", MergeOptions::default())
        .expect("fast-forward merge");
    let success = result.success().expect("clean merge");
    assert_eq!(success.status, MergeStatus::FastForward);
    assert_eq!(success.head, feature);
    assert_ne!(success.head, main_before);
    assert_eq!(repo.head_oid(), feature);
    assert_eq!(repo.parent_count("HEAD"), 1);
    assert_eq!(repo.rev_count(), "2");
    assert_eq!(repo.file_at("HEAD", "b.txt").as_deref(), Some("feature\n"));
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(repo.tmp_is_empty());
}

#[test]
fn merge_no_ff_creates_merge_commit_even_when_fast_forward_is_possible() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo.git(&["switch", "-q", "-c", "feature"]);
    let feature = repo.commit_file("b.txt", "feature\n", "feature");
    repo.git(&["switch", "-q", "main"]);
    let main_before = repo.head_oid();
    // 若编辑器被启动则 git 会失败：证明 merge 不进入编辑器路径。
    repo.git(&["config", "core.editor", "false"]);
    let engine = engine_for(&repo);

    let result = engine
        .merge_branch("feature", MergeOptions::no_ff())
        .expect("--no-ff merge");
    let success = result.success().expect("clean merge");
    assert_eq!(success.status, MergeStatus::MergeCommit);
    assert_ne!(success.head, main_before);
    assert_ne!(success.head, feature);
    assert_eq!(repo.head_oid(), success.head);
    assert_eq!(repo.parent_count("HEAD"), 2);
    let parents = repo.git(&["rev-list", "--parents", "-n", "1", "HEAD"]);
    let fields: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(
        fields.len(),
        3,
        "merge commit must have two parents: {parents}"
    );
    assert_eq!(fields[1], main_before.to_string());
    assert_eq!(fields[2], feature.to_string());
    let message = repo.head_message();
    assert!(message.contains("feature"), "merge message: {message:?}");
    assert_eq!(repo.file_at("HEAD", "b.txt").as_deref(), Some("feature\n"));
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
}

#[test]
fn merge_default_on_diverged_history_creates_merge_commit() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo.git(&["switch", "-q", "-c", "feature"]);
    let feature = repo.commit_file("f.txt", "feature\n", "feature work");
    repo.git(&["switch", "-q", "main"]);
    let main_before = repo.commit_file("m.txt", "main\n", "main work");
    let engine = engine_for(&repo);

    let result = engine
        .merge_branch("feature", MergeOptions::default())
        .expect("default merge on diverged history");
    let success = result.success().expect("clean merge");
    assert_eq!(success.status, MergeStatus::MergeCommit);
    assert_ne!(success.head, feature);
    assert_ne!(success.head, main_before);
    assert_eq!(repo.parent_count("HEAD"), 2);
    assert_eq!(repo.file_at("HEAD", "f.txt").as_deref(), Some("feature\n"));
    assert_eq!(repo.file_at("HEAD", "m.txt").as_deref(), Some("main\n"));
}

#[test]
fn merge_up_to_date_leaves_head_unchanged() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo.git(&["switch", "-q", "-c", "feature"]);
    repo.commit_file("b.txt", "feature\n", "feature");
    repo.git(&["switch", "-q", "main"]);
    let engine = engine_for(&repo);

    engine
        .merge_branch("feature", MergeOptions::default())
        .expect("first merge fast-forwards");
    let after_first = repo.head_oid();
    let count_after_first = repo.rev_count();

    let result = engine
        .merge_branch("feature", MergeOptions::default())
        .expect("second merge is up-to-date");
    let success = result.success().expect("clean merge");
    assert_eq!(success.status, MergeStatus::UpToDate);
    assert_eq!(success.head, after_first);
    assert_eq!(repo.head_oid(), after_first);
    assert_eq!(repo.rev_count(), count_after_first);
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
}

#[test]
fn merge_ff_only_rejects_diverged_history_without_touching_repo() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo.git(&["switch", "-q", "-c", "feature"]);
    repo.commit_file("f.txt", "feature\n", "feature work");
    repo.git(&["switch", "-q", "main"]);
    let main_before = repo.commit_file("m.txt", "main\n", "main work");
    let engine = engine_for(&repo);

    let err = engine
        .merge_branch("feature", MergeOptions::ff_only())
        .expect_err("--ff-only must reject diverged history");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    let write_error = expect_failed(err);
    assert!(
        write_error
            .message
            .to_ascii_lowercase()
            .contains("fast-forward"),
        "message: {}",
        write_error.message
    );
    assert_eq!(repo.head_oid(), main_before);
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(repo.status_porcelain().is_empty());
}

#[test]
fn merge_conflict_pauses_then_conflict_crate_resolution_and_continue_completes() {
    let (repo, base, feature, main_before) = conflict_repo();
    let engine = engine_for(&repo);
    let base_blob = repo
        .git(&["rev-parse", &format!("{base}:shared.txt")])
        .trim()
        .to_owned();
    let ours_blob = repo
        .git(&["rev-parse", &format!("{main_before}:shared.txt")])
        .trim()
        .to_owned();
    let theirs_blob = repo
        .git(&["rev-parse", &format!("{feature}:shared.txt")])
        .trim()
        .to_owned();

    let info = expect_merge_conflict(
        engine
            .merge_branch("feature", MergeOptions::default())
            .expect("merge stops at conflict"),
    );
    assert_eq!(info.state.kind, OperationKind::Merge);
    assert_eq!(info.state.rebase_kind, None);
    assert!(info.state.git_dir.is_dir());
    assert_eq!(info.paths(), vec!["shared.txt"]);
    let entry = &info.files[0];
    assert_eq!(entry.path, "shared.txt");
    assert_eq!(entry.base_oid.as_deref(), Some(base_blob.as_str()));
    assert_eq!(entry.ours_oid.as_deref(), Some(ours_blob.as_str()));
    assert_eq!(entry.theirs_oid.as_deref(), Some(theirs_blob.as_str()));
    let combined = format!("{}{}", info.stdout, info.stderr);
    assert!(
        combined.contains("CONFLICT") || combined.contains("shared.txt"),
        "merge output: {combined:?}"
    );
    assert_eq!(repo.head(), main_before);
    assert!(repo.path().join(".git").join("MERGE_HEAD").is_file());
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().unwrap().kind,
        OperationKind::Merge
    );
    assert!(
        repo.status_porcelain().contains("UU shared.txt"),
        "status: {:?}",
        repo.status_porcelain()
    );

    // 未解决冲突时显式 continue 必须被拒绝且不调用 git 变更状态。
    let err = engine
        .continue_merge()
        .expect_err("unresolved conflicts must block continue");
    assert!(matches!(
        &err,
        MergeRebaseError::UnresolvedConflicts { operation: OperationKind::Merge, files }
            if files.len() == 1 && files[0].path == "shared.txt"
    ));
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert_eq!(repo.head(), main_before);
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().unwrap().kind,
        OperationKind::Merge
    );

    // 用 conflict crate 落盘与暂存：两者都不会结束 merge，必须显式 continue。
    apply_resolution(repo.path(), "shared.txt", "line1\nresolved\nline3\n")
        .expect("apply resolution");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().unwrap().kind,
        OperationKind::Merge
    );
    stage_resolved(repo.path(), "shared.txt").expect("stage resolved");
    assert!(list_conflicts(repo.path()).unwrap().is_empty());
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().unwrap().kind,
        OperationKind::Merge
    );

    let result = engine.continue_merge().expect("continue merge");
    let success = result.success().expect("merge completes");
    assert_eq!(success.status, MergeStatus::MergeCommit);
    assert_eq!(repo.head_oid(), success.head);
    assert_eq!(repo.parent_count("HEAD"), 2);
    assert_eq!(
        repo.file_at("HEAD", "shared.txt").as_deref(),
        Some("line1\nresolved\nline3\n")
    );
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(!repo.path().join(".git").join("MERGE_HEAD").exists());
    assert!(repo.status_porcelain().is_empty());
}

#[test]
fn merge_abort_restores_pre_merge_head_and_worktree() {
    let (repo, _base, _feature, main_before) = conflict_repo();
    let engine = engine_for(&repo);

    let info = expect_merge_conflict(
        engine
            .merge_branch("feature", MergeOptions::default())
            .expect("merge stops at conflict"),
    );
    assert_eq!(info.paths(), vec!["shared.txt"]);

    let aborted = engine.abort_merge().expect("abort merge");
    assert_eq!(aborted.head, repo.rev_oid(&main_before));
    assert_eq!(repo.head(), main_before);
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(!repo.path().join(".git").join("MERGE_HEAD").exists());
    assert_eq!(
        repo.file_at("HEAD", "shared.txt").as_deref(),
        Some("line1\nmain\nline3\n")
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
        "line1\nmain\nline3\n"
    );
    assert!(repo.status_porcelain().is_empty());
}

#[test]
fn merge_no_ff_hook_rejection_maps_hook_rejected_and_leaves_merge_for_abort() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo.git(&["switch", "-q", "-c", "feature"]);
    repo.commit_file("feature.txt", "feature\n", "feature work");
    repo.git(&["switch", "-q", "main"]);
    let main_before = repo.commit_file("main.txt", "main\n", "main work");
    repo.write_hook(
        "commit-msg",
        "#!/bin/sh\necho 'MERGE-HOOK-REJECTED' >&2\nexit 7\n",
    );
    let engine = engine_for(&repo);

    let err = engine
        .merge_branch("feature", MergeOptions::no_ff())
        .expect_err("commit-msg hook rejects merge commit");
    assert_eq!(err.kind(), WriteErrorKind::HookRejected);
    let write_error = expect_failed(err);
    assert!(
        write_error
            .hook_rejected
            .as_deref()
            .unwrap_or("")
            .contains("MERGE-HOOK-REJECTED"),
        "hook output: {:?}",
        write_error.hook_rejected
    );
    assert_eq!(repo.head_oid(), main_before);
    // git 语义：merge 提交被钩子拒绝后保留 MERGE_HEAD 但无未解决冲突，
    // 不是 Conflict 暂停；可显式 abort（或修复后 continue）。
    let state = detect_conflict_state(repo.path())
        .unwrap()
        .expect("MERGE_HEAD remains after hook rejection");
    assert_eq!(state.kind, OperationKind::Merge);
    assert!(list_conflicts(repo.path()).unwrap().is_empty());

    let aborted = engine.abort_merge().expect("abort hook-rejected merge");
    assert_eq!(aborted.head, main_before);
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
}

#[test]
fn rebase_onto_replays_commits_into_linear_history() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo.git(&["switch", "-q", "-c", "feature"]);
    repo.commit_file("b.txt", "b\n", "B commit");
    repo.commit_file("c.txt", "c\n", "C commit");
    repo.git(&["switch", "-q", "main"]);
    repo.commit_file("d.txt", "d\n", "D commit");
    repo.git(&["switch", "-q", "feature"]);
    let engine = engine_for(&repo);

    let result = engine
        .rebase_onto("main", RebaseOptions::default())
        .expect("clean rebase");
    let success = result.success().expect("rebase completes");
    assert_eq!(repo.head_oid(), success.head);
    assert_eq!(
        repo.log_subjects("HEAD"),
        vec!["base", "D commit", "B commit", "C commit"]
    );
    assert_eq!(repo.rev_count(), "4");
    assert_eq!(repo.parent_count("HEAD"), 1);
    assert_eq!(repo.parent_count("HEAD~1"), 1);
    assert_eq!(repo.parent_count("HEAD~2"), 1);
    assert_eq!(repo.git(&["rev-list", "--merges", "HEAD"]).trim(), "");
    assert_eq!(repo.file_at("HEAD", "b.txt").as_deref(), Some("b\n"));
    assert_eq!(repo.file_at("HEAD", "c.txt").as_deref(), Some("c\n"));
    assert_eq!(repo.file_at("HEAD", "d.txt").as_deref(), Some("d\n"));
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(repo.status_porcelain().is_empty());
}

#[test]
fn rebase_conflict_pauses_then_continue_completes() {
    let (repo, base, _feature, main_oid) = conflict_repo();
    repo.git(&["switch", "-q", "feature"]);
    let feature_before = repo.head();
    let engine = engine_for(&repo);
    let base_blob = repo
        .git(&["rev-parse", &format!("{base}:shared.txt")])
        .trim()
        .to_owned();
    let ours_blob = repo
        .git(&["rev-parse", &format!("{main_oid}:shared.txt")])
        .trim()
        .to_owned();
    let theirs_blob = repo
        .git(&["rev-parse", &format!("{feature_before}:shared.txt")])
        .trim()
        .to_owned();

    let info = expect_rebase_conflict(
        engine
            .rebase_onto("main", RebaseOptions::default())
            .expect("rebase stops at conflict"),
    );
    assert_eq!(info.state.kind, OperationKind::Rebase);
    assert_eq!(info.state.rebase_kind, Some(RebaseKind::Merge));
    assert!(info.state.git_dir.join("rebase-merge").is_dir());
    assert_eq!(info.paths(), vec!["shared.txt"]);
    let entry = &info.files[0];
    assert_eq!(entry.base_oid.as_deref(), Some(base_blob.as_str()));
    // rebase 语义：stage 2 (ours) = 当前 HEAD/upstream (main)，stage 3 (theirs)
    // = 被重放的提交 (feature)。
    assert_eq!(entry.ours_oid.as_deref(), Some(ours_blob.as_str()));
    assert_eq!(entry.theirs_oid.as_deref(), Some(theirs_blob.as_str()));

    let err = engine
        .continue_rebase()
        .expect_err("unresolved conflicts must block continue");
    assert!(matches!(
        &err,
        MergeRebaseError::UnresolvedConflicts { operation: OperationKind::Rebase, files }
            if files.len() == 1 && files[0].path == "shared.txt"
    ));
    assert_eq!(err.kind(), WriteErrorKind::Precondition);

    apply_resolution(repo.path(), "shared.txt", "line1\nresolved\nline3\n")
        .expect("apply resolution");
    stage_resolved(repo.path(), "shared.txt").expect("stage resolved");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().unwrap().kind,
        OperationKind::Rebase
    );

    let result = engine.continue_rebase().expect("continue rebase");
    let success = result.success().expect("rebase completes");
    assert_eq!(repo.head_oid(), success.head);
    assert_eq!(
        repo.log_subjects("HEAD"),
        vec!["base", "main change", "feature change"]
    );
    assert_eq!(repo.rev_count(), "3");
    assert_eq!(repo.parent_count("HEAD"), 1);
    assert_eq!(repo.parent_count("HEAD~1"), 1);
    assert_eq!(
        repo.file_at("HEAD", "shared.txt").as_deref(),
        Some("line1\nresolved\nline3\n")
    );
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(repo.status_porcelain().is_empty());
}

#[test]
fn rebase_conflict_abort_restores_branch_head_and_content() {
    let (repo, _base, _feature, _main) = conflict_repo();
    repo.git(&["switch", "-q", "feature"]);
    let feature_before = repo.head_oid();
    let engine = engine_for(&repo);

    let info = expect_rebase_conflict(
        engine
            .rebase_onto("main", RebaseOptions::default())
            .expect("rebase stops at conflict"),
    );
    assert_eq!(info.paths(), vec!["shared.txt"]);

    let aborted = engine.abort_rebase().expect("abort rebase");
    assert_eq!(aborted.head, feature_before);
    assert_eq!(repo.head_oid(), feature_before);
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(!repo.path().join(".git").join("rebase-merge").exists());
    assert_eq!(
        repo.git(&["symbolic-ref", "--short", "HEAD"]).trim(),
        "feature"
    );
    assert_eq!(
        repo.file_at("HEAD", "shared.txt").as_deref(),
        Some("line1\nfeature\nline3\n")
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("shared.txt")).unwrap(),
        "line1\nfeature\nline3\n"
    );
    assert!(repo.status_porcelain().is_empty());
}

#[test]
fn rebase_continue_can_pause_again_on_second_conflict_then_complete() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo.commit_file("f1.txt", "one\n", "f1 base");
    repo.commit_file("f2.txt", "one\n", "f2 base");
    repo.git(&["switch", "-q", "-c", "feature"]);
    repo.commit_file("f1.txt", "feature-one\n", "feature f1");
    repo.commit_file("f2.txt", "feature-two\n", "feature f2");
    repo.git(&["switch", "-q", "main"]);
    repo.commit_file("f1.txt", "main-one\n", "main f1");
    repo.commit_file("f2.txt", "main-two\n", "main f2");
    repo.git(&["switch", "-q", "feature"]);
    let engine = engine_for(&repo);

    let first = expect_rebase_conflict(
        engine
            .rebase_onto("main", RebaseOptions::default())
            .expect("rebase stops at first conflict"),
    );
    assert_eq!(first.paths(), vec!["f1.txt"]);
    apply_resolution(repo.path(), "f1.txt", "resolved-one\n").unwrap();
    stage_resolved(repo.path(), "f1.txt").unwrap();

    let second = expect_rebase_conflict(
        engine
            .continue_rebase()
            .expect("continue hits second conflict"),
    );
    assert_eq!(second.paths(), vec!["f2.txt"]);
    assert_eq!(second.state.kind, OperationKind::Rebase);
    apply_resolution(repo.path(), "f2.txt", "resolved-two\n").unwrap();
    stage_resolved(repo.path(), "f2.txt").unwrap();

    let done = engine.continue_rebase().expect("continue completes");
    let success = done.success().expect("rebase completes");
    assert_eq!(repo.head_oid(), success.head);
    assert_eq!(
        repo.log_subjects("HEAD"),
        vec![
            "base",
            "f1 base",
            "f2 base",
            "main f1",
            "main f2",
            "feature f1",
            "feature f2"
        ]
    );
    assert_eq!(
        repo.file_at("HEAD", "f1.txt").as_deref(),
        Some("resolved-one\n")
    );
    assert_eq!(
        repo.file_at("HEAD", "f2.txt").as_deref(),
        Some("resolved-two\n")
    );
    assert_eq!(repo.parent_count("HEAD"), 1);
    assert_eq!(repo.parent_count("HEAD~1"), 1);
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(repo.status_porcelain().is_empty());
}

#[test]
fn dirty_worktree_blocks_merge_and_rebase_in_all_three_states() {
    for state in ["staged", "unstaged", "untracked"] {
        // merge 方向（当前在 main）
        let repo = TestRepo::new_on_main();
        repo.commit_file("a.txt", "base\n", "base");
        repo.git(&["switch", "-q", "-c", "feature"]);
        repo.commit_file("b.txt", "feature\n", "feature");
        repo.git(&["switch", "-q", "main"]);
        let head_before = repo.head_oid();
        match state {
            "staged" => repo.add_file("dirty.txt", "staged\n"),
            "unstaged" => repo.write_file("a.txt", "changed\n"),
            "untracked" => repo.write_file("untracked.txt", "new\n"),
            _ => unreachable!(),
        }
        let before_status = repo.status_porcelain();
        let engine = engine_for(&repo);

        let merge_err = engine
            .merge_branch("feature", MergeOptions::default())
            .expect_err("dirty worktree blocks merge");
        assert!(
            matches!(&merge_err, MergeRebaseError::DirtyWorktree { .. }),
            "{state}: {merge_err:?}"
        );
        assert_eq!(merge_err.kind(), WriteErrorKind::Precondition);
        assert!(merge_err.dirty_status().is_some());
        assert_eq!(repo.head_oid(), head_before);
        assert!(detect_conflict_state(repo.path()).unwrap().is_none());
        assert!(!repo.path().join(".git").join("MERGE_HEAD").exists());
        assert_eq!(repo.status_porcelain(), before_status);

        // rebase 方向（检出 feature，main 有分叉提交）
        let repo = TestRepo::new_on_main();
        repo.commit_file("a.txt", "base\n", "base");
        repo.git(&["switch", "-q", "-c", "feature"]);
        repo.commit_file("b.txt", "feature\n", "feature");
        repo.git(&["switch", "-q", "main"]);
        repo.commit_file("c.txt", "main\n", "main");
        repo.git(&["switch", "-q", "feature"]);
        let head_before = repo.head_oid();
        match state {
            "staged" => repo.add_file("dirty.txt", "staged\n"),
            "unstaged" => repo.write_file("a.txt", "changed\n"),
            "untracked" => repo.write_file("untracked.txt", "new\n"),
            _ => unreachable!(),
        }
        let before_status = repo.status_porcelain();
        let engine = engine_for(&repo);

        let rebase_err = engine
            .rebase_onto("main", RebaseOptions::default())
            .expect_err("dirty worktree blocks rebase");
        assert!(
            matches!(&rebase_err, MergeRebaseError::DirtyWorktree { .. }),
            "{state}: {rebase_err:?}"
        );
        assert_eq!(rebase_err.kind(), WriteErrorKind::Precondition);
        assert_eq!(repo.head_oid(), head_before);
        assert!(detect_conflict_state(repo.path()).unwrap().is_none());
        assert!(!repo.path().join(".git").join("rebase-merge").exists());
        assert_eq!(repo.status_porcelain(), before_status);
    }
}

#[test]
fn allow_dirty_lets_merge_proceed_but_git_still_rejects_dirty_rebase() {
    // merge allow_dirty=true：非冲突 untracked 文件保留，merge 成功。
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo.git(&["switch", "-q", "-c", "feature"]);
    let feature = repo.commit_file("b.txt", "feature\n", "feature");
    repo.git(&["switch", "-q", "main"]);
    repo.write_file("notes.txt", "keep me\n");
    let engine = engine_for(&repo);
    let result = engine
        .merge_branch("feature", MergeOptions::default().with_allow_dirty(true))
        .expect("allow_dirty merge");
    assert_eq!(
        result.success().expect("clean").status,
        MergeStatus::FastForward
    );
    assert_eq!(repo.head_oid(), feature);
    assert_eq!(
        std::fs::read_to_string(repo.path().join("notes.txt")).unwrap(),
        "keep me\n"
    );

    // rebase allow_dirty=true：跳过本 crate 预检，但 git 自身拒绝 unstaged 改动。
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo.git(&["switch", "-q", "-c", "feature"]);
    repo.commit_file("b.txt", "feature\n", "feature");
    repo.git(&["switch", "-q", "main"]);
    repo.commit_file("c.txt", "main\n", "main");
    repo.git(&["switch", "-q", "feature"]);
    repo.write_file("a.txt", "dirty\n");
    let head_before = repo.head_oid();
    let engine = engine_for(&repo);
    let err = engine
        .rebase_onto("main", RebaseOptions::new().with_allow_dirty(true))
        .expect_err("git itself rejects unstaged changes during rebase");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    let write_error = expect_failed(err);
    assert!(
        write_error.message.to_ascii_lowercase().contains("rebase")
            || write_error
                .message
                .to_ascii_lowercase()
                .contains("unstaged"),
        "message: {}",
        write_error.message
    );
    assert_eq!(repo.head_oid(), head_before);
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert_eq!(
        std::fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "dirty\n"
    );
}

#[test]
fn in_progress_operations_block_merge_rebase_and_interactive_rebase() {
    // 1) merge 进行中
    let (repo, _base, _feature, _main) = conflict_repo();
    let engine = engine_for(&repo);
    expect_merge_conflict(
        engine
            .merge_branch("feature", MergeOptions::default())
            .expect("merge conflict"),
    );
    for err in [
        engine
            .merge_branch("feature", MergeOptions::default())
            .expect_err("merge blocked while merging"),
        engine
            .rebase_onto("feature", RebaseOptions::default())
            .expect_err("rebase blocked while merging"),
        engine
            .interactive_rebase("HEAD~1", vec![TodoItem::Pick(repo.head_oid())])
            .expect_err("interactive rebase blocked while merging"),
    ] {
        assert!(
            matches!(
                &err,
                MergeRebaseError::InProgress {
                    operation: OperationKind::Merge,
                    rebase_kind: None,
                    git_dir,
                } if git_dir.is_dir()
            ),
            "got {err:?}"
        );
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
    }
    engine.abort_merge().expect("abort merge");

    // 2) rebase 进行中
    let (repo, _base, _feature, _main) = conflict_repo();
    repo.git(&["switch", "-q", "feature"]);
    let engine = engine_for(&repo);
    expect_rebase_conflict(
        engine
            .rebase_onto("main", RebaseOptions::default())
            .expect("rebase conflict"),
    );
    let base_oid = repo.rev_oid("main");
    for err in [
        engine
            .merge_branch("main", MergeOptions::default())
            .expect_err("merge blocked while rebasing"),
        engine
            .rebase_onto("main", RebaseOptions::default())
            .expect_err("rebase blocked while rebasing"),
        engine
            .interactive_rebase(&base_oid.to_string(), vec![TodoItem::Pick(repo.head_oid())])
            .expect_err("interactive blocked while rebasing"),
    ] {
        assert!(
            matches!(
                &err,
                MergeRebaseError::InProgress {
                    operation: OperationKind::Rebase,
                    rebase_kind: Some(RebaseKind::Merge),
                    ..
                }
            ),
            "got {err:?}"
        );
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
    }
    engine.abort_rebase().expect("abort rebase");

    // 3) cherry-pick 进行中
    let repo = TestRepo::new_on_main();
    repo.commit_file("shared.txt", "base\n", "base");
    repo.git(&["switch", "-q", "-c", "feature"]);
    let feature_oid = repo.commit_file("shared.txt", "feature\n", "feature change");
    repo.git(&["switch", "-q", "main"]);
    repo.commit_file("shared.txt", "main\n", "main change");
    let pick = repo.git_output(&["cherry-pick", feature_oid.to_string().as_str()]);
    assert!(!pick.status.success(), "cherry-pick must conflict");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().unwrap().kind,
        OperationKind::CherryPick
    );
    let engine = engine_for(&repo);
    let head_before = repo.head_oid();
    for err in [
        engine
            .merge_branch("feature", MergeOptions::default())
            .expect_err("merge blocked during cherry-pick"),
        engine
            .rebase_onto("feature", RebaseOptions::default())
            .expect_err("rebase blocked during cherry-pick"),
    ] {
        assert!(
            matches!(
                &err,
                MergeRebaseError::InProgress {
                    operation: OperationKind::CherryPick,
                    ..
                }
            ),
            "got {err:?}"
        );
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
    }
    assert_eq!(repo.head_oid(), head_before);
}

#[test]
fn continue_and_abort_require_matching_operation_in_progress() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    let engine = engine_for(&repo);

    for err in [
        engine.continue_merge().expect_err("no merge"),
        engine.abort_merge().expect_err("no merge"),
    ] {
        assert!(matches!(
            &err,
            MergeRebaseError::NotInProgress {
                operation: OperationKind::Merge
            }
        ));
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
    }
    for err in [
        engine.continue_rebase().expect_err("no rebase"),
        engine.abort_rebase().expect_err("no rebase"),
    ] {
        assert!(matches!(
            &err,
            MergeRebaseError::NotInProgress {
                operation: OperationKind::Rebase
            }
        ));
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
    }

    // merge 进行中调用 rebase continue/abort → OperationMismatch
    let (repo, _base, _feature, _main) = conflict_repo();
    let engine = engine_for(&repo);
    expect_merge_conflict(
        engine
            .merge_branch("feature", MergeOptions::default())
            .expect("merge conflict"),
    );
    for err in [
        engine.continue_rebase().expect_err("mismatch"),
        engine.abort_rebase().expect_err("mismatch"),
    ] {
        assert!(matches!(
            &err,
            MergeRebaseError::OperationMismatch {
                requested: OperationKind::Rebase,
                detected: OperationKind::Merge,
            }
        ));
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
    }
    engine.abort_merge().expect("abort merge");

    // rebase 进行中调用 merge continue/abort → OperationMismatch
    let (repo, _base, _feature, _main) = conflict_repo();
    repo.git(&["switch", "-q", "feature"]);
    let engine = engine_for(&repo);
    expect_rebase_conflict(
        engine
            .rebase_onto("main", RebaseOptions::default())
            .expect("rebase conflict"),
    );
    for err in [
        engine.continue_merge().expect_err("mismatch"),
        engine.abort_merge().expect_err("mismatch"),
    ] {
        assert!(matches!(
            &err,
            MergeRebaseError::OperationMismatch {
                requested: OperationKind::Merge,
                detected: OperationKind::Rebase,
            }
        ));
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
    }
    engine.abort_rebase().expect("abort rebase");
}

#[test]
fn argv_plans_are_exact_and_never_contain_force_or_shell_concatenation() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    let engine = engine_for(&repo);
    let repo_arg = repo.path().to_string_lossy().into_owned();
    let base = vec!["git".to_owned(), "-C".to_owned(), repo_arg.clone()];

    let with = |tail: &[&str]| -> Vec<String> {
        let mut argv = base.clone();
        argv.extend(tail.iter().map(|part| (*part).to_owned()));
        argv
    };

    assert_eq!(
        engine.merge_argv("feature", MergeOptions::default()),
        with(&["merge", "--no-edit", "feature"])
    );
    assert_eq!(
        engine.merge_argv("feature", MergeOptions::no_ff()),
        with(&["merge", "--no-ff", "--no-edit", "feature"])
    );
    assert_eq!(
        engine.merge_argv("feature", MergeOptions::ff_only()),
        with(&["merge", "--ff-only", "--no-edit", "feature"])
    );
    assert_eq!(
        engine.merge_argv(
            "feature",
            MergeOptions::new().with_strategy(MergeStrategy::Default)
        ),
        with(&["merge", "--no-edit", "feature"])
    );
    assert_eq!(engine.rebase_argv("main"), with(&["rebase", "main"]));
    assert_eq!(
        engine.interactive_rebase_argv("main"),
        with(&["rebase", "-i", "main"])
    );
    assert_eq!(engine.continue_merge_argv(), with(&["merge", "--continue"]));
    assert_eq!(engine.abort_merge_argv(), with(&["merge", "--abort"]));
    assert_eq!(
        engine.continue_rebase_argv(),
        with(&["rebase", "--continue"])
    );
    assert_eq!(engine.abort_rebase_argv(), with(&["rebase", "--abort"]));

    let all_plans = vec![
        engine.merge_argv("feature", MergeOptions::default()),
        engine.merge_argv("feature", MergeOptions::no_ff()),
        engine.merge_argv("feature", MergeOptions::ff_only()),
        engine.rebase_argv("main"),
        engine.interactive_rebase_argv("main"),
        engine.continue_merge_argv(),
        engine.abort_merge_argv(),
        engine.continue_rebase_argv(),
        engine.abort_rebase_argv(),
    ];
    for argv in &all_plans {
        assert_eq!(&argv[..3], &base[..], "argv must start with git -C <repo>");
        for forbidden in [
            "--force",
            "-f",
            "--force-with-lease",
            "--no-verify",
            "--skip",
            "+",
        ] {
            assert!(
                !argv.iter().any(|part| part == forbidden),
                "argv {argv:?} must not contain {forbidden}"
            );
        }
        assert!(
            argv.iter()
                .all(|part| !part.contains("&&") && !part.contains(';') && !part.contains('|')),
            "argv must not contain shell metacharacters: {argv:?}"
        );
    }

    // 恶意 target/revision 保持为单个 argv 元素；不经过 shell，不产生文件。
    let malicious = "feature; touch pwned";
    let argv = engine.merge_argv(malicious, MergeOptions::default());
    assert_eq!(argv.len(), 6);
    assert_eq!(argv[5], malicious);
    let err = engine
        .merge_branch(malicious, MergeOptions::default())
        .expect_err("nonexistent revision must be rejected");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(!repo.path().join("pwned").exists());
    assert!(!repo.root().join("pwned").exists());

    // 前导 '-' 的 revision 在 spawn 前拒绝，避免被 git 当作选项。
    let head_before = repo.head_oid();
    let merge_err = engine
        .merge_branch("--abort", MergeOptions::default())
        .expect_err("option-like target rejected");
    let rebase_err = engine
        .rebase_onto("--continue", RebaseOptions::default())
        .expect_err("option-like upstream rejected");
    let interactive_err = engine
        .interactive_rebase("-i", vec![TodoItem::Pick(head_before)])
        .expect_err("option-like base rejected");
    for (target, err) in [
        ("--abort", merge_err),
        ("--continue", rebase_err),
        ("-i", interactive_err),
    ] {
        assert_eq!(
            err.kind(),
            WriteErrorKind::Precondition,
            "{target}: {err:?}"
        );
        let write_error = expect_failed(err);
        assert!(
            write_error.message.contains("must not start with '-'"),
            "{target}: {}",
            write_error.message
        );
    }
    assert_eq!(repo.head_oid(), head_before);
    assert!(repo.status_porcelain().is_empty());
}
