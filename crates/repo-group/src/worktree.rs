//! Worktree 管理：列表、add（已有分支 / 新建分支）、remove、prune、
//! lock（带 reason）/ unlock、分支占用冲突标注、跨 worktree 批量操作。
//!
//! 所有操作经 `git -C <repo> worktree ...` CLI（argv 数组，无 shell 拼接），
//! 路径参数一律以 `--` 分隔，永不传 `--force` / `-f`。每个操作在对应仓库
//! gitdir 的串行区内执行（见 [`crate::GitExecutor::serialized`]）。

use std::path::{Path, PathBuf};

use crate::error::GroupError;
use crate::git::{CommandOutcome, GitExecutor, LockedRepo};
use crate::model::{
    BranchOccupant, RepoGroup, WorktreeAddBranch, WorktreeAddOptions, WorktreeInfo,
};
use crate::parse::parse_worktree_list;

/// Worktree 管理器。
#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo: PathBuf,
    executor: GitExecutor,
}

impl WorktreeManager {
    /// 使用默认执行器（`git` + 进程级全局 gitdir 锁）打开仓库。
    pub fn new(repo: impl Into<PathBuf>) -> Self {
        Self::with_executor(repo, GitExecutor::new())
    }

    /// 使用指定执行器打开仓库（可带额外 `-c` 配置与独立锁表）。
    pub fn with_executor(repo: impl Into<PathBuf>, executor: GitExecutor) -> Self {
        Self {
            repo: repo.into(),
            executor,
        }
    }

    /// 仓库路径。
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// 底层执行器。
    pub fn executor(&self) -> &GitExecutor {
        &self.executor
    }

    /// `git -C <repo> worktree list --porcelain` 的精确 argv。
    pub fn list_argv(&self) -> Vec<String> {
        self.executor.argv(&self.repo, &worktree_list_raw_args())
    }

    /// `git -C <repo> worktree add ...` 的精确 argv。
    pub fn add_argv(&self, options: &WorktreeAddOptions) -> Result<Vec<String>, GroupError> {
        let raw = add_raw_args(options)?;
        Ok(self.executor.argv(&self.repo, &raw))
    }

    /// `git -C <repo> worktree remove -- <path>` 的精确 argv（无 force）。
    pub fn remove_argv(&self, path: &Path) -> Result<Vec<String>, GroupError> {
        let raw = remove_raw_args(path)?;
        Ok(self.executor.argv(&self.repo, &raw))
    }

    /// `git -C <repo> worktree prune` 的精确 argv（无 force）。
    pub fn prune_argv(&self) -> Vec<String> {
        self.executor.argv(&self.repo, &prune_raw_args())
    }

    /// `git -C <repo> worktree lock [--reason <reason>] -- <path>` 的精确 argv。
    pub fn lock_argv(&self, path: &Path, reason: Option<&str>) -> Result<Vec<String>, GroupError> {
        let raw = lock_raw_args(path, reason)?;
        Ok(self.executor.argv(&self.repo, &raw))
    }

    /// `git -C <repo> worktree unlock -- <path>` 的精确 argv。
    pub fn unlock_argv(&self, path: &Path) -> Result<Vec<String>, GroupError> {
        let raw = unlock_raw_args(path)?;
        Ok(self.executor.argv(&self.repo, &raw))
    }

    /// 列出仓库组内全部 worktree（含主 worktree、linked、bare/detached/locked/
    /// prunable 字段）。
    pub fn list(&self) -> Result<Vec<WorktreeInfo>, GroupError> {
        self.executor
            .serialized(&self.repo, |git| self.list_locked(git))
    }

    /// 列出所有检出分支的占用信息（分支 → worktree）。
    pub fn branch_occupants(&self) -> Result<Vec<BranchOccupant>, GroupError> {
        let worktrees = self.list()?;
        Ok(worktrees.into_iter().filter_map(branch_occupant).collect())
    }

    /// 查询指定分支是否被某 worktree 占用；未被占用返回 `Ok(None)`。
    pub fn branch_occupant(&self, branch: &str) -> Result<Option<BranchOccupant>, GroupError> {
        Ok(self
            .branch_occupants()?
            .into_iter()
            .find(|occupant| occupant.branch == branch))
    }

    /// 添加 worktree（已有分支或 `-b` 新建分支）。
    ///
    /// 预检：若目标分支已被任一 worktree 检出（含新建分支名与已占用分支
    /// 重名），返回 [`GroupError::BranchOccupied`]，不创建任何目录/分支。
    pub fn add(&self, options: &WorktreeAddOptions) -> Result<CommandOutcome, GroupError> {
        let raw = add_raw_args(options)?;
        self.executor.serialized(&self.repo, |git| {
            let worktrees = self.list_locked(git)?;
            let branch = options.branch_name();
            if let Some(occupant) = worktrees
                .iter()
                .find(|worktree| worktree.branch.as_deref() == Some(branch))
            {
                return Err(GroupError::BranchOccupied {
                    branch: branch.to_owned(),
                    worktree_path: occupant.path.clone(),
                });
            }
            git.run_checked(&raw)
        })
    }

    /// 移除 worktree（`git worktree remove -- <path>`；无 force：脏工作树由
    /// git 拒绝并归类为 [`crate::GitErrorKind::Precondition`]）。
    pub fn remove(&self, path: &Path) -> Result<CommandOutcome, GroupError> {
        let raw = remove_raw_args(path)?;
        self.executor.run(&self.repo, &raw)
    }

    /// 清理已不存在的 worktree 管理记录（`git worktree prune`）。
    pub fn prune(&self) -> Result<CommandOutcome, GroupError> {
        self.executor.run(&self.repo, &prune_raw_args())
    }

    /// 锁定 worktree（可选 `--reason <reason>`；显示在 `list()` 的 `locked` 字段）。
    pub fn lock(&self, path: &Path, reason: Option<&str>) -> Result<CommandOutcome, GroupError> {
        let raw = lock_raw_args(path, reason)?;
        self.executor.run(&self.repo, &raw)
    }

    /// 解锁 worktree。
    pub fn unlock(&self, path: &Path) -> Result<CommandOutcome, GroupError> {
        let raw = unlock_raw_args(path)?;
        self.executor.run(&self.repo, &raw)
    }

    fn list_locked(&self, git: &LockedRepo) -> Result<Vec<WorktreeInfo>, GroupError> {
        let output = git.run_checked(&worktree_list_raw_args())?;
        parse_worktree_list(&output.stdout)
    }
}

fn branch_occupant(worktree: WorktreeInfo) -> Option<BranchOccupant> {
    let branch = worktree.branch.clone()?;
    Some(BranchOccupant {
        branch,
        path: worktree.path,
        locked: worktree.locked,
        head: worktree.head,
    })
}

/// 跨 worktree 批量操作的单条目结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeBatchOutcome<T> {
    /// 被操作的 worktree 条目。
    pub worktree: WorktreeInfo,
    /// 该 worktree 上的操作结果。
    pub result: Result<T, GroupError>,
}

/// 对 [`RepoGroup`] 列表中的每个 worktree 依次执行操作；每次操作在对应
/// worktree 路径的 gitdir 串行区内执行（同组 worktree 共享 gitdir，因此彼此
/// 串行）。单条目失败只记录在对应结果中，不中断其余条目。
pub fn for_each_worktree<T, F>(
    group: &RepoGroup,
    executor: &GitExecutor,
    mut task: F,
) -> Vec<WorktreeBatchOutcome<T>>
where
    F: FnMut(&WorktreeInfo, &LockedRepo) -> Result<T, GroupError>,
{
    group
        .worktrees
        .iter()
        .map(|worktree| {
            let result = executor.serialized(&worktree.path, |git| task(worktree, git));
            WorktreeBatchOutcome {
                worktree: worktree.clone(),
                result,
            }
        })
        .collect()
}

/// 对 [`RepoGroup`] 中全部 worktree 执行同一条 git 命令（argv 数组，无 shell），
/// 逐 worktree 在 gitdir 串行区内运行并返回每个条目的 stdout/stderr。
pub fn run_git_across_worktrees(
    group: &RepoGroup,
    executor: &GitExecutor,
    args: &[String],
) -> Vec<WorktreeBatchOutcome<CommandOutcome>> {
    for_each_worktree(group, executor, |_, git| git.run_checked(args))
}

fn worktree_list_raw_args() -> Vec<String> {
    vec![
        "worktree".to_owned(),
        "list".to_owned(),
        "--porcelain".to_owned(),
    ]
}

fn add_raw_args(options: &WorktreeAddOptions) -> Result<Vec<String>, GroupError> {
    let path = validate_path(&options.path, "worktree add")?;
    let mut args = vec!["worktree".to_owned(), "add".to_owned()];
    match &options.branch {
        WorktreeAddBranch::Existing(name) => {
            validate_branch_name(name, "worktree add")?;
            args.push("--".to_owned());
            args.push(path);
            args.push(name.clone());
        }
        WorktreeAddBranch::New { name, start_point } => {
            validate_branch_name(name, "worktree add")?;
            if let Some(start_point) = start_point {
                validate_start_point(start_point, "worktree add")?;
            }
            args.push("-b".to_owned());
            args.push(name.clone());
            args.push("--".to_owned());
            args.push(path);
            if let Some(start_point) = start_point {
                args.push(start_point.clone());
            }
        }
    }
    Ok(args)
}

fn remove_raw_args(path: &Path) -> Result<Vec<String>, GroupError> {
    let path = validate_path(path, "worktree remove")?;
    Ok(vec![
        "worktree".to_owned(),
        "remove".to_owned(),
        "--".to_owned(),
        path,
    ])
}

fn prune_raw_args() -> Vec<String> {
    vec!["worktree".to_owned(), "prune".to_owned()]
}

fn lock_raw_args(path: &Path, reason: Option<&str>) -> Result<Vec<String>, GroupError> {
    let path = validate_path(path, "worktree lock")?;
    let mut args = vec!["worktree".to_owned(), "lock".to_owned()];
    if let Some(reason) = reason {
        if reason.is_empty() {
            return Err(GroupError::invalid(
                "worktree lock: reason must not be empty (pass None for no reason)",
            ));
        }
        if reason.contains('\0') {
            return Err(GroupError::invalid(
                "worktree lock: reason must not contain NUL",
            ));
        }
        args.push("--reason".to_owned());
        args.push(reason.to_owned());
    }
    args.push("--".to_owned());
    args.push(path);
    Ok(args)
}

fn unlock_raw_args(path: &Path) -> Result<Vec<String>, GroupError> {
    let path = validate_path(path, "worktree unlock")?;
    Ok(vec![
        "worktree".to_owned(),
        "unlock".to_owned(),
        "--".to_owned(),
        path,
    ])
}

fn validate_path(path: &Path, context: &str) -> Result<String, GroupError> {
    let text = path.to_string_lossy().into_owned();
    if text.is_empty() {
        return Err(GroupError::invalid(format!(
            "{context}: worktree path must not be empty"
        )));
    }
    if text.contains('\0') {
        return Err(GroupError::invalid(format!(
            "{context}: worktree path must not contain NUL"
        )));
    }
    Ok(text)
}

fn validate_branch_name(name: &str, context: &str) -> Result<(), GroupError> {
    if name.is_empty() {
        return Err(GroupError::invalid(format!(
            "{context}: branch name must not be empty"
        )));
    }
    if name.starts_with('-') {
        return Err(GroupError::invalid(format!(
            "{context}: branch name {name:?} must not start with '-'"
        )));
    }
    if name.contains('\0') {
        return Err(GroupError::invalid(format!(
            "{context}: branch name must not contain NUL"
        )));
    }
    Ok(())
}

fn validate_start_point(start: &str, context: &str) -> Result<(), GroupError> {
    if start.is_empty() {
        return Err(GroupError::invalid(format!(
            "{context}: start point must not be empty"
        )));
    }
    if start.starts_with('-') {
        return Err(GroupError::invalid(format!(
            "{context}: start point {start:?} must not start with '-'"
        )));
    }
    if start.contains('\0') {
        return Err(GroupError::invalid(format!(
            "{context}: start point must not contain NUL"
        )));
    }
    Ok(())
}
