//! 真实 git 临时仓库端到端测试：交互式 rebase（`git rebase -i` + 自定义
//! `GIT_SEQUENCE_EDITOR` / `GIT_EDITOR`）的重排、reword、squash、fixup、drop、
//! 混合操作、冲突暂停后的 continue/abort（含跨 continue 保留 reword 状态）与
//! todo 校验、脏工作区保护。

mod common;

use common::TestRepo;
use conflict::{OperationKind, apply_resolution, detect_conflict_state, stage_resolved};
use git_engine::{Oid, WriteErrorKind};
use git_write::{GitCliWriteEngine, MergeRebaseError, RebaseResult, TodoItem};

fn engine_for(repo: &TestRepo) -> GitCliWriteEngine {
    GitCliWriteEngine::new(repo.path()).with_temp_dir(repo.tmp_dir())
}

/// 在 `main` 上创建 base 提交，再依次提交 `(file, content, message)`。
/// 返回 `(repo, base_oid, commit_oids)`，HEAD 在 `main` 且指向最后一个提交。
fn linear_repo(commits: &[(&str, &str, &str)]) -> (TestRepo, Oid, Vec<Oid>) {
    let repo = TestRepo::new_on_main();
    let base = repo.commit_file("a.txt", "base\n", "base");
    let mut oids = Vec::new();
    for (file, content, message) in commits {
        oids.push(repo.commit_file(file, content, message));
    }
    (repo, base, oids)
}

fn expect_completed(result: RebaseResult) -> git_write::RebaseSuccess {
    match result {
        RebaseResult::Completed(success) => success,
        RebaseResult::Conflict(info) => panic!("expected completion, got conflict {info:?}"),
    }
}

fn expect_conflict(result: RebaseResult) -> git_write::ConflictInfo {
    match result {
        RebaseResult::Conflict(info) => info,
        RebaseResult::Completed(success) => panic!("expected conflict, got completed {success:?}"),
    }
}

#[test]
fn interactive_rebase_reorders_commits_and_preserves_content() {
    let (repo, base, oids) = linear_repo(&[
        ("b.txt", "b\n", "B commit"),
        ("c.txt", "c\n", "C commit"),
        ("d.txt", "d\n", "D commit"),
    ]);
    let engine = engine_for(&repo);
    let base_arg = base.to_string();

    // 原顺序 B, C, D → 重排为 D, B, C
    let result = engine
        .interactive_rebase(
            &base_arg,
            vec![
                TodoItem::Pick(oids[2]),
                TodoItem::Pick(oids[0]),
                TodoItem::Pick(oids[1]),
            ],
        )
        .expect("reorder interactive rebase");
    let success = expect_completed(result);
    assert_eq!(repo.head_oid(), success.head);
    assert_eq!(
        repo.log_subjects("HEAD"),
        vec!["base", "D commit", "B commit", "C commit"]
    );
    assert_eq!(repo.rev_count(), "4");
    assert_eq!(repo.parent_count("HEAD"), 1);
    assert_eq!(repo.parent_count("HEAD~1"), 1);
    assert_eq!(repo.parent_count("HEAD~2"), 1);
    assert_eq!(
        repo.tree_files("HEAD"),
        vec!["a.txt", "b.txt", "c.txt", "d.txt"]
    );
    // 每个提交只包含到该步为止应存在的文件。
    assert_eq!(repo.tree_files("HEAD~2"), vec!["a.txt", "d.txt"]);
    assert_eq!(repo.tree_files("HEAD~1"), vec!["a.txt", "b.txt", "d.txt"]);
    assert_eq!(repo.file_at("HEAD", "b.txt").as_deref(), Some("b\n"));
    assert_eq!(repo.file_at("HEAD", "c.txt").as_deref(), Some("c\n"));
    assert_eq!(repo.file_at("HEAD", "d.txt").as_deref(), Some("d\n"));
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(repo.status_porcelain().is_empty());
    assert!(
        repo.tmp_is_empty(),
        "editor state must be cleaned after completion"
    );
}

#[test]
fn interactive_rebase_reword_rewrites_message_without_shell_evaluation() {
    let (repo, base, oids) =
        linear_repo(&[("b.txt", "b\n", "B commit"), ("c.txt", "c\n", "C commit")]);
    // 若意外使用 core.editor，git 会失败；实际应使用本 crate 的 GIT_EDITOR 脚本。
    repo.git(&["config", "core.editor", "false"]);
    let engine = engine_for(&repo);
    let base_arg = base.to_string();
    let new_message = "Rewritten C\n\nbody with $(touch pwned) and `id`\n";

    let result = engine
        .interactive_rebase(
            &base_arg,
            vec![
                TodoItem::Pick(oids[0]),
                TodoItem::Reword(oids[1], new_message.to_owned()),
            ],
        )
        .expect("reword interactive rebase");
    expect_completed(result);
    assert_eq!(repo.head_message(), new_message);
    assert_eq!(
        repo.log_subjects("HEAD"),
        vec!["base", "B commit", "Rewritten C"]
    );
    assert_eq!(repo.file_at("HEAD", "b.txt").as_deref(), Some("b\n"));
    assert_eq!(repo.file_at("HEAD", "c.txt").as_deref(), Some("c\n"));
    // reword 消息仅作为数据写入消息文件，绝不经 shell 求值。
    assert!(!repo.path().join("pwned").exists());
    assert!(!repo.root().join("pwned").exists());
    assert!(repo.tmp_is_empty());
}

#[test]
fn interactive_rebase_squash_combines_commits_and_keeps_both_messages() {
    let (repo, base, oids) =
        linear_repo(&[("b.txt", "b\n", "B commit"), ("c.txt", "c\n", "C commit")]);
    let engine = engine_for(&repo);
    let base_arg = base.to_string();

    let result = engine
        .interactive_rebase(
            &base_arg,
            vec![TodoItem::Pick(oids[0]), TodoItem::Squash(oids[1])],
        )
        .expect("squash interactive rebase");
    expect_completed(result);
    assert_eq!(repo.rev_count(), "2");
    assert_eq!(repo.parent_count("HEAD"), 1);
    assert_eq!(repo.tree_files("HEAD"), vec!["a.txt", "b.txt", "c.txt"]);
    assert_eq!(repo.file_at("HEAD", "b.txt").as_deref(), Some("b\n"));
    assert_eq!(repo.file_at("HEAD", "c.txt").as_deref(), Some("c\n"));
    let message = repo.head_message();
    assert!(
        message.contains("B commit") && message.contains("C commit"),
        "squash message must keep both messages: {message:?}"
    );
    assert!(repo.tmp_is_empty());
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
}

#[test]
fn interactive_rebase_fixup_combines_commits_and_discards_second_message() {
    let (repo, base, oids) =
        linear_repo(&[("b.txt", "b\n", "B commit"), ("c.txt", "c\n", "C commit")]);
    let engine = engine_for(&repo);
    let base_arg = base.to_string();

    let result = engine
        .interactive_rebase(
            &base_arg,
            vec![TodoItem::Pick(oids[0]), TodoItem::Fixup(oids[1])],
        )
        .expect("fixup interactive rebase");
    expect_completed(result);
    assert_eq!(repo.rev_count(), "2");
    assert_eq!(repo.parent_count("HEAD"), 1);
    assert_eq!(repo.tree_files("HEAD"), vec!["a.txt", "b.txt", "c.txt"]);
    let message = repo.head_message();
    assert!(message.contains("B commit"), "message: {message:?}");
    assert!(
        !message.contains("C commit"),
        "fixup must discard the second commit message: {message:?}"
    );
    assert!(repo.tmp_is_empty());
}

#[test]
fn interactive_rebase_drop_removes_commit_and_its_changes() {
    let (repo, base, oids) = linear_repo(&[
        ("b.txt", "b\n", "B commit"),
        ("c.txt", "c\n", "C commit"),
        ("d.txt", "d\n", "D commit"),
    ]);
    let engine = engine_for(&repo);
    let base_arg = base.to_string();

    let result = engine
        .interactive_rebase(
            &base_arg,
            vec![
                TodoItem::Pick(oids[0]),
                TodoItem::Drop(oids[1]),
                TodoItem::Pick(oids[2]),
            ],
        )
        .expect("drop interactive rebase");
    expect_completed(result);
    assert_eq!(
        repo.log_subjects("HEAD"),
        vec!["base", "B commit", "D commit"]
    );
    assert_eq!(repo.rev_count(), "3");
    assert_eq!(repo.tree_files("HEAD"), vec!["a.txt", "b.txt", "d.txt"]);
    assert_eq!(repo.file_at("HEAD", "c.txt"), None);
    assert_eq!(repo.file_at("HEAD", "b.txt").as_deref(), Some("b\n"));
    assert_eq!(repo.file_at("HEAD", "d.txt").as_deref(), Some("d\n"));
    assert!(repo.tmp_is_empty());
}

#[test]
fn interactive_rebase_mixed_reorder_reword_squash_and_drop() {
    let (repo, base, oids) = linear_repo(&[
        ("b.txt", "b\n", "B commit"),
        ("c.txt", "c\n", "C commit"),
        ("d.txt", "d\n", "D commit"),
        ("e.txt", "e\n", "E commit"),
    ]);
    let engine = engine_for(&repo);
    let base_arg = base.to_string();

    // 原 B, C, D, E → reword(D) 提前、B+C squash、E drop。
    let result = engine
        .interactive_rebase(
            &base_arg,
            vec![
                TodoItem::Reword(oids[2], "D reworded\n\nreword body\n".to_owned()),
                TodoItem::Pick(oids[0]),
                TodoItem::Squash(oids[1]),
                TodoItem::Drop(oids[3]),
            ],
        )
        .expect("mixed interactive rebase");
    expect_completed(result);
    assert_eq!(
        repo.log_subjects("HEAD"),
        vec!["base", "D reworded", "B commit"]
    );
    assert_eq!(repo.rev_count(), "3");
    assert_eq!(
        repo.tree_files("HEAD"),
        vec!["a.txt", "b.txt", "c.txt", "d.txt"]
    );
    assert_eq!(repo.file_at("HEAD", "e.txt"), None);
    let message = repo.head_message();
    assert!(
        message.contains("B commit") && message.contains("C commit"),
        "squash message must keep both messages: {message:?}"
    );
    let reword_message = repo.git(&["log", "-1", "--format=%B", "HEAD~1"]);
    assert_eq!(reword_message.trim_end(), "D reworded\n\nreword body");
    assert!(repo.tmp_is_empty());
}

/// 构造交互式 rebase 冲突夹具：main 与 feature 都改 `f.txt`，feature 上还有
/// 后续提交 C（将被 reword）与 D。返回 `(repo, feature_oids, feature_head)`，
/// 当前检出 feature。
fn interactive_conflict_repo() -> (TestRepo, Vec<Oid>, Oid) {
    let repo = TestRepo::new_on_main();
    repo.commit_file("f.txt", "base\n", "base");
    repo.commit_file("keep.txt", "keep\n", "keep");
    repo.git(&["switch", "-q", "-c", "feature"]);
    let b = repo.commit_file("f.txt", "feature\n", "B commit");
    let c = repo.commit_file("c.txt", "c\n", "C commit");
    let d = repo.commit_file("d.txt", "d\n", "D commit");
    repo.git(&["switch", "-q", "main"]);
    repo.commit_file("f.txt", "main\n", "main change");
    repo.git(&["switch", "-q", "feature"]);
    let feature_head = repo.head_oid();
    (repo, vec![b, c, d], feature_head)
}

#[test]
fn interactive_rebase_conflict_pauses_and_continue_keeps_pending_reword_state() {
    let (repo, oids, _feature_head) = interactive_conflict_repo();
    let engine = engine_for(&repo);
    let todo = vec![
        TodoItem::Pick(oids[0]),
        TodoItem::Reword(oids[1], "C reworded\n".to_owned()),
        TodoItem::Pick(oids[2]),
    ];

    let result = engine
        .interactive_rebase("main", todo)
        .expect("interactive rebase stops at conflict");
    let info = expect_conflict(result);
    assert_eq!(info.state.kind, OperationKind::Rebase);
    assert_eq!(info.paths(), vec!["f.txt"]);
    assert!(
        !repo.tmp_is_empty(),
        "editor state must persist while interactive rebase is paused"
    );
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().unwrap().kind,
        OperationKind::Rebase
    );

    apply_resolution(repo.path(), "f.txt", "resolved\n").expect("apply resolution");
    stage_resolved(repo.path(), "f.txt").expect("stage resolved");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().unwrap().kind,
        OperationKind::Rebase
    );

    let done = engine
        .continue_rebase()
        .expect("continue interactive rebase");
    let success = expect_completed(done);
    assert_eq!(repo.head_oid(), success.head);
    assert_eq!(
        repo.log_subjects("HEAD"),
        vec![
            "base",
            "keep",
            "main change",
            "B commit",
            "C reworded",
            "D commit"
        ]
    );
    assert_eq!(repo.file_at("HEAD", "f.txt").as_deref(), Some("resolved\n"));
    assert_eq!(repo.file_at("HEAD", "c.txt").as_deref(), Some("c\n"));
    assert_eq!(repo.file_at("HEAD", "d.txt").as_deref(), Some("d\n"));
    assert_eq!(repo.parent_count("HEAD"), 1);
    assert_eq!(repo.parent_count("HEAD~1"), 1);
    assert_eq!(repo.parent_count("HEAD~2"), 1);
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(repo.status_porcelain().is_empty());
    assert!(
        repo.tmp_is_empty(),
        "editor state must be cleaned after continue completes"
    );
}

#[test]
fn interactive_rebase_conflict_abort_restores_branch_and_cleans_editor_state() {
    let (repo, oids, feature_head) = interactive_conflict_repo();
    let engine = engine_for(&repo);
    let todo = vec![
        TodoItem::Pick(oids[0]),
        TodoItem::Reword(oids[1], "C reworded\n".to_owned()),
        TodoItem::Pick(oids[2]),
    ];

    let info = expect_conflict(
        engine
            .interactive_rebase("main", todo)
            .expect("interactive rebase stops at conflict"),
    );
    assert_eq!(info.paths(), vec!["f.txt"]);
    assert!(!repo.tmp_is_empty());

    let aborted = engine.abort_rebase().expect("abort interactive rebase");
    assert_eq!(aborted.head, feature_head);
    assert_eq!(repo.head_oid(), feature_head);
    assert_eq!(
        repo.git(&["symbolic-ref", "--short", "HEAD"]).trim(),
        "feature"
    );
    assert_eq!(repo.file_at("HEAD", "f.txt").as_deref(), Some("feature\n"));
    assert_eq!(
        std::fs::read_to_string(repo.path().join("f.txt")).unwrap(),
        "feature\n"
    );
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(repo.status_porcelain().is_empty());
    assert!(
        repo.tmp_is_empty(),
        "editor state must be cleaned after abort"
    );

    let err = engine
        .continue_rebase()
        .expect_err("no rebase in progress after abort");
    assert!(matches!(
        &err,
        MergeRebaseError::NotInProgress {
            operation: OperationKind::Rebase
        }
    ));
}

#[test]
fn interactive_rebase_rejects_invalid_todo_before_touching_repo() {
    let (repo, base, oids) =
        linear_repo(&[("b.txt", "b\n", "B commit"), ("c.txt", "c\n", "C commit")]);
    let head_before = repo.head_oid();
    let engine = engine_for(&repo);
    let base_arg = base.to_string();
    let cases: Vec<(&str, Vec<TodoItem>)> = vec![
        ("empty todo", vec![]),
        ("first squash", vec![TodoItem::Squash(oids[1])]),
        ("first fixup", vec![TodoItem::Fixup(oids[1])]),
        (
            "empty reword",
            vec![TodoItem::Reword(oids[0], String::new())],
        ),
        (
            "whitespace reword",
            vec![TodoItem::Reword(oids[0], "  \n\t ".to_owned())],
        ),
        (
            "nul reword",
            vec![TodoItem::Reword(oids[0], "msg\0hidden".to_owned())],
        ),
        (
            "duplicate oid",
            vec![TodoItem::Pick(oids[0]), TodoItem::Drop(oids[0])],
        ),
    ];
    for (label, todo) in cases {
        let err = engine.interactive_rebase(&base_arg, todo).expect_err(label);
        assert!(
            matches!(&err, MergeRebaseError::InvalidTodo { .. }),
            "{label}: {err:?}"
        );
        assert_eq!(err.kind(), WriteErrorKind::Precondition, "{label}");
        assert_eq!(repo.head_oid(), head_before, "{label}");
        assert!(
            detect_conflict_state(repo.path()).unwrap().is_none(),
            "{label}"
        );
        assert!(
            repo.tmp_is_empty(),
            "{label}: invalid todo must not leave editor state behind"
        );
        assert!(repo.status_porcelain().is_empty(), "{label}");
    }

    // 非法 base revision 在 spawn 前拒绝（空串）。
    let err = engine
        .interactive_rebase("", vec![TodoItem::Pick(oids[0])])
        .expect_err("empty base rejected");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert_eq!(repo.head_oid(), head_before);
    assert!(repo.tmp_is_empty());
}

#[test]
fn interactive_rebase_respects_dirty_worktree_guard() {
    let (repo, _base, oids) = linear_repo(&[("b.txt", "b\n", "B commit")]);
    let head_before = repo.head_oid();
    repo.write_file("untracked.txt", "new\n");
    let engine = engine_for(&repo);

    let err = engine
        .interactive_rebase("main", vec![TodoItem::Pick(oids[0])])
        .expect_err("dirty worktree blocks interactive rebase");
    assert!(
        matches!(&err, MergeRebaseError::DirtyWorktree { .. }),
        "got {err:?}"
    );
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert_eq!(repo.head_oid(), head_before);
    assert!(detect_conflict_state(repo.path()).unwrap().is_none());
    assert!(
        repo.tmp_is_empty(),
        "preflight rejection must not leave editor state behind"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("untracked.txt")).unwrap(),
        "new\n"
    );
}
