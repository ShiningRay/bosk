//! 数据模型：`RepoGroup { main, worktrees[], submodules[] }`、worktree/submodule
//! 信息、指针变更与操作选项。

use std::path::{Path, PathBuf};

use crate::error::GroupError;
use crate::git::{GitExecutor, LockedRepo};
use crate::lock::gitdir_lock_key;
use crate::parse::{parse_submodule_status, parse_worktree_list};
use crate::path_util::{normalize_existing_path, path_key, paths_equal};

/// 同一主仓下的关联仓库集合：主仓 + linked worktrees + submodules。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoGroup {
    /// 主仓根目录（规范化后的主 worktree 路径）。
    pub main: PathBuf,
    /// `git worktree list --porcelain` 的完整列表（含主 worktree 自身）。
    pub worktrees: Vec<WorktreeInfo>,
    /// `git submodule status` 的完整列表（含未初始化 submodule）。
    pub submodules: Vec<SubmoduleInfo>,
}

impl RepoGroup {
    /// 由主仓路径构建 RepoGroup：读取 `git worktree list --porcelain` 与
    /// `git submodule status`（使用默认执行器与全局 gitdir 锁）。
    pub fn discover(main: &Path) -> Result<Self, GroupError> {
        Self::discover_with(main, &GitExecutor::new())
    }

    /// 使用指定执行器（git 路径/额外 `-c` 配置/锁表）构建 RepoGroup。
    ///
    /// 两条只读命令在同一 gitdir 串行区内执行。`main` 取 worktree 列表首项
    /// （即主 worktree；若从 linked worktree 路径调用也能归位到主仓）。
    pub fn discover_with(main: &Path, executor: &GitExecutor) -> Result<Self, GroupError> {
        executor.serialized(main, |git| {
            let worktrees = worktree_list_locked(git)?;
            let submodules = submodule_status_locked(git)?;
            let main_path = worktrees
                .first()
                .map(|entry| normalize_existing_path(&entry.path))
                .unwrap_or_else(|| normalize_existing_path(main));
            Ok(RepoGroup {
                main: main_path,
                worktrees,
                submodules,
            })
        })
    }

    /// 从 workspace-scan 的扫描分组构建（扫描结果只提供主仓路径；worktree 与
    /// submodule 列表以 git 输出为权威复核）。使用默认执行器。
    pub fn from_scan_group(group: &workspace_scan::RepoGroup) -> Result<Self, GroupError> {
        Self::from_scan_group_with(group, &GitExecutor::new())
    }

    /// 从 workspace-scan 的扫描分组构建（使用指定执行器）。
    pub fn from_scan_group_with(
        group: &workspace_scan::RepoGroup,
        executor: &GitExecutor,
    ) -> Result<Self, GroupError> {
        Self::discover_with(&group.main, executor)
    }

    /// 转成 workspace-scan 的分组模型：`worktrees` 为除主 worktree 外的
    /// linked worktree 绝对路径，`submodules` 为 submodule 工作树绝对路径，
    /// 两者按规范化路径键升序去重。
    pub fn to_scan_group(&self) -> workspace_scan::RepoGroup {
        let mut worktrees: Vec<PathBuf> = self
            .worktrees
            .iter()
            .filter(|worktree| !paths_equal(&worktree.path, &self.main))
            .map(|worktree| normalize_existing_path(&worktree.path))
            .collect();
        worktrees.sort_by_key(|path| path_key(path));
        worktrees.dedup_by(|a, b| path_key(a) == path_key(b));
        let mut submodules: Vec<PathBuf> = self
            .submodules
            .iter()
            .map(|submodule| normalize_existing_path(&self.main.join(&submodule.path)))
            .collect();
        submodules.sort_by_key(|path| path_key(path));
        submodules.dedup_by(|a, b| path_key(a) == path_key(b));
        workspace_scan::RepoGroup {
            main: self.main.clone(),
            worktrees,
            submodules,
        }
    }

    /// 主 worktree 条目（按规范化路径匹配 `self.main`）。
    pub fn main_worktree(&self) -> Option<&WorktreeInfo> {
        self.worktrees
            .iter()
            .find(|worktree| paths_equal(&worktree.path, &self.main))
    }

    /// 除主 worktree 外的 linked worktree 条目（保持 `git worktree list` 顺序）。
    pub fn linked_worktrees(&self) -> impl Iterator<Item = &WorktreeInfo> {
        self.worktrees
            .iter()
            .filter(move |worktree| !paths_equal(&worktree.path, &self.main))
    }

    /// 查找检出指定分支的 worktree 条目。
    pub fn worktree_for_branch(&self, branch: &str) -> Option<&WorktreeInfo> {
        self.worktrees
            .iter()
            .find(|worktree| worktree.branch.as_deref() == Some(branch))
    }

    /// 按相对路径查找 submodule 条目。
    pub fn submodule(&self, path: &str) -> Option<&SubmoduleInfo> {
        self.submodules
            .iter()
            .find(|submodule| submodule.path == path)
    }

    /// 本 RepoGroup 的每-gitdir 串行锁键（主仓 commondir 规范化路径）。
    pub fn gitdir_lock_key(&self) -> String {
        gitdir_lock_key(&self.main)
    }
}

fn worktree_list_locked(git: &LockedRepo) -> Result<Vec<WorktreeInfo>, GroupError> {
    let args = vec![
        "worktree".to_owned(),
        "list".to_owned(),
        "--porcelain".to_owned(),
    ];
    let output = git.run_checked(&args)?;
    parse_worktree_list(&output.stdout)
}

fn submodule_status_locked(git: &LockedRepo) -> Result<Vec<SubmoduleInfo>, GroupError> {
    let args = vec!["submodule".to_owned(), "status".to_owned(), "--".to_owned()];
    let output = git.run_checked(&args)?;
    parse_submodule_status(&output.stdout)
}

/// `git worktree list --porcelain` 的单个条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    /// worktree 工作目录路径（git 输出的原样路径）。
    pub path: PathBuf,
    /// 当前 HEAD 的提交 oid（bare 条目没有 HEAD 行时为 `None`）。
    pub head: Option<String>,
    /// 当前检出的分支短名（`refs/heads/` 已剥离）；detached/bare 时为 `None`。
    pub branch: Option<String>,
    /// 是否为 bare 仓库条目（porcelain `bare` 行）。
    pub bare: bool,
    /// 是否处于 detached HEAD（porcelain `detached` 行）。
    pub detached: bool,
    /// `None` = 未锁定；`Some(reason)` = 已锁定（无 reason 时为空字符串）。
    pub locked: Option<String>,
    /// `None` = 不可清理；`Some(reason)` = 可 prune 及原因。
    pub prunable: Option<String>,
}

impl WorktreeInfo {
    /// 是否已锁定。
    pub fn is_locked(&self) -> bool {
        self.locked.is_some()
    }

    /// 是否可被 `git worktree prune` 清理。
    pub fn is_prunable(&self) -> bool {
        self.prunable.is_some()
    }

    /// 锁定原因（无 reason 时为空字符串；未锁定时 `None`）。
    pub fn lock_reason(&self) -> Option<&str> {
        self.locked.as_deref()
    }
}

/// `git submodule status` 的状态前缀分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubmoduleState {
    /// 前缀为空格：已初始化且检出提交与 index 中 gitlink 一致。
    Clean,
    /// 前缀 `-`：未初始化（未 `submodule init`/未检出）。
    Uninitialized,
    /// 前缀 `+`：当前检出提交与父仓 index 中记录的 gitlink 不一致。
    Modified,
    /// 前缀 `U`：合并冲突。
    Conflict,
}

impl SubmoduleState {
    /// 对应的 `git submodule status` 前缀字符。
    pub fn prefix(self) -> char {
        match self {
            Self::Clean => ' ',
            Self::Uninitialized => '-',
            Self::Modified => '+',
            Self::Conflict => 'U',
        }
    }
}

/// `git submodule status` 的单个条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmoduleInfo {
    /// submodule 相对父仓的路径（输出中的 `<path>`）。
    pub path: String,
    /// 输出的提交 SHA（完整 oid；`+` 时为 submodule 当前检出提交）。
    pub sha: String,
    /// 状态前缀分类。
    pub state: SubmoduleState,
    /// `git describe` 描述（输出末尾括号内文本，无则 `None`）。
    pub describe: Option<String>,
    /// 是否未初始化（`state == Uninitialized`）。
    pub uninitialized: bool,
    /// 检出提交是否与父仓 index 记录不一致（`state == Modified`）。
    pub modified: bool,
}

impl SubmoduleInfo {
    /// 是否处于合并冲突（`state == Conflict`）。
    pub fn conflict(&self) -> bool {
        self.state == SubmoduleState::Conflict
    }
}

/// submodule 指针变更（父仓两个提交之间的 gitlink 差异）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerChange {
    /// 变更的 submodule 路径（重命名时为新路径）。
    pub path: String,
    /// 旧 gitlink SHA（新增时为全 0 oid，可用 [`Self::is_added`] 判断）。
    pub old_sha: String,
    /// 新 gitlink SHA（删除时为全 0 oid，可用 [`Self::is_removed`] 判断）。
    pub new_sha: String,
    /// 旧目标提交的标题（`git -C <submodule> log -1 --format=%s <sha>`）；
    /// 新增、目标对象不可得或 submodule 未检出时为 `None`。
    pub old_summary: Option<String>,
    /// 新目标提交的标题；删除或目标对象不可得时为 `None`。
    pub new_summary: Option<String>,
}

impl PointerChange {
    /// 是否为新增 submodule（旧 SHA 为全 0）。
    pub fn is_added(&self) -> bool {
        is_zero_oid(&self.old_sha)
    }

    /// 是否为删除 submodule（新 SHA 为全 0）。
    pub fn is_removed(&self) -> bool {
        is_zero_oid(&self.new_sha)
    }

    /// 是否为指针修改（旧/新 SHA 均非全 0）。
    pub fn is_modified(&self) -> bool {
        !self.is_added() && !self.is_removed()
    }
}

/// 判断 40/64 位全零 oid。
pub(crate) fn is_zero_oid(oid: &str) -> bool {
    !oid.is_empty() && oid.bytes().all(|byte| byte == b'0')
}

/// 分支占用信息：某分支正被某个 worktree 检出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchOccupant {
    /// 被占用的分支短名。
    pub branch: String,
    /// 检出该分支的 worktree 路径。
    pub path: PathBuf,
    /// 该 worktree 的锁定原因（未锁定为 `None`）。
    pub locked: Option<String>,
    /// 该 worktree 的 HEAD 提交 oid。
    pub head: Option<String>,
}

/// `git worktree add` 要检出的分支方式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeAddBranch {
    /// 检出一个已存在且未被其它 worktree 占用的分支。
    Existing(String),
    /// 用 `-b` 新建分支（可选起点 revision）。
    New {
        /// 新分支名（`git worktree add -b <name>`）。
        name: String,
        /// 新分支起点（`None` 为当前 HEAD）。
        start_point: Option<String>,
    },
}

/// `git worktree add` 选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeAddOptions {
    /// 新 worktree 的工作目录路径。
    pub path: PathBuf,
    /// 已有分支或新建分支。
    pub branch: WorktreeAddBranch,
}

impl WorktreeAddOptions {
    /// 检出已有分支。
    pub fn existing_branch(path: impl Into<PathBuf>, branch: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            branch: WorktreeAddBranch::Existing(branch.into()),
        }
    }

    /// 新建分支（起点为当前 HEAD）。
    pub fn new_branch(path: impl Into<PathBuf>, name: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            branch: WorktreeAddBranch::New {
                name: name.into(),
                start_point: None,
            },
        }
    }

    /// 从指定起点 revision 新建分支。
    pub fn new_branch_from(
        path: impl Into<PathBuf>,
        name: impl Into<String>,
        start_point: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            branch: WorktreeAddBranch::New {
                name: name.into(),
                start_point: Some(start_point.into()),
            },
        }
    }

    /// 目标分支名（用于占用预检）。
    pub fn branch_name(&self) -> &str {
        match &self.branch {
            WorktreeAddBranch::Existing(name) => name,
            WorktreeAddBranch::New { name, .. } => name,
        }
    }
}

/// `git submodule update` 选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmoduleUpdateOptions {
    /// 是否传 `--init`（默认 `true`）。
    pub init: bool,
    /// 是否传 `--recursive`（递归更新所有层级；`false` 仅顶层）。
    pub recursive: bool,
    /// 是否传 `--depth <n>`（浅克隆深度；`None` 为完整克隆）。
    pub depth: Option<u32>,
    /// 限定更新的 submodule 路径（空表示全部；始终以 `--` 与选项分隔）。
    pub paths: Vec<String>,
}

impl Default for SubmoduleUpdateOptions {
    fn default() -> Self {
        Self {
            init: true,
            recursive: false,
            depth: None,
            paths: Vec::new(),
        }
    }
}

impl SubmoduleUpdateOptions {
    /// 默认选项：`--init`、不递归、完整克隆、全部路径。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置是否 `--init`。
    pub fn with_init(mut self, init: bool) -> Self {
        self.init = init;
        self
    }

    /// 设置是否 `--recursive`。
    pub fn with_recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
        self
    }

    /// 设置 `--depth <n>`（`n` 必须大于 0，否则执行前返回参数错误）。
    pub fn with_depth(mut self, depth: u32) -> Self {
        self.depth = Some(depth);
        self
    }

    /// 追加一个限定路径。
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.paths.push(path.into());
        self
    }

    /// 追加多个限定路径。
    pub fn with_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.paths.extend(paths.into_iter().map(Into::into));
        self
    }
}
