//! Submodule 管理：列表与状态、init / deinit / update / sync、指针变更视图、
//! 跨仓库批量 update。
//!
//! 所有操作经 `git -C <repo> submodule ...` CLI（argv 数组，无 shell 拼接），
//! 路径参数一律以 `--` 分隔，永不传 `--force` / `-f`。每个操作在对应仓库
//! gitdir 的串行区内执行（见 [`crate::GitExecutor::serialized`]）。

use std::path::{Path, PathBuf};

use crate::error::GroupError;
use crate::git::{CommandOutcome, GitExecutor, LockedRepo};
use crate::model::{PointerChange, RepoGroup, SubmoduleInfo, SubmoduleUpdateOptions, is_zero_oid};
use crate::parse::{parse_gitlink_diff_z, parse_submodule_status};
use crate::path_util::{normalize_existing_path, resolve_common_gitdir};

/// Submodule 管理器。
#[derive(Debug, Clone)]
pub struct SubmoduleManager {
    repo: PathBuf,
    executor: GitExecutor,
}

impl SubmoduleManager {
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

    /// `git -C <repo> submodule status --` 的精确 argv。
    pub fn status_argv(&self) -> Vec<String> {
        self.executor.argv(&self.repo, &submodule_status_raw_args())
    }

    /// `git -C <repo> submodule init -- [paths...]` 的精确 argv。
    pub fn init_argv(&self, paths: &[String]) -> Result<Vec<String>, GroupError> {
        let raw = init_raw_args(paths)?;
        Ok(self.executor.argv(&self.repo, &raw))
    }

    /// `git -C <repo> submodule deinit -- <paths...>` 的精确 argv（无 force）。
    pub fn deinit_argv(&self, paths: &[String]) -> Result<Vec<String>, GroupError> {
        let raw = deinit_raw_args(paths)?;
        Ok(self.executor.argv(&self.repo, &raw))
    }

    /// `git -C <repo> submodule deinit --all` 的精确 argv（无 force）。
    pub fn deinit_all_argv(&self) -> Vec<String> {
        self.executor.argv(&self.repo, &deinit_all_raw_args())
    }

    /// `git -C <repo> submodule update ... -- [paths...]` 的精确 argv。
    pub fn update_argv(&self, options: &SubmoduleUpdateOptions) -> Result<Vec<String>, GroupError> {
        let raw = update_raw_args(options)?;
        Ok(self.executor.argv(&self.repo, &raw))
    }

    /// `git -C <repo> submodule sync [--recursive] -- [paths...]` 的精确 argv。
    pub fn sync_argv(&self, recursive: bool, paths: &[String]) -> Result<Vec<String>, GroupError> {
        let raw = sync_raw_args(recursive, paths)?;
        Ok(self.executor.argv(&self.repo, &raw))
    }

    /// `git -C <repo> diff-tree ... <from> <to> --` 的精确 argv。
    pub fn pointer_changes_argv(&self, from: &str, to: &str) -> Result<Vec<String>, GroupError> {
        let raw = pointer_changes_raw_args(from, to)?;
        Ok(self.executor.argv(&self.repo, &raw))
    }

    /// 列表与状态：执行 `git -C <repo> submodule status --` 并解析。
    pub fn status(&self) -> Result<Vec<SubmoduleInfo>, GroupError> {
        self.executor.serialized(&self.repo, |git| {
            let output = git.run_checked(&submodule_status_raw_args())?;
            parse_submodule_status(&output.stdout)
        })
    }

    /// 初始化 submodule 配置（`git submodule init -- [paths...]`；空路径为全部）。
    pub fn init(&self, paths: &[String]) -> Result<CommandOutcome, GroupError> {
        let raw = init_raw_args(paths)?;
        self.executor.run(&self.repo, &raw)
    }

    /// 反初始化一个或多个 submodule（`git submodule deinit -- <paths...>`）。
    ///
    /// 永不传 `-f`/`--force`：工作树有本地修改时 git 拒绝并返回
    /// [`GroupError::Git`]（`GitErrorKind::Precondition`）。
    pub fn deinit(&self, paths: &[String]) -> Result<CommandOutcome, GroupError> {
        let raw = deinit_raw_args(paths)?;
        self.executor.run(&self.repo, &raw)
    }

    /// 反初始化全部 submodule（`git submodule deinit --all`，无 force）。
    pub fn deinit_all(&self) -> Result<CommandOutcome, GroupError> {
        self.executor.run(&self.repo, &deinit_all_raw_args())
    }

    /// 更新 submodule（`git submodule update [--init] [--recursive] [--depth n] -- [paths...]`）。
    pub fn update(&self, options: &SubmoduleUpdateOptions) -> Result<CommandOutcome, GroupError> {
        let raw = update_raw_args(options)?;
        self.executor.run(&self.repo, &raw)
    }

    /// URL 同步（`git submodule sync [--recursive] -- [paths...]`）。
    pub fn sync(&self, recursive: bool, paths: &[String]) -> Result<CommandOutcome, GroupError> {
        let raw = sync_raw_args(recursive, paths)?;
        self.executor.run(&self.repo, &raw)
    }

    /// 指针变更视图：比较两个提交之间的 submodule gitlink（旧 SHA → 新 SHA），
    /// 并读取目标提交标题（`git -C <submodule> log -1 --format=%s <sha>`）。
    pub fn pointer_changes(&self, from: &str, to: &str) -> Result<Vec<PointerChange>, GroupError> {
        let raw = pointer_changes_raw_args(from, to)?;
        self.executor.serialized(&self.repo, |git| {
            let output = git.run_checked(&raw)?;
            let entries = parse_gitlink_diff_z(&output.stdout)?;
            let mut changes = Vec::with_capacity(entries.len());
            for entry in entries {
                let old_summary = if is_zero_oid(&entry.old_sha) {
                    None
                } else {
                    self.commit_summary_locked(git, &entry.path, &entry.old_sha)?
                };
                let new_summary = if is_zero_oid(&entry.new_sha) {
                    None
                } else {
                    self.commit_summary_locked(git, &entry.path, &entry.new_sha)?
                };
                changes.push(PointerChange {
                    path: entry.path,
                    old_sha: entry.old_sha,
                    new_sha: entry.new_sha,
                    old_summary,
                    new_summary,
                });
            }
            Ok(changes)
        })
    }

    fn commit_summary_locked(
        &self,
        git: &LockedRepo,
        submodule_path: &str,
        sha: &str,
    ) -> Result<Option<String>, GroupError> {
        if !is_hex_oid(sha) {
            return Err(GroupError::invalid(format!(
                "invalid commit oid from diff-tree: {sha:?}"
            )));
        }
        let log_args = |sha: &str| {
            vec![
                "log".to_owned(),
                "-1".to_owned(),
                "--format=%s".to_owned(),
                sha.to_owned(),
            ]
        };
        let worktree = self.repo.join(submodule_path);
        if worktree.is_dir() {
            let output = git.run_capture_in(&worktree, &log_args(sha))?;
            if output.success {
                let summary = output.stdout.trim();
                if !summary.is_empty() {
                    return Ok(Some(summary.to_owned()));
                }
            }
        }
        // submodule 工作树已被移除（例如父仓删除了该 submodule）时，对象仍在
        // 主仓 gitdir 的 modules/<path> 对象库中；显式指定 --git-dir 与
        // --work-tree 读取提交标题。
        let module_dir = resolve_common_gitdir(&self.repo)
            .join("modules")
            .join(submodule_path);
        if module_dir.is_dir() {
            let main_abs = normalize_existing_path(&self.repo);
            let mut args = vec![
                format!("--git-dir={}", module_dir.to_string_lossy()),
                format!("--work-tree={}", main_abs.to_string_lossy()),
            ];
            args.extend(log_args(sha));
            let output = git.run_capture_in(&self.repo, &args)?;
            if output.success {
                let summary = output.stdout.trim();
                if !summary.is_empty() {
                    return Ok(Some(summary.to_owned()));
                }
            }
        }
        Ok(None)
    }
}

/// 跨仓库批量 submodule update 的单仓库结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmoduleBatchOutcome {
    /// 被处理的主仓路径。
    pub repo: PathBuf,
    /// 成功时的命令结果，失败时的分类错误。
    pub result: Result<CommandOutcome, GroupError>,
}

/// 按显式选择集批量执行 submodule update：逐仓库在各自 gitdir 串行区内运行，
/// 单仓库失败不影响其他仓库；不触碰选择集之外的任何仓库。
pub fn batch_update_submodules<P: AsRef<Path>>(
    repos: &[P],
    executor: &GitExecutor,
    options: &SubmoduleUpdateOptions,
) -> Vec<SubmoduleBatchOutcome> {
    repos
        .iter()
        .map(|repo| {
            let repo_path = repo.as_ref().to_path_buf();
            let result = update_with(executor, &repo_path, options);
            SubmoduleBatchOutcome {
                repo: repo_path,
                result,
            }
        })
        .collect()
}

/// 按 [`RepoGroup`] 列表批量 update 各 group 主仓的 submodules。
pub fn batch_update_groups(
    groups: &[RepoGroup],
    executor: &GitExecutor,
    options: &SubmoduleUpdateOptions,
) -> Vec<SubmoduleBatchOutcome> {
    let repos: Vec<PathBuf> = groups.iter().map(|group| group.main.clone()).collect();
    batch_update_submodules(&repos, executor, options)
}

fn update_with(
    executor: &GitExecutor,
    repo: &Path,
    options: &SubmoduleUpdateOptions,
) -> Result<CommandOutcome, GroupError> {
    let raw = update_raw_args(options)?;
    executor.run(repo, &raw)
}

fn submodule_status_raw_args() -> Vec<String> {
    vec!["submodule".to_owned(), "status".to_owned(), "--".to_owned()]
}

fn init_raw_args(paths: &[String]) -> Result<Vec<String>, GroupError> {
    for path in paths {
        validate_pathspec(path, "submodule init")?;
    }
    let mut args = vec!["submodule".to_owned(), "init".to_owned(), "--".to_owned()];
    args.extend(paths.iter().cloned());
    Ok(args)
}

fn deinit_raw_args(paths: &[String]) -> Result<Vec<String>, GroupError> {
    if paths.is_empty() {
        return Err(GroupError::invalid(
            "submodule deinit requires at least one path (use deinit_all for --all)",
        ));
    }
    for path in paths {
        validate_pathspec(path, "submodule deinit")?;
    }
    let mut args = vec!["submodule".to_owned(), "deinit".to_owned(), "--".to_owned()];
    args.extend(paths.iter().cloned());
    Ok(args)
}

fn deinit_all_raw_args() -> Vec<String> {
    vec![
        "submodule".to_owned(),
        "deinit".to_owned(),
        "--all".to_owned(),
    ]
}

fn update_raw_args(options: &SubmoduleUpdateOptions) -> Result<Vec<String>, GroupError> {
    if options.depth == Some(0) {
        return Err(GroupError::invalid(
            "submodule update depth must be greater than 0",
        ));
    }
    for path in &options.paths {
        validate_pathspec(path, "submodule update")?;
    }
    let mut args = vec!["submodule".to_owned(), "update".to_owned()];
    if options.init {
        args.push("--init".to_owned());
    }
    if options.recursive {
        args.push("--recursive".to_owned());
    }
    if let Some(depth) = options.depth {
        args.push("--depth".to_owned());
        args.push(depth.to_string());
    }
    args.push("--".to_owned());
    args.extend(options.paths.iter().cloned());
    Ok(args)
}

fn sync_raw_args(recursive: bool, paths: &[String]) -> Result<Vec<String>, GroupError> {
    for path in paths {
        validate_pathspec(path, "submodule sync")?;
    }
    let mut args = vec!["submodule".to_owned(), "sync".to_owned()];
    if recursive {
        args.push("--recursive".to_owned());
    }
    args.push("--".to_owned());
    args.extend(paths.iter().cloned());
    Ok(args)
}

fn pointer_changes_raw_args(from: &str, to: &str) -> Result<Vec<String>, GroupError> {
    validate_revision(from, "pointer changes from")?;
    validate_revision(to, "pointer changes to")?;
    Ok(vec![
        "diff-tree".to_owned(),
        "-r".to_owned(),
        "--no-commit-id".to_owned(),
        "--raw".to_owned(),
        "-z".to_owned(),
        "--no-abbrev".to_owned(),
        from.to_owned(),
        to.to_owned(),
        "--".to_owned(),
    ])
}

fn validate_pathspec(path: &str, context: &str) -> Result<(), GroupError> {
    if path.is_empty() {
        return Err(GroupError::invalid(format!(
            "{context}: submodule path must not be empty"
        )));
    }
    if path.contains('\0') {
        return Err(GroupError::invalid(format!(
            "{context}: submodule path must not contain NUL"
        )));
    }
    Ok(())
}

fn validate_revision(revision: &str, label: &str) -> Result<(), GroupError> {
    if revision.is_empty() {
        return Err(GroupError::invalid(format!(
            "{label}: revision must not be empty"
        )));
    }
    if revision.starts_with('-') {
        return Err(GroupError::invalid(format!(
            "{label}: revision {revision:?} must not start with '-'"
        )));
    }
    if revision.contains('\0') {
        return Err(GroupError::invalid(format!(
            "{label}: revision must not contain NUL"
        )));
    }
    Ok(())
}

fn is_hex_oid(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}
