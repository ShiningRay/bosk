//! 写路径边界（Phase 2，issue #10：定清边界与错误模型，不写假实现）。
//!
//! 设计裁定（docs/plan.md §6.2「所有写操作」行）：
//! - **所有写操作一律经系统 `git` CLI 子进程执行**（参数数组传递，绝不拼
//!   shell 字符串），以继承用户的 hooks / GPG 签名 / LFS / credential helper。
//!   gix 不承担写路径；因此 [`GitWriteEngine`] **不**由 [`GixEngine`]
//!   （crate::gix_impl）实现——读引擎在类型系统上就不可能产生写副作用。
//! - 本模块当前**只有接口与错误模型，没有实现**；Phase 2 提供 CLI 执行器
//!   后才落 `impl GitWriteEngine for GitCliEngine`。
//! - 交互红线（§6.2 凭据行）：子进程环境强制 `GIT_TERMINAL_PROMPT=0`，
//!   凭据交互走 ASKPASS/keyring，绝不挂在写路径上等待看不见的终端。
//! - **remote 子集（fetch/pull/push）已由 [`crate::remote::GitRemote`]
//!   实现**（issue #27：流式进度 / 取消超时 / 凭据助手；`WriteOp` 的同步
//!   `run(op)` 形状装不下进度回调与取消令牌，故独立建模）。其余写操作
//!   （staging/commit/branch/stash/tag 等）仍待后续 issue 提供
//!   `impl GitWriteEngine for GitCliEngine`，届时组合 [`crate::remote`]。

use std::path::PathBuf;

use crate::model::Oid;

/// 一次写操作（Phase 2 由 CLI 执行器精确翻译为 git 命令序列）。
///
/// 字段刻意保持「可 dry-run 打印」的显式程度：每个变体对应一条（或固定
/// 序列的）git 命令，便于批量引擎生成 dry-run 报告（docs/plan.md §10.4）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOp {
    /// `git add -- <paths>`。
    Stage { paths: Vec<PathBuf> },
    /// `git restore --staged -- <paths>`。
    Unstage { paths: Vec<PathBuf> },
    /// `git commit -F <message_file>`（-F 传参保证钩子/模板语义一致，
    /// 见 docs/plan.md §10.7）；`allow_empty` → `--allow-empty`。
    Commit {
        message_file: PathBuf,
        allow_empty: bool,
    },
    /// `git checkout <name>`（分支/起始点分离表达）。
    CheckoutBranch { name: String },
    /// `git branch <name> [start]`。
    CreateBranch { name: String, start: Option<Oid> },
    /// `git branch -d/-D <name>`。
    DeleteBranch { name: String, force: bool },
    /// `git stash push [-u] [-m <message>]`（命名 stash 便于寻回）。
    Stash {
        include_untracked: bool,
        message: Option<String>,
    },
    /// `git stash pop [stash@{n}]`（冲突时 stash 保留不丢）。
    StashPop { stash_ref: Option<String> },
    /// `git tag [-a] <name> [oid] [-F <message_file>]`。
    Tag {
        name: String,
        annotate: bool,
        target: Option<Oid>,
        message_file: Option<PathBuf>,
    },
}

/// 写操作进行中的事件（Phase 2 CLI 执行器逐条命令上报，供流式进度 UI）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteEvent {
    /// 即将执行的一条 git 命令（argv 已展开，dry-run/日志同构）。
    Command { argv: Vec<String> },
    /// 一条命令成功结束（exit 0）。
    CommandDone { argv: Vec<String>, elapsed_ms: u128 },
}

/// 写操作成功结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOutcome {
    /// 新 HEAD（Commit/CheckoutBranch 等改变 HEAD 的操作）。
    pub new_head: Option<Oid>,
    /// CLI stdout（已按 UTF-8 lossy 解码）。
    pub stdout: String,
}

/// 写错误模型（issue #10：错误类型带上下文；Phase 2 起由 CLI 执行器填充）。
///
/// 与只读 [`crate::error::EngineError`] 分开：写路径必须显式区分「index 被
/// 锁」「钩子拒绝」这类可重试/可解释的失败，供 UI 给出对应动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteError {
    pub kind: WriteErrorKind,
    pub context: &'static str,
    pub message: String,
    /// `index.lock` / `HEAD.lock` 冲突残留检测命中时为 true（UI 提示清理或重试）。
    pub lock_conflict: bool,
    /// `commit-msg` / `pre-commit` 等钩子拒绝（保留草稿的依据，§10.7）。
    pub hook_rejected: Option<String>,
    /// git 进程退出码（spawn 失败时为 `None`）。
    pub exit_code: Option<i32>,
    /// git stderr（已 lossy 解码；凭据类内容应在上层脱敏后再展示）。
    pub stderr: String,
}

/// 写错误类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteErrorKind {
    /// 状态不满足（无暂存内容、分支不存在、非快进等）。
    Precondition,
    /// 与用户的合并/解决冲突相关（stash pop / rebase 冲突）。
    Conflict,
    /// 钩子拒绝（见 [`WriteError::hook_rejected`]）。
    HookRejected,
    /// index.lock 等锁冲突（可重试）。
    LockConflict,
    /// 网络远端失败（fetch/push/pull 在 Phase 2 后段）。
    Remote,
    /// git 进程无法启动/中断。
    Spawn,
    /// 其他未分类失败。
    Other,
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "git-engine write {}: {} ({:?})",
            self.context, self.message, self.kind
        )
    }
}

impl std::error::Error for WriteError {}

/// Git 写路径抽象（Phase 2 实现；读引擎不得实现本 trait）。
///
/// 实现要求（写死进契约）：
/// 1. argv 数组传参，禁止 shell 字符串拼接（防注入）；
/// 2. 子进程环境带 `GIT_TERMINAL_PROMPT=0`，凭据走 ASKPASS/keyring；
/// 3. `run` 可被取消（drop 取消句柄 → kill 进程树并检测锁残留）；
/// 4. 每仓库串行（同 gitdir 排队，docs/plan.md §10.4 调度红线）。
pub trait GitWriteEngine: Send + Sync {
    /// 执行一个写操作；`on_event` 收逐命令事件（dry-run 由调用方先取
    /// [`WriteOp`] 自行打印，本 trait 不设 dry-run 分支）。
    fn run(
        &self,
        op: WriteOp,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<WriteOutcome, WriteError>;

    /// 仅做预检不落盘：返回该操作将执行的命令序列（批量引擎 dry-run 用；
    /// 纯函数，不触碰文件系统）。
    fn plan(&self, op: &WriteOp) -> Vec<Vec<String>>;
}
