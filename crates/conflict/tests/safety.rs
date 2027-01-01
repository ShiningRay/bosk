mod common;

use common::TestRepo;
use conflict::{
    ConflictError, OperationKind, abort_operation, apply_resolution, continue_operation,
    detect_conflict_state, stage_resolved,
};

fn setup_simple_merge_conflict() -> (TestRepo, String) {
    let repo = TestRepo::init();
    repo.write_file("file.txt", "base\n");
    repo.commit_all("base");
    repo.git_ok(&["switch", "-c", "feature"]);
    repo.write_file("file.txt", "theirs\n");
    repo.commit_all("theirs");
    repo.git_ok(&["switch", "main"]);
    repo.write_file("file.txt", "ours\n");
    let head = repo.commit_all("ours");
    repo.git_fail(&["merge", "feature"]);
    (repo, head)
}

#[test]
fn apply_resolution_never_auto_stages_or_continues() {
    let (repo, main_head) = setup_simple_merge_conflict();
    let index_before = repo.git_ok(&["ls-files", "-u", "--", "file.txt"]);

    apply_resolution(repo.path(), "file.txt", "resolved\n").unwrap();
    assert_eq!(repo.read_file("file.txt"), "resolved\n");

    // 必须仍是 UU 冲突态；index 未被修改；HEAD 未动；merge 仍在进行中。
    assert_eq!(repo.status_for("file.txt"), "UU file.txt\n");
    assert_eq!(repo.status_porcelain(), "UU file.txt\n");
    assert_eq!(
        repo.git_ok(&["ls-files", "-u", "--", "file.txt"]),
        index_before,
        "apply_resolution must not touch the index (no git add)"
    );
    assert_eq!(repo.head(), main_head);
    assert!(!repo.unmerged().trim().is_empty());
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    // 显式 stage 只执行 `git add -- file.txt`，不触发 continue/commit。
    let stage = stage_resolved(repo.path(), "file.txt").unwrap();
    assert_eq!(stage.argv, vec!["add", "--", "file.txt"]);
    assert_eq!(repo.status_for("file.txt"), "M  file.txt\n");
    assert_eq!(repo.unmerged(), "");
    assert_eq!(repo.git_ok(&["show", ":file.txt"]), "resolved\n");
    assert_eq!(repo.head(), main_head);
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    // 显式 continue 才完成 merge。
    let continued = continue_operation(repo.path(), OperationKind::Merge).unwrap();
    assert_eq!(continued.argv, vec!["merge", "--continue"]);
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert!(repo.head() != main_head);
    assert_eq!(repo.git_ok(&["show", "HEAD:file.txt"]), "resolved\n");
    assert_eq!(repo.status_porcelain(), "");
}

#[test]
fn continue_without_resolving_fails_and_leaves_state_untouched() {
    let (repo, main_head) = setup_simple_merge_conflict();
    let err = continue_operation(repo.path(), OperationKind::Merge).unwrap_err();
    assert!(
        matches!(err, ConflictError::Git { .. }),
        "expected git failure, got {err:?}"
    );
    assert_eq!(repo.status_for("file.txt"), "UU file.txt\n");
    assert_eq!(repo.head(), main_head);
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    // 显式 abort 仍可恢复。
    abort_operation(repo.path(), OperationKind::Merge).unwrap();
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.read_file("file.txt"), "ours\n");
}

#[test]
fn continue_and_abort_validate_operation_kind() {
    let repo = TestRepo::init();
    repo.write_file("file.txt", "clean\n");
    repo.commit_all("base");

    let err = continue_operation(repo.path(), OperationKind::Merge).unwrap_err();
    assert!(
        matches!(
            err,
            ConflictError::NoOperationInProgress {
                requested: OperationKind::Merge,
                ..
            }
        ),
        "unexpected error: {err:?}"
    );
    let err = abort_operation(repo.path(), OperationKind::Rebase).unwrap_err();
    assert!(
        matches!(
            err,
            ConflictError::NoOperationInProgress {
                requested: OperationKind::Rebase,
                ..
            }
        ),
        "unexpected error: {err:?}"
    );

    let (conflicted, _head) = setup_simple_merge_conflict();
    let err = continue_operation(conflicted.path(), OperationKind::Rebase).unwrap_err();
    assert!(
        matches!(
            err,
            ConflictError::OperationMismatch {
                requested: OperationKind::Rebase,
                detected: OperationKind::Merge
            }
        ),
        "unexpected error: {err:?}"
    );
    // 错配调用不得改变当前 merge 状态。
    assert_eq!(conflicted.status_for("file.txt"), "UU file.txt\n");
    assert_eq!(
        detect_conflict_state(conflicted.path())
            .unwrap()
            .map(|s| s.kind),
        Some(OperationKind::Merge)
    );
}

#[test]
fn non_repository_paths_report_not_a_repository() {
    let dir = std::env::temp_dir().join(format!("bosk-conflict-not-a-repo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let err = detect_conflict_state(&dir).unwrap_err();
    assert!(
        matches!(err, ConflictError::NotARepository { .. }),
        "expected NotARepository, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
