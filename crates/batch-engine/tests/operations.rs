mod common;

use std::time::Duration;

use batch_engine::{BatchEngine, BatchRequest, BatchStatus, Operation, PullStrategy};

use common::{
    TempRoot, TestRemote, commit_all, file_url, git, git_ok, init_repo_with_commit, local_commit,
    read_file, write_file,
};

#[test]
fn batch_fetch_updates_selected_repos_and_never_prunes_or_touches_unselected() {
    let env = TestRemote::new("fetch-scope");
    let repo_a = env.clone_repo("selected-a");
    let repo_b = env.clone_repo("selected-b");
    let repo_unselected = env.clone_repo("unselected");
    let base_oid = env.bare_oid("main");

    // 远端临时主题分支：先让 selected-a 看到，再在远端删除；批量 Fetch 不带 prune，
    // 所以本地 remote-tracking ref 必须保留（不删除任何东西）。
    git(&env.seed, &["checkout", "-q", "-b", "topic"]);
    write_file(&env.seed, "topic.txt", "topic\n");
    commit_all(&env.seed, "topic commit");
    git(&env.seed, &["push", "-q", "origin", "topic"]);
    git(&env.seed, &["checkout", "-q", "main"]);
    git(&repo_a, &["fetch", "-q", "origin"]);
    assert!(git_ok(
        &repo_a,
        &["rev-parse", "--verify", "refs/remotes/origin/topic"]
    ));

    let upstream = env.upstream_commit("new.txt", "new upstream\n", "upstream update");
    git(&env.seed, &["push", "-q", "origin", "--delete", "topic"]);

    let engine = BatchEngine::new().unwrap();
    let request = BatchRequest::new(Operation::Fetch, vec![&repo_a, &repo_b]);
    let report = engine.run(&request);
    assert_eq!(report.outcomes.len(), 2);
    assert!(
        report
            .outcomes
            .iter()
            .all(|o| matches!(o.status, BatchStatus::Success)),
        "{:?}",
        report.outcomes
    );
    assert_eq!(
        git(&repo_a, &["rev-parse", "refs/remotes/origin/main"]).trim(),
        upstream
    );
    assert_eq!(
        git(&repo_b, &["rev-parse", "refs/remotes/origin/main"]).trim(),
        upstream
    );
    assert!(
        git_ok(
            &repo_a,
            &["rev-parse", "--verify", "refs/remotes/origin/topic"]
        ),
        "batch fetch must not prune remote-tracking refs"
    );
    // 选择集之外的仓库完全没有被 fetch。
    assert_eq!(
        git(&repo_unselected, &["rev-parse", "refs/remotes/origin/main"]).trim(),
        base_oid
    );
    assert!(!git_ok(
        &repo_unselected,
        &["rev-parse", "--verify", "refs/remotes/origin/topic"]
    ));
}

#[test]
fn pull_only_affects_selected_repos() {
    let env = TestRemote::new("pull-scope");
    let selected = env.clone_repo("selected");
    let unselected = env.clone_repo("unselected");
    let base = env.bare_oid("main");
    let upstream = env.upstream_commit("upstream.txt", "upstream\n", "upstream update");
    let engine = BatchEngine::new().unwrap();
    let report = engine.run(&BatchRequest::new(
        Operation::Pull {
            strategy: PullStrategy::FfOnly,
        },
        vec![&selected],
    ));
    assert!(
        matches!(report.outcomes[0].status, BatchStatus::Success),
        "{:?}",
        report.outcomes[0]
    );
    assert_eq!(git(&selected, &["rev-parse", "HEAD"]).trim(), upstream);
    assert_ne!(git(&unselected, &["rev-parse", "HEAD"]).trim(), upstream);
    assert_eq!(git(&unselected, &["rev-parse", "HEAD"]).trim(), base);
    assert_eq!(
        git(&unselected, &["rev-parse", "refs/remotes/origin/main"]).trim(),
        base,
        "unselected repo must not even be fetched"
    );
    assert!(!unselected.join("upstream.txt").exists());
}

#[test]
fn pull_strategies_execute_against_real_remote() {
    // ff-only：本地落后，快进。
    let env_ff = TestRemote::new("pull-ff");
    let repo_ff = env_ff.clone_repo("ff");
    let ff_upstream = env_ff.upstream_commit("upstream.txt", "ff upstream\n", "ff update");
    let engine = BatchEngine::new().unwrap();
    let report_ff = engine.run(&BatchRequest::new(
        Operation::Pull {
            strategy: PullStrategy::FfOnly,
        },
        vec![&repo_ff],
    ));
    assert!(
        matches!(report_ff.outcomes[0].status, BatchStatus::Success),
        "{:?}",
        report_ff.outcomes[0]
    );
    assert_eq!(git(&repo_ff, &["rev-parse", "HEAD"]).trim(), ff_upstream);
    assert_eq!(read_file(&repo_ff, "upstream.txt"), "ff upstream\n");

    // rebase：本地分叉提交重放到 upstream 之上，历史保持线性。
    let env_rebase = TestRemote::new("pull-rebase");
    let repo_rebase = env_rebase.clone_repo("rebase");
    let local_rebased = local_commit(&repo_rebase, "local.txt", "local rebase\n", "local commit");
    let rebase_upstream =
        env_rebase.upstream_commit("upstream.txt", "rebase upstream\n", "upstream commit");
    let report_rebase = engine.run(&BatchRequest::new(
        Operation::Pull {
            strategy: PullStrategy::Rebase,
        },
        vec![&repo_rebase],
    ));
    assert!(
        matches!(report_rebase.outcomes[0].status, BatchStatus::Success),
        "{:?}",
        report_rebase.outcomes[0]
    );
    let parents = git(&repo_rebase, &["rev-list", "--parents", "-1", "HEAD"]);
    let parts: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(
        parts.len(),
        2,
        "rebased commit must have one parent: {parents}"
    );
    assert_eq!(parts[1], rebase_upstream);
    assert_ne!(parts[0], local_rebased);
    assert_eq!(read_file(&repo_rebase, "local.txt"), "local rebase\n");
    assert_eq!(read_file(&repo_rebase, "upstream.txt"), "rebase upstream\n");

    // merge：产生双亲 merge 提交。
    let env_merge = TestRemote::new("pull-merge");
    let repo_merge = env_merge.clone_repo("merge");
    let local_merge = local_commit(&repo_merge, "local.txt", "local merge\n", "local commit");
    let merge_upstream =
        env_merge.upstream_commit("upstream.txt", "merge upstream\n", "upstream commit");
    let report_merge = engine.run(&BatchRequest::new(
        Operation::Pull {
            strategy: PullStrategy::Merge,
        },
        vec![&repo_merge],
    ));
    assert!(
        matches!(report_merge.outcomes[0].status, BatchStatus::Success),
        "{:?}",
        report_merge.outcomes[0]
    );
    let parents = git(&repo_merge, &["rev-list", "--parents", "-1", "HEAD"]);
    let parts: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(
        parts.len(),
        3,
        "merge commit must have two parents: {parents}"
    );
    assert!(parts.contains(&local_merge.as_str()));
    assert!(parts.contains(&merge_upstream.as_str()));
    assert_eq!(read_file(&repo_merge, "local.txt"), "local merge\n");
    assert_eq!(read_file(&repo_merge, "upstream.txt"), "merge upstream\n");
}

#[test]
fn push_never_forces_by_default_and_only_explicit_repo_gets_lease() {
    // 默认 Push：非快进被拒，远端保持不动。
    let env_plain = TestRemote::new("push-plain");
    let local_plain = env_plain.clone_repo("local");
    local_commit(&local_plain, "mine.txt", "mine\n", "local change");
    let upstream_plain = env_plain.upstream_commit("theirs.txt", "theirs\n", "upstream change");
    let engine = BatchEngine::new().unwrap();
    let dry = engine.dry_run(&BatchRequest::new(Operation::push(), vec![&local_plain]));
    assert!(
        !dry.rows[0].commands[0]
            .argv
            .iter()
            .any(|a| a.starts_with("--force"))
    );
    let report_plain = engine.run(&BatchRequest::new(Operation::push(), vec![&local_plain]));
    assert!(
        matches!(report_plain.outcomes[0].status, BatchStatus::Failed { .. }),
        "{:?}",
        report_plain.outcomes[0]
    );
    if let BatchStatus::Failed { error } = &report_plain.outcomes[0].status {
        assert!(
            error.contains("rejected")
                || error.contains("non-fast-forward")
                || error.contains("failed to push"),
            "{error}"
        );
    }
    assert_eq!(
        env_plain.bare_oid("main"),
        upstream_plain,
        "non-ff push must not update remote"
    );

    // 逐仓显式 force-with-lease：只有 repo_b 生效，repo_a 仍被拒。
    let env_a = TestRemote::new("push-a");
    let local_a = env_a.clone_repo("a");
    local_commit(&local_a, "a.txt", "a local\n", "a local");
    let upstream_a = env_a.upstream_commit("a-up.txt", "a upstream\n", "a upstream");
    git(&local_a, &["fetch", "-q", "origin"]);

    let env_b = TestRemote::new("push-b");
    let local_b = env_b.clone_repo("b");
    let local_b_head = local_commit(&local_b, "b.txt", "b local\n", "b local");
    env_b.upstream_commit("b-up.txt", "b upstream\n", "b upstream");
    git(&local_b, &["fetch", "-q", "origin"]);

    let request = BatchRequest::new(Operation::push(), vec![&local_a, &local_b])
        .with_force_with_lease(&local_b);
    let dry = engine.dry_run(&request);
    assert!(
        !dry.rows[0].commands[0]
            .argv
            .iter()
            .any(|a| a.starts_with("--force"))
    );
    assert!(
        dry.rows[1].commands[0]
            .argv
            .iter()
            .any(|a| a == "--force-with-lease")
    );
    assert!(!dry.rows[1].commands[0].argv.iter().any(|a| a == "--force"));

    let report = engine.run(&request);
    assert!(
        matches!(report.outcomes[0].status, BatchStatus::Failed { .. }),
        "{:?}",
        report.outcomes[0]
    );
    assert!(
        matches!(report.outcomes[1].status, BatchStatus::Success),
        "{:?}",
        report.outcomes[1]
    );
    assert_eq!(
        env_a.bare_oid("main"),
        upstream_a,
        "repo_a must not be force-pushed"
    );
    assert_eq!(
        env_b.bare_oid("main"),
        local_b_head,
        "explicit repo_b lease push updates remote"
    );
}

#[test]
fn status_and_stash_keep_all_data_recoverable() {
    let root = TempRoot::new("status-stash");
    let repo = init_repo_with_commit(&root, "repo");
    write_file(&repo, "README.md", "modified\n");
    write_file(&repo, "untracked.txt", "keep me\n");
    let engine = BatchEngine::new().unwrap();

    let status_report = engine.run(&BatchRequest::new(Operation::Status, vec![&repo]));
    assert!(matches!(
        status_report.outcomes[0].status,
        BatchStatus::Success
    ));
    assert!(
        status_report.outcomes[0].log.contains("? untracked.txt"),
        "{}",
        status_report.outcomes[0].log
    );
    assert!(
        status_report.outcomes[0].log.contains("1 .M"),
        "{}",
        status_report.outcomes[0].log
    );
    assert_eq!(read_file(&repo, "untracked.txt"), "keep me\n");

    let stash_report = engine.run(&BatchRequest::new(Operation::Stash, vec![&repo]));
    assert!(
        matches!(stash_report.outcomes[0].status, BatchStatus::Success),
        "{:?}",
        stash_report.outcomes[0]
    );
    assert!(git(&repo, &["status", "--porcelain"]).trim().is_empty());
    let stash_list = git(&repo, &["stash", "list"]);
    assert_eq!(stash_list.lines().count(), 1, "{stash_list}");
    assert!(stash_list.contains("bosk-batch-stash"), "{stash_list}");
    // 不删除任何东西：pop 回来内容完好。
    git(&repo, &["stash", "pop", "-q"]);
    assert_eq!(read_file(&repo, "untracked.txt"), "keep me\n");
    assert_eq!(read_file(&repo, "README.md"), "modified\n");
}

#[test]
fn results_summary_retry_failed_and_csv_export() {
    let env = TestRemote::new("retry-csv");
    let repo_ok = env.clone_repo("ok");
    let repo_dirty = env.clone_repo("dirty");
    let repo_fail = env.clone_repo("fail");
    env.upstream_commit("upstream.txt", "upstream\n", "upstream change");
    write_file(&repo_dirty, "shared.txt", "dirty\n");
    // repo_fail 的 origin 指向不存在的本地仓库：pull 快速失败。
    let missing = env.root.join("missing.git");
    git(
        &repo_fail,
        &["remote", "set-url", "origin", &file_url(&missing)],
    );

    let engine = BatchEngine::new().unwrap();
    let request = BatchRequest::new(
        Operation::Pull {
            strategy: PullStrategy::FfOnly,
        },
        vec![&repo_ok, &repo_dirty, &repo_fail],
    );
    let report = engine.run(&request);
    assert_eq!(report.summary.total, 3);
    assert_eq!(report.summary.succeeded, 1, "{:?}", report.summary);
    assert_eq!(report.summary.skipped, 1, "{:?}", report.summary);
    assert_eq!(report.summary.failed, 1, "{:?}", report.summary);
    assert!(matches!(report.outcomes[0].status, BatchStatus::Success));
    assert!(matches!(
        report.outcomes[1].status,
        BatchStatus::Skipped { .. }
    ));
    assert!(matches!(
        report.outcomes[2].status,
        BatchStatus::Failed { .. }
    ));
    assert!(report.outcomes[0].duration > Duration::ZERO);
    assert!(!report.outcomes[2].log.is_empty());
    assert!(
        report.outcomes[2].log.contains("$ git"),
        "executed command logged: {}",
        report.outcomes[2].log
    );

    let csv = report.to_csv();
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines[0], "仓库,操作,结果,耗时,错误摘要");
    assert_eq!(lines.len(), 4, "{csv}");
    assert!(lines[1].contains(",Pull(ff-only),success,"), "{csv}");
    assert!(lines[2].contains(",Pull(ff-only),skipped,"), "{csv}");
    assert!(lines[3].contains(",Pull(ff-only),failed,"), "{csv}");
    assert!(
        lines[3].contains("failed") || lines[3].contains("does not appear"),
        "{csv}"
    );

    // 修复失败仓库 origin 后只重试失败项：跳过/成功项不在重试报告中。
    git(
        &repo_fail,
        &["remote", "set-url", "origin", &file_url(&env.bare)],
    );
    let retried = engine.retry_failed(&report);
    assert_eq!(retried.outcomes.len(), 1);
    assert_eq!(retried.outcomes[0].repo, repo_fail);
    assert!(
        matches!(retried.outcomes[0].status, BatchStatus::Success),
        "{:?}",
        retried.outcomes[0]
    );
    assert_eq!(retried.summary.total, 1);
    assert_eq!(retried.summary.succeeded, 1);
    assert_eq!(retried.summary.failed, 0);
    assert_eq!(retried.summary.skipped, 0);
    assert_eq!(retried.to_csv().lines().count(), 2);

    // 二次重试（无失败项）产生空报告。
    let empty_retry = engine.retry_failed(&retried);
    assert!(empty_retry.outcomes.is_empty());
    assert_eq!(empty_retry.summary.total, 0);
}

#[test]
fn non_repo_precheck_failure_is_reported_in_dry_run_and_run() {
    let root = TempRoot::new("non-repo");
    let not_repo = root.join("plain-dir");
    std::fs::create_dir_all(&not_repo).unwrap();
    let engine = BatchEngine::new().unwrap();
    assert!(engine.precheck(&not_repo).is_err());
    let request = BatchRequest::new(Operation::Fetch, vec![&not_repo]);
    let dry = engine.dry_run(&request);
    assert!(dry.rows[0].precheck.is_none());
    assert!(dry.rows[0].error.is_some());
    assert!(matches!(
        dry.rows[0].decision,
        batch_engine::PrecheckDecision::Fail { .. }
    ));
    assert!(dry.rows[0].commands.is_empty());
    let report = engine.run(&request);
    assert!(matches!(
        report.outcomes[0].status,
        BatchStatus::Failed { .. }
    ));
    if let BatchStatus::Failed { error } = &report.outcomes[0].status {
        assert!(error.contains("precheck failed"), "{error}");
    }
}
