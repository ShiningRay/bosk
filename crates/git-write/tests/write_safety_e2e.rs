//! 写操作安全故障注入测试（真实 git 临时仓库，不 mock）：
//! - index.lock 存在（commit / branch / checkout / stash / merge / rebase / tag）
//! - linked worktree 的 gitdir index.lock 解析
//! - retry_on_lock（锁定后解除 / 始终锁定 / 非锁错误不重试）
//! - 显式 remove_stale_index_lock（默认绝不自动删除）
//! - 权限拒绝（Windows icacls ACL / Unix chmod；失败不损坏，恢复后可写）
//! - 钩子拒绝 / 签名失败 / 进程中途 kill 后仓库与 index 保持可用
//!
//! 磁盘满：未做真磁盘满注入（避免填满本机磁盘）；替代方案见 README「写操作安全」
//! 一节（小容量挂载/配额/只读文件系统或 ENOSPC wrapper，需要管理员权限，未在
//! 本机执行；本文件不以 mock 冒充磁盘满测试）。

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::TestRepo;
use git_engine::{GitWriteEngine, WriteError, WriteErrorKind, WriteEvent, WriteOp};
use git_write::{
    BranchOpOptions, CommitError, CommitRequest, CreateTagRequest, GitCliWriteEngine, MergeOptions,
    RebaseOptions, RetryPolicy, StashPushOptions, TodoItem, detect_index_lock, index_lock_path,
    remove_stale_index_lock, retry_on_lock,
};

fn engine_for(repo: &TestRepo) -> GitCliWriteEngine {
    GitCliWriteEngine::new(repo.path()).with_temp_dir(repo.tmp_dir())
}

fn branch_oid(repo: &TestRepo, name: &str) -> Option<String> {
    let output = repo.git_output(&["rev-parse", "--verify", &format!("refs/heads/{name}")]);
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn stage_change(repo: &TestRepo, rel: &str, contents: &str) {
    repo.write_file(rel, contents);
    repo.git(&["add", "--", rel]);
}

fn git_read(repo: &TestRepo, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .expect("spawn read-only git")
}

fn git_read_ok(repo: &TestRepo, args: &[&str]) -> String {
    let output = git_read(repo, args);
    assert!(
        output.status.success(),
        "git {args:?} failed (exit {:?}): stdout={} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RepoSnapshot {
    head: Option<String>,
    index_bytes: Option<Vec<u8>>,
    ls_files: String,
    status: String,
    a_contents: Option<Vec<u8>>,
    b_contents: Option<Vec<u8>>,
}

impl RepoSnapshot {
    fn capture(repo: &TestRepo) -> Self {
        let status = git_read_ok(repo, &["status", "--porcelain"]);
        let head_output = git_read(repo, &["rev-parse", "--verify", "HEAD"]);
        let head = head_output.status.success().then(|| {
            String::from_utf8_lossy(&head_output.stdout)
                .trim()
                .to_owned()
        });
        let index_bytes = fs::read(repo.path().join(".git").join("index")).ok();
        let ls_files = git_read_ok(repo, &["ls-files", "-s"]);
        let a_contents = fs::read(repo.path().join("a.txt")).ok();
        let b_contents = fs::read(repo.path().join("b.txt")).ok();
        Self {
            head,
            index_bytes,
            ls_files,
            status,
            a_contents,
            b_contents,
        }
    }

    fn assert_unchanged(&self, repo: &TestRepo, label: &str) {
        let actual_index = fs::read(repo.path().join(".git").join("index")).ok();
        assert_eq!(
            actual_index, self.index_bytes,
            "{label}: .git/index bytes must be unchanged"
        );
        self.assert_semantics_unchanged(repo, label);
    }

    /// 失败路径（钩子拒绝 / 签名失败 / 中途 kill）下 git 可能更新 index 的
    /// cache-tree（TREE）等内部扩展字节，但条目与工作区必须完全一致；这里按
    /// `git ls-files -s`（issue 验收允许的语义完整性断言）核对。
    fn assert_semantics_unchanged(&self, repo: &TestRepo, label: &str) {
        let actual_index = fs::read(repo.path().join(".git").join("index")).ok();
        assert!(
            actual_index.is_some() == self.index_bytes.is_some(),
            "{label}: .git/index presence changed"
        );
        let actual_ls_files = git_read_ok(repo, &["ls-files", "-s"]);
        assert_eq!(actual_ls_files, self.ls_files, "{label}: git ls-files -s");
        let actual_head = git_read(repo, &["rev-parse", "--verify", "HEAD"]);
        let actual_head = actual_head.status.success().then(|| {
            String::from_utf8_lossy(&actual_head.stdout)
                .trim()
                .to_owned()
        });
        assert_eq!(actual_head, self.head, "{label}: HEAD");
        assert_eq!(
            fs::read(repo.path().join("a.txt")).ok(),
            self.a_contents,
            "{label}: worktree a.txt"
        );
        assert_eq!(
            fs::read(repo.path().join("b.txt")).ok(),
            self.b_contents,
            "{label}: worktree b.txt"
        );
        let actual_status = git_read_ok(repo, &["status", "--porcelain"]);
        assert_eq!(
            actual_status, self.status,
            "{label}: git status --porcelain"
        );
    }
}

fn assert_git_usable(repo: &TestRepo, label: &str) {
    let status = git_read(repo, &["status", "--porcelain"]);
    assert!(
        status.status.success(),
        "{label}: git status failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let ls_files = git_read(repo, &["ls-files", "-s"]);
    assert!(
        ls_files.status.success(),
        "{label}: git ls-files -s failed: {}",
        String::from_utf8_lossy(&ls_files.stderr)
    );
    let fsck = git_read(repo, &["fsck", "--no-progress"]);
    assert!(
        fsck.status.success(),
        "{label}: git fsck --no-progress failed (exit {:?}): stdout={} stderr={}",
        fsck.status.code(),
        String::from_utf8_lossy(&fsck.stdout),
        String::from_utf8_lossy(&fsck.stderr)
    );
}

fn assert_lock_conflict(error: &WriteError, lock: &Path, label: &str) {
    assert_eq!(
        error.kind,
        WriteErrorKind::LockConflict,
        "{label}: expected LockConflict, got {error}"
    );
    assert!(
        error.lock_conflict,
        "{label}: lock_conflict flag must be true: {error}"
    );
    let shown = lock.to_string_lossy();
    assert!(
        error.message.contains(shown.as_ref()),
        "{label}: message must contain lock path {shown:?}: {}",
        error.message
    );
    let lower = error.message.to_ascii_lowercase();
    assert!(
        lower.contains("another git process") || lower.contains("stale"),
        "{label}: message must explain likely lock owner: {}",
        error.message
    );
    assert!(
        lower.contains("manually") || lower.contains("remove_stale_index_lock"),
        "{label}: message must suggest manual cleanup: {}",
        error.message
    );
    assert!(
        lower.contains("never deletes"),
        "{label}: message must state lock is never auto-deleted: {}",
        error.message
    );
}

fn assert_permission_message(error: &WriteError, label: &str) {
    assert_ne!(
        error.kind,
        WriteErrorKind::LockConflict,
        "{label}: permission denial must not be reported as LockConflict: {error}"
    );
    assert!(!error.lock_conflict, "{label}: lock_conflict flag");
    let lower = error.message.to_ascii_lowercase();
    assert!(
        lower.contains("permission") || lower.contains("read-only") || lower.contains("denied"),
        "{label}: message should explain permission/read-only failure: {}",
        error.message
    );
}

#[test]
fn index_lock_blocks_write_operations_with_path_and_preserves_state() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "one\n", "base");
    repo.commit_file("b.txt", "base\n", "second");
    repo.write_file("b.txt", "stashed change\n");
    repo.git(&["stash", "push", "-m", "existing", "--", "b.txt"]);
    let base_oid = repo.head_oid();
    repo.git(&["branch", "delete-me"]);
    repo.git(&["branch", "rename-me"]);
    repo.git(&["branch", "other"]);
    repo.git(&["tag", "v0"]);
    stage_change(&repo, "a.txt", "two\n");

    let engine = engine_for(&repo);
    let snapshot = RepoSnapshot::capture(&repo);
    let lock = index_lock_path(repo.path()).expect("resolve index.lock path");
    assert!(
        lock.ends_with("index.lock"),
        "unexpected lock path: {lock:?}"
    );
    assert!(!lock.exists());
    fs::write(&lock, "locked by write-safety test").unwrap();
    let lock_bytes = fs::read(&lock).unwrap();

    let commit_err = engine
        .commit(CommitRequest::new("blocked commit"))
        .expect_err("commit must be blocked by index.lock")
        .to_write_error();
    assert_lock_conflict(&commit_err, &lock, "commit");

    let op_message = repo.path().join(".git").join("op-message.txt");
    fs::write(&op_message, "blocked WriteOp commit\n").unwrap();
    let mut events: Vec<WriteEvent> = Vec::new();
    let op_err = engine
        .run(
            WriteOp::Commit {
                message_file: op_message,
                allow_empty: false,
            },
            &mut |event| events.push(event),
        )
        .expect_err("WriteOp::Commit must be blocked by index.lock");
    assert_lock_conflict(&op_err, &lock, "WriteOp::Commit");
    assert!(
        events.is_empty(),
        "lock preflight failure must not emit Command events: {events:?}"
    );

    let err = engine
        .create_branch("blocked-branch", None)
        .expect_err("branch create must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "create_branch");

    let err = engine
        .delete_branch("delete-me", false)
        .expect_err("branch delete must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "delete_branch");

    let err = engine
        .rename_branch("rename-me", "renamed")
        .expect_err("branch rename must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "rename_branch");

    let err = engine
        .checkout_branch("other", BranchOpOptions::new())
        .expect_err("checkout branch must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "checkout_branch");

    let err = engine
        .checkout_commit(base_oid, BranchOpOptions::new())
        .expect_err("checkout commit must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "checkout_commit");

    let err = engine
        .stash_push(StashPushOptions::new())
        .expect_err("stash push must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "stash_push");

    let err = engine
        .stash_apply(None)
        .expect_err("stash apply must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "stash_apply");

    let err = engine
        .stash_pop(None)
        .expect_err("stash pop must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "stash_pop");

    let err = engine
        .stash_drop(None)
        .expect_err("stash drop must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "stash_drop");

    let err = engine
        .create_tag(CreateTagRequest::lightweight("v1"))
        .expect_err("tag create must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "create_tag");

    let err = engine
        .delete_tag("v0")
        .expect_err("tag delete must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "delete_tag");

    let err = engine
        .merge_branch("other", MergeOptions::new())
        .expect_err("merge must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "merge_branch");

    let err = engine
        .rebase_onto("other", RebaseOptions::new())
        .expect_err("rebase must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "rebase_onto");

    let err = engine
        .interactive_rebase("other", vec![TodoItem::Pick(base_oid)])
        .expect_err("interactive rebase must be blocked")
        .to_write_error();
    assert_lock_conflict(&err, &lock, "interactive_rebase");

    for (label, result) in [
        ("continue_merge", engine.continue_merge().map(|_| ())),
        ("abort_merge", engine.abort_merge().map(|_| ())),
        ("continue_rebase", engine.continue_rebase().map(|_| ())),
        ("abort_rebase", engine.abort_rebase().map(|_| ())),
    ] {
        let error = result
            .expect_err("continue/abort must be blocked by lock preflight")
            .to_write_error();
        assert_lock_conflict(&error, &lock, label);
    }

    assert_eq!(
        fs::read(&lock).unwrap(),
        lock_bytes,
        "failed writes and retries must never delete or modify index.lock"
    );
    assert!(
        repo.tmp_is_empty(),
        "failed writes must clean temporary files: {:?}",
        fs::read_dir(repo.tmp_dir()).map(|it| it.collect::<Vec<_>>())
    );
    snapshot.assert_unchanged(&repo, "after all lock-blocked writes");
    assert_git_usable(&repo, "after all lock-blocked writes");

    fs::remove_file(&lock).unwrap();
    engine
        .commit(CommitRequest::new("after unlock"))
        .expect("commit should succeed after lock removed");
    assert_eq!(
        repo.git(&["log", "-1", "--format=%s"]).trim(),
        "after unlock"
    );
    let new_head = repo.head();
    engine
        .create_branch("after-unlock", None)
        .expect("branch create should succeed after lock removed");
    assert_eq!(branch_oid(&repo, "after-unlock"), Some(new_head));
}

#[test]
fn index_lock_path_resolves_linked_worktree_gitdir() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    let linked = repo.root().join("linked-wt");
    let linked_str = linked.to_string_lossy().into_owned();
    repo.git(&["worktree", "add", "-q", "-b", "linked-branch", &linked_str]);

    let main_lock = index_lock_path(repo.path()).expect("main lock path");
    let linked_lock = index_lock_path(&linked).expect("linked lock path");
    assert_ne!(main_lock, linked_lock);
    let linked_display = linked_lock.to_string_lossy().replace('\\', "/");
    assert!(
        linked_display.contains("/worktrees/"),
        "linked worktree lock must resolve under .git/worktrees/<name>: {linked_display}"
    );
    assert!(linked_lock.ends_with("index.lock"));

    fs::write(linked.join("a.txt"), "linked change\n").unwrap();
    let add = Command::new("git")
        .arg("-C")
        .arg(&linked)
        .args(["add", "--", "a.txt"])
        .output()
        .expect("spawn git add in linked worktree");
    assert!(
        add.status.success(),
        "git add in linked worktree failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let engine = GitCliWriteEngine::new(&linked).with_temp_dir(repo.tmp_dir());

    // 主 worktree 的 .git/index.lock 不影响 linked worktree（各自独立 index）。
    fs::write(&main_lock, "main worktree lock").unwrap();
    engine
        .create_branch("linked-ok", None)
        .expect("main worktree index.lock must not block linked worktree");
    fs::remove_file(&main_lock).unwrap();

    // linked worktree 自己的 gitdir index.lock 必须阻断并带出该路径。
    fs::write(&linked_lock, "linked worktree lock").unwrap();
    let err = engine
        .commit(CommitRequest::new("blocked in linked worktree"))
        .expect_err("linked worktree lock must block commit")
        .to_write_error();
    assert_lock_conflict(&err, &linked_lock, "linked worktree commit");
    assert_eq!(detect_index_lock(&linked), Some(linked_lock.clone()));

    fs::remove_file(&linked_lock).unwrap();
    engine
        .commit(CommitRequest::new("linked worktree commit"))
        .expect("commit should succeed after linked lock removal");
    assert_eq!(
        String::from_utf8_lossy(
            &Command::new("git")
                .arg("-C")
                .arg(&linked)
                .args(["log", "-1", "--format=%s"])
                .output()
                .unwrap()
                .stdout
        )
        .trim(),
        "linked worktree commit"
    );
}

#[test]
fn retry_on_lock_retries_until_release_and_exhausts_with_clear_error() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "one\n", "base");
    stage_change(&repo, "a.txt", "two\n");
    let engine = engine_for(&repo);
    let lock = index_lock_path(repo.path()).expect("lock path");
    fs::write(&lock, "locked").unwrap();
    let lock_for_thread = lock.clone();
    let unlocker = thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        fs::remove_file(&lock_for_thread).expect("background unlock");
    });
    let policy = RetryPolicy {
        attempts: 6,
        backoff: Duration::from_millis(50),
    };
    let outcome = retry_on_lock(
        || engine.commit(CommitRequest::new("retried commit")),
        policy,
    )
    .expect("retry_on_lock should succeed after background unlock");
    unlocker.join().unwrap();
    assert_eq!(outcome.oid, repo.head());
    assert_eq!(
        repo.git(&["log", "-1", "--format=%s"]).trim(),
        "retried commit"
    );
    assert!(!lock.exists());

    // Always locked: exhaust attempts, keep lock, report path + attempt count.
    stage_change(&repo, "a.txt", "three\n");
    let snapshot = RepoSnapshot::capture(&repo);
    fs::write(&lock, "locked again").unwrap();
    let mut calls = 0u32;
    let policy = RetryPolicy {
        attempts: 3,
        backoff: Duration::from_millis(30),
    };
    let started = Instant::now();
    let err = retry_on_lock(
        || {
            calls += 1;
            engine.commit(CommitRequest::new("never succeeds"))
        },
        policy,
    )
    .expect_err("lock stays present");
    let elapsed = started.elapsed();
    assert_eq!(calls, 3, "expected exactly 3 attempts");
    assert_eq!(err.kind(), WriteErrorKind::LockConflict);
    let error = err.to_write_error();
    assert_lock_conflict(&error, &lock, "retry exhausted");
    assert!(
        error.message.contains("retry exhausted after 3 attempt(s)"),
        "message should mention exhausted attempts: {}",
        error.message
    );
    assert!(lock.exists(), "retry_on_lock must never delete index.lock");
    assert!(
        elapsed >= Duration::from_millis(50),
        "expected backoff waits between attempts, elapsed {elapsed:?}"
    );
    snapshot.assert_unchanged(&repo, "after exhausted retry");
    assert!(repo.tmp_is_empty());

    fs::remove_file(&lock).unwrap();

    // Non-lock errors must not be retried.
    let mut non_lock_calls = 0u32;
    let err: WriteError = retry_on_lock(
        || {
            non_lock_calls += 1;
            Err::<(), WriteError>(WriteError {
                kind: WriteErrorKind::Precondition,
                context: "test",
                message: "not a lock conflict".to_owned(),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            })
        },
        policy,
    )
    .expect_err("non-lock error");
    assert_eq!(non_lock_calls, 1, "non-lock error must not be retried");
    assert_eq!(err.kind, WriteErrorKind::Precondition);
    assert!(!err.message.contains("retry exhausted"));

    let defaults = RetryPolicy::default();
    assert_eq!(defaults.attempts, 3);
    assert_eq!(defaults.backoff, Duration::from_millis(100));
    assert_eq!(git_write::DEFAULT_LOCK_RETRY_ATTEMPTS, 3);
    assert_eq!(
        git_write::DEFAULT_LOCK_RETRY_BACKOFF,
        Duration::from_millis(100)
    );
}

#[test]
fn remove_stale_index_lock_is_explicit_and_never_automatic() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    let engine = engine_for(&repo);
    let lock = index_lock_path(repo.path()).unwrap();
    fs::write(&lock, "stale lock").unwrap();
    assert_eq!(detect_index_lock(repo.path()), Some(lock.clone()));

    let err = engine
        .create_branch("blocked-by-lock", None)
        .expect_err("lock must block branch create");
    assert_eq!(err.kind(), WriteErrorKind::LockConflict);
    assert!(
        lock.exists(),
        "normal write failure must not auto-remove index.lock"
    );

    let removed = remove_stale_index_lock(repo.path()).expect("explicit removal");
    assert_eq!(removed, Some(lock.clone()));
    assert!(!lock.exists());
    assert_eq!(detect_index_lock(repo.path()), None);
    assert_eq!(
        remove_stale_index_lock(repo.path()).expect("second removal"),
        None
    );
    engine
        .create_branch("unblocked", None)
        .expect("branch create works after explicit lock removal");
    assert!(branch_oid(&repo, "unblocked").is_some());
}

// ---- permission denial -----------------------------------------------------

struct WriteDenyGuard {
    path: PathBuf,
    #[cfg(windows)]
    user: String,
    #[cfg(unix)]
    original: fs::Permissions,
    restored: bool,
}

impl WriteDenyGuard {
    fn deny_write(dir: &Path) -> Self {
        #[cfg(windows)]
        {
            let username = std::env::var("USERNAME").expect("USERNAME env var");
            let user = match std::env::var("USERDOMAIN") {
                Ok(domain) if !domain.is_empty() => format!("{domain}\\{username}"),
                _ => username,
            };
            let output = Command::new("icacls")
                .arg(dir)
                .arg("/deny")
                .arg(format!("{user}:(OI)(CI)(WD,AD)"))
                .output()
                .expect("spawn icacls /deny");
            assert!(
                output.status.success(),
                "icacls /deny failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            Self {
                path: dir.to_path_buf(),
                user,
                restored: false,
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let original = fs::metadata(dir).expect("metadata .git").permissions();
            let mut readonly = original.clone();
            readonly.set_mode(0o555);
            fs::set_permissions(dir, readonly).expect("chmod .git read-only");
            Self {
                path: dir.to_path_buf(),
                original,
                restored: false,
            }
        }
    }

    fn restore_now(mut self) {
        self.restore_inner();
    }

    fn restore_inner(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        #[cfg(windows)]
        {
            if let Ok(output) = Command::new("icacls")
                .arg(&self.path)
                .arg("/remove:d")
                .arg(&self.user)
                .output()
                && !output.status.success()
            {
                eprintln!(
                    "icacls /remove:d warning: stdout={} stderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(&self.path, self.original.clone());
        }
    }
}

impl Drop for WriteDenyGuard {
    fn drop(&mut self) {
        self.restore_inner();
    }
}

#[cfg(unix)]
fn running_as_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim() == "0")
        .unwrap_or(false)
}

#[test]
fn permission_denied_fails_clearly_without_damage_and_recovers_after_restore() {
    #[cfg(unix)]
    if running_as_root() {
        eprintln!("skipping permission test: running as root bypasses chmod");
        return;
    }

    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    repo.commit_file("b.txt", "base\n", "second");
    stage_change(&repo, "a.txt", "two\n");
    let engine = engine_for(&repo);
    let lock = index_lock_path(repo.path()).unwrap();
    assert!(!lock.exists());
    let snapshot = RepoSnapshot::capture(&repo);

    let guard = WriteDenyGuard::deny_write(&repo.path().join(".git"));

    let commit_err = engine
        .commit(CommitRequest::new("permission blocked"))
        .expect_err("read-only .git must fail commit")
        .to_write_error();
    assert_permission_message(&commit_err, "commit");
    snapshot.assert_unchanged(&repo, "after permission-denied commit");
    assert!(repo.tmp_is_empty(), "temp files must be cleaned on failure");

    let branch_err = engine
        .create_branch("perm-branch", None)
        .expect_err("read-only .git must fail branch create")
        .to_write_error();
    assert_permission_message(&branch_err, "branch create");
    assert_eq!(branch_oid(&repo, "perm-branch"), None);
    snapshot.assert_unchanged(&repo, "after permission-denied branch create");

    let stash_err = engine
        .stash_push(StashPushOptions::new())
        .expect_err("read-only .git must fail stash push")
        .to_write_error();
    assert_permission_message(&stash_err, "stash push");
    assert!(engine.stash_list().unwrap().is_empty());
    snapshot.assert_unchanged(&repo, "after permission-denied stash push");

    guard.restore_now();

    engine
        .commit(CommitRequest::new("after permission restore"))
        .expect("commit works after restoring write permission");
    assert_eq!(
        repo.git(&["log", "-1", "--format=%s"]).trim(),
        "after permission restore"
    );
    engine
        .create_branch("after-restore", None)
        .expect("branch create works after restoring write permission");
    assert!(branch_oid(&repo, "after-restore").is_some());
    stage_change(&repo, "a.txt", "three\n");
    engine
        .stash_push(StashPushOptions::new())
        .expect("stash push works after restoring write permission");
    assert_eq!(engine.stash_list().unwrap().len(), 1);
    assert_git_usable(&repo, "after permission restore");
}

struct PermissionsGuard {
    path: PathBuf,
    original: fs::Permissions,
    restored: bool,
}

impl PermissionsGuard {
    fn restore_now(mut self) {
        self.restore_inner();
    }

    fn restore_inner(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        let _ = fs::set_permissions(&self.path, self.original.clone());
    }
}

impl Drop for PermissionsGuard {
    fn drop(&mut self) {
        self.restore_inner();
    }
}

#[test]
fn readonly_index_file_fails_clearly_without_damage_and_recovers() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "base\n", "base");
    stage_change(&repo, "a.txt", "two\n");
    let engine = engine_for(&repo);
    let snapshot = RepoSnapshot::capture(&repo);
    let index_path = repo.path().join(".git").join("index");
    let original = fs::metadata(&index_path)
        .expect("index metadata")
        .permissions();
    let guard = PermissionsGuard {
        path: index_path.clone(),
        original,
        restored: false,
    };
    let mut readonly = fs::metadata(&index_path).unwrap().permissions();
    readonly.set_readonly(true);
    fs::set_permissions(&index_path, readonly).expect("mark index read-only");
    assert!(
        fs::metadata(&index_path).unwrap().permissions().readonly(),
        "index must be read-only for this test"
    );

    let err = engine
        .commit(CommitRequest::new("readonly index blocked"))
        .expect_err("read-only index file must fail commit")
        .to_write_error();
    assert_permission_message(&err, "read-only index commit");
    snapshot.assert_unchanged(&repo, "after read-only index commit failure");
    assert!(repo.tmp_is_empty());

    guard.restore_now();
    engine
        .commit(CommitRequest::new("after index permission restore"))
        .expect("commit succeeds after restoring index permission");
    assert_eq!(
        repo.git(&["log", "-1", "--format=%s"]).trim(),
        "after index permission restore"
    );
}

// ---- hook reject / signing failure / mid-process kill ----------------------

#[test]
fn hook_reject_and_signing_failure_preserve_index_head_and_worktree() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "one\n", "base");
    stage_change(&repo, "a.txt", "two\n");
    let engine = engine_for(&repo);
    let snapshot = RepoSnapshot::capture(&repo);

    repo.write_hook(
        "pre-commit",
        "#!/bin/sh\necho 'rejected by test hook' >&2\nexit 9\n",
    );
    let err = engine
        .commit(CommitRequest::new("blocked by hook"))
        .expect_err("hook must reject commit");
    assert_eq!(err.kind(), WriteErrorKind::HookRejected);
    assert!(
        err.hook_output()
            .unwrap_or_default()
            .contains("rejected by test hook"),
        "hook output: {:?}",
        err.hook_output()
    );
    snapshot.assert_semantics_unchanged(&repo, "after hook reject");
    assert_git_usable(&repo, "after hook reject");
    assert!(repo.tmp_is_empty());
    fs::remove_file(repo.path().join(".git").join("hooks").join("pre-commit")).unwrap();

    engine
        .commit(CommitRequest::new("after hook removed"))
        .expect("commit succeeds after hook removed");
    assert_eq!(
        repo.git(&["log", "-1", "--format=%s"]).trim(),
        "after hook removed"
    );

    stage_change(&repo, "a.txt", "three\n");
    let signing_snapshot = RepoSnapshot::capture(&repo);
    let missing_program = repo.root().join("no-such-gpg-program.exe");
    repo.git(&["config", "gpg.format", "openpgp"]);
    repo.git(&["config", "user.signingkey", "0123456789ABCDEF"]);
    repo.git(&["config", "gpg.program", &missing_program.to_string_lossy()]);
    let err = engine
        .commit(CommitRequest::new("signed").with_sign(Some(true)))
        .expect_err("missing signing tool must fail");
    assert!(matches!(err, CommitError::SigningFailed { .. }), "{err:?}");
    let write_error = err.to_write_error();
    assert_eq!(write_error.kind, WriteErrorKind::Spawn);
    signing_snapshot.assert_semantics_unchanged(&repo, "after signing failure");
    assert_git_usable(&repo, "after signing failure");
    assert!(repo.tmp_is_empty());
}

const KILL_HELPER_REPO_ENV: &str = "BOSK_WRITE_SAFETY_KILL_HELPER_REPO";
const KILL_HELPER_TMP_ENV: &str = "BOSK_WRITE_SAFETY_KILL_HELPER_TMP";

#[test]
fn killed_commit_helper() {
    let Some(repo_path) = std::env::var_os(KILL_HELPER_REPO_ENV) else {
        return;
    };
    let tmp = std::env::var_os(KILL_HELPER_TMP_ENV).map(PathBuf::from);
    let mut engine = GitCliWriteEngine::new(PathBuf::from(repo_path));
    if let Some(tmp) = tmp {
        engine = engine.with_temp_dir(tmp);
    }
    let result = engine.commit(CommitRequest::new("should be killed mid-hook"));
    panic!("helper commit unexpectedly returned: {result:?}");
}

#[cfg(windows)]
fn kill_process_tree(child: &mut Child) {
    let pid = child.id().to_string();
    let output = Command::new("taskkill")
        .args(["/PID", &pid, "/T", "/F"])
        .output()
        .expect("spawn taskkill");
    assert!(
        output.status.success(),
        "taskkill failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
fn kill_process_tree(child: &mut Child) {
    let pid = child.id();
    let output = Command::new("kill")
        .arg("-9")
        .arg(format!("-{pid}"))
        .output()
        .expect("spawn kill");
    assert!(
        output.status.success(),
        "kill process group failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = child.kill();
}

#[test]
fn killed_process_mid_hook_leaves_repo_usable_and_index_intact() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "one\n", "base");
    stage_change(&repo, "a.txt", "two\n");
    let snapshot = RepoSnapshot::capture(&repo);
    let marker = repo.path().join(".git").join("bosk-kill-marker");
    repo.write_hook(
        "pre-commit",
        "#!/bin/sh\nprintf x > .git/bosk-kill-marker\nsleep 60\n",
    );

    let exe = std::env::current_exe().expect("current test exe");
    let mut command = Command::new(&exe);
    command
        .args([
            "--exact",
            "killed_commit_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(KILL_HELPER_REPO_ENV, repo.path())
        .env(KILL_HELPER_TMP_ENV, repo.tmp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().expect("spawn helper test process");

    let deadline = Instant::now() + Duration::from_secs(20);
    while !marker.exists() {
        if let Some(status) = child.try_wait().expect("try_wait helper") {
            panic!("helper exited before pre-commit hook marker appeared: {status}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pre-commit hook marker"
        );
        thread::sleep(Duration::from_millis(50));
    }

    kill_process_tree(&mut child);
    let status = child.wait().expect("wait killed helper");
    assert!(
        !status.success(),
        "helper process should have been killed: {status}"
    );

    // A killed git may in theory leave a stale lock; explicit removal is the
    // documented recovery (never automatic).
    if let Some(stale) = detect_index_lock(repo.path()) {
        let removed =
            remove_stale_index_lock(repo.path()).expect("remove stale lock after confirmed kill");
        assert_eq!(removed, Some(stale));
    }
    fs::remove_file(repo.path().join(".git").join("hooks").join("pre-commit")).unwrap();

    snapshot.assert_semantics_unchanged(&repo, "after mid-hook kill");
    assert_git_usable(&repo, "after mid-hook kill");

    let engine = engine_for(&repo);
    engine
        .commit(CommitRequest::new("after kill recovery"))
        .expect("commit should succeed after the dead process is gone");
    assert_eq!(
        repo.git(&["log", "-1", "--format=%s"]).trim(),
        "after kill recovery"
    );
}

#[test]
fn detect_index_lock_returns_none_for_clean_repo() {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "one\n", "base");
    assert_eq!(detect_index_lock(repo.path()), None);
}
