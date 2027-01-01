//! # git-write — Bosk 提交 / Amend 与分支写路径执行器（核心 crate）
//!
//! 对应 `docs/plan.md` §7 Phase 2、§10.7「钩子与模板实测项」、issue #24 与
//! issue #25 的核心部分。提交面板与分支菜单 UI 拆为后续独立 issue；本 crate
//! 不含 UI、不 mock git。
//!
//! ## 能力
//! - [`GitCliWriteEngine`] 实现 [`git_engine::GitWriteEngine`] 的 `Commit`、
//!   `CheckoutBranch`、`CreateBranch`、`DeleteBranch` 写操作；
//! - [`GitCliWriteEngine::commit`] 接受 [`CommitRequest`]（普通提交 / amend /
//!   `allow_empty`），把消息写入临时文件并以 **`-F <file>`** 传给系统 `git`，
//!   成功返回 [`CommitOutcome`]（新 HEAD oid + 从 git 提交对象读回的最终消息）；
//! - 失败保留用户原稿（[`CommitError::Rejected`] / [`CommitError::Failed`] 都带
//!   `draft`），钩子拒绝映射到 [`git_engine::WriteErrorKind::HookRejected`]；
//! - 分支管理：[`GitCliWriteEngine::create_branch`]（任意 commit / 远端分支
//!   tip）、[`GitCliWriteEngine::delete_branch`]（`-d` 未合并拒绝，`force` 才
//!   `-D`）、[`GitCliWriteEngine::rename_branch`]、显式
//!   [`GitCliWriteEngine::delete_remote_branch`]（`push <remote> --delete`，绝不
//!   force）、[`GitCliWriteEngine::checkout_branch`] 与
//!   [`GitCliWriteEngine::checkout_commit`]（detached HEAD 显式提示）；
//! - checkout 默认拒绝脏工作区（staged / unstaged / untracked →
//!   [`BranchError::DirtyWorktree`]），可通过 [`BranchOpOptions::allow_dirty`]
//!   显式放行；目标分支被其它 worktree 检出时返回
//!   [`BranchError::WorktreeOccupied`]（含占用路径）；
//! - 绝不自动传 `--no-verify`；子进程环境固定 `GIT_TERMINAL_PROMPT=0`、
//!   `GIT_EDITOR=true`，argv 带 `-c core.editor=true`，不调用编辑器、不挂起。
//!
//! ## 实测固化的钩子 / 模板行为（Git for Windows 2.55.0.windows.3）
//! 详见 `crates/git-write/README.md` 与 `tests/commit_e2e.rs`：
//! - `prepare-commit-msg` 在 `-F` 下收到 `$1=.git/COMMIT_EDITMSG`、`$2=message`、
//!   `$3=""`（`--amend -F` 同样是 `message`）；它对消息文件的改写成为最终提交信息；
//! - `commit-msg` 退出非零 → 提交失败，HEAD/index 不变；捕获 hooks stdout/stderr
//!   作为 `hook_output`，用户草稿原样保留；
//! - `commit.template` 在 `-F` 与 `-m` 下都被忽略（模板只在进入编辑器的路径生效）；
//! - amend 保留作者，替换提交对象（新 oid），同样触发 prepare-commit-msg / commit-msg。
//!
//! ## 不在本 crate 范围
//! 其它 `WriteOp`（stage/stash/tag 等）由后续 issue 实现；本 crate 的
//! `GitWriteEngine::run` 对它们返回明确的「not implemented」错误，`plan` 返回空序列。
//! GPG/SSH 签名与自定义 author 留给 #69。

mod branch;
mod engine;
mod error;
mod git;

pub use branch::{BranchOpOptions, BranchStart, CheckoutOutcome};
pub use engine::{CommitOutcome, CommitRequest, GitCliWriteEngine};
pub use error::{BranchError, CommitError};
