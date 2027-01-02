//! `GitCliWriteEngine`：系统 `git` CLI 的 commit / amend 与分支写路径执行器。

use std::path::{Path, PathBuf};
use std::time::Instant;

use git_engine::{
    GitWriteEngine, Oid, WriteError, WriteErrorKind, WriteEvent, WriteOp, WriteOutcome,
};
use signing::{SigningFailureKind, classify_signing_failure, commit_sign_args};

use crate::branch::BranchOpOptions;
use crate::error::CommitError;
use crate::git::{self, TempMessageFile, TraceRecorder};
use crate::stash::{StashApplyResult, StashConflict, StashOperation, StashPushOptions};

/// 一次提交请求（普通提交或 amend）。
///
/// 自定义 author 留给后续 issue；签名支持见 `sign`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRequest {
    /// 用户原稿（完整提交信息，多行原样保留）。
    pub message: String,
    /// `true` → `git commit --amend`（改消息和/或把暂存改动并入上一提交）。
    pub amend: bool,
    /// `true` → `--allow-empty`（无改动也创建提交）。
    pub allow_empty: bool,
    /// 单次签名覆盖：
    /// - `None` 遵循 git 配置（`commit.gpgsign` / `gpg.format`）；
    /// - `Some(true)` 传 `-S` 强制签名；
    /// - `Some(false)` 传 `--no-gpg-sign` 显式不签名。
    ///
    /// 签名失败（gpg 缺失 / 未设 signingkey / pinentry 取消 / key 过期）
    /// 返回 [`CommitError::SigningFailed`]，绝不自动降级为未签名提交。
    pub sign: Option<bool>,
}

impl CommitRequest {
    /// 普通提交请求。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            amend: false,
            allow_empty: false,
            sign: None,
        }
    }

    /// 设置是否 amend。
    pub fn with_amend(mut self, amend: bool) -> Self {
        self.amend = amend;
        self
    }

    /// 设置是否允许空提交。
    pub fn with_allow_empty(mut self, allow_empty: bool) -> Self {
        self.allow_empty = allow_empty;
        self
    }

    /// 设置单次签名覆盖（`None` 遵循 git 配置）。
    pub fn with_sign(mut self, sign: Option<bool>) -> Self {
        self.sign = sign;
        self
    }
}

/// 提交成功结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitOutcome {
    /// 新 HEAD 的完整 40 位小写 hex oid。
    pub oid: String,
    /// 从 git 实际写入的提交对象读回的最终消息（`git cat-file commit HEAD`
    /// 的第一个空行之后部分，UTF-8 lossy 解码；保留对象中存储的结尾换行）。
    /// 钩子（`prepare-commit-msg` / `commit-msg`）改写后的内容以这里为准。
    pub final_message: String,
}

/// CLI 写路径执行器：每个实例绑定一个仓库目录。
///
/// 无内部可变状态，`Send + Sync`，可被多线程共享（是否串行由上层按 gitdir
/// 调度，见 `docs/plan.md` §10.4）。
#[derive(Debug, Clone)]
pub struct GitCliWriteEngine {
    repo: PathBuf,
    temp_dir: Option<PathBuf>,
}

impl GitCliWriteEngine {
    /// 绑定 `repo` 仓库目录（提交时以 `git -C <repo>` 指定）。
    pub fn new(repo: impl Into<PathBuf>) -> Self {
        Self {
            repo: repo.into(),
            temp_dir: None,
        }
    }

    /// 指定临时消息文件 / trace2 记录文件所在目录（默认系统 temp 目录）。
    ///
    /// 目录不存在时，提交前自动创建；本 crate 创建的文件用后即删。
    pub fn with_temp_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.temp_dir = Some(dir.into());
        self
    }

    /// 绑定的仓库目录。
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// 构造一条 commit / amend 命令的精确 argv。
    ///
    /// `message_file` 通过 `-F` 传入（绝不使用 `-m`）；`amend` 追加
    /// `--amend`，`allow_empty` 追加 `--allow-empty`；argv 永不含
    /// `--no-verify`。`-c core.editor=true` 与子进程环境 `GIT_EDITOR=true`
    /// 双重防止编辑器阻塞。
    pub fn commit_argv(&self, message_file: &Path, amend: bool, allow_empty: bool) -> Vec<String> {
        self.commit_argv_with_sign(message_file, amend, allow_empty, None)
    }

    /// 与 [`Self::commit_argv`] 相同，但带单次签名覆盖：
    /// `Some(true)` → `-S`，`Some(false)` → `--no-gpg-sign`，`None` 不添加参数。
    pub fn commit_argv_with_sign(
        &self,
        message_file: &Path,
        amend: bool,
        allow_empty: bool,
        sign: Option<bool>,
    ) -> Vec<String> {
        commit_argv_for(&self.repo, message_file, amend, allow_empty, sign)
    }

    /// 提交 / amend。成功返回新 oid 与 git 实际写入的最终消息；失败保留
    /// `request.message` 原稿（见 [`CommitError`]）并清理临时消息文件。
    pub fn commit(&self, request: CommitRequest) -> Result<CommitOutcome, CommitError> {
        let CommitRequest {
            message,
            amend,
            allow_empty,
            sign,
        } = request;
        if let Err(error) = crate::safety::preflight_write(&self.repo, "commit") {
            return Err(CommitError::Failed {
                error: Box::new(error),
                draft: message,
            });
        }
        let temp = match TempMessageFile::write(&self.temp_dir_path(), &message) {
            Ok(temp) => temp,
            Err(error) => {
                return Err(CommitError::Failed {
                    error: Box::new(error),
                    draft: message,
                });
            }
        };
        let argv = commit_argv_for(&self.repo, temp.path(), amend, allow_empty, sign);
        match self.execute_commit_argv(&argv) {
            Ok((outcome, _stdout)) => Ok(outcome),
            Err(error) if error.kind == WriteErrorKind::HookRejected => {
                Err(CommitError::Rejected {
                    hook_output: error.hook_rejected.unwrap_or_default(),
                    draft: message,
                })
            }
            Err(error) if error.context == "commit signing" => {
                let kind =
                    classify_signing_failure(&error.stderr).unwrap_or(SigningFailureKind::Other);
                Err(CommitError::SigningFailed {
                    kind,
                    error: Box::new(error),
                    draft: message,
                })
            }
            Err(error) => Err(CommitError::Failed {
                error: Box::new(error),
                draft: message,
            }),
        }
    }

    pub(crate) fn temp_dir_path(&self) -> PathBuf {
        self.temp_dir.clone().unwrap_or_else(std::env::temp_dir)
    }

    /// 执行 commit argv（`argv[0] == "git"`），读回新 HEAD 与最终消息。
    /// 返回 `(outcome, git commit stdout)`。
    fn execute_commit_argv(&self, argv: &[String]) -> Result<(CommitOutcome, String), WriteError> {
        let temp_dir = self.temp_dir_path();
        let trace = TraceRecorder::new(&temp_dir);
        let (stdout, stderr, exit_code, success) = git::run_git_with_trace(argv, trace.path())
            .map_err(|error| WriteError {
                kind: WriteErrorKind::Spawn,
                context: "commit",
                message: format!("failed to spawn git commit: {error}"),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            })?;
        let trace_text = trace.read();
        drop(trace);

        if !success {
            let failed_hooks = git::parse_failed_hooks(&trace_text);
            let combined = git::combine_output(&stdout, &stderr);
            if !failed_hooks.is_empty() || git::looks_like_hook_failure(&combined) {
                let names: Vec<&str> = failed_hooks.iter().map(|(name, _)| name.as_str()).collect();
                let message = if names.is_empty() {
                    "git hook rejected commit".to_owned()
                } else {
                    format!("git hook rejected commit: {}", names.join(", "))
                };
                return Err(WriteError {
                    kind: WriteErrorKind::HookRejected,
                    context: "commit",
                    message,
                    lock_conflict: false,
                    hook_rejected: Some(combined),
                    exit_code,
                    stderr,
                });
            }
            return Err(git::classify_commit_failure(exit_code, &stdout, &stderr));
        }

        let oid = git::read_head_oid(&self.repo).map_err(|error| WriteError {
            kind: WriteErrorKind::Other,
            context: "commit read-back",
            message: format!(
                "commit succeeded but reading new HEAD failed (commit may have completed): {error}"
            ),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: None,
            stderr: String::new(),
        })?;
        let final_message =
            git::read_head_message(&self.repo).map_err(|error| WriteError {
                kind: WriteErrorKind::Other,
                context: "commit read-back",
                message: format!(
                    "commit succeeded but reading final message failed (commit may have completed): {error}"
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            })?;
        Ok((CommitOutcome { oid, final_message }, stdout))
    }
}

fn commit_argv_for(
    repo: &Path,
    message_file: &Path,
    amend: bool,
    allow_empty: bool,
    sign: Option<bool>,
) -> Vec<String> {
    let mut argv = vec![
        "git".to_owned(),
        "-C".to_owned(),
        path_arg(repo),
        "-c".to_owned(),
        "core.editor=true".to_owned(),
        "commit".to_owned(),
    ];
    argv.extend(commit_sign_args(sign));
    if amend {
        argv.push("--amend".to_owned());
    }
    if allow_empty {
        argv.push("--allow-empty".to_owned());
    }
    argv.push("-F".to_owned());
    argv.push(path_arg(message_file));
    argv
}

fn path_arg(path: &Path) -> String {
    path.as_os_str().to_string_lossy().into_owned()
}

fn op_name(op: &WriteOp) -> &'static str {
    match op {
        WriteOp::Stage { .. } => "Stage",
        WriteOp::Unstage { .. } => "Unstage",
        WriteOp::Commit { .. } => "Commit",
        WriteOp::CheckoutBranch { .. } => "CheckoutBranch",
        WriteOp::CreateBranch { .. } => "CreateBranch",
        WriteOp::DeleteBranch { .. } => "DeleteBranch",
        WriteOp::Stash { .. } => "Stash",
        WriteOp::StashPop { .. } => "StashPop",
        WriteOp::Tag { .. } => "Tag",
    }
}

impl GitWriteEngine for GitCliWriteEngine {
    fn run(
        &self,
        op: WriteOp,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<WriteOutcome, WriteError> {
        match op {
            WriteOp::Commit {
                message_file,
                allow_empty,
            } => {
                let argv = commit_argv_for(&self.repo, &message_file, false, allow_empty, None);
                crate::safety::preflight_write(&self.repo, "commit")?;
                on_event(WriteEvent::Command { argv: argv.clone() });
                let started = Instant::now();
                let (outcome, stdout) = self.execute_commit_argv(&argv)?;
                let elapsed_ms = started.elapsed().as_millis();
                on_event(WriteEvent::CommandDone { argv, elapsed_ms });
                let oid = Oid::from_hex(&outcome.oid).map_err(|error| WriteError {
                    kind: WriteErrorKind::Other,
                    context: "commit read-back",
                    message: format!("invalid HEAD oid returned by git: {error}"),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: None,
                    stderr: String::new(),
                })?;
                Ok(WriteOutcome {
                    new_head: Some(oid),
                    stdout,
                })
            }
            WriteOp::CheckoutBranch { name } => {
                let argv = self.checkout_branch_argv(&name);
                let outcome = self.execute_checkout_branch(
                    &argv,
                    &name,
                    BranchOpOptions::default(),
                    on_event,
                )?;
                Ok(WriteOutcome {
                    new_head: Some(outcome.head),
                    stdout: outcome.stdout,
                })
            }
            WriteOp::CreateBranch { name, start } => {
                let start_arg = start.map(|oid| oid.to_string());
                let argv = self.create_branch_argv(&name, start_arg.as_deref());
                self.execute_create_branch(&argv, &name, start_arg.as_deref(), on_event)
                    .map_err(WriteError::from)
            }
            WriteOp::DeleteBranch { name, force } => {
                let argv = self.delete_branch_argv(&name, force);
                self.execute_delete_branch(&argv, &name, on_event)
                    .map_err(WriteError::from)
            }
            WriteOp::Stash {
                include_untracked,
                message,
            } => {
                let options = StashPushOptions {
                    include_untracked,
                    message,
                    paths: Vec::new(),
                };
                let result = self
                    .execute_stash_push(options, on_event)
                    .map_err(WriteError::from)?;
                Ok(WriteOutcome {
                    new_head: None,
                    stdout: result.stdout().to_owned(),
                })
            }
            WriteOp::StashPop { stash_ref } => {
                let result = self
                    .execute_stash_apply(stash_ref.as_deref(), StashOperation::Pop, on_event)
                    .map_err(WriteError::from)?;
                match result {
                    StashApplyResult::Applied(outcome) => Ok(WriteOutcome {
                        new_head: None,
                        stdout: outcome.stdout,
                    }),
                    StashApplyResult::Conflict(conflict) => {
                        Err(stash_conflict_write_error(&conflict))
                    }
                }
            }
            WriteOp::Tag {
                name,
                annotate,
                target,
                message_file,
            } => {
                let outcome = self
                    .execute_create_tag_file(
                        &name,
                        target,
                        annotate,
                        message_file.as_deref(),
                        on_event,
                    )
                    .map_err(WriteError::from)?;
                Ok(WriteOutcome {
                    new_head: None,
                    stdout: outcome.stdout,
                })
            }
            other => Err(WriteError {
                kind: WriteErrorKind::Other,
                context: "run",
                message: format!(
                    "write op {} is not implemented in git-write yet (Stage/Unstage await a later issue)",
                    op_name(&other)
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            }),
        }
    }

    fn plan(&self, op: &WriteOp) -> Vec<Vec<String>> {
        match op {
            WriteOp::Commit {
                message_file,
                allow_empty,
            } => {
                vec![commit_argv_for(
                    &self.repo,
                    message_file,
                    false,
                    *allow_empty,
                    None,
                )]
            }
            WriteOp::CheckoutBranch { name } => vec![self.checkout_branch_argv(name)],
            WriteOp::CreateBranch { name, start } => {
                let start_arg = start.map(|oid| oid.to_string());
                vec![self.create_branch_argv(name, start_arg.as_deref())]
            }
            WriteOp::DeleteBranch { name, force } => {
                vec![self.delete_branch_argv(name, *force)]
            }
            WriteOp::Stash {
                include_untracked,
                message,
            } => vec![self.stash_push_argv(&StashPushOptions {
                include_untracked: *include_untracked,
                message: message.clone(),
                paths: Vec::new(),
            })],
            WriteOp::StashPop { stash_ref } => vec![
                self.stash_pop_argv(
                    stash_ref
                        .as_deref()
                        .unwrap_or(crate::stash::DEFAULT_STASH_REF),
                ),
            ],
            WriteOp::Tag {
                name,
                annotate,
                target,
                message_file,
            } => vec![self.create_tag_file_argv(
                name,
                target.as_ref(),
                *annotate,
                message_file.as_deref(),
            )],
            _ => Vec::new(),
        }
    }
}

fn stash_conflict_write_error(conflict: &StashConflict) -> WriteError {
    let paths = conflict.paths();
    let preservation = if conflict.stash_preserved {
        format!(
            "stash preserved (still in git stash list as {})",
            conflict.stash_ref
        )
    } else {
        format!(
            "stash was not found in git stash list as {}",
            conflict.stash_ref
        )
    };
    WriteError {
        kind: WriteErrorKind::Conflict,
        context: "stash pop",
        message: format!(
            "git stash pop conflicted on {} path(s): {}; {preservation}",
            paths.len(),
            paths.join(", ")
        ),
        lock_conflict: false,
        hook_rejected: None,
        exit_code: conflict.exit_code,
        stderr: git::combine_output(&conflict.stdout, &conflict.stderr),
    }
}
