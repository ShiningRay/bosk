//! 真实临时 git 仓库端到端测试：reflog 列表 / 单条详情 / 恢复到 reflog 条目、
//! 脏工作区保护、空/过期 reflog、无效 selector/oid 错误映射、argv 精确断言
//! （无 force、无 shell 拼接）与 index.lock 预检 / 重试。

mod common;

use std::fs;
use std::time::Duration;

use common::TestRepo;
use git_engine::{GitWriteEngine, Oid, WriteErrorKind, WriteOp};
use git_write::{
    GitCliWriteEngine, REFLOG_LIST_FORMAT, ReflogError, ResetMode, ResetToReflogOptions,
    RetryPolicy, reflog_list, reflog_list_argv, reflog_show, reset_to_reflog_argv,
    reset_to_reflog_entry, retry_on_lock,
};

fn engine_for(repo: &TestRepo) -> GitCliWriteEngine {
    GitCliWriteEngine::new(repo.path()).with_temp_dir(repo.tmp_dir())
}

fn init_repo() -> TestRepo {
    let repo = TestRepo::new_on_main();
    repo.commit_file("a.txt", "alpha\n", "A");
    repo
}

fn repo_with_two_commits() -> (TestRepo, String, String) {
    let repo = init_repo();
    let oid_a = repo.head();
    repo.write_file("a.txt", "beta\n");
    repo.commit_all("B");
    let oid_b = repo.head();
    (repo, oid_a, oid_b)
}

fn read_file(repo: &TestRepo, rel: &str) -> String {
    fs::read_to_string(repo.path().join(rel)).expect("read worktree file")
}

fn argv_with_repo(repo: &TestRepo, parts: &[&str]) -> Vec<String> {
    let mut argv = vec![
        "git".to_owned(),
        "-C".to_owned(),
        repo.path().to_string_lossy().into_owned(),
    ];
    argv.extend(parts.iter().map(|part| (*part).to_owned()));
    argv
}

fn assert_no_force_or_shell(argv: &[String]) {
    for banned in [
        "--force",
        "-f",
        "--force-with-lease",
        "--no-verify",
        "push",
        "sh",
        "cmd",
        "/C",
    ] {
        assert!(
            !argv.iter().any(|arg| arg == banned),
            "argv must not contain {banned}: {argv:?}"
        );
    }
}

#[test]
fn reflog_list_reports_commit_reset_checkout_entries_and_show() {
    let repo = TestRepo::new_on_main();
    let engine = engine_for(&repo);

    let oid_a = repo.commit_file("a.txt", "alpha\n", "commit A");
    let oid_a = oid_a.to_string();
    repo.write_file("a.txt", "beta\n");
    repo.git(&[
        "commit",
        "-q",
        "-am",
        "commit B",
        "--author",
        "Alice <alice@example.com>",
    ]);
    let oid_b = repo.head();
    repo.write_file("a.txt", "gamma\n");
    repo.write_file("c.txt", "c\n");
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-q", "-m", "commit C"]);
    let oid_c = repo.head();

    // 真实 reset 产生 reset reflog 记录。
    repo.git(&["reset", "-q", "--hard", &oid_b]);
    // 新建并切到 feature 分支（HEAD reflog 记录 checkout；feature reflog 记录 branch）。
    repo.git(&["switch", "-q", "-c", "feature"]);
    repo.write_file("d.txt", "d\n");
    repo.git(&["add", "d.txt"]);
    repo.git(&["commit", "-q", "-m", "commit D"]);
    let oid_d = repo.head();

    let entries = engine.reflog_list(None).expect("reflog list HEAD");
    let expected_new = [
        oid_d.as_str(),
        oid_b.as_str(),
        oid_b.as_str(),
        oid_c.as_str(),
        oid_b.as_str(),
        oid_a.as_str(),
    ];
    let expected_old = [
        oid_b.as_str(),
        oid_b.as_str(),
        oid_c.as_str(),
        oid_b.as_str(),
        oid_a.as_str(),
        "0000000000000000000000000000000000000000",
    ];
    let expected_actions = ["commit", "checkout", "reset", "commit", "commit", "commit"];
    assert_eq!(entries.len(), expected_new.len());
    for (index, entry) in entries.iter().enumerate() {
        assert_eq!(entry.selector, format!("HEAD@{{{index}}}"));
        assert_eq!(entry.index, index);
        assert_eq!(entry.refname, "HEAD");
        assert_eq!(
            entry.new_oid, expected_new[index],
            "new oid mismatch at HEAD@{{{index}}}"
        );
        assert_eq!(
            entry.old_oid, expected_old[index],
            "old oid mismatch at HEAD@{{{index}}}"
        );
        assert_eq!(
            entry.action, expected_actions[index],
            "action mismatch at HEAD@{{{index}}}"
        );
        assert_eq!(
            entry.new_oid,
            repo.git(&["rev-parse", &format!("HEAD@{{{index}}}")])
                .trim(),
            "new oid must match git rev-parse at HEAD@{{{index}}}"
        );
        assert_eq!(entry.reflog_name, "Bosk Tester");
        assert_eq!(entry.reflog_email, "tester@example.com");
        assert_eq!(entry.committer_name, "Bosk Tester");
        assert_eq!(entry.committer_email, "tester@example.com");
        assert!(entry.author_time > 1_600_000_000, "author time");
        assert!(entry.committer_time > 1_600_000_000, "committer time");
        assert!(!entry.selector.is_empty());
    }

    // 最新一条：commit D。
    assert_eq!(entries[0].message, "commit: commit D");
    assert_eq!(entries[0].subject, "commit D");
    assert_eq!(entries[0].author_name, "Bosk Tester");
    assert!(entries[0].moves_ref());

    // checkout：old == new（同一提交换分支）。
    assert_eq!(entries[1].message, "checkout: moving from main to feature");
    assert_eq!(entries[1].subject, "commit B");
    assert!(!entries[1].moves_ref());

    // reset：C -> B。
    assert!(
        entries[2].message.contains(&oid_b),
        "reset reflog message should name target oid, got {:?}",
        entries[2].message
    );
    assert!(entries[2].message.starts_with("reset: moving to "));
    assert_eq!(entries[2].subject, "commit B");

    // commit C / B / A。
    assert_eq!(entries[3].message, "commit: commit C");
    assert_eq!(entries[3].subject, "commit C");
    assert_eq!(entries[4].message, "commit: commit B");
    assert_eq!(entries[4].subject, "commit B");
    // commit B 使用独立 author（Alice），committer 仍是测试配置身份。
    assert_eq!(entries[4].author_name, "Alice");
    assert_eq!(entries[4].author_email, "alice@example.com");
    assert_eq!(entries[4].committer_name, "Bosk Tester");
    assert_eq!(entries[4].committer_email, "tester@example.com");
    assert_eq!(entries[5].message, "commit (initial): commit A");
    assert_eq!(entries[5].subject, "commit A");

    // 单条详情：与列表同位置条目完全一致（含 old_oid）。
    assert_eq!(reflog_show(repo.path(), "HEAD@{2}").unwrap(), entries[2]);
    assert_eq!(engine.reflog_show("HEAD@{0}").unwrap(), entries[0]);
    assert_eq!(reflog_show(repo.path(), "@{1}").unwrap(), entries[1]);

    // 显式分支 refname：feature 有自己的 reflog（branch 创建 + commit D）。
    let feature = engine
        .reflog_list(Some("feature"))
        .expect("reflog list feature");
    assert_eq!(feature.len(), 2);
    assert_eq!(feature[0].selector, "feature@{0}");
    assert_eq!(feature[0].index, 0);
    assert_eq!(feature[0].refname, "feature");
    assert_eq!(feature[0].new_oid, oid_d);
    assert_eq!(feature[0].old_oid, oid_b);
    assert_eq!(feature[0].action, "commit");
    assert_eq!(feature[0].message, "commit: commit D");
    assert_eq!(feature[0].subject, "commit D");
    assert_eq!(feature[1].selector, "feature@{1}");
    assert_eq!(feature[1].index, 1);
    assert_eq!(feature[1].new_oid, oid_b);
    assert_eq!(
        feature[1].old_oid,
        "0000000000000000000000000000000000000000"
    );
    assert_eq!(feature[1].action, "branch");
    assert_eq!(feature[1].message, "branch: Created from HEAD");
    assert_eq!(feature[1].subject, "commit B");
    assert_eq!(reflog_show(repo.path(), "feature@{1}").unwrap(), feature[1]);

    // 完整 refname 保留在 selector 前缀中（%gD 语义）。
    let full_ref = engine
        .reflog_list(Some("refs/heads/feature"))
        .expect("reflog list refs/heads/feature");
    assert_eq!(full_ref.len(), 2);
    assert_eq!(full_ref[0].selector, "refs/heads/feature@{0}");
    assert_eq!(full_ref[0].new_oid, oid_d);
    assert_eq!(full_ref[0].old_oid, oid_b);
    assert_eq!(full_ref[1].selector, "refs/heads/feature@{1}");
    assert_eq!(
        full_ref[1].old_oid,
        "0000000000000000000000000000000000000000"
    );
}

#[test]
fn reset_to_reflog_entry_restores_head_and_worktree_end_to_end() {
    let repo = TestRepo::new_on_main();
    let engine = engine_for(&repo);

    let oid_a = repo.commit_file("a.txt", "alpha\n", "A").to_string();
    repo.write_file("a.txt", "beta\n");
    repo.write_file("b.txt", "b-only-in-b\n");
    repo.commit_all("B");
    let oid_b = repo.head();
    repo.write_file("a.txt", "gamma\n");
    repo.write_file("c.txt", "c-only-in-c\n");
    repo.commit_all("C");
    let oid_c = repo.head();

    assert_eq!(read_file(&repo, "a.txt"), "gamma\n");
    assert!(repo.path().join("b.txt").exists());
    assert!(repo.path().join("c.txt").exists());
    assert_eq!(repo.status_porcelain(), "");

    let entries = engine.reflog_list(None).expect("reflog list");
    assert_eq!(entries.len(), 3);
    let target_selector = entries[1].selector.clone();
    assert_eq!(target_selector, "HEAD@{1}");
    assert_eq!(entries[1].new_oid, oid_b);
    assert_eq!(entries[1].action, "commit");

    // 端到端：reset 到 HEAD@{1}（commit B）→ HEAD 与工作区文件回到 B。
    let outcome = engine
        .reset_to_reflog_entry(&target_selector, ResetToReflogOptions::default())
        .expect("reset to HEAD@{1}");
    assert_eq!(outcome.previous_head.as_deref(), Some(oid_c.as_str()));
    assert_eq!(outcome.head, oid_b);
    assert_eq!(outcome.target_oid, oid_b);
    assert_eq!(outcome.mode, ResetMode::Hard);
    assert!(
        outcome.stdout.contains("HEAD is now at"),
        "git reset stdout expected, got {:?}",
        outcome.stdout
    );

    assert_eq!(repo.head(), oid_b);
    assert_eq!(read_file(&repo, "a.txt"), "beta\n");
    assert_eq!(read_file(&repo, "b.txt"), "b-only-in-b\n");
    assert!(
        !repo.path().join("c.txt").exists(),
        "file added in C must be removed when resetting to B"
    );
    assert_eq!(repo.status_porcelain(), "");

    // reset 本身也写入 reflog（HEAD@{0} = reset: C -> B），并可继续列出。
    let after_reset = engine.reflog_list(None).expect("reflog list after reset");
    assert_eq!(after_reset.len(), 4);
    assert_eq!(after_reset[0].selector, "HEAD@{0}");
    assert_eq!(after_reset[0].action, "reset");
    assert_eq!(after_reset[0].old_oid, oid_c);
    assert_eq!(after_reset[0].new_oid, oid_b);
    assert!(
        after_reset[0].message.contains(&oid_b),
        "reset reflog should record resolved target oid, got {:?}",
        after_reset[0].message
    );
    assert_eq!(after_reset[1].selector, "HEAD@{1}");
    assert_eq!(after_reset[1].new_oid, oid_c);
    assert_eq!(after_reset[1].old_oid, oid_b);
    assert_eq!(after_reset[1].action, "commit");
    assert_eq!(after_reset[2].selector, "HEAD@{2}");
    assert_eq!(after_reset[2].new_oid, oid_b);
    assert_eq!(after_reset[2].old_oid, oid_a);
    assert_eq!(after_reset[2].action, "commit");

    // 按 oid 恢复到 C：工作区重新出现 c.txt / gamma。
    let outcome_c = engine
        .reset_to_reflog_entry(&oid_c, ResetToReflogOptions::default())
        .expect("reset to C oid");
    assert_eq!(outcome_c.previous_head.as_deref(), Some(oid_b.as_str()));
    assert_eq!(outcome_c.head, oid_c);
    assert_eq!(outcome_c.target_oid, oid_c);
    assert_eq!(repo.head(), oid_c);
    assert_eq!(read_file(&repo, "a.txt"), "gamma\n");
    assert_eq!(read_file(&repo, "c.txt"), "c-only-in-c\n");
    assert_eq!(repo.status_porcelain(), "");

    // 按 oid 恢复到 A：B/C 新增文件消失，a.txt 回到 alpha。
    let outcome_a = reset_to_reflog_entry(
        repo.path(),
        &oid_a,
        ResetToReflogOptions::default().with_mode(ResetMode::Hard),
    )
    .expect("reset to A oid");
    assert_eq!(outcome_a.previous_head.as_deref(), Some(oid_c.as_str()));
    assert_eq!(outcome_a.head, oid_a);
    assert_eq!(outcome_a.target_oid, oid_a);
    assert_eq!(repo.head(), oid_a);
    assert_eq!(read_file(&repo, "a.txt"), "alpha\n");
    assert!(!repo.path().join("b.txt").exists());
    assert!(!repo.path().join("c.txt").exists());
    assert_eq!(repo.status_porcelain(), "");
}

#[test]
fn reset_modes_soft_and_mixed_are_explicit_in_argv_and_behavior() {
    let (repo, oid_a, oid_b) = repo_with_two_commits();
    let engine = engine_for(&repo);
    assert_eq!(read_file(&repo, "a.txt"), "beta\n");

    // --mixed：HEAD 与 index 回到 A，工作区文件保持 beta（变成 unstaged 修改）。
    let mixed = engine
        .reset_to_reflog_entry(
            &oid_a,
            ResetToReflogOptions::default().with_mode(ResetMode::Mixed),
        )
        .expect("mixed reset to A");
    assert_eq!(mixed.head, oid_a);
    assert_eq!(mixed.target_oid, oid_a);
    assert_eq!(mixed.mode, ResetMode::Mixed);
    assert_eq!(repo.head(), oid_a);
    assert_eq!(read_file(&repo, "a.txt"), "beta\n");
    assert_eq!(repo.status_porcelain(), " M a.txt\n");

    // --hard（显式 allow_dirty）清掉工作区改动，恢复到 A 的 alpha。
    let hard = engine
        .reset_to_reflog_entry(
            &oid_a,
            ResetToReflogOptions::default()
                .with_mode(ResetMode::Hard)
                .with_allow_dirty(true),
        )
        .expect("hard reset to A");
    assert_eq!(hard.head, oid_a);
    assert_eq!(read_file(&repo, "a.txt"), "alpha\n");
    assert_eq!(repo.status_porcelain(), "");

    // --soft：只移动 HEAD 到 B，index/worktree 保持 A 的树（相对 B 为 staged 修改）。
    let soft = engine
        .reset_to_reflog_entry(
            &oid_b,
            ResetToReflogOptions::default().with_mode(ResetMode::Soft),
        )
        .expect("soft reset to B");
    assert_eq!(soft.previous_head.as_deref(), Some(oid_a.as_str()));
    assert_eq!(soft.head, oid_b);
    assert_eq!(soft.mode, ResetMode::Soft);
    assert_eq!(repo.head(), oid_b);
    assert_eq!(read_file(&repo, "a.txt"), "alpha\n");
    assert_eq!(repo.status_porcelain(), "M  a.txt\n");
}

#[test]
fn dirty_worktree_blocks_reset_until_allow_dirty_is_explicit() {
    // 1) unstaged 修改。
    {
        let (repo, oid_a, oid_b) = repo_with_two_commits();
        let engine = engine_for(&repo);
        let before = engine.reflog_list(None).unwrap();
        repo.write_file("a.txt", "unstaged-dirty\n");

        let error = engine
            .reset_to_reflog_entry(&oid_a, ResetToReflogOptions::default())
            .expect_err("dirty unstaged worktree must be rejected");
        assert!(matches!(error, ReflogError::DirtyWorktree { .. }));
        assert_eq!(error.kind(), WriteErrorKind::Precondition);
        let status = error.dirty_status().expect("dirty status").to_owned();
        assert!(status.contains("a.txt"), "status: {status:?}");
        let write_error = error.to_write_error();
        assert_eq!(write_error.kind, WriteErrorKind::Precondition);
        assert!(write_error.message.contains("allow_dirty=true"));
        assert_eq!(repo.head(), oid_b);
        assert_eq!(read_file(&repo, "a.txt"), "unstaged-dirty\n");
        assert_eq!(engine.reflog_list(None).unwrap(), before);
    }

    // 2) staged 修改。
    {
        let (repo, oid_a, oid_b) = repo_with_two_commits();
        let engine = engine_for(&repo);
        repo.write_file("a.txt", "staged-dirty\n");
        repo.git(&["add", "a.txt"]);

        let error = engine
            .reset_to_reflog_entry(&oid_a, ResetToReflogOptions::default())
            .expect_err("dirty staged worktree must be rejected");
        assert!(matches!(error, ReflogError::DirtyWorktree { .. }));
        assert_eq!(error.kind(), WriteErrorKind::Precondition);
        assert_eq!(error.dirty_status(), Some("M  a.txt\n"));
        assert_eq!(repo.head(), oid_b);
        assert_eq!(read_file(&repo, "a.txt"), "staged-dirty\n");
        assert_eq!(
            repo.git(&["diff", "--cached", "--name-only"]).trim(),
            "a.txt"
        );
    }

    // 3) untracked 文件。
    {
        let (repo, oid_a, oid_b) = repo_with_two_commits();
        let engine = engine_for(&repo);
        repo.write_file("untracked.txt", "u\n");

        let error = engine
            .reset_to_reflog_entry(&oid_a, ResetToReflogOptions::default())
            .expect_err("untracked file must be treated as dirty");
        assert!(matches!(error, ReflogError::DirtyWorktree { .. }));
        assert_eq!(error.kind(), WriteErrorKind::Precondition);
        assert_eq!(error.dirty_status(), Some("?? untracked.txt\n"));
        assert_eq!(repo.head(), oid_b);
        assert_eq!(read_file(&repo, "a.txt"), "beta\n");
        assert_eq!(read_file(&repo, "untracked.txt"), "u\n");
    }

    // 4) --soft / --mixed 同样默认要求干净工作区（保持一致的安全策略）。
    {
        let (repo, oid_a, oid_b) = repo_with_two_commits();
        let engine = engine_for(&repo);
        repo.write_file("a.txt", "dirty-for-soft\n");
        for mode in [ResetMode::Soft, ResetMode::Mixed] {
            let error = engine
                .reset_to_reflog_entry(&oid_a, ResetToReflogOptions::default().with_mode(mode))
                .expect_err("dirty worktree rejected for all modes by default");
            assert!(matches!(error, ReflogError::DirtyWorktree { .. }));
            assert_eq!(error.kind(), WriteErrorKind::Precondition);
            assert_eq!(repo.head(), oid_b);
            assert_eq!(read_file(&repo, "a.txt"), "dirty-for-soft\n");
        }
    }

    // 5) allow_dirty = true 才放行 --hard：跟踪改动丢弃，未跟踪文件保留。
    {
        let (repo, oid_a, oid_b) = repo_with_two_commits();
        let engine = engine_for(&repo);
        repo.write_file("a.txt", "dirty-discard-me\n");
        repo.write_file("untracked.txt", "u\n");

        let outcome = engine
            .reset_to_reflog_entry(
                &oid_a,
                ResetToReflogOptions::default().with_allow_dirty(true),
            )
            .expect("allow_dirty hard reset");
        assert_eq!(outcome.previous_head.as_deref(), Some(oid_b.as_str()));
        assert_eq!(outcome.head, oid_a);
        assert_eq!(repo.head(), oid_a);
        assert_eq!(read_file(&repo, "a.txt"), "alpha\n");
        assert_eq!(read_file(&repo, "untracked.txt"), "u\n");
        assert_eq!(repo.status_porcelain(), "?? untracked.txt\n");
    }
}

#[test]
fn hard_reset_with_allow_dirty_overwrites_colliding_untracked_file() {
    let repo = TestRepo::new_on_main();
    let engine = engine_for(&repo);
    let oid_a = repo.commit_file("a.txt", "alpha\n", "A").to_string();
    repo.write_file("b.txt", "tracked b\n");
    repo.commit_all("B");
    let oid_b = repo.head();

    // 先回到 A（干净），再放置与目标树 B 冲突的未跟踪 b.txt。
    engine
        .reset_to_reflog_entry(&oid_a, ResetToReflogOptions::default())
        .expect("reset to A");
    assert!(!repo.path().join("b.txt").exists());
    repo.write_file("b.txt", "untracked b\n");

    // 实测 git 2.55 `reset --hard` 会覆盖与目标树冲突的未跟踪文件（所以默认
    // 必须用 DirtyWorktree 拦截；只有 allow_dirty=true 才放行，且确实覆盖）。
    let outcome = engine
        .reset_to_reflog_entry(
            &oid_b,
            ResetToReflogOptions::default().with_allow_dirty(true),
        )
        .expect("allow_dirty hard reset follows git reset --hard semantics");
    assert_eq!(outcome.head, oid_b);
    assert_eq!(repo.head(), oid_b);
    assert_eq!(read_file(&repo, "b.txt"), "tracked b\n");
    assert_eq!(repo.status_porcelain(), "");
}

#[test]
fn empty_expired_reflog_and_invalid_inputs_map_to_precondition() {
    // 未出生分支（无提交）：HEAD 无 reflog → RefNotFound，reflog_show → InvalidSelector。
    let repo = TestRepo::new_on_main();
    let empty = reflog_list(repo.path(), None).expect_err("unborn HEAD has no reflog");
    assert!(matches!(empty, ReflogError::RefNotFound { .. }));
    assert_eq!(empty.kind(), WriteErrorKind::Precondition);
    let write_error = empty.to_write_error();
    assert!(
        write_error.message.contains("HEAD"),
        "{:?}",
        write_error.message
    );

    let show = reflog_show(repo.path(), "HEAD@{0}").expect_err("no entry in unborn repo");
    assert!(matches!(show, ReflogError::InvalidSelector { .. }));
    assert_eq!(show.kind(), WriteErrorKind::Precondition);

    // 有提交后 normal list 成功；未知分支 → RefNotFound。
    let _oid_a = repo.commit_file("a.txt", "alpha\n", "A");
    assert_eq!(engine_for(&repo).reflog_list(None).unwrap().len(), 1);
    let missing_ref = reflog_list(repo.path(), Some("no-such-branch")).expect_err("unknown ref");
    assert!(matches!(missing_ref, ReflogError::RefNotFound { .. }));
    assert_eq!(missing_ref.kind(), WriteErrorKind::Precondition);
    assert!(
        missing_ref
            .to_write_error()
            .message
            .contains("no-such-branch")
    );

    // 参数校验：空 / 空白 / 前导 '-'（防选项注入）/ NUL 在 spawn 前拒绝。
    for bad_ref in ["", "   ", "-x", "--all", "HEAD\0evil"] {
        let error = reflog_list(repo.path(), Some(bad_ref)).expect_err("bad refname rejected");
        assert_eq!(
            error.kind(),
            WriteErrorKind::Precondition,
            "bad ref {bad_ref:?}"
        );
        assert!(matches!(error, ReflogError::Failed { .. }));
    }

    // 无效 selector：格式错误、越界、未知引用。
    for bad_selector in [
        "HEAD",
        "HEAD@{99}",
        "HEAD@{-1}",
        "HEAD@{x}",
        "HEAD@{0",
        "nope@{0}",
        "",
        "-x",
        "HEAD\0evil",
    ] {
        let error = reflog_show(repo.path(), bad_selector).expect_err("bad selector rejected");
        assert!(
            matches!(error, ReflogError::InvalidSelector { .. }),
            "bad selector {bad_selector:?} gave {error:?}"
        );
        assert_eq!(error.kind(), WriteErrorKind::Precondition);
        assert_eq!(error.to_write_error().kind, WriteErrorKind::Precondition);
    }

    // 过期空 reflog：git 退出 0 且无输出 → Ok(empty)，show / reset 明确报错。
    repo.git(&["reflog", "expire", "--expire=now", "--all"]);
    assert!(reflog_list(repo.path(), None).unwrap().is_empty());
    assert!(reflog_list(repo.path(), Some("main")).unwrap().is_empty());

    let expired_show =
        reflog_show(repo.path(), "HEAD@{0}").expect_err("expired reflog has no entries");
    assert!(matches!(expired_show, ReflogError::InvalidSelector { .. }));
    assert_eq!(expired_show.kind(), WriteErrorKind::Precondition);

    let head_before = repo.head();
    for bad_target in [
        "HEAD@{0}",
        "deadbeef",
        "1111111111111111111111111111111111111111",
        "",
        "   ",
        "-f",
        "--hard",
        "HEAD\0evil",
    ] {
        let error = reset_to_reflog_entry(repo.path(), bad_target, ResetToReflogOptions::default())
            .expect_err("bad reset target rejected");
        assert_eq!(
            error.kind(),
            WriteErrorKind::Precondition,
            "bad target {bad_target:?} gave {error:?}"
        );
        assert_eq!(repo.head(), head_before);
    }
    assert_eq!(read_file(&repo, "a.txt"), "alpha\n");
    assert_eq!(repo.status_porcelain(), "");
}

#[test]
fn reset_with_invalid_selector_or_oid_on_populated_reflog_is_precondition() {
    let (repo, oid_a, oid_b) = repo_with_two_commits();
    let engine = engine_for(&repo);
    let before = engine.reflog_list(None).unwrap();

    for bad_target in [
        "HEAD@{99}",
        "main@{99}",
        "no-such-ref@{0}",
        "0000000000000000000000000000000000000000",
        "not-a-revision",
    ] {
        let error = engine
            .reset_to_reflog_entry(bad_target, ResetToReflogOptions::default())
            .expect_err("invalid target rejected");
        assert!(
            matches!(error, ReflogError::InvalidSelector { .. }),
            "target {bad_target:?} gave {error:?}"
        );
        assert_eq!(error.kind(), WriteErrorKind::Precondition);
        assert!(
            error.to_write_error().message.contains(bad_target),
            "message should name invalid target: {:?}",
            error.to_write_error().message
        );
    }
    // 拒绝后仓库完全未变（HEAD、工作区、reflog 条目）。
    assert_eq!(repo.head(), oid_b);
    assert_eq!(read_file(&repo, "a.txt"), "beta\n");
    assert_eq!(engine.reflog_list(None).unwrap(), before);
    // 合法 oid 仍然可用（证明上述失败不是 fixture 坏掉）。
    let outcome = engine
        .reset_to_reflog_entry(&oid_a, ResetToReflogOptions::default())
        .expect("valid oid reset still works");
    assert_eq!(outcome.head, oid_a);
}

#[test]
fn argv_plan_is_exact_and_never_uses_shell_or_force() {
    let (repo, oid_a, oid_b) = repo_with_two_commits();
    let engine = engine_for(&repo);

    let list_argv = reflog_list_argv(repo.path(), None);
    assert_eq!(
        list_argv,
        argv_with_repo(
            &repo,
            &[
                "reflog",
                "show",
                "HEAD",
                &format!("--format={REFLOG_LIST_FORMAT}"),
            ]
        )
    );
    assert_eq!(engine.reflog_list_argv(None), list_argv);
    assert_no_force_or_shell(&list_argv);

    let explicit_list_argv = reflog_list_argv(repo.path(), Some("feature"));
    assert_eq!(
        explicit_list_argv,
        argv_with_repo(
            &repo,
            &[
                "reflog",
                "show",
                "feature",
                &format!("--format={REFLOG_LIST_FORMAT}"),
            ]
        )
    );
    assert_eq!(engine.reflog_list_argv(Some("feature")), explicit_list_argv);
    assert_no_force_or_shell(&explicit_list_argv);

    let hard_argv = reset_to_reflog_argv(repo.path(), &oid_b, ResetMode::Hard);
    assert_eq!(
        hard_argv,
        argv_with_repo(&repo, &["reset", "--hard", &oid_b])
    );
    assert_eq!(
        engine.reset_to_reflog_argv(&oid_b, ResetMode::Hard),
        hard_argv
    );
    assert_no_force_or_shell(&hard_argv);

    let mixed_argv = reset_to_reflog_argv(repo.path(), &oid_a, ResetMode::Mixed);
    assert_eq!(
        mixed_argv,
        argv_with_repo(&repo, &["reset", "--mixed", &oid_a])
    );
    assert_no_force_or_shell(&mixed_argv);

    let soft_argv = reset_to_reflog_argv(repo.path(), &oid_a, ResetMode::Soft);
    assert_eq!(
        soft_argv,
        argv_with_repo(&repo, &["reset", "--soft", &oid_a])
    );
    assert_no_force_or_shell(&soft_argv);

    // 恶意 selector 永远是单个 argv 元素，不经 shell 执行。
    let malicious = "HEAD; touch pwned";
    let malicious_reset_argv = reset_to_reflog_argv(repo.path(), malicious, ResetMode::Hard);
    assert_eq!(
        malicious_reset_argv,
        argv_with_repo(&repo, &["reset", "--hard", malicious])
    );
    assert_eq!(malicious_reset_argv.len(), 6);
    assert_eq!(malicious_reset_argv[5], malicious);
    assert_no_force_or_shell(&malicious_reset_argv);

    let malicious_list_argv = reflog_list_argv(repo.path(), Some(malicious));
    assert_eq!(malicious_list_argv.len(), 7);
    assert_eq!(malicious_list_argv[5], malicious);

    // 实际 API 调用：恶意目标与 ref 均被拒绝，且没有生成 pwned 文件。
    let head_before = repo.head();
    let error = engine
        .reset_to_reflog_entry(malicious, ResetToReflogOptions::default())
        .expect_err("malicious selector rejected");
    assert_eq!(error.kind(), WriteErrorKind::Precondition);
    let error = engine
        .reflog_list(Some(malicious))
        .expect_err("malicious refname rejected");
    assert_eq!(error.kind(), WriteErrorKind::Precondition);
    assert_eq!(repo.head(), head_before);
    assert_eq!(read_file(&repo, "a.txt"), "beta\n");
    assert!(!repo.path().join("pwned").exists());
    assert!(!repo.root().join("pwned").exists());
    assert_eq!(repo.status_porcelain(), "");
}

#[test]
fn reset_preflights_index_lock_and_works_with_retry_on_lock() {
    let (repo, oid_a, oid_b) = repo_with_two_commits();
    let engine = engine_for(&repo);
    let lock_path = repo.path().join(".git").join("index.lock");
    fs::write(&lock_path, "stale lock").expect("create index.lock");

    let error = engine
        .reset_to_reflog_entry(&oid_a, ResetToReflogOptions::default())
        .expect_err("index.lock must block reset");
    assert!(matches!(error, ReflogError::Failed { .. }));
    assert_eq!(error.kind(), WriteErrorKind::LockConflict);
    let write_error = error.to_write_error();
    assert!(write_error.lock_conflict);
    assert!(
        write_error.message.contains("index.lock"),
        "message should include lock path: {:?}",
        write_error.message
    );
    assert!(
        write_error
            .message
            .contains("never deletes index.lock automatically")
    );
    assert!(lock_path.exists(), "preflight must not delete index.lock");
    assert_eq!(repo.head(), oid_b);
    assert_eq!(read_file(&repo, "a.txt"), "beta\n");

    // retry_on_lock 仅对 LockConflict 重试；锁一直存在时尝试耗尽并保留锁。
    let retry_error = retry_on_lock(
        || engine.reset_to_reflog_entry(&oid_a, ResetToReflogOptions::default()),
        RetryPolicy::new(2, Duration::ZERO),
    )
    .expect_err("lock still held");
    assert_eq!(retry_error.kind(), WriteErrorKind::LockConflict);
    assert!(
        retry_error
            .to_write_error()
            .message
            .contains("retry exhausted after 2 attempt(s)"),
        "got {:?}",
        retry_error.to_write_error().message
    );
    assert!(lock_path.exists());
    assert_eq!(repo.head(), oid_b);

    // 显式移除锁后 reset 成功。
    fs::remove_file(&lock_path).expect("remove index.lock");
    let outcome = engine
        .reset_to_reflog_entry(&oid_a, ResetToReflogOptions::default())
        .expect("reset succeeds after lock removed");
    assert_eq!(outcome.head, oid_a);
    assert_eq!(repo.head(), oid_a);
    assert_eq!(read_file(&repo, "a.txt"), "alpha\n");
    assert_eq!(repo.status_porcelain(), "");
}

#[test]
fn engine_adapters_and_write_op_plan_are_untouched() {
    // WriteOp 没有 Reflog 变体（不改 git-engine）；确认已有 plan() 形状不受影响。
    let (repo, oid_a, _oid_b) = repo_with_two_commits();
    let engine = engine_for(&repo);
    let plan = engine.plan(&WriteOp::CreateBranch {
        name: "reflog-check".to_owned(),
        start: Some(Oid::from_hex(&oid_a).expect("oid")),
    });
    assert_eq!(
        plan,
        vec![argv_with_repo(&repo, &["branch", "reflog-check", &oid_a])]
    );
}
