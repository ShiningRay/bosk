//! # git-write — Bosk 暂存、提交 / Amend、分支、merge / rebase、stash / tag 与 reflog 写路径执行器（核心 crate）
//!
//! 对应 `docs/plan.md` §7 Phase 2、§10.7「钩子与模板实测项」、issue #24 与
//! issue #25 / #26 / #28 / #30 / #112 的核心部分。提交面板、Status 面板每行/
//! 分组暂存与取消暂存 UI、分支菜单、交互式 rebase 拖拽排序、stash/tag 列表与
//! 详情视图以及 reflog 视图入口 UI 拆为后续独立 issue；本 crate 不含 UI、
//! 不 mock git。
//!
//! ## 能力
//! - [`GitCliWriteEngine`] 实现 [`git_engine::GitWriteEngine`] 的全部写操作：
//!   `Stage`、`Unstage`、`Commit`、`CheckoutBranch`、`CreateBranch`、
//!   `DeleteBranch`、`Stash`、`StashPop`、`Tag`；
//! - 暂存 / 取消暂存（issue #112 核心部分）：[`stage_paths`]（`add -A -- <paths>`，
//!   覆盖修改/未跟踪新增/删除/改名）、[`stage_all`]（`add -A` 全工作区）、
//!   [`unstage_paths`]（已出生 HEAD `restore --staged -- <paths>`，unborn HEAD
//!   `reset -q -- <paths>`）、[`unstage_all`]（`restore --staged -- .` / unborn
//!   `reset -q -- .`）；路径一律经 `--` 分隔、零 force、不触碰路径集之外文件；
//!   精确 argv 由 [`stage_paths_argv`] / [`stage_all_argv`] / [`unstage_paths_argv`] /
//!   [`unstage_paths_unborn_argv`] / [`unstage_all_argv`] / [`unstage_all_unborn_argv`]
//!   与引擎同名方法给出；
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
//! - merge / rebase（issue #26）：[`GitCliWriteEngine::merge_branch`]（默认 /
//!   `--no-ff` / `--ff-only`，结果分类 `FastForward` / `MergeCommit` /
//!   `UpToDate`）、[`GitCliWriteEngine::rebase_onto`]、
//!   [`GitCliWriteEngine::interactive_rebase`]（`TodoItem::{Pick, Reword, Squash,
//!   Fixup, Drop}` 重排，`git rebase -i` + 临时 `GIT_SEQUENCE_EDITOR` /
//!   `GIT_EDITOR` 脚本），冲突暂停返回 [`ConflictInfo`]（`conflict` crate 的
//!   `detect_conflict_state` / `list_conflicts`），随后仅能显式
//!   [`GitCliWriteEngine::continue_merge`] / [`GitCliWriteEngine::abort_merge`] /
//!   [`GitCliWriteEngine::continue_rebase`] / [`GitCliWriteEngine::abort_rebase`]；
//! - merge / rebase 操作前保护：进行中的 merge / rebase / cherry-pick / revert →
//!   [`MergeRebaseError::InProgress`]；脏工作区默认 [`MergeRebaseError::DirtyWorktree`]
//!   （merge 可 `allow_dirty`，rebase 一般不推荐且 git 自身仍拒绝跟踪文件改动）；
//! - merge / rebase 永不传 `--force` / `--no-verify`，revision 以单个 argv 元素
//!   传递，前导 `-` 等在 spawn 前拒绝；
//! - stash（issue #28）：[`GitCliWriteEngine::stash_push`]（`-u` / `-m` /
//!   `-- <paths>`，无改动返回 [`StashPushResult::NoChanges`]，创建时返回新
//!   stash 的 ref/oid/message/timestamp）、[`GitCliWriteEngine::stash_list`]、
//!   [`GitCliWriteEngine::stash_apply`] / [`GitCliWriteEngine::stash_pop`] /
//!   [`GitCliWriteEngine::stash_drop`]；`stash pop`/`apply` 冲突时 stash 保留
//!   不丢，返回 [`StashApplyResult::Conflict`]（`conflict` crate 的
//!   `list_conflicts` / `detect_conflict_state` 提供冲突文件，`stash_preserved`
//!   经冲突后的 `git stash list` 实际核对）；
//! - tag（issue #28）：[`GitCliWriteEngine::create_tag`]（轻量
//!   `git tag <name> [<target>]` / 附注 `git tag -a <name> -m <message>
//!   [<target>]`，`WriteOp::Tag` 走 `-F <message_file>`）、
//!   [`GitCliWriteEngine::delete_tag`]、[`GitCliWriteEngine::push_tag`]
//!   （显式 `git push <remote> <name>`，绝不 force）、
//!   [`GitCliWriteEngine::delete_remote_tag`]（显式
//!   `git push <remote> --delete refs/tags/<name>`）与
//!   [`GitCliWriteEngine::list_tags`]（`git for-each-ref refs/tags`，含轻量/
//!   附注、tagger 姓名/邮箱/时间与 peeled oid）；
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
//! Status 面板每行/分组暂存与取消暂存操作 UI（issue #112 的 UI 部分）拆为后续
//! issue；本 crate 只提供核心写路径。[`git_engine::WriteOp`] 没有 Merge/Rebase
//! 变体（`crates/git-engine` 不在本任务范围），merge/rebase
//! 仅通过 [`GitCliWriteEngine`] 显式 API 使用；交互式 rebase 的 `TodoItem` 动作限于
//! Pick/Reword/Squash/Fixup/Drop，语义与限制详见 `crates/git-write/README.md`。
//! - 签名（issue #69）：[`CommitRequest::sign`] 单次覆盖（`-S` /
//!   `--no-gpg-sign` / `None` 遵循配置）；[`CreateTagRequest::with_sign`]
//!   创建 `-s` 签名附注 tag；签名失败映射到 [`CommitError::SigningFailed`] /
//!   [`TagError::SigningFailed`]（带 [`SigningFailureKind`] 分类与提示），绝不
//!   自动降级为未签名。密钥发现、git config 计划/应用与本地验证在
//!   `crates/signing`。
//! - 写操作安全（issue #31）：写操作前预检当前 worktree 的 `index.lock`
//!   （含 linked worktree gitdir 解析），存在即返回带锁路径与恢复建议的
//!   [`WriteErrorKind::LockConflict`]；[`retry_on_lock`] 按 [`RetryPolicy`]
//!   对锁冲突退避重试；[`remove_stale_index_lock`] 仅在显式调用时删除锁，
//!   默认绝不自动清理别人的 `index.lock`；权限拒绝与锁冲突准确区分。
//! - reflog（issue #30 核心部分）：[`reflog_list`]（默认 `HEAD`，支持显式
//!   refname）解析 `git reflog show <ref> --format=...` 为 [`ReflogEntry`]
//!   （selector / index / old_oid / new_oid / reflog 身份 / author & committer /
//!   subject / action / message）；[`reflog_show`] 按 `<ref>@{<n>}` 返回单条；
//!   [`reset_to_reflog_entry`] 先把 selector / oid 解析为完整 commit oid，再显式
//!   执行 `git reset --hard|--mixed|--soft <oid>`（默认 `--hard`，默认拒绝脏
//!   工作区，需 `allow_dirty=true` 显式放行；永不 force push）。精确 argv 由
//!   [`reflog_list_argv`] / [`reset_to_reflog_argv`]（及引擎同名方法）给出。
//!
//! 自定义 author 留给后续 issue。

mod branch;
mod engine;
mod error;
mod git;
mod merge_rebase;
mod reflog;
mod safety;
mod stage;
mod stash;
mod tag;

pub use branch::{BranchOpOptions, BranchStart, CheckoutOutcome};
pub use engine::{CommitOutcome, CommitRequest, GitCliWriteEngine};
pub use error::{
    BranchError, CommitError, MergeRebaseError, ReflogError, StageError, StashError, TagError,
};
pub use merge_rebase::{
    AbortOutcome, ConflictInfo, MergeOptions, MergeResult, MergeStatus, MergeStrategy,
    MergeSuccess, RebaseOptions, RebaseResult, RebaseSuccess, TodoItem,
};
pub use reflog::{
    DEFAULT_REFLOG_REF, REFLOG_LIST_FORMAT, ReflogEntry, ResetMode, ResetOutcome,
    ResetToReflogOptions, parse_reflog_action, reflog_list, reflog_list_argv, reflog_show,
    reset_to_reflog_argv, reset_to_reflog_entry,
};
pub use safety::{
    DEFAULT_LOCK_RETRY_ATTEMPTS, DEFAULT_LOCK_RETRY_BACKOFF, LockConflictError, RetryPolicy,
    detect_index_lock, index_lock_path, remove_stale_index_lock, retry_on_lock,
};
pub use signing::SigningFailureKind;
pub use stage::{
    StageOutcome, UnstageOutcome, stage_all, stage_all_argv, stage_paths, stage_paths_argv,
    unstage_all, unstage_all_argv, unstage_all_unborn_argv, unstage_paths, unstage_paths_argv,
    unstage_paths_unborn_argv,
};
pub use stash::{
    DEFAULT_STASH_REF, StashApplyOutcome, StashApplyResult, StashConflict, StashDropOutcome,
    StashEntry, StashPushOptions, StashPushOutcome, StashPushResult,
};
pub use tag::{CreateTagRequest, TagDeleteOutcome, TagEntry, TagOutcome};
