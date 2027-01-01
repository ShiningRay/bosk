//! 推送自动同步集成测试（真实 git + 本地 bare 远端）。
//!
//! 覆盖 issue #60 验收：
//! - push 被拒 → `AutoRebase` 成功推送（远端线性历史、无 merge commit）；
//! - `AutoMerge` 产生 merge commit 并推送成功；
//! - 冲突 → 停止不推送并返回 `Conflict`；用户解决后 `continue_push_with_autosync` 继续；
//! - 冲突不自动 add / continue / force；
//! - `Never` 保留原失败；`Ask` 返回需确认且不自动执行；
//! - `WouldRewritePublished` 场景不自动 rebase；
//! - 重试 ≤ 2 次；无 force（argv 无 `--force*` / `-f`）且不跳过 hooks；
//! - `skipped-dirty` / `auth-failed` 分类；
//! - 配置从 `PushSyncConfig` 解析并可通过 `BatchEngine::push_with_autosync` 调用。

mod common;

use std::path::Path;
use std::time::Duration;

use batch_engine::{
    BatchEngine, GlobalPushSync, InProgress, PushSyncClassification, PushSyncConfig,
    PushSyncOptions, PushSyncOutcome, PushSyncState, PushSyncStrategy, RepoPushSyncOverride,
    continue_push_with_autosync, push_sync_state, push_sync_state_path, push_with_autosync,
};
use common::{
    AUTH_PASS, AUTH_USER, AuthHttpServer, TempRoot, TestRemote, commit_all, git, git_ok,
    local_commit, read_file, write_file,
};

fn assert_no_force(outcome: &PushSyncOutcome) {
    assert!(
        !outcome.has_force_argument(),
        "push auto-sync must never force: {:?}",
        outcome.commands
    );
    assert!(
        !outcome.has_no_verify_argument(),
        "hooks must never be skipped: {:?}",
        outcome.commands
    );
    for command in &outcome.commands {
        for arg in &command.argv {
            assert!(
                !arg.starts_with("--force") && arg != "-f",
                "forbidden force arg {arg} in {:?}",
                command.argv
            );
            assert_ne!(
                arg, "--no-verify",
                "forbidden --no-verify in {:?}",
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

fn argv(outcome: &PushSyncOutcome) -> Vec<Vec<String>> {
    outcome
        .commands
        .iter()
        .map(|command| command.argv.clone())
        .collect()
}

fn push_command_count(outcome: &PushSyncOutcome) -> usize {
    outcome
        .commands
        .iter()
        .filter(|command| command.argv.get(1).map(String::as_str) == Some("push"))
        .count()
}

fn head(dir: &Path) -> String {
    git(dir, &["rev-parse", "HEAD"]).trim().to_string()
}

#[test]
fn direct_push_success_is_synced_without_any_auto_sync() {
    let env = TestRemote::new("ps-synced");
    let repo = env.clone_repo("work");
    let local_oid = local_commit(&repo, "local.txt", "local work\n", "local work");
    let outcome = push_with_autosync(&repo, &PushSyncOptions::new());
    assert_eq!(
        outcome.classification,
        PushSyncClassification::Synced,
        "{}",
        outcome.summary()
    );
    assert!(outcome.is_success());
    assert!(outcome.pushed);
    assert_eq!(outcome.push_attempts, 1);
    assert_eq!(outcome.retries, 0);
    assert_eq!(env.bare_oid("main"), local_oid);
    let commands = argv(&outcome);
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert_eq!(commands[0].get(1).map(String::as_str), Some("push"));
    assert_no_force(&outcome);
}

#[test]
fn behind_only_local_branch_fast_forwards_then_pushes() {
    let env = TestRemote::new("ps-fast-forward");
    let repo = env.clone_repo("work");
    let upstream_oid = env.upstream_commit("upstream.txt", "upstream work\n", "upstream work");

    let outcome = push_with_autosync(&repo, &PushSyncOptions::new());
    assert_eq!(
        outcome.classification,
        PushSyncClassification::FastForwarded,
        "{}",
        outcome.summary()
    );
    assert!(outcome.is_success());
    assert_eq!(outcome.push_attempts, 2);
    assert_eq!(outcome.retries, 1);
    assert_eq!(head(&repo), upstream_oid);
    assert_eq!(env.bare_oid("main"), upstream_oid);
    assert_eq!(read_file(&repo, "upstream.txt"), "upstream work\n");
    let commands = argv(&outcome);
    assert!(
        !commands
            .iter()
            .any(|c| c.get(1).map(String::as_str) == Some("merge")),
        "fast-forward path must not create a merge commit: {commands:?}"
    );
    assert_eq!(
        git(&env.bare, &["rev-list", "--count", "--merges", "main"]).trim(),
        "0"
    );
    assert_no_force(&outcome);
}

#[test]
fn auto_rebase_pushes_linear_history_without_merge_commit() {
    let env = TestRemote::new("ps-rebase");
    let repo = env.clone_repo("work");
    let local_oid = local_commit(&repo, "local.txt", "local work\n", "local work");
    let upstream_oid = env.upstream_commit("upstream.txt", "upstream work\n", "upstream work");

    let outcome = push_with_autosync(&repo, &PushSyncOptions::new());
    assert_eq!(
        outcome.classification,
        PushSyncClassification::Rebased,
        "{}",
        outcome.summary()
    );
    assert!(outcome.is_success());
    assert!(outcome.pushed);
    assert_eq!(outcome.strategy, PushSyncStrategy::AutoRebase);
    assert_eq!(outcome.push_attempts, 2, "first rejected + one retry");
    assert_eq!(outcome.retries, 1);
    assert_eq!(outcome.state, PushSyncState::Idle);
    assert!(!push_sync_state_path(&repo).exists());
    assert_no_force(&outcome);

    let new_head = head(&repo);
    assert_ne!(new_head, local_oid, "rebased commit has a new oid");
    assert_eq!(
        env.bare_oid("main"),
        new_head,
        "rebased result pushed to bare"
    );
    let parents = git(&repo, &["rev-list", "--parents", "-1", "HEAD"]);
    let parts: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(parts.len(), 2, "rebased history is linear: {parents}");
    assert_eq!(parts[1], upstream_oid);
    assert_eq!(
        git(&env.bare, &["rev-list", "--count", "--merges", "main"]).trim(),
        "0",
        "remote history must contain no merge commits"
    );
    assert_eq!(read_file(&repo, "local.txt"), "local work\n");
    assert_eq!(read_file(&repo, "upstream.txt"), "upstream work\n");

    let commands = argv(&outcome);
    assert_eq!(push_command_count(&outcome), 2, "{commands:?}");
    assert!(
        commands
            .iter()
            .any(|c| c.get(1).map(String::as_str) == Some("fetch")),
        "{commands:?}"
    );
    assert!(
        commands
            .iter()
            .any(|c| c.get(1).map(String::as_str) == Some("rebase")),
        "{commands:?}"
    );
    for push in commands
        .iter()
        .filter(|c| c.get(1).map(String::as_str) == Some("push"))
    {
        assert_eq!(
            push,
            &vec![
                "git".to_string(),
                "push".to_string(),
                "--progress".to_string(),
                "origin".to_string(),
                "HEAD".to_string(),
            ]
        );
    }
}

#[test]
fn auto_merge_creates_and_pushes_merge_commit() {
    let env = TestRemote::new("ps-merge");
    let repo = env.clone_repo("work");
    let _local_oid = local_commit(&repo, "local.txt", "local work\n", "local work");
    let upstream_oid = env.upstream_commit("upstream.txt", "upstream work\n", "upstream work");

    let options = PushSyncOptions::new().strategy(PushSyncStrategy::AutoMerge);
    let outcome = push_with_autosync(&repo, &options);
    assert_eq!(
        outcome.classification,
        PushSyncClassification::Merged,
        "{}",
        outcome.summary()
    );
    assert!(outcome.is_success());
    assert!(outcome.pushed);
    assert_eq!(outcome.push_attempts, 2);
    assert_eq!(outcome.retries, 1);
    assert_no_force(&outcome);

    let new_head = head(&repo);
    assert_eq!(env.bare_oid("main"), new_head);
    let parents = git(&repo, &["rev-list", "--parents", "-1", "HEAD"]);
    let parts: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(parts.len(), 3, "merge commit has two parents: {parents}");
    assert!(parts.contains(&upstream_oid.as_str()), "{parents}");
    assert_eq!(
        git(&env.bare, &["rev-list", "--count", "--merges", "main"]).trim(),
        "1"
    );
    assert_eq!(read_file(&repo, "local.txt"), "local work\n");
    assert_eq!(read_file(&repo, "upstream.txt"), "upstream work\n");
    let commands = argv(&outcome);
    assert!(
        commands
            .iter()
            .any(|c| c.get(1).map(String::as_str) == Some("merge")),
        "{commands:?}"
    );
}

#[test]
fn rebase_conflict_stops_without_push_and_continue_pushes_after_resolution() {
    let env = TestRemote::new("ps-conflict");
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

    let outcome = push_with_autosync(&repo, &PushSyncOptions::new());
    assert_eq!(
        outcome.classification,
        PushSyncClassification::Conflict,
        "{}",
        outcome.summary()
    );
    assert!(outcome.classification.is_conflict());
    assert!(!outcome.is_success());
    assert!(!outcome.pushed);
    assert_eq!(
        outcome.push_attempts, 1,
        "must not retry push after conflict"
    );
    assert_eq!(
        env.bare_oid("main"),
        upstream_oid,
        "must not push on conflict"
    );
    assert_eq!(push_sync_state(&repo), outcome.state);
    assert_eq!(
        outcome.state,
        PushSyncState::Conflict {
            kind: InProgress::RebaseMerge,
            upstream: "origin/main".into(),
            strategy: PushSyncStrategy::AutoRebase,
        }
    );
    assert!(push_sync_state_path(&repo).exists());
    assert!(repo.join(".git").join("rebase-merge").is_dir());
    assert!(
        read_file(&repo, "shared.txt").contains("<<<<<<<"),
        "conflict markers left for user resolution"
    );
    assert_no_force(&outcome);

    // 绝不自动 add / continue / force：命令只含初始 push、fetch 与 rebase。
    let commands = argv(&outcome);
    for command in &commands {
        let sub = command.get(1).map(String::as_str).unwrap_or("");
        assert_ne!(sub, "add", "{commands:?}");
        assert_ne!(sub, "commit", "{commands:?}");
        assert_ne!(sub, "merge", "{commands:?}");
        assert!(
            !(sub == "rebase" && command.iter().any(|arg| arg == "--continue")),
            "{commands:?}"
        );
        assert!(
            !(sub == "rebase" && command.iter().any(|arg| arg == "--abort")),
            "{commands:?}"
        );
    }

    // 未解决冲突时再次调用 push_with_autosync / continue 仍停在 Conflict，不推送。
    let again = push_with_autosync(&repo, &PushSyncOptions::new());
    assert_eq!(again.classification, PushSyncClassification::Conflict);
    assert_eq!(again.push_attempts, 0);
    assert!(!again.pushed);
    let still = continue_push_with_autosync(&repo, &PushSyncOptions::new());
    assert_eq!(still.classification, PushSyncClassification::Conflict);
    assert!(!still.pushed);
    assert_eq!(env.bare_oid("main"), upstream_oid);
    assert!(repo.join(".git").join("rebase-merge").is_dir());
    assert_eq!(
        git(&repo, &["rev-parse", "refs/heads/main"]).trim(),
        local_oid,
        "local branch ref stays at pre-rebase commit while rebase is stopped"
    );

    // 用户解决冲突并 git add（由用户触发），然后继续并重试 push。
    write_file(&repo, "shared.txt", "resolved version\n");
    git(&repo, &["add", "shared.txt"]);
    let cont = continue_push_with_autosync(&repo, &PushSyncOptions::new());
    assert_eq!(
        cont.classification,
        PushSyncClassification::Rebased,
        "{}",
        cont.summary()
    );
    assert!(cont.pushed);
    assert!(cont.is_success());
    assert_eq!(cont.state, PushSyncState::Idle);
    assert_eq!(cont.push_attempts, 1);
    assert_no_force(&cont);
    assert!(!push_sync_state_path(&repo).exists());
    assert_eq!(push_sync_state(&repo), PushSyncState::Idle);
    let resolved_head = head(&repo);
    assert_eq!(env.bare_oid("main"), resolved_head);
    assert_eq!(read_file(&repo, "shared.txt"), "resolved version\n");
    assert_eq!(
        git(&repo, &["rev-list", "--count", "--merges", "main"]).trim(),
        "0"
    );
    let _ = (&env, local_oid, upstream_oid);
}

#[test]
fn merge_conflict_stops_then_continue_pushes_after_user_commits_merge() {
    let env = TestRemote::new("ps-merge-conflict");
    let repo = env.clone_repo("work");
    local_commit(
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

    let options = PushSyncOptions::new().strategy(PushSyncStrategy::AutoMerge);
    let outcome = push_with_autosync(&repo, &options);
    assert_eq!(
        outcome.classification,
        PushSyncClassification::Conflict,
        "{}",
        outcome.summary()
    );
    assert!(!outcome.pushed);
    assert_eq!(outcome.push_attempts, 1);
    assert_eq!(
        outcome.state,
        PushSyncState::Conflict {
            kind: InProgress::Merge,
            upstream: "origin/main".into(),
            strategy: PushSyncStrategy::AutoMerge,
        }
    );
    assert!(repo.join(".git").join("MERGE_HEAD").is_file());
    assert_eq!(env.bare_oid("main"), upstream_oid);
    assert_no_force(&outcome);

    // 未解决/未提交时 continue 仍返回 Conflict。
    let still = continue_push_with_autosync(&repo, &options);
    assert_eq!(still.classification, PushSyncClassification::Conflict);
    assert!(!still.pushed);
    assert_eq!(env.bare_oid("main"), upstream_oid);

    // 用户解决冲突并提交 merge。
    write_file(&repo, "shared.txt", "resolved merge version\n");
    git(&repo, &["add", "shared.txt"]);
    git(&repo, &["commit", "-q", "--no-edit"]);
    assert!(!repo.join(".git").join("MERGE_HEAD").exists());
    let cont = continue_push_with_autosync(&repo, &options);
    assert_eq!(
        cont.classification,
        PushSyncClassification::Merged,
        "{}",
        cont.summary()
    );
    assert!(cont.pushed);
    assert_eq!(cont.push_attempts, 1);
    assert_eq!(cont.state, PushSyncState::Idle);
    assert_eq!(env.bare_oid("main"), head(&repo));
    assert_eq!(read_file(&repo, "shared.txt"), "resolved merge version\n");
    assert_no_force(&cont);
}

#[test]
fn never_preserves_original_failure_without_fetch_or_sync() {
    let env = TestRemote::new("ps-never");
    let repo = env.clone_repo("work");
    let local_oid = local_commit(&repo, "local.txt", "local work\n", "local work");
    let upstream_oid = env.upstream_commit("upstream.txt", "upstream work\n", "upstream work");

    let options = PushSyncOptions::new().strategy(PushSyncStrategy::Never);
    let outcome = push_with_autosync(&repo, &options);
    assert_eq!(
        outcome.classification,
        PushSyncClassification::PushRejected,
        "{}",
        outcome.summary()
    );
    assert!(!outcome.is_success());
    assert!(!outcome.pushed);
    assert_eq!(outcome.push_attempts, 1);
    assert_eq!(outcome.retries, 0);
    assert_eq!(outcome.strategy, PushSyncStrategy::Never);
    assert!(
        outcome
            .original_rejection
            .as_deref()
            .is_some_and(|m| !m.is_empty()),
        "original rejection message preserved: {:?}",
        outcome.original_rejection
    );
    assert_eq!(env.bare_oid("main"), upstream_oid);
    assert_eq!(head(&repo), local_oid);
    let commands = argv(&outcome);
    assert_eq!(
        commands.len(),
        1,
        "only the original push attempt: {commands:?}"
    );
    assert_eq!(commands[0].get(1).map(String::as_str), Some("push"));
    assert_no_force(&outcome);
}

#[test]
fn ask_returns_needs_confirmation_without_fetch_or_sync() {
    let env = TestRemote::new("ps-ask");
    let repo = env.clone_repo("work");
    let local_oid = local_commit(&repo, "local.txt", "local work\n", "local work");
    let upstream_oid = env.upstream_commit("upstream.txt", "upstream work\n", "upstream work");

    let options = PushSyncOptions::new().strategy(PushSyncStrategy::Ask);
    let outcome = push_with_autosync(&repo, &options);
    assert_eq!(
        outcome.classification,
        PushSyncClassification::NeedsConfirmation,
        "{}",
        outcome.summary()
    );
    assert!(!outcome.is_success());
    assert!(!outcome.pushed);
    assert_eq!(outcome.push_attempts, 1);
    assert_eq!(outcome.retries, 0);
    assert_eq!(outcome.strategy, PushSyncStrategy::Ask);
    assert!(
        outcome
            .original_rejection
            .as_deref()
            .is_some_and(|m| !m.is_empty())
    );
    assert_eq!(env.bare_oid("main"), upstream_oid);
    assert_eq!(head(&repo), local_oid);
    let commands = argv(&outcome);
    assert_eq!(
        commands.len(),
        1,
        "Ask must not auto fetch/sync: {commands:?}"
    );
    assert_eq!(commands[0].get(1).map(String::as_str), Some("push"));
    assert_no_force(&outcome);
}

#[test]
fn rebase_refuses_when_local_commits_are_already_published_on_remote() {
    let env = TestRemote::new("ps-rewrite");
    let repo = env.clone_repo("work");
    let published_oid = local_commit(&repo, "local.txt", "published work\n", "published work");
    // 该提交已推送到 origin/main 与 origin/keep（远端仍保留 keep 引用）。
    git(&repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git(&repo, &["push", "-q", "origin", "HEAD:refs/heads/keep"]);
    git(&repo, &["fetch", "-q", "origin"]);
    assert_eq!(env.bare_oid("main"), published_oid);
    assert_eq!(env.bare_oid("keep"), published_oid);
    // 远端 main 被强制改写到另一条分叉历史（模拟远端历史被重写/替换）。
    write_file(&env.seed, "upstream.txt", "upstream diverged\n");
    let diverged_oid = commit_all(&env.seed, "upstream diverged");
    git(&env.seed, &["push", "-q", "--force", "origin", "main"]);
    assert_eq!(env.bare_oid("main"), diverged_oid);

    let outcome = push_with_autosync(&repo, &PushSyncOptions::new());
    assert_eq!(
        outcome.classification,
        PushSyncClassification::WouldRewritePublished,
        "{}",
        outcome.summary()
    );
    assert!(!outcome.is_success());
    assert!(!outcome.pushed);
    assert_eq!(outcome.push_attempts, 1, "must not retry after safety stop");
    assert_eq!(outcome.retries, 0);
    assert_eq!(env.bare_oid("main"), diverged_oid, "remote main untouched");
    assert_eq!(
        head(&repo),
        published_oid,
        "local commit must not be rewritten"
    );
    let commands = argv(&outcome);
    assert!(
        !commands
            .iter()
            .any(|c| c.get(1).map(String::as_str) == Some("rebase")),
        "must not run rebase: {commands:?}"
    );
    assert!(
        outcome
            .notes
            .iter()
            .any(|note| note.contains("published") && note.contains("rewrite")),
        "{:?}",
        outcome.notes
    );
    assert_no_force(&outcome);
}

#[test]
fn rejected_push_retries_at_most_twice_and_never_forces() {
    let env = TestRemote::new("ps-retries");
    let repo = env.clone_repo("work");
    let base_oid = env.bare_oid("main");
    let _local_oid = local_commit(&repo, "local.txt", "local work\n", "local work");

    // 远端 pre-receive hook 恒拒绝推送（同时验证 hooks 不被 --no-verify 跳过）。
    let hooks = env.bare.join("hooks");
    std::fs::create_dir_all(&hooks).expect("create hooks dir");
    let hook = hooks.join("pre-receive");
    std::fs::write(
        &hook,
        "#!/bin/sh\necho 'rejected by bosk test pre-receive hook' >&2\nexit 1\n",
    )
    .expect("write pre-receive hook");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
            .expect("chmod hook");
    }

    let outcome = push_with_autosync(&repo, &PushSyncOptions::new());
    assert_eq!(
        outcome.classification,
        PushSyncClassification::PushRejected,
        "{}",
        outcome.summary()
    );
    assert!(!outcome.pushed);
    assert_eq!(outcome.push_attempts, 3, "initial + at most 2 retries");
    assert_eq!(outcome.retries, 2);
    assert_eq!(push_command_count(&outcome), 3, "{:?}", outcome.commands);
    assert_eq!(env.bare_oid("main"), base_oid);
    assert!(
        outcome.log.contains("pre-receive") || outcome.summary().contains("rejected"),
        "hook rejection output should be visible: {}",
        outcome.summary()
    );
    assert_no_force(&outcome);
}

#[test]
fn dirty_worktree_skips_automatic_rebase_and_preserves_changes() {
    let env = TestRemote::new("ps-dirty");
    let repo = env.clone_repo("work");
    let local_oid = local_commit(&repo, "local.txt", "local work\n", "local work");
    let upstream_oid = env.upstream_commit("upstream.txt", "upstream work\n", "upstream work");
    write_file(&repo, "dirty.txt", "dirty change\n");
    write_file(&repo, "scratch.txt", "untracked scratch\n");

    let outcome = push_with_autosync(&repo, &PushSyncOptions::new());
    assert_eq!(
        outcome.classification,
        PushSyncClassification::SkippedDirty,
        "{}",
        outcome.summary()
    );
    assert!(!outcome.pushed);
    assert_eq!(outcome.push_attempts, 1);
    assert_eq!(env.bare_oid("main"), upstream_oid);
    assert_eq!(head(&repo), local_oid);
    assert_eq!(read_file(&repo, "dirty.txt"), "dirty change\n");
    assert_eq!(read_file(&repo, "scratch.txt"), "untracked scratch\n");
    let commands = argv(&outcome);
    assert!(
        !commands
            .iter()
            .any(|c| c.get(1).map(String::as_str) == Some("rebase")),
        "must not rebase dirty worktree: {commands:?}"
    );
    assert_no_force(&outcome);
}

#[test]
fn auth_failure_is_classified_and_never_leaks_secret() {
    let env = TestRemote::new("ps-auth");
    git(&env.bare, &["update-server-info"]);
    let server = AuthHttpServer::start(&env.bare, AUTH_USER, AUTH_PASS);
    let repo = env.clone_repo("work");
    let _local_oid = local_commit(&repo, "local.txt", "local work\n", "local work");
    git(&repo, &["remote", "set-url", "origin", &server.url()]);
    let options = PushSyncOptions::new()
        .extra_git_config("credential.helper", "")
        .timeout(Some(Duration::from_secs(20)));
    let outcome = push_with_autosync(&repo, &options);
    assert_eq!(
        outcome.classification,
        PushSyncClassification::AuthFailed,
        "{}",
        outcome.summary()
    );
    assert!(!outcome.pushed);
    assert!(!outcome.summary().contains(AUTH_PASS));
    assert!(!outcome.log.contains(AUTH_PASS));
    assert!(
        !server.requests().is_empty(),
        "real HTTP request reached auth server"
    );
    assert_no_force(&outcome);
}

#[test]
fn engine_push_with_autosync_resolves_repo_override_strategy() {
    let env = TestRemote::new("ps-engine");
    let repo = env.clone_repo("work");
    local_commit(&repo, "local.txt", "local work\n", "local work");
    env.upstream_commit("upstream.txt", "upstream work\n", "upstream work");
    let mut config = PushSyncConfig::new(GlobalPushSync::default());
    config.set_repo_override(
        &repo,
        RepoPushSyncOverride {
            strategy: Some(PushSyncStrategy::AutoMerge),
            allow_force_with_lease: None,
        },
    );
    let engine = BatchEngine::new().expect("engine");
    let outcome = engine.push_with_autosync(&repo, &config);
    assert_eq!(
        outcome.classification,
        PushSyncClassification::Merged,
        "{}",
        outcome.summary()
    );
    assert!(outcome.pushed);
    assert_no_force(&outcome);
    assert_eq!(
        git(&env.bare, &["rev-list", "--count", "--merges", "main"]).trim(),
        "1"
    );
}

#[test]
fn utility_git_ok_smoke() {
    // 保留 common 辅助导入（git_ok 用于未来分支断言；同时确保测试夹具路径可用）。
    let root = TempRoot::new("ps-smoke");
    let repo = common::init_repo_with_commit(&root, "smoke");
    assert!(git_ok(&repo, &["rev-parse", "--verify", "HEAD"]));
}
