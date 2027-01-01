//! 真实 git 临时仓库端到端测试：提交 / amend / 钩子 / 模板 / 草稿保留 / argv 红线。

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::TestRepo;
use git_engine::{GitWriteEngine, Oid, WriteError, WriteErrorKind, WriteEvent, WriteOp};
use git_write::{CommitError, CommitRequest, GitCliWriteEngine};

fn engine_for(repo: &TestRepo) -> GitCliWriteEngine {
    GitCliWriteEngine::new(repo.path()).with_temp_dir(repo.tmp_dir())
}

fn assert_no_forbidden_args(argv: &[String]) {
    assert!(
        !argv
            .iter()
            .any(|arg| arg == "--no-verify" || arg.starts_with("--no-verify=")),
        "argv must never contain --no-verify: {argv:?}"
    );
    assert!(
        !argv.iter().any(|arg| arg == "-m" || arg == "--message"),
        "argv must never use -m/--message: {argv:?}"
    );
}

#[test]
fn ordinary_commit_preserves_multiline_unicode_and_reads_back_from_git() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "hello\n");
    let engine = engine_for(&repo);
    let draft = "feat: 支持 -F 多行提交\n\n正文第一行\n正文第二行\n";

    let outcome = engine
        .commit(CommitRequest::new(draft))
        .expect("commit should succeed");

    assert_eq!(outcome.oid, repo.head());
    assert_eq!(outcome.final_message, repo.head_message());
    assert_eq!(outcome.final_message, draft);
    assert_eq!(
        repo.git(&["log", "-1", "--format=%s"]).trim(),
        "feat: 支持 -F 多行提交"
    );
    assert_eq!(
        repo.git(&["log", "-1", "--format=%an|%ae"]).trim(),
        "Bosk Tester|tester@example.com"
    );
    assert_eq!(repo.git(&["show", "HEAD:a.txt"]), "hello\n");
    assert!(
        repo.status_porcelain().is_empty(),
        "worktree should be clean"
    );
    assert!(
        repo.tmp_is_empty(),
        "temp message/trace files must be cleaned"
    );
}

#[test]
fn write_op_commit_plan_matches_events_and_preserves_caller_file() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "hello\n");
    let engine = engine_for(&repo);
    let message_file = repo.path().join(".git").join("write op message.txt");
    fs::write(&message_file, "feat: via WriteOp\n\nbody\n").unwrap();

    let op = WriteOp::Commit {
        message_file: message_file.clone(),
        allow_empty: false,
    };
    let plan = engine.plan(&op);
    let expected = engine.commit_argv(&message_file, false, false);
    assert_eq!(plan, vec![expected.clone()]);
    assert_eq!(
        expected,
        vec![
            "git".to_owned(),
            "-C".to_owned(),
            repo.path().to_string_lossy().into_owned(),
            "-c".to_owned(),
            "core.editor=true".to_owned(),
            "commit".to_owned(),
            "-F".to_owned(),
            message_file.to_string_lossy().into_owned(),
        ]
    );
    assert_no_forbidden_args(&expected);

    let mut events: Vec<WriteEvent> = Vec::new();
    let outcome = engine
        .run(op.clone(), &mut |event| events.push(event))
        .expect("WriteOp::Commit should succeed");
    assert_eq!(events.len(), 2);
    match &events[0] {
        WriteEvent::Command { argv } => assert_eq!(argv, &expected),
        other => panic!("expected Command first, got {other:?}"),
    }
    match &events[1] {
        WriteEvent::CommandDone { argv, .. } => assert_eq!(argv, &expected),
        other => panic!("expected CommandDone second, got {other:?}"),
    }
    assert_eq!(outcome.new_head, Some(Oid::from_hex(&repo.head()).unwrap()));
    assert_eq!(repo.head_message(), "feat: via WriteOp\n\nbody\n");
    assert!(outcome.stdout.contains("via WriteOp"));
    assert!(
        message_file.exists(),
        "caller-provided message file must not be deleted"
    );

    // 无暂存改动 → Precondition；只发出 Command，不发出 CommandDone。
    let mut failed_events: Vec<WriteEvent> = Vec::new();
    let err = engine
        .run(op.clone(), &mut |event| failed_events.push(event))
        .expect_err("nothing staged must fail");
    assert_eq!(err.kind, WriteErrorKind::Precondition);
    assert!(!err.lock_conflict);
    assert!(err.hook_rejected.is_none());
    assert!(matches!(
        failed_events.as_slice(),
        [WriteEvent::Command { .. }]
    ));

    // allow_empty → --allow-empty 成功。
    let old_head = repo.head();
    let empty_op = WriteOp::Commit {
        message_file: message_file.clone(),
        allow_empty: true,
    };
    assert!(
        engine.plan(&empty_op)[0]
            .iter()
            .any(|arg| arg == "--allow-empty")
    );
    let empty_outcome = engine
        .run(empty_op, &mut |_| {})
        .expect("--allow-empty should succeed");
    assert_eq!(empty_outcome.new_head.unwrap().to_string(), repo.head());
    assert_ne!(repo.head(), old_head);
    assert_eq!(repo.rev_count(), "2");
    assert!(repo.tmp_is_empty());
}

#[test]
fn amend_replaces_commit_preserves_author_and_adds_staged_changes() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "one\n");
    let engine = engine_for(&repo);

    let first = engine
        .commit(CommitRequest::new("feat: initial\n\nbody\n"))
        .expect("initial");
    let original_author = repo.git(&["log", "-1", "--format=%an|%ae|%at"]);

    // 仅改消息的 amend（无暂存改动也允许）。
    let second = engine
        .commit(CommitRequest::new("feat: amended message\n\nnew body\n").with_amend(true))
        .expect("message-only amend");
    assert_ne!(first.oid, second.oid);
    assert_eq!(second.oid, repo.head());
    assert_eq!(repo.rev_count(), "1");
    assert_eq!(repo.head_message(), "feat: amended message\n\nnew body\n");
    assert_eq!(
        repo.git(&["log", "-1", "--format=%an|%ae|%at"]),
        original_author
    );
    assert_eq!(repo.git(&["show", "HEAD:a.txt"]), "one\n");

    // 追加暂存改动的 amend。
    repo.add_file("b.txt", "two\n");
    let third = engine
        .commit(CommitRequest::new("feat: amended with b\n").with_amend(true))
        .expect("amend with staged change");
    assert_ne!(third.oid, second.oid);
    assert_eq!(third.oid, repo.head());
    assert_eq!(repo.rev_count(), "1");
    assert_eq!(repo.head_message(), "feat: amended with b\n");
    assert_eq!(repo.git(&["show", "HEAD:b.txt"]), "two\n");
    assert_eq!(
        repo.git(&["log", "-1", "--format=%an|%ae|%at"]),
        original_author
    );
    assert!(repo.status_porcelain().is_empty());
    assert!(repo.tmp_is_empty());
}

#[test]
fn commit_without_changes_fails_with_draft_and_allow_empty_succeeds() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "one\n");
    let engine = engine_for(&repo);
    let initial = engine
        .commit(CommitRequest::new("chore: base\n"))
        .expect("base commit");
    let head_before = repo.head();

    let draft = "draft: nothing staged\n\nkeep me exactly\n";
    let err = engine
        .commit(CommitRequest::new(draft))
        .expect_err("nothing to commit");
    match &err {
        CommitError::Failed { error, draft: kept } => {
            assert_eq!(error.kind, WriteErrorKind::Precondition);
            assert!(!error.lock_conflict);
            assert_eq!(kept, draft);
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert_eq!(err.draft(), draft);
    assert_eq!(err.hook_output(), None);
    assert_eq!(repo.head(), head_before);
    assert_eq!(initial.oid, head_before);
    assert!(repo.tmp_is_empty());

    let empty_draft = "chore: empty commit\n";
    let outcome = engine
        .commit(CommitRequest::new(empty_draft).with_allow_empty(true))
        .expect("allow-empty should succeed");
    assert_eq!(outcome.oid, repo.head());
    assert_ne!(outcome.oid, head_before);
    assert_eq!(outcome.final_message, empty_draft);
    assert_eq!(repo.rev_count(), "2");
    assert!(repo.tmp_is_empty());
}

#[test]
fn prepare_commit_msg_hook_rewrites_message_and_gets_message_source_argument() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "one\n");
    repo.write_hook(
        "prepare-commit-msg",
        r#"#!/bin/sh
printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$PWD/.git/prepare-args.log"
printf '\n[prepared]\n' >> "$1"
"#,
    );
    let engine = engine_for(&repo);
    let draft = "feat: draft subject\n\nbody\n";

    let outcome = engine
        .commit(CommitRequest::new(draft))
        .expect("commit with prepare hook");
    assert_eq!(
        repo.head_message(),
        "feat: draft subject\n\nbody\n\n[prepared]\n"
    );
    assert_eq!(outcome.final_message, repo.head_message());
    assert_ne!(outcome.final_message, draft);
    let log = repo.read_git_file("prepare-args.log");
    let parts: Vec<&str> = log
        .lines()
        .next()
        .expect("prepare hook ran")
        .split('|')
        .collect();
    assert_eq!(parts.len(), 3);
    assert!(parts[0].ends_with("COMMIT_EDITMSG"), "arg1 = {}", parts[0]);
    assert_eq!(parts[1], "message");
    assert_eq!(parts[2], "");
    assert!(repo.tmp_is_empty());

    // amend 路径：prepare-commit-msg 同样收到 source=message，改写成为最终消息。
    repo.add_file("b.txt", "two\n");
    repo.write_hook(
        "prepare-commit-msg",
        r#"#!/bin/sh
printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$PWD/.git/prepare-args.log"
printf 'hook: rewritten on amend\n' > "$1"
"#,
    );
    repo.write_hook(
        "commit-msg",
        "#!/bin/sh\nprintf '\\n[commit-msg-amend]\\n' >> \"$1\"\n",
    );
    let amended = engine
        .commit(CommitRequest::new("ignored amend draft\n").with_amend(true))
        .expect("amend with prepare hook");
    assert_eq!(
        amended.final_message,
        "hook: rewritten on amend\n\n[commit-msg-amend]\n"
    );
    assert_eq!(
        repo.head_message(),
        "hook: rewritten on amend\n\n[commit-msg-amend]\n"
    );
    let log = repo.read_git_file("prepare-args.log");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2);
    let parts: Vec<&str> = lines[1].split('|').collect();
    assert!(parts[0].ends_with("COMMIT_EDITMSG"), "arg1 = {}", parts[0]);
    assert_eq!(parts[1], "message");
    assert_eq!(parts[2], "");
    assert_eq!(repo.rev_count(), "1");
    assert!(repo.tmp_is_empty());
}

#[test]
fn commit_msg_rejection_returns_rejected_with_output_draft_and_unchanged_head() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "one\n");
    let engine = engine_for(&repo);
    let initial = engine
        .commit(CommitRequest::new("chore: base\n"))
        .expect("base");
    repo.add_file("a.txt", "two\n");
    repo.write_hook(
        "commit-msg",
        r#"#!/bin/sh
echo "HOOK-STDOUT: policy rejected subject"
echo "HOOK-STDERR: add ticket reference" >&2
exit 7
"#,
    );
    let head_before = repo.head();
    let draft = "draft: keep this exact text\n\nbody line\n";

    let err = engine
        .commit(CommitRequest::new(draft))
        .expect_err("commit-msg must reject");
    assert!(err.is_hook_rejected());
    assert_eq!(err.kind(), WriteErrorKind::HookRejected);
    assert_eq!(err.draft(), draft);
    let hook_output = err
        .hook_output()
        .expect("hook output must be captured")
        .to_owned();
    assert!(
        hook_output.contains("HOOK-STDOUT: policy rejected subject"),
        "{hook_output}"
    );
    assert!(
        hook_output.contains("HOOK-STDERR: add ticket reference"),
        "{hook_output}"
    );
    match &err {
        CommitError::Rejected {
            hook_output: raw,
            draft: kept,
        } => {
            assert_eq!(raw, &hook_output);
            assert_eq!(kept, draft);
        }
        other => panic!("expected Rejected, got {other:?}"),
    }

    let mapped: WriteError = err.clone().into();
    assert_eq!(mapped.kind, WriteErrorKind::HookRejected);
    assert_eq!(mapped.hook_rejected.as_deref(), Some(hook_output.as_str()));
    assert!(!mapped.lock_conflict);

    assert_eq!(repo.head(), head_before);
    assert_eq!(initial.oid, head_before);
    assert_eq!(
        repo.git(&["show", ":a.txt"]),
        "two\n",
        "staged change must remain staged"
    );
    assert_eq!(repo.status_porcelain(), "M  a.txt\n");
    assert!(repo.tmp_is_empty());

    // Trait 路径同样映射为 WriteErrorKind::HookRejected + hook_rejected。
    let message_file = repo.path().join(".git").join("reject msg.txt");
    fs::write(&message_file, draft).unwrap();
    let err2 = engine
        .run(
            WriteOp::Commit {
                message_file,
                allow_empty: false,
            },
            &mut |_| {},
        )
        .expect_err("WriteOp::Commit must reject");
    assert_eq!(err2.kind, WriteErrorKind::HookRejected);
    assert!(
        err2.hook_rejected
            .as_deref()
            .unwrap()
            .contains("HOOK-STDERR")
    );
    assert_eq!(err2.exit_code, Some(1));
    assert_eq!(repo.head(), head_before);
}

#[test]
fn amend_commit_msg_rejection_preserves_original_commit_and_draft() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "one\n");
    let engine = engine_for(&repo);
    let initial = engine
        .commit(CommitRequest::new("chore: base\n"))
        .expect("base");
    repo.add_file("a.txt", "two\n");
    repo.write_hook(
        "commit-msg",
        "#!/bin/sh\necho \"AMEND-REJECTED\" >&2\nexit 1\n",
    );
    let head_before = repo.head();
    let draft = "draft: amend must be rejected\n";

    let err = engine
        .commit(CommitRequest::new(draft).with_amend(true))
        .expect_err("commit-msg must reject amend");
    assert!(err.is_hook_rejected());
    assert_eq!(err.draft(), draft);
    assert!(err.hook_output().unwrap().contains("AMEND-REJECTED"));
    assert_eq!(repo.head(), head_before);
    assert_eq!(initial.oid, head_before);
    assert_eq!(repo.head_message(), "chore: base\n");
    assert_eq!(repo.git(&["show", ":a.txt"]), "two\n");
    assert!(repo.tmp_is_empty());
}

#[test]
fn silent_commit_msg_rejection_is_still_detected_as_hook_rejected() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "one\n");
    let engine = engine_for(&repo);
    engine
        .commit(CommitRequest::new("chore: base\n"))
        .expect("base");
    repo.add_file("a.txt", "two\n");
    repo.write_hook("commit-msg", "#!/bin/sh\nexit 1\n");
    let head_before = repo.head();
    let draft = "draft: silent rejection\n";

    let err = engine
        .commit(CommitRequest::new(draft))
        .expect_err("silent hook must reject");
    assert!(err.is_hook_rejected(), "got {err:?}");
    assert_eq!(err.kind(), WriteErrorKind::HookRejected);
    assert_eq!(err.draft(), draft);
    assert_eq!(err.hook_output(), Some(""));
    assert_eq!(repo.head(), head_before);
    assert!(repo.tmp_is_empty());
}

#[test]
fn pre_commit_hook_runs_by_default_and_rejection_maps_to_hook_rejected() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "one\n");
    let engine = engine_for(&repo);
    repo.write_hook(
        "pre-commit",
        "#!/bin/sh\necho pre-commit-ran >> \"$PWD/.git/pre-commit.log\"\n",
    );

    // 默认运行 pre-commit 钩子 = 证明没有偷偷传 --no-verify。
    let outcome = engine
        .commit(CommitRequest::new("feat: runs pre-commit\n"))
        .expect("commit");
    assert_eq!(outcome.oid, repo.head());
    assert!(
        repo.read_git_file("pre-commit.log")
            .contains("pre-commit-ran")
    );

    repo.add_file("a.txt", "two\n");
    repo.write_hook(
        "pre-commit",
        r#"#!/bin/sh
echo "PRECOMMIT-OUT: lint failed"
echo "PRECOMMIT-ERR: fix lint" >&2
exit 1
"#,
    );
    let head_before = repo.head();
    let draft = "feat: rejected by pre-commit\n";
    let err = engine
        .commit(CommitRequest::new(draft))
        .expect_err("pre-commit rejects");
    assert!(err.is_hook_rejected());
    assert_eq!(err.draft(), draft);
    let output = err.hook_output().unwrap();
    assert!(output.contains("PRECOMMIT-OUT: lint failed"), "{output}");
    assert!(output.contains("PRECOMMIT-ERR: fix lint"), "{output}");
    assert_eq!(repo.head(), head_before);
    assert!(repo.tmp_is_empty());
}

#[test]
fn commit_template_is_ignored_under_dash_f_and_dash_m() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "one\n");
    let template = repo.path().join(".git").join("bosk-template.txt");
    fs::write(
        &template,
        "TEMPLATE-SUBJECT\n\nTEMPLATE-BODY\n# template comment\n",
    )
    .unwrap();
    repo.git(&["config", "commit.template", &template.to_string_lossy()]);
    repo.write_hook(
        "prepare-commit-msg",
        "#!/bin/sh\nprintf '%s\\n' \"$2\" >> \"$PWD/.git/template-source.log\"\n",
    );
    let engine = engine_for(&repo);

    let outcome = engine
        .commit(CommitRequest::new("ACTUAL -F SUBJECT\n\nACTUAL BODY\n"))
        .expect("-F commit");
    assert_eq!(outcome.final_message, "ACTUAL -F SUBJECT\n\nACTUAL BODY\n");
    assert!(!outcome.final_message.contains("TEMPLATE"));

    repo.add_file("b.txt", "two\n");
    let raw = repo.git_output(&["commit", "-m", "ACTUAL -m SUBJECT"]);
    assert!(
        raw.status.success(),
        "raw git commit -m failed: {}",
        String::from_utf8_lossy(&raw.stderr)
    );
    let message = repo.head_message();
    assert_eq!(message, "ACTUAL -m SUBJECT\n");
    assert!(!message.contains("TEMPLATE"));

    // commit.template 已配置，但 -F / -m 都绕过模板，prepare-commit-msg 的 source 均为 message。
    let sources = repo.read_git_file("template-source.log");
    let lines: Vec<&str> = sources.lines().collect();
    assert_eq!(lines, vec!["message", "message"]);
    assert!(repo.tmp_is_empty());
}

#[test]
fn commit_template_only_applies_when_git_opens_editor() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "one\n");
    let template = repo.path().join(".git").join("bosk-template.txt");
    fs::write(
        &template,
        "TEMPLATE-SUBJECT\n\nTEMPLATE-BODY\n# template comment\n",
    )
    .unwrap();
    repo.git(&["config", "commit.template", &template.to_string_lossy()]);
    let editor = repo.root().join("fake-editor.sh");
    fs::write(
        &editor,
        "#!/bin/sh\ncp \"$1\" \"$1.seen\"\nprintf '\\nEDITOR-APPENDED\\n' >> \"$1\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&editor).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&editor, perms).unwrap();
    }
    let editor_arg = editor.to_string_lossy().replace('\\', "/");

    // 对照路径：不带 -F/-m 时 git 启动编辑器，模板被写入 COMMIT_EDITMSG。
    let output = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .arg("commit")
        .env("GIT_EDITOR", &editor_arg)
        .output()
        .expect("spawn git commit with editor");
    assert!(
        output.status.success(),
        "git commit with fake editor failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let message = repo.head_message();
    assert!(message.contains("TEMPLATE-SUBJECT"), "{message}");
    assert!(message.contains("TEMPLATE-BODY"), "{message}");
    assert!(message.contains("EDITOR-APPENDED"), "{message}");
    assert!(!message.contains("# template comment"), "{message}");
    let seen = repo.read_git_file("COMMIT_EDITMSG.seen");
    assert!(seen.contains("TEMPLATE-SUBJECT"), "{seen}");
    assert!(seen.contains("# template comment"), "{seen}");
}

#[test]
fn editor_is_never_launched_and_hardening_environment_is_hard_wired() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "one\n");
    let editor = repo.root().join("editor.sh");
    fs::write(
        &editor,
        "#!/bin/sh\ntouch \"$PWD/.git/editor-ran\"\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&editor).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&editor, perms).unwrap();
    }
    let editor_arg = editor.to_string_lossy().replace('\\', "/");
    repo.git(&["config", "core.editor", &editor_arg]);
    repo.write_hook(
        "prepare-commit-msg",
        r#"#!/bin/sh
printf '%s|%s|%s\n' "$GIT_TERMINAL_PROMPT" "$GIT_EDITOR" "$GIT_SEQUENCE_EDITOR" >> "$PWD/.git/env.log"
"#,
    );
    let engine = engine_for(&repo);

    let started = Instant::now();
    let outcome = engine
        .commit(CommitRequest::new("feat: no editor\n"))
        .expect("commit");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "commit must not block on editor"
    );
    assert_eq!(outcome.oid, repo.head());
    assert!(
        !repo.path().join(".git").join("editor-ran").exists(),
        "editor script must never be launched"
    );
    // Git 在 hook 环境里把 GIT_EDITOR 归一为 ":"（非阻塞空编辑器），
    // GIT_TERMINAL_PROMPT / GIT_SEQUENCE_EDITOR 保持我们注入的值。
    let env_log = repo.read_git_file("env.log");
    let fields: Vec<&str> = env_log.trim().split('|').collect();
    assert_eq!(fields.len(), 3, "env.log = {env_log:?}");
    assert_eq!(fields[0], "0");
    assert!(
        fields[1] == "true" || fields[1] == ":",
        "GIT_EDITOR = {}",
        fields[1]
    );
    assert_eq!(fields[2], "true");
}

#[test]
fn index_lock_conflict_is_classified_and_preserves_draft() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "one\n");
    let engine = engine_for(&repo);
    engine
        .commit(CommitRequest::new("chore: base\n"))
        .expect("base");
    repo.add_file("a.txt", "two\n");
    let lock = repo.path().join(".git").join("index.lock");
    fs::write(&lock, "locked by test").unwrap();
    let draft = "feat: blocked by lock\n";

    let err = engine
        .commit(CommitRequest::new(draft))
        .expect_err("index.lock blocks commit");
    let _ = fs::remove_file(&lock);
    match &err {
        CommitError::Failed { error, draft: kept } => {
            assert_eq!(error.kind, WriteErrorKind::LockConflict);
            assert!(
                error.lock_conflict,
                "lock_conflict flag must be set: {error}"
            );
            assert_eq!(kept, draft);
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(err.kind(), WriteErrorKind::LockConflict);
    assert!(repo.tmp_is_empty());
}

#[test]
fn argv_never_contains_no_verify_or_dash_m_for_all_flag_combinations() {
    let repo = TestRepo::new();
    let engine = engine_for(&repo);
    let message_file = Path::new("C:/tmp/some message file.txt");
    let rendered = message_file.to_string_lossy().into_owned();

    for amend in [false, true] {
        for allow_empty in [false, true] {
            let argv = engine.commit_argv(message_file, amend, allow_empty);
            assert_no_forbidden_args(&argv);
            assert_eq!(argv[0], "git");
            assert_eq!(argv[1], "-C");
            assert_eq!(argv[2], repo.path().to_string_lossy());
            assert_eq!(argv[3], "-c");
            assert_eq!(argv[4], "core.editor=true");
            assert_eq!(argv[5], "commit");
            let amend_pos = argv.iter().position(|arg| arg == "--amend");
            assert_eq!(amend_pos.is_some(), amend);
            let empty_pos = argv.iter().position(|arg| arg == "--allow-empty");
            assert_eq!(empty_pos.is_some(), allow_empty);
            let f_pos = argv
                .iter()
                .position(|arg| arg == "-F")
                .expect("-F required");
            assert_eq!(
                argv.get(f_pos + 1),
                Some(&rendered),
                "path stays one argv element"
            );
            assert_eq!(f_pos + 2, argv.len(), "-F <file> must be the tail");
        }
    }

    for allow_empty in [false, true] {
        let plan = engine.plan(&WriteOp::Commit {
            message_file: PathBuf::from("msg.txt"),
            allow_empty,
        });
        assert_eq!(plan.len(), 1);
        assert_no_forbidden_args(&plan[0]);
        assert!(plan[0].iter().any(|arg| arg == "-F"));
    }
}

#[test]
fn other_write_ops_are_explicitly_not_implemented() {
    let repo = TestRepo::new();
    let engine = engine_for(&repo);
    let ops = vec![
        WriteOp::Stage {
            paths: vec![PathBuf::from("a.txt")],
        },
        WriteOp::Unstage {
            paths: vec![PathBuf::from("a.txt")],
        },
        WriteOp::CheckoutBranch {
            name: "main".into(),
        },
        WriteOp::CreateBranch {
            name: "feat".into(),
            start: None,
        },
        WriteOp::DeleteBranch {
            name: "feat".into(),
            force: false,
        },
        WriteOp::Stash {
            include_untracked: false,
            message: None,
        },
        WriteOp::StashPop { stash_ref: None },
        WriteOp::Tag {
            name: "v1".into(),
            annotate: false,
            target: None,
            message_file: None,
        },
    ];
    for op in ops {
        assert!(
            engine.plan(&op).is_empty(),
            "plan for unsupported op should be empty"
        );
        let mut called = false;
        let err = engine
            .run(op.clone(), &mut |_| called = true)
            .expect_err("unsupported op must error");
        assert_eq!(err.kind, WriteErrorKind::Other);
        assert!(
            err.message.contains("not implemented"),
            "op {op:?}: {}",
            err.message
        );
        assert!(!called, "no events for unsupported op");
    }
}
