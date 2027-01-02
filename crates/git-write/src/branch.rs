//! 分支管理：创建 / 删除（本地与远端）/ 重命名 / checkout（含 detached HEAD、
//! 脏工作区保护与 worktree 占用冲突检测）。
//!
//! 所有写操作均经系统 `git` CLI 子进程执行，参数以 argv 数组传递，绝不拼
//! shell 字符串；预检只读命令同样使用 argv 数组。

use std::path::{Path, PathBuf};

use git_engine::{Oid, WriteError, WriteErrorKind, WriteEvent, WriteOutcome};

use crate::engine::GitCliWriteEngine;
use crate::error::BranchError;
use crate::git;

/// 分支 checkout 选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BranchOpOptions {
    /// 允许工作区处于脏状态（staged / unstaged / untracked）时继续 checkout。
    ///
    /// 默认 `false`：预检发现任何脏状态即返回 [`BranchError::DirtyWorktree`]，
    /// 不改动 HEAD 与工作区。设为 `true` 后跳过本 crate 的脏检查，直接交给
    /// `git switch`；git 自身仍会在本地改动/未跟踪文件将被覆盖时拒绝切换。
    pub allow_dirty: bool,
}

impl BranchOpOptions {
    /// 默认选项（`allow_dirty = false`）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置是否允许脏工作区。
    pub fn with_allow_dirty(mut self, allow_dirty: bool) -> Self {
        self.allow_dirty = allow_dirty;
        self
    }
}

/// 创建分支的起点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchStart {
    /// 任意提交的完整 40 位 oid（`git branch <name> <oid>`）。
    Commit(Oid),
    /// 任意 git revision 字符串，例如远端跟踪分支 `origin/feature`。
    Revision(String),
}

impl BranchStart {
    /// 以提交 oid 为起点。
    pub fn commit(oid: Oid) -> Self {
        Self::Commit(oid)
    }

    /// 以任意 revision（如 `origin/feature`）为起点。
    pub fn revision(revision: impl Into<String>) -> Self {
        Self::Revision(revision.into())
    }

    /// 传给 `git branch` 的单个 argv 元素。
    pub fn git_arg(&self) -> String {
        match self {
            Self::Commit(oid) => oid.to_string(),
            Self::Revision(revision) => revision.clone(),
        }
    }
}

impl From<Oid> for BranchStart {
    fn from(oid: Oid) -> Self {
        Self::Commit(oid)
    }
}

/// checkout 结果（切换后实际 HEAD 状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutOutcome {
    /// 切换后的 HEAD commit oid。
    pub head: Oid,
    /// `Some(branch)` 表示 HEAD 附着在该本地分支；`None` 表示 detached HEAD。
    pub branch: Option<String>,
    /// 是否处于 detached HEAD（显式标注，等价于 `branch.is_none()`）。
    pub detached: bool,
    /// detached HEAD 时的显式提示；附着分支时为 `None`。
    pub detached_notice: Option<String>,
    /// `git switch` 的 stdout。
    pub stdout: String,
}

impl GitCliWriteEngine {
    /// `git -C <repo> branch <name> [<start>]` 的精确 argv。
    ///
    /// `start` 可为完整 oid 或 `origin/feature` 等 revision；纯函数，不校验
    /// 名称是否有效（执行时由 git 校验并映射错误）。
    pub fn create_branch_argv(&self, name: &str, start: Option<&str>) -> Vec<String> {
        let mut argv = self.base_argv("branch");
        argv.push(name.to_owned());
        if let Some(start) = start {
            argv.push(start.to_owned());
        }
        argv
    }

    /// `git -C <repo> branch -d|-D <name>` 的精确 argv。
    ///
    /// `force == false` 使用 `-d`；仅 `force == true` 使用 `-D`。永不含 `--force`。
    pub fn delete_branch_argv(&self, name: &str, force: bool) -> Vec<String> {
        let mut argv = self.base_argv("branch");
        argv.push(if force {
            "-D".to_owned()
        } else {
            "-d".to_owned()
        });
        argv.push(name.to_owned());
        argv
    }

    /// `git -C <repo> branch -m <old> <new>` 的精确 argv。
    pub fn rename_branch_argv(&self, old: &str, new: &str) -> Vec<String> {
        let mut argv = self.base_argv("branch");
        argv.push("-m".to_owned());
        argv.push(old.to_owned());
        argv.push(new.to_owned());
        argv
    }

    /// `git -C <repo> switch <name>` 的精确 argv。
    pub fn checkout_branch_argv(&self, name: &str) -> Vec<String> {
        let mut argv = self.base_argv("switch");
        argv.push(name.to_owned());
        argv
    }

    /// `git -C <repo> switch --detach <oid>` 的精确 argv。
    pub fn checkout_commit_argv(&self, oid: Oid) -> Vec<String> {
        let mut argv = self.base_argv("switch");
        argv.push("--detach".to_owned());
        argv.push(oid.to_string());
        argv
    }

    /// `git -C <repo> push <remote> --delete <name>` 的精确 argv。
    ///
    /// 显式远端删除，永不含 `--force` / `-f` / `+` refspec。
    pub fn delete_remote_branch_argv(&self, remote: &str, name: &str) -> Vec<String> {
        let mut argv = self.base_argv("push");
        argv.push(remote.to_owned());
        argv.push("--delete".to_owned());
        argv.push(name.to_owned());
        argv
    }

    /// 创建本地分支（基于当前 HEAD、指定 commit oid 或任意 revision）。
    pub fn create_branch(
        &self,
        name: &str,
        start: Option<BranchStart>,
    ) -> Result<WriteOutcome, BranchError> {
        let start_arg = start.map(|start| start.git_arg());
        let argv = self.create_branch_argv(name, start_arg.as_deref());
        self.execute_create_branch(&argv, name, start_arg.as_deref(), &mut |_| {})
    }

    /// 删除本地分支；`force == false` 用 `-d`（未合并会被拒绝），
    /// `force == true` 才用 `-D`。
    pub fn delete_branch(&self, name: &str, force: bool) -> Result<WriteOutcome, BranchError> {
        let argv = self.delete_branch_argv(name, force);
        self.execute_delete_branch(&argv, name, &mut |_| {})
    }

    /// 重命名本地分支：`git branch -m <old> <new>`。
    pub fn rename_branch(&self, old: &str, new: &str) -> Result<WriteOutcome, BranchError> {
        let argv = self.rename_branch_argv(old, new);
        self.execute_rename_branch(&argv, old, new, &mut |_| {})
    }

    /// 显式删除远端分支：`git push <remote> --delete <name>`（绝不 force）。
    pub fn delete_remote_branch(
        &self,
        remote: &str,
        name: &str,
    ) -> Result<WriteOutcome, BranchError> {
        let argv = self.delete_remote_branch_argv(remote, name);
        self.execute_delete_remote_branch(&argv, remote, name, &mut |_| {})
    }

    /// 切换到本地分支（`git switch <name>`）。
    ///
    /// 预检顺序：分支名合法性 → 其它 worktree 是否已检出该分支 → 脏工作区
    /// （`allow_dirty == false` 时）。命中 worktree 占用或脏工作区时不执行
    /// 变更命令，也不产生 `WriteEvent`。
    pub fn checkout_branch(
        &self,
        name: &str,
        options: BranchOpOptions,
    ) -> Result<CheckoutOutcome, BranchError> {
        let argv = self.checkout_branch_argv(name);
        self.execute_checkout_branch(&argv, name, options, &mut |_| {})
    }

    /// 切换到任意提交的 detached HEAD（`git switch --detach <oid>`）。
    ///
    /// 返回 [`CheckoutOutcome`] 明确标注 `detached = true` 并提供
    /// `detached_notice`。脏工作区保护与 [`Self::checkout_branch`] 相同。
    pub fn checkout_commit(
        &self,
        oid: Oid,
        options: BranchOpOptions,
    ) -> Result<CheckoutOutcome, BranchError> {
        let argv = self.checkout_commit_argv(oid);
        self.execute_checkout_commit(&argv, oid, options, &mut |_| {})
    }

    pub(crate) fn execute_create_branch(
        &self,
        argv: &[String],
        name: &str,
        start: Option<&str>,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<WriteOutcome, BranchError> {
        validate_branch_name(name, "branch create")?;
        if let Some(start) = start {
            validate_start_point(start, "branch create")?;
        }
        crate::safety::preflight_write(self.repo(), "branch create").map_err(|error| {
            BranchError::Failed {
                error: Box::new(error),
            }
        })?;
        on_event(WriteEvent::Command {
            argv: argv.to_vec(),
        });
        let started = std::time::Instant::now();
        let output = run_mutation(argv, "branch create")?;
        if !output.success {
            return Err(classify_create_failure(name, &output));
        }
        on_event(WriteEvent::CommandDone {
            argv: argv.to_vec(),
            elapsed_ms: started.elapsed().as_millis(),
        });
        Ok(WriteOutcome {
            new_head: None,
            stdout: output.stdout,
        })
    }

    pub(crate) fn execute_delete_branch(
        &self,
        argv: &[String],
        name: &str,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<WriteOutcome, BranchError> {
        validate_branch_name(name, "branch delete")?;
        crate::safety::preflight_write(self.repo(), "branch delete").map_err(|error| {
            BranchError::Failed {
                error: Box::new(error),
            }
        })?;
        self.preflight_delete_branch(name)?;
        on_event(WriteEvent::Command {
            argv: argv.to_vec(),
        });
        let started = std::time::Instant::now();
        let output = run_mutation(argv, "branch delete")?;
        if !output.success {
            return Err(classify_delete_failure(name, &output));
        }
        on_event(WriteEvent::CommandDone {
            argv: argv.to_vec(),
            elapsed_ms: started.elapsed().as_millis(),
        });
        Ok(WriteOutcome {
            new_head: None,
            stdout: output.stdout,
        })
    }

    pub(crate) fn execute_rename_branch(
        &self,
        argv: &[String],
        old: &str,
        new: &str,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<WriteOutcome, BranchError> {
        validate_branch_name(old, "branch rename")?;
        validate_branch_name(new, "branch rename")?;
        crate::safety::preflight_write(self.repo(), "branch rename").map_err(|error| {
            BranchError::Failed {
                error: Box::new(error),
            }
        })?;
        on_event(WriteEvent::Command {
            argv: argv.to_vec(),
        });
        let started = std::time::Instant::now();
        let output = run_mutation(argv, "branch rename")?;
        if !output.success {
            return Err(classify_rename_failure(old, new, &output));
        }
        on_event(WriteEvent::CommandDone {
            argv: argv.to_vec(),
            elapsed_ms: started.elapsed().as_millis(),
        });
        Ok(WriteOutcome {
            new_head: None,
            stdout: output.stdout,
        })
    }

    pub(crate) fn execute_delete_remote_branch(
        &self,
        argv: &[String],
        remote: &str,
        name: &str,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<WriteOutcome, BranchError> {
        validate_remote(remote, "remote branch delete")?;
        validate_branch_name(name, "remote branch delete")?;
        crate::safety::preflight_write(self.repo(), "remote branch delete").map_err(|error| {
            BranchError::Failed {
                error: Box::new(error),
            }
        })?;
        on_event(WriteEvent::Command {
            argv: argv.to_vec(),
        });
        let started = std::time::Instant::now();
        let output = run_mutation(argv, "remote branch delete")?;
        if !output.success {
            return Err(classify_remote_delete_failure(remote, name, &output));
        }
        on_event(WriteEvent::CommandDone {
            argv: argv.to_vec(),
            elapsed_ms: started.elapsed().as_millis(),
        });
        Ok(WriteOutcome {
            new_head: None,
            stdout: output.stdout,
        })
    }

    pub(crate) fn execute_checkout_branch(
        &self,
        argv: &[String],
        name: &str,
        options: BranchOpOptions,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<CheckoutOutcome, BranchError> {
        validate_branch_name(name, "checkout")?;
        crate::safety::preflight_write(self.repo(), "checkout").map_err(|error| {
            BranchError::Failed {
                error: Box::new(error),
            }
        })?;
        self.preflight_checkout(Some(name), options)?;
        on_event(WriteEvent::Command {
            argv: argv.to_vec(),
        });
        let started = std::time::Instant::now();
        let output = run_mutation(argv, "checkout")?;
        if !output.success {
            return Err(classify_checkout_failure(
                &format!("branch '{name}'"),
                &output,
            ));
        }
        let outcome = self.read_checkout_outcome(output.stdout)?;
        on_event(WriteEvent::CommandDone {
            argv: argv.to_vec(),
            elapsed_ms: started.elapsed().as_millis(),
        });
        Ok(outcome)
    }

    pub(crate) fn execute_checkout_commit(
        &self,
        argv: &[String],
        oid: Oid,
        options: BranchOpOptions,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<CheckoutOutcome, BranchError> {
        crate::safety::preflight_write(self.repo(), "checkout").map_err(|error| {
            BranchError::Failed {
                error: Box::new(error),
            }
        })?;
        self.preflight_checkout(None, options)?;
        on_event(WriteEvent::Command {
            argv: argv.to_vec(),
        });
        let started = std::time::Instant::now();
        let output = run_mutation(argv, "checkout")?;
        if !output.success {
            return Err(classify_checkout_failure(&format!("commit {oid}"), &output));
        }
        let outcome = self.read_checkout_outcome(output.stdout)?;
        on_event(WriteEvent::CommandDone {
            argv: argv.to_vec(),
            elapsed_ms: started.elapsed().as_millis(),
        });
        Ok(outcome)
    }

    fn base_argv(&self, subcommand: &str) -> Vec<String> {
        vec![
            "git".to_owned(),
            "-C".to_owned(),
            self.repo().to_string_lossy().into_owned(),
            subcommand.to_owned(),
        ]
    }

    fn preflight_delete_branch(&self, name: &str) -> Result<(), BranchError> {
        let current_root = current_worktree_root(self.repo());
        let entries = list_worktrees(self.repo(), "branch delete")?;
        for entry in entries {
            if entry.branch.as_deref() != Some(name) {
                continue;
            }
            if paths_equal(&entry.path, &current_root) {
                return Err(BranchError::CurrentBranch {
                    branch: name.to_owned(),
                });
            }
            return Err(BranchError::WorktreeOccupied {
                branch: name.to_owned(),
                worktree_path: normalized_existing_path(&entry.path),
            });
        }
        Ok(())
    }

    fn preflight_checkout(
        &self,
        branch: Option<&str>,
        options: BranchOpOptions,
    ) -> Result<(), BranchError> {
        if let Some(name) = branch {
            let current_root = current_worktree_root(self.repo());
            let entries = list_worktrees(self.repo(), "checkout")?;
            for entry in entries {
                if entry.branch.as_deref() == Some(name) && !paths_equal(&entry.path, &current_root)
                {
                    return Err(BranchError::WorktreeOccupied {
                        branch: name.to_owned(),
                        worktree_path: normalized_existing_path(&entry.path),
                    });
                }
            }
        }
        if !options.allow_dirty {
            let status = worktree_status(self.repo(), "checkout preflight")?;
            if status.lines().any(|line| !line.trim().is_empty()) {
                return Err(BranchError::DirtyWorktree { status });
            }
        }
        Ok(())
    }

    fn read_checkout_outcome(&self, stdout: String) -> Result<CheckoutOutcome, BranchError> {
        let context = "checkout read-back";
        let head_hex = git::read_head_oid(self.repo()).map_err(|error| {
            readback_failure(
                context,
                format!(
                    "checkout succeeded but reading new HEAD failed (checkout may have completed): {error}"
                ),
            )
        })?;
        let head = Oid::from_hex(head_hex.trim()).map_err(|error| {
            readback_failure(
                context,
                format!("checkout succeeded but HEAD oid is invalid: {error}"),
            )
        })?;
        let branch = read_symbolic_branch(self.repo()).map_err(|error| {
            readback_failure(
                context,
                format!(
                    "checkout succeeded but reading HEAD symbolic ref failed (checkout may have completed): {error}"
                ),
            )
        })?;
        let detached = branch.is_none();
        let detached_notice = detached.then(|| {
            format!(
                "detached HEAD at {head}; no branch is checked out (new commits will not belong to any branch)"
            )
        });
        Ok(CheckoutOutcome {
            head,
            branch,
            detached,
            detached_notice,
            stdout,
        })
    }
}

struct MutationOutput {
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
    success: bool,
}

fn run_mutation(argv: &[String], context: &'static str) -> Result<MutationOutput, BranchError> {
    let (stdout, stderr, exit_code, success) =
        git::run_git_with_trace(argv, None).map_err(|error| BranchError::Failed {
            error: Box::new(WriteError {
                kind: WriteErrorKind::Spawn,
                context,
                message: format!("failed to spawn git: {error}"),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            }),
        })?;
    Ok(MutationOutput {
        stdout,
        stderr,
        exit_code,
        success,
    })
}

fn exit_suffix(exit_code: Option<i32>) -> String {
    exit_code
        .map(|code| format!(" (exit {code})"))
        .unwrap_or_default()
}

fn failure_summary(stdout: &str, stderr: &str) -> String {
    git::first_nonempty_line(stderr)
        .or_else(|| git::first_nonempty_line(stdout))
        .unwrap_or("no output")
        .to_owned()
}

fn combined_lower(output: &MutationOutput) -> String {
    format!("{}\n{}", output.stderr, output.stdout).to_ascii_lowercase()
}

fn mutation_failure_details(output: &MutationOutput) -> (bool, bool, String) {
    let lower = combined_lower(output);
    let lock = git::is_lock_conflict(&lower);
    let permission = !lock && git::is_permission_failure(&lower);
    let hint = if lock {
        git::lock_conflict_hint(git::extract_lock_path(&output.stdout, &output.stderr).as_deref())
    } else if permission {
        git::permission_hint().to_owned()
    } else {
        String::new()
    };
    (lock, permission, hint)
}

fn classify_create_failure(name: &str, output: &MutationOutput) -> BranchError {
    let (lock, permission, hint) = mutation_failure_details(output);
    let kind = if lock {
        WriteErrorKind::LockConflict
    } else if permission {
        WriteErrorKind::Other
    } else {
        WriteErrorKind::Precondition
    };
    let message = format!(
        "git branch failed for '{name}'{}: {}{hint}",
        exit_suffix(output.exit_code),
        failure_summary(&output.stdout, &output.stderr)
    );
    BranchError::Failed {
        error: Box::new(WriteError {
            kind,
            context: "branch create",
            message,
            lock_conflict: lock,
            hook_rejected: None,
            exit_code: output.exit_code,
            stderr: output.stderr.clone(),
        }),
    }
}

fn classify_delete_failure(name: &str, output: &MutationOutput) -> BranchError {
    let (lock, permission, hint) = mutation_failure_details(output);
    let lower = combined_lower(output);
    if !lock && lower.contains("not fully merged") {
        return BranchError::NotMerged {
            branch: name.to_owned(),
            stderr: output.stderr.clone(),
        };
    }
    let kind = if lock {
        WriteErrorKind::LockConflict
    } else if permission {
        WriteErrorKind::Other
    } else {
        WriteErrorKind::Precondition
    };
    let message = format!(
        "git branch delete failed for '{name}'{}: {}{hint}",
        exit_suffix(output.exit_code),
        failure_summary(&output.stdout, &output.stderr)
    );
    BranchError::Failed {
        error: Box::new(WriteError {
            kind,
            context: "branch delete",
            message,
            lock_conflict: lock,
            hook_rejected: None,
            exit_code: output.exit_code,
            stderr: output.stderr.clone(),
        }),
    }
}

fn classify_rename_failure(old: &str, new: &str, output: &MutationOutput) -> BranchError {
    let (lock, permission, hint) = mutation_failure_details(output);
    let kind = if lock {
        WriteErrorKind::LockConflict
    } else if permission {
        WriteErrorKind::Other
    } else {
        WriteErrorKind::Precondition
    };
    let message = format!(
        "git branch -m failed for '{old}' -> '{new}'{}: {}{hint}",
        exit_suffix(output.exit_code),
        failure_summary(&output.stdout, &output.stderr)
    );
    BranchError::Failed {
        error: Box::new(WriteError {
            kind,
            context: "branch rename",
            message,
            lock_conflict: lock,
            hook_rejected: None,
            exit_code: output.exit_code,
            stderr: output.stderr.clone(),
        }),
    }
}

fn classify_checkout_failure(target: &str, output: &MutationOutput) -> BranchError {
    let (lock, permission, hint) = mutation_failure_details(output);
    let kind = if lock {
        WriteErrorKind::LockConflict
    } else if permission {
        WriteErrorKind::Other
    } else {
        WriteErrorKind::Precondition
    };
    let lower = combined_lower(output);
    let overwrite_hint = if !lock && lower.contains("would be overwritten") {
        " (local changes or untracked files would be overwritten by checkout)"
    } else {
        ""
    };
    let message = format!(
        "git switch failed for {target}{}{overwrite_hint}: {}{hint}",
        exit_suffix(output.exit_code),
        failure_summary(&output.stdout, &output.stderr)
    );
    BranchError::Failed {
        error: Box::new(WriteError {
            kind,
            context: "checkout",
            message,
            lock_conflict: lock,
            hook_rejected: None,
            exit_code: output.exit_code,
            stderr: output.stderr.clone(),
        }),
    }
}

fn classify_remote_delete_failure(
    remote: &str,
    name: &str,
    output: &MutationOutput,
) -> BranchError {
    let (lock, permission, hint) = mutation_failure_details(output);
    let lower = combined_lower(output);
    let kind = if lock {
        WriteErrorKind::LockConflict
    } else if permission {
        WriteErrorKind::Other
    } else if lower.contains("remote ref does not exist") || lower.contains("unable to delete") {
        WriteErrorKind::Precondition
    } else {
        WriteErrorKind::Remote
    };
    let message = format!(
        "git push --delete failed for remote branch '{name}' on '{remote}'{}: {}{hint}",
        exit_suffix(output.exit_code),
        failure_summary(&output.stdout, &output.stderr)
    );
    BranchError::Failed {
        error: Box::new(WriteError {
            kind,
            context: "remote branch delete",
            message,
            lock_conflict: lock,
            hook_rejected: None,
            exit_code: output.exit_code,
            stderr: output.stderr.clone(),
        }),
    }
}

fn invalid_input(context: &'static str, message: impl Into<String>) -> BranchError {
    BranchError::Failed {
        error: Box::new(WriteError {
            kind: WriteErrorKind::Precondition,
            context,
            message: message.into(),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: None,
            stderr: String::new(),
        }),
    }
}

fn validate_branch_name(name: &str, context: &'static str) -> Result<(), BranchError> {
    if name.is_empty() {
        return Err(invalid_input(
            context,
            "invalid branch name: must not be empty",
        ));
    }
    if name.starts_with('-') {
        return Err(invalid_input(
            context,
            format!("invalid branch name {name:?}: must not start with '-'"),
        ));
    }
    if name.contains('\0') {
        return Err(invalid_input(
            context,
            format!("invalid branch name {name:?}: must not contain NUL"),
        ));
    }
    Ok(())
}

fn validate_start_point(start: &str, context: &'static str) -> Result<(), BranchError> {
    if start.is_empty() {
        return Err(invalid_input(
            context,
            "invalid branch start point: must not be empty",
        ));
    }
    if start.starts_with('-') {
        return Err(invalid_input(
            context,
            format!("invalid branch start point {start:?}: must not start with '-'"),
        ));
    }
    if start.contains('\0') {
        return Err(invalid_input(
            context,
            format!("invalid branch start point {start:?}: must not contain NUL"),
        ));
    }
    Ok(())
}

fn validate_remote(remote: &str, context: &'static str) -> Result<(), BranchError> {
    if remote.is_empty() {
        return Err(invalid_input(
            context,
            "invalid remote name: must not be empty",
        ));
    }
    if remote.starts_with('-') {
        return Err(invalid_input(
            context,
            format!("invalid remote name {remote:?}: must not start with '-'"),
        ));
    }
    if remote.contains('\0') {
        return Err(invalid_input(
            context,
            format!("invalid remote name {remote:?}: must not contain NUL"),
        ));
    }
    Ok(())
}

fn readback_failure(context: &'static str, message: String) -> BranchError {
    BranchError::Failed {
        error: Box::new(WriteError {
            kind: WriteErrorKind::Other,
            context,
            message,
            lock_conflict: false,
            hook_rejected: None,
            exit_code: None,
            stderr: String::new(),
        }),
    }
}

fn read_symbolic_branch(repo: &Path) -> std::io::Result<Option<String>> {
    let capture = git::run_git_in(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if capture.success {
        Ok(Some(capture.stdout.trim().to_owned()))
    } else {
        Ok(None)
    }
}

fn preflight_failure(
    context: &'static str,
    command: &str,
    capture: &git::GitCapture,
) -> BranchError {
    let summary = git::first_nonempty_line(&capture.stderr)
        .or_else(|| git::first_nonempty_line(&capture.stdout))
        .unwrap_or("no output");
    BranchError::Failed {
        error: Box::new(WriteError {
            kind: WriteErrorKind::Other,
            context,
            message: format!(
                "{command} failed{}: {summary}",
                exit_suffix(capture.exit_code)
            ),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: capture.exit_code,
            stderr: capture.stderr.clone(),
        }),
    }
}

fn preflight_spawn_failure(
    context: &'static str,
    command: &str,
    error: std::io::Error,
) -> BranchError {
    BranchError::Failed {
        error: Box::new(WriteError {
            kind: WriteErrorKind::Spawn,
            context,
            message: format!("failed to spawn {command}: {error}"),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: None,
            stderr: String::new(),
        }),
    }
}

fn worktree_status(repo: &Path, context: &'static str) -> Result<String, BranchError> {
    let capture = git::run_git_in(
        repo,
        &["status", "--porcelain=v1", "--untracked-files=normal"],
    )
    .map_err(|error| preflight_spawn_failure(context, "git status", error))?;
    if !capture.success {
        return Err(preflight_failure(context, "git status", &capture));
    }
    Ok(capture.stdout)
}

fn list_worktrees(repo: &Path, context: &'static str) -> Result<Vec<WorktreeInfo>, BranchError> {
    let capture = git::run_git_in(repo, &["worktree", "list", "--porcelain"])
        .map_err(|error| preflight_spawn_failure(context, "git worktree list", error))?;
    if !capture.success {
        return Err(preflight_failure(context, "git worktree list", &capture));
    }
    Ok(parse_worktree_porcelain(&capture.stdout))
}

fn current_worktree_root(repo: &Path) -> PathBuf {
    match git::run_git_in(repo, &["rev-parse", "--show-toplevel"]) {
        Ok(capture) if capture.success => PathBuf::from(capture.stdout.trim()),
        _ => repo.to_path_buf(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeInfo {
    path: PathBuf,
    branch: Option<String>,
}

fn parse_worktree_porcelain(text: &str) -> Vec<WorktreeInfo> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeInfo> = None;
    for line in text.lines() {
        if line.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(WorktreeInfo {
                path: PathBuf::from(path),
                branch: None,
            });
        } else if let Some(branch) = line.strip_prefix("branch ")
            && let Some(entry) = current.as_mut()
        {
            entry.branch = Some(
                branch
                    .strip_prefix("refs/heads/")
                    .unwrap_or(branch)
                    .to_owned(),
            );
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    entries
}

fn normalized_existing_path(path: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        if let Some(stripped) = canonical.to_string_lossy().strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    canonical
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    let a = normalized_existing_path(a);
    let b = normalized_existing_path(b);
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_worktree_porcelain_with_linked_and_detached_entries() {
        let text = concat!(
            "worktree C:/repo\n",
            "HEAD 1111111111111111111111111111111111111111\n",
            "branch refs/heads/main\n",
            "\n",
            "worktree C:/repo-feature\n",
            "HEAD 2222222222222222222222222222222222222222\n",
            "branch refs/heads/feature/x\n",
            "\n",
            "worktree C:/repo-detached\n",
            "HEAD 3333333333333333333333333333333333333333\n",
            "detached\n",
        );
        let entries = parse_worktree_porcelain(text);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].path, PathBuf::from("C:/repo"));
        assert_eq!(entries[0].branch.as_deref(), Some("main"));
        assert_eq!(entries[1].path, PathBuf::from("C:/repo-feature"));
        assert_eq!(entries[1].branch.as_deref(), Some("feature/x"));
        assert_eq!(entries[2].path, PathBuf::from("C:/repo-detached"));
        assert_eq!(entries[2].branch, None);
    }

    #[test]
    fn branch_start_formats_commit_and_revision_as_single_argv_value() {
        let oid = Oid::from_hex("0123456789abcdef0123456789abcdef01234567").unwrap();
        assert_eq!(
            BranchStart::commit(oid).git_arg(),
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(
            BranchStart::revision("origin/feature;echo").git_arg(),
            "origin/feature;echo"
        );
    }
}
