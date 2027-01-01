//! 真实 git 临时仓库端到端测试：分支创建 / 删除（本地与远端）/ 重命名 /
//! checkout（detached、脏工作区保护、worktree 占用冲突）/ argv 精确断言。

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::TestRepo;
use git_engine::{GitWriteEngine, Oid, WriteErrorKind, WriteEvent, WriteOp};
use git_write::{BranchError, BranchOpOptions, BranchStart, GitCliWriteEngine};

fn engine_for(repo: &TestRepo) -> GitCliWriteEngine {
    GitCliWriteEngine::new(repo.path()).with_temp_dir(repo.tmp_dir())
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

fn oid_of(hex: &str) -> Oid {
    Oid::from_hex(hex.trim()).expect("valid 40-hex oid")
}

fn git_output(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git")
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let output = git_output(dir, args);
    assert!(
        output.status.success(),
        "git -C {} {args:?} failed (exit {:?})\nstdout: {}\nstderr: {}",
        dir.display(),
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn init_repo_on_main() -> TestRepo {
    let repo = TestRepo::new();
    repo.git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    repo.add_file("base.txt", "base\n");
    repo.git(&["commit", "-q", "-m", "initial"]);
    repo
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn init_bare_remote(repo: &TestRepo, name: &str) -> PathBuf {
    let bare = repo.root().join(name);
    fs::create_dir_all(&bare).expect("create bare remote dir");
    let output = Command::new("git")
        .args(["init", "--bare", "-q"])
        .arg(&bare)
        .output()
        .expect("spawn git init --bare");
    assert!(
        output.status.success(),
        "git init --bare failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    bare
}

fn branch_oid(repo: &TestRepo, name: &str) -> Option<String> {
    let output = repo.git_output(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("refs/heads/{name}"),
    ]);
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        None
    }
}

fn normalized(path: &Path) -> PathBuf {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        if let Some(stripped) = canonical.to_string_lossy().strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    canonical
}

fn same_path(a: &Path, b: &Path) -> bool {
    let a = normalized(a);
    let b = normalized(b);
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn assert_no_force_flags(argv: &[String]) {
    assert!(
        !argv.iter().any(|arg| arg == "--force"
            || arg == "-f"
            || arg == "--no-verify"
            || arg.starts_with("--force-with-lease")),
        "argv must not contain force/no-verify flags: {argv:?}"
    );
    assert!(
        argv.iter().all(|arg| !arg.starts_with('+')),
        "argv must not contain a forced + refspec: {argv:?}"
    );
}

fn assert_no_shell_markers(argv: &[String]) {
    for forbidden in [
        "sh", "bash", "cmd", "cmd.exe", "/bin/sh", "&&", "||", "|", ";",
    ] {
        assert!(
            !argv.iter().any(|arg| arg == forbidden),
            "argv must be an argv array, not a shell command string: {argv:?}"
        );
    }
}

#[test]
fn create_branch_from_commit_and_remote_branch_tip() {
    let repo = init_repo_on_main();
    let base = oid_of(&repo.head());
    repo.add_file("second.txt", "second\n");
    repo.git(&["commit", "-q", "-m", "second"]);
    let second = oid_of(&repo.head());
    let engine = engine_for(&repo);

    let outcome = engine
        .create_branch("from-base", Some(BranchStart::commit(base)))
        .expect("create from commit oid");
    assert_eq!(outcome.new_head, None);
    assert_eq!(branch_oid(&repo, "from-base"), Some(base.to_string()));
    assert_eq!(repo.head(), second.to_string());
    assert_eq!(
        git_ok(repo.path(), &["symbolic-ref", "--short", "HEAD"]).trim(),
        "main"
    );

    let op = WriteOp::CreateBranch {
        name: "from-second".into(),
        start: Some(second),
    };
    let expected = engine.create_branch_argv("from-second", Some(&second.to_string()));
    assert_eq!(engine.plan(&op), vec![expected.clone()]);
    let mut events: Vec<WriteEvent> = Vec::new();
    let outcome = engine
        .run(op, &mut |event| events.push(event))
        .expect("WriteOp::CreateBranch from oid");
    assert_eq!(outcome.new_head, None);
    assert_eq!(events.len(), 2);
    match &events[0] {
        WriteEvent::Command { argv } => assert_eq!(argv, &expected),
        other => panic!("expected Command first, got {other:?}"),
    }
    match &events[1] {
        WriteEvent::CommandDone { argv, .. } => assert_eq!(argv, &expected),
        other => panic!("expected CommandDone second, got {other:?}"),
    }
    assert_eq!(branch_oid(&repo, "from-second"), Some(second.to_string()));

    // 远端分支 tip：真实 bare 远端 + push 建立 origin/remote-feature。
    let remote_repo = init_repo_on_main();
    let bare = init_bare_remote(&remote_repo, "remote.git");
    let remote_url = slash_path(&bare);
    remote_repo.git(&["remote", "add", "origin", &remote_url]);
    remote_repo.git(&["push", "-q", "-u", "origin", "main"]);
    remote_repo.git(&["switch", "-q", "-c", "remote-feature"]);
    remote_repo.add_file("remote.txt", "remote\n");
    remote_repo.git(&["commit", "-q", "-m", "remote feature"]);
    let remote_tip = remote_repo.head();
    remote_repo.git(&["push", "-q", "-u", "origin", "remote-feature"]);
    remote_repo.git(&["switch", "-q", "main"]);
    remote_repo.git(&["branch", "-D", "remote-feature"]);
    assert_eq!(
        git_ok(
            remote_repo.path(),
            &["rev-parse", "--verify", "origin/remote-feature"]
        )
        .trim(),
        remote_tip
    );

    let remote_engine = engine_for(&remote_repo);
    let outcome = remote_engine
        .create_branch(
            "from-remote",
            Some(BranchStart::revision("origin/remote-feature")),
        )
        .expect("create from remote-tracking branch tip");
    assert_eq!(outcome.new_head, None);
    assert_eq!(
        branch_oid(&remote_repo, "from-remote"),
        Some(remote_tip.clone())
    );
    let checkout = remote_engine
        .checkout_branch("from-remote", BranchOpOptions::default())
        .expect("checkout branch created from remote tip");
    assert_eq!(checkout.head, oid_of(&remote_tip));
    assert_eq!(checkout.branch.as_deref(), Some("from-remote"));
    assert!(!checkout.detached);
    assert_eq!(
        fs::read_to_string(remote_repo.path().join("remote.txt")).expect("read remote file"),
        "remote\n"
    );
}

#[test]
fn create_branch_maps_invalid_duplicate_start_and_lock_errors() {
    let repo = init_repo_on_main();
    let engine = engine_for(&repo);

    engine
        .create_branch("existing", None)
        .expect("create baseline branch");
    let err = engine
        .create_branch("existing", None)
        .expect_err("duplicate branch must fail");
    match &err {
        BranchError::Failed { error } => {
            assert_eq!(error.kind, WriteErrorKind::Precondition);
            assert!(error.message.contains("existing"), "{}", error.message);
            assert!(
                error
                    .message
                    .to_ascii_lowercase()
                    .contains("already exists"),
                "{}",
                error.message
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(err.kind(), WriteErrorKind::Precondition);

    let err = engine
        .create_branch("bad..name", None)
        .expect_err("invalid branch name must fail");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(err.to_write_error().message.contains("bad..name"));
    assert_eq!(branch_oid(&repo, "bad..name"), None);

    let err = engine
        .create_branch("-D", None)
        .expect_err("leading dash must be rejected before git");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(
        err.to_write_error()
            .message
            .contains("must not start with '-'")
    );
    assert_eq!(branch_oid(&repo, "-D"), None);

    let err = engine
        .create_branch(
            "missing-start",
            Some(BranchStart::revision("origin/no-such-branch")),
        )
        .expect_err("invalid start point must fail");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(err.to_write_error().message.contains("missing-start"));
    assert_eq!(branch_oid(&repo, "missing-start"), None);

    let lock = repo
        .path()
        .join(".git")
        .join("refs")
        .join("heads")
        .join("locked.lock");
    fs::write(&lock, "locked by test").expect("write ref lock");
    let err = engine
        .create_branch("locked", None)
        .expect_err("ref lock must fail");
    let _ = fs::remove_file(&lock);
    match &err {
        BranchError::Failed { error } => {
            assert_eq!(error.kind, WriteErrorKind::LockConflict);
            assert!(error.lock_conflict, "lock_conflict flag must be set");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(err.kind(), WriteErrorKind::LockConflict);
    assert_eq!(branch_oid(&repo, "locked"), None);
    engine
        .create_branch("locked", None)
        .expect("create after lock removed");
    assert!(branch_oid(&repo, "locked").is_some());
}

#[test]
fn rename_branch_moves_ref_and_updates_current_head_ref() {
    let repo = init_repo_on_main();
    let base = repo.head();
    repo.git(&["branch", "old-name"]);
    let engine = engine_for(&repo);

    let outcome = engine
        .rename_branch("old-name", "new-name")
        .expect("rename non-current branch");
    assert_eq!(outcome.new_head, None);
    assert_eq!(branch_oid(&repo, "old-name"), None);
    assert_eq!(branch_oid(&repo, "new-name"), Some(base.clone()));

    let outcome = engine
        .rename_branch("main", "trunk")
        .expect("rename current branch");
    assert_eq!(outcome.new_head, None);
    assert_eq!(branch_oid(&repo, "main"), None);
    assert_eq!(branch_oid(&repo, "trunk"), Some(base.clone()));
    assert_eq!(
        git_ok(repo.path(), &["symbolic-ref", "--short", "HEAD"]).trim(),
        "trunk"
    );
    assert_eq!(repo.head(), base);

    repo.git(&["branch", "taken"]);
    let err = engine
        .rename_branch("trunk", "taken")
        .expect_err("target already exists");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(err.to_write_error().message.contains("trunk"));
    assert_eq!(branch_oid(&repo, "trunk"), Some(base.clone()));
    assert_eq!(branch_oid(&repo, "taken"), Some(base.clone()));

    let err = engine
        .rename_branch("no-such-branch", "whatever")
        .expect_err("missing source branch");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(err.to_write_error().message.contains("no-such-branch"));
    assert_eq!(branch_oid(&repo, "whatever"), None);

    let err = engine
        .rename_branch("trunk", "bad..name")
        .expect_err("invalid new name");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert_eq!(branch_oid(&repo, "trunk"), Some(base));
}

#[test]
fn delete_local_branch_requires_merge_or_force_and_refuses_current() {
    let repo = init_repo_on_main();

    repo.git(&["switch", "-q", "-c", "merged"]);
    repo.add_file("merged.txt", "merged\n");
    repo.git(&["commit", "-q", "-m", "merged work"]);
    let merged_tip = repo.head();
    repo.git(&["switch", "-q", "main"]);
    repo.git(&["merge", "-q", "--ff-only", "merged"]);
    assert_eq!(repo.head(), merged_tip);

    let engine = engine_for(&repo);
    let op = WriteOp::DeleteBranch {
        name: "merged".into(),
        force: false,
    };
    let expected = engine.delete_branch_argv("merged", false);
    assert_eq!(engine.plan(&op), vec![expected.clone()]);
    let mut events: Vec<WriteEvent> = Vec::new();
    let outcome = engine
        .run(op, &mut |event| events.push(event))
        .expect("delete merged branch with -d");
    assert_eq!(outcome.new_head, None);
    assert_eq!(events.len(), 2);
    match &events[0] {
        WriteEvent::Command { argv } => assert_eq!(argv, &expected),
        other => panic!("expected Command first, got {other:?}"),
    }
    match &events[1] {
        WriteEvent::CommandDone { argv, .. } => assert_eq!(argv, &expected),
        other => panic!("expected CommandDone second, got {other:?}"),
    }
    assert_eq!(branch_oid(&repo, "merged"), None);

    repo.git(&["switch", "-q", "-c", "topic"]);
    repo.add_file("topic.txt", "topic\n");
    repo.git(&["commit", "-q", "-m", "topic work"]);
    let topic_tip = repo.head();
    repo.git(&["switch", "-q", "main"]);

    let err = engine
        .delete_branch("topic", false)
        .expect_err("-d must refuse unmerged branch");
    match &err {
        BranchError::NotMerged { branch, stderr } => {
            assert_eq!(branch, "topic");
            assert!(
                stderr.to_ascii_lowercase().contains("not fully merged"),
                "stderr: {stderr}"
            );
        }
        other => panic!("expected NotMerged, got {other:?}"),
    }
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    let werr = err.to_write_error();
    assert!(
        werr.message.contains("not fully merged"),
        "{}",
        werr.message
    );
    assert!(werr.message.contains("force=true"), "{}", werr.message);
    assert_eq!(branch_oid(&repo, "topic"), Some(topic_tip.clone()));
    assert_eq!(repo.head(), merged_tip);

    let outcome = engine
        .delete_branch("topic", true)
        .expect("force delete unmerged branch");
    assert_eq!(outcome.new_head, None);
    assert_eq!(branch_oid(&repo, "topic"), None);

    for force in [false, true] {
        let err = engine
            .delete_branch("main", force)
            .expect_err("current branch must be refused");
        match &err {
            BranchError::CurrentBranch { branch } => assert_eq!(branch, "main"),
            other => panic!("expected CurrentBranch, got {other:?}"),
        }
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
        assert!(
            err.to_write_error()
                .message
                .contains("currently checked out")
        );
        assert_eq!(branch_oid(&repo, "main"), Some(merged_tip.clone()));
        assert_eq!(
            git_ok(repo.path(), &["symbolic-ref", "--short", "HEAD"]).trim(),
            "main"
        );
    }

    let err = engine
        .delete_branch("ghost", false)
        .expect_err("missing branch must fail");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(err.to_write_error().message.contains("ghost"));
}

#[test]
fn delete_remote_branch_is_explicit_and_never_force() {
    let repo = init_repo_on_main();
    let bare = init_bare_remote(&repo, "remote.git");
    let remote_url = slash_path(&bare);
    repo.git(&["remote", "add", "origin", &remote_url]);
    repo.git(&["push", "-q", "-u", "origin", "main"]);
    repo.git(&["push", "-q", "origin", "HEAD:refs/heads/topic"]);
    assert!(
        git_ok(&bare, &["show-ref", "--verify", "refs/heads/topic"]).contains("refs/heads/topic")
    );

    let engine = engine_for(&repo);
    let repo_str = repo.path().to_string_lossy().into_owned();
    let expected = argv(&[
        "git", "-C", &repo_str, "push", "origin", "--delete", "topic",
    ]);
    let delete_argv = engine.delete_remote_branch_argv("origin", "topic");
    assert_eq!(delete_argv, expected);
    assert_no_force_flags(&delete_argv);
    assert_no_shell_markers(&delete_argv);
    assert!(delete_argv.iter().any(|arg| arg == "--delete"));

    let outcome = engine
        .delete_remote_branch("origin", "topic")
        .expect("delete remote branch");
    assert_eq!(outcome.new_head, None);
    assert!(
        !git_output(
            &bare,
            &["show-ref", "--verify", "--quiet", "refs/heads/topic"]
        )
        .status
        .success(),
        "remote branch must be deleted"
    );
    assert!(
        git_output(
            &bare,
            &["show-ref", "--verify", "--quiet", "refs/heads/main"]
        )
        .status
        .success(),
        "unrelated remote branch must remain"
    );

    let err = engine
        .delete_remote_branch("origin", "topic")
        .expect_err("deleting absent remote branch must fail");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(err.to_write_error().message.contains("topic"));

    let err = engine
        .delete_remote_branch("missing-remote", "main")
        .expect_err("missing remote must fail");
    assert_eq!(err.kind(), WriteErrorKind::Remote);
    assert!(err.to_write_error().message.contains("missing-remote"));
}

#[test]
fn checkout_local_branch_and_detached_head_reports_notice() {
    let repo = init_repo_on_main();
    repo.git(&["switch", "-q", "-c", "feature"]);
    repo.add_file("feature.txt", "feature\n");
    repo.git(&["commit", "-q", "-m", "feature"]);
    let feature_hex = repo.head();
    let feature_oid = oid_of(&feature_hex);
    repo.git(&["switch", "-q", "main"]);
    let main_hex = repo.head();
    let main_oid = oid_of(&main_hex);

    let engine = engine_for(&repo);
    let repo_str = repo.path().to_string_lossy().into_owned();
    let expected = argv(&["git", "-C", &repo_str, "switch", "feature"]);
    let op = WriteOp::CheckoutBranch {
        name: "feature".into(),
    };
    assert_eq!(engine.plan(&op), vec![expected.clone()]);
    assert_eq!(engine.checkout_branch_argv("feature"), expected);
    assert_no_force_flags(&expected);
    assert_no_shell_markers(&expected);

    let mut events: Vec<WriteEvent> = Vec::new();
    let outcome = engine
        .run(op, &mut |event| events.push(event))
        .expect("checkout local branch via WriteOp");
    assert_eq!(outcome.new_head, Some(feature_oid));
    assert_eq!(events.len(), 2);
    match &events[0] {
        WriteEvent::Command { argv } => assert_eq!(argv, &expected),
        other => panic!("expected Command first, got {other:?}"),
    }
    match &events[1] {
        WriteEvent::CommandDone { argv, .. } => assert_eq!(argv, &expected),
        other => panic!("expected CommandDone second, got {other:?}"),
    }
    assert_eq!(
        git_ok(repo.path(), &["symbolic-ref", "--short", "HEAD"]).trim(),
        "feature"
    );
    assert_eq!(repo.head(), feature_hex);
    assert_eq!(
        fs::read_to_string(repo.path().join("feature.txt")).expect("read feature file"),
        "feature\n"
    );

    let outcome = engine
        .checkout_branch("main", BranchOpOptions::default())
        .expect("checkout main");
    assert_eq!(outcome.head, main_oid);
    assert_eq!(outcome.branch.as_deref(), Some("main"));
    assert!(!outcome.detached);
    assert_eq!(outcome.detached_notice, None);
    assert!(!repo.path().join("feature.txt").exists());

    let detach_argv = engine.checkout_commit_argv(feature_oid);
    assert_eq!(
        detach_argv,
        argv(&["git", "-C", &repo_str, "switch", "--detach", &feature_hex,])
    );
    assert_no_force_flags(&detach_argv);
    assert_no_shell_markers(&detach_argv);
    let detached = engine
        .checkout_commit(feature_oid, BranchOpOptions::default())
        .expect("detached checkout");
    assert_eq!(detached.head, feature_oid);
    assert!(detached.detached);
    assert_eq!(detached.branch, None);
    let notice = detached.detached_notice.expect("detached notice");
    assert!(notice.contains("detached HEAD"), "{notice}");
    assert!(notice.contains(&feature_hex), "{notice}");
    assert_eq!(repo.head(), feature_hex);
    assert!(
        !git_output(repo.path(), &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .status
            .success(),
        "HEAD must be detached"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("feature.txt")).expect("read feature file"),
        "feature\n"
    );

    let attached = engine
        .checkout_branch("main", BranchOpOptions::new())
        .expect("attach back to main");
    assert_eq!(attached.head, main_oid);
    assert_eq!(attached.branch.as_deref(), Some("main"));
    assert!(!attached.detached);

    let missing = Oid::from_hex("0000000000000000000000000000000000000000").unwrap();
    let err = engine
        .checkout_commit(missing, BranchOpOptions::default())
        .expect_err("missing commit must fail");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(err.to_write_error().message.contains(&missing.to_string()));
    assert_eq!(repo.head(), main_hex);
}

#[test]
fn checkout_protects_dirty_worktree_for_staged_unstaged_untracked_and_detached() {
    for (kind, marker) in [
        ("unstaged", " M base.txt"),
        ("staged", "M  base.txt"),
        ("untracked", "?? untracked.txt"),
    ] {
        let repo = init_repo_on_main();
        repo.git(&["switch", "-q", "-c", "feature"]);
        repo.add_file("feature.txt", "feature\n");
        repo.git(&["commit", "-q", "-m", "feature"]);
        let feature_hex = repo.head();
        let feature_oid = oid_of(&feature_hex);
        repo.git(&["switch", "-q", "main"]);
        let main_hex = repo.head();
        let main_oid = oid_of(&main_hex);

        match kind {
            "unstaged" => repo.write_file("base.txt", "changed unstaged\n"),
            "staged" => {
                repo.write_file("base.txt", "changed staged\n");
                repo.git(&["add", "base.txt"]);
            }
            "untracked" => repo.write_file("untracked.txt", "new untracked\n"),
            _ => unreachable!(),
        }

        let engine = engine_for(&repo);
        let err = engine
            .checkout_branch("feature", BranchOpOptions::default())
            .expect_err("dirty worktree must block checkout by default");
        match &err {
            BranchError::DirtyWorktree { status } => {
                assert!(
                    !status.trim().is_empty(),
                    "{kind}: status must not be empty"
                );
                assert!(
                    status.contains(marker),
                    "{kind}: expected marker {marker:?} in status {status:?}"
                );
            }
            other => panic!("{kind}: expected DirtyWorktree, got {other:?}"),
        }
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
        let werr = err.to_write_error();
        assert_eq!(werr.kind, WriteErrorKind::Precondition);
        assert!(werr.message.contains("dirty"), "{}", werr.message);
        assert!(
            werr.message.contains("allow_dirty=true"),
            "{}",
            werr.message
        );
        assert_eq!(repo.head(), main_hex);
        assert_eq!(
            git_ok(repo.path(), &["symbolic-ref", "--short", "HEAD"]).trim(),
            "main"
        );

        let mut events: Vec<WriteEvent> = Vec::new();
        let trait_err = engine
            .run(
                WriteOp::CheckoutBranch {
                    name: "feature".into(),
                },
                &mut |event| events.push(event),
            )
            .expect_err("WriteOp checkout must also refuse dirty worktree");
        assert_eq!(trait_err.kind, WriteErrorKind::Precondition);
        assert!(trait_err.message.contains("dirty"), "{}", trait_err.message);
        assert!(
            events.is_empty(),
            "{kind}: preflight rejection must not emit a Command event"
        );
        assert_eq!(repo.head(), main_hex);

        let outcome = engine
            .checkout_branch("feature", BranchOpOptions::new().with_allow_dirty(true))
            .expect("allow_dirty lets git switch carry non-conflicting changes");
        assert_eq!(outcome.head, feature_oid);
        assert_eq!(outcome.branch.as_deref(), Some("feature"));
        assert_eq!(repo.head(), feature_hex);
        match kind {
            "unstaged" => assert_eq!(
                fs::read_to_string(repo.path().join("base.txt")).expect("read base"),
                "changed unstaged\n"
            ),
            "staged" => {
                assert_eq!(
                    fs::read_to_string(repo.path().join("base.txt")).expect("read base"),
                    "changed staged\n"
                );
                let cached = git_ok(repo.path(), &["diff", "--cached", "--name-only"]);
                assert!(
                    cached.lines().any(|line| line == "base.txt"),
                    "staged change should carry across: {cached:?}"
                );
            }
            "untracked" => assert_eq!(
                fs::read_to_string(repo.path().join("untracked.txt")).expect("read untracked"),
                "new untracked\n"
            ),
            _ => unreachable!(),
        }

        let err = engine
            .checkout_commit(main_oid, BranchOpOptions::default())
            .expect_err("dirty worktree must block detached checkout by default");
        assert!(
            matches!(err, BranchError::DirtyWorktree { .. }),
            "{kind}: expected DirtyWorktree, got {err:?}"
        );
        assert_eq!(repo.head(), feature_hex);
        let detached = engine
            .checkout_commit(main_oid, BranchOpOptions::new().with_allow_dirty(true))
            .expect("allow_dirty detached checkout");
        assert_eq!(detached.head, main_oid);
        assert!(detached.detached);
        assert_eq!(repo.head(), main_hex);
    }
}

#[test]
fn checkout_with_allow_dirty_still_refuses_when_git_would_overwrite_files() {
    let repo = init_repo_on_main();
    repo.git(&["switch", "-q", "-c", "feature"]);
    repo.add_file("collision.txt", "tracked on feature\n");
    repo.git(&["commit", "-q", "-m", "collision"]);
    let feature_oid = oid_of(&repo.head());
    repo.git(&["switch", "-q", "main"]);
    let main_hex = repo.head();
    repo.write_file("collision.txt", "local untracked\n");

    let engine = engine_for(&repo);
    let err = engine
        .checkout_branch("feature", BranchOpOptions::new().with_allow_dirty(true))
        .expect_err("git itself must refuse overwriting untracked file");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    let werr = err.to_write_error();
    assert!(
        werr.message.contains("would be overwritten"),
        "{}",
        werr.message
    );
    assert!(werr.message.contains("feature"), "{}", werr.message);
    assert_eq!(repo.head(), main_hex);
    assert_eq!(
        git_ok(repo.path(), &["symbolic-ref", "--short", "HEAD"]).trim(),
        "main"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("collision.txt")).expect("read collision"),
        "local untracked\n"
    );
    assert_eq!(branch_oid(&repo, "feature"), Some(feature_oid.to_string()));
}

#[test]
fn checkout_and_delete_detect_branch_occupied_by_linked_worktree() {
    let repo = init_repo_on_main();
    repo.git(&["branch", "topic"]);
    let linked = repo.root().join("linked-worktree");
    let linked_arg = slash_path(&linked);
    git_ok(
        repo.path(),
        &["worktree", "add", "-q", &linked_arg, "topic"],
    );
    assert_eq!(
        git_ok(&linked, &["symbolic-ref", "--short", "HEAD"]).trim(),
        "topic"
    );

    let engine = engine_for(&repo);
    let err = engine
        .checkout_branch("topic", BranchOpOptions::default())
        .expect_err("branch checked out in another worktree must fail");
    match &err {
        BranchError::WorktreeOccupied {
            branch,
            worktree_path,
        } => {
            assert_eq!(branch, "topic");
            assert!(
                same_path(worktree_path, &linked),
                "reported {} vs linked {}",
                worktree_path.display(),
                linked.display()
            );
            assert_eq!(err.worktree_path(), Some(worktree_path.as_path()));
        }
        other => panic!("expected WorktreeOccupied, got {other:?}"),
    }
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    let werr = err.to_write_error();
    assert!(werr.message.contains("topic"), "{}", werr.message);
    let reported_path = err.worktree_path().expect("path").display().to_string();
    assert!(werr.message.contains(&reported_path), "{}", werr.message);
    assert_eq!(
        git_ok(repo.path(), &["symbolic-ref", "--short", "HEAD"]).trim(),
        "main"
    );

    let err = engine
        .checkout_branch("topic", BranchOpOptions::new().with_allow_dirty(true))
        .expect_err("allow_dirty must not bypass worktree occupancy");
    assert!(matches!(err, BranchError::WorktreeOccupied { .. }));

    let mut events: Vec<WriteEvent> = Vec::new();
    let trait_err = engine
        .run(
            WriteOp::CheckoutBranch {
                name: "topic".into(),
            },
            &mut |event| events.push(event),
        )
        .expect_err("WriteOp checkout must report occupancy");
    assert_eq!(trait_err.kind, WriteErrorKind::Precondition);
    assert!(trait_err.message.contains(&reported_path));
    assert!(
        events.is_empty(),
        "occupancy preflight must not emit events"
    );

    for force in [false, true] {
        let err = engine
            .delete_branch("topic", force)
            .expect_err("branch occupied by another worktree cannot be deleted");
        match &err {
            BranchError::WorktreeOccupied {
                branch,
                worktree_path,
            } => {
                assert_eq!(branch, "topic");
                assert!(same_path(worktree_path, &linked));
            }
            other => panic!("expected WorktreeOccupied, got {other:?}"),
        }
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
        assert!(branch_oid(&repo, "topic").is_some());
    }

    let current = engine
        .checkout_branch("main", BranchOpOptions::default())
        .expect("current worktree's own branch is not an occupancy conflict");
    assert_eq!(current.branch.as_deref(), Some("main"));
}

#[test]
fn branch_argv_are_exact_arrays_without_force_or_shell_concatenation() {
    let repo = TestRepo::new();
    let engine = engine_for(&repo);
    let repo_str = repo.path().to_string_lossy().into_owned();
    let oid_hex = "0123456789abcdef0123456789abcdef01234567".to_owned();
    let oid = Oid::from_hex(&oid_hex).unwrap();

    let create_none_plan = engine.plan(&WriteOp::CreateBranch {
        name: "feature/one".into(),
        start: None,
    });
    let create_none_expected = argv(&["git", "-C", &repo_str, "branch", "feature/one"]);
    assert_eq!(create_none_plan, vec![create_none_expected.clone()]);
    assert_eq!(
        engine.create_branch_argv("feature/one", None),
        create_none_expected
    );
    assert_no_force_flags(&create_none_expected);

    let create_oid_plan = engine.plan(&WriteOp::CreateBranch {
        name: "feature/two".into(),
        start: Some(oid),
    });
    let create_oid_expected = argv(&["git", "-C", &repo_str, "branch", "feature/two", &oid_hex]);
    assert_eq!(create_oid_plan, vec![create_oid_expected.clone()]);
    assert_no_force_flags(&create_oid_expected);

    let delete_soft_plan = engine.plan(&WriteOp::DeleteBranch {
        name: "feature/one".into(),
        force: false,
    });
    let delete_soft_expected = argv(&["git", "-C", &repo_str, "branch", "-d", "feature/one"]);
    assert_eq!(delete_soft_plan, vec![delete_soft_expected.clone()]);
    assert_eq!(
        engine.delete_branch_argv("feature/one", false),
        delete_soft_expected
    );
    assert_no_force_flags(&delete_soft_expected);
    assert!(!delete_soft_expected.iter().any(|arg| arg == "-D"));

    let delete_force_plan = engine.plan(&WriteOp::DeleteBranch {
        name: "feature/one".into(),
        force: true,
    });
    let delete_force_expected = argv(&["git", "-C", &repo_str, "branch", "-D", "feature/one"]);
    assert_eq!(delete_force_plan, vec![delete_force_expected.clone()]);
    assert_no_force_flags(&delete_force_expected);
    assert_eq!(
        delete_force_expected
            .iter()
            .filter(|arg| *arg == "-D")
            .count(),
        1
    );

    let checkout_plan = engine.plan(&WriteOp::CheckoutBranch {
        name: "feature/one".into(),
    });
    let checkout_expected = argv(&["git", "-C", &repo_str, "switch", "feature/one"]);
    assert_eq!(checkout_plan, vec![checkout_expected.clone()]);
    assert_eq!(
        engine.checkout_branch_argv("feature/one"),
        checkout_expected
    );
    assert_no_force_flags(&checkout_expected);

    let rename_expected = argv(&["git", "-C", &repo_str, "branch", "-m", "old", "new"]);
    assert_eq!(engine.rename_branch_argv("old", "new"), rename_expected);
    assert_no_force_flags(&rename_expected);

    let detach_expected = argv(&["git", "-C", &repo_str, "switch", "--detach", &oid_hex]);
    assert_eq!(engine.checkout_commit_argv(oid), detach_expected);
    assert_no_force_flags(&detach_expected);

    let remote_expected = argv(&[
        "git",
        "-C",
        &repo_str,
        "push",
        "origin",
        "--delete",
        "feature/x",
    ]);
    assert_eq!(
        engine.delete_remote_branch_argv("origin", "feature/x"),
        remote_expected
    );
    assert_no_force_flags(&remote_expected);
    assert_no_shell_markers(&remote_expected);
    assert!(remote_expected.iter().any(|arg| arg == "--delete"));

    for all in [
        &create_none_expected,
        &create_oid_expected,
        &delete_soft_expected,
        &delete_force_expected,
        &checkout_expected,
        &rename_expected,
        &detach_expected,
        &remote_expected,
    ] {
        assert_eq!(all.first().map(String::as_str), Some("git"));
        assert_no_force_flags(all);
        assert_no_shell_markers(all);
    }

    // 参数永远保持为单个 argv 元素，不拆词、不拼 shell。
    let weird = "feature; touch pwned";
    let weird_plan = engine.plan(&WriteOp::CreateBranch {
        name: weird.into(),
        start: None,
    });
    assert_eq!(weird_plan[0].len(), 5);
    assert_eq!(weird_plan[0][4], weird);
    assert!(
        !weird_plan[0]
            .iter()
            .any(|arg| arg == "touch" || arg == "pwned" || arg == ";")
    );
    let weird_rename = engine.rename_branch_argv("old;echo", "new;echo");
    assert_eq!(
        weird_rename,
        argv(&[
            "git", "-C", &repo_str, "branch", "-m", "old;echo", "new;echo",
        ])
    );
    let weird_remote = engine.delete_remote_branch_argv("origin", "feature;touch");
    assert_eq!(
        weird_remote,
        argv(&[
            "git",
            "-C",
            &repo_str,
            "push",
            "origin",
            "--delete",
            "feature;touch",
        ])
    );

    let err = engine
        .create_branch(weird, None)
        .expect_err("invalid name with space must fail via git, not shell");
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert!(!repo.path().join("pwned").exists());
    assert!(!repo.root().join("pwned").exists());
    assert_eq!(branch_oid(&repo, weird), None);
}
