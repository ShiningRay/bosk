//! Stage / Unstage e2e（真实 git 临时仓库，不 mock）：
//! - stage：修改 / untracked / 删除 / rename 的单文件与路径集、目录、stage_all；
//! - unstage：保留工作区改动、staged 删除 / rename、unstage_all、unborn HEAD；
//! - index.lock 预检（LockConflict）与 retry_on_lock 成功；
//! - 路径校验（相对/绝对、仓库外、不存在、ignored、`-` 开头、pathspec magic）；
//! - `WriteOp::Stage` / `WriteOp::Unstage` 的 plan/run/事件与精确 argv（`--` 分隔、
//!   无 shell 拼接、无 force）。

mod common;

use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use common::TestRepo;
use git_engine::{GitWriteEngine, WriteErrorKind, WriteEvent, WriteOp};
use git_write::{GitCliWriteEngine, RetryPolicy, StageError, index_lock_path, retry_on_lock};

fn engine_for(repo: &TestRepo) -> GitCliWriteEngine {
    GitCliWriteEngine::new(repo.path()).with_temp_dir(repo.tmp_dir())
}

fn paths(items: &[&str]) -> Vec<PathBuf> {
    items.iter().map(PathBuf::from).collect()
}

fn req_paths(items: &[&str]) -> Vec<PathBuf> {
    items.iter().map(PathBuf::from).collect()
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

fn cached_name_status(repo: &TestRepo) -> Vec<String> {
    let mut lines: Vec<String> = repo
        .git(&["diff", "--cached", "--name-status"])
        .lines()
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
}

fn cached_name_only(repo: &TestRepo) -> Vec<String> {
    let mut lines: Vec<String> = repo
        .git(&["diff", "--cached", "--name-only"])
        .lines()
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
}

fn status_lines(repo: &TestRepo) -> Vec<String> {
    let mut lines: Vec<String> = repo.status_porcelain().lines().map(str::to_owned).collect();
    lines.sort();
    lines
}

fn read_file(repo: &TestRepo, rel: &str) -> String {
    fs::read_to_string(repo.path().join(rel)).expect("read fixture file")
}

fn stage_at(repo: &TestRepo, rev: &str) -> String {
    repo.git(&["show", &format!(":{rev}")])
}

fn repo_arg(repo: &TestRepo) -> String {
    repo.path().to_string_lossy().into_owned()
}

fn assert_no_force_flags(argv: &[String]) {
    assert!(
        !argv.iter().any(|arg| arg == "--force"
            || arg == "-f"
            || arg == "--no-verify"
            || arg == "-D"
            || arg.starts_with("--force-with-lease")),
        "argv must not contain force/no-verify flags: {argv:?}"
    );
}

fn assert_no_shell_markers(argv: &[String]) {
    for forbidden in [
        "sh", "bash", "cmd", "cmd.exe", "/bin/sh", "&&", "||", "|", ";", ">", "<",
    ] {
        assert!(
            !argv.iter().any(|arg| arg == forbidden),
            "argv must be an argv array, not a shell command string: {argv:?}"
        );
    }
}

#[test]
fn stage_single_paths_cover_modified_untracked_deleted_and_leave_others_untouched() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "a\n", "base a");
    repo.commit_file("b.txt", "b\n", "base b");
    repo.commit_file("c.txt", "c\n", "base c");
    let head = repo.head();
    let engine = engine_for(&repo);

    repo.write_file("a.txt", "a2\n");
    repo.write_file("b.txt", "b2\n");
    repo.write_file("new.txt", "new\n");
    fs::remove_file(repo.path().join("c.txt")).expect("delete c.txt");

    engine
        .stage_paths(&paths(&["a.txt"]))
        .expect("stage modified a.txt");
    assert_eq!(cached_name_status(&repo), vec!["M\ta.txt"]);
    assert_eq!(read_file(&repo, "a.txt"), "a2\n");
    assert_eq!(read_file(&repo, "b.txt"), "b2\n");
    assert_eq!(read_file(&repo, "new.txt"), "new\n");
    assert!(!repo.path().join("c.txt").exists());
    assert_eq!(
        status_lines(&repo),
        vec![" D c.txt", " M b.txt", "?? new.txt", "M  a.txt"]
    );

    engine
        .stage_paths(&paths(&["new.txt"]))
        .expect("stage untracked new.txt");
    assert_eq!(cached_name_status(&repo), vec!["A\tnew.txt", "M\ta.txt"]);
    assert_eq!(
        status_lines(&repo),
        vec![" D c.txt", " M b.txt", "A  new.txt", "M  a.txt"]
    );

    engine
        .stage_paths(&paths(&["c.txt"]))
        .expect("stage deleted c.txt");
    assert_eq!(
        cached_name_status(&repo),
        vec!["A\tnew.txt", "D\tc.txt", "M\ta.txt"]
    );
    assert!(!repo.path().join("c.txt").exists());
    assert_eq!(
        status_lines(&repo),
        vec![" M b.txt", "A  new.txt", "D  c.txt", "M  a.txt"]
    );

    engine
        .stage_paths(&paths(&["b.txt"]))
        .expect("stage modified b.txt");
    assert_eq!(
        cached_name_status(&repo),
        vec!["A\tnew.txt", "D\tc.txt", "M\ta.txt", "M\tb.txt"]
    );
    assert_eq!(
        status_lines(&repo),
        vec!["A  new.txt", "D  c.txt", "M  a.txt", "M  b.txt"]
    );
    assert_eq!(repo.head(), head, "staging must not change HEAD");
    assert_eq!(read_file(&repo, "b.txt"), "b2\n");
}

#[test]
fn stage_paths_directory_rename_and_stage_all_respect_gitignore() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("src/a.txt", "a\n", "base a");
    repo.commit_file("src/b.txt", "b\n", "base b");
    repo.commit_file("old.txt", "old\n", "base old");
    repo.commit_file("keep.txt", "keep\n", "base keep");
    repo.commit_file(".gitignore", "ignored.log\n", "ignore logs");
    let engine = engine_for(&repo);

    repo.write_file("src/a.txt", "a2\n");
    fs::remove_file(repo.path().join("src").join("b.txt")).expect("delete src/b.txt");
    repo.write_file("src/new.txt", "new\n");
    repo.write_file("ignored.log", "noise\n");
    repo.write_file("untouched.txt", "untouched\n");

    engine
        .stage_paths(&paths(&["src"]))
        .expect("stage directory src");
    assert_eq!(
        cached_name_status(&repo),
        vec!["A\tsrc/new.txt", "D\tsrc/b.txt", "M\tsrc/a.txt"]
    );
    assert!(!cached_name_only(&repo).contains(&"untouched.txt".to_owned()));
    assert!(!cached_name_only(&repo).contains(&"ignored.log".to_owned()));
    assert_eq!(
        status_lines(&repo),
        vec![
            "?? untouched.txt",
            "A  src/new.txt",
            "D  src/b.txt",
            "M  src/a.txt",
        ]
    );

    fs::rename(repo.path().join("old.txt"), repo.path().join("renamed.txt"))
        .expect("rename old.txt");
    engine
        .stage_paths(&paths(&["old.txt", "renamed.txt"]))
        .expect("stage rename old.txt -> renamed.txt");
    let rename_status = repo.git(&["diff", "--cached", "--name-status", "-M"]);
    assert!(
        rename_status.contains("R100\told.txt\trenamed.txt"),
        "expected rename in cached diff: {rename_status}"
    );

    repo.write_file("keep.txt", "keep2\n");
    repo.write_file("extra.txt", "extra\n");
    repo.write_file("src/a.txt", "a3\n");
    engine.stage_all().expect("stage all");
    let cached = cached_name_status(&repo);
    assert!(cached.contains(&"A\textra.txt".to_owned()));
    assert!(cached.contains(&"A\tuntouched.txt".to_owned()));
    assert!(cached.contains(&"A\tsrc/new.txt".to_owned()));
    assert!(cached.contains(&"D\tsrc/b.txt".to_owned()));
    assert!(cached.contains(&"M\tkeep.txt".to_owned()));
    assert!(cached.contains(&"M\tsrc/a.txt".to_owned()));
    assert!(cached.contains(&"R100\told.txt\trenamed.txt".to_owned()));
    assert!(!cached.contains(&"A\tignored.log".to_owned()));
    assert!(!cached.contains(&"M\tignored.log".to_owned()));
    assert!(repo.git(&["ls-files"]).contains("extra.txt"));
    assert!(repo.git(&["ls-files"]).contains("untouched.txt"));
    assert_eq!(read_file(&repo, "ignored.log"), "noise\n");
}

#[test]
fn unstage_paths_restores_index_and_preserves_worktree_changes() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "a\n", "base a");
    repo.commit_file("b.txt", "b\n", "base b");
    let head = repo.head();
    let engine = engine_for(&repo);

    repo.write_file("a.txt", "a2\n");
    fs::remove_file(repo.path().join("b.txt")).expect("delete b.txt");
    repo.write_file("d.txt", "d\n");
    engine.stage_all().expect("stage all");
    assert_eq!(
        cached_name_status(&repo),
        vec!["A\td.txt", "D\tb.txt", "M\ta.txt"]
    );

    engine
        .unstage_paths(&paths(&["a.txt"]))
        .expect("unstage partial change a.txt");
    assert_eq!(cached_name_status(&repo), vec!["A\td.txt", "D\tb.txt"]);
    assert_eq!(read_file(&repo, "a.txt"), "a2\n");
    assert_eq!(stage_at(&repo, "a.txt"), "a\n");
    assert_eq!(
        status_lines(&repo),
        vec![" M a.txt", "A  d.txt", "D  b.txt"]
    );

    engine
        .unstage_paths(&paths(&["b.txt"]))
        .expect("unstage staged deletion b.txt");
    assert_eq!(cached_name_status(&repo), vec!["A\td.txt"]);
    assert!(!repo.path().join("b.txt").exists());
    assert_eq!(stage_at(&repo, "b.txt"), "b\n");
    assert_eq!(
        status_lines(&repo),
        vec![" D b.txt", " M a.txt", "A  d.txt"]
    );

    engine
        .unstage_paths(&paths(&["d.txt"]))
        .expect("unstage new file d.txt");
    assert!(cached_name_status(&repo).is_empty());
    assert_eq!(read_file(&repo, "d.txt"), "d\n");
    assert_eq!(
        status_lines(&repo),
        vec![" D b.txt", " M a.txt", "?? d.txt"]
    );
    assert_eq!(repo.head(), head, "unstage must not change HEAD");
}

#[test]
fn unstage_paths_handles_staged_deletion_and_rename() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "a\n", "base a");
    repo.commit_file("b.txt", "b\n", "base b");
    let engine = engine_for(&repo);

    fs::remove_file(repo.path().join("a.txt")).expect("delete a.txt");
    engine
        .stage_paths(&paths(&["a.txt"]))
        .expect("stage deletion");
    fs::rename(repo.path().join("b.txt"), repo.path().join("c.txt")).expect("rename b.txt");
    engine
        .stage_paths(&paths(&["b.txt", "c.txt"]))
        .expect("stage rename");
    assert_eq!(
        cached_name_status(&repo),
        vec!["D\ta.txt", "R100\tb.txt\tc.txt"]
    );

    engine
        .unstage_paths(&paths(&["a.txt"]))
        .expect("unstage staged deletion");
    assert!(
        status_lines(&repo).iter().any(|line| line == " D a.txt"),
        "deleted file must remain deleted in worktree: {:?}",
        status_lines(&repo)
    );
    assert_eq!(stage_at(&repo, "a.txt"), "a\n");
    assert!(!repo.path().join("a.txt").exists());
    assert_eq!(
        cached_name_status(&repo),
        vec!["R100\tb.txt\tc.txt"],
        "unlisting a.txt must not touch the staged rename"
    );

    engine
        .unstage_paths(&paths(&["b.txt", "c.txt"]))
        .expect("unstage staged rename");
    assert!(cached_name_status(&repo).is_empty());
    assert_eq!(stage_at(&repo, "b.txt"), "b\n");
    assert!(!repo.path().join("b.txt").exists());
    assert_eq!(read_file(&repo, "c.txt"), "b\n");
    assert_eq!(
        status_lines(&repo),
        vec![" D a.txt", " D b.txt", "?? c.txt"]
    );
}

#[test]
fn unstage_all_clears_index_keeps_worktree_and_is_idempotent() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "a\n", "base a");
    repo.commit_file("b.txt", "b\n", "base b");
    let head = repo.head();
    let engine = engine_for(&repo);

    repo.write_file("a.txt", "a2\n");
    fs::remove_file(repo.path().join("b.txt")).expect("delete b.txt");
    repo.write_file("c.txt", "c\n");
    engine.stage_all().expect("stage all");
    assert_eq!(
        cached_name_status(&repo),
        vec!["A\tc.txt", "D\tb.txt", "M\ta.txt"]
    );

    engine.unstage_all().expect("unstage all");
    assert!(cached_name_status(&repo).is_empty());
    assert_eq!(read_file(&repo, "a.txt"), "a2\n");
    assert_eq!(read_file(&repo, "c.txt"), "c\n");
    assert!(!repo.path().join("b.txt").exists());
    assert_eq!(
        status_lines(&repo),
        vec![" D b.txt", " M a.txt", "?? c.txt"]
    );
    assert_eq!(repo.head(), head);

    engine
        .unstage_all()
        .expect("unstage all on already clean index is idempotent");
    assert!(cached_name_status(&repo).is_empty());
    assert_eq!(
        status_lines(&repo),
        vec![" D b.txt", " M a.txt", "?? c.txt"]
    );

    let repo_clean = TestRepo::new_on_main();
    repo_clean.commit_file("x.txt", "x\n", "base x");
    engine_for(&repo_clean)
        .unstage_all()
        .expect("unstage all on clean worktree succeeds");
}

#[test]
fn unborn_head_unstage_paths_and_unstage_all_preserve_worktree() {
    let repo = TestRepo::new_on_main();
    let head = repo.git_output(&["rev-parse", "--verify", "HEAD"]);
    assert!(!head.status.success(), "fixture must have unborn HEAD");
    let engine = engine_for(&repo);

    repo.write_file("a.txt", "one\n");
    repo.write_file("dir/b.txt", "two\n");
    repo.write_file("untracked.txt", "u\n");
    engine
        .stage_paths(&paths(&["a.txt", "dir/b.txt"]))
        .expect("stage in unborn repo");
    assert_eq!(
        status_lines(&repo),
        vec!["?? untracked.txt", "A  a.txt", "A  dir/b.txt"]
    );
    assert_eq!(repo.git(&["ls-files"]).lines().count(), 2);

    engine
        .unstage_paths(&paths(&["a.txt"]))
        .expect("unstage a.txt with unborn HEAD");
    assert_eq!(
        status_lines(&repo),
        vec!["?? a.txt", "?? untracked.txt", "A  dir/b.txt"]
    );
    assert_eq!(read_file(&repo, "a.txt"), "one\n");
    assert_eq!(repo.git(&["ls-files"]).trim(), "dir/b.txt");
    assert_eq!(stage_at(&repo, "dir/b.txt"), "two\n");

    engine
        .unstage_paths(&paths(&["dir/b.txt"]))
        .expect("unstage dir/b.txt with unborn HEAD");
    assert!(repo.git(&["ls-files"]).trim().is_empty());
    assert_eq!(
        status_lines(&repo),
        vec!["?? a.txt", "?? dir/", "?? untracked.txt"]
    );
    assert_eq!(read_file(&repo, "dir/b.txt"), "two\n");

    engine
        .stage_paths(&paths(&["a.txt"]))
        .expect("stage again before unstage_all");
    engine.unstage_all().expect("unstage all with unborn HEAD");
    assert!(repo.git(&["ls-files"]).trim().is_empty());
    assert_eq!(read_file(&repo, "a.txt"), "one\n");
    assert_eq!(read_file(&repo, "dir/b.txt"), "two\n");

    engine
        .stage_paths(&paths(&["a.txt"]))
        .expect("stage before rejected unborn unstage");
    for invalid in [
        vec!["missing.txt"],
        vec!["untracked.txt"],
        vec!["a.txt", "missing.txt"],
    ] {
        let result = engine.unstage_paths(&paths(&invalid));
        let error = result.expect_err("unknown path must be rejected in unborn repo");
        assert!(
            matches!(error, StageError::PathsRejected { .. }),
            "{error:?}"
        );
        assert_eq!(error.kind(), WriteErrorKind::Precondition);
        let write_error = error.to_write_error();
        assert_eq!(write_error.kind, WriteErrorKind::Precondition);
        assert!(
            write_error.stderr.contains("did not match"),
            "unexpected stderr: {}",
            write_error.stderr
        );
        assert_eq!(
            repo.git(&["ls-files"]).trim(),
            "a.txt",
            "rejected unborn unstage must not modify index for {invalid:?}"
        );
    }
}

#[test]
fn unborn_head_plan_and_events_use_reset_fallback() {
    let repo = TestRepo::new_on_main();
    let engine = engine_for(&repo);
    let repo_string = repo_arg(&repo);
    let target = vec![PathBuf::from("a.txt")];
    let expected = argv(&["git", "-C", &repo_string, "reset", "-q", "--", "a.txt"]);
    assert_eq!(
        git_write::unstage_paths_unborn_argv(repo.path(), &target),
        expected
    );
    assert_eq!(engine.unstage_paths_unborn_argv(&target), expected);
    assert_eq!(
        engine.plan(&WriteOp::Unstage {
            paths: target.clone()
        }),
        vec![expected.clone()]
    );
    assert_eq!(
        git_write::unstage_all_unborn_argv(repo.path()),
        argv(&["git", "-C", &repo_string, "reset", "-q", "--", "."])
    );

    repo.write_file("a.txt", "one\n");
    engine.stage_paths(&target).expect("stage in unborn repo");
    let mut events = Vec::new();
    let outcome = engine
        .run(
            WriteOp::Unstage {
                paths: target.clone(),
            },
            &mut |event| events.push(event),
        )
        .expect("WriteOp::Unstage with unborn HEAD");
    assert!(outcome.new_head.is_none());
    assert_eq!(events.len(), 2);
    match &events[0] {
        WriteEvent::Command { argv } => assert_eq!(argv, &expected),
        other => panic!("expected Command event, got {other:?}"),
    }
    match &events[1] {
        WriteEvent::CommandDone { argv, .. } => assert_eq!(argv, &expected),
        other => panic!("expected CommandDone event, got {other:?}"),
    }
    assert_eq!(status_lines(&repo), vec!["?? a.txt"]);
    assert_eq!(read_file(&repo, "a.txt"), "one\n");
}

#[test]
fn stage_and_unstage_invalid_paths_and_injection_protection() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "a\n", "base a");
    repo.commit_file(".gitignore", "ignored.txt\n", "ignore");
    let engine = engine_for(&repo);

    let err = engine
        .stage_paths(&paths(&["missing.txt"]))
        .expect_err("staging a nonexistent path must fail");
    assert!(matches!(err, StageError::PathsRejected { .. }), "{err:?}");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    let write_error = err.to_write_error();
    assert_eq!(write_error.kind, WriteErrorKind::Precondition);
    assert!(
        write_error.stderr.contains("did not match any files"),
        "unexpected stderr: {}",
        write_error.stderr
    );
    assert!(cached_name_status(&repo).is_empty());

    for invalid_paths in [
        Vec::<PathBuf>::new(),
        vec![PathBuf::from("")],
        vec![PathBuf::from(":(exclude)a.txt")],
    ] {
        let err = engine
            .stage_paths(&invalid_paths)
            .expect_err("invalid path list must be rejected");
        assert!(matches!(err, StageError::InvalidPath { .. }), "{err:?}");
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
        let err = engine
            .unstage_paths(&invalid_paths)
            .expect_err("invalid path list must be rejected");
        assert!(matches!(err, StageError::InvalidPath { .. }), "{err:?}");
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
    }

    let outside_abs = repo.root().join("outside.txt");
    fs::write(&outside_abs, "outside\n").expect("write outside file");
    for outside in [outside_abs, PathBuf::from("../outside.txt")] {
        let err = engine
            .stage_paths(std::slice::from_ref(&outside))
            .expect_err("staging a path outside the repo must fail");
        assert!(matches!(err, StageError::PathsRejected { .. }), "{err:?}");
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
        let write_error = err.to_write_error();
        assert!(
            write_error
                .stderr
                .to_ascii_lowercase()
                .contains("outside repository"),
            "unexpected stderr: {}",
            write_error.stderr
        );
    }
    assert!(cached_name_status(&repo).is_empty());

    repo.write_file("ignored.txt", "ignored\n");
    let err = engine
        .stage_paths(&paths(&["ignored.txt"]))
        .expect_err("ignored path must not be force-added");
    assert!(matches!(err, StageError::PathsRejected { .. }), "{err:?}");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    let write_error = err.to_write_error();
    assert!(
        write_error.message.contains("never force-added"),
        "unexpected message: {}",
        write_error.message
    );
    assert!(!cached_name_only(&repo).contains(&"ignored.txt".to_owned()));

    let err = engine
        .unstage_paths(&paths(&["missing.txt"]))
        .expect_err("unstaging a nonexistent path must fail");
    assert!(matches!(err, StageError::PathsRejected { .. }), "{err:?}");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(err.to_write_error().stderr.contains("did not match"));

    // 选项注入防护：`--` 之前/之后的 `-` 开头文件名按普通路径处理。
    repo.write_file("-dash.txt", "dash\n");
    engine
        .stage_paths(&paths(&["-dash.txt"]))
        .expect("leading dash path is protected by --");
    assert_eq!(cached_name_status(&repo), vec!["A\t-dash.txt"]);
    engine
        .unstage_paths(&paths(&["-dash.txt"]))
        .expect("unstage leading dash path");
    assert_eq!(status_lines(&repo), vec!["?? -dash.txt"]);
    assert_eq!(read_file(&repo, "-dash.txt"), "dash\n");

    // 仓库内绝对路径可用；带空格/分号的文件名作为单个 argv 元素传递。
    repo.write_file("abs.txt", "abs\n");
    let abs_inside = repo.path().join("abs.txt");
    engine
        .stage_paths(std::slice::from_ref(&abs_inside))
        .expect("absolute path inside repo can be staged");
    assert_eq!(cached_name_status(&repo), vec!["A\tabs.txt"]);
    engine
        .unstage_paths(std::slice::from_ref(&abs_inside))
        .expect("absolute path inside repo can be unstaged");
    assert!(cached_name_status(&repo).is_empty());

    repo.write_file("dir with space/semi;colon name.txt", "weird\n");
    let weird = PathBuf::from("dir with space/semi;colon name.txt");
    let stage_argv = engine.stage_paths_argv(std::slice::from_ref(&weird));
    assert!(
        stage_argv
            .iter()
            .any(|arg| arg == "dir with space/semi;colon name.txt"),
        "path with spaces/semicolon must stay one argv element: {stage_argv:?}"
    );
    engine
        .stage_paths(std::slice::from_ref(&weird))
        .expect("stage weird filename");
    assert_eq!(
        cached_name_status(&repo),
        vec!["A\tdir with space/semi;colon name.txt"]
    );
    engine
        .unstage_paths(std::slice::from_ref(&weird))
        .expect("unstage weird filename");
    assert_eq!(
        read_file(&repo, "dir with space/semi;colon name.txt"),
        "weird\n"
    );

    // 未列出的文件不受影响。
    repo.write_file("other.txt", "other\n");
    repo.write_file("a.txt", "a2\n");
    engine
        .stage_paths(&paths(&["a.txt"]))
        .expect("stage a.txt only");
    assert_eq!(cached_name_status(&repo), vec!["M\ta.txt"]);
    assert!(status_lines(&repo).contains(&"?? other.txt".to_owned()));
}

#[test]
fn index_lock_blocks_stage_and_unstage_and_retry_on_lock_succeeds() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "a\n", "base a");
    let engine = engine_for(&repo);
    repo.write_file("a.txt", "a2\n");
    let lock = index_lock_path(repo.path()).expect("resolve index.lock");
    let index_before = fs::read(repo.path().join(".git").join("index")).expect("read index");
    let ls_before = repo.git(&["ls-files", "-s"]);
    fs::write(&lock, "locked by stage test").expect("create index.lock");
    let lock_bytes = fs::read(&lock).expect("read lock");

    for (label, result) in [
        (
            "stage_paths",
            engine.stage_paths(&paths(&["a.txt"])).map(|_| ()),
        ),
        ("stage_all", engine.stage_all().map(|_| ())),
        (
            "unstage_paths",
            engine.unstage_paths(&paths(&["a.txt"])).map(|_| ()),
        ),
        ("unstage_all", engine.unstage_all().map(|_| ())),
    ] {
        let err = result
            .expect_err("index.lock must block stage/unstage")
            .to_write_error();
        assert_eq!(
            err.kind,
            WriteErrorKind::LockConflict,
            "{label}: expected LockConflict, got {err}"
        );
        assert!(err.lock_conflict, "{label}: lock_conflict flag");
        assert!(
            err.message.contains(&lock.to_string_lossy().to_string()),
            "{label}: message must contain lock path: {}",
            err.message
        );
        let lower = err.message.to_ascii_lowercase();
        assert!(
            lower.contains("another git process") && lower.contains("never deletes"),
            "{label}: unexpected lock message: {}",
            err.message
        );
    }

    for (label, op) in [
        (
            "WriteOp::Stage",
            WriteOp::Stage {
                paths: paths(&["a.txt"]),
            },
        ),
        (
            "WriteOp::Unstage",
            WriteOp::Unstage {
                paths: paths(&["a.txt"]),
            },
        ),
    ] {
        let mut events = Vec::new();
        let err = engine
            .run(op, &mut |event| events.push(event))
            .expect_err("lock preflight must block WriteOp");
        assert_eq!(err.kind, WriteErrorKind::LockConflict, "{label}: {err}");
        assert!(err.lock_conflict, "{label}: lock_conflict flag");
        assert!(
            events.is_empty(),
            "{label}: preflight failure must not emit Command events: {events:?}"
        );
    }

    assert!(
        engine
            .plan(&WriteOp::Stage {
                paths: paths(&["a.txt"])
            })
            .len()
            == 1
    );
    assert_eq!(fs::read(&lock).expect("lock still present"), lock_bytes);
    assert_eq!(
        fs::read(repo.path().join(".git").join("index")).expect("index still present"),
        index_before,
        "lock-blocked stage/unstage must not modify index"
    );
    assert_eq!(repo.git(&["ls-files", "-s"]), ls_before);

    let lock_for_thread = lock.clone();
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        let _ = fs::remove_file(lock_for_thread);
    });
    let policy = RetryPolicy::new(60, Duration::from_millis(20));
    retry_on_lock(|| engine.stage_paths(&paths(&["a.txt"])), policy)
        .expect("retry_on_lock must succeed once lock is released");
    releaser.join().expect("releaser thread");
    assert_eq!(cached_name_status(&repo), vec!["M\ta.txt"]);

    let lock_for_thread = lock.clone();
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        let _ = fs::remove_file(lock_for_thread);
    });
    fs::write(&lock, "locked again").expect("create index.lock again");
    retry_on_lock(|| engine.unstage_paths(&paths(&["a.txt"])), policy)
        .expect("retry_on_lock must succeed for unstage once lock is released");
    releaser.join().expect("releaser thread");
    assert!(cached_name_status(&repo).is_empty());

    fs::write(&lock, "locked for exhaustion").expect("create persistent index.lock");
    let err = retry_on_lock(
        || engine.stage_paths(&paths(&["a.txt"])),
        RetryPolicy::new(2, Duration::ZERO),
    )
    .expect_err("persistent lock must exhaust retries");
    assert_eq!(err.kind(), WriteErrorKind::LockConflict);
    assert!(
        err.to_write_error()
            .message
            .contains("retry exhausted after 2 attempt(s)"),
        "missing retry exhausted note: {}",
        err.to_write_error().message
    );
    fs::remove_file(&lock).expect("cleanup lock");
}

#[test]
fn write_op_plan_run_events_and_argv_exact() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "a\n", "base a");
    let engine = engine_for(&repo);
    let repo_string = repo_arg(&repo);
    let target = req_paths(&["a.txt", "b.txt"]);
    let expected_stage = argv(&[
        "git",
        "-C",
        &repo_string,
        "add",
        "-A",
        "--",
        "a.txt",
        "b.txt",
    ]);
    let expected_unstage = argv(&[
        "git",
        "-C",
        &repo_string,
        "restore",
        "--staged",
        "--",
        "a.txt",
        "b.txt",
    ]);
    let expected_stage_all = argv(&["git", "-C", &repo_string, "add", "-A"]);
    let expected_unstage_all = argv(&["git", "-C", &repo_string, "restore", "--staged", "--", "."]);

    assert_eq!(
        git_write::stage_paths_argv(repo.path(), &target),
        expected_stage
    );
    assert_eq!(engine.stage_paths_argv(&target), expected_stage);
    assert_eq!(git_write::stage_all_argv(repo.path()), expected_stage_all);
    assert_eq!(engine.stage_all_argv(), expected_stage_all);
    assert_eq!(
        git_write::unstage_paths_argv(repo.path(), &target),
        expected_unstage
    );
    assert_eq!(engine.unstage_paths_argv(&target), expected_unstage);
    assert_eq!(
        git_write::unstage_all_argv(repo.path()),
        expected_unstage_all
    );
    assert_eq!(engine.unstage_all_argv(), expected_unstage_all);
    for planned in [
        &expected_stage,
        &expected_unstage,
        &expected_stage_all,
        &expected_unstage_all,
    ] {
        assert_no_force_flags(planned);
        assert_no_shell_markers(planned);
    }

    assert_eq!(
        engine.plan(&WriteOp::Stage {
            paths: target.clone()
        }),
        vec![expected_stage.clone()]
    );
    assert_eq!(
        engine.plan(&WriteOp::Unstage {
            paths: target.clone()
        }),
        vec![expected_unstage.clone()]
    );
    assert!(
        engine
            .plan(&WriteOp::Stage { paths: Vec::new() })
            .is_empty()
    );
    assert!(
        engine
            .plan(&WriteOp::Unstage { paths: Vec::new() })
            .is_empty()
    );

    repo.write_file("a.txt", "a2\n");
    repo.write_file("b.txt", "b\n");
    let mut events = Vec::new();
    let outcome = engine
        .run(
            WriteOp::Stage {
                paths: target.clone(),
            },
            &mut |event| events.push(event),
        )
        .expect("WriteOp::Stage");
    assert!(outcome.new_head.is_none());
    assert_eq!(events.len(), 2);
    match &events[0] {
        WriteEvent::Command { argv } => assert_eq!(argv, &expected_stage),
        other => panic!("expected Command event, got {other:?}"),
    }
    match &events[1] {
        WriteEvent::CommandDone { argv, .. } => assert_eq!(argv, &expected_stage),
        other => panic!("expected CommandDone event, got {other:?}"),
    }
    assert_eq!(cached_name_status(&repo), vec!["A\tb.txt", "M\ta.txt"]);

    let mut events = Vec::new();
    let outcome = engine
        .run(
            WriteOp::Unstage {
                paths: target.clone(),
            },
            &mut |event| events.push(event),
        )
        .expect("WriteOp::Unstage");
    assert!(outcome.new_head.is_none());
    assert_eq!(events.len(), 2);
    match &events[0] {
        WriteEvent::Command { argv } => assert_eq!(argv, &expected_unstage),
        other => panic!("expected Command event, got {other:?}"),
    }
    match &events[1] {
        WriteEvent::CommandDone { argv, .. } => assert_eq!(argv, &expected_unstage),
        other => panic!("expected CommandDone event, got {other:?}"),
    }
    assert!(cached_name_status(&repo).is_empty());

    git_write::stage_all(repo.path()).expect("free function stage_all");
    assert_eq!(cached_name_status(&repo), vec!["A\tb.txt", "M\ta.txt"]);
    git_write::unstage_all(repo.path()).expect("free function unstage_all");
    assert!(cached_name_status(&repo).is_empty());
    git_write::stage_paths(repo.path(), &paths(&["a.txt"])).expect("free function stage_paths");
    assert_eq!(cached_name_status(&repo), vec!["M\ta.txt"]);
    git_write::unstage_paths(repo.path(), &paths(&["a.txt"])).expect("free function unstage_paths");
    assert!(cached_name_status(&repo).is_empty());
}
