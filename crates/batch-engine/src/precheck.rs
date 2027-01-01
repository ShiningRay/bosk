//! 预检分类器：逐仓检测 dirty / detached HEAD / 进行中操作 / 无 upstream /
//! submodule 脏，并按每仓库策略给出运行、自动 stash、跳过或失败决策。
//!
//! 真实检测走系统 git（只读 `git status --porcelain=v2 --branch`）加 gitdir
//! 内的状态文件检查；不 mock、不修改工作区。预检行与 dry-run 报告共用
//! [`PrecheckRow`]，因此 dry-run 即预检表。

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use task_scheduler::CancelToken;

use crate::layout::{RepoLayout, resolve_repo_layout};
use crate::local::{LocalOutcome, LocalRunOptions, run_git_local};
use crate::operation::{GitCommand, Operation, STATUS_ARGS};

/// 进行中的 git 操作种类（检查 gitdir 下的状态文件/目录）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InProgress {
    /// `.git/rebase-merge` 目录存在。
    RebaseMerge,
    /// `.git/rebase-apply` 目录存在（apply 后端 / `git am`）。
    RebaseApply,
    /// `MERGE_HEAD` 存在。
    Merge,
    /// `CHERRY_PICK_HEAD` 存在。
    CherryPick,
    /// `REVERT_HEAD` 存在。
    Revert,
    /// `BISECT_LOG` 存在。
    Bisect,
    /// `sequencer` 目录存在（多提交 cherry-pick / revert 序列）。
    Sequencer,
}

impl InProgress {
    /// 稳定短标签（错误/跳过原因用）。
    pub fn code(self) -> &'static str {
        match self {
            Self::RebaseMerge => "rebase-merge",
            Self::RebaseApply => "rebase-apply",
            Self::Merge => "merge",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
            Self::Bisect => "bisect",
            Self::Sequencer => "sequencer",
        }
    }
}

impl fmt::Display for InProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// 单个仓库的预检分类结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Precheck {
    /// 仓库路径（调用方给出的路径）。
    pub repo: PathBuf,
    /// 解析出的 gitdir。
    pub gitdir: PathBuf,
    /// 每仓库锁键（规范化仓库路径）。
    pub repo_key: String,
    /// 每 gitdir 锁键（规范化 commondir）。
    pub lock_key: String,
    /// 当前分支名；detached HEAD 时为 `None`。
    pub branch: Option<String>,
    /// 当前分支的 upstream（`# branch.upstream` 行）；无则 `None`。
    pub upstream: Option<String>,
    /// 工作区/暂存区脏（含 tracked 修改与未跟踪文件；submodule 单独归类）。
    pub dirty: bool,
    /// 存在未跟踪文件。
    pub untracked: bool,
    /// 存在已跟踪文件修改（含暂存改动）。
    pub modified: bool,
    /// HEAD 处于 detached 状态。
    pub detached_head: bool,
    /// 进行中的操作（rebase/merge/cherry-pick/revert/bisect 等）。
    pub in_progress: Option<InProgress>,
    /// 当前分支未配置 upstream（detached HEAD 时不重复标为无 upstream）。
    pub no_upstream: bool,
    /// submodule 工作区有改动（`S.M.` / `S.MU` 等 porcelain v2 标记）。
    pub submodule_dirty: bool,
}

/// 预检问题（稳定 code 便于 UI/断言）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrecheckIssue {
    /// 工作区脏（含未跟踪 / 已跟踪修改）。
    Dirty {
        /// 是否存在未跟踪文件。
        untracked: bool,
        /// 是否存在已跟踪文件修改。
        modified: bool,
    },
    /// detached HEAD。
    DetachedHead,
    /// 进行中的操作。
    InProgress(InProgress),
    /// 无 upstream。
    NoUpstream,
    /// submodule 脏。
    SubmoduleDirty,
}

impl PrecheckIssue {
    /// 稳定 code（跳过/失败原因开头）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Dirty { .. } => "dirty",
            Self::DetachedHead => "detached_head",
            Self::InProgress(_) => "in_progress",
            Self::NoUpstream => "no_upstream",
            Self::SubmoduleDirty => "submodule_dirty",
        }
    }

    /// 细节说明。
    pub fn detail(&self) -> String {
        match self {
            Self::Dirty {
                untracked,
                modified,
            } => format!("untracked={untracked}, modified={modified}"),
            Self::DetachedHead => "HEAD is detached".into(),
            Self::InProgress(kind) => format!("in-progress {kind}"),
            Self::NoUpstream => "current branch has no upstream".into(),
            Self::SubmoduleDirty => "submodule working tree is dirty".into(),
        }
    }
}

impl fmt::Display for PrecheckIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.detail())
    }
}

/// 脏工作区预检策略（逐仓库可改选）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DirtyPolicy {
    /// 默认：跳过并标注原因。
    #[default]
    Skip,
    /// 允许运行：Pull 先 stash push -u、成功后 stash pop 恢复；其他写操作
    /// 按不带 stash 运行（Push 不改工作区）。
    AutoStash,
    /// 记为失败（不执行 git 操作）。
    Fail,
}

/// 其他预检问题的逐仓库策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IssuePolicy {
    /// 默认：跳过并标注原因。
    #[default]
    Skip,
    /// 记为失败（不执行 git 操作）。
    Fail,
}

/// 仓库级预检策略（默认全部跳过）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RepoPolicy {
    /// 脏工作区策略。
    pub dirty: DirtyPolicy,
    /// detached HEAD 策略。
    pub detached_head: IssuePolicy,
    /// 进行中操作策略。
    pub in_progress: IssuePolicy,
    /// 无 upstream 策略。
    pub no_upstream: IssuePolicy,
    /// submodule 脏策略。
    pub submodule_dirty: IssuePolicy,
}

impl RepoPolicy {
    /// 默认策略（全部跳过）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 只改脏工作区策略。
    pub fn with_dirty(mut self, dirty: DirtyPolicy) -> Self {
        self.dirty = dirty;
        self
    }

    /// 只改 detached HEAD 策略。
    pub fn with_detached_head(mut self, policy: IssuePolicy) -> Self {
        self.detached_head = policy;
        self
    }

    /// 只改进行中操作策略。
    pub fn with_in_progress(mut self, policy: IssuePolicy) -> Self {
        self.in_progress = policy;
        self
    }

    /// 只改无 upstream 策略。
    pub fn with_no_upstream(mut self, policy: IssuePolicy) -> Self {
        self.no_upstream = policy;
        self
    }

    /// 只改 submodule 脏策略。
    pub fn with_submodule_dirty(mut self, policy: IssuePolicy) -> Self {
        self.submodule_dirty = policy;
        self
    }
}

/// 预检决策（同时用于 dry-run 报告与运行时调度）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrecheckDecision {
    /// 通过预检，按原操作执行。
    Run,
    /// dirty + AutoStash + Pull/Sync：先 stash push -u，pull/quick sync，再 stash pop。
    RunWithAutoStash {
        /// 触发自动 stash 的预检问题。
        issues: Vec<PrecheckIssue>,
    },
    /// 跳过并标注原因。
    Skip {
        /// 跳过原因（含稳定 code 与细节）。
        reason: String,
        /// 触发跳过的预检问题。
        issues: Vec<PrecheckIssue>,
    },
    /// 预检策略要求失败，或预检命令本身失败。
    Fail {
        /// 失败原因。
        error: String,
        /// 触发失败的预检问题（预检命令基础设施失败时为空）。
        issues: Vec<PrecheckIssue>,
    },
}

impl PrecheckDecision {
    /// 是否会在调度器中实际执行 git 操作。
    pub fn is_runnable(&self) -> bool {
        matches!(self, Self::Run | Self::RunWithAutoStash { .. })
    }
}

/// 预检 / dry-run 的单行结果（dry-run 报告 = 预检表）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrecheckRow {
    /// 仓库路径。
    pub repo: PathBuf,
    /// 本行要执行的操作。
    pub operation: Operation,
    /// 预检分类结果；预检命令失败时为 `None`。
    pub precheck: Option<Precheck>,
    /// 预检命令失败信息（脱敏后）。
    pub error: Option<String>,
    /// 预检决策。
    pub decision: PrecheckDecision,
    /// 若决策可运行，这里给出精确命令序列（dry-run 完整命令列表）；
    /// 跳过/失败时为空。
    pub commands: Vec<GitCommand>,
}

/// 预检命令基础设施失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrecheckError {
    /// 失败信息（已脱敏 URL userinfo）。
    pub message: String,
}

impl fmt::Display for PrecheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PrecheckError {}

pub(crate) enum PrecheckOutcome {
    Ready(Precheck),
    Failed(String),
    Cancelled,
}

impl Precheck {
    /// 所有预检问题（原始，不按操作过滤）。
    pub fn issues(&self) -> Vec<PrecheckIssue> {
        let mut issues = Vec::new();
        if self.dirty {
            issues.push(PrecheckIssue::Dirty {
                untracked: self.untracked,
                modified: self.modified,
            });
        }
        if self.detached_head {
            issues.push(PrecheckIssue::DetachedHead);
        }
        if let Some(kind) = self.in_progress {
            issues.push(PrecheckIssue::InProgress(kind));
        }
        if self.no_upstream {
            issues.push(PrecheckIssue::NoUpstream);
        }
        if self.submodule_dirty {
            issues.push(PrecheckIssue::SubmoduleDirty);
        }
        issues
    }

    /// 是否无任何预检问题。
    pub fn is_clean(&self) -> bool {
        !self.dirty
            && !self.detached_head
            && self.in_progress.is_none()
            && !self.no_upstream
            && !self.submodule_dirty
    }

    /// 对该操作真正构成阻塞的预检问题矩阵：
    /// - `Fetch` / `Status`：不阻塞（fetch 不改工作区/当前分支；status 只读）；
    /// - `Stash`：仅进行中操作阻塞（dirty 正是 stash 的目标）；
    /// - `Pull` / `Push` / `Sync`：全部问题默认阻塞（保守策略，安全第一）。
    pub fn blocking_issues(&self, operation: &Operation) -> Vec<PrecheckIssue> {
        let all = self.issues();
        match operation {
            Operation::Fetch | Operation::Status => Vec::new(),
            Operation::Stash => all
                .into_iter()
                .filter(|issue| matches!(issue, PrecheckIssue::InProgress(_)))
                .collect(),
            Operation::Pull { .. } | Operation::Push { .. } | Operation::Sync => all,
        }
    }
}

/// 按操作与仓库策略评估预检结果。
pub fn evaluate_precheck(
    operation: &Operation,
    precheck: &Precheck,
    policy: &RepoPolicy,
) -> PrecheckDecision {
    let blocking = precheck.blocking_issues(operation);
    if blocking.is_empty() {
        return PrecheckDecision::Run;
    }
    let mut skips = Vec::new();
    let mut failures = Vec::new();
    let mut auto_stash = false;
    for issue in blocking {
        let policy_value = match &issue {
            PrecheckIssue::Dirty { .. } => match policy.dirty {
                DirtyPolicy::Skip => PolicyChoice::Skip,
                DirtyPolicy::Fail => PolicyChoice::Fail,
                DirtyPolicy::AutoStash => {
                    if matches!(operation, Operation::Pull { .. } | Operation::Sync) {
                        auto_stash = true;
                    }
                    PolicyChoice::Run
                }
            },
            PrecheckIssue::DetachedHead => issue_policy(policy.detached_head),
            PrecheckIssue::InProgress(_) => issue_policy(policy.in_progress),
            PrecheckIssue::NoUpstream => issue_policy(policy.no_upstream),
            PrecheckIssue::SubmoduleDirty => issue_policy(policy.submodule_dirty),
        };
        match policy_value {
            PolicyChoice::Skip => skips.push(issue),
            PolicyChoice::Fail => failures.push(issue),
            PolicyChoice::Run => {}
        }
    }
    if !failures.is_empty() {
        return PrecheckDecision::Fail {
            error: format!("precheck failed: {}", join_issues(&failures)),
            issues: failures,
        };
    }
    if !skips.is_empty() {
        return PrecheckDecision::Skip {
            reason: format!("precheck skipped: {}", join_issues(&skips)),
            issues: skips,
        };
    }
    if auto_stash {
        return PrecheckDecision::RunWithAutoStash {
            issues: precheck
                .issues()
                .into_iter()
                .filter(|issue| matches!(issue, PrecheckIssue::Dirty { .. }))
                .collect(),
        };
    }
    PrecheckDecision::Run
}

const fn issue_policy(policy: IssuePolicy) -> PolicyChoice {
    match policy {
        IssuePolicy::Skip => PolicyChoice::Skip,
        IssuePolicy::Fail => PolicyChoice::Fail,
    }
}

enum PolicyChoice {
    Skip,
    Fail,
    Run,
}

fn join_issues(issues: &[PrecheckIssue]) -> String {
    issues
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// 对仓库执行真实预检（可取消；git 失败归类为 [`PrecheckOutcome::Failed`]）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_repo(
    repo: &Path,
    layout: &RepoLayout,
    git_binary: &str,
    extra_config: &[(String, String)],
    timeout: Option<Duration>,
    cancel: &CancelToken,
) -> PrecheckOutcome {
    let opts = LocalRunOptions {
        git_binary,
        extra_config,
        timeout,
        cancel,
    };
    match run_git_local(repo, STATUS_ARGS, &opts) {
        LocalOutcome::Exited {
            success: true,
            stdout,
            ..
        } => PrecheckOutcome::Ready(parse_porcelain_v2(&stdout, layout)),
        LocalOutcome::Exited {
            success: false,
            code,
            stdout,
            stderr,
        } => {
            let detail = if stderr.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                stderr.trim().to_string()
            };
            let detail = git_engine::redact_url_credentials(&detail);
            PrecheckOutcome::Failed(format!(
                "git status failed in {} (exit {code:?}): {detail}",
                repo.display()
            ))
        }
        LocalOutcome::Cancelled => PrecheckOutcome::Cancelled,
        LocalOutcome::TimedOut { timeout } => PrecheckOutcome::Failed(format!(
            "git status timed out after {timeout:?} in {}",
            repo.display()
        )),
        LocalOutcome::SpawnError(message) => PrecheckOutcome::Failed(format!(
            "failed to run git status in {}: {message}",
            repo.display()
        )),
    }
}

/// 对单个仓库执行预检（crate 外可用的只读入口，供 sync-scheduler 的定时
/// 更新复用同一套跳过条件：dirty / detached HEAD / 进行中操作 / 无 upstream
/// / submodule 脏）。
pub fn precheck_repo(
    repo: &Path,
    git_binary: &str,
    extra_config: &[(String, String)],
    timeout: Option<Duration>,
    cancel: &CancelToken,
) -> Result<Precheck, PrecheckError> {
    let layout = resolve_repo_layout(repo);
    match classify_repo(repo, &layout, git_binary, extra_config, timeout, cancel) {
        PrecheckOutcome::Ready(precheck) => Ok(precheck),
        PrecheckOutcome::Failed(message) => Err(PrecheckError { message }),
        PrecheckOutcome::Cancelled => Err(PrecheckError {
            message: "precheck cancelled".into(),
        }),
    }
}

/// 解析 `git status --porcelain=v2 --branch` 并检查 gitdir 状态文件。
pub(crate) fn parse_porcelain_v2(text: &str, layout: &RepoLayout) -> Precheck {
    let mut precheck = Precheck {
        repo: layout.repo.clone(),
        gitdir: layout.gitdir.clone(),
        repo_key: layout.repo_key.clone(),
        lock_key: layout.lock_key.clone(),
        branch: None,
        upstream: None,
        dirty: false,
        untracked: false,
        modified: false,
        detached_head: false,
        in_progress: None,
        no_upstream: false,
        submodule_dirty: false,
    };
    let mut upstream_seen = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            let head = rest.trim();
            if head == "(detached)" {
                precheck.detached_head = true;
                precheck.branch = None;
            } else if !head.is_empty() {
                precheck.branch = Some(head.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("# branch.upstream ") {
            let upstream = rest.trim();
            if !upstream.is_empty() {
                precheck.upstream = Some(upstream.to_string());
                upstream_seen = true;
            }
        } else if let Some(rest) = line.strip_prefix("1 ") {
            let mut fields = rest.splitn(8, ' ');
            let xy = fields.next().unwrap_or("..");
            let sub = fields.next().unwrap_or("N...");
            if sub.starts_with('S') {
                let sub_changed = sub.chars().skip(1).any(|c| c != '.');
                if xy != ".." || sub_changed {
                    precheck.submodule_dirty = true;
                }
            } else if xy != ".." {
                precheck.dirty = true;
                precheck.modified = true;
            }
        } else if line.starts_with("2 ") || line.starts_with("u ") {
            precheck.dirty = true;
            precheck.modified = true;
        } else if line.starts_with("? ") {
            precheck.dirty = true;
            precheck.untracked = true;
        }
    }
    precheck.in_progress = detect_in_progress(&layout.gitdir);
    precheck.no_upstream = !precheck.detached_head && !upstream_seen;
    precheck
}

/// 检查 gitdir 下表示进行中操作的状态文件/目录。
pub(crate) fn detect_in_progress(gitdir: &Path) -> Option<InProgress> {
    if gitdir.join("rebase-merge").is_dir() {
        Some(InProgress::RebaseMerge)
    } else if gitdir.join("rebase-apply").is_dir() {
        Some(InProgress::RebaseApply)
    } else if gitdir.join("MERGE_HEAD").is_file() {
        Some(InProgress::Merge)
    } else if gitdir.join("CHERRY_PICK_HEAD").is_file() {
        Some(InProgress::CherryPick)
    } else if gitdir.join("REVERT_HEAD").is_file() {
        Some(InProgress::Revert)
    } else if gitdir.join("BISECT_LOG").is_file() {
        Some(InProgress::Bisect)
    } else if gitdir.join("sequencer").is_dir() {
        Some(InProgress::Sequencer)
    } else {
        None
    }
}
