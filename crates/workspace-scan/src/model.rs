//! 扫描结果模型：DiscoveredRepo / RepoGroup / ScanReport / 增量差异。

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoKind {
    /// 普通仓库（`.git` 目录，或 `.git` 文件指向 worktrees/modules 之外的路径）。
    Repo,
    /// linked worktree（`.git` 文件指向 `<主仓>/.git/worktrees/...`）。
    Worktree,
    /// submodule（`.git` 文件指向 `<主仓>/.git/modules/...`）；扫描结果中
    /// 不放入 `repos` 列表，只记录到 [`RepoGroup::submodules`]。
    Submodule,
}

impl RepoKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Worktree => "worktree",
            Self::Submodule => "submodule",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredRepo {
    /// 绝对路径（词法规范化，不跟随符号链接改写显示路径）。
    pub path: PathBuf,
    /// 相对扫描根的路径（扫描根自身被发现时为空路径）。
    pub rel_path: PathBuf,
    pub kind: RepoKind,
    /// 仅 worktree：主仓根目录。
    pub worktree_of: Option<PathBuf>,
    /// 目录名（仓库根目录的 basename）。
    pub name: String,
    /// `.git` 文件里解析出的 gitdir（仅 `.git` 文件仓库有值）。
    pub gitdir: Option<PathBuf>,
    /// 仅 `include_bare = true` 时纳入的 bare 仓库为 `true`。
    pub is_bare: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoGroup {
    /// 主仓根目录。
    pub main: PathBuf,
    /// 同一主仓下的 linked worktree 根目录（升序去重）。
    pub worktrees: Vec<PathBuf>,
    /// 同一主仓下的 submodule 工作树目录（不进仓库列表；升序去重）。
    pub submodules: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanStats {
    pub elapsed: Duration,
    /// 实际读取/检查过的目录数（含仓库根）。
    pub dirs_scanned: u64,
    /// 因默认剪枝清单或自定义 glob 跳过的目录数。
    pub dirs_pruned: u64,
    /// 因深度上限跳过的目录数。
    pub dirs_depth_skipped: u64,
    /// 因 `(dev, ino)` / 规范路径已访问而跳过的目录数（符号链接/junction 环）。
    pub symlink_cycles_skipped: u64,
    /// 发现但按配置排除的 bare 仓库数。
    pub bare_skipped: u64,
    /// `.git` 文件无法解析的目录数。
    pub malformed_git_files: u64,
    /// 读取目录/元数据失败次数（权限等）。
    pub io_errors: u64,
}

impl Default for ScanStats {
    fn default() -> Self {
        Self {
            elapsed: Duration::ZERO,
            dirs_scanned: 0,
            dirs_pruned: 0,
            dirs_depth_skipped: 0,
            symlink_cycles_skipped: 0,
            bare_skipped: 0,
            malformed_git_files: 0,
            io_errors: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReport {
    pub root: PathBuf,
    pub repos: Vec<DiscoveredRepo>,
    pub groups: Vec<RepoGroup>,
    pub stats: ScanStats,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoChange {
    pub before: DiscoveredRepo,
    pub after: DiscoveredRepo,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScanDiff {
    pub added: Vec<DiscoveredRepo>,
    pub removed: Vec<DiscoveredRepo>,
    pub changed: Vec<RepoChange>,
    pub groups_changed: bool,
}

impl ScanDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.changed.is_empty()
            && !self.groups_changed
    }
}

#[derive(Debug, Clone)]
pub struct IncrementalScan {
    pub report: ScanReport,
    pub diff: ScanDiff,
}
