//! 真实临时 git 仓库端到端测试：stash push / list / apply / pop / drop、
//! 冲突保留语义、错误映射、WriteOp 对接与 argv 精确断言。

mod common;

use std::fs;

use common::TestRepo;
use git_engine::{GitWriteEngine, WriteErrorKind, WriteEvent, WriteOp};
use git_write::{
    DEFAULT_STASH_REF, GitCliWriteEngine, StashApplyResult, StashDropOutcome, StashError,
    StashPushOptions, StashPushResult,
};

fn engine_for(repo: &TestRepo) -> GitCliWriteEngine {
    GitCliWriteEngine::new(repo.path()).with_temp_dir(repo.tmp_dir())
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

fn init_repo() -> TestRepo {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo
}

fn created_outcome(result: StashPushResult) -> git_write::StashPushOutcome {
    match result {
        StashPushResult::Created(outcome) => outcome,
        StashPushResult::NoChanges { stdout } => {
            panic!("expected created stash, got NoChanges: {stdout}")
        }
    }
}

fn setup_conflict_stash(repo: &TestRepo, engine: &GitCliWriteEngine) -> String {
    repo.write_file("a.txt", "stashed\n");
    let outcome = created_outcome(
        engine
            .stash_push(StashPushOptions::new().with_message("conflict stash"))
            .expect("push conflict stash"),
    );
    repo.write_file("a.txt", "committed\n");
    repo.git(&["commit", "-q", "-am", "diverge"]);
    outcome.oid
}

#[test]
fn stash_push_creates_named_stash_and_list_reports_entry() {
    let repo = init_repo();
    let engine = engine_for(&repo);
    repo.write_file("a.txt", "changed\n");

    let result = engine
        .stash_push(StashPushOptions::new().with_message("wip: rename"))
        .expect("stash push named");
    assert!(result.is_created());
    let outcome = result.outcome().expect("created outcome");
    assert_eq!(outcome.stash_ref, "stash@{0}");
    assert_eq!(outcome.message, "On main: wip: rename");
    assert_eq!(
        outcome.oid,
        repo.git(&["rev-parse", "refs/stash"]).trim(),
        "returned oid must be refs/stash"
    );
    assert!(outcome.timestamp > 0, "timestamp must be positive");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "base\n"
    );
    assert_eq!(repo.status_porcelain(), "");

    let list = engine.stash_list().expect("stash list");
    assert_eq!(list.len(), 1);
    let entry = &list[0];
    assert_eq!(entry.stash_ref, outcome.stash_ref);
    assert_eq!(entry.index, 0);
    assert_eq!(entry.oid, outcome.oid);
    assert_eq!(entry.message, outcome.message);
    assert_eq!(entry.timestamp, outcome.timestamp);
}

#[test]
fn stash_push_untracked_flag_and_default_wip_message() {
    let repo = init_repo();
    let engine = engine_for(&repo);
    repo.write_file("a.txt", "changed tracked\n");
    repo.write_file("u1.txt", "untracked one\n");

    // 默认不含 untracked：只 stash 跟踪文件，u1.txt 仍留在工作区。
    let first = created_outcome(
        engine
            .stash_push(StashPushOptions::new())
            .expect("default stash push"),
    );
    assert_eq!(first.stash_ref, "stash@{0}");
    assert!(
        first.message.starts_with("WIP on main: "),
        "default git WIP message expected, got {:?}",
        first.message
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "base\n"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("u1.txt")).unwrap(),
        "untracked one\n"
    );

    // -u 覆盖 untracked（含此前遗留的 u1.txt 与新建的 u2.txt）。
    repo.write_file("a.txt", "changed again\n");
    repo.write_file("u2.txt", "untracked two\n");
    let second = created_outcome(
        engine
            .stash_push(
                StashPushOptions::new()
                    .with_include_untracked(true)
                    .with_message("autobak: 2027-01-02"),
            )
            .expect("stash push -u -m"),
    );
    assert_eq!(second.stash_ref, "stash@{0}");
    assert_eq!(second.message, "On main: autobak: 2027-01-02");
    assert!(!repo.path().join("u1.txt").exists());
    assert!(!repo.path().join("u2.txt").exists());
    assert_eq!(repo.status_porcelain(), "");

    let list = engine.stash_list().expect("stash list");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].stash_ref, "stash@{0}");
    assert_eq!(list[0].message, "On main: autobak: 2027-01-02");
    assert_eq!(list[1].stash_ref, "stash@{1}");
    assert_eq!(list[1].oid, first.oid);
    assert!(list[1].message.starts_with("WIP on main: "));
    let untracked_tree = repo.git(&["ls-tree", "-r", "--name-only", "stash@{0}^3"]);
    assert!(untracked_tree.contains("u1.txt"));
    assert!(untracked_tree.contains("u2.txt"));
}

#[test]
fn stash_push_without_local_changes_is_noop_and_untracked_only_needs_u() {
    let repo = init_repo();
    let engine = engine_for(&repo);

    let clean = engine
        .stash_push(StashPushOptions::new())
        .expect("push on clean repo");
    assert!(clean.is_no_changes());
    assert!(clean.outcome().is_none());
    assert!(
        clean.stdout().contains("No local changes to save"),
        "expected git no-op message, got {:?}",
        clean.stdout()
    );
    assert!(engine.stash_list().unwrap().is_empty());
    assert!(
        !repo
            .git_output(&["rev-parse", "--verify", "refs/stash"])
            .status
            .success(),
        "no stash ref should be created"
    );

    // 仅有 untracked 时，不带 -u 仍是 no-op。
    repo.write_file("u.txt", "only untracked\n");
    let untracked_only = engine
        .stash_push(StashPushOptions::new().with_message("must not create"))
        .expect("push untracked only without -u");
    assert!(untracked_only.is_no_changes());
    assert!(repo.path().join("u.txt").exists());
    assert!(engine.stash_list().unwrap().is_empty());

    // 带 -u 才创建。
    let with_u = engine
        .stash_push(StashPushOptions::new().with_include_untracked(true))
        .expect("push untracked with -u");
    assert!(with_u.is_created());
    assert!(!repo.path().join("u.txt").exists());
    assert_eq!(engine.stash_list().unwrap().len(), 1);
}

#[test]
fn stash_push_pathspec_stashes_only_matching_paths() {
    let repo = init_repo();
    let engine = engine_for(&repo);
    let repo_str = repo.path().to_string_lossy().into_owned();
    repo.commit_file("b.txt", "base b\n", "add b");
    repo.write_file("a.txt", "changed a\n");
    repo.write_file("b.txt", "changed b\n");

    let outcome = created_outcome(
        engine
            .stash_push(
                StashPushOptions::new()
                    .with_message("path only")
                    .with_paths(["a.txt"]),
            )
            .expect("stash push pathspec"),
    );
    assert_eq!(outcome.message, "On main: path only");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "base\n"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("b.txt")).unwrap(),
        "changed b\n"
    );
    assert_eq!(repo.git(&["diff", "--name-only"]).trim(), "b.txt");
    assert_eq!(
        repo.git(&["stash", "show", "--name-only", "stash@{0}"])
            .trim(),
        "a.txt"
    );

    let expected_argv = argv(&[
        "git",
        "-C",
        &repo_str,
        "stash",
        "push",
        "-m",
        "path only",
        "--",
        "a.txt",
    ]);
    assert_eq!(
        engine.stash_push_argv(
            &StashPushOptions::new()
                .with_message("path only")
                .with_paths(["a.txt"])
        ),
        expected_argv
    );
    assert_eq!(expected_argv[5], "-m");
    assert_eq!(expected_argv[7], "--");
    assert_eq!(expected_argv[8], "a.txt");
}

#[test]
fn stash_list_orders_multiple_entries_with_refs_indexes_and_time() {
    let repo = init_repo();
    let engine = engine_for(&repo);
    let mut oids = Vec::new();
    for message in ["s1", "s2", "s3"] {
        repo.write_file("a.txt", &format!("{message}\n"));
        let outcome = created_outcome(
            engine
                .stash_push(StashPushOptions::new().with_message(message))
                .expect("named push"),
        );
        oids.push(outcome.oid);
    }

    let list = engine.stash_list().expect("list stashes");
    assert_eq!(list.len(), 3);
    assert_eq!(list[0].stash_ref, "stash@{0}");
    assert_eq!(list[0].index, 0);
    assert_eq!(list[0].message, "On main: s3");
    assert_eq!(list[0].oid, oids[2]);
    assert_eq!(list[1].stash_ref, "stash@{1}");
    assert_eq!(list[1].index, 1);
    assert_eq!(list[1].message, "On main: s2");
    assert_eq!(list[1].oid, oids[1]);
    assert_eq!(list[2].stash_ref, "stash@{2}");
    assert_eq!(list[2].index, 2);
    assert_eq!(list[2].message, "On main: s1");
    assert_eq!(list[2].oid, oids[0]);
    for (index, entry) in list.iter().enumerate() {
        assert!(entry.timestamp > 0);
        assert_eq!(
            entry.oid,
            repo.git(&["rev-parse", &format!("stash@{{{index}}}")])
                .trim()
        );
    }
    assert_eq!(DEFAULT_STASH_REF, "stash@{0}");
}

#[test]
fn stash_apply_keeps_stash_and_pop_drops_it_with_explicit_and_default_refs() {
    let repo = init_repo();
    let engine = engine_for(&repo);

    repo.write_file("a.txt", "first\n");
    let first = created_outcome(
        engine
            .stash_push(StashPushOptions::new().with_message("first"))
            .expect("first stash"),
    );
    repo.write_file("a.txt", "second\n");
    let second = created_outcome(
        engine
            .stash_push(StashPushOptions::new().with_message("second"))
            .expect("second stash"),
    );

    // apply 显式 stash@{1}：不删除 stash。
    let applied = engine
        .stash_apply(Some("stash@{1}"))
        .expect("apply stash@{1}");
    let StashApplyResult::Applied(applied) = applied else {
        panic!("apply must succeed cleanly");
    };
    assert!(applied.stash_preserved);
    assert_eq!(applied.stash_ref, "stash@{1}");
    assert_eq!(applied.oid, first.oid);
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "first\n"
    );
    let list = engine.stash_list().unwrap();
    assert_eq!(list.len(), 2);
    assert!(list.iter().any(|entry| entry.oid == first.oid));

    repo.git(&["reset", "-q", "--hard", "HEAD"]);

    // pop 显式 stash@{0}：成功后 drop，stash_preserved=false。
    let popped = engine.stash_pop(Some("stash@{0}")).expect("pop stash@{0}");
    let StashApplyResult::Applied(popped) = popped else {
        panic!("pop must succeed cleanly");
    };
    assert!(!popped.stash_preserved);
    assert_eq!(popped.stash_ref, "stash@{0}");
    assert_eq!(popped.oid, second.oid);
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "second\n"
    );
    let list = engine.stash_list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].oid, first.oid);
    assert_eq!(list[0].stash_ref, "stash@{0}");

    repo.git(&["reset", "-q", "--hard", "HEAD"]);

    // pop 缺省 ref：等价 stash@{0}。
    let popped = engine.stash_pop(None).expect("pop default stash@{0}");
    let StashApplyResult::Applied(popped) = popped else {
        panic!("default pop must succeed cleanly");
    };
    assert_eq!(popped.stash_ref, "stash@{0}");
    assert!(!popped.stash_preserved);
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "first\n"
    );
    assert!(engine.stash_list().unwrap().is_empty());

    // 空列表上 apply 默认 ref → NotFound。
    let err = engine
        .stash_apply(None)
        .expect_err("apply on empty stash list");
    assert!(matches!(err, StashError::NotFound { .. }), "got {err:?}");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(err.to_string().contains("stash@{0}"));
}

#[test]
fn stash_pop_conflict_preserves_stash_and_reports_conflict_files() {
    let repo = init_repo();
    let engine = engine_for(&repo);
    let stash_oid = setup_conflict_stash(&repo, &engine);

    let result = engine.stash_pop(None).expect("pop returns conflict result");
    let StashApplyResult::Conflict(conflict) = result else {
        panic!("expected conflict, got {result:?}");
    };
    assert_eq!(conflict.stash_ref, "stash@{0}");
    assert_eq!(conflict.oid, stash_oid);
    assert!(
        conflict.stash_preserved,
        "pop conflict must keep stash entry"
    );
    assert!(conflict.is_stash_preserved());
    assert_eq!(conflict.exit_code, Some(1));
    assert_eq!(conflict.files.len(), 1);
    let entry = &conflict.files[0];
    assert_eq!(entry.path, "a.txt");
    assert!(entry.base_oid.as_deref().is_some_and(|oid| oid.len() == 40));
    assert!(entry.ours_oid.as_deref().is_some_and(|oid| oid.len() == 40));
    assert!(
        entry
            .theirs_oid
            .as_deref()
            .is_some_and(|oid| oid.len() == 40)
    );
    assert!(
        conflict.state.is_none(),
        "stash conflict does not create MERGE_HEAD/rebase markers"
    );
    assert_eq!(conflict.paths(), vec!["a.txt"]);
    let combined = format!("{}\n{}", conflict.stdout, conflict.stderr);
    assert!(
        combined.contains("CONFLICT"),
        "output should explain conflict: {combined:?}"
    );
    assert!(
        combined.contains("stash entry is kept"),
        "output should mention kept stash: {combined:?}"
    );

    // stash 仍在 list 中且 oid 不变。
    let list = engine.stash_list().expect("list after conflict");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].oid, stash_oid);
    assert_eq!(list[0].message, "On main: conflict stash");
    assert!(repo.git(&["stash", "list"]).contains("conflict stash"));

    // 冲突态可检出：index unmerged + 工作区冲突标记。
    let unmerged = repo.git(&["ls-files", "-u"]);
    assert_eq!(unmerged.lines().count(), 3);
    assert!(unmerged.lines().all(|line| line.ends_with("\ta.txt")));
    assert!(repo.status_porcelain().contains("UU a.txt"));
    let content = fs::read_to_string(repo.path().join("a.txt")).unwrap();
    assert!(content.contains("<<<<<<<"));
    assert!(content.contains("======="));
    assert!(content.contains(">>>>>>>"));

    // 冲突后仍可显式 drop，stash 被删除。
    let dropped = engine.stash_drop(None).expect("drop after conflict");
    assert_eq!(dropped.oid, stash_oid);
    assert!(engine.stash_list().unwrap().is_empty());
}

#[test]
fn stash_apply_conflict_also_preserves_stash() {
    let repo = init_repo();
    let engine = engine_for(&repo);
    let stash_oid = setup_conflict_stash(&repo, &engine);

    let result = engine
        .stash_apply(Some("stash@{0}"))
        .expect("apply returns conflict result");
    let StashApplyResult::Conflict(conflict) = result else {
        panic!("expected apply conflict, got {result:?}");
    };
    assert_eq!(conflict.oid, stash_oid);
    assert!(conflict.stash_preserved);
    assert_eq!(conflict.paths(), vec!["a.txt"]);
    assert_eq!(conflict.files.len(), 1);
    let list = engine.stash_list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].oid, stash_oid);
}

#[test]
fn stash_apply_dirty_worktree_fails_without_conflict_and_keeps_stash() {
    let repo = init_repo();
    let engine = engine_for(&repo);
    repo.write_file("a.txt", "stashed\n");
    let outcome = created_outcome(
        engine
            .stash_push(StashPushOptions::new().with_message("dirty guard"))
            .expect("push stash"),
    );
    repo.write_file("a.txt", "dirty local\n");

    let err = engine
        .stash_apply(None)
        .expect_err("dirty worktree must fail apply");
    match &err {
        StashError::Failed { error } => {
            assert_eq!(error.kind, WriteErrorKind::Precondition);
            assert!(error.message.contains("stash apply failed"));
            let stderr = error.stderr.to_ascii_lowercase();
            assert!(
                stderr.contains("would be overwritten") || stderr.contains("please commit"),
                "unexpected stderr: {:?}",
                error.stderr
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "dirty local\n"
    );
    assert!(repo.git(&["ls-files", "-u"]).trim().is_empty());
    let list = engine.stash_list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].oid, outcome.oid);
}

#[test]
fn stash_missing_ref_and_invalid_arguments_map_precondition() {
    let repo = init_repo();
    let engine = engine_for(&repo);

    let missing_drop = engine
        .stash_drop(Some("stash@{9}"))
        .expect_err("drop missing stash");
    assert!(matches!(missing_drop, StashError::NotFound { .. }));
    assert_eq!(missing_drop.kind(), WriteErrorKind::Precondition);

    let missing_pop = engine
        .stash_pop(Some("stash@{9}"))
        .expect_err("pop missing stash");
    assert!(matches!(missing_pop, StashError::NotFound { .. }));
    assert_eq!(missing_pop.kind(), WriteErrorKind::Precondition);

    let missing_default = engine.stash_drop(None).expect_err("drop default on empty");
    assert!(matches!(missing_default, StashError::NotFound { .. }));
    assert!(missing_default.to_string().contains("stash@{0}"));

    let empty_ref = engine.stash_apply(Some("")).expect_err("empty ref");
    assert_eq!(empty_ref.kind(), WriteErrorKind::Precondition);
    let option_ref = engine
        .stash_pop(Some("--force"))
        .expect_err("leading dash ref");
    assert_eq!(option_ref.kind(), WriteErrorKind::Precondition);
    let nul_ref = engine
        .stash_drop(Some("stash@{0}\0bad"))
        .expect_err("NUL ref");
    assert_eq!(nul_ref.kind(), WriteErrorKind::Precondition);

    let empty_message = engine
        .stash_push(StashPushOptions::new().with_message("   "))
        .expect_err("blank message");
    assert_eq!(empty_message.kind(), WriteErrorKind::Precondition);
    let nul_message = engine
        .stash_push(StashPushOptions::new().with_message("bad\0msg"))
        .expect_err("NUL message");
    assert_eq!(nul_message.kind(), WriteErrorKind::Precondition);
    let empty_path = engine
        .stash_push(StashPushOptions::new().with_paths([""]))
        .expect_err("empty pathspec");
    assert_eq!(empty_path.kind(), WriteErrorKind::Precondition);
    assert!(engine.stash_list().unwrap().is_empty());
    assert_eq!(repo.status_porcelain(), "");
}

#[test]
fn stash_push_index_lock_maps_lock_conflict() {
    let repo = init_repo();
    let engine = engine_for(&repo);
    repo.write_file("a.txt", "changed\n");
    let lock = repo.path().join(".git").join("index.lock");
    fs::write(&lock, "locked by test").unwrap();

    let err = engine
        .stash_push(StashPushOptions::new())
        .expect_err("index.lock blocks stash push");
    let _ = fs::remove_file(&lock);
    match &err {
        StashError::Failed { error } => {
            assert_eq!(error.kind, WriteErrorKind::LockConflict);
            assert!(error.lock_conflict);
            assert!(error.message.contains("index.lock") || error.stderr.contains("index.lock"));
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(err.kind(), WriteErrorKind::LockConflict);
    assert!(engine.stash_list().unwrap().is_empty());
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "changed\n"
    );
}

#[test]
fn write_op_stash_and_stash_pop_plan_run_events_and_conflict_error() {
    let repo = init_repo();
    let engine = engine_for(&repo);
    let repo_str = repo.path().to_string_lossy().into_owned();

    // plan 精确 argv。
    let default_stash_plan = engine.plan(&WriteOp::Stash {
        include_untracked: false,
        message: None,
    });
    assert_eq!(
        default_stash_plan,
        vec![argv(&["git", "-C", &repo_str, "stash", "push"])]
    );
    let named_stash = WriteOp::Stash {
        include_untracked: true,
        message: Some("via op".into()),
    };
    let named_expected = argv(&[
        "git", "-C", &repo_str, "stash", "push", "-u", "-m", "via op",
    ]);
    assert_eq!(engine.plan(&named_stash), vec![named_expected.clone()]);
    assert_eq!(
        engine.plan(&WriteOp::StashPop { stash_ref: None }),
        vec![argv(
            &["git", "-C", &repo_str, "stash", "pop", "stash@{0}",]
        )]
    );
    let explicit_pop = argv(&["git", "-C", &repo_str, "stash", "pop", "stash@{2}"]);
    assert_eq!(
        engine.plan(&WriteOp::StashPop {
            stash_ref: Some("stash@{2}".into()),
        }),
        vec![explicit_pop]
    );

    // run Stash 无本地改动：成功 no-op（stdout 提示，无新 stash）。
    let mut events: Vec<WriteEvent> = Vec::new();
    let outcome = engine
        .run(
            WriteOp::Stash {
                include_untracked: false,
                message: None,
            },
            &mut |event| events.push(event),
        )
        .expect("run no-op WriteOp::Stash");
    assert_eq!(outcome.new_head, None);
    assert!(outcome.stdout.contains("No local changes to save"));
    assert_eq!(events.len(), 2);
    assert!(engine.stash_list().unwrap().is_empty());

    // run Stash：事件与 plan argv 一致。
    repo.write_file("a.txt", "changed via op\n");
    let mut events: Vec<WriteEvent> = Vec::new();
    let outcome = engine
        .run(named_stash, &mut |event| events.push(event))
        .expect("run WriteOp::Stash");
    assert_eq!(outcome.new_head, None);
    assert!(!outcome.stdout.is_empty());
    assert_eq!(events.len(), 2);
    match &events[0] {
        WriteEvent::Command { argv } => assert_eq!(argv, &named_expected),
        other => panic!("expected Command first, got {other:?}"),
    }
    match &events[1] {
        WriteEvent::CommandDone { argv, .. } => assert_eq!(argv, &named_expected),
        other => panic!("expected CommandDone second, got {other:?}"),
    }
    let list = engine.stash_list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].message, "On main: via op");

    // run StashPop 成功。
    let pop_expected = argv(&["git", "-C", &repo_str, "stash", "pop", "stash@{0}"]);
    let mut events: Vec<WriteEvent> = Vec::new();
    let outcome = engine
        .run(WriteOp::StashPop { stash_ref: None }, &mut |event| {
            events.push(event)
        })
        .expect("run WriteOp::StashPop");
    assert_eq!(outcome.new_head, None);
    assert_eq!(events.len(), 2);
    match &events[0] {
        WriteEvent::Command { argv: actual } => assert_eq!(actual, &pop_expected),
        other => panic!("expected Command first, got {other:?}"),
    }
    match &events[1] {
        WriteEvent::CommandDone { argv: actual, .. } => assert_eq!(actual, &pop_expected),
        other => panic!("expected CommandDone second, got {other:?}"),
    }
    assert!(engine.stash_list().unwrap().is_empty());

    // drop 返回被删项 oid，随后 list 为空。
    repo.write_file("a.txt", "for drop\n");
    let pushed = created_outcome(
        engine
            .stash_push(StashPushOptions::new().with_message("drop me"))
            .expect("push before drop"),
    );
    let dropped: StashDropOutcome = engine.stash_drop(None).expect("drop");
    assert_eq!(dropped.stash_ref, "stash@{0}");
    assert_eq!(dropped.oid, pushed.oid);
    assert_eq!(dropped.oid.len(), 40);
    assert!(engine.stash_list().unwrap().is_empty());

    // run StashPop 缺省缺失 → Precondition，且无事件（预检在读 ref 阶段拒绝）。
    let mut events: Vec<WriteEvent> = Vec::new();
    let err = engine
        .run(
            WriteOp::StashPop {
                stash_ref: Some("stash@{9}".into()),
            },
            &mut |event| events.push(event),
        )
        .expect_err("missing stash must fail");
    assert_eq!(err.kind, WriteErrorKind::Precondition);
    assert!(err.message.contains("stash@{9}"));
    assert!(events.is_empty(), "no events on preflight rejection");

    // run StashPop 冲突 → WriteErrorKind::Conflict + stash preserved。
    let stash_oid = setup_conflict_stash(&repo, &engine);
    let mut events: Vec<WriteEvent> = Vec::new();
    let err = engine
        .run(WriteOp::StashPop { stash_ref: None }, &mut |event| {
            events.push(event)
        })
        .expect_err("stash pop conflict must be an error via trait");
    assert_eq!(err.kind, WriteErrorKind::Conflict);
    assert!(
        err.message.contains("stash preserved"),
        "message must explicitly say stash preserved: {:?}",
        err.message
    );
    assert!(err.message.contains("a.txt"));
    assert_eq!(err.exit_code, Some(1));
    assert!(err.stderr.contains("CONFLICT"));
    assert_eq!(
        events.len(),
        1,
        "only Command event; no CommandDone on conflict"
    );
    let list = engine.stash_list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].oid, stash_oid);

    // 所有 plan / 直接 argv 永不含 force 或 shell 拼接标记。
    let all = [
        vec![argv(&["git", "-C", &repo_str, "stash", "push"])],
        vec![named_expected],
        vec![pop_expected],
        vec![argv(&["git", "-C", &repo_str, "stash", "pop", "stash@{2}"])],
        vec![argv(&[
            "git",
            "-C",
            &repo_str,
            "stash",
            "apply",
            "stash@{1}",
        ])],
        vec![argv(&[
            "git",
            "-C",
            &repo_str,
            "stash",
            "drop",
            "stash@{0}",
        ])],
    ];
    for plan in all {
        for command in plan {
            assert_eq!(command.first().map(String::as_str), Some("git"));
            assert!(!command.iter().any(|arg| arg == "--force"
                || arg == "-f"
                || arg == "--no-verify"
                || arg == "+"
                || arg.contains("; touch")));
        }
    }
    assert_eq!(
        engine.stash_drop_argv("stash@{0}"),
        argv(&["git", "-C", &repo_str, "stash", "drop", "stash@{0}"])
    );
}
