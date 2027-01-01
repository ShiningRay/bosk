mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use batch_engine::{
    BatchEngine, BatchRequest, BatchStatus, DirtyPolicy, Operation, RepoPolicy, SyncClassification,
    SyncOptions, SyncState, abort_sync, continue_sync, sync_repo, sync_state, sync_state_path,
};
use common::{
    AUTH_PASS, AUTH_USER, AuthHttpServer, TempRoot, TestRemote, git, git_ok, init_repo_with_commit,
    local_commit, read_file, write_file,
};

fn command_argv(outcome: &batch_engine::SyncOutcome) -> Vec<Vec<String>> {
    outcome
        .commands
        .iter()
        .map(|command| command.argv.clone())
        .collect()
}

fn assert_no_force(outcome: &batch_engine::SyncOutcome) {
    assert!(
        !outcome.has_force_argument(),
        "sync must never force: {:?}",
        outcome.commands
    );
    for command in &outcome.commands {
        for arg in &command.argv {
            assert!(
                !arg.starts_with("--force") && arg != "-f",
                "forbidden force arg {arg} in {:?}",
                command.argv
            );
        }
    }
    assert!(
        !outcome.log.contains("--force"),
        "log must not contain force flags: {}",
        outcome.log
    );
}

fn stash_entries(repo: &Path) -> String {
    git(repo, &["stash", "list"])
}

#[test]
fn dirty_success_path_stashes_named_rebases_pushes_and_restores_worktree() {
    let env = TestRemote::new("qs-dirty");
    let repo = env.clone_repo("work");
    let local_oid = local_commit(&repo, "local.txt", "local commit\n", "local work");
    let upstream_oid = env.upstream_commit("upstream.txt", "upstream work\n", "upstream work");
    write_file(&repo, "shared.txt", "dirty shared\n");
    write_file(&repo, "README.md", "dirty readme\n");
    write_file(&repo, "notes.txt", "untracked note\n");

    let options = SyncOptions::new().timestamp(1_700_000_000_123);
    let outcome = sync_repo(&repo, &options);
    assert_eq!(
        outcome.classification,
        SyncClassification::Rebased,
        "{}",
        outcome.summary()
    );
    assert!(outcome.is_success());
    assert!(outcome.pushed, "rebased local commit should be pushed");
    assert_eq!(outcome.push_attempts, 1);
    assert_eq!(outcome.state, SyncState::Idle);
    assert_eq!(outcome.rebase_in_progress, None);
    assert!(!outcome.stash_retained);
    let stash = outcome.stash.as_ref().expect("named stash recorded");
    assert_eq!(stash.message, "autobak:1700000000123");
    assert!(stash.is_autobak());
    assert!(
        outcome.log.matches("autobak:1700000000123").count() >= 2,
        "{}",
        outcome.log
    );
    assert_no_force(&outcome);

    // 精确的状态机命令序列：stash push -u -m autobak:<ts> → pull --rebase → push → stash pop。
    let argv = command_argv(&outcome);
    assert_eq!(argv.len(), 4, "{argv:?}");
    assert_eq!(
        argv[0],
        ["git", "stash", "push", "-u", "-m", "autobak:1700000000123"]
    );
    assert_eq!(
        argv[1],
        [
            "git",
            "pull",
            "--progress",
            "--no-edit",
            "--rebase",
            "origin"
        ]
    );
    assert_eq!(argv[2], ["git", "push", "--progress", "origin", "HEAD"]);
    assert_eq!(argv[3], ["git", "stash", "pop"]);

    // 工作区：rebase + push 后命名 stash 已 pop，改动与未跟踪文件完整恢复。
    assert_eq!(read_file(&repo, "shared.txt"), "dirty shared\n");
    assert_eq!(read_file(&repo, "README.md"), "dirty readme\n");
    assert_eq!(read_file(&repo, "notes.txt"), "untracked note\n");
    assert_eq!(read_file(&repo, "local.txt"), "local commit\n");
    assert_eq!(read_file(&repo, "upstream.txt"), "upstream work\n");
    assert!(
        stash_entries(&repo).trim().is_empty(),
        "stash should be popped"
    );
    assert_eq!(sync_state(&repo), SyncState::Idle);
    assert!(
        !sync_state_path(&repo).exists(),
        "state file cleared on success"
    );

    // 远端线性历史：local 提交被重放到 upstream 之上并被推送。
    let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
    assert_ne!(head, local_oid);
    let parents = git(&repo, &["rev-list", "--parents", "-1", "HEAD"]);
    let parts: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(parts.len(), 2, "rebased commit must be linear: {parents}");
    assert_eq!(parts[1], upstream_oid);
    assert_eq!(
        env.bare_oid("main"),
        head,
        "local ahead commit pushed to bare"
    );
}

struct ConflictSetup {
    env: TestRemote,
    repo: PathBuf,
    local_oid: String,
    upstream_oid: String,
    options: SyncOptions,
}

fn setup_rebase_conflict(tag: &str) -> ConflictSetup {
    let env = TestRemote::new(tag);
    env.upstream_commit("tracked.txt", "base tracked\n", "add tracked file");
    let repo = env.clone_repo("work");
    let local_oid = local_commit(
        &repo,
        "shared.txt",
        "local version\n",
        "local conflicting change",
    );
    let upstream_oid = env.upstream_commit(
        "shared.txt",
        "upstream version\n",
        "upstream conflicting change",
    );
    write_file(&repo, "tracked.txt", "dirty tracked\n");
    write_file(&repo, "notes.txt", "untracked scratch\n");
    let options = SyncOptions::new().timestamp(1_700_000_000_999);
    ConflictSetup {
        env,
        repo,
        local_oid,
        upstream_oid,
        options,
    }
}

#[test]
fn rebase_conflict_stops_without_popping_stash_and_persists_state() {
    let setup = setup_rebase_conflict("qs-conflict");
    let outcome = sync_repo(&setup.repo, &setup.options);
    assert_eq!(
        outcome.classification,
        SyncClassification::Conflict,
        "{}",
        outcome.summary()
    );
    assert!(!outcome.is_success());
    assert!(!outcome.pushed);
    assert_eq!(
        outcome.push_attempts, 0,
        "must not push after rebase conflict"
    );
    assert!(outcome.stash_retained, "stash must be kept");
    assert_eq!(
        outcome.rebase_in_progress,
        Some(batch_engine::InProgress::RebaseMerge)
    );
    let stash = outcome.stash.as_ref().expect("stash recorded");
    assert!(stash.is_autobak());
    assert_eq!(
        outcome.state,
        SyncState::Conflict {
            stash: Some(stash.clone()),
            rebase: batch_engine::InProgress::RebaseMerge,
        }
    );

    // rebase 停在冲突：gitdir 状态文件 + .git/rebase-merge 均存在。
    let state_path = sync_state_path(&setup.repo);
    assert!(
        state_path.is_file(),
        "sync state must be persisted for crash recovery"
    );
    let state_text = std::fs::read_to_string(&state_path).unwrap();
    assert!(state_text.contains("state=conflict"), "{state_text}");
    assert!(state_text.contains(&stash.oid), "{state_text}");
    assert!(state_text.contains("autobak:1700000000999"), "{state_text}");
    assert_eq!(sync_state(&setup.repo), outcome.state);
    assert!(setup.repo.join(".git").join("rebase-merge").is_dir());

    // 绝不 pop stash：stash 仍在、工作区仍是 rebase 冲突态，脏改动未回到工作区。
    let list = stash_entries(&setup.repo);
    assert_eq!(list.lines().count(), 1, "stash must stay: {list}");
    assert!(list.contains("autobak:1700000000999"), "{list}");
    assert_eq!(
        git(&setup.repo, &["rev-parse", "refs/stash"]).trim(),
        stash.oid
    );
    let status = git(&setup.repo, &["status", "--porcelain"]);
    assert!(status.contains("UU shared.txt"), "{status}");
    assert!(
        !setup.repo.join("notes.txt").exists(),
        "untracked file must stay stashed"
    );
    assert_eq!(
        read_file(&setup.repo, "tracked.txt"),
        "base tracked\n",
        "modified file must stay stashed"
    );

    // 命令序列：stash push → pull --rebase；无 push、无 stash pop、无 force。
    let argv = command_argv(&outcome);
    assert_eq!(
        argv,
        vec![
            vec!["git", "stash", "push", "-u", "-m", "autobak:1700000000999"],
            vec![
                "git",
                "pull",
                "--progress",
                "--no-edit",
                "--rebase",
                "origin"
            ],
        ],
        "{argv:?}"
    );
    assert_no_force(&outcome);
    let _ = (&setup.env, &setup.local_oid, &setup.upstream_oid);
}

#[test]
fn abort_sync_aborts_rebase_and_pops_stash_to_restore_original_state() {
    let setup = setup_rebase_conflict("qs-abort");
    let conflict = sync_repo(&setup.repo, &setup.options);
    assert_eq!(conflict.classification, SyncClassification::Conflict);
    assert!(conflict.stash_retained);
    assert!(conflict.stash.is_some());

    // abort_sync 不依赖任何内存状态，只从 gitdir 持久化状态读取 stash。
    let aborted = abort_sync(&setup.repo, &setup.options);
    assert_eq!(
        aborted.classification,
        SyncClassification::Aborted,
        "{}",
        aborted.summary()
    );
    assert_eq!(aborted.state, SyncState::Idle);
    assert!(!aborted.stash_retained);
    assert_eq!(aborted.rebase_in_progress, None);
    assert_no_force(&aborted);
    assert_eq!(
        command_argv(&aborted),
        vec![
            vec!["git", "rebase", "--abort"],
            vec!["git", "stash", "pop"],
        ]
    );

    assert!(!setup.repo.join(".git").join("rebase-merge").exists());
    assert_eq!(
        git(&setup.repo, &["rev-parse", "HEAD"]).trim(),
        setup.local_oid,
        "abort returns to pre-sync HEAD"
    );
    assert_eq!(read_file(&setup.repo, "shared.txt"), "local version\n");
    assert_eq!(read_file(&setup.repo, "tracked.txt"), "dirty tracked\n");
    assert_eq!(read_file(&setup.repo, "notes.txt"), "untracked scratch\n");
    assert!(
        stash_entries(&setup.repo).trim().is_empty(),
        "stash popped after abort"
    );
    assert!(
        !git_ok(&setup.repo, &["rev-parse", "--verify", "refs/stash"]),
        "no stash ref after abort"
    );
    assert!(!sync_state_path(&setup.repo).exists());
    assert_eq!(sync_state(&setup.repo), SyncState::Idle);
    let _ = (&setup.env, &setup.upstream_oid);
}

#[test]
fn continue_sync_resumes_push_then_pops_stash_after_conflict_resolution() {
    let setup = setup_rebase_conflict("qs-continue");
    let conflict = sync_repo(&setup.repo, &setup.options);
    assert_eq!(conflict.classification, SyncClassification::Conflict);
    assert!(setup.repo.join(".git").join("rebase-merge").is_dir());

    // 未解决冲突时 continue_sync：rebase 仍停在中途，stash 继续不 pop。
    let still = continue_sync(&setup.repo, &setup.options);
    assert_eq!(
        still.classification,
        SyncClassification::Conflict,
        "{}",
        still.summary()
    );
    assert!(still.stash_retained);
    assert_eq!(
        still.rebase_in_progress,
        Some(batch_engine::InProgress::RebaseMerge)
    );
    assert!(setup.repo.join(".git").join("rebase-merge").is_dir());
    assert_eq!(stash_entries(&setup.repo).lines().count(), 1);
    assert!(!setup.repo.join("notes.txt").exists());

    // 解决冲突并 git add（绝不自动 add/continue）。
    write_file(&setup.repo, "shared.txt", "resolved version\n");
    git(&setup.repo, &["add", "shared.txt"]);
    let continued = continue_sync(&setup.repo, &setup.options);
    assert_eq!(
        continued.classification,
        SyncClassification::Rebased,
        "{}",
        continued.summary()
    );
    assert!(
        continued.pushed,
        "rebased local commit should be pushed after continue"
    );
    assert_eq!(continued.push_attempts, 1);
    assert_eq!(continued.state, SyncState::Idle);
    assert!(!continued.stash_retained);
    assert_eq!(continued.rebase_in_progress, None);
    assert_no_force(&continued);

    let argv = command_argv(&continued);
    assert!(
        argv.contains(&vec!["git".into(), "rebase".into(), "--continue".into()]),
        "{argv:?}"
    );
    assert!(
        argv.contains(&vec![
            "git".into(),
            "push".into(),
            "--progress".into(),
            "origin".into(),
            "HEAD".into()
        ]),
        "{argv:?}"
    );
    assert!(
        argv.contains(&vec!["git".into(), "stash".into(), "pop".into()]),
        "{argv:?}"
    );

    assert!(!setup.repo.join(".git").join("rebase-merge").exists());
    assert_eq!(read_file(&setup.repo, "shared.txt"), "resolved version\n");
    assert_eq!(read_file(&setup.repo, "tracked.txt"), "dirty tracked\n");
    assert_eq!(read_file(&setup.repo, "notes.txt"), "untracked scratch\n");
    assert!(stash_entries(&setup.repo).trim().is_empty());

    let head = git(&setup.repo, &["rev-parse", "HEAD"]).trim().to_string();
    let parents = git(&setup.repo, &["rev-list", "--parents", "-1", "HEAD"]);
    let parts: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(parts.len(), 2, "{parents}");
    assert_eq!(parts[1], setup.upstream_oid);
    assert_eq!(
        setup.env.bare_oid("main"),
        head,
        "continue pushes rebased commit"
    );
    assert!(!sync_state_path(&setup.repo).exists());
}

#[test]
fn stash_pop_conflict_keeps_stash_and_marks_worktree_conflict() {
    let env = TestRemote::new("qs-pop-conflict");
    let repo = env.clone_repo("work");
    write_file(&repo, "shared.txt", "local dirty line\n");
    write_file(&repo, "notes.txt", "untracked note\n");
    env.upstream_commit("shared.txt", "upstream version\n", "upstream conflict");

    let options = SyncOptions::new().timestamp(1_700_000_000_777);
    let outcome = sync_repo(&repo, &options);
    assert_eq!(
        outcome.classification,
        SyncClassification::Conflict,
        "{}",
        outcome.summary()
    );
    assert!(!outcome.pushed, "no local ahead commits: push skipped");
    assert_eq!(outcome.push_attempts, 0);
    assert!(outcome.stash_retained, "pop conflict must retain stash");
    let stash = outcome.stash.clone().expect("stash recorded");
    assert_eq!(stash.message, "autobak:1700000000777");
    assert_eq!(
        outcome.state,
        SyncState::PopConflict {
            stash: stash.clone()
        }
    );
    assert_eq!(sync_state(&repo), outcome.state);
    assert!(sync_state_path(&repo).is_file());

    // stash 保留不丢：git stash list 仍有且 oid 与记录一致。
    let list = stash_entries(&repo);
    assert_eq!(list.lines().count(), 1, "{list}");
    assert!(list.contains("autobak:1700000000777"), "{list}");
    assert_eq!(git(&repo, &["rev-parse", "refs/stash"]).trim(), stash.oid);
    assert!(git_ok(&repo, &["rev-parse", "--verify", &stash.oid]));

    // 工作区标记冲突（UU + 冲突标记）；HEAD 已随 pull 快进。
    let status = git(&repo, &["status", "--porcelain"]);
    assert!(status.contains("UU shared.txt"), "{status}");
    let content = read_file(&repo, "shared.txt");
    assert!(content.contains("<<<<<<<"), "{content}");
    assert!(content.contains(">>>>>>>"), "{content}");
    assert_eq!(
        git(&repo, &["rev-parse", "HEAD"]).trim(),
        env.bare_oid("main")
    );

    // 命令序列：stash push → pull --rebase → stash pop（无 push、无 force）。
    let argv = command_argv(&outcome);
    assert_eq!(
        argv,
        vec![
            vec!["git", "stash", "push", "-u", "-m", "autobak:1700000000777"],
            vec![
                "git",
                "pull",
                "--progress",
                "--no-edit",
                "--rebase",
                "origin"
            ],
            vec!["git", "stash", "pop"],
        ],
        "{argv:?}"
    );
    assert_no_force(&outcome);
}

#[test]
fn no_upstream_is_skipped_and_annotated_for_single_and_batch() {
    let env = TestRemote::new("qs-no-upstream");
    let repo = env.clone_repo("work");
    git(&repo, &["branch", "--unset-upstream"]);
    let before = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();

    let outcome = sync_repo(&repo, &SyncOptions::new());
    assert_eq!(
        outcome.classification,
        SyncClassification::SkippedNoUpstream,
        "{}",
        outcome.summary()
    );
    assert!(
        outcome.notes.join("; ").contains("no upstream"),
        "must annotate no upstream: {:?}",
        outcome.notes
    );
    assert!(outcome.commands.is_empty(), "skipped sync executes nothing");
    assert!(outcome.stash.is_none());
    assert!(!outcome.stash_retained);
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]).trim(), before);
    assert!(stash_entries(&repo).trim().is_empty());

    // 批量入口复用预检：默认跳过并标注 no upstream。
    let engine = BatchEngine::new().unwrap();
    let request = BatchRequest::new(Operation::Sync, vec![&repo]);
    let dry = engine.dry_run(&request);
    assert!(
        matches!(&dry.rows[0].decision, batch_engine::PrecheckDecision::Skip { reason, .. } if reason.contains("no_upstream") && reason.contains("no upstream")),
        "{:?}",
        dry.rows[0].decision
    );
    assert!(dry.rows[0].commands.is_empty());
    let report = engine.run(&request);
    let status = &report.outcomes[0].status;
    assert!(
        matches!(status, BatchStatus::Skipped { reason } if reason.contains("no_upstream") && reason.contains("no upstream")),
        "{status:?}"
    );
    assert_eq!(
        report.outcomes[0].sync.as_ref().unwrap().classification,
        SyncClassification::SkippedNoUpstream
    );
}

#[test]
fn classifications_cover_synced_fast_forwarded_rebased_and_no_push_without_ahead() {
    // 1) 已是最新 → Synced，无 stash、无 push。
    let env_synced = TestRemote::new("qs-synced");
    let repo_synced = env_synced.clone_repo("work");
    let synced = sync_repo(&repo_synced, &SyncOptions::new());
    assert_eq!(
        synced.classification,
        SyncClassification::Synced,
        "{}",
        synced.summary()
    );
    assert!(!synced.pushed);
    assert_eq!(synced.push_attempts, 0);
    assert_eq!(
        command_argv(&synced),
        vec![vec![
            "git",
            "pull",
            "--progress",
            "--no-edit",
            "--rebase",
            "origin"
        ]]
    );
    assert_no_force(&synced);

    // 2) 远端领先、本地不领先 → FastForwarded，不 push。
    let env_ff = TestRemote::new("qs-fast-forward");
    let repo_ff = env_ff.clone_repo("work");
    let upstream = env_ff.upstream_commit("upstream.txt", "upstream\n", "upstream update");
    let before_push_state = env_ff.bare_oid("main");
    let ff = sync_repo(&repo_ff, &SyncOptions::new());
    assert_eq!(
        ff.classification,
        SyncClassification::FastForwarded,
        "{}",
        ff.summary()
    );
    assert!(!ff.pushed, "not ahead after fast-forward: no push");
    assert_eq!(ff.push_attempts, 0);
    assert_eq!(git(&repo_ff, &["rev-parse", "HEAD"]).trim(), upstream);
    assert_eq!(env_ff.bare_oid("main"), before_push_state);
    assert_eq!(
        command_argv(&ff),
        vec![vec![
            "git",
            "pull",
            "--progress",
            "--no-edit",
            "--rebase",
            "origin"
        ]]
    );
    assert_no_force(&ff);

    // 3) 本地领先、远端无新提交 → Synced，且 push 一次。
    let env_ahead = TestRemote::new("qs-ahead");
    let repo_ahead = env_ahead.clone_repo("work");
    let local_ahead_oid = local_commit(&repo_ahead, "ahead.txt", "ahead\n", "local ahead");
    let ahead = sync_repo(&repo_ahead, &SyncOptions::new());
    assert_eq!(
        ahead.classification,
        SyncClassification::Synced,
        "{}",
        ahead.summary()
    );
    assert!(ahead.pushed);
    assert_eq!(ahead.push_attempts, 1);
    assert_eq!(
        command_argv(&ahead),
        vec![
            vec![
                "git",
                "pull",
                "--progress",
                "--no-edit",
                "--rebase",
                "origin"
            ],
            vec!["git", "push", "--progress", "origin", "HEAD"],
        ]
    );
    assert_eq!(env_ahead.bare_oid("main"), local_ahead_oid);
    assert_no_force(&ahead);

    // 4) 本地分叉提交被 rebase 重放 → Rebased 并 push。
    let env_rebased = TestRemote::new("qs-rebased");
    let repo_rebased = env_rebased.clone_repo("work");
    local_commit(&repo_rebased, "local.txt", "local\n", "local commit");
    let rebased_upstream = env_rebased.upstream_commit("up.txt", "up\n", "upstream commit");
    let rebased = sync_repo(&repo_rebased, &SyncOptions::new());
    assert_eq!(
        rebased.classification,
        SyncClassification::Rebased,
        "{}",
        rebased.summary()
    );
    assert!(rebased.pushed);
    assert_eq!(rebased.push_attempts, 1);
    let head = git(&repo_rebased, &["rev-parse", "HEAD"])
        .trim()
        .to_string();
    assert_eq!(env_rebased.bare_oid("main"), head);
    let parents = git(&repo_rebased, &["rev-list", "--parents", "-1", "HEAD"]);
    let parts: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(parts[1], rebased_upstream);
    assert_no_force(&rebased);

    // 5) 单仓 API 显式 DirtyPolicy::Skip → SkippedDirty，不执行任何命令。
    let env_dirty = TestRemote::new("qs-skip-dirty");
    let repo_dirty = env_dirty.clone_repo("work");
    write_file(&repo_dirty, "README.md", "dirty\n");
    write_file(&repo_dirty, "new.txt", "untracked\n");
    let skipped = sync_repo(
        &repo_dirty,
        &SyncOptions::new().dirty_policy(DirtyPolicy::Skip),
    );
    assert_eq!(
        skipped.classification,
        SyncClassification::SkippedDirty,
        "{}",
        skipped.summary()
    );
    assert!(skipped.commands.is_empty());
    assert!(skipped.stash.is_none());
    assert_eq!(read_file(&repo_dirty, "README.md"), "dirty\n");
    assert_eq!(read_file(&repo_dirty, "new.txt"), "untracked\n");
}

fn install_pre_push_hook(env: &TestRemote, repo: &Path, only_first: bool) -> PathBuf {
    let counter = env.root.path.join(if only_first {
        "hook-count-first"
    } else {
        "hook-count-always"
    });
    let seed_posix = env.seed.to_string_lossy().replace('\\', "/");
    let counter_posix = counter.to_string_lossy().replace('\\', "/");
    let advance = if only_first {
        "if [ \"$n\" -gt 1 ]; then exit 0; fi\n"
    } else {
        ""
    };
    let script = format!(
        "#!/bin/sh\ncounter='{counter_posix}'\necho x >> \"$counter\"\nn=$(wc -l < \"$counter\" | tr -d ' ')\n{advance}cd '{seed_posix}' || exit 1\necho \"up$n\" > \"auto-$n.txt\"\ngit add \"auto-$n.txt\"\ngit commit -q -m \"auto $n\"\ngit push -q origin main\nexit 0\n"
    );
    let hook_dir = repo.join(".git").join("hooks");
    std::fs::create_dir_all(&hook_dir).unwrap();
    let hook_path = hook_dir.join("pre-push");
    std::fs::write(&hook_path, script.replace("\r\n", "\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&hook_path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&hook_path, permissions).unwrap();
    }
    counter
}

#[test]
fn push_rejected_stops_after_at_most_two_retries_and_never_forces() {
    let env = TestRemote::new("qs-push-rejected");
    let repo = env.clone_repo("work");
    let local_oid = local_commit(&repo, "local.txt", "local commit\n", "local commit");
    write_file(&repo, "dirty.txt", "dirty during rejected push\n");
    let counter = install_pre_push_hook(&env, &repo, false);

    let options = SyncOptions::new().timestamp(1_700_000_000_555);
    let outcome = sync_repo(&repo, &options);
    assert_eq!(
        outcome.classification,
        SyncClassification::PushRejected,
        "{}",
        outcome.summary()
    );
    assert!(!outcome.pushed);
    assert_eq!(
        outcome.push_attempts,
        1 + batch_engine::DEFAULT_MAX_PUSH_RETRIES,
        "initial push + 2 retries"
    );
    assert_eq!(batch_engine::DEFAULT_MAX_PUSH_RETRIES, 2);
    assert!(
        outcome
            .notes
            .iter()
            .any(|note| note.contains("stopping for manual resolution")),
        "{:?}",
        outcome.notes
    );
    assert!(
        !outcome.stash_retained,
        "stash restored even when push retries exhaust"
    );
    assert_eq!(
        read_file(&repo, "dirty.txt"),
        "dirty during rejected push\n"
    );
    assert!(stash_entries(&repo).trim().is_empty());
    assert_eq!(outcome.state, SyncState::Idle);
    assert_no_force(&outcome);

    let argv = command_argv(&outcome);
    let push_count = argv
        .iter()
        .filter(|args| args.get(1).map(String::as_str) == Some("push"))
        .count();
    let fetch_count = argv
        .iter()
        .filter(|args| args.get(1).map(String::as_str) == Some("fetch"))
        .count();
    let rebase_count = argv
        .iter()
        .filter(|args| args.get(1).map(String::as_str) == Some("rebase"))
        .count();
    assert_eq!(push_count, 3, "initial + 2 retries: {argv:?}");
    assert_eq!(fetch_count, 2, "one fetch per retry: {argv:?}");
    assert_eq!(rebase_count, 2, "one rebase per retry: {argv:?}");
    let hook_runs = std::fs::read_to_string(&counter).unwrap().lines().count();
    assert_eq!(hook_runs, 3, "hook observed 3 real push attempts");

    // 绝不 force：远端保留 hook 推进的线性提交，本地提交未被强推覆盖。
    let local_head = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
    let remote_head = env.bare_oid("main");
    assert_ne!(remote_head, local_oid);
    assert_ne!(remote_head, local_head, "local commit was not force-pushed");
    assert_eq!(
        git(&repo, &["rev-parse", "HEAD^"]).trim(),
        git(&env.bare, &["rev-parse", "refs/heads/main^"]).trim(),
        "local commit rebased on top of the previous remote head"
    );
    assert_eq!(read_file(&repo, "local.txt"), "local commit\n");
}

#[test]
fn push_rejected_then_retry_succeeds_after_fetch_rebase_without_force() {
    let env = TestRemote::new("qs-push-retry-ok");
    let repo = env.clone_repo("work");
    local_commit(&repo, "local.txt", "local commit\n", "local commit");
    let counter = install_pre_push_hook(&env, &repo, true);

    let outcome = sync_repo(&repo, &SyncOptions::new().timestamp(1_700_000_000_444));
    assert_eq!(
        outcome.classification,
        SyncClassification::Rebased,
        "{}",
        outcome.summary()
    );
    assert!(outcome.pushed);
    assert_eq!(
        outcome.push_attempts, 2,
        "initial rejected + 1 retry succeeded"
    );
    assert_eq!(
        std::fs::read_to_string(&counter).unwrap().lines().count(),
        2
    );
    assert_eq!(outcome.state, SyncState::Idle);
    assert_no_force(&outcome);

    let argv = command_argv(&outcome);
    let sequence: Vec<&str> = argv
        .iter()
        .filter_map(|args| args.get(1).map(String::as_str))
        .collect();
    assert_eq!(
        sequence,
        vec!["pull", "push", "fetch", "rebase", "push"],
        "{argv:?}"
    );
    let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
    assert_eq!(env.bare_oid("main"), head);
    assert_eq!(read_file(&repo, "local.txt"), "local commit\n");
}

#[test]
fn auth_failure_is_classified_restores_stash_and_never_leaks_secret() {
    let env = TestRemote::new("qs-auth");
    git(&env.bare, &["update-server-info"]);
    let server = AuthHttpServer::start(&env.bare, AUTH_USER, AUTH_PASS);
    let repo = env.clone_repo("work");
    git(&repo, &["remote", "set-url", "origin", &server.url()]);
    write_file(&repo, "README.md", "dirty before auth\n");
    write_file(&repo, "notes.txt", "untracked before auth\n");

    let options = SyncOptions::new()
        .timestamp(1_700_000_000_333)
        .extra_git_config("credential.helper", "")
        .timeout(Some(Duration::from_secs(20)));
    let started = Instant::now();
    let outcome = sync_repo(&repo, &options);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "must not hang on terminal prompt: {:?}",
        started.elapsed()
    );
    assert_eq!(
        outcome.classification,
        SyncClassification::AuthFailed,
        "{}",
        outcome.summary()
    );
    assert!(!outcome.pushed);
    assert!(!outcome.stash_retained, "stash restored after auth failure");
    assert_eq!(outcome.state, SyncState::Idle);
    assert!(
        !outcome.log.contains(AUTH_PASS),
        "log must not leak password"
    );
    assert!(
        !outcome.summary().contains(AUTH_PASS),
        "summary must not leak password"
    );
    let haystack = format!("{} {}", outcome.summary(), outcome.log);
    assert!(
        haystack.contains("auth")
            || haystack.contains("Authentication failed")
            || haystack.contains("terminal prompts disabled")
            || haystack.contains("could not read Username"),
        "expected auth failure details: {haystack}"
    );
    assert_eq!(read_file(&repo, "README.md"), "dirty before auth\n");
    assert_eq!(read_file(&repo, "notes.txt"), "untracked before auth\n");
    assert!(stash_entries(&repo).trim().is_empty());
    assert_no_force(&outcome);
    assert!(
        !server.requests().is_empty(),
        "real HTTP request reached auth server"
    );
}

#[test]
fn batch_sync_operation_reuses_precheck_scheduling_and_reports_classification() {
    let env = TestRemote::new("qs-batch");
    let repo_dirty = env.clone_repo("dirty");
    local_commit(&repo_dirty, "local.txt", "local\n", "local commit");
    env.upstream_commit("upstream.txt", "upstream\n", "upstream update");
    write_file(&repo_dirty, "README.md", "dirty batch\n");
    write_file(&repo_dirty, "notes.txt", "untracked batch\n");

    let repo_clean = env.clone_repo("clean");
    // 另一个工作区：远端领先 → FastForwarded。

    let repo_conflict = env.clone_repo("conflict");
    local_commit(
        &repo_conflict,
        "conflict.txt",
        "local conflict\n",
        "local conflict",
    );
    write_file(&repo_conflict, "dirty.txt", "conflict dirty\n");

    let engine = BatchEngine::new().unwrap();
    let request = BatchRequest::from_tasks(vec![
        batch_engine::BatchTask::new(&repo_dirty, Operation::Sync)
            .with_policy(RepoPolicy::new().with_dirty(DirtyPolicy::AutoStash)),
        batch_engine::BatchTask::new(&repo_clean, Operation::Sync),
        batch_engine::BatchTask::new(&repo_conflict, Operation::Sync)
            .with_policy(RepoPolicy::new().with_dirty(DirtyPolicy::AutoStash)),
    ]);
    let dry = engine.dry_run(&request);
    assert_eq!(dry.rows.len(), 3);
    assert!(matches!(
        dry.rows[0].decision,
        batch_engine::PrecheckDecision::RunWithAutoStash { .. }
    ));
    assert_eq!(dry.rows[0].commands.len(), 4);
    assert_eq!(dry.rows[1].decision, batch_engine::PrecheckDecision::Run);
    assert_eq!(dry.rows[1].commands.len(), 4);
    for row in &dry.rows {
        assert!(
            !row.commands
                .iter()
                .flat_map(|command| command.argv.iter())
                .any(|arg| arg.starts_with("--force")),
            "{:?}",
            row.commands
        );
    }

    // repo_conflict 先制造与上游冲突的提交，再执行批量 Sync。
    let conflict_local = git(&repo_conflict, &["rev-parse", "HEAD"])
        .trim()
        .to_string();
    let conflict_upstream =
        env.upstream_commit("conflict.txt", "upstream conflict\n", "upstream conflict");
    let _ = conflict_local;

    let report = engine.run(&request);
    assert_eq!(report.outcomes.len(), 3);
    let dirty_outcome = &report.outcomes[0];
    assert_eq!(
        dirty_outcome.status,
        BatchStatus::Success,
        "{dirty_outcome:?}"
    );
    let dirty_sync = dirty_outcome.sync.as_ref().expect("sync details attached");
    assert_eq!(dirty_sync.classification, SyncClassification::Rebased);
    assert!(dirty_sync.pushed);
    assert_eq!(read_file(&repo_dirty, "README.md"), "dirty batch\n");
    assert_eq!(read_file(&repo_dirty, "notes.txt"), "untracked batch\n");
    assert!(stash_entries(&repo_dirty).trim().is_empty());
    assert_no_force(dirty_sync);

    let clean_outcome = &report.outcomes[1];
    assert_eq!(
        clean_outcome.status,
        BatchStatus::Success,
        "{clean_outcome:?}"
    );
    let clean_sync = clean_outcome.sync.as_ref().unwrap();
    assert_eq!(clean_sync.classification, SyncClassification::FastForwarded);
    assert!(
        git_ok(
            &repo_clean,
            &["merge-base", "--is-ancestor", &conflict_upstream, "HEAD"]
        ),
        "clean repo fast-forwarded to upstream including upstream.txt"
    );
    assert_eq!(read_file(&repo_clean, "upstream.txt"), "upstream\n");
    // repo_conflict 的远端 conflict.txt 已被 upstream 修改：rebase 冲突后不 pop stash。
    // 注意 repo_conflict 与 repo_dirty 共享同一 remote；其本地冲突提交基于旧 base。
    let conflict_outcome = &report.outcomes[2];
    assert!(
        matches!(conflict_outcome.status, BatchStatus::Failed { .. }),
        "{conflict_outcome:?}"
    );
    let conflict_sync = conflict_outcome.sync.as_ref().unwrap();
    assert_eq!(
        conflict_sync.classification,
        SyncClassification::Conflict,
        "{}",
        conflict_sync.summary()
    );
    assert!(conflict_sync.stash_retained);
    assert!(repo_conflict.join(".git").join("rebase-merge").is_dir());
    assert!(
        !repo_conflict.join("dirty.txt").exists(),
        "stash not popped on conflict"
    );
    assert_eq!(stash_entries(&repo_conflict).lines().count(), 1);
    assert_no_force(conflict_sync);

    let csv = report.to_csv();
    assert!(csv.contains(",Sync,rebased,"), "{csv}");
    assert!(csv.contains(",Sync,fast-forwarded,"), "{csv}");
    assert!(csv.contains(",Sync,conflict,"), "{csv}");

    // 批量入口同样覆盖 dirty 默认跳过（SkippedDirty）与 no upstream 标注。
    let skip_engine = BatchEngine::new().unwrap();
    let dirty_default = skip_engine.run(&BatchRequest::new(Operation::Sync, vec![&repo_conflict]));
    // repo_conflict 已是 rebase 进行中：默认预检跳过 in_progress。
    assert!(matches!(
        dirty_default.outcomes[0].status,
        BatchStatus::Skipped { .. }
    ));

    let root = TempRoot::new("qs-batch-dirty-skip");
    let repo = init_repo_with_commit(&root, "repo");
    let bare = root.join("remote.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--bare", "-q", "-b", "main"]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    write_file(&repo, "README.md", "dirty default\n");
    let dirty_report = skip_engine.run(&BatchRequest::new(Operation::Sync, vec![&repo]));
    assert!(
        matches!(dirty_report.outcomes[0].status, BatchStatus::Skipped { .. }),
        "{:?}",
        dirty_report.outcomes[0]
    );
    assert_eq!(
        dirty_report.outcomes[0]
            .sync
            .as_ref()
            .unwrap()
            .classification,
        SyncClassification::SkippedDirty
    );
    assert!(dirty_report.to_csv().contains(",Sync,skipped-dirty,"));
}
