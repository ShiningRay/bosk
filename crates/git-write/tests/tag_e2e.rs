//! 真实临时 git 仓库端到端测试：tag 轻量/附注创建、指定 target、消息、
//! 删除、推送 bare 远端、list_tags、错误映射与 argv 精确断言。

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::TestRepo;
use git_engine::{GitWriteEngine, Oid, WriteErrorKind, WriteEvent, WriteOp};
use git_write::{CreateTagRequest, GitCliWriteEngine, TagDeleteOutcome, TagError, TagOutcome};

fn engine_for(repo: &TestRepo) -> GitCliWriteEngine {
    GitCliWriteEngine::new(repo.path()).with_temp_dir(repo.tmp_dir())
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn init_repo_two_commits() -> (TestRepo, Oid, Oid) {
    let repo = TestRepo::new_on_main();
    let first = repo.commit_file("a.txt", "one\n", "first");
    repo.write_file("a.txt", "two\n");
    repo.git(&["commit", "-q", "-am", "second"]);
    let second = repo.head_oid();
    (repo, first, second)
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

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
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

fn git_fails(dir: &Path, args: &[&str]) -> bool {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    !output.status.success()
}

fn tag_object_body(repo: &TestRepo, tag: &str) -> String {
    let raw = repo.git(&["cat-file", "tag", tag]);
    raw.find("\n\n")
        .map(|index| raw[index + 2..].to_owned())
        .unwrap_or(raw)
}

#[test]
fn create_lightweight_and_annotated_tags_with_target_and_messages() {
    let (repo, first, second) = init_repo_two_commits();
    let engine = engine_for(&repo);
    let first_hex = first.to_string();
    let second_hex = second.to_string();

    // 轻量 tag：默认指向 HEAD（second）。
    let light_head: TagOutcome = engine
        .create_tag(CreateTagRequest::lightweight("v0.1"))
        .expect("lightweight tag on HEAD");
    assert_eq!(light_head.name, "v0.1");
    assert_eq!(light_head.refname, "refs/tags/v0.1");
    assert!(!light_head.annotated);
    assert_eq!(light_head.oid, second_hex);
    assert_eq!(light_head.peeled_oid, None);
    assert_eq!(light_head.stdout, "");
    assert_eq!(
        repo.git(&["rev-parse", "refs/tags/v0.1"]).trim(),
        second_hex
    );
    assert_eq!(repo.git(&["cat-file", "-t", "v0.1"]).trim(), "commit");

    // 轻量 tag 指定较早的 target commit。
    let light_target = engine
        .create_tag(CreateTagRequest::lightweight("v0.1.0").with_target(first))
        .expect("lightweight tag with target");
    assert_eq!(light_target.oid, first_hex);
    assert_eq!(light_target.peeled_oid, None);
    assert_eq!(
        repo.git(&["rev-parse", "v0.1.0^{commit}"]).trim(),
        first_hex
    );
    assert_eq!(repo.git(&["cat-file", "-t", "v0.1.0"]).trim(), "commit");

    // 附注 tag：指定 target、单行消息。
    let ann = engine
        .create_tag(CreateTagRequest::annotated("v1.0.0", "release note").with_target(first))
        .expect("annotated tag with target");
    assert_eq!(ann.name, "v1.0.0");
    assert_eq!(ann.refname, "refs/tags/v1.0.0");
    assert!(ann.annotated);
    assert_ne!(ann.oid, first_hex, "annotated tag oid is the tag object");
    assert_eq!(ann.oid, repo.git(&["rev-parse", "refs/tags/v1.0.0"]).trim());
    assert_eq!(ann.peeled_oid.as_deref(), Some(first_hex.as_str()));
    assert_eq!(
        repo.git(&["rev-parse", "v1.0.0^{commit}"]).trim(),
        first_hex
    );
    assert_eq!(repo.git(&["cat-file", "-t", "v1.0.0"]).trim(), "tag");
    let raw = repo.git(&["cat-file", "tag", "v1.0.0"]);
    assert!(raw.contains("tagger Bosk Tester <tester@example.com>"));
    assert_eq!(tag_object_body(&repo, "v1.0.0"), "release note\n");

    // 附注 tag：多行 + shell 元字符保持字面量，不产生任何 shell 文件。
    let message = "line1\nline2\n$(touch pwned) and `id`";
    let multiline = engine
        .create_tag(CreateTagRequest::annotated("v2.0.0", message))
        .expect("annotated multiline message");
    assert_eq!(multiline.peeled_oid.as_deref(), Some(second_hex.as_str()));
    assert_eq!(tag_object_body(&repo, "v2.0.0"), format!("{message}\n"));
    assert!(!repo.path().join("pwned").exists());
    assert!(!repo.root().join("pwned").exists());
}

#[test]
fn tag_names_messages_duplicates_and_missing_deletes_map_errors() {
    let (repo, first, _second) = init_repo_two_commits();
    let engine = engine_for(&repo);
    let first_hex = first.to_string();
    engine
        .create_tag(CreateTagRequest::lightweight("v1").with_target(first))
        .expect("baseline tag");

    // 已存在 tag：AlreadyExists，不覆盖。
    let duplicate = engine
        .create_tag(CreateTagRequest::lightweight("v1"))
        .expect_err("duplicate tag must fail");
    assert!(matches!(duplicate, TagError::AlreadyExists { .. }));
    assert_eq!(duplicate.kind(), WriteErrorKind::Precondition);
    assert!(duplicate.to_string().contains("already exists"));
    assert_eq!(repo.git(&["rev-parse", "refs/tags/v1"]).trim(), first_hex);
    assert!(repo.git(&["cat-file", "-t", "v1"]).trim() == "commit");

    // 非法 tag 名（空 / 前导 - / 空格 / .. / .lock / @{} / shell 分号）。
    let invalid_names = [
        "",
        "-bad",
        "bad name",
        "bad..name",
        "foo.lock",
        "foo@{1}",
        "v1; touch pwned",
    ];
    for name in invalid_names {
        let err = engine
            .create_tag(CreateTagRequest::lightweight(name))
            .expect_err("invalid tag name must fail pre-spawn");
        assert!(
            matches!(err, TagError::InvalidName { .. }),
            "name {name:?} gave {err:?}"
        );
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
    }
    assert_eq!(repo.git(&["tag", "--list"]), "v1\n");
    assert!(!repo.path().join("pwned").exists());
    assert!(!repo.root().join("pwned").exists());

    // 删除也做名称预检。
    for name in ["", "-bad", "bad name", "bad..name"] {
        let err = engine
            .delete_tag(name)
            .expect_err("invalid delete name must fail pre-spawn");
        assert!(matches!(err, TagError::InvalidName { .. }), "{err:?}");
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
    }

    // 附注 tag 空消息（空串 / 全空白 / 换行 / None）与轻量带消息 / NUL。
    for message in ["", "   ", "\n\t"] {
        let err = engine
            .create_tag(CreateTagRequest::annotated("empty", message))
            .expect_err("empty annotated message must fail");
        assert!(matches!(err, TagError::EmptyMessage { .. }), "{err:?}");
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
        assert!(
            !repo
                .git_output(&["rev-parse", "--verify", "refs/tags/empty"])
                .status
                .success()
        );
    }
    let missing_message = engine
        .create_tag(CreateTagRequest {
            name: "empty-none".into(),
            target: None,
            annotate: true,
            message: None,
            sign: false,
        })
        .expect_err("annotated tag requires message");
    assert!(matches!(missing_message, TagError::EmptyMessage { .. }));
    let nul_message = engine
        .create_tag(CreateTagRequest::annotated("nul-msg", "bad\0msg"))
        .expect_err("NUL message rejected");
    assert_eq!(nul_message.kind(), WriteErrorKind::Precondition);
    let light_message = engine
        .create_tag(CreateTagRequest::lightweight("light-msg").with_message("nope"))
        .expect_err("lightweight tag with message rejected");
    assert_eq!(light_message.kind(), WriteErrorKind::Precondition);
    assert_eq!(repo.git(&["tag", "--list"]), "v1\n");

    // 不存在的 target 对象（轻量与附注）→ Failed + Precondition，不建 tag。
    let missing_target =
        Oid::from_hex("dddddddddddddddddddddddddddddddddddddddd").expect("valid oid shape");
    for request in [
        CreateTagRequest::lightweight("bad-target-light").with_target(missing_target),
        CreateTagRequest::annotated("bad-target-ann", "msg").with_target(missing_target),
    ] {
        let name = request.name.clone();
        let err = engine
            .create_tag(request)
            .expect_err("missing target object must fail");
        assert!(matches!(err, TagError::Failed { .. }), "{err:?}");
        assert_eq!(err.kind(), WriteErrorKind::Precondition, "{err:?}");
        assert!(git_fails(
            repo.path(),
            &["rev-parse", "--verify", &format!("refs/tags/{name}")]
        ));
    }
    assert_eq!(repo.git(&["tag", "--list"]), "v1\n");

    // 删除不存在的 tag：NotFound → Precondition。
    let missing = engine.delete_tag("nope").expect_err("delete missing tag");
    assert!(matches!(missing, TagError::NotFound { .. }), "{missing:?}");
    assert_eq!(missing.kind(), WriteErrorKind::Precondition);
    assert!(missing.to_string().contains("nope"));
    match &missing {
        TagError::NotFound { stderr, .. } => {
            assert!(stderr.contains("not found"), "stderr: {stderr:?}");
        }
        other => panic!("expected NotFound, got {other:?}"),
    }

    // 删除存在的 tag。
    let deleted: TagDeleteOutcome = engine.delete_tag("v1").expect("delete existing tag");
    assert_eq!(deleted.name, "v1");
    assert!(
        deleted.stdout.contains("Deleted tag 'v1'"),
        "stdout: {:?}",
        deleted.stdout
    );
    assert!(git_fails(
        repo.path(),
        &["rev-parse", "--verify", "refs/tags/v1"]
    ));
    assert_eq!(repo.git(&["tag", "--list"]), "");
}

#[test]
fn list_tags_parses_lightweight_and_annotated_with_tagger_time_and_peeled() {
    let (repo, first, second) = init_repo_two_commits();
    let engine = engine_for(&repo);
    let first_hex = first.to_string();
    let second_hex = second.to_string();
    assert!(engine.list_tags().expect("empty list").is_empty());

    let light = engine
        .create_tag(CreateTagRequest::lightweight("v0.1").with_target(first))
        .expect("lightweight tag");
    let ann = engine
        .create_tag(CreateTagRequest::annotated("v1.0", "annotated release").with_target(second))
        .expect("annotated tag");

    let tags = engine.list_tags().expect("list tags");
    assert_eq!(tags.len(), 2);

    let lw = &tags[0];
    assert_eq!(lw.name, "v0.1");
    assert_eq!(lw.refname, "refs/tags/v0.1");
    assert_eq!(lw.oid, light.oid);
    assert_eq!(lw.oid, first_hex);
    assert_eq!(lw.object_type, "commit");
    assert!(!lw.annotated);
    assert_eq!(lw.peeled_oid, None);
    assert_eq!(lw.tagger_name, None);
    assert_eq!(lw.tagger_email, None);
    assert_eq!(lw.tagger_time, None);
    assert_eq!(lw.target_oid(), Some(first_hex.as_str()));

    let at = &tags[1];
    assert_eq!(at.name, "v1.0");
    assert_eq!(at.refname, "refs/tags/v1.0");
    assert_eq!(at.oid, ann.oid);
    assert_ne!(at.oid, second_hex);
    assert_eq!(at.object_type, "tag");
    assert!(at.annotated);
    assert_eq!(at.peeled_oid.as_deref(), Some(second_hex.as_str()));
    assert_eq!(
        repo.git(&["rev-parse", "refs/tags/v1.0^{}"]).trim(),
        second_hex
    );
    assert_eq!(at.tagger_name.as_deref(), Some("Bosk Tester"));
    assert_eq!(at.tagger_email.as_deref(), Some("tester@example.com"));
    let tagger_time = at.tagger_time.expect("annotated tagger time");
    assert!(tagger_time > 0);
    let expected_time: i64 = repo
        .git(&[
            "for-each-ref",
            "--format=%(taggerdate:unix)",
            "refs/tags/v1.0",
        ])
        .trim()
        .parse()
        .expect("parse tagger unix time");
    assert_eq!(tagger_time, expected_time);
    assert_eq!(at.target_oid(), Some(second_hex.as_str()));
}

#[test]
fn push_tag_to_bare_remote_never_forces_and_delete_remote_tag_is_explicit() {
    let (repo, first, second) = init_repo_two_commits();
    let engine = engine_for(&repo);
    let first_hex = first.to_string();
    let second_hex = second.to_string();
    let bare = init_bare_remote(&repo, "remote.git");
    repo.git(&["remote", "add", "origin", &slash_path(&bare)]);

    let ann = engine
        .create_tag(CreateTagRequest::annotated("v1.0", "push me").with_target(first))
        .expect("annotated tag");
    let light = engine
        .create_tag(CreateTagRequest::lightweight("v0.1").with_target(second))
        .expect("lightweight tag");

    // push 附注 tag 到 bare 远端。
    let pushed = engine.push_tag("origin", "v1.0").expect("push v1.0");
    assert_eq!(pushed.new_head, None);
    assert_eq!(
        git_ok(&bare, &["rev-parse", "refs/tags/v1.0"]).trim(),
        ann.oid
    );
    assert_eq!(
        git_ok(&bare, &["rev-parse", "refs/tags/v1.0^{}"]).trim(),
        first_hex
    );
    assert_eq!(
        git_ok(&bare, &["cat-file", "-t", "refs/tags/v1.0"]).trim(),
        "tag"
    );

    // push 轻量 tag。
    engine.push_tag("origin", "v0.1").expect("push v0.1");
    assert_eq!(
        git_ok(&bare, &["rev-parse", "refs/tags/v0.1"]).trim(),
        light.oid
    );
    assert_eq!(light.oid, second_hex);
    let remote_tags = git_ok(&bare, &["show-ref", "--tags"]);
    assert!(remote_tags.contains("refs/tags/v0.1"));
    assert!(remote_tags.contains("refs/tags/v1.0"));

    // push 不存在的本地 tag → NotFound（Precondition）。
    let missing = engine
        .push_tag("origin", "missing-tag")
        .expect_err("push missing tag");
    assert!(matches!(missing, TagError::NotFound { .. }), "{missing:?}");
    assert_eq!(missing.kind(), WriteErrorKind::Precondition);
    assert_eq!(
        git_ok(&bare, &["show-ref", "--tags"]).lines().count(),
        2,
        "failed push must not create remote tags"
    );

    // 未知 remote → Remote（非 Precondition / Other）。
    let unknown = engine
        .push_tag("no-such-remote", "v1.0")
        .expect_err("unknown remote");
    assert_eq!(unknown.kind(), WriteErrorKind::Remote, "{unknown:?}");

    // 远端已有同名 tag 指向不同对象：绝不 force，push 被拒绝且远端原值不变。
    let old_remote_v1 = ann.oid.clone();
    engine.delete_tag("v1.0").expect("delete local v1.0");
    let replaced_local = engine
        .create_tag(CreateTagRequest::lightweight("v1.0").with_target(second))
        .expect("recreate local v1.0 at second");
    assert_eq!(replaced_local.oid, second_hex);
    let rejected = engine
        .push_tag("origin", "v1.0")
        .expect_err("non-fast-forward tag push must be rejected without force");
    assert_eq!(rejected.kind(), WriteErrorKind::Remote, "{rejected:?}");
    assert_eq!(
        git_ok(&bare, &["rev-parse", "refs/tags/v1.0"]).trim(),
        old_remote_v1,
        "remote tag must stay at old annotated tag object (no force)"
    );
    assert_eq!(
        git_ok(&bare, &["rev-parse", "refs/tags/v1.0^{}"]).trim(),
        first_hex
    );

    // 显式 delete_remote_tag。
    let deleted = engine
        .delete_remote_tag("origin", "v1.0")
        .expect("delete remote tag v1.0");
    assert_eq!(deleted.new_head, None);
    assert!(git_fails(
        &bare,
        &["rev-parse", "--verify", "refs/tags/v1.0"]
    ));
    let remote_tags = git_ok(&bare, &["show-ref", "--tags"]);
    assert!(remote_tags.contains("refs/tags/v0.1"));
    assert!(!remote_tags.contains("refs/tags/v1.0"));
    // 远端删除不影响本地 tag。
    assert_eq!(
        repo.git(&["rev-parse", "refs/tags/v1.0"]).trim(),
        second_hex
    );

    // 远端已无该 tag 时按幂等成功（git 退出 0 仅 warning）。
    engine
        .delete_remote_tag("origin", "v1.0")
        .expect("delete already absent remote tag is idempotent");
    assert!(git_fails(
        &bare,
        &["rev-parse", "--verify", "refs/tags/v1.0"]
    ));
}

#[test]
fn write_op_tag_plan_run_events_and_message_file() {
    let (repo, first, second) = init_repo_two_commits();
    let engine = engine_for(&repo);
    let repo_str = repo.path().to_string_lossy().into_owned();
    let first_hex = first.to_string();
    let second_hex = second.to_string();

    // 轻量 tag + target：plan 精确 argv、run 事件与结果。
    let light_op = WriteOp::Tag {
        name: "v0.2".into(),
        annotate: false,
        target: Some(first),
        message_file: None,
    };
    let light_expected = argv(&["git", "-C", &repo_str, "tag", "v0.2", &first_hex]);
    assert_eq!(engine.plan(&light_op), vec![light_expected.clone()]);
    let mut events: Vec<WriteEvent> = Vec::new();
    let outcome = engine
        .run(light_op, &mut |event| events.push(event))
        .expect("run WriteOp::Tag lightweight");
    assert_eq!(outcome.new_head, None);
    assert_eq!(events.len(), 2);
    match &events[0] {
        WriteEvent::Command { argv } => assert_eq!(argv, &light_expected),
        other => panic!("expected Command first, got {other:?}"),
    }
    match &events[1] {
        WriteEvent::CommandDone { argv, .. } => assert_eq!(argv, &light_expected),
        other => panic!("expected CommandDone second, got {other:?}"),
    }
    assert_eq!(repo.git(&["rev-parse", "refs/tags/v0.2"]).trim(), first_hex);
    assert_eq!(repo.git(&["cat-file", "-t", "v0.2"]).trim(), "commit");

    // 附注 tag + message_file + target。
    let message_file = repo.tmp_dir().join("tag-message.txt");
    fs::write(&message_file, "file line1\nfile line2\n").unwrap();
    let message_path = message_file.to_string_lossy().into_owned();
    let ann_op = WriteOp::Tag {
        name: "v2.0".into(),
        annotate: true,
        target: Some(second),
        message_file: Some(message_file.clone()),
    };
    let ann_expected = argv(&[
        "git",
        "-C",
        &repo_str,
        "tag",
        "-a",
        "v2.0",
        "-F",
        &message_path,
        &second_hex,
    ]);
    assert_eq!(engine.plan(&ann_op), vec![ann_expected.clone()]);
    let mut events: Vec<WriteEvent> = Vec::new();
    let outcome = engine
        .run(ann_op, &mut |event| events.push(event))
        .expect("run WriteOp::Tag annotated with message file");
    assert_eq!(outcome.new_head, None);
    assert_eq!(events.len(), 2);
    match &events[0] {
        WriteEvent::Command { argv } => assert_eq!(argv, &ann_expected),
        other => panic!("expected Command first, got {other:?}"),
    }
    match &events[1] {
        WriteEvent::CommandDone { argv, .. } => assert_eq!(argv, &ann_expected),
        other => panic!("expected CommandDone second, got {other:?}"),
    }
    assert_eq!(tag_object_body(&repo, "v2.0"), "file line1\nfile line2\n");
    assert_eq!(repo.git(&["cat-file", "-t", "v2.0"]).trim(), "tag");
    assert_eq!(repo.git(&["rev-parse", "v2.0^{commit}"]).trim(), second_hex);
    assert!(
        message_file.exists(),
        "caller message file must not be deleted"
    );

    // 轻量 tag 带 message_file → Precondition，无事件、不建 tag。
    let mut events: Vec<WriteEvent> = Vec::new();
    let err = engine
        .run(
            WriteOp::Tag {
                name: "bad-light".into(),
                annotate: false,
                target: None,
                message_file: Some(message_file.clone()),
            },
            &mut |event| events.push(event),
        )
        .expect_err("lightweight tag with message_file must fail");
    assert_eq!(err.kind, WriteErrorKind::Precondition);
    assert!(events.is_empty());
    assert!(git_fails(
        repo.path(),
        &["rev-parse", "--verify", "refs/tags/bad-light"]
    ));

    // 附注 tag 缺 message_file → Precondition（绝不打开编辑器），无事件、不建 tag。
    let mut events: Vec<WriteEvent> = Vec::new();
    let err = engine
        .run(
            WriteOp::Tag {
                name: "bad-ann".into(),
                annotate: true,
                target: None,
                message_file: None,
            },
            &mut |event| events.push(event),
        )
        .expect_err("annotated tag without message_file must fail");
    assert_eq!(err.kind, WriteErrorKind::Precondition);
    assert!(err.message.contains("non-empty message"));
    assert!(events.is_empty());
    assert!(git_fails(
        repo.path(),
        &["rev-parse", "--verify", "refs/tags/bad-ann"]
    ));

    // 附注 tag 空白消息文件 / 不存在的消息文件 → Precondition。
    let blank_file = repo.tmp_dir().join("blank-tag-message.txt");
    fs::write(&blank_file, " \n\t\n").unwrap();
    let mut events: Vec<WriteEvent> = Vec::new();
    let err = engine
        .run(
            WriteOp::Tag {
                name: "bad-blank".into(),
                annotate: true,
                target: None,
                message_file: Some(blank_file),
            },
            &mut |event| events.push(event),
        )
        .expect_err("blank message file must fail");
    assert_eq!(err.kind, WriteErrorKind::Precondition);
    assert!(events.is_empty());
    let missing_file = repo.tmp_dir().join("does-not-exist-tag-message.txt");
    let mut events: Vec<WriteEvent> = Vec::new();
    let err = engine
        .run(
            WriteOp::Tag {
                name: "bad-missing-file".into(),
                annotate: true,
                target: None,
                message_file: Some(missing_file),
            },
            &mut |event| events.push(event),
        )
        .expect_err("missing message file must fail");
    assert_eq!(err.kind, WriteErrorKind::Precondition);
    assert!(events.is_empty());

    // 重复 tag 经 trait 映射为 Precondition（Command 事件已发，无 CommandDone）。
    let mut events: Vec<WriteEvent> = Vec::new();
    let err = engine
        .run(
            WriteOp::Tag {
                name: "v0.2".into(),
                annotate: false,
                target: None,
                message_file: None,
            },
            &mut |event| events.push(event),
        )
        .expect_err("duplicate tag via trait");
    assert_eq!(err.kind, WriteErrorKind::Precondition);
    assert!(
        err.message.contains("already exists"),
        "message: {:?}",
        err.message
    );
    assert_eq!(events.len(), 1, "Command emitted then git rejected");
    assert!(matches!(&events[0], WriteEvent::Command { .. }));
    assert_eq!(repo.git(&["rev-parse", "refs/tags/v0.2"]).trim(), first_hex);

    // 非法名经 trait 在 spawn 前拒绝，无事件。
    let mut events: Vec<WriteEvent> = Vec::new();
    let err = engine
        .run(
            WriteOp::Tag {
                name: "bad name".into(),
                annotate: false,
                target: None,
                message_file: None,
            },
            &mut |event| events.push(event),
        )
        .expect_err("invalid name via trait");
    assert_eq!(err.kind, WriteErrorKind::Precondition);
    assert!(err.message.contains("invalid tag name"));
    assert!(events.is_empty());
}

#[test]
fn tag_argv_exact_assertions_never_force_or_shell() {
    let (repo, first, _second) = init_repo_two_commits();
    let engine = engine_for(&repo);
    let repo_str = repo.path().to_string_lossy().into_owned();
    let first_hex = first.to_string();
    let message = "line1\nline2";

    let light = engine.create_tag_argv(&CreateTagRequest::lightweight("v1"));
    assert_eq!(light, argv(&["git", "-C", &repo_str, "tag", "v1"]));

    let light_target =
        engine.create_tag_argv(&CreateTagRequest::lightweight("v1").with_target(first));
    assert_eq!(
        light_target,
        argv(&["git", "-C", &repo_str, "tag", "v1", &first_hex])
    );

    let ann = engine.create_tag_argv(&CreateTagRequest::annotated("v1.0", message));
    assert_eq!(
        ann,
        argv(&["git", "-C", &repo_str, "tag", "-a", "v1.0", "-m", message])
    );
    assert_eq!(ann.len(), 8);
    assert_eq!(
        ann[7], message,
        "multiline message stays a single argv element"
    );
    assert_eq!(
        ann.iter().filter(|arg| *arg == "-m").count(),
        1,
        "message with - like prefix must not inject extra options"
    );

    let message_file = Path::new("C:/tmp/tag message.txt");
    let file_argv = engine.create_tag_file_argv("v2.0", Some(&first), true, Some(message_file));
    let message_file_str = message_file.to_string_lossy().into_owned();
    assert_eq!(
        file_argv,
        argv(&[
            "git",
            "-C",
            &repo_str,
            "tag",
            "-a",
            "v2.0",
            "-F",
            &message_file_str,
            &first_hex,
        ])
    );

    let delete = engine.delete_tag_argv("v1");
    assert_eq!(delete, argv(&["git", "-C", &repo_str, "tag", "-d", "v1"]));

    let push = engine.push_tag_argv("origin", "v1");
    assert_eq!(
        push,
        argv(&["git", "-C", &repo_str, "push", "origin", "v1"])
    );

    let delete_remote = engine.delete_remote_tag_argv("origin", "release/v1");
    assert_eq!(
        delete_remote,
        argv(&[
            "git",
            "-C",
            &repo_str,
            "push",
            "origin",
            "--delete",
            "refs/tags/release/v1",
        ])
    );
    assert_eq!(delete_remote[6], "refs/tags/release/v1");

    for command in [
        &light,
        &light_target,
        &ann,
        &file_argv,
        &delete,
        &push,
        &delete_remote,
    ] {
        assert_eq!(command.first().map(String::as_str), Some("git"));
        assert_eq!(command.get(1).map(String::as_str), Some("-C"));
        assert_eq!(command.get(2).map(String::as_str), Some(&*repo_str));
        assert!(
            !command.iter().any(|arg| matches!(
                arg.as_str(),
                "--force" | "-f" | "--force-with-lease" | "--no-verify" | "--skip" | "+"
            )),
            "forbidden flag in {command:?}"
        );
        assert!(
            !command
                .iter()
                .any(|arg| matches!(arg.as_str(), "sh" | "cmd" | "-c" | "/C")),
            "shell invocation in {command:?}"
        );
    }

    // 含分号/空格的 tag 名保持为单个 argv 元素，不拆词、不执行 shell。
    let weird = "v1; touch pwned";
    let weird_plan = engine.plan(&WriteOp::Tag {
        name: weird.into(),
        annotate: false,
        target: None,
        message_file: None,
    });
    assert_eq!(weird_plan[0].len(), 5);
    assert_eq!(weird_plan[0][4], weird);
    assert!(
        !weird_plan[0]
            .iter()
            .any(|arg| arg == "touch" || arg == "pwned" || arg == ";")
    );
    assert_eq!(
        engine.push_tag_argv("origin", weird),
        argv(&["git", "-C", &repo_str, "push", "origin", weird])
    );
    assert_eq!(
        engine.delete_tag_argv(weird),
        argv(&["git", "-C", &repo_str, "tag", "-d", weird])
    );

    let err = engine
        .create_tag(CreateTagRequest::lightweight(weird))
        .expect_err("invalid name with space must fail pre-spawn, not shell");
    assert!(matches!(err, TagError::InvalidName { .. }));
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    let err = engine
        .push_tag("origin", weird)
        .expect_err("invalid tag name for push must fail");
    assert!(matches!(err, TagError::InvalidName { .. }));
    let err = engine
        .delete_tag(weird)
        .expect_err("invalid tag name for delete must fail");
    assert!(matches!(err, TagError::InvalidName { .. }));
    assert!(!repo.path().join("pwned").exists());
    assert!(!repo.root().join("pwned").exists());

    // remote 前导 '-' 预检拒绝（防选项注入），不尝试网络。
    for err in [
        engine
            .push_tag("--force", "v1")
            .expect_err("leading dash remote"),
        engine
            .delete_remote_tag("-f", "v1")
            .expect_err("leading dash remote delete"),
    ] {
        assert_eq!(err.kind(), WriteErrorKind::Precondition);
        assert!(err.to_string().contains("remote"));
    }
}
