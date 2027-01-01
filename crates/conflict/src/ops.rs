//! 显式落盘 / 暂存 / 继续 / 中止操作。
//!
//! 安全不变量：任何函数都不会隐式执行 `git add` / `--continue` / `--abort`：
//! - [`apply_resolution`] / [`apply_deletion`] / [`apply_resolved_file`] 只改工作区；
//! - [`stage_resolved`] 才执行 `git add -- <path>`；
//! - [`continue_operation`] / [`abort_operation`] 只在调用者显式调用时运行对应 git 命令。

use std::fs;
use std::path::{Component, Path};

use crate::error::ConflictError;
use crate::git::{argv_strings, run_git_checked, RawGitOutput};
use crate::merge::ResolvedFile;
use crate::state::{detect_conflict_state, OperationKind};

/// 显式 git 写命令（stage / continue / abort）的执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutcome {
    /// 实际执行的 argv 数组（不含 `git` 本身之外的环境）。
    pub argv: Vec<String>,
    /// 标准输出。
    pub stdout: String,
    /// 标准错误。
    pub stderr: String,
}

impl CommandOutcome {
    /// 空格拼接的可读命令（仅用于日志/展示，实际执行始终是 argv 数组）。
    pub fn command_line(&self) -> String {
        self.argv.join(" ")
    }
}

fn outcome_from_raw(args: &[&str], raw: RawGitOutput) -> CommandOutcome {
    CommandOutcome {
        argv: argv_strings(args),
        stdout: String::from_utf8_lossy(&raw.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&raw.stderr).into_owned(),
    }
}

fn validate_repo_relative_path(path: &str) -> Result<(), ConflictError> {
    if path.is_empty() {
        return Err(ConflictError::InvalidPath {
            path: path.to_string(),
            reason: "path is empty",
        });
    }
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return Err(ConflictError::InvalidPath {
            path: path.to_string(),
            reason: "path is absolute",
        });
    }
    for component in candidate.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {
                return Err(ConflictError::InvalidPath {
                    path: path.to_string(),
                    reason: "path contains '.' component",
                });
            }
            Component::ParentDir => {
                return Err(ConflictError::InvalidPath {
                    path: path.to_string(),
                    reason: "path contains '..' component",
                });
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(ConflictError::InvalidPath {
                    path: path.to_string(),
                    reason: "path is absolute",
                });
            }
        }
    }
    Ok(())
}

/// 仅把解析后的文本写入工作区文件，**绝不 stage**。
///
/// 调用后该路径仍保持未合并冲突状态（modify/modify 下 `git status --porcelain`
/// 仍为 `UU`），直到调用者显式调用 [`stage_resolved`]。
pub fn apply_resolution(repo: &Path, path: &str, content: &str) -> Result<(), ConflictError> {
    validate_repo_relative_path(path)?;
    let target = repo.join(path);
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| ConflictError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    fs::write(&target, content).map_err(|source| ConflictError::Io {
        path: target,
        source,
    })
}

/// 仅从工作区删除文件，**绝不 stage**（用于把 delete/modify 冲突解析为删除）。
///
/// 文件已不存在时视为成功。
pub fn apply_deletion(repo: &Path, path: &str) -> Result<(), ConflictError> {
    validate_repo_relative_path(path)?;
    let target = repo.join(path);
    match fs::remove_file(&target) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ConflictError::Io {
            path: target,
            source,
        }),
    }
}

/// 把 [`ResolvedFile`] 显式落到工作区（不 stage）：删除或写入内容。
///
/// `ResolvedFile.complete == false` 时拒绝落盘，避免把半成品冲突标记写入文件。
pub fn apply_resolved_file(repo: &Path, resolved: &ResolvedFile) -> Result<(), ConflictError> {
    if !resolved.complete {
        return Err(ConflictError::UnresolvedHunks {
            path: resolved.path.clone(),
            hunk_ids: resolved.unresolved_hunks.clone(),
        });
    }
    if resolved.deleted {
        apply_deletion(repo, &resolved.path)
    } else {
        apply_resolution(repo, &resolved.path, &resolved.content)
    }
}

/// 显式执行 `git add -- <path>`（只暂存这一个路径）。
pub fn stage_resolved(repo: &Path, path: &str) -> Result<CommandOutcome, ConflictError> {
    validate_repo_relative_path(path)?;
    let args = ["add", "--", path];
    let raw = run_git_checked(repo, &args, &[])?;
    Ok(outcome_from_raw(&args, raw))
}

fn verify_operation(repo: &Path, requested: OperationKind) -> Result<(), ConflictError> {
    match detect_conflict_state(repo)? {
        Some(state) if state.kind == requested => Ok(()),
        Some(state) => Err(ConflictError::OperationMismatch {
            requested,
            detected: state.kind,
        }),
        None => Err(ConflictError::NoOperationInProgress {
            repo: repo.to_path_buf(),
            requested,
        }),
    }
}

/// 显式继续进行中的操作（`git rebase --continue` / `git merge --continue` /
/// `git cherry-pick --continue` / `git revert --continue`）。
///
/// 只会在调用者显式调用时执行；内部自动设置 `GIT_EDITOR=true`（及 rebase 的
/// `GIT_SEQUENCE_EDITOR=true`）以避免非交互环境等待编辑器。
/// 操作类型不匹配或当前无该操作时返回错误，不执行任何命令。
pub fn continue_operation(
    repo: &Path,
    kind: OperationKind,
) -> Result<CommandOutcome, ConflictError> {
    verify_operation(repo, kind)?;
    let args: &[&str] = match kind {
        OperationKind::Merge => &["merge", "--continue"],
        OperationKind::Rebase => &["rebase", "--continue"],
        OperationKind::CherryPick => &["cherry-pick", "--continue"],
        OperationKind::Revert => &["revert", "--continue"],
    };
    let extra_env: &[(&str, &str)] = match kind {
        OperationKind::Merge => &[("GIT_EDITOR", "true"), ("GIT_MERGE_AUTOEDIT", "no")],
        OperationKind::Rebase => &[
            ("GIT_EDITOR", "true"),
            ("GIT_SEQUENCE_EDITOR", "true"),
        ],
        OperationKind::CherryPick | OperationKind::Revert => &[("GIT_EDITOR", "true")],
    };
    let raw = run_git_checked(repo, args, extra_env)?;
    Ok(outcome_from_raw(args, raw))
}

/// 显式中止进行中的操作（`git rebase --abort` / `git merge --abort` /
/// `git cherry-pick --abort` / `git revert --abort`）。
///
/// 只会在调用者显式调用时执行；操作类型不匹配或当前无该操作时返回错误。
pub fn abort_operation(
    repo: &Path,
    kind: OperationKind,
) -> Result<CommandOutcome, ConflictError> {
    verify_operation(repo, kind)?;
    let args: &[&str] = match kind {
        OperationKind::Merge => &["merge", "--abort"],
        OperationKind::Rebase => &["rebase", "--abort"],
        OperationKind::CherryPick => &["cherry-pick", "--abort"],
        OperationKind::Revert => &["revert", "--abort"],
    };
    let raw = run_git_checked(repo, args, &[])?;
    Ok(outcome_from_raw(args, raw))
}
