mod common;

use common::TestRepo;
use conflict::{
    OperationKind, abort_operation, detect_conflict_state, list_conflicts, read_three_way_file,
};

#[test]
fn detects_and_aborts_cherry_pick_conflict() {
    let repo = TestRepo::init();
    repo.write_file("file.txt", "base\n");
    repo.commit_all("base");
    repo.git_ok(&["switch", "-c", "feature"]);
    repo.write_file("file.txt", "feature\n");
    let feature_commit = repo.commit_all("feature change");
    repo.git_ok(&["switch", "main"]);
    repo.write_file("file.txt", "main\n");
    let main_head = repo.commit_all("main change");
    repo.git_fail(&["cherry-pick", &feature_commit]);

    let state = detect_conflict_state(repo.path()).unwrap().unwrap();
    assert_eq!(state.kind, OperationKind::CherryPick);
    assert_eq!(state.rebase_kind, None);
    let entries = list_conflicts(repo.path()).unwrap();
    assert_eq!(entries.len(), 1);
    let twf = read_three_way_file(repo.path(), "file.txt").unwrap();
    assert_eq!(twf.ours.as_deref(), Some("main\n"));
    assert_eq!(twf.theirs.as_deref(), Some("feature\n"));

    let aborted = abort_operation(repo.path(), OperationKind::CherryPick).unwrap();
    assert_eq!(aborted.argv, vec!["cherry-pick", "--abort"]);
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.head(), main_head);
    assert_eq!(repo.read_file("file.txt"), "main\n");
    assert_eq!(repo.status_porcelain(), "");
}

#[test]
fn detects_and_aborts_revert_conflict() {
    let repo = TestRepo::init();
    repo.write_file("file.txt", "base\n");
    repo.commit_all("base");
    repo.write_file("file.txt", "first\n");
    let first_commit = repo.commit_all("first change");
    repo.write_file("file.txt", "second\n");
    let second_head = repo.commit_all("second change");
    repo.git_fail(&["revert", "--no-edit", &first_commit]);

    let state = detect_conflict_state(repo.path()).unwrap().unwrap();
    assert_eq!(state.kind, OperationKind::Revert);
    assert_eq!(state.rebase_kind, None);
    let entries = list_conflicts(repo.path()).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, "file.txt");
    let twf = read_three_way_file(repo.path(), "file.txt").unwrap();
    assert!(twf.base.is_some());
    assert!(twf.ours.is_some());
    assert!(twf.theirs.is_some());

    let aborted = abort_operation(repo.path(), OperationKind::Revert).unwrap();
    assert_eq!(aborted.argv, vec!["revert", "--abort"]);
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.head(), second_head);
    assert_eq!(repo.read_file("file.txt"), "second\n");
    assert_eq!(repo.status_porcelain(), "");
}

#[test]
fn clean_repository_has_no_operation_state() {
    let repo = TestRepo::init();
    repo.write_file("file.txt", "clean\n");
    repo.commit_all("base");
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert!(list_conflicts(repo.path()).unwrap().is_empty());
}
