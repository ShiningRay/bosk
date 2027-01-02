//! repo-group：Bosk 的 Submodules 与 Worktree 管理核心（`docs/plan.md` §10.3，
//! 需求③ / GitHub issue #53 核心部分）。
//!
//! # 数据模型
//! - [`RepoGroup`]：`{ main, worktrees[], submodules[] }`，由主仓路径出发读取
//!   `git worktree list --porcelain` 与 `git submodule status` 构建；
//!   可与 `workspace-scan` 的扫描分组互转（[`RepoGroup::from_scan_group`] /
//!   [`RepoGroup::to_scan_group`]）。
//! - [`WorktreeInfo`]：path / HEAD / branch / bare / detached / locked（含
//!   reason）/ prunable。
//! - [`SubmoduleInfo`]：sha / path / 状态前缀（`-` 未初始化、`+` 修改、`U`
//!   冲突、空格干净）/ describe。
//! - [`PointerChange`]：父仓两个提交间的 submodule 指针变化（旧 SHA → 新
//!   SHA + 目标提交标题）。
//!
//! # Submodule 操作（[`SubmoduleManager`]）
//! 列表与状态（[`SubmoduleManager::status`]）、`init`、`deinit` /
//! `deinit_all`、`update`（`--init` / `--recursive` / `--depth`，均以 `--`
//! 与路径分隔）、`sync`、指针变更视图（[`SubmoduleManager::pointer_changes`]）、
//! 跨仓库批量 update（[`batch_update_submodules`] /
//! [`batch_update_groups`]）。
//!
//! # Worktree 操作（[`WorktreeManager`]）
//! 列表、`add`（已有分支或 `-b` 新建分支 + 可选起点）、`remove`、`prune`、
//! `lock`（带 reason）/ `unlock`、分支占用冲突标注（[`BranchOccupant`] /
//! [`GroupError::BranchOccupied`]）、跨 worktree 批量操作
//! （[`for_each_worktree`] / [`run_git_across_worktrees`]）。
//!
//! # 调度红线：按 gitdir 串行
//! 同一 `RepoGroup`（主仓与 linked worktree 共享 commondir）的任何 git 任务
//! 按 gitdir 串行：[`RepoGroupLock`] 提供可共享锁表，[`GitExecutor`] 在
//! [`GitExecutor::serialized`] 内提供已持锁的 [`LockedRepo`]；各管理器的
//! 操作与批量操作都在 gitdir 串行区内执行，默认共用进程级全局锁表
//! （[`RepoGroupLock::global`]），也可注入独立锁表。
//!
//! # argv 纪律
//! 全部 git 命令以 argv 数组传给系统 `git` CLI（[`GitOptions`] 可在 `-C
//! <repo>` 与子命令之间追加 `-c key=value`），绝不拼 shell 字符串；路径/分支
//! 参数以 `--` 分隔；永不传 `--force` / `-f`；参数在 spawn 前校验（空值、
//! 前导 `-`、NUL 直接返回 [`GroupError::InvalidInput`]）。
//!
//! # 边界
//! 本 crate 只提供核心 API（无 UI）；不修改 `crates/ui-workbench` 或其他既有
//! crate、根 `Cargo.toml`、`docs/`、`LICENSE`。测试全部对真实临时 git 仓库
//! （本地 bare 远端 + linked worktree + submodule）执行，不使用 mock。

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;
mod git;
mod lock;
mod model;
mod parse;
mod path_util;
mod submodule;
mod worktree;

pub use crate::git::{
    CommandOutcome, GitExecutor, GitOptions, GitOutput, LockedRepo, classify_git_failure,
};
pub use error::{GitErrorKind, GroupError};
pub use lock::{GitdirLockGuard, RepoGroupLock, gitdir_lock_key};
pub use model::{
    BranchOccupant, PointerChange, RepoGroup, SubmoduleInfo, SubmoduleState,
    SubmoduleUpdateOptions, WorktreeAddBranch, WorktreeAddOptions, WorktreeInfo,
};
pub use parse::{parse_submodule_status, parse_worktree_list};
pub use submodule::{
    SubmoduleBatchOutcome, SubmoduleManager, batch_update_groups, batch_update_submodules,
};
pub use worktree::{
    WorktreeBatchOutcome, WorktreeManager, for_each_worktree, run_git_across_worktrees,
};
