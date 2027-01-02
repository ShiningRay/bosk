//! PR checkout / worktree 本地操作（issue #67 / docs/plan.md §10.14 P1）。
//!
//! # 行为
//! - fetch refspec：`git fetch --no-tags --force --quiet <remote>
//!   refs/pull/<N>/head:refs/remotes/<remote>/pr/<N>`（fork PR 与同仓 PR
//!   走同一 refspec；`--force` 只作用于本地 remote-tracking ref，用于跟进
//!   PR head 的 force-push）；
//! - 本地分支 `pr-<N>`：不存在时新建（tracking remote-tracking ref）；
//!   已存在时只允许快进更新（本地有分歧提交则返回冲突错误，绝不覆盖）；
//! - worktree 模式：`git worktree add -b pr-<N> <path> <ref>`（分支已存在则
//!   `git worktree add <path> pr-<N>`），不污染当前工作区；目标路径已存在
//!   且不是该 PR 的 worktree、或分支已被其它 worktree 检出时返回清晰冲突；
//!   再次调用会快进更新已有 worktree；
//! - 所有 git 调用走 [`run_git_bounded`]（argv 数组、绝不拼 shell、
//!   `GIT_TERMINAL_PROMPT=0`、取消/超时 kill 进程树）；错误文本经
//!   [`git_engine::redact_url_credentials`] 脱敏。

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use git_engine::redact_url_credentials;
use task_scheduler::CancelToken;

use crate::diff_view::{GitRunError, run_git_bounded};

/// 单次 fetch / worktree / checkout 的预算（秒级网络操作；可取消）。
const GIT_OP_BUDGET: Duration = Duration::from_secs(120);
/// git 输出捕获上限（防止异常输出拖垮内存）。
const GIT_OP_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// 本地 PR 分支名：`pr-<N>`。
pub fn pr_local_branch(number: u64) -> String {
    format!("pr-{number}")
}

/// PR head 在本地 remote-tracking 区的 ref：`refs/remotes/<remote>/pr/<N>`。
pub fn pr_tracking_ref(remote: &str, number: u64) -> String {
    format!("refs/remotes/{remote}/pr/{number}")
}

/// PR checkout fetch refspec：`refs/pull/<N>/head:refs/remotes/<remote>/pr/<N>`。
pub fn pr_fetch_refspec(remote: &str, number: u64) -> String {
    format!("refs/pull/{number}/head:refs/remotes/{remote}/pr/{number}")
}

/// `git fetch` 参数（argv 数组，可直接展示/测试）。
pub fn plan_pr_fetch_args(remote: &str, number: u64) -> Vec<String> {
    vec![
        "fetch".to_string(),
        "--no-tags".to_string(),
        "--force".to_string(),
        "--quiet".to_string(),
        remote.to_string(),
        pr_fetch_refspec(remote, number),
    ]
}

/// 默认 worktree 路径：仓库同级目录 `<repo>-pr-<N>`。
pub fn default_pr_worktree_path(repo_path: &Path, number: u64) -> PathBuf {
    let name = repo_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_string());
    let parent = repo_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!("{name}-pr-{number}"))
}

/// 完整 `git worktree add` 参数（含起始 ref）。
pub fn plan_pr_worktree_add_args_with_ref(
    number: u64,
    path: &Path,
    branch_exists: bool,
    start_ref: &str,
) -> Vec<String> {
    let branch = pr_local_branch(number);
    if branch_exists {
        vec![
            "worktree".to_string(),
            "add".to_string(),
            path.to_string_lossy().into_owned(),
            branch,
        ]
    } else {
        vec![
            "worktree".to_string(),
            "add".to_string(),
            "-b".to_string(),
            branch,
            path.to_string_lossy().into_owned(),
            start_ref.to_string(),
        ]
    }
}

/// checkout 选项。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrCheckoutOptions {
    /// `Some(path)` = worktree 模式（打开到该目录）；`None` = 在当前仓库
    /// 检出并切换到本地分支 `pr-<N>`。
    pub worktree_path: Option<PathBuf>,
}

impl PrCheckoutOptions {
    pub fn branch() -> Self {
        Self::default()
    }

    pub fn worktree(path: PathBuf) -> Self {
        Self {
            worktree_path: Some(path),
        }
    }

    pub fn is_worktree(&self) -> bool {
        self.worktree_path.is_some()
    }
}

/// checkout / worktree 成功结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrCheckoutOutcome {
    pub number: u64,
    pub remote: String,
    pub branch: String,
    pub tracking_ref: String,
    /// worktree 模式下的目标路径。
    pub worktree_path: Option<PathBuf>,
    /// true = 复用了已存在的本地分支/worktree 并快进更新。
    pub updated_existing: bool,
    pub head_sha: Option<String>,
}

/// checkout / worktree 错误（冲突类错误不覆盖本地状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrCheckoutError {
    /// remote 名非法（空/以 `-` 开头/含空白）。
    InvalidRemote(String),
    /// 本地分支与 PR head 分歧（有本地提交），拒绝覆盖。
    BranchConflict { branch: String, detail: String },
    /// worktree 路径/分支占用冲突。
    WorktreeConflict { path: PathBuf, detail: String },
    /// git 子进程失败/超时/无法启动。
    Git { step: String, message: String },
}

impl PrCheckoutError {
    /// 是否属于需要用户处理的冲突（分支分歧 / worktree 占用）。
    pub fn is_conflict(&self) -> bool {
        matches!(
            self,
            Self::BranchConflict { .. } | Self::WorktreeConflict { .. }
        )
    }
}

impl fmt::Display for PrCheckoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRemote(remote) => {
                write!(f, "remote 名无效：{remote:?}")
            }
            Self::BranchConflict { branch, detail } => {
                write!(f, "本地分支 {branch} 冲突：{detail}")
            }
            Self::WorktreeConflict { path, detail } => {
                write!(f, "worktree 冲突（{}）：{detail}", path.display())
            }
            Self::Git { step, message } => write!(f, "{step} 失败：{message}"),
        }
    }
}

impl std::error::Error for PrCheckoutError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeEntry {
    path: PathBuf,
    branch: Option<String>,
}

fn validate_remote(remote: &str) -> Result<(), PrCheckoutError> {
    if remote.trim().is_empty()
        || remote.starts_with('-')
        || remote.chars().any(char::is_whitespace)
    {
        return Err(PrCheckoutError::InvalidRemote(remote.to_string()));
    }
    Ok(())
}

fn sanitize_git_message(message: &str) -> String {
    redact_url_credentials(message.trim())
}

/// 运行 git；成功返回 stdout（lossy、trim），非零退出返回 `Ok(None)`。
fn git_optional(repo: &Path, args: &[&str]) -> Result<Option<String>, PrCheckoutError> {
    let token = CancelToken::new();
    match run_git_bounded(repo, args, &token, GIT_OP_BUDGET, GIT_OP_MAX_BYTES) {
        Ok((out, false)) => Ok(Some(String::from_utf8_lossy(&out).trim().to_string())),
        Ok((_, true)) => Err(PrCheckoutError::Git {
            step: format!("git {}", args.join(" ")),
            message: "git 输出超出捕获上限".to_string(),
        }),
        Err(GitRunError::Failed { stderr, .. }) => {
            // 对 `--quiet` 探测命令，非零退出 = 不存在/否；stderr 非空时
            // 仍按失败返回，避免吞掉真实错误（如权限/损坏仓库）。
            if stderr.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(format!("\u{0}ERR:{stderr}")))
            }
        }
        Err(err) => Err(PrCheckoutError::Git {
            step: format!("git {}", args.join(" ")),
            message: sanitize_git_message(&err.to_string()),
        }),
    }
}

/// 运行 git；非零退出视为错误（带脱敏 stderr）。
fn git_expect(repo: &Path, args: &[&str]) -> Result<String, PrCheckoutError> {
    let token = CancelToken::new();
    let step = format!("git {}", args.join(" "));
    match run_git_bounded(repo, args, &token, GIT_OP_BUDGET, GIT_OP_MAX_BYTES) {
        Ok((out, false)) => Ok(String::from_utf8_lossy(&out).trim().to_string()),
        Ok((_, true)) => Err(PrCheckoutError::Git {
            step,
            message: "git 输出超出捕获上限".to_string(),
        }),
        Err(GitRunError::Failed { stderr, .. }) => Err(PrCheckoutError::Git {
            step,
            message: sanitize_git_message(&stderr),
        }),
        Err(err) => Err(PrCheckoutError::Git {
            step,
            message: sanitize_git_message(&err.to_string()),
        }),
    }
}

/// `Ok(Some(text))` = 成功；`Ok(None)` = 非零退出且 stderr 为空；
/// `Ok(Some("\0ERR:..."))` = 非零退出且有 stderr（探测命令的真实错误）。
fn git_probe(repo: &Path, args: &[&str]) -> Result<Option<String>, PrCheckoutError> {
    match git_optional(repo, args)? {
        Some(text) if text.starts_with('\0') => Err(PrCheckoutError::Git {
            step: format!("git {}", args.join(" ")),
            message: sanitize_git_message(text.trim_start_matches("\0ERR:")),
        }),
        other => Ok(other),
    }
}

fn ref_exists(repo: &Path, reference: &str) -> Result<bool, PrCheckoutError> {
    let args = ["rev-parse", "--verify", "--quiet", reference];
    Ok(git_probe(repo, &args)?.is_some())
}

fn resolve_ref(repo: &Path, reference: &str) -> Result<String, PrCheckoutError> {
    git_expect(repo, &["rev-parse", "--verify", reference])
}

fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool, PrCheckoutError> {
    let args = ["merge-base", "--is-ancestor", ancestor, descendant];
    Ok(git_probe(repo, &args)?.is_some())
}

fn list_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>, PrCheckoutError> {
    let output = git_expect(repo, &["worktree", "list", "--porcelain"])?;
    let mut entries = Vec::new();
    let mut current_path: Option<PathBuf> = None;
    let mut current_branch: Option<String> = None;
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            if let Some(path) = current_path.take() {
                entries.push(WorktreeEntry {
                    path,
                    branch: current_branch.take(),
                });
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            if let Some(path) = current_path.take() {
                entries.push(WorktreeEntry {
                    path,
                    branch: current_branch.take(),
                });
            }
            current_path = Some(PathBuf::from(rest));
        } else if let Some(rest) = line.strip_prefix("branch ") {
            current_branch = Some(rest.to_string());
        }
    }
    if let Some(path) = current_path.take() {
        entries.push(WorktreeEntry {
            path,
            branch: current_branch.take(),
        });
    }
    Ok(entries)
}

fn canonical_or_original(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    canonical_or_original(a) == canonical_or_original(b)
}

/// 执行 PR checkout / worktree 打开（阻塞调用；调用方在后台线程执行）。
pub fn perform_pr_checkout(
    repo_path: &Path,
    remote: &str,
    number: u64,
    options: &PrCheckoutOptions,
) -> Result<PrCheckoutOutcome, PrCheckoutError> {
    validate_remote(remote)?;
    let branch = pr_local_branch(number);
    let tracking_ref = pr_tracking_ref(remote, number);
    let refspec = pr_fetch_refspec(remote, number);

    // 1. fetch PR head 到 remote-tracking ref（fork PR 同 refspec）。
    git_expect(
        repo_path,
        &[
            "fetch",
            "--no-tags",
            "--force",
            "--quiet",
            remote,
            refspec.as_str(),
        ],
    )?;
    let head_sha = resolve_ref(repo_path, &tracking_ref)?;
    let branch_ref = format!("refs/heads/{branch}");
    let worktrees = list_worktrees(repo_path)?;
    let branch_worktree = worktrees
        .iter()
        .find(|entry| entry.branch.as_deref() == Some(branch_ref.as_str()))
        .cloned();
    let local_exists = ref_exists(repo_path, &branch_ref)?;

    if let Some(target_path) = &options.worktree_path {
        return perform_worktree_checkout(
            repo_path,
            number,
            remote,
            &branch,
            &branch_ref,
            &tracking_ref,
            &head_sha,
            target_path,
            local_exists,
            branch_worktree.as_ref(),
            &worktrees,
        );
    }

    // 2. 本地分支 checkout（当前仓库）。
    let main_worktree_path = worktrees
        .iter()
        .find(|entry| same_path(&entry.path, repo_path))
        .map(|entry| entry.path.clone());
    if let Some(existing) = &branch_worktree {
        let is_here = main_worktree_path
            .as_ref()
            .map(|main| same_path(&existing.path, main))
            .unwrap_or_else(|| same_path(&existing.path, repo_path));
        if !is_here {
            return Err(PrCheckoutError::WorktreeConflict {
                path: existing.path.clone(),
                detail: format!(
                    "分支 {branch} 已在另一个 worktree（{}）检出；请先移除该 worktree 或使用 worktree 模式",
                    existing.path.display()
                ),
            });
        }
    }

    if local_exists {
        let existing_sha = resolve_ref(repo_path, &branch_ref)?;
        let checked_out_here = branch_worktree.is_some();
        if existing_sha == head_sha {
            if !checked_out_here {
                git_expect(repo_path, &["checkout", branch.as_str()])?;
            }
            return Ok(PrCheckoutOutcome {
                number,
                remote: remote.to_string(),
                branch,
                tracking_ref,
                worktree_path: None,
                updated_existing: true,
                head_sha: Some(head_sha),
            });
        }
        if checked_out_here {
            if let Err(err) = git_expect(
                repo_path,
                &["merge", "--ff-only", "--no-edit", tracking_ref.as_str()],
            ) {
                return Err(PrCheckoutError::BranchConflict {
                    branch: branch.clone(),
                    detail: format!(
                        "当前分支 {branch} 与 PR 最新提交分歧或工作区不干净，无法快进更新（{err}）"
                    ),
                });
            }
        } else if is_ancestor(repo_path, &existing_sha, &head_sha)? {
            git_expect(
                repo_path,
                &["branch", "-f", branch.as_str(), tracking_ref.as_str()],
            )?;
            git_expect(repo_path, &["checkout", branch.as_str()])?;
        } else {
            return Err(PrCheckoutError::BranchConflict {
                branch: branch.clone(),
                detail: format!(
                    "本地分支 {branch} 有未合入的本地提交（{existing_sha} 不是 {} 的祖先），拒绝覆盖；请先手动处理该分支",
                    &head_sha[..head_sha.len().min(8)]
                ),
            });
        }
        return Ok(PrCheckoutOutcome {
            number,
            remote: remote.to_string(),
            branch,
            tracking_ref,
            worktree_path: None,
            updated_existing: true,
            head_sha: Some(head_sha),
        });
    }

    // 新建本地分支并切换。
    git_expect(
        repo_path,
        &[
            "checkout",
            "-b",
            branch.as_str(),
            "--track",
            tracking_ref.as_str(),
        ],
    )?;
    Ok(PrCheckoutOutcome {
        number,
        remote: remote.to_string(),
        branch,
        tracking_ref,
        worktree_path: None,
        updated_existing: false,
        head_sha: Some(head_sha),
    })
}

#[allow(clippy::too_many_arguments)]
fn perform_worktree_checkout(
    repo_path: &Path,
    number: u64,
    remote: &str,
    branch: &str,
    branch_ref: &str,
    tracking_ref: &str,
    head_sha: &str,
    target_path: &Path,
    local_exists: bool,
    branch_worktree: Option<&WorktreeEntry>,
    worktrees: &[WorktreeEntry],
) -> Result<PrCheckoutOutcome, PrCheckoutError> {
    let outcome = |worktree_path: PathBuf, updated_existing: bool| PrCheckoutOutcome {
        number,
        remote: remote.to_string(),
        branch: branch.to_string(),
        tracking_ref: tracking_ref.to_string(),
        worktree_path: Some(worktree_path),
        updated_existing,
        head_sha: Some(head_sha.to_string()),
    };

    if target_path.exists() {
        let Some(existing) = worktrees
            .iter()
            .find(|entry| same_path(&entry.path, target_path))
        else {
            return Err(PrCheckoutError::WorktreeConflict {
                path: target_path.to_path_buf(),
                detail: "目标路径已存在且不是 git worktree；请换一个路径或先移除该目录".to_string(),
            });
        };
        if existing.branch.as_deref() != Some(branch_ref) {
            return Err(PrCheckoutError::WorktreeConflict {
                path: target_path.to_path_buf(),
                detail: format!(
                    "目标路径是其他分支的 worktree（{}），不是 {branch}",
                    existing.branch.as_deref().unwrap_or("detached")
                ),
            });
        }
        // 再次打开：快进更新已有 worktree。
        if let Err(err) = git_expect(
            target_path,
            &["merge", "--ff-only", "--no-edit", tracking_ref],
        ) {
            return Err(PrCheckoutError::BranchConflict {
                branch: branch.to_string(),
                detail: format!(
                    "已有 worktree 无法快进更新到 PR 最新提交（可能有本地提交或未提交改动）：{err}"
                ),
            });
        }
        return Ok(outcome(target_path.to_path_buf(), true));
    }

    if let Some(existing) = branch_worktree {
        return Err(PrCheckoutError::WorktreeConflict {
            path: target_path.to_path_buf(),
            detail: format!(
                "分支 {branch} 已被 worktree（{}）检出；请先移除该 worktree 或换一个分支",
                existing.path.display()
            ),
        });
    }

    if let Some(parent) = target_path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).map_err(|err| PrCheckoutError::Git {
            step: "创建 worktree 父目录".to_string(),
            message: err.to_string(),
        })?;
    }

    if local_exists {
        let existing_sha = resolve_ref(repo_path, branch_ref)?;
        if existing_sha != head_sha {
            if is_ancestor(repo_path, &existing_sha, head_sha)? {
                git_expect(repo_path, &["branch", "-f", branch, tracking_ref])?;
            } else {
                return Err(PrCheckoutError::BranchConflict {
                    branch: branch.to_string(),
                    detail: format!(
                        "本地分支 {branch} 有未合入的本地提交（{existing_sha} 不是 {} 的祖先），拒绝覆盖；请先手动处理该分支",
                        &head_sha[..head_sha.len().min(8)]
                    ),
                });
            }
        }
    }
    let args = plan_pr_worktree_add_args_with_ref(number, target_path, local_exists, tracking_ref);
    let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
    git_expect(repo_path, &args_ref)?;
    Ok(outcome(target_path.to_path_buf(), local_exists))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_plans_cover_refspec_branch_and_worktree_args() {
        assert_eq!(pr_local_branch(42), "pr-42");
        assert_eq!(pr_tracking_ref("origin", 42), "refs/remotes/origin/pr/42");
        assert_eq!(
            pr_fetch_refspec("origin", 42),
            "refs/pull/42/head:refs/remotes/origin/pr/42"
        );
        assert_eq!(
            plan_pr_fetch_args("upstream", 7),
            vec![
                "fetch",
                "--no-tags",
                "--force",
                "--quiet",
                "upstream",
                "refs/pull/7/head:refs/remotes/upstream/pr/7",
            ]
        );
        let wt = default_pr_worktree_path(Path::new("/repos/bosk"), 42);
        assert_eq!(wt, PathBuf::from("/repos/bosk-pr-42"));
        let args = plan_pr_worktree_add_args_with_ref(42, &wt, false, "refs/remotes/origin/pr/42");
        let wt_arg = wt.to_string_lossy().into_owned();
        assert_eq!(
            args,
            vec![
                "worktree",
                "add",
                "-b",
                "pr-42",
                wt_arg.as_str(),
                "refs/remotes/origin/pr/42",
            ]
        );
        let args = plan_pr_worktree_add_args_with_ref(42, &wt, true, "ignored");
        assert_eq!(args, vec!["worktree", "add", wt_arg.as_str(), "pr-42"]);
        assert!(
            PrCheckoutError::BranchConflict {
                branch: "pr-1".into(),
                detail: "x".into()
            }
            .is_conflict()
        );
        assert_eq!(
            validate_remote("--upload-pack=evil"),
            Err(PrCheckoutError::InvalidRemote(
                "--upload-pack=evil".to_string()
            ))
        );
        assert!(validate_remote("origin").is_ok());
    }
}
