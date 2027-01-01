mod common;

use std::time::Duration;

use batch_engine::{
    BatchEngine, BatchRequest, BatchStatus, DirtyPolicy, InProgress, Operation, PrecheckDecision,
    PullStrategy, SYNC_STASH_MESSAGE_TEMPLATE, plan,
};
use git_engine::remote::{
    FetchOptions, GitRemote, PullOptions, PullStrategy as EnginePullStrategy, PushOptions,
};

use common::{
    TestRemote, commit_all, git, git_output, init_repo_with_commit, read_file, write_file,
};

fn argv(commands: &[batch_engine::GitCommand]) -> Vec<Vec<String>> {
    commands.iter().map(|c| c.argv.clone()).collect()
}

#[test]
fn operation_plans_are_exact_and_match_git_engine_remote_plans() {
    assert_eq!(
        argv(&Operation::Fetch.plan()),
        vec![vec!["git", "fetch", "--progress", "origin"]]
    );
    assert_eq!(
        argv(
            &Operation::Pull {
                strategy: PullStrategy::FfOnly
            }
            .plan()
        ),
        vec![vec![
            "git",
            "pull",
            "--progress",
            "--no-edit",
            "--ff-only",
            "origin"
        ]]
    );
    assert_eq!(
        argv(
            &Operation::Pull {
                strategy: PullStrategy::Rebase
            }
            .plan()
        ),
        vec![vec![
            "git",
            "pull",
            "--progress",
            "--no-edit",
            "--rebase",
            "origin"
        ]]
    );
    assert_eq!(
        argv(
            &Operation::Pull {
                strategy: PullStrategy::Merge
            }
            .plan()
        ),
        vec![vec![
            "git",
            "pull",
            "--progress",
            "--no-edit",
            "--no-rebase",
            "origin"
        ]]
    );
    let push = argv(
        &Operation::Push {
            force_with_lease: false,
        }
        .plan(),
    );
    assert_eq!(
        push,
        vec![vec!["git", "push", "--progress", "origin", "HEAD"]]
    );
    assert!(
        !push[0].iter().any(|a| a.starts_with("--force")),
        "default push must not force: {push:?}"
    );
    let lease = argv(
        &Operation::Push {
            force_with_lease: true,
        }
        .plan(),
    );
    assert_eq!(
        lease,
        vec![vec![
            "git",
            "push",
            "--progress",
            "--force-with-lease",
            "origin",
            "HEAD"
        ]]
    );
    assert!(!lease[0].iter().any(|a| a == "--force"));
    assert_eq!(
        argv(&Operation::Status.plan()),
        vec![vec![
            "git",
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=normal"
        ]]
    );
    assert_eq!(
        argv(&Operation::Stash.plan()),
        vec![vec![
            "git",
            "stash",
            "push",
            "--include-untracked",
            "--message",
            "bosk-batch-stash"
        ]]
    );
    // Sync（#52）：命名 stash push → pull --rebase → push（无 force）→ stash pop。
    let sync = argv(&Operation::Sync.plan());
    assert_eq!(
        sync,
        vec![
            vec![
                "git",
                "stash",
                "push",
                "-u",
                "-m",
                SYNC_STASH_MESSAGE_TEMPLATE
            ],
            vec![
                "git",
                "pull",
                "--progress",
                "--no-edit",
                "--rebase",
                "origin"
            ],
            vec!["git", "push", "--progress", "origin", "HEAD"],
            vec!["git", "stash", "pop"],
        ]
    );
    assert!(
        !sync.iter().flatten().any(|arg| arg.starts_with("--force")),
        "sync plan must never force: {sync:?}"
    );

    // 自由函数形式与 method 形式一致。
    assert_eq!(
        argv(&plan(&Operation::Fetch)),
        argv(&Operation::Fetch.plan())
    );

    // 与 git-engine::remote 的 plan_* 逐字同构（同配置同策略）。
    let root = common::TempRoot::new("plan-match");
    let repo = init_repo_with_commit(&root, "repo");
    let remote = GitRemote::open(&repo);
    assert_eq!(
        argv(&Operation::Fetch.plan())[0],
        remote.plan_fetch(&FetchOptions::default())
    );
    for (strategy, engine_strategy) in [
        (PullStrategy::FfOnly, EnginePullStrategy::FfOnly),
        (PullStrategy::Rebase, EnginePullStrategy::Rebase),
        (PullStrategy::Merge, EnginePullStrategy::Merge),
    ] {
        let ours = argv(&Operation::Pull { strategy }.plan())[0].clone();
        let theirs = remote.plan_pull(&PullOptions {
            strategy: engine_strategy,
            autostash: false,
            ..PullOptions::default()
        });
        assert_eq!(ours, theirs);
    }
    for force_with_lease in [false, true] {
        let ours = argv(&Operation::Push { force_with_lease }.plan())[0].clone();
        let theirs = remote.plan_push(&PushOptions {
            branch: "HEAD".into(),
            force_with_lease,
            ..PushOptions::default()
        });
        assert_eq!(ours, theirs);
    }

    // 批量三不之一：所有操作计划不含删除/prune/隐式 force 类命令。
    let all_ops = [
        Operation::Fetch,
        Operation::Pull {
            strategy: PullStrategy::FfOnly,
        },
        Operation::Pull {
            strategy: PullStrategy::Rebase,
        },
        Operation::Pull {
            strategy: PullStrategy::Merge,
        },
        Operation::Push {
            force_with_lease: false,
        },
        Operation::Push {
            force_with_lease: true,
        },
        Operation::Status,
        Operation::Stash,
        Operation::Sync,
    ];
    let forbidden = [
        "--prune",
        "--delete",
        "--force",
        "--force-if-includes",
        "drop",
        "clear",
        "clean",
        "reset",
        "rm",
        "-D",
    ];
    for op in &all_ops {
        for command in op.plan() {
            for arg in &command.argv {
                assert!(
                    !forbidden.contains(&arg.as_str()),
                    "forbidden arg {arg} in {op} plan: {:?}",
                    command.argv
                );
            }
        }
    }
}

#[test]
fn dry_run_lists_per_repo_commands_and_precheck_flags() {
    let env = TestRemote::new("dry-run");
    let repo_pull = env.clone_repo("repo-pull");
    let repo_push = env.clone_repo("repo-push");
    let repo_force = env.clone_repo("repo-force");
    let repo_dirty = env.clone_repo("repo-dirty");
    write_file(&repo_dirty, "shared.txt", "dirty edit\n");
    write_file(&repo_dirty, "new.txt", "untracked\n");

    let engine = BatchEngine::new().unwrap();
    let request = BatchRequest::from_tasks(vec![
        batch_engine::BatchTask::new(
            &repo_pull,
            Operation::Pull {
                strategy: PullStrategy::Rebase,
            },
        ),
        batch_engine::BatchTask::new(
            &repo_push,
            Operation::Push {
                force_with_lease: false,
            },
        ),
        batch_engine::BatchTask::new(
            &repo_force,
            Operation::Push {
                force_with_lease: true,
            },
        ),
        batch_engine::BatchTask::new(
            &repo_dirty,
            Operation::Pull {
                strategy: PullStrategy::FfOnly,
            },
        ),
    ]);
    let report = engine.dry_run(&request);
    assert_eq!(report.len(), 4);

    let pull = &report.rows[0];
    let precheck = pull.precheck.as_ref().expect("clean precheck");
    assert!(precheck.is_clean(), "{precheck:?}");
    assert_eq!(pull.decision, PrecheckDecision::Run);
    assert_eq!(
        argv(&pull.commands),
        vec![vec![
            "git",
            "pull",
            "--progress",
            "--no-edit",
            "--rebase",
            "origin"
        ]]
    );

    let push = &report.rows[1];
    assert_eq!(push.decision, PrecheckDecision::Run);
    assert!(
        !push.commands[0]
            .argv
            .iter()
            .any(|a| a.starts_with("--force"))
    );

    let force = &report.rows[2];
    assert_eq!(
        argv(&force.commands)[0],
        vec![
            "git",
            "push",
            "--progress",
            "--force-with-lease",
            "origin",
            "HEAD"
        ]
    );

    let dirty = &report.rows[3];
    let dirty_pre = dirty.precheck.as_ref().unwrap();
    assert!(dirty_pre.dirty);
    assert!(dirty_pre.modified);
    assert!(dirty_pre.untracked);
    assert!(matches!(dirty.decision, PrecheckDecision::Skip { .. }));
    if let PrecheckDecision::Skip { reason, .. } = &dirty.decision {
        assert!(reason.contains("dirty"), "{reason}");
        assert!(reason.contains("untracked=true"), "{reason}");
        assert!(reason.contains("modified=true"), "{reason}");
    }
    assert!(dirty.commands.is_empty(), "skipped row has no commands");
}

#[test]
fn precheck_classifier_covers_all_five_conditions_with_default_skip() {
    // 1) dirty（tracked 修改 + 未跟踪）
    let env_dirty = TestRemote::new("pre-dirty");
    let repo_dirty = env_dirty.clone_repo("dirty");
    write_file(&repo_dirty, "shared.txt", "modified\n");
    write_file(&repo_dirty, "untracked.txt", "new\n");

    // 2) detached HEAD
    let env_detached = TestRemote::new("pre-detached");
    let repo_detached = env_detached.clone_repo("detached");
    git(&repo_detached, &["checkout", "-q", "--detach", "HEAD"]);

    // 3) 进行中 rebase-merge（真实冲突中的 rebase）
    let env_rebase = TestRemote::new("pre-rebase");
    let repo_rebase = env_rebase.clone_repo("rebasing");
    git(&repo_rebase, &["checkout", "-q", "-b", "feature"]);
    write_file(&repo_rebase, "shared.txt", "local side\n");
    commit_all(&repo_rebase, "local side");
    env_rebase.upstream_commit("shared.txt", "upstream side\n", "upstream side");
    git(&repo_rebase, &["fetch", "-q", "origin"]);
    let rebase = git_output(&repo_rebase, &["rebase", "origin/main"]);
    assert!(!rebase.status.success(), "rebase should stop on conflict");
    assert!(repo_rebase.join(".git").join("rebase-merge").is_dir());

    // 4) 无 upstream
    let root_no_upstream = common::TempRoot::new("pre-no-upstream");
    let repo_no_upstream = init_repo_with_commit(&root_no_upstream, "no-upstream");

    // 5) submodule 脏（有 upstream，避免混入 no_upstream）
    let root_sub = common::TempRoot::new("pre-submodule");
    let subsrc = init_repo_with_commit(&root_sub, "subsrc");
    let repo_sub = init_repo_with_commit(&root_sub, "super");
    git(
        &repo_sub,
        &["submodule", "add", "-q", subsrc.to_str().unwrap(), "sm"],
    );
    commit_all(&repo_sub, "add submodule");
    let bare_sub = root_sub.join("remote.git");
    std::fs::create_dir_all(&bare_sub).unwrap();
    git(&bare_sub, &["init", "--bare", "-q", "-b", "main"]);
    git(
        &repo_sub,
        &["remote", "add", "origin", bare_sub.to_str().unwrap()],
    );
    git(&repo_sub, &["push", "-q", "-u", "origin", "main"]);
    write_file(&repo_sub.join("sm"), "s.txt", "dirty submodule\n");

    let engine = BatchEngine::new().unwrap();

    let pre_dirty = engine.precheck(&repo_dirty).unwrap();
    assert!(
        pre_dirty.dirty && pre_dirty.modified && pre_dirty.untracked,
        "{pre_dirty:?}"
    );
    assert!(!pre_dirty.detached_head && pre_dirty.in_progress.is_none() && !pre_dirty.no_upstream);
    assert!(!pre_dirty.submodule_dirty);

    let pre_detached = engine.precheck(&repo_detached).unwrap();
    assert!(pre_detached.detached_head, "{pre_detached:?}");
    assert!(pre_detached.branch.is_none());
    assert!(
        !pre_detached.no_upstream,
        "detached head is not double-reported as no_upstream"
    );
    assert!(!pre_detached.dirty && pre_detached.in_progress.is_none());

    let pre_rebase = engine.precheck(&repo_rebase).unwrap();
    assert_eq!(
        pre_rebase.in_progress,
        Some(InProgress::RebaseMerge),
        "{pre_rebase:?}"
    );
    // git 在 rebase 过程中把 HEAD 置于 detached；两项预检标记同时成立。
    assert!(pre_rebase.detached_head, "{pre_rebase:?}");

    let pre_no_upstream = engine.precheck(&repo_no_upstream).unwrap();
    assert!(pre_no_upstream.no_upstream, "{pre_no_upstream:?}");
    assert!(!pre_no_upstream.detached_head && !pre_no_upstream.dirty);
    assert!(pre_no_upstream.branch.is_some());

    let pre_sub = engine.precheck(&repo_sub).unwrap();
    assert!(pre_sub.submodule_dirty, "{pre_sub:?}");
    assert!(
        !pre_sub.dirty,
        "submodule-only dirt should be classified separately"
    );
    assert!(!pre_sub.no_upstream);

    // 同一批量 Pull 默认全部跳过并标注原因（不执行任何 pull）。
    let request = BatchRequest::new(
        Operation::Pull {
            strategy: PullStrategy::FfOnly,
        },
        vec![
            &repo_dirty,
            &repo_detached,
            &repo_rebase,
            &repo_no_upstream,
            &repo_sub,
        ],
    );
    let report = engine.run(&request);
    assert_eq!(report.outcomes.len(), 5);
    for outcome in &report.outcomes {
        assert!(
            matches!(outcome.status, BatchStatus::Skipped { .. }),
            "{outcome:?}"
        );
    }
    let reasons: Vec<&str> = report
        .outcomes
        .iter()
        .map(|o| match &o.status {
            BatchStatus::Skipped { reason } => reason.as_str(),
            _ => "",
        })
        .collect();
    assert!(reasons[0].contains("dirty"), "{}", reasons[0]);
    assert!(reasons[1].contains("detached_head"), "{}", reasons[1]);
    assert!(reasons[2].contains("in_progress"), "{}", reasons[2]);
    assert!(reasons[2].contains("rebase-merge"), "{}", reasons[2]);
    assert!(reasons[3].contains("no_upstream"), "{}", reasons[3]);
    assert!(reasons[4].contains("submodule_dirty"), "{}", reasons[4]);

    // 逐仓策略：dirty Fail 不执行但记为 Failed；其余仓库不受影响。
    let fail_request = BatchRequest::single(
        &repo_dirty,
        Operation::Pull {
            strategy: PullStrategy::FfOnly,
        },
        batch_engine::RepoPolicy::default().with_dirty(batch_engine::DirtyPolicy::Fail),
    );
    let fail_report = engine.run(&fail_request);
    assert!(
        matches!(fail_report.outcomes[0].status, BatchStatus::Failed { .. }),
        "{:?}",
        fail_report.outcomes[0]
    );
    if let BatchStatus::Failed { error } = &fail_report.outcomes[0].status {
        assert!(error.contains("dirty"), "{error}");
    }
    assert_eq!(
        git(&repo_dirty, &["status", "--porcelain"]).lines().count(),
        2
    );

    // 其他预检问题同样支持逐仓策略（no_upstream → Fail）。
    let no_upstream_fail = BatchRequest::single(
        &repo_no_upstream,
        Operation::Pull {
            strategy: PullStrategy::FfOnly,
        },
        batch_engine::RepoPolicy::default().with_no_upstream(batch_engine::IssuePolicy::Fail),
    );
    let no_upstream_report = engine.run(&no_upstream_fail);
    assert!(matches!(
        no_upstream_report.outcomes[0].status,
        BatchStatus::Failed { .. }
    ));
    if let BatchStatus::Failed { error } = &no_upstream_report.outcomes[0].status {
        assert!(error.contains("no_upstream"), "{error}");
    }
}

#[test]
fn per_repo_dirty_policy_autostash_restores_and_skip_others() {
    let env = TestRemote::new("dirty-policy");
    let repo_auto = env.clone_repo("auto");
    let repo_skip = env.clone_repo("skip");
    let repo_fail = env.clone_repo("fail");
    let upstream = env.upstream_commit("upstream.txt", "from upstream\n", "upstream change");
    for repo in [&repo_auto, &repo_skip, &repo_fail] {
        write_file(repo, "notes.txt", "local notes\n");
        write_file(repo, "shared.txt", "local shared edit\n");
    }

    let engine = BatchEngine::new().unwrap();
    let request = BatchRequest::new(
        Operation::Pull {
            strategy: PullStrategy::FfOnly,
        },
        vec![&repo_auto, &repo_skip, &repo_fail],
    )
    .with_dirty_policy(&repo_auto, DirtyPolicy::AutoStash)
    .with_dirty_policy(&repo_skip, DirtyPolicy::Skip)
    .with_dirty_policy(&repo_fail, DirtyPolicy::Fail);

    let dry = engine.dry_run(&request);
    assert!(matches!(
        dry.rows[0].decision,
        PrecheckDecision::RunWithAutoStash { .. }
    ));
    assert_eq!(dry.rows[0].commands.len(), 3);
    assert_eq!(
        dry.rows[0].commands[0].argv[1..4],
        ["stash", "push", "--include-untracked"]
    );
    assert_eq!(dry.rows[0].commands[1].argv[4], "--ff-only");
    assert_eq!(dry.rows[0].commands[2].argv[1..3], ["stash", "pop"]);

    let report = engine.run(&request);
    assert_eq!(report.outcomes.len(), 3);
    assert!(
        matches!(report.outcomes[0].status, BatchStatus::Success),
        "{:?}",
        report.outcomes[0]
    );
    assert!(
        matches!(report.outcomes[1].status, BatchStatus::Skipped { .. }),
        "{:?}",
        report.outcomes[1]
    );
    assert!(
        matches!(report.outcomes[2].status, BatchStatus::Failed { .. }),
        "{:?}",
        report.outcomes[2]
    );

    // AutoStash 仓库：pull 成功更新 HEAD，且本地改动/未跟踪文件恢复、stash 已弹回。
    assert_eq!(git(&repo_auto, &["rev-parse", "HEAD"]).trim(), upstream);
    assert_eq!(read_file(&repo_auto, "notes.txt"), "local notes\n");
    assert_eq!(read_file(&repo_auto, "shared.txt"), "local shared edit\n");
    assert_eq!(read_file(&repo_auto, "upstream.txt"), "from upstream\n");
    assert!(git(&repo_auto, &["stash", "list"]).trim().is_empty());

    // Skip / Fail 仓库没有被 pull：HEAD 仍在旧提交，改动原样保留。
    let old = git(&repo_skip, &["rev-parse", "HEAD"]).trim().to_string();
    assert_ne!(old, upstream);
    assert_eq!(read_file(&repo_skip, "notes.txt"), "local notes\n");
    assert_eq!(read_file(&repo_fail, "notes.txt"), "local notes\n");
}

#[test]
fn sync_dry_run_lists_commands_and_dirty_skips_by_default() {
    let env = TestRemote::new("sync-plan");
    let repo = env.clone_repo("repo");
    let engine = BatchEngine::new().unwrap();
    let request = BatchRequest::new(Operation::Sync, vec![&repo]);
    let dry = engine.dry_run(&request);
    assert_eq!(dry.rows.len(), 1);
    assert_eq!(dry.rows[0].decision, PrecheckDecision::Run);
    let planned = argv(&dry.rows[0].commands);
    assert_eq!(planned.len(), 4, "{planned:?}");
    assert_eq!(planned[0][1..4], ["stash", "push", "-u"]);
    assert_eq!(planned[0][4], "-m");
    assert!(planned[0][5].starts_with("autobak:"), "{planned:?}");
    assert_eq!(
        planned[1],
        [
            "git",
            "pull",
            "--progress",
            "--no-edit",
            "--rebase",
            "origin"
        ]
    );
    assert_eq!(planned[2], ["git", "push", "--progress", "origin", "HEAD"]);
    assert_eq!(planned[3], ["git", "stash", "pop"]);
    assert!(
        !planned
            .iter()
            .flatten()
            .any(|arg| arg.starts_with("--force"))
    );

    // 脏工作区默认策略：跳过并标注 dirty（不列出命令）。
    write_file(&repo, "shared.txt", "dirty\n");
    write_file(&repo, "new.txt", "untracked\n");
    let dry = engine.dry_run(&request);
    assert!(matches!(
        dry.rows[0].decision,
        PrecheckDecision::Skip { .. }
    ));
    assert!(dry.rows[0].commands.is_empty());
    if let PrecheckDecision::Skip { reason, issues } = &dry.rows[0].decision {
        assert!(reason.contains("dirty"), "{reason}");
        assert!(
            issues
                .iter()
                .any(|issue| matches!(issue, batch_engine::PrecheckIssue::Dirty { .. }))
        );
    }
    let report = engine.run(&request);
    assert!(
        matches!(&report.outcomes[0].status, BatchStatus::Skipped { reason } if reason.contains("dirty"))
    );
    assert_eq!(
        report.outcomes[0]
            .sync
            .as_ref()
            .map(|sync| sync.classification),
        Some(batch_engine::SyncClassification::SkippedDirty)
    );

    // 逐仓 AutoStash：预检决策可运行，dry-run 列出完整 Sync 命令序列。
    let auto = request.with_dirty_policy(&repo, DirtyPolicy::AutoStash);
    let dry = engine.dry_run(&auto);
    assert!(matches!(
        dry.rows[0].decision,
        PrecheckDecision::RunWithAutoStash { .. }
    ));
    assert_eq!(dry.rows[0].commands.len(), 4);
}

#[test]
fn default_concurrency_and_timeout_constants_are_in_plan_range() {
    let engine = BatchEngine::new().unwrap();
    assert!((4..=8).contains(&engine.max_concurrency()));
    assert_eq!(
        engine.max_concurrency(),
        batch_engine::DEFAULT_MAX_CONCURRENCY
    );
    assert_eq!(engine.event_window(), Duration::from_millis(33));
    assert_eq!(
        batch_engine::DEFAULT_COMMAND_TIMEOUT,
        Duration::from_secs(300)
    );
}
