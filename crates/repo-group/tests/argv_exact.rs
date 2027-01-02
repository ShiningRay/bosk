//! argv 精确断言：`--` 分隔、无 shell 拼接、无 force、参数校验在 spawn 前拒绝。

mod common;

use std::path::Path;

use common::{TestEnv, native_text};
use repo_group::{
    GitExecutor, GitOptions, GroupError, RepoGroupLock, SubmoduleManager, SubmoduleUpdateOptions,
    WorktreeAddOptions, WorktreeManager,
};

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

fn assert_no_force_or_shell(argv: &[String]) {
    for forbidden in [
        "--force",
        "-f",
        "--no-verify",
        "--force-with-lease",
        "sh",
        "bash",
        "cmd",
        "cmd.exe",
        "&&",
        "||",
        "|",
        ";",
    ] {
        assert!(
            !argv.iter().any(|arg| arg == forbidden),
            "argv must not contain {forbidden:?}: {argv:?}"
        );
    }
    assert!(
        !argv.iter().any(|arg| arg.starts_with("--force")),
        "argv must not contain force variants: {argv:?}"
    );
}

#[test]
fn submodule_argv_is_exact_and_separated_with_double_dash() {
    let env = TestEnv::new();
    let repo = env.init_repo("repo");
    let repo_text = native_text(&repo);
    let lock = RepoGroupLock::new();
    let manager = SubmoduleManager::with_executor(
        repo.clone(),
        GitExecutor::with_lock(lock.clone(), GitOptions::new()),
    );

    assert_eq!(
        manager.status_argv(),
        args(&["git", "-C", &repo_text, "submodule", "status", "--"])
    );
    assert_eq!(
        manager.init_argv(&["sub".into()]).unwrap(),
        args(&["git", "-C", &repo_text, "submodule", "init", "--", "sub"])
    );
    assert_eq!(
        manager.init_argv(&[]).unwrap(),
        args(&["git", "-C", &repo_text, "submodule", "init", "--"])
    );
    assert_eq!(
        manager.deinit_argv(&["sub".into()]).unwrap(),
        args(&["git", "-C", &repo_text, "submodule", "deinit", "--", "sub"])
    );
    assert_eq!(
        manager.deinit_all_argv(),
        args(&["git", "-C", &repo_text, "submodule", "deinit", "--all"])
    );
    assert_eq!(
        manager.update_argv(&SubmoduleUpdateOptions::new()).unwrap(),
        args(&[
            "git",
            "-C",
            &repo_text,
            "submodule",
            "update",
            "--init",
            "--"
        ])
    );
    assert_eq!(
        manager
            .update_argv(
                &SubmoduleUpdateOptions::new()
                    .with_recursive(true)
                    .with_depth(1)
                    .with_path("sub")
            )
            .unwrap(),
        args(&[
            "git",
            "-C",
            &repo_text,
            "submodule",
            "update",
            "--init",
            "--recursive",
            "--depth",
            "1",
            "--",
            "sub",
        ])
    );
    assert_eq!(
        manager
            .update_argv(&SubmoduleUpdateOptions::new().with_init(false))
            .unwrap(),
        args(&["git", "-C", &repo_text, "submodule", "update", "--"])
    );
    assert_eq!(
        manager.sync_argv(true, &["sub".into()]).unwrap(),
        args(&[
            "git",
            "-C",
            &repo_text,
            "submodule",
            "sync",
            "--recursive",
            "--",
            "sub",
        ])
    );
    assert_eq!(
        manager.sync_argv(false, &[]).unwrap(),
        args(&["git", "-C", &repo_text, "submodule", "sync", "--"])
    );
    assert_eq!(
        manager.pointer_changes_argv("HEAD~1", "HEAD").unwrap(),
        args(&[
            "git",
            "-C",
            &repo_text,
            "diff-tree",
            "-r",
            "--no-commit-id",
            "--raw",
            "-z",
            "--no-abbrev",
            "HEAD~1",
            "HEAD",
            "--",
        ])
    );

    for argv in [
        manager.status_argv(),
        manager.init_argv(&["sub".into()]).unwrap(),
        manager.deinit_argv(&["sub".into()]).unwrap(),
        manager.deinit_all_argv(),
        manager.update_argv(&SubmoduleUpdateOptions::new()).unwrap(),
        manager.sync_argv(false, &[]).unwrap(),
        manager.pointer_changes_argv("HEAD~1", "HEAD").unwrap(),
    ] {
        assert_no_force_or_shell(&argv);
    }

    // 额外 `-c` 配置精确插在 `-C <repo>` 与子命令之间。
    let configured = SubmoduleManager::with_executor(
        repo.clone(),
        GitExecutor::with_lock(
            lock,
            GitOptions::new().with_config("protocol.file.allow", "always"),
        ),
    );
    assert_eq!(
        configured.status_argv(),
        args(&[
            "git",
            "-C",
            &repo_text,
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "status",
            "--",
        ])
    );
}

#[test]
fn worktree_argv_is_exact_and_rejects_invalid_input_before_spawn() {
    let env = TestEnv::new();
    let repo = env.init_repo("repo");
    let repo_text = native_text(&repo);
    let manager = WorktreeManager::with_executor(
        repo.clone(),
        GitExecutor::with_lock(RepoGroupLock::new(), GitOptions::new()),
    );
    let wt = env.path("wt-topic");
    let wt_text = native_text(&wt);

    assert_eq!(
        manager.list_argv(),
        args(&["git", "-C", &repo_text, "worktree", "list", "--porcelain"])
    );
    assert_eq!(
        manager
            .add_argv(&WorktreeAddOptions::new_branch(wt.clone(), "topic"))
            .unwrap(),
        args(&[
            "git", "-C", &repo_text, "worktree", "add", "-b", "topic", "--", &wt_text,
        ])
    );
    assert_eq!(
        manager
            .add_argv(&WorktreeAddOptions::new_branch_from(
                wt.clone(),
                "old-line",
                "HEAD~1",
            ))
            .unwrap(),
        args(&[
            "git", "-C", &repo_text, "worktree", "add", "-b", "old-line", "--", &wt_text, "HEAD~1",
        ])
    );
    assert_eq!(
        manager
            .add_argv(&WorktreeAddOptions::existing_branch(
                wt.clone(),
                "feature/x"
            ))
            .unwrap(),
        args(&[
            "git",
            "-C",
            &repo_text,
            "worktree",
            "add",
            "--",
            &wt_text,
            "feature/x",
        ])
    );
    assert_eq!(
        manager.remove_argv(&wt).unwrap(),
        args(&[
            "git", "-C", &repo_text, "worktree", "remove", "--", &wt_text,
        ])
    );
    assert_eq!(
        manager.prune_argv(),
        args(&["git", "-C", &repo_text, "worktree", "prune"])
    );
    assert_eq!(
        manager.lock_argv(&wt, Some("hold for review")).unwrap(),
        args(&[
            "git",
            "-C",
            &repo_text,
            "worktree",
            "lock",
            "--reason",
            "hold for review",
            "--",
            &wt_text,
        ])
    );
    assert_eq!(
        manager.lock_argv(&wt, None).unwrap(),
        args(&["git", "-C", &repo_text, "worktree", "lock", "--", &wt_text,])
    );
    assert_eq!(
        manager.unlock_argv(&wt).unwrap(),
        args(&[
            "git", "-C", &repo_text, "worktree", "unlock", "--", &wt_text,
        ])
    );

    for argv in [
        manager.list_argv(),
        manager
            .add_argv(&WorktreeAddOptions::new_branch(wt.clone(), "topic"))
            .unwrap(),
        manager.remove_argv(&wt).unwrap(),
        manager.prune_argv(),
        manager.lock_argv(&wt, Some("hold")).unwrap(),
        manager.unlock_argv(&wt).unwrap(),
    ] {
        assert_no_force_or_shell(&argv);
    }

    // 含 shell 元字符的路径仍作为单个 argv 元素传递，不拆分、不拼接。
    let weird = Path::new("C:/tmp/wt with space;echo pwned");
    let argv = manager.remove_argv(weird).unwrap();
    assert_eq!(argv.len(), 7);
    assert_eq!(argv.last().unwrap(), "C:/tmp/wt with space;echo pwned");
    assert_eq!(argv[4], "remove");
    assert_eq!(argv[5], "--");

    // 参数不合法在 spawn 前拒绝（InvalidInput）。
    let invalid_branch = manager
        .add_argv(&WorktreeAddOptions::new_branch(wt.clone(), "-bad"))
        .unwrap_err();
    assert!(matches!(invalid_branch, GroupError::InvalidInput { .. }));
    let invalid_start = manager
        .add_argv(&WorktreeAddOptions::new_branch_from(
            wt.clone(),
            "ok",
            "-bad",
        ))
        .unwrap_err();
    assert!(matches!(invalid_start, GroupError::InvalidInput { .. }));
    let empty_start = manager
        .add_argv(&WorktreeAddOptions::new_branch_from(wt.clone(), "ok", ""))
        .unwrap_err();
    assert!(matches!(empty_start, GroupError::InvalidInput { .. }));
    let nul_branch = manager
        .add_argv(&WorktreeAddOptions::new_branch(wt.clone(), "bad\0name"))
        .unwrap_err();
    assert!(matches!(nul_branch, GroupError::InvalidInput { .. }));
    let empty_existing = manager
        .add_argv(&WorktreeAddOptions::existing_branch(wt.clone(), ""))
        .unwrap_err();
    assert!(matches!(empty_existing, GroupError::InvalidInput { .. }));
    let empty_path = manager.remove_argv(Path::new("")).unwrap_err();
    assert!(matches!(empty_path, GroupError::InvalidInput { .. }));
    let nul_path = manager.remove_argv(Path::new("bad\0path")).unwrap_err();
    assert!(matches!(nul_path, GroupError::InvalidInput { .. }));
    let empty_reason = manager.lock_argv(&wt, Some("")).unwrap_err();
    assert!(matches!(empty_reason, GroupError::InvalidInput { .. }));
    let nul_reason = manager.lock_argv(&wt, Some("bad\0reason")).unwrap_err();
    assert!(matches!(nul_reason, GroupError::InvalidInput { .. }));
}

#[test]
fn submodule_argv_rejects_invalid_input_before_spawn() {
    let env = TestEnv::new();
    let repo = env.init_repo("repo");
    let manager = SubmoduleManager::with_executor(
        repo,
        GitExecutor::with_lock(RepoGroupLock::new(), GitOptions::new()),
    );
    let empty_deinit = manager.deinit(&[]).unwrap_err();
    assert!(matches!(empty_deinit, GroupError::InvalidInput { .. }));
    let empty_path = manager.init(&["".into()]).unwrap_err();
    assert!(matches!(empty_path, GroupError::InvalidInput { .. }));
    let nul_path = manager
        .update(&SubmoduleUpdateOptions::new().with_path("bad\0path"))
        .unwrap_err();
    assert!(matches!(nul_path, GroupError::InvalidInput { .. }));
    let zero_depth = manager
        .update(&SubmoduleUpdateOptions::new().with_depth(0))
        .unwrap_err();
    assert!(matches!(zero_depth, GroupError::InvalidInput { .. }));
    let bad_rev = manager.pointer_changes("-bad", "HEAD").unwrap_err();
    assert!(matches!(bad_rev, GroupError::InvalidInput { .. }));
    let empty_rev = manager.pointer_changes("", "HEAD").unwrap_err();
    assert!(matches!(empty_rev, GroupError::InvalidInput { .. }));
    let nul_rev = manager.pointer_changes("HEAD", "bad\0rev").unwrap_err();
    assert!(matches!(nul_rev, GroupError::InvalidInput { .. }));
}
