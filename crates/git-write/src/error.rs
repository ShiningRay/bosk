//! 提交 / 分支失败模型与到 [`git_engine::WriteError`] 的映射。

use std::fmt;
use std::path::PathBuf;

use conflict::{ConflictEntry, OperationKind, RebaseKind};
use git_engine::{WriteError, WriteErrorKind};
use signing::SigningFailureKind;

/// 提交 / amend 失败。两种变体都保留用户原稿 `draft`，绝不因失败丢弃。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    /// git 钩子（`prepare-commit-msg` / `pre-commit` / `commit-msg` 等）以非零
    /// 退出码拒绝提交。
    ///
    /// `hook_output` 合并捕获 git 进程的 stdout 与 stderr（Git 会把钩子的
    /// stdout/stderr 都输出到自己的 stderr）；静默拒绝时为空串。
    /// `draft` 是调用方传入的原始消息（未做任何清理/截断）。
    Rejected { hook_output: String, draft: String },
    /// 签名失败（gpg/ssh-keygen 缺失、未配置 signingkey、key 过期/不可用、
    /// pinentry 取消等）。提交对象未创建，绝不自动降级为未签名提交；
    /// `draft` 仍保留用户原稿，`kind` 给出分类。
    SigningFailed {
        kind: SigningFailureKind,
        error: Box<WriteError>,
        draft: String,
    },
    /// 其它失败（无暂存内容、index.lock 冲突、空消息、进程无法启动等）。
    /// `error` 保留映射后的 [`WriteErrorKind`] / stderr / exit_code，`draft`
    /// 仍是用户原稿。
    Failed {
        error: Box<WriteError>,
        draft: String,
    },
}

impl CommitError {
    /// 映射后的错误类别；[`CommitError::Rejected`] 恒为
    /// [`WriteErrorKind::HookRejected`]。
    pub fn kind(&self) -> WriteErrorKind {
        match self {
            Self::Rejected { .. } => WriteErrorKind::HookRejected,
            Self::SigningFailed { error, .. } | Self::Failed { error, .. } => error.kind,
        }
    }

    /// 用户原始消息草稿（失败时保留）。
    pub fn draft(&self) -> &str {
        match self {
            Self::Rejected { draft, .. }
            | Self::SigningFailed { draft, .. }
            | Self::Failed { draft, .. } => draft,
        }
    }

    /// 钩子拒绝时捕获的输出；其它失败为 `None`。
    pub fn hook_output(&self) -> Option<&str> {
        match self {
            Self::Rejected { hook_output, .. } => Some(hook_output),
            Self::SigningFailed { .. } | Self::Failed { .. } => None,
        }
    }

    /// 是否由钩子拒绝导致。
    pub fn is_hook_rejected(&self) -> bool {
        matches!(self, Self::Rejected { .. })
    }

    /// 是否由签名失败导致（不自动降级为未签名提交）。
    pub fn is_signing_failure(&self) -> bool {
        matches!(self, Self::SigningFailed { .. })
    }

    /// 签名失败分类；非签名失败为 `None`。
    pub fn signing_failure_kind(&self) -> Option<SigningFailureKind> {
        match self {
            Self::SigningFailed { kind, .. } => Some(*kind),
            _ => None,
        }
    }

    /// 以引用形式取得映射后的 [`WriteError`]（克隆）。
    pub fn to_write_error(&self) -> WriteError {
        self.clone().into()
    }
}

impl From<CommitError> for WriteError {
    fn from(err: CommitError) -> Self {
        match err {
            CommitError::Rejected { hook_output, .. } => WriteError {
                kind: WriteErrorKind::HookRejected,
                context: "commit",
                message: "git hook rejected commit".to_owned(),
                lock_conflict: false,
                hook_rejected: Some(hook_output.clone()),
                exit_code: None,
                stderr: hook_output,
            },
            CommitError::Failed { error, .. } => *error,
            CommitError::SigningFailed { error, .. } => *error,
        }
    }
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommitError::Rejected { draft, .. } => write!(
                f,
                "git-write commit rejected by hook (draft preserved: {} bytes)",
                draft.len()
            ),
            CommitError::Failed { error, draft } => {
                write!(f, "{error} (draft preserved: {} bytes)", draft.len())
            }
            CommitError::SigningFailed { kind, error, draft } => write!(
                f,
                "git commit signing failed ({kind:?}): {error} (draft preserved: {} bytes)",
                draft.len()
            ),
        }
    }
}

impl std::error::Error for CommitError {}

/// 分支操作失败（创建 / 删除 / 重命名 / checkout / 远端删除）。
///
/// 明确区分需要用户确认的脏工作区（[`BranchError::DirtyWorktree`]）、
/// worktree 分支占用（含占用路径）、当前分支删除与未合并分支拒绝；其余
/// git 失败保留映射后的 [`WriteError`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchError {
    /// 工作区有 staged / unstaged / untracked 变更，且调用方未设置
    /// `BranchOpOptions::allow_dirty`。HEAD 与工作区均未改动。
    DirtyWorktree { status: String },
    /// 目标分支已在其它 worktree 检出；`worktree_path` 是占用者路径。
    WorktreeOccupied {
        branch: String,
        worktree_path: PathBuf,
    },
    /// 试图删除当前 worktree 正在检出的分支（git 禁止，即使 force）。
    CurrentBranch { branch: String },
    /// 非强制删除（`-d`）被 git 拒绝：分支尚未完全合并；显式 `force=true`
    /// 才使用 `-D`。
    NotMerged { branch: String, stderr: String },
    /// 其它失败（非法/不存在的分支名、分支已存在、start 无效、lock 冲突、
    /// spawn 失败、远端拒绝等），已映射到 [`WriteErrorKind`]。
    Failed { error: Box<WriteError> },
}

impl BranchError {
    /// 映射后的错误类别；前四种显式变体均为
    /// [`WriteErrorKind::Precondition`]。
    pub fn kind(&self) -> WriteErrorKind {
        match self {
            Self::DirtyWorktree { .. }
            | Self::WorktreeOccupied { .. }
            | Self::CurrentBranch { .. }
            | Self::NotMerged { .. } => WriteErrorKind::Precondition,
            Self::Failed { error } => error.kind,
        }
    }

    /// 以拥有所有权的形式取得映射后的 [`WriteError`]。
    pub fn to_write_error(&self) -> WriteError {
        self.clone().into()
    }

    /// 占用冲突对应的 worktree 路径；其它变体为 `None`。
    pub fn worktree_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::WorktreeOccupied { worktree_path, .. } => Some(worktree_path),
            _ => None,
        }
    }

    /// 脏工作区时的 `git status --porcelain` 输出；其它变体为 `None`。
    pub fn dirty_status(&self) -> Option<&str> {
        match self {
            Self::DirtyWorktree { status } => Some(status),
            _ => None,
        }
    }
}

impl From<BranchError> for WriteError {
    fn from(err: BranchError) -> Self {
        match err {
            BranchError::DirtyWorktree { status } => {
                let entries = status
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .count();
                let first = status
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("dirty");
                WriteError {
                    kind: WriteErrorKind::Precondition,
                    context: "checkout",
                    message: format!(
                        "worktree is dirty ({entries} changed/untracked path(s)); checkout requires confirmation (allow_dirty=true): {first}"
                    ),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: None,
                    stderr: status,
                }
            }
            BranchError::WorktreeOccupied {
                branch,
                worktree_path,
            } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "branch",
                message: format!(
                    "branch '{branch}' is checked out in another worktree at {}",
                    worktree_path.display()
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            },
            BranchError::CurrentBranch { branch } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "branch delete",
                message: format!(
                    "cannot delete branch '{branch}': it is currently checked out in this worktree"
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            },
            BranchError::NotMerged { branch, stderr } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "branch delete",
                message: format!(
                    "branch '{branch}' is not fully merged; refusing non-force delete (use force=true / git branch -D to force)"
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr,
            },
            BranchError::Failed { error } => *error,
        }
    }
}

impl fmt::Display for BranchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirtyWorktree { status } => write!(
                f,
                "worktree is dirty ({} status line(s)); checkout requires confirmation",
                status
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .count()
            ),
            Self::WorktreeOccupied {
                branch,
                worktree_path,
            } => write!(
                f,
                "branch '{branch}' is checked out in another worktree at {}",
                worktree_path.display()
            ),
            Self::CurrentBranch { branch } => {
                write!(f, "cannot delete current branch '{branch}'")
            }
            Self::NotMerged { branch, .. } => {
                write!(
                    f,
                    "branch '{branch}' is not fully merged; force delete required"
                )
            }
            Self::Failed { error } => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for BranchError {}

/// merge / rebase / 交互式 rebase 失败与操作前保护拒绝。
///
/// 前六种显式变体均映射 [`WriteErrorKind::Precondition`]（状态不满足，仓库
/// 未被改动或保持暂停供 continue/abort）；其余 git 失败保留映射后的
/// [`WriteError`] 及其 [`WriteErrorKind`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeRebaseError {
    /// 工作区有 staged / unstaged / untracked 变更，且本次调用未显式设置
    /// `allow_dirty = true`。尚未执行任何变更命令。
    DirtyWorktree { status: String },
    /// 已有 merge / rebase / cherry-pick / revert 进行中（由
    /// [`conflict::detect_conflict_state`] 检测），拒绝开始新操作。
    InProgress {
        operation: OperationKind,
        rebase_kind: Option<RebaseKind>,
        git_dir: PathBuf,
    },
    /// continue / abort 时没有对应类型的进行中操作。
    NotInProgress { operation: OperationKind },
    /// continue / abort 请求的操作类型与当前进行中的操作不一致。
    OperationMismatch {
        requested: OperationKind,
        detected: OperationKind,
    },
    /// 仍有未解决的冲突路径（index 中存在 unmerged stage 条目）；需要先
    /// 落盘解决并 `git add` 暂存，未执行 git 命令。
    UnresolvedConflicts {
        operation: OperationKind,
        files: Vec<ConflictEntry>,
    },
    /// 交互式 rebase 的 todo 列表在 spawn 前校验失败（空列表、首项为
    /// squash/fixup、reword 空消息或含 NUL 等）。
    InvalidTodo { reason: String },
    /// 其它 git 失败（无效 revision、`--ff-only` 不可快进、解锁冲突、钩子
    /// 拒绝、spawn 失败、读回失败等），已映射到 [`WriteErrorKind`]。
    Failed { error: Box<WriteError> },
}

impl MergeRebaseError {
    /// 映射后的错误类别；显式前置条件变体恒为
    /// [`WriteErrorKind::Precondition`]。
    pub fn kind(&self) -> WriteErrorKind {
        match self {
            Self::DirtyWorktree { .. }
            | Self::InProgress { .. }
            | Self::NotInProgress { .. }
            | Self::OperationMismatch { .. }
            | Self::UnresolvedConflicts { .. }
            | Self::InvalidTodo { .. } => WriteErrorKind::Precondition,
            Self::Failed { error } => error.kind,
        }
    }

    /// 以拥有所有权的形式取得映射后的 [`WriteError`]。
    pub fn to_write_error(&self) -> WriteError {
        self.clone().into()
    }

    /// 脏工作区时的 `git status --porcelain` 输出；其它变体为 `None`。
    pub fn dirty_status(&self) -> Option<&str> {
        match self {
            Self::DirtyWorktree { status } => Some(status),
            _ => None,
        }
    }

    /// 未解决冲突文件列表；其它变体为 `None`。
    pub fn conflict_files(&self) -> Option<&[ConflictEntry]> {
        match self {
            Self::UnresolvedConflicts { files, .. } => Some(files),
            _ => None,
        }
    }
}

impl From<MergeRebaseError> for WriteError {
    fn from(err: MergeRebaseError) -> Self {
        match err {
            MergeRebaseError::DirtyWorktree { status } => {
                let entries = status
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .count();
                let first = status
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("dirty");
                WriteError {
                    kind: WriteErrorKind::Precondition,
                    context: "preflight",
                    message: format!(
                        "worktree is dirty ({entries} changed/untracked path(s)); merge/rebase requires a clean worktree (or allow_dirty=true to let git decide): {first}"
                    ),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: None,
                    stderr: status,
                }
            }
            MergeRebaseError::InProgress {
                operation,
                rebase_kind,
                git_dir,
            } => {
                let backend = rebase_kind
                    .map(|kind| format!(" [{}]", kind.label()))
                    .unwrap_or_default();
                WriteError {
                    kind: WriteErrorKind::Precondition,
                    context: "preflight",
                    message: format!(
                        "cannot start a new operation: {operation}{backend} is already in progress ({}) at {}; continue or abort it first",
                        operation.marker(),
                        git_dir.display()
                    ),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: None,
                    stderr: String::new(),
                }
            }
            MergeRebaseError::NotInProgress { operation } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "continue/abort",
                message: format!("no {operation} operation is in progress"),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            },
            MergeRebaseError::OperationMismatch {
                requested,
                detected,
            } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "continue/abort",
                message: format!(
                    "cannot {requested} this operation: a {detected} operation is in progress instead"
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            },
            MergeRebaseError::UnresolvedConflicts { operation, files } => {
                let paths: Vec<&str> = files.iter().map(|entry| entry.path.as_str()).collect();
                WriteError {
                    kind: WriteErrorKind::Precondition,
                    context: "continue",
                    message: format!(
                        "cannot continue {operation}: {} conflicted path(s) remain unresolved: {}",
                        files.len(),
                        paths.join(", ")
                    ),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: None,
                    stderr: String::new(),
                }
            }
            MergeRebaseError::InvalidTodo { reason } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "interactive rebase",
                message: format!("invalid interactive rebase todo: {reason}"),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            },
            MergeRebaseError::Failed { error } => *error,
        }
    }
}

impl fmt::Display for MergeRebaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirtyWorktree { status } => write!(
                f,
                "worktree is dirty ({} status line(s)); merge/rebase requires a clean worktree",
                status
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .count()
            ),
            Self::InProgress {
                operation, git_dir, ..
            } => write!(
                f,
                "{operation} is already in progress at {}; continue or abort it first",
                git_dir.display()
            ),
            Self::NotInProgress { operation } => {
                write!(f, "no {operation} operation is in progress")
            }
            Self::OperationMismatch {
                requested,
                detected,
            } => write!(
                f,
                "cannot {requested}: a {detected} operation is in progress instead"
            ),
            Self::UnresolvedConflicts { operation, files } => write!(
                f,
                "cannot continue {operation}: {} conflicted path(s) remain unresolved",
                files.len()
            ),
            Self::InvalidTodo { reason } => {
                write!(f, "invalid interactive rebase todo: {reason}")
            }
            Self::Failed { error } => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for MergeRebaseError {}

/// stash 操作失败。
///
/// 注意：`stash push` 无本地改动是正常结果（[`crate::StashPushResult::NoChanges`]），
/// `stash apply` / `stash pop` 冲突是正常结果（[`crate::StashApplyResult::Conflict`]），
/// 都不属于本错误类型。这里只表示参数校验失败或 git 命令失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StashError {
    /// 指定的 stash 引用不存在或无法解析为 stash 提交（例如仓库没有 stash 时的
    /// 默认 `stash@{0}`、越界的 `stash@{9}`、已被 pop/drop 的项）。映射
    /// [`WriteErrorKind::Precondition`]。
    NotFound { stash_ref: String, stderr: String },
    /// 参数校验失败（空/前导 `-`/含 NUL 的引用或消息等）或 git 命令失败，
    /// 已映射到 [`WriteErrorKind`]（锁冲突、前置条件、spawn、其它）。
    Failed { error: Box<WriteError> },
}

impl StashError {
    /// 映射后的错误类别；[`StashError::NotFound`] 恒为
    /// [`WriteErrorKind::Precondition`]。
    pub fn kind(&self) -> WriteErrorKind {
        match self {
            Self::NotFound { .. } => WriteErrorKind::Precondition,
            Self::Failed { error } => error.kind,
        }
    }

    /// 以拥有所有权的形式取得映射后的 [`WriteError`]。
    pub fn to_write_error(&self) -> WriteError {
        self.clone().into()
    }
}

impl From<StashError> for WriteError {
    fn from(err: StashError) -> Self {
        match err {
            StashError::NotFound { stash_ref, stderr } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "stash",
                message: format!(
                    "stash reference '{stash_ref}' not found or not a valid stash commit"
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr,
            },
            StashError::Failed { error } => *error,
        }
    }
}

impl fmt::Display for StashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { stash_ref, .. } => {
                write!(f, "stash reference '{stash_ref}' not found or invalid")
            }
            Self::Failed { error } => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for StashError {}

/// tag 操作失败（创建 / 删除 / 推送 / 删除远端 tag）。
///
/// 前四种显式变体均为前置条件类错误，映射 [`WriteErrorKind::Precondition`]；
/// 锁冲突、远端失败、spawn 失败等保留在 [`TagError::Failed`] 的
/// [`WriteError`] 中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagError {
    /// 同名 tag 已存在（git 拒绝覆盖；永不使用 `--force`）。
    AlreadyExists { name: String, stderr: String },
    /// tag 名不合法（空、前导 `-`、含 NUL、`git check-ref-format` 拒绝或 git
    /// 报 `not a valid tag name`）。
    InvalidName {
        name: String,
        reason: String,
        stderr: String,
    },
    /// 本地或远端 tag 不存在（删除不存在的本地 tag、推送不存在的本地 tag 等）。
    NotFound { name: String, stderr: String },
    /// 附注 tag 缺少非空消息（`create_tag` 的 `message` 为 `None`/空/全空白，
    /// 或 `WriteOp::Tag` 的 `message_file` 缺失/为空文件）。本 crate 永不打开编辑器。
    EmptyMessage { name: String },
    /// 请求签名 tag，但 `annotate = false`（轻量 tag 无法签名）。
    SignedTagRequiresAnnotation { name: String },
    /// 签名 tag 失败（gpg/ssh-keygen 缺失、未配置 signingkey、pinentry 取消等）。
    /// 不自动降级为未签名 tag。
    SigningFailed {
        kind: SigningFailureKind,
        name: String,
        error: Box<WriteError>,
    },
    /// 其它失败（锁冲突、远端/网络失败、无效 target、spawn 失败等），已映射
    /// [`WriteErrorKind`]。
    Failed { error: Box<WriteError> },
}

impl TagError {
    /// 映射后的错误类别；前四种显式变体恒为
    /// [`WriteErrorKind::Precondition`]。
    pub fn kind(&self) -> WriteErrorKind {
        match self {
            Self::AlreadyExists { .. }
            | Self::InvalidName { .. }
            | Self::NotFound { .. }
            | Self::EmptyMessage { .. }
            | Self::SignedTagRequiresAnnotation { .. } => WriteErrorKind::Precondition,
            Self::SigningFailed { error, .. } | Self::Failed { error } => error.kind,
        }
    }

    /// 以拥有所有权的形式取得映射后的 [`WriteError`]。
    pub fn to_write_error(&self) -> WriteError {
        self.clone().into()
    }
}

impl From<TagError> for WriteError {
    fn from(err: TagError) -> Self {
        match err {
            TagError::AlreadyExists { name, stderr } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "tag create",
                message: format!("tag '{name}' already exists"),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr,
            },
            TagError::InvalidName {
                name,
                reason,
                stderr,
            } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "tag",
                message: format!("invalid tag name '{name}': {reason}"),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr,
            },
            TagError::NotFound { name, stderr } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "tag",
                message: format!("tag '{name}' not found"),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr,
            },
            TagError::EmptyMessage { name } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "tag create",
                message: format!(
                    "annotated tag '{name}' requires a non-empty message (no editor is opened)"
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            },
            TagError::SignedTagRequiresAnnotation { name } => WriteError {
                kind: WriteErrorKind::Precondition,
                context: "tag create",
                message: format!(
                    "signed tag '{name}' must be annotated (annotate=true with a non-empty message)"
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            },
            TagError::SigningFailed { error, .. } => *error,
            TagError::Failed { error } => *error,
        }
    }
}

impl fmt::Display for TagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyExists { name, .. } => write!(f, "tag '{name}' already exists"),
            Self::InvalidName { name, reason, .. } => {
                write!(f, "invalid tag name '{name}': {reason}")
            }
            Self::NotFound { name, .. } => write!(f, "tag '{name}' not found"),
            Self::EmptyMessage { name } => {
                write!(f, "annotated tag '{name}' requires a non-empty message")
            }
            Self::SignedTagRequiresAnnotation { name } => {
                write!(f, "signed tag '{name}' must be annotated with a message")
            }
            Self::SigningFailed { kind, name, error } => {
                write!(f, "git tag signing failed for '{name}' ({kind:?}): {error}")
            }
            Self::Failed { error } => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for TagError {}

/// reflog 列表 / 单条详情 / 恢复到某条 reflog 记录失败。
///
/// 前三种显式变体均映射 [`WriteErrorKind::Precondition`]（状态或输入不满足，
/// 仓库未被改动）；锁冲突、权限拒绝、spawn 失败、解析失败等保留在
/// [`ReflogError::Failed`] 的 [`WriteError`] 中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReflogError {
    /// 工作区有 staged / unstaged / untracked 变更，且调用方未设置
    /// `ResetToReflogOptions::allow_dirty`。HEAD、index、worktree 与 reflog 均未改动。
    DirtyWorktree { status: String },
    /// reflog selector（`<ref>@{<n>}`）或 revision / oid 无效、不存在、越界，
    /// 或目标不是 commit。HEAD 与工作区未改动。
    InvalidSelector { selector: String, stderr: String },
    /// 列出的 ref 不存在或尚无 reflog（如未出生分支、未知分支名）。
    ///
    /// 已过期但 ref 仍存在的空 reflog 由 [`crate::reflog_list`] 返回空 `Vec`
    /// （git 退出 0 且无输出），不属于本错误。
    RefNotFound { refname: String, stderr: String },
    /// 其它失败（参数校验、index.lock 冲突、权限拒绝、git 命令失败、spawn
    /// 失败、输出解析失败、reset 后读回 HEAD 失败等），已映射
    /// [`WriteErrorKind`]。
    Failed { error: Box<WriteError> },
}

impl ReflogError {
    /// 映射后的错误类别；前三种显式变体恒为
    /// [`WriteErrorKind::Precondition`]。
    pub fn kind(&self) -> WriteErrorKind {
        match self {
            Self::DirtyWorktree { .. }
            | Self::InvalidSelector { .. }
            | Self::RefNotFound { .. } => WriteErrorKind::Precondition,
            Self::Failed { error } => error.kind,
        }
    }

    /// 以拥有所有权的形式取得映射后的 [`WriteError`]。
    pub fn to_write_error(&self) -> WriteError {
        self.clone().into()
    }

    /// 脏工作区时的 `git status --porcelain` 输出；其它变体为 `None`。
    pub fn dirty_status(&self) -> Option<&str> {
        match self {
            Self::DirtyWorktree { status } => Some(status),
            _ => None,
        }
    }
}

impl From<ReflogError> for WriteError {
    fn from(err: ReflogError) -> Self {
        match err {
            ReflogError::DirtyWorktree { status } => {
                let entries = status
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .count();
                let first = status
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("dirty");
                WriteError {
                    kind: WriteErrorKind::Precondition,
                    context: "reflog reset",
                    message: format!(
                        "worktree is dirty ({entries} changed/untracked path(s)); reflog reset requires a clean worktree (set allow_dirty=true to proceed; --hard permanently discards tracked changes and overwrites colliding untracked files): {first}"
                    ),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: None,
                    stderr: status,
                }
            }
            ReflogError::InvalidSelector { selector, stderr } => {
                let summary = stderr
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("not found or not a valid reflog entry/commit");
                WriteError {
                    kind: WriteErrorKind::Precondition,
                    context: "reflog",
                    message: format!("invalid reflog selector or revision '{selector}': {summary}"),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: None,
                    stderr,
                }
            }
            ReflogError::RefNotFound { refname, stderr } => {
                let summary = stderr.lines().map(str::trim).find(|line| !line.is_empty());
                let detail = summary.map(|line| format!(": {line}")).unwrap_or_default();
                WriteError {
                    kind: WriteErrorKind::Precondition,
                    context: "reflog",
                    message: format!("no reflog found for ref '{refname}'{detail}"),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: None,
                    stderr,
                }
            }
            ReflogError::Failed { error } => *error,
        }
    }
}

impl fmt::Display for ReflogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirtyWorktree { status } => write!(
                f,
                "worktree is dirty ({} status line(s)); reflog reset requires a clean worktree",
                status
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .count()
            ),
            Self::InvalidSelector { selector, .. } => {
                write!(f, "invalid reflog selector or revision '{selector}'")
            }
            Self::RefNotFound { refname, .. } => {
                write!(f, "no reflog found for ref '{refname}'")
            }
            Self::Failed { error } => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for ReflogError {}

/// Stage / Unstage 失败（issue #112 核心部分）。
///
/// 前两种显式变体均映射 [`WriteErrorKind::Precondition`]（参数或路径前置条件
/// 不满足，仓库未被改动）；锁冲突、权限拒绝、spawn 失败等保留在
/// [`StageError::Failed`] 的 [`WriteError`] 中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageError {
    /// 路径参数校验失败（空路径列表、空路径、含 NUL、以 `:` 开头的 pathspec
    /// magic），在 spawn git 之前拒绝，不产生任何命令事件。
    InvalidPath {
        context: &'static str,
        reason: String,
    },
    /// git 拒绝路径集：路径不存在、pathspec 未匹配任何文件、位于仓库之外，
    /// 或被 `.gitignore` 忽略（永不使用 `-f` 强制添加）。
    PathsRejected {
        context: &'static str,
        paths: Vec<PathBuf>,
        stderr: String,
    },
    /// 其它失败（index.lock 冲突、权限拒绝、spawn 失败、git 无法判断 HEAD
    /// 状态等），已映射到 [`WriteErrorKind`]。
    Failed { error: Box<WriteError> },
}

impl StageError {
    /// 映射后的错误类别；[`StageError::InvalidPath`] 与
    /// [`StageError::PathsRejected`] 恒为 [`WriteErrorKind::Precondition`]。
    pub fn kind(&self) -> WriteErrorKind {
        match self {
            Self::InvalidPath { .. } | Self::PathsRejected { .. } => WriteErrorKind::Precondition,
            Self::Failed { error } => error.kind,
        }
    }

    /// 以拥有所有权的形式取得映射后的 [`WriteError`]。
    pub fn to_write_error(&self) -> WriteError {
        self.clone().into()
    }
}

impl From<StageError> for WriteError {
    fn from(err: StageError) -> Self {
        match err {
            StageError::InvalidPath { context, reason } => WriteError {
                kind: WriteErrorKind::Precondition,
                context,
                message: format!("invalid {context} path: {reason}"),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            },
            StageError::PathsRejected {
                context,
                paths,
                stderr,
            } => {
                let summary = stderr
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("pathspec rejected by git");
                let requested = if paths.is_empty() {
                    String::new()
                } else {
                    let shown: Vec<String> = paths
                        .iter()
                        .map(|path| path.as_os_str().to_string_lossy().into_owned())
                        .collect();
                    format!("; requested path(s): {}", shown.join(", "))
                };
                WriteError {
                    kind: WriteErrorKind::Precondition,
                    context,
                    message: format!(
                        "git {context} rejected path(s): {summary}{requested}; paths must exist in the repository (for unstage: in HEAD or the index), must stay inside the worktree, and ignored paths are never force-added"
                    ),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: None,
                    stderr,
                }
            }
            StageError::Failed { error } => *error,
        }
    }
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StageError::InvalidPath { context, reason } => {
                write!(f, "invalid {context} path: {reason}")
            }
            StageError::PathsRejected {
                context, stderr, ..
            } => {
                let summary = stderr
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("pathspec rejected by git");
                write!(f, "git {context} rejected path(s): {summary}")
            }
            StageError::Failed { error } => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for StageError {}
