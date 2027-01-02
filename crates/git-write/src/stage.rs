//! Stage / Unstage 写路径（issue #112 核心部分）：暂存、取消暂存与全量暂存/取消暂存。
//!
//! 所有操作经系统 `git` CLI 子进程执行，argv 数组传参，绝不拼 shell 字符串；
//! 子进程固定 `GIT_TERMINAL_PROMPT=0`、`GIT_EDITOR=true`、`GIT_SEQUENCE_EDITOR=true`。
//! 路径集一律以 `--` 与选项分隔；永不传递 `-f` / `--force`（被 `.gitignore`
//! 忽略的路径会被 git 拒绝并映射 `Precondition`，绝不 force 添加）。
//!
//! 语义（真实 git 2.55.0.windows.3 实测，见 `tests/stage_e2e.rs` 与 README）：
//! - `stage_paths` → `git -C <repo> add -A -- <paths...>`：覆盖修改、未跟踪新增、
//!   删除与改名（改名需把旧路径与新路径都给到路径集，或使用 `stage_all`）；
//!   只影响路径集匹配的工作区/索引条目；
//! - `stage_all` → `git -C <repo> add -A`：整个工作区（不传 pathspec），遵守
//!   `.gitignore`；
//! - `unstage_paths`（已出生 HEAD）→ `git -C <repo> restore --staged -- <paths...>`：
//!   把索引条目恢复到 `HEAD`，工作区内容不变；
//! - **unborn HEAD**（`git init` 后尚无提交）时 `git restore --staged` 报
//!   `fatal: could not resolve 'HEAD'`，因此改用
//!   `git -C <repo> reset -q -- <paths...>`（无 revision 参数，git 自 1.8.3 起在
//!   unborn 分支上按空树重置索引，不触碰工作区；已出生分支上等价于 `reset -q HEAD --`）。
//!   不选 `git rm --cached -r --`：当暂存内容与工作区不同时它要求 `-f` 才肯删除，
//!   而本 crate 绝不 force；
//! - `unstage_all`：已出生 `git -C <repo> restore --staged -- .`，unborn
//!   `git -C <repo> reset -q -- .`；两种情况都保留工作区文件与未跟踪文件。

use std::path::{Path, PathBuf};
use std::time::Instant;

use git_engine::{WriteError, WriteErrorKind, WriteEvent};

use crate::engine::GitCliWriteEngine;
use crate::error::StageError;
use crate::git;

/// `stage_paths` / `stage_all` 成功结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageOutcome {
    /// `git add` stdout（成功时通常为空）。
    pub stdout: String,
}

/// `unstage_paths` / `unstage_all` 成功结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnstageOutcome {
    /// `git restore` / `git reset` stdout（成功时通常为空）。
    pub stdout: String,
}

/// `stage_paths` 的精确 argv：`git -C <repo> add -A -- <paths...>`。
///
/// 纯函数：不做参数校验（执行时由 [`stage_paths`] 在 spawn 前校验）。
/// 每个路径是独立 argv 元素，`--` 之后的 `-` 开头文件名不会被当作选项。
pub fn stage_paths_argv(repo: &Path, paths: &[PathBuf]) -> Vec<String> {
    let mut argv = git::base_argv(repo, "add");
    argv.push("-A".to_owned());
    argv.push("--".to_owned());
    argv.extend(paths.iter().map(|path| path_arg(path)));
    argv
}

/// `stage_all` 的精确 argv：`git -C <repo> add -A`（整个工作区，无 pathspec）。
pub fn stage_all_argv(repo: &Path) -> Vec<String> {
    let mut argv = git::base_argv(repo, "add");
    argv.push("-A".to_owned());
    argv
}

/// 已出生 HEAD 下 `unstage_paths` 的精确 argv：
/// `git -C <repo> restore --staged -- <paths...>`。
///
/// 纯函数；unborn HEAD 的回退 argv 见 [`unstage_paths_unborn_argv`]。
pub fn unstage_paths_argv(repo: &Path, paths: &[PathBuf]) -> Vec<String> {
    let mut argv = git::base_argv(repo, "restore");
    argv.push("--staged".to_owned());
    argv.push("--".to_owned());
    argv.extend(paths.iter().map(|path| path_arg(path)));
    argv
}

/// unborn HEAD 下 `unstage_paths` 的回退精确 argv：
/// `git -C <repo> reset -q -- <paths...>`（不显式引用 `HEAD`，不触碰工作区，不 force）。
pub fn unstage_paths_unborn_argv(repo: &Path, paths: &[PathBuf]) -> Vec<String> {
    let mut argv = git::base_argv(repo, "reset");
    argv.push("-q".to_owned());
    argv.push("--".to_owned());
    argv.extend(paths.iter().map(|path| path_arg(path)));
    argv
}

/// 已出生 HEAD 下 `unstage_all` 的精确 argv：
/// `git -C <repo> restore --staged -- .`。
pub fn unstage_all_argv(repo: &Path) -> Vec<String> {
    let mut argv = git::base_argv(repo, "restore");
    argv.push("--staged".to_owned());
    argv.push("--".to_owned());
    argv.push(".".to_owned());
    argv
}

/// unborn HEAD 下 `unstage_all` 的回退精确 argv：
/// `git -C <repo> reset -q -- .`。
pub fn unstage_all_unborn_argv(repo: &Path) -> Vec<String> {
    let mut argv = git::base_argv(repo, "reset");
    argv.push("-q".to_owned());
    argv.push("--".to_owned());
    argv.push(".".to_owned());
    argv
}

/// 暂存指定路径集（`git -C <repo> add -A -- <paths...>`）。
///
/// 覆盖修改、未跟踪新增、删除与改名；不改动路径集之外的文件/索引条目。
/// 空路径列表、空路径、含 NUL 或 `:` 开头的 pathspec magic 在 spawn 前拒绝；
/// 不存在/仓库外/被 `.gitignore` 忽略的路径由 git 拒绝并映射
/// [`WriteErrorKind::Precondition`]（永不 force）。
pub fn stage_paths(repo: &Path, paths: &[PathBuf]) -> Result<StageOutcome, StageError> {
    GitCliWriteEngine::new(repo).stage_paths(paths)
}

/// 暂存整个工作区（`git -C <repo> add -A`），遵守 `.gitignore`。
pub fn stage_all(repo: &Path) -> Result<StageOutcome, StageError> {
    GitCliWriteEngine::new(repo).stage_all()
}

/// 取消暂存指定路径集（保留工作区改动）。
///
/// 已出生 HEAD：`git restore --staged -- <paths...>`；unborn HEAD：
/// `git reset -q -- <paths...>`（并先用只读 `git ls-files --cached -z` 校验每个
/// 路径至少匹配一个已暂存条目，以避免 `git reset` 对未匹配 pathspec 静默成功）。
pub fn unstage_paths(repo: &Path, paths: &[PathBuf]) -> Result<UnstageOutcome, StageError> {
    GitCliWriteEngine::new(repo).unstage_paths(paths)
}

/// 取消暂存整个工作区（索引恢复为 `HEAD`；unborn HEAD 恢复为空索引），
/// 工作区与未跟踪文件保持不变。
pub fn unstage_all(repo: &Path) -> Result<UnstageOutcome, StageError> {
    GitCliWriteEngine::new(repo).unstage_all()
}

impl GitCliWriteEngine {
    /// [`stage_paths_argv`] 的引擎方法版本。
    pub fn stage_paths_argv(&self, paths: &[PathBuf]) -> Vec<String> {
        stage_paths_argv(self.repo(), paths)
    }

    /// [`stage_all_argv`] 的引擎方法版本。
    pub fn stage_all_argv(&self) -> Vec<String> {
        stage_all_argv(self.repo())
    }

    /// [`unstage_paths_argv`] 的引擎方法版本（已出生 HEAD 主命令）。
    pub fn unstage_paths_argv(&self, paths: &[PathBuf]) -> Vec<String> {
        unstage_paths_argv(self.repo(), paths)
    }

    /// [`unstage_paths_unborn_argv`] 的引擎方法版本（unborn HEAD 回退命令）。
    pub fn unstage_paths_unborn_argv(&self, paths: &[PathBuf]) -> Vec<String> {
        unstage_paths_unborn_argv(self.repo(), paths)
    }

    /// [`unstage_all_argv`] 的引擎方法版本（已出生 HEAD 主命令）。
    pub fn unstage_all_argv(&self) -> Vec<String> {
        unstage_all_argv(self.repo())
    }

    /// [`unstage_all_unborn_argv`] 的引擎方法版本（unborn HEAD 回退命令）。
    pub fn unstage_all_unborn_argv(&self) -> Vec<String> {
        unstage_all_unborn_argv(self.repo())
    }

    /// 暂存指定路径集；见 [`stage_paths`]。
    pub fn stage_paths(&self, paths: &[PathBuf]) -> Result<StageOutcome, StageError> {
        self.execute_stage_paths(paths, &mut |_| {})
    }

    /// 暂存整个工作区；见 [`stage_all`]。
    pub fn stage_all(&self) -> Result<StageOutcome, StageError> {
        self.execute_stage_all(&mut |_| {})
    }

    /// 取消暂存指定路径集；见 [`unstage_paths`]。
    pub fn unstage_paths(&self, paths: &[PathBuf]) -> Result<UnstageOutcome, StageError> {
        self.execute_unstage_paths(paths, &mut |_| {})
    }

    /// 取消暂存整个工作区；见 [`unstage_all`]。
    pub fn unstage_all(&self) -> Result<UnstageOutcome, StageError> {
        self.execute_unstage_all(&mut |_| {})
    }

    pub(crate) fn execute_stage_paths(
        &self,
        paths: &[PathBuf],
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<StageOutcome, StageError> {
        validate_paths(paths, "stage")?;
        preflight(self.repo(), "stage")?;
        let argv = stage_paths_argv(self.repo(), paths);
        let stdout = run_stage_command(argv, "stage", paths, on_event)?;
        Ok(StageOutcome { stdout })
    }

    pub(crate) fn execute_stage_all(
        &self,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<StageOutcome, StageError> {
        preflight(self.repo(), "stage")?;
        let argv = stage_all_argv(self.repo());
        let stdout = run_stage_command(argv, "stage", &[], on_event)?;
        Ok(StageOutcome { stdout })
    }

    pub(crate) fn execute_unstage_paths(
        &self,
        paths: &[PathBuf],
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<UnstageOutcome, StageError> {
        validate_paths(paths, "unstage")?;
        preflight(self.repo(), "unstage")?;
        let unborn = head_is_unborn(self.repo(), "unstage")?;
        let argv = if unborn {
            ensure_unborn_paths_are_staged(self.repo(), paths)?;
            unstage_paths_unborn_argv(self.repo(), paths)
        } else {
            unstage_paths_argv(self.repo(), paths)
        };
        let stdout = run_stage_command(argv, "unstage", paths, on_event)?;
        Ok(UnstageOutcome { stdout })
    }

    pub(crate) fn execute_unstage_all(
        &self,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<UnstageOutcome, StageError> {
        preflight(self.repo(), "unstage")?;
        let unborn = head_is_unborn(self.repo(), "unstage")?;
        let argv = if unborn {
            unstage_all_unborn_argv(self.repo())
        } else {
            unstage_all_argv(self.repo())
        };
        let stdout = run_stage_command(argv, "unstage", &[], on_event)?;
        Ok(UnstageOutcome { stdout })
    }
}

/// `plan(&WriteOp::Stage { paths })` 的 argv：路径校验失败时返回 `None`
/// （执行会直接报 `Precondition`，不产生任何 git 命令）。
pub(crate) fn stage_plan_argv(repo: &Path, paths: &[PathBuf]) -> Option<Vec<String>> {
    validate_paths(paths, "stage").ok()?;
    Some(stage_paths_argv(repo, paths))
}

/// `plan(&WriteOp::Unstage { paths })` 的 argv：路径校验失败时返回 `None`；
/// 与执行一致地只读探测 HEAD 是否 unborn 以选择 `restore` 或 `reset` 回退。
pub(crate) fn unstage_plan_argv(repo: &Path, paths: &[PathBuf]) -> Option<Vec<String>> {
    validate_paths(paths, "unstage").ok()?;
    let unborn = head_is_unborn(repo, "unstage").unwrap_or(false);
    Some(if unborn {
        unstage_paths_unborn_argv(repo, paths)
    } else {
        unstage_paths_argv(repo, paths)
    })
}

fn inspect_head(repo: &Path, context: &'static str) -> Result<git::GitCapture, StageError> {
    git::run_git_in(repo, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .map_err(|error| spawn_failure(context, error))
}

/// HEAD 是否未出生（尚无提交）。`git rev-parse --verify --quiet HEAD` 在 unborn
/// 分支上退出 1 且无输出；其它非零退出码（如非 git 仓库 128）返回错误。
fn head_is_unborn(repo: &Path, context: &'static str) -> Result<bool, StageError> {
    let capture = inspect_head(repo, context)?;
    if capture.success {
        return Ok(false);
    }
    if capture.exit_code == Some(1) {
        return Ok(true);
    }
    let summary = git::first_nonempty_line(&capture.stderr)
        .or_else(|| git::first_nonempty_line(&capture.stdout))
        .unwrap_or("no output");
    Err(StageError::Failed {
        error: Box::new(WriteError {
            kind: WriteErrorKind::Other,
            context,
            message: format!(
                "git {context} failed: cannot determine whether HEAD is unborn{}: {summary}",
                exit_suffix(capture.exit_code)
            ),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: capture.exit_code,
            stderr: capture.stderr,
        }),
    })
}

/// unborn HEAD 下 `git reset -- <paths>` 对未匹配的 pathspec 静默成功（退出 0），
/// 与已出生 HEAD 下 `git restore --staged` 的报错语义不一致；这里用只读
/// `git ls-files --cached -z -- <path>` 逐路径确认它在索引中至少匹配一个已暂存
/// 条目，否则返回与 `restore` 一致的前置条件错误。
fn ensure_unborn_paths_are_staged(repo: &Path, paths: &[PathBuf]) -> Result<(), StageError> {
    for path in paths {
        let raw = path_arg(path);
        let capture = git::run_git_in(repo, &["ls-files", "--cached", "-z", "--", raw.as_str()])
            .map_err(|error| spawn_failure("unstage", error))?;
        if !capture.success {
            let summary = git::first_nonempty_line(&capture.stderr)
                .or_else(|| git::first_nonempty_line(&capture.stdout))
                .unwrap_or("no output");
            return Err(StageError::Failed {
                error: Box::new(WriteError {
                    kind: WriteErrorKind::Other,
                    context: "unstage",
                    message: format!(
                        "git unstage failed: cannot inspect index entries for {raw}{}: {summary}",
                        exit_suffix(capture.exit_code)
                    ),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: capture.exit_code,
                    stderr: capture.stderr,
                }),
            });
        }
        if capture.stdout.is_empty() {
            return Err(StageError::PathsRejected {
                context: "unstage",
                paths: vec![path.clone()],
                stderr: format!(
                    "error: pathspec '{raw}' did not match any file(s) known to git (unborn HEAD: no staged entry matches this path)"
                ),
            });
        }
    }
    Ok(())
}

fn validate_paths(paths: &[PathBuf], context: &'static str) -> Result<(), StageError> {
    if paths.is_empty() {
        let whole = if context == "stage" {
            "stage_all"
        } else {
            "unstage_all"
        };
        return Err(StageError::InvalidPath {
            context,
            reason: format!(
                "path list must not be empty; use {whole}() for the whole worktree (an empty path list never widens scope)"
            ),
        });
    }
    for path in paths {
        let raw = path.to_string_lossy();
        if raw.is_empty() {
            return Err(StageError::InvalidPath {
                context,
                reason: "path must not be empty".to_owned(),
            });
        }
        if raw.contains('\0') {
            return Err(StageError::InvalidPath {
                context,
                reason: format!("path must not contain NUL: {raw:?}"),
            });
        }
        if raw.starts_with(':') {
            return Err(StageError::InvalidPath {
                context,
                reason: format!(
                    "pathspec magic (leading ':') is not supported: {raw:?}; pass plain repository file/directory paths"
                ),
            });
        }
    }
    Ok(())
}

fn preflight(repo: &Path, context: &'static str) -> Result<(), StageError> {
    crate::safety::preflight_write(repo, context).map_err(|error| StageError::Failed {
        error: Box::new(error),
    })
}

fn run_stage_command(
    argv: Vec<String>,
    context: &'static str,
    paths: &[PathBuf],
    on_event: &mut dyn FnMut(WriteEvent),
) -> Result<String, StageError> {
    on_event(WriteEvent::Command { argv: argv.clone() });
    let started = Instant::now();
    let output = git::run_write_command(&argv).map_err(|error| spawn_failure(context, error))?;
    if !output.success {
        return Err(classify_failure(context, paths, &output));
    }
    on_event(WriteEvent::CommandDone {
        argv,
        elapsed_ms: started.elapsed().as_millis(),
    });
    Ok(output.stdout)
}

fn path_arg(path: &Path) -> String {
    path.as_os_str().to_string_lossy().into_owned()
}

fn spawn_failure(context: &'static str, error: std::io::Error) -> StageError {
    StageError::Failed {
        error: Box::new(WriteError {
            kind: WriteErrorKind::Spawn,
            context,
            message: format!("failed to spawn git {context}: {error}"),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: None,
            stderr: String::new(),
        }),
    }
}

fn classify_failure(
    context: &'static str,
    paths: &[PathBuf],
    output: &git::WriteCommandOutput,
) -> StageError {
    let lower = format!("{}\n{}", output.stderr, output.stdout).to_ascii_lowercase();
    if git::is_lock_conflict(&lower) {
        let summary = git::first_nonempty_line(&output.stderr)
            .or_else(|| git::first_nonempty_line(&output.stdout))
            .unwrap_or("no output");
        let hint = git::lock_conflict_hint(
            git::extract_lock_path(&output.stdout, &output.stderr).as_deref(),
        );
        return StageError::Failed {
            error: Box::new(WriteError {
                kind: WriteErrorKind::LockConflict,
                context,
                message: format!(
                    "git {context} failed{}: {summary}{hint}",
                    exit_suffix(output.exit_code)
                ),
                lock_conflict: true,
                hook_rejected: None,
                exit_code: output.exit_code,
                stderr: output.stderr.clone(),
            }),
        };
    }
    if git::is_permission_failure(&lower) {
        let summary = git::first_nonempty_line(&output.stderr)
            .or_else(|| git::first_nonempty_line(&output.stdout))
            .unwrap_or("no output");
        return StageError::Failed {
            error: Box::new(WriteError {
                kind: WriteErrorKind::Other,
                context,
                message: format!(
                    "git {context} failed{}: {summary}{}",
                    exit_suffix(output.exit_code),
                    git::permission_hint()
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: output.exit_code,
                stderr: output.stderr.clone(),
            }),
        };
    }
    if is_path_rejection(&lower) {
        return StageError::PathsRejected {
            context,
            paths: paths.to_vec(),
            stderr: git::combine_output(&output.stdout, &output.stderr)
                .trim()
                .to_owned(),
        };
    }
    let summary = git::first_nonempty_line(&output.stderr)
        .or_else(|| git::first_nonempty_line(&output.stdout))
        .unwrap_or("no output");
    StageError::Failed {
        error: Box::new(WriteError {
            kind: WriteErrorKind::Other,
            context,
            message: format!(
                "git {context} failed{}: {summary}",
                exit_suffix(output.exit_code)
            ),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: output.exit_code,
            stderr: output.stderr.clone(),
        }),
    }
}

fn is_path_rejection(lower: &str) -> bool {
    [
        "pathspec",
        "did not match any files",
        "did not match any file(s) known to git",
        "outside repository",
        "ignored by one of your .gitignore files",
        "the following paths are ignored",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn exit_suffix(exit_code: Option<i32>) -> String {
    exit_code
        .map(|code| format!(" (exit {code})"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn stage_argv_exact_and_paths_stay_single_elements() {
        let repo = Path::new("C:/repo");
        let paths = vec![
            PathBuf::from("a.txt"),
            PathBuf::from("dir with space/b.txt"),
            PathBuf::from("-dash.txt"),
        ];
        assert_eq!(
            stage_paths_argv(repo, &paths),
            strings(&[
                "git",
                "-C",
                "C:/repo",
                "add",
                "-A",
                "--",
                "a.txt",
                "dir with space/b.txt",
                "-dash.txt",
            ])
        );
        assert_eq!(
            stage_all_argv(repo),
            strings(&["git", "-C", "C:/repo", "add", "-A"])
        );
    }

    #[test]
    fn unstage_argv_exact_for_born_and_unborn() {
        let repo = Path::new("C:/repo");
        let paths = vec![PathBuf::from("a.txt"), PathBuf::from("-b.txt")];
        assert_eq!(
            unstage_paths_argv(repo, &paths),
            strings(&[
                "git", "-C", "C:/repo", "restore", "--staged", "--", "a.txt", "-b.txt",
            ])
        );
        assert_eq!(
            unstage_paths_unborn_argv(repo, &paths),
            strings(&[
                "git", "-C", "C:/repo", "reset", "-q", "--", "a.txt", "-b.txt",
            ])
        );
        assert_eq!(
            unstage_all_argv(repo),
            strings(&["git", "-C", "C:/repo", "restore", "--staged", "--", "."])
        );
        assert_eq!(
            unstage_all_unborn_argv(repo),
            strings(&["git", "-C", "C:/repo", "reset", "-q", "--", "."])
        );
    }

    #[test]
    fn invalid_path_lists_are_rejected_before_spawn() {
        assert!(matches!(
            validate_paths(&[], "stage"),
            Err(StageError::InvalidPath { .. })
        ));
        assert!(matches!(
            validate_paths(&[PathBuf::from("")], "unstage"),
            Err(StageError::InvalidPath { .. })
        ));
        assert!(matches!(
            validate_paths(&[PathBuf::from("a\0b")], "stage"),
            Err(StageError::InvalidPath { .. })
        ));
        assert!(matches!(
            validate_paths(&[PathBuf::from(":(exclude)a.txt")], "stage"),
            Err(StageError::InvalidPath { .. })
        ));
        assert!(validate_paths(&[PathBuf::from("ok.txt")], "stage").is_ok());
        assert!(validate_paths(&[PathBuf::from("-dash.txt")], "stage").is_ok());
    }
}
