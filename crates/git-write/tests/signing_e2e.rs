//! 真实 git + 临时仓库：签名 argv、签名失败分类、单次覆盖与真实 SSH 签名端到端。

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::TestRepo;
use git_engine::{GitWriteEngine, WriteErrorKind, WriteOp};
use git_write::{CommitError, CommitRequest, CreateTagRequest, GitCliWriteEngine, TagError};
use signing::{
    SigningFailureKind, SigningStatus, detect_ssh_keygen_program, list_ssh_public_keys,
    upsert_allowed_signer, verify_commit, verify_tag,
};

fn engine_for(repo: &TestRepo) -> GitCliWriteEngine {
    GitCliWriteEngine::new(repo.path()).with_temp_dir(repo.tmp_dir())
}

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn has_head(repo: &TestRepo) -> bool {
    repo.git_output(&["rev-parse", "--verify", "HEAD"])
        .status
        .success()
}

fn assert_no_no_verify(argv: &[String]) {
    assert!(
        !argv
            .iter()
            .any(|arg| arg == "--no-verify" || arg.starts_with("--no-verify=")),
        "argv must never contain --no-verify: {argv:?}"
    );
}

fn assert_commit_argv_red_lines(argv: &[String]) {
    assert_no_no_verify(argv);
    assert!(
        !argv.iter().any(|arg| arg == "-m" || arg == "--message"),
        "argv must never use -m/--message: {argv:?}"
    );
}

fn generate_ssh_key(dir: &Path, name: &str) -> PathBuf {
    let Some(ssh_keygen) = detect_ssh_keygen_program() else {
        panic!("ssh-keygen detection vanished");
    };
    fs::create_dir_all(dir).expect("create ssh dir");
    let private = dir.join(name);
    let output = Command::new(ssh_keygen)
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "tester@example.com",
            "-f",
        ])
        .arg(&private)
        .output()
        .expect("spawn ssh-keygen");
    assert!(
        output.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    private
}

#[test]
fn commit_and_tag_sign_override_argv_are_exact() {
    let repo = TestRepo::new();
    let engine = engine_for(&repo);
    let repo_str = repo.path().to_string_lossy().into_owned();
    let message_file = Path::new("C:/tmp/commit message.txt");
    let message_file_str = message_file.to_string_lossy().into_owned();

    let none = engine.commit_argv_with_sign(message_file, false, false, None);
    assert_eq!(none, engine.commit_argv(message_file, false, false));
    assert_eq!(
        none,
        argv(&[
            "git",
            "-C",
            &repo_str,
            "-c",
            "core.editor=true",
            "commit",
            "-F",
            &message_file_str,
        ])
    );
    assert!(!none.iter().any(|arg| arg == "-S" || arg == "--no-gpg-sign"));
    assert_commit_argv_red_lines(&none);

    let force = engine.commit_argv_with_sign(message_file, false, false, Some(true));
    assert_eq!(
        force,
        argv(&[
            "git",
            "-C",
            &repo_str,
            "-c",
            "core.editor=true",
            "commit",
            "-S",
            "-F",
            &message_file_str,
        ])
    );
    assert!(!force.iter().any(|arg| arg == "--no-gpg-sign"));
    assert_commit_argv_red_lines(&force);

    let disable = engine.commit_argv_with_sign(message_file, false, false, Some(false));
    assert_eq!(
        disable,
        argv(&[
            "git",
            "-C",
            &repo_str,
            "-c",
            "core.editor=true",
            "commit",
            "--no-gpg-sign",
            "-F",
            &message_file_str,
        ])
    );
    assert!(!disable.iter().any(|arg| arg == "-S"));
    assert_commit_argv_red_lines(&disable);

    let amend_empty = engine.commit_argv_with_sign(message_file, true, true, Some(true));
    assert_eq!(
        amend_empty,
        argv(&[
            "git",
            "-C",
            &repo_str,
            "-c",
            "core.editor=true",
            "commit",
            "-S",
            "--amend",
            "--allow-empty",
            "-F",
            &message_file_str,
        ])
    );

    // WriteOp::Commit has no per-op sign override; plan stays unchanged.
    let op = WriteOp::Commit {
        message_file: message_file.to_path_buf(),
        allow_empty: false,
    };
    let plan = engine.plan(&op);
    assert_eq!(plan, vec![none]);
    assert!(
        plan[0]
            .iter()
            .all(|arg| arg != "-S" && arg != "--no-gpg-sign")
    );

    // Signing argv helpers.
    assert_eq!(signing::commit_sign_args(None), Vec::<String>::new());
    assert_eq!(signing::commit_sign_args(Some(true)), vec!["-S".to_owned()]);
    assert_eq!(
        signing::commit_sign_args(Some(false)),
        vec!["--no-gpg-sign".to_owned()]
    );
    assert_eq!(signing::tag_sign_args(true), vec!["-s".to_owned()]);
    assert!(signing::tag_sign_args(false).is_empty());

    // Signed tag argv replaces -a with -s.
    let signed_tag = engine
        .create_tag_argv(&CreateTagRequest::annotated("v1.0", "release\nnotes").with_sign(true));
    assert_eq!(
        signed_tag,
        argv(&[
            "git",
            "-C",
            &repo_str,
            "tag",
            "-s",
            "v1.0",
            "-m",
            "release\nnotes",
        ])
    );
    assert!(!signed_tag.iter().any(|arg| arg == "-a"));
    assert_no_no_verify(&signed_tag);

    let unsigned_tag = engine.create_tag_argv(&CreateTagRequest::annotated("v1.0", "msg"));
    assert_eq!(
        unsigned_tag,
        argv(&["git", "-C", &repo_str, "tag", "-a", "v1.0", "-m", "msg",])
    );
}

#[test]
fn missing_gpg_program_fails_clearly_and_never_creates_unsigned_commit() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "hello\n");
    let engine = engine_for(&repo);
    let missing_program = repo.root().join("no-such-gpg-program.exe");
    let missing_program_str = missing_program.to_string_lossy().into_owned();
    repo.git(&["config", "gpg.format", "openpgp"]);
    repo.git(&["config", "user.signingkey", "0123456789ABCDEF"]);
    repo.git(&["config", "gpg.program", &missing_program_str]);
    let draft = "feat: signed commit\n\nbody\n";

    let err = engine
        .commit(CommitRequest::new(draft).with_sign(Some(true)))
        .expect_err("missing gpg program must fail");
    assert!(matches!(err, CommitError::SigningFailed { .. }), "{err:?}");
    assert!(err.is_signing_failure());
    assert_eq!(
        err.signing_failure_kind(),
        Some(SigningFailureKind::ToolMissing)
    );
    assert_eq!(err.kind(), WriteErrorKind::Spawn);
    assert_eq!(err.draft(), draft);
    assert!(err.hook_output().is_none());
    let write_error = err.to_write_error();
    assert_eq!(write_error.context, "commit signing");
    assert!(write_error.kind == WriteErrorKind::Spawn);
    assert!(
        write_error.message.contains("no unsigned fallback"),
        "message: {}",
        write_error.message
    );
    assert!(
        write_error.message.contains("signing program not found"),
        "message: {}",
        write_error.message
    );
    assert!(err.to_string().contains("signing failed"), "display: {err}");
    assert!(!has_head(&repo), "no commit may be created");
    assert_eq!(repo.status_porcelain(), "A  a.txt\n");
    assert!(
        repo.tmp_is_empty(),
        "temp message/trace files must be cleaned"
    );

    // Same failure through WriteOp::Commit when commit.gpgsign=true.
    repo.git(&["config", "commit.gpgsign", "true"]);
    let message_file = repo.path().join(".git").join("signed-op-message.txt");
    fs::write(&message_file, "feat: via op\n").unwrap();
    let op = WriteOp::Commit {
        message_file,
        allow_empty: false,
    };
    let op_err = engine
        .run(op, &mut |_| {})
        .expect_err("signing failure via WriteOp must fail");
    assert_eq!(op_err.kind, WriteErrorKind::Spawn);
    assert_eq!(op_err.context, "commit signing");
    assert!(op_err.message.contains("no unsigned fallback"));
    assert!(!has_head(&repo), "no commit may be created via WriteOp");
    assert_eq!(repo.status_porcelain(), "A  a.txt\n");
    assert!(repo.tmp_is_empty());

    // Explicit --no-gpg-sign overrides commit.gpgsign=true and avoids signing.
    let outcome = engine
        .commit(CommitRequest::new("feat: unsigned override\n").with_sign(Some(false)))
        .expect("explicit --no-gpg-sign must succeed without gpg");
    assert!(has_head(&repo));
    assert_eq!(outcome.oid, repo.head());
    assert_eq!(
        repo.git(&["log", "-1", "--format=%G?"]).trim(),
        "N",
        "commit must be unsigned"
    );
    assert_eq!(repo.rev_count(), "1");
    assert!(repo.tmp_is_empty());
}

#[test]
fn missing_ssh_signing_key_fails_as_signing_error_without_unsigned_fallback() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "hello\n");
    let engine = engine_for(&repo);
    let missing_key = repo.root().join("missing-id_ed25519");
    repo.git(&["config", "gpg.format", "ssh"]);
    repo.git(&["config", "user.signingkey", &missing_key.to_string_lossy()]);
    let draft = "feat: ssh signed\n";

    let err = engine
        .commit(CommitRequest::new(draft).with_sign(Some(true)))
        .expect_err("missing ssh key file must fail");
    assert!(matches!(err, CommitError::SigningFailed { .. }), "{err:?}");
    assert_eq!(
        err.signing_failure_kind(),
        Some(SigningFailureKind::NoSigningKey)
    );
    assert_eq!(err.kind(), WriteErrorKind::Precondition);
    assert_eq!(err.draft(), draft);
    let write_error = err.to_write_error();
    assert_eq!(write_error.context, "commit signing");
    assert!(write_error.message.contains("no unsigned fallback"));
    assert!(write_error.message.contains("user.signingkey"));
    assert!(!has_head(&repo));
    assert_eq!(repo.status_porcelain(), "A  a.txt\n");
    assert!(repo.tmp_is_empty());
}

#[test]
fn signed_tags_fail_clearly_and_require_annotation() {
    let repo = TestRepo::new();
    repo.add_file("a.txt", "hello\n");
    let engine = engine_for(&repo);
    repo.git(&["commit", "-q", "-m", "base"]);
    let missing_program = repo.root().join("no-such-gpg-for-tag.exe");
    let missing_program_str = missing_program.to_string_lossy().into_owned();
    repo.git(&["config", "gpg.format", "openpgp"]);
    repo.git(&["config", "user.signingkey", "0123456789ABCDEF"]);
    repo.git(&["config", "gpg.program", &missing_program_str]);

    // Lightweight signed tag is rejected before spawning git.
    let light_err = engine
        .create_tag(CreateTagRequest::lightweight("v-light").with_sign(true))
        .expect_err("lightweight tag cannot be signed");
    assert!(
        matches!(light_err, TagError::SignedTagRequiresAnnotation { .. }),
        "{light_err:?}"
    );
    assert_eq!(light_err.kind(), WriteErrorKind::Precondition);
    assert!(
        !repo
            .git_output(&["rev-parse", "--verify", "refs/tags/v-light"])
            .status
            .success()
    );

    // Signed annotated tag failure is a classified signing error, no unsigned tag.
    let tag_err = engine
        .create_tag(CreateTagRequest::annotated("v1", "release").with_sign(true))
        .expect_err("missing gpg program must fail signed tag");
    assert!(
        matches!(tag_err, TagError::SigningFailed { .. }),
        "{tag_err:?}"
    );
    assert_eq!(tag_err.kind(), WriteErrorKind::Spawn);
    match &tag_err {
        TagError::SigningFailed { kind, name, error } => {
            assert_eq!(*kind, SigningFailureKind::ToolMissing);
            assert_eq!(name, "v1");
            assert_eq!(error.context, "tag signing");
            assert!(error.message.contains("no unsigned fallback"));
        }
        other => panic!("expected SigningFailed, got {other:?}"),
    }
    assert!(
        !repo
            .git_output(&["rev-parse", "--verify", "refs/tags/v1"])
            .status
            .success(),
        "failed signed tag must not create an unsigned tag"
    );
    assert_eq!(repo.git(&["tag", "--list"]), "");
    assert_eq!(repo.rev_count(), "1");
    assert!(repo.tmp_is_empty());
}

#[test]
fn real_ssh_commit_and_tag_signing_with_overrides() {
    let Some(_ssh_keygen) = detect_ssh_keygen_program() else {
        eprintln!("skip: ssh-keygen not found in PATH");
        return;
    };
    let repo = TestRepo::new();
    let engine = engine_for(&repo);
    let ssh_dir = repo.root().join("ssh");
    let private_key = generate_ssh_key(&ssh_dir, "id_ed25519");
    let keys = list_ssh_public_keys(&ssh_dir).expect("list ssh keys");
    assert_eq!(keys.len(), 1);
    let allowed = repo.root().join("allowed_signers");
    let update = upsert_allowed_signer(&allowed, "tester@example.com", &keys[0])
        .expect("upsert allowed signer");
    assert!(update.changed);

    repo.git(&["config", "gpg.format", "ssh"]);
    repo.git(&["config", "user.signingkey", &private_key.to_string_lossy()]);
    repo.git(&["config", "gpg.ssh.program", "ssh-keygen"]);
    repo.git(&[
        "config",
        "gpg.ssh.allowedSignersFile",
        &allowed.to_string_lossy(),
    ]);
    repo.git(&["config", "commit.gpgsign", "false"]);
    repo.git(&["config", "tag.gpgsign", "false"]);

    // Config says unsigned, Some(true) forces -S.
    repo.add_file("a.txt", "one\n");
    let signed = engine
        .commit(CommitRequest::new("feat: ssh signed\n").with_sign(Some(true)))
        .expect("ssh signed commit");
    assert_eq!(
        repo.git(&["log", "-1", "--format=%G?"]).trim(),
        "G",
        "commit must be signed"
    );
    let raw = repo.git(&["cat-file", "commit", "HEAD"]);
    assert!(raw.contains("-----BEGIN SSH SIGNATURE-----"), "raw: {raw}");
    let info = verify_commit(repo.path(), &signed.oid).expect("verify ssh commit");
    assert_eq!(info.status, SigningStatus::Good);
    assert_eq!(info.signer.as_deref(), Some("tester@example.com"));
    assert!(
        info.fingerprint
            .as_deref()
            .unwrap_or("")
            .starts_with("SHA256:")
    );
    let verify = repo.git_output(&["verify-commit", "HEAD"]);
    assert!(
        verify.status.success(),
        "git verify-commit failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    assert!(String::from_utf8_lossy(&verify.stderr).contains("Good \"git\" signature"));

    // Config says signed, None follows config, Some(false) overrides to --no-gpg-sign.
    repo.git(&["config", "commit.gpgsign", "true"]);
    repo.add_file("b.txt", "two\n");
    let followed = engine
        .commit(CommitRequest::new("feat: follows config\n"))
        .expect("follows commit.gpgsign");
    assert_eq!(
        repo.git(&["log", "-1", "--format=%G?"]).trim(),
        "G",
        "None must follow commit.gpgsign=true"
    );
    assert_eq!(
        verify_commit(repo.path(), &followed.oid)
            .expect("verify")
            .status,
        SigningStatus::Good
    );

    repo.add_file("c.txt", "three\n");
    let unsigned = engine
        .commit(CommitRequest::new("feat: unsigned override\n").with_sign(Some(false)))
        .expect("explicit no-gpg-sign override");
    assert_eq!(
        repo.git(&["log", "-1", "--format=%G?"]).trim(),
        "N",
        "Some(false) must override commit.gpgsign=true"
    );
    assert_eq!(
        verify_commit(repo.path(), &unsigned.oid)
            .expect("verify unsigned")
            .status,
        SigningStatus::Unsigned
    );

    // Signed annotated tag via CreateTagRequest::with_sign(true) -> `-s`.
    let tag = engine
        .create_tag(CreateTagRequest::annotated("v1.0", "signed release").with_sign(true))
        .expect("signed ssh tag");
    assert_eq!(tag.name, "v1.0");
    assert!(tag.annotated);
    let verify_tag_output = repo.git_output(&["verify-tag", "v1.0"]);
    assert!(
        verify_tag_output.status.success(),
        "git verify-tag failed: {}",
        String::from_utf8_lossy(&verify_tag_output.stderr)
    );
    let raw_tag = repo.git(&["cat-file", "tag", "v1.0"]);
    assert!(
        raw_tag.contains("-----BEGIN SSH SIGNATURE-----"),
        "tag raw: {raw_tag}"
    );
    let tag_info = verify_tag(repo.path(), "v1.0").expect("verify signed tag");
    assert_eq!(tag_info.status, SigningStatus::Good);
    assert_eq!(tag_info.signer.as_deref(), Some("tester@example.com"));
    assert_eq!(
        repo.git(&["log", "-1", "--format=%s"]).trim(),
        "feat: unsigned override"
    );
    assert_eq!(repo.rev_count(), "3");
    assert!(repo.tmp_is_empty());
}
