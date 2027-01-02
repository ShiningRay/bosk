//! merge / rebase（普通与交互式 todo 编辑）写路径执行器。
//!
//! 所有写操作经系统 `git` CLI 子进程执行，参数以 argv 数组传递，绝不拼
//! shell 字符串；永不带 `--force` / `--no-verify`。冲突暂停状态与冲突文件
//! 列表直接来自 `conflict` crate 的 [`detect_conflict_state`] /
//! [`list_conflicts`]，继续/中止必须由调用方显式触发，绝不隐式 add /
//! continue / abort。

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use conflict::{
    ConflictEntry, ConflictState, OperationKind, detect_conflict_state, list_conflicts,
};
use git_engine::{Oid, WriteError, WriteErrorKind};

use crate::engine::GitCliWriteEngine;
use crate::error::MergeRebaseError;
use crate::git::{self, TraceRecorder};

/// merge 策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MergeStrategy {
    /// 不加选项，遵循 git 默认（能快进则快进，否则创建 merge commit；
    /// 仍受用户 `merge.ff` 配置影响）。
    #[default]
    Default,
    /// 总是创建 merge commit（`--no-ff`），即使可以快进。
    NoFf,
    /// 只允许快进（`--ff-only`），无法快进时拒绝且不改仓库。
    FfOnly,
}

impl MergeStrategy {
    /// 传给 `git merge` 的选项（`Default` 无选项）。
    pub fn flag(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::NoFf => Some("--no-ff"),
            Self::FfOnly => Some("--ff-only"),
        }
    }
}

/// merge 选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeOptions {
    /// merge 策略（默认 / `--no-ff` / `--ff-only`）。
    pub strategy: MergeStrategy,
    /// 允许工作区处于脏状态（staged / unstaged / untracked）时继续 merge。
    ///
    /// 默认 `false`：预检发现任何脏状态即返回
    /// [`MergeRebaseError::DirtyWorktree`]，不改动 HEAD、index 或工作区。
    /// 设为 `true` 后跳过本 crate 的脏检查，直接交给 `git merge`（git 仍会
    /// 在本地改动/未跟踪文件将被覆盖时拒绝）。
    pub allow_dirty: bool,
}

impl Default for MergeOptions {
    fn default() -> Self {
        Self {
            strategy: MergeStrategy::Default,
            allow_dirty: false,
        }
    }
}

impl MergeOptions {
    /// 默认选项：git 默认策略、脏工作区保护开启。
    pub fn new() -> Self {
        Self::default()
    }

    /// 指定 merge 策略。
    pub fn with_strategy(mut self, strategy: MergeStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// 设置是否允许脏工作区。
    pub fn with_allow_dirty(mut self, allow_dirty: bool) -> Self {
        self.allow_dirty = allow_dirty;
        self
    }

    /// `--no-ff` 策略的选项（脏保护开启）。
    pub fn no_ff() -> Self {
        Self::new().with_strategy(MergeStrategy::NoFf)
    }

    /// `--ff-only` 策略的选项（脏保护开启）。
    pub fn ff_only() -> Self {
        Self::new().with_strategy(MergeStrategy::FfOnly)
    }
}

/// rebase 选项。
///
/// rebase 一般不允许脏工作区：默认 `allow_dirty = false` 时预检直接返回
/// [`MergeRebaseError::DirtyWorktree`]。即使显式设为 `true`，`git rebase`
/// 自身仍会拒绝 staged / unstaged 的跟踪文件改动（`cannot rebase: ...`），
/// 因此该开关只对 untracked 等 git 自身允许的场景生效；不推荐开启。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RebaseOptions {
    /// 允许跳过本 crate 的脏工作区预检（交给 git 判断）。
    pub allow_dirty: bool,
}

impl RebaseOptions {
    /// 默认选项（`allow_dirty = false`）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置是否跳过脏工作区预检。
    pub fn with_allow_dirty(mut self, allow_dirty: bool) -> Self {
        self.allow_dirty = allow_dirty;
        self
    }
}

/// merge 成功分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeStatus {
    /// 快进：HEAD 直接移动到目标提交，未创建 merge commit。
    FastForward,
    /// 创建了新的 merge commit（`--no-ff` 或历史已分叉）。
    MergeCommit,
    /// 目标提交已是当前 HEAD 的祖先，无需合并（HEAD 未变）。
    UpToDate,
}

/// merge 干净完成的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeSuccess {
    /// 合并结果分类。
    pub status: MergeStatus,
    /// 合并后的 HEAD oid（up-to-date 时为原 HEAD）。
    pub head: Oid,
    /// `git merge` stdout。
    pub stdout: String,
}

/// 冲突暂停信息（merge / rebase 共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictInfo {
    /// `conflict` crate 检测到的进行中操作（含绝对 gitdir 与 rebase 后端）。
    pub state: ConflictState,
    /// 当前未解决的冲突路径及 stage 1/2/3 OID（按路径字典序）。
    pub files: Vec<ConflictEntry>,
    /// git stdout。
    pub stdout: String,
    /// git stderr（冲突提示）。
    pub stderr: String,
}

impl ConflictInfo {
    /// 冲突路径列表（仓库相对路径）。
    pub fn paths(&self) -> Vec<&str> {
        self.files.iter().map(|entry| entry.path.as_str()).collect()
    }
}

/// merge 结果：干净完成或冲突暂停（需要冲突解决器处理）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeResult {
    /// 合并完成（快进 / merge commit / up-to-date）。
    Clean(MergeSuccess),
    /// 冲突暂停，仓库处于 merge 进行中状态（`MERGE_HEAD` 存在）。
    Conflict(ConflictInfo),
}

impl MergeResult {
    /// 冲突信息（若暂停于冲突）。
    pub fn conflict(&self) -> Option<&ConflictInfo> {
        match self {
            Self::Conflict(info) => Some(info),
            Self::Clean(_) => None,
        }
    }

    /// 是否冲突暂停。
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict(_))
    }

    /// 干净完成的结果（若成功）。
    pub fn success(&self) -> Option<&MergeSuccess> {
        match self {
            Self::Clean(success) => Some(success),
            Self::Conflict(_) => None,
        }
    }
}

/// rebase 干净完成的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebaseSuccess {
    /// rebase 后的 HEAD oid。
    pub head: Oid,
    /// `git rebase` stdout。
    pub stdout: String,
}

/// rebase 结果：完成或冲突暂停。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebaseResult {
    /// rebase 全部完成。
    Completed(RebaseSuccess),
    /// 冲突暂停，仓库处于 rebase 进行中状态（`rebase-merge/` 或
    /// `rebase-apply/` 存在）。
    Conflict(ConflictInfo),
}

impl RebaseResult {
    /// 冲突信息（若暂停于冲突）。
    pub fn conflict(&self) -> Option<&ConflictInfo> {
        match self {
            Self::Conflict(info) => Some(info),
            Self::Completed(_) => None,
        }
    }

    /// 是否冲突暂停。
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict(_))
    }

    /// 完成结果（若成功）。
    pub fn success(&self) -> Option<&RebaseSuccess> {
        match self {
            Self::Completed(success) => Some(success),
            Self::Conflict(_) => None,
        }
    }
}

/// abort 成功结果（HEAD 已恢复）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbortOutcome {
    /// abort 后的 HEAD oid。
    pub head: Oid,
    /// git stdout。
    pub stdout: String,
}

/// 交互式 rebase 的 todo 条目。
///
/// `Vec<TodoItem>` 的顺序即最终重放顺序（支持任意重排）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoItem {
    /// 保留提交（`pick <oid>`）。
    Pick(Oid),
    /// 保留提交并改写提交消息（`reword <oid>`；消息由 `GIT_EDITOR` 脚本写入）。
    /// 消息不能为空/全空白或含 NUL（spawn 前拒绝，见
    /// [`MergeRebaseError::InvalidTodo`]）。
    Reword(Oid, String),
    /// 合并进前一个提交并保留两段消息（`squash <oid>`；git 默认组合消息，
    /// 本 crate 不额外编辑）。
    Squash(Oid),
    /// 合并进前一个提交并丢弃本提交消息（`fixup <oid>`）。
    Fixup(Oid),
    /// 删除该提交（`drop <oid>`）。
    Drop(Oid),
}

impl TodoItem {
    /// 该条目的提交 oid。
    pub fn oid(&self) -> Oid {
        match self {
            Self::Pick(oid)
            | Self::Reword(oid, _)
            | Self::Squash(oid)
            | Self::Fixup(oid)
            | Self::Drop(oid) => *oid,
        }
    }

    /// 写入 git todo 文件的关键字。
    pub fn keyword(&self) -> &'static str {
        match self {
            Self::Pick(_) => "pick",
            Self::Reword(_, _) => "reword",
            Self::Squash(_) => "squash",
            Self::Fixup(_) => "fixup",
            Self::Drop(_) => "drop",
        }
    }
}

const ENV_TODO: &str = "BOSK_GIT_WRITE_TODO";
const ENV_EDITOR_DIR: &str = "BOSK_GIT_WRITE_EDITOR_DIR";
const ENV_GIT_DIR: &str = "BOSK_GIT_WRITE_GIT_DIR";
const SEQ_SCRIPT: &str = "seq.sh";
const EDIT_SCRIPT: &str = "edit.sh";
const TODO_FILE: &str = "todo";

const SEQ_SCRIPT_CONTENT: &str = "#!/bin/sh\ncat \"$BOSK_GIT_WRITE_TODO\" > \"$1\"\n";

/// `GIT_EDITOR` 脚本：读取 `rebase-merge/done` 最后一行判断当前正在处理哪条
/// todo 与哪个提交（完整 oid）：
/// - `reword <oid>`：用 `messages/<oid>.msg` 覆盖 git 传入的消息文件；
/// - 其它（`squash` 的组合消息、冲突解决后 `pick` 的原消息、`fixup` 等）：
///   保持消息文件不变（仍由 git 默认 cleanup 清理注释）。
const EDIT_SCRIPT_CONTENT: &str = concat!(
    "#!/bin/sh\n",
    "target=\"$1\"\n",
    "done_file=\"$BOSK_GIT_WRITE_GIT_DIR/rebase-merge/done\"\n",
    "if [ ! -f \"$done_file\" ]; then\n",
    "  exit 0\n",
    "fi\n",
    "set -- $(tail -n 1 \"$done_file\")\n",
    "cmd=\"$1\"\n",
    "oid=\"$2\"\n",
    "if [ \"$cmd\" = \"reword\" ] && [ -n \"$oid\" ]; then\n",
    "  msg=\"$BOSK_GIT_WRITE_EDITOR_DIR/messages/$oid.msg\"\n",
    "  if [ -f \"$msg\" ]; then\n",
    "    cat \"$msg\" > \"$target\"\n",
    "  fi\n",
    "fi\n",
    "exit 0\n",
);

struct OperationOutput {
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
    success: bool,
}

impl GitCliWriteEngine {
    /// `git -C <repo> merge [--no-ff|--ff-only] --no-edit <target>` 的精确 argv。
    ///
    /// 纯函数：不校验 `target` 是否为合法 revision（执行时由 git 校验）。
    pub fn merge_argv(&self, target: &str, options: MergeOptions) -> Vec<String> {
        let mut argv = base_argv(self.repo(), "merge");
        if let Some(flag) = options.strategy.flag() {
            argv.push(flag.to_owned());
        }
        argv.push("--no-edit".to_owned());
        argv.push(target.to_owned());
        argv
    }

    /// `git -C <repo> rebase <upstream>` 的精确 argv。
    pub fn rebase_argv(&self, upstream: &str) -> Vec<String> {
        let mut argv = base_argv(self.repo(), "rebase");
        argv.push(upstream.to_owned());
        argv
    }

    /// `git -C <repo> rebase -i <base>` 的精确 argv。
    ///
    /// todo 文件与 reword 消息通过子进程环境中的自定义
    /// `GIT_SEQUENCE_EDITOR` / `GIT_EDITOR` 注入，不出现在 argv 中。
    pub fn interactive_rebase_argv(&self, base: &str) -> Vec<String> {
        let mut argv = base_argv(self.repo(), "rebase");
        argv.push("-i".to_owned());
        argv.push(base.to_owned());
        argv
    }

    /// `git -C <repo> merge --continue` 的精确 argv。
    pub fn continue_merge_argv(&self) -> Vec<String> {
        let mut argv = base_argv(self.repo(), "merge");
        argv.push("--continue".to_owned());
        argv
    }

    /// `git -C <repo> merge --abort` 的精确 argv。
    pub fn abort_merge_argv(&self) -> Vec<String> {
        let mut argv = base_argv(self.repo(), "merge");
        argv.push("--abort".to_owned());
        argv
    }

    /// `git -C <repo> rebase --continue` 的精确 argv。
    pub fn continue_rebase_argv(&self) -> Vec<String> {
        let mut argv = base_argv(self.repo(), "rebase");
        argv.push("--continue".to_owned());
        argv
    }

    /// `git -C <repo> rebase --abort` 的精确 argv。
    pub fn abort_rebase_argv(&self) -> Vec<String> {
        let mut argv = base_argv(self.repo(), "rebase");
        argv.push("--abort".to_owned());
        argv
    }

    /// 合并 `target` 到当前分支。
    ///
    /// 预检顺序：revision 合法性 → 进行中操作（[`MergeRebaseError::InProgress`]）
    /// → 脏工作区（[`MergeRebaseError::DirtyWorktree`]，除非
    /// `options.allow_dirty`）→ 解析目标提交。预检失败不执行任何变更命令。
    ///
    /// 成功返回 [`MergeResult::Clean`] 并给出快进 / merge commit / up-to-date
    /// 分类；冲突时返回 [`MergeResult::Conflict`]（含冲突文件列表），仓库暂停在
    /// merge 进行中状态，后续由冲突解决器落盘 + `git add`，再显式调用
    /// [`Self::continue_merge`] 或 [`Self::abort_merge`]。
    pub fn merge_branch(
        &self,
        target: &str,
        options: MergeOptions,
    ) -> Result<MergeResult, MergeRebaseError> {
        validate_revision(target, "merge target")?;
        preflight_lock(self.repo(), "merge")?;
        self.preflight_operation(options.allow_dirty)?;
        let target_oid = self.resolve_commit(target, "merge target")?;
        let old_head = self.read_head("merge preflight")?;
        let argv = self.merge_argv(target, options);
        let (output, failed_hooks) = run_operation(&argv, &[], &self.temp_dir_path(), "merge")?;
        if output.success {
            return self.finish_merge_success(old_head, target_oid, output);
        }
        if let Some(info) = self.conflict_info_if_conflicted(&output, OperationKind::Merge)? {
            return Ok(MergeResult::Conflict(info));
        }
        Err(classify_operation_failure("merge", output, &failed_hooks))
    }

    /// 显式继续暂停中的 merge（`git merge --continue`）。
    ///
    /// 预检：必须恰有 merge 进行中（否则 `NotInProgress` / `OperationMismatch`），
    /// 且 index 中不得再有未解决冲突路径（否则
    /// [`MergeRebaseError::UnresolvedConflicts`]，不执行 git）。设置
    /// `GIT_MERGE_AUTOEDIT=no` 与 `GIT_EDITOR=true`，使用 git 自动生成的
    /// merge 提交消息（不打开编辑器）。
    pub fn continue_merge(&self) -> Result<MergeResult, MergeRebaseError> {
        preflight_lock(self.repo(), "merge continue")?;
        self.require_operation(OperationKind::Merge)?;
        self.reject_unresolved_conflicts(OperationKind::Merge)?;
        let argv = self.continue_merge_argv();
        let env = vec![("GIT_MERGE_AUTOEDIT".to_owned(), "no".to_owned())];
        let (output, failed_hooks) =
            run_operation(&argv, &env, &self.temp_dir_path(), "merge continue")?;
        if output.success {
            let head = self.read_head("merge continue read-back")?;
            return Ok(MergeResult::Clean(MergeSuccess {
                status: MergeStatus::MergeCommit,
                head,
                stdout: output.stdout,
            }));
        }
        if let Some(info) = self.conflict_info_if_conflicted(&output, OperationKind::Merge)? {
            return Ok(MergeResult::Conflict(info));
        }
        Err(classify_operation_failure(
            "merge continue",
            output,
            &failed_hooks,
        ))
    }

    /// 显式中止暂停中的 merge（`git merge --abort`），恢复到 merge 前状态。
    ///
    /// 必须恰有 merge 进行中，否则返回 `NotInProgress` / `OperationMismatch`。
    pub fn abort_merge(&self) -> Result<AbortOutcome, MergeRebaseError> {
        preflight_lock(self.repo(), "merge abort")?;
        self.require_operation(OperationKind::Merge)?;
        let argv = self.abort_merge_argv();
        let (output, failed_hooks) =
            run_operation(&argv, &[], &self.temp_dir_path(), "merge abort")?;
        if !output.success {
            return Err(classify_operation_failure(
                "merge abort",
                output,
                &failed_hooks,
            ));
        }
        let head = self.read_head("merge abort read-back")?;
        Ok(AbortOutcome {
            head,
            stdout: output.stdout,
        })
    }

    /// 把当前分支 rebase 到 `upstream`（`git rebase <upstream>`）。
    ///
    /// 预检顺序：revision 合法性 → 进行中操作 → 脏工作区（除非
    /// `options.allow_dirty`）→ 解析 upstream。冲突时返回
    /// [`RebaseResult::Conflict`]（含冲突文件列表），仓库暂停在 rebase 进行中
    /// 状态；随后显式调用 [`Self::continue_rebase`] 或 [`Self::abort_rebase`]。
    pub fn rebase_onto(
        &self,
        upstream: &str,
        options: RebaseOptions,
    ) -> Result<RebaseResult, MergeRebaseError> {
        validate_revision(upstream, "rebase upstream")?;
        preflight_lock(self.repo(), "rebase")?;
        self.preflight_operation(options.allow_dirty)?;
        self.resolve_commit(upstream, "rebase upstream")?;
        let argv = self.rebase_argv(upstream);
        let (output, failed_hooks) = run_operation(&argv, &[], &self.temp_dir_path(), "rebase")?;
        self.finish_rebase_result(output, &failed_hooks, "rebase")
    }

    /// 显式继续暂停中的 rebase（`git rebase --continue`）。
    ///
    /// 必须恰有 rebase 进行中且冲突已全部暂存；若后续提交再次冲突，返回
    /// [`RebaseResult::Conflict`]（可再次解决后继续）。若本次 rebase 由
    /// [`Self::interactive_rebase`] 启动，会继续使用其持久化的 todo 编辑器
    /// 状态（包括尚未执行的 reword 消息）。
    pub fn continue_rebase(&self) -> Result<RebaseResult, MergeRebaseError> {
        preflight_lock(self.repo(), "rebase continue")?;
        self.require_operation(OperationKind::Rebase)?;
        self.reject_unresolved_conflicts(OperationKind::Rebase)?;
        let argv = self.continue_rebase_argv();
        let env = self.rebase_editor_env()?;
        let (output, failed_hooks) =
            run_operation(&argv, &env, &self.temp_dir_path(), "rebase continue")?;
        let result = self.finish_rebase_result(output, &failed_hooks, "rebase continue");
        if !self.rebase_still_in_progress()
            && let Ok(state_dir) = self.rebase_state_dir()
        {
            let _ = fs::remove_dir_all(&state_dir);
        }
        result
    }

    /// 显式中止暂停中的 rebase（`git rebase --abort`），恢复到 rebase 前分支
    /// 与工作区状态，并清理交互式 rebase 的临时编辑状态。
    pub fn abort_rebase(&self) -> Result<AbortOutcome, MergeRebaseError> {
        preflight_lock(self.repo(), "rebase abort")?;
        self.require_operation(OperationKind::Rebase)?;
        let argv = self.abort_rebase_argv();
        let (output, failed_hooks) =
            run_operation(&argv, &[], &self.temp_dir_path(), "rebase abort")?;
        if !output.success {
            return Err(classify_operation_failure(
                "rebase abort",
                output,
                &failed_hooks,
            ));
        }
        if let Ok(state_dir) = self.rebase_state_dir() {
            let _ = fs::remove_dir_all(&state_dir);
        }
        let head = self.read_head("rebase abort read-back")?;
        Ok(AbortOutcome {
            head,
            stdout: output.stdout,
        })
    }

    /// 交互式 rebase：`git rebase -i <base>` + 自定义 `GIT_SEQUENCE_EDITOR`
    /// 写入按 `todo` 顺序生成的 todo 文件 + 自定义 `GIT_EDITOR` 处理 reword。
    ///
    /// 使用默认 [`RebaseOptions`]（脏工作区拒绝）；需要自定义时调用
    /// [`Self::interactive_rebase_with_options`]。
    ///
    /// todo 在 spawn 前校验（见 [`validate_todo`]）；失败返回
    /// [`MergeRebaseError::InvalidTodo`] 且不改动仓库。冲突暂停返回
    /// [`RebaseResult::Conflict`]；编辑器状态（剩余 reword/squash 动作）保留
    /// 在临时状态目录中，供 [`Self::continue_rebase`] 继续使用，rebase 完成或
    /// [`Self::abort_rebase`] 后清理。
    pub fn interactive_rebase(
        &self,
        base: &str,
        todo: Vec<TodoItem>,
    ) -> Result<RebaseResult, MergeRebaseError> {
        self.interactive_rebase_with_options(base, todo, RebaseOptions::default())
    }

    /// 带选项的交互式 rebase（见 [`Self::interactive_rebase`]）。
    pub fn interactive_rebase_with_options(
        &self,
        base: &str,
        todo: Vec<TodoItem>,
        options: RebaseOptions,
    ) -> Result<RebaseResult, MergeRebaseError> {
        validate_revision(base, "rebase base")?;
        validate_todo(&todo)?;
        preflight_lock(self.repo(), "interactive rebase")?;
        self.preflight_operation(options.allow_dirty)?;
        self.resolve_commit(base, "rebase base")?;
        let state_dir = self.rebase_state_dir()?;
        let _ = fs::remove_dir_all(&state_dir);
        prepare_rebase_state(&state_dir, &todo)?;
        let argv = self.interactive_rebase_argv(base);
        let env = self.rebase_editor_env()?;
        let outcome = run_operation(&argv, &env, &self.temp_dir_path(), "interactive rebase");
        let result = match outcome {
            Ok((output, failed_hooks)) => {
                self.finish_rebase_result(output, &failed_hooks, "interactive rebase")
            }
            Err(error) => Err(error),
        };
        if !self.rebase_still_in_progress() {
            let _ = fs::remove_dir_all(&state_dir);
        }
        result
    }

    fn finish_rebase_result(
        &self,
        output: OperationOutput,
        failed_hooks: &[(String, i64)],
        context: &'static str,
    ) -> Result<RebaseResult, MergeRebaseError> {
        if output.success {
            let head = self.read_head("rebase read-back")?;
            return Ok(RebaseResult::Completed(RebaseSuccess {
                head,
                stdout: output.stdout,
            }));
        }
        if let Some(info) = self.conflict_info_if_conflicted(&output, OperationKind::Rebase)? {
            return Ok(RebaseResult::Conflict(info));
        }
        Err(classify_operation_failure(context, output, failed_hooks))
    }

    fn finish_merge_success(
        &self,
        old_head: Oid,
        target_oid: Oid,
        output: OperationOutput,
    ) -> Result<MergeResult, MergeRebaseError> {
        let new_head = self.read_head("merge read-back")?;
        let status = if new_head == old_head {
            MergeStatus::UpToDate
        } else if new_head == target_oid {
            MergeStatus::FastForward
        } else {
            MergeStatus::MergeCommit
        };
        Ok(MergeResult::Clean(MergeSuccess {
            status,
            head: new_head,
            stdout: output.stdout,
        }))
    }

    fn preflight_operation(&self, allow_dirty: bool) -> Result<(), MergeRebaseError> {
        if let Some(state) = detect_conflict_state(self.repo())
            .map_err(|error| conflict_detection_failure("preflight", error))?
        {
            return Err(MergeRebaseError::InProgress {
                operation: state.kind,
                rebase_kind: state.rebase_kind,
                git_dir: state.git_dir,
            });
        }
        if allow_dirty {
            return Ok(());
        }
        let status = self.worktree_status()?;
        if status.lines().any(|line| !line.trim().is_empty()) {
            return Err(MergeRebaseError::DirtyWorktree { status });
        }
        Ok(())
    }

    fn worktree_status(&self) -> Result<String, MergeRebaseError> {
        let capture = git::run_git_in(
            self.repo(),
            &["status", "--porcelain=v1", "--untracked-files=normal"],
        )
        .map_err(|error| {
            write_failure(
                WriteErrorKind::Spawn,
                "preflight",
                format!("failed to spawn git status: {error}"),
                None,
                String::new(),
            )
        })?;
        if !capture.success {
            return Err(preflight_capture_failure("git status", &capture));
        }
        Ok(capture.stdout)
    }

    fn resolve_commit(&self, revision: &str, what: &'static str) -> Result<Oid, MergeRebaseError> {
        let arg = format!("{revision}^{{commit}}");
        let capture =
            git::run_git_in(self.repo(), &["rev-parse", "--verify", &arg]).map_err(|error| {
                write_failure(
                    WriteErrorKind::Spawn,
                    "preflight",
                    format!("failed to spawn git rev-parse: {error}"),
                    None,
                    String::new(),
                )
            })?;
        if !capture.success {
            let summary = git::first_nonempty_line(&capture.stderr)
                .or_else(|| git::first_nonempty_line(&capture.stdout))
                .unwrap_or("unknown revision");
            return Err(write_failure(
                WriteErrorKind::Precondition,
                "preflight",
                format!("cannot resolve {what} {revision:?}: {summary}"),
                capture.exit_code,
                capture.stderr,
            ));
        }
        let trimmed = capture.stdout.trim();
        Oid::from_hex(trimmed).map_err(|error| {
            write_failure(
                WriteErrorKind::Other,
                "preflight",
                format!("cannot resolve {what} {revision:?}: invalid oid {trimmed:?}: {error}"),
                None,
                String::new(),
            )
        })
    }

    fn read_head(&self, context: &'static str) -> Result<Oid, MergeRebaseError> {
        let hex = git::read_head_oid(self.repo()).map_err(|error| {
            write_failure(
                WriteErrorKind::Other,
                context,
                format!("failed to read HEAD: {error}"),
                None,
                String::new(),
            )
        })?;
        Oid::from_hex(hex.trim()).map_err(|error| {
            write_failure(
                WriteErrorKind::Other,
                context,
                format!("HEAD oid is invalid: {error}"),
                None,
                String::new(),
            )
        })
    }

    fn require_operation(
        &self,
        expected: OperationKind,
    ) -> Result<ConflictState, MergeRebaseError> {
        match detect_conflict_state(self.repo())
            .map_err(|error| conflict_detection_failure("continue/abort", error))?
        {
            None => Err(MergeRebaseError::NotInProgress {
                operation: expected,
            }),
            Some(state) if state.kind != expected => Err(MergeRebaseError::OperationMismatch {
                requested: expected,
                detected: state.kind,
            }),
            Some(state) => Ok(state),
        }
    }

    fn reject_unresolved_conflicts(
        &self,
        operation: OperationKind,
    ) -> Result<(), MergeRebaseError> {
        let files = list_conflicts(self.repo())
            .map_err(|error| conflict_detection_failure("continue", error))?;
        if files.is_empty() {
            Ok(())
        } else {
            Err(MergeRebaseError::UnresolvedConflicts { operation, files })
        }
    }

    fn conflict_info_if_conflicted(
        &self,
        output: &OperationOutput,
        expected: OperationKind,
    ) -> Result<Option<ConflictInfo>, MergeRebaseError> {
        let state = match detect_conflict_state(self.repo())
            .map_err(|error| conflict_detection_failure("preflight", error))?
        {
            Some(state) if state.kind == expected => state,
            _ => return Ok(None),
        };
        let files = list_conflicts(self.repo())
            .map_err(|error| conflict_detection_failure("preflight", error))?;
        if files.is_empty() {
            // 例如 merge --no-ff 被钩子拒绝时 git 保留 MERGE_HEAD 但无未合并路径：
            // 不是冲突暂停，交由错误分类（HookRejected）。
            return Ok(None);
        }
        Ok(Some(ConflictInfo {
            state,
            files,
            stdout: output.stdout.clone(),
            stderr: output.stderr.clone(),
        }))
    }

    fn rebase_still_in_progress(&self) -> bool {
        matches!(
            detect_conflict_state(self.repo()),
            Ok(Some(state)) if state.kind == OperationKind::Rebase
        )
    }

    fn rebase_state_dir(&self) -> Result<PathBuf, MergeRebaseError> {
        let git_dir = resolve_git_dir(self.repo())?;
        let mut hasher = DefaultHasher::new();
        git_dir.to_string_lossy().hash(&mut hasher);
        Ok(self
            .temp_dir_path()
            .join(format!("bosk-git-write-rebase-{:016x}", hasher.finish())))
    }

    fn rebase_editor_env(&self) -> Result<Vec<(String, String)>, MergeRebaseError> {
        let state_dir = self.rebase_state_dir()?;
        let git_dir = resolve_git_dir(self.repo())?;
        let seq = state_dir.join(SEQ_SCRIPT);
        let edit = state_dir.join(EDIT_SCRIPT);
        if !seq.is_file() || !edit.is_file() {
            return Ok(Vec::new());
        }
        Ok(vec![
            ("GIT_SEQUENCE_EDITOR".to_owned(), shell_editor_command(&seq)),
            ("GIT_EDITOR".to_owned(), shell_editor_command(&edit)),
            (ENV_TODO.to_owned(), shell_path(&state_dir.join(TODO_FILE))),
            (ENV_EDITOR_DIR.to_owned(), shell_path(&state_dir)),
            (ENV_GIT_DIR.to_owned(), shell_path(&git_dir)),
        ])
    }
}

fn base_argv(repo: &Path, subcommand: &str) -> Vec<String> {
    vec![
        "git".to_owned(),
        "-C".to_owned(),
        repo.to_string_lossy().into_owned(),
        subcommand.to_owned(),
    ]
}

fn preflight_lock(repo: &Path, context: &'static str) -> Result<(), MergeRebaseError> {
    crate::safety::preflight_write(repo, context).map_err(|error| MergeRebaseError::Failed {
        error: Box::new(error),
    })
}

fn run_operation(
    argv: &[String],
    extra_env: &[(String, String)],
    temp_dir: &Path,
    context: &'static str,
) -> Result<(OperationOutput, Vec<(String, i64)>), MergeRebaseError> {
    let trace = TraceRecorder::new(temp_dir);
    let (stdout, stderr, exit_code, success) = git::run_git_with_env(argv, extra_env, trace.path())
        .map_err(|error| {
            write_failure(
                WriteErrorKind::Spawn,
                context,
                format!("failed to spawn git: {error}"),
                None,
                String::new(),
            )
        })?;
    let trace_text = trace.read();
    let failed_hooks = git::parse_failed_hooks(&trace_text);
    Ok((
        OperationOutput {
            stdout,
            stderr,
            exit_code,
            success,
        },
        failed_hooks,
    ))
}

fn resolve_git_dir(repo: &Path) -> Result<PathBuf, MergeRebaseError> {
    let capture = git::run_git_in(repo, &["rev-parse", "--absolute-git-dir"]).map_err(|error| {
        write_failure(
            WriteErrorKind::Spawn,
            "preflight",
            format!("failed to spawn git rev-parse --absolute-git-dir: {error}"),
            None,
            String::new(),
        )
    })?;
    if !capture.success {
        return Err(preflight_capture_failure(
            "git rev-parse --absolute-git-dir",
            &capture,
        ));
    }
    let trimmed = capture.stdout.trim();
    if trimmed.is_empty() {
        return Err(write_failure(
            WriteErrorKind::Other,
            "preflight",
            "git rev-parse --absolute-git-dir returned empty output".to_owned(),
            capture.exit_code,
            capture.stderr,
        ));
    }
    Ok(PathBuf::from(trimmed))
}

fn validate_revision(value: &str, what: &'static str) -> Result<(), MergeRebaseError> {
    if value.trim().is_empty() {
        return Err(write_failure(
            WriteErrorKind::Precondition,
            "preflight",
            format!("invalid {what}: must not be empty"),
            None,
            String::new(),
        ));
    }
    if value.starts_with('-') {
        return Err(write_failure(
            WriteErrorKind::Precondition,
            "preflight",
            format!("invalid {what} {value:?}: must not start with '-'"),
            None,
            String::new(),
        ));
    }
    if value.contains('\0') {
        return Err(write_failure(
            WriteErrorKind::Precondition,
            "preflight",
            format!("invalid {what} {value:?}: must not contain NUL"),
            None,
            String::new(),
        ));
    }
    Ok(())
}

fn validate_todo(todo: &[TodoItem]) -> Result<(), MergeRebaseError> {
    use std::collections::HashSet;

    if todo.is_empty() {
        return Err(MergeRebaseError::InvalidTodo {
            reason: "todo list must not be empty".to_owned(),
        });
    }
    match &todo[0] {
        TodoItem::Squash(_) => {
            return Err(MergeRebaseError::InvalidTodo {
                reason: "first todo item cannot be squash (no previous commit to combine with)"
                    .to_owned(),
            });
        }
        TodoItem::Fixup(_) => {
            return Err(MergeRebaseError::InvalidTodo {
                reason: "first todo item cannot be fixup (no previous commit to combine with)"
                    .to_owned(),
            });
        }
        _ => {}
    }
    let mut seen = HashSet::new();
    for item in todo {
        let oid = item.oid();
        if !seen.insert(oid) {
            return Err(MergeRebaseError::InvalidTodo {
                reason: format!("duplicate commit {oid} in todo list"),
            });
        }
        if let TodoItem::Reword(oid, message) = item {
            if message.trim().is_empty() {
                return Err(MergeRebaseError::InvalidTodo {
                    reason: format!("reword message for {oid} must not be empty"),
                });
            }
            if message.contains('\0') {
                return Err(MergeRebaseError::InvalidTodo {
                    reason: format!("reword message for {oid} must not contain NUL"),
                });
            }
        }
    }
    Ok(())
}

fn prepare_rebase_state(state_dir: &Path, todo: &[TodoItem]) -> Result<(), MergeRebaseError> {
    let messages_dir = state_dir.join("messages");
    fs::create_dir_all(&messages_dir).map_err(|error| state_io_failure(&messages_dir, &error))?;
    fs::write(state_dir.join(SEQ_SCRIPT), SEQ_SCRIPT_CONTENT)
        .map_err(|error| state_io_failure(&state_dir.join(SEQ_SCRIPT), &error))?;
    fs::write(state_dir.join(EDIT_SCRIPT), EDIT_SCRIPT_CONTENT)
        .map_err(|error| state_io_failure(&state_dir.join(EDIT_SCRIPT), &error))?;
    let mut todo_text = String::new();
    for item in todo {
        match item {
            TodoItem::Pick(oid) => todo_text.push_str(&format!("pick {oid}\n")),
            TodoItem::Reword(oid, message) => {
                let file_name = format!("messages/{oid}.msg");
                fs::write(state_dir.join(&file_name), message)
                    .map_err(|error| state_io_failure(&state_dir.join(&file_name), &error))?;
                todo_text.push_str(&format!("reword {oid}\n"));
            }
            TodoItem::Squash(oid) => todo_text.push_str(&format!("squash {oid}\n")),
            TodoItem::Fixup(oid) => todo_text.push_str(&format!("fixup {oid}\n")),
            TodoItem::Drop(oid) => todo_text.push_str(&format!("drop {oid}\n")),
        }
    }
    fs::write(state_dir.join(TODO_FILE), todo_text)
        .map_err(|error| state_io_failure(&state_dir.join(TODO_FILE), &error))?;
    Ok(())
}

fn state_io_failure(path: &Path, error: &std::io::Error) -> MergeRebaseError {
    write_failure(
        WriteErrorKind::Other,
        "interactive rebase",
        format!(
            "failed to prepare interactive rebase editor state at {}: {error}",
            path.display()
        ),
        None,
        String::new(),
    )
}

fn shell_path(path: &Path) -> String {
    let raw = path.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        raw.replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        raw
    }
}

fn shell_double_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' | '$' | '`' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn shell_editor_command(script: &Path) -> String {
    format!("sh {}", shell_double_quoted(&shell_path(script)))
}

fn preflight_capture_failure(command: &str, capture: &git::GitCapture) -> MergeRebaseError {
    let summary = git::first_nonempty_line(&capture.stderr)
        .or_else(|| git::first_nonempty_line(&capture.stdout))
        .unwrap_or("no output");
    write_failure(
        WriteErrorKind::Other,
        "preflight",
        format!(
            "{command} failed{}: {summary}",
            exit_suffix(capture.exit_code)
        ),
        capture.exit_code,
        capture.stderr.clone(),
    )
}

fn conflict_detection_failure(
    context: &'static str,
    error: impl std::fmt::Display,
) -> MergeRebaseError {
    write_failure(
        WriteErrorKind::Other,
        context,
        format!("git conflict state detection failed: {error}"),
        None,
        String::new(),
    )
}

fn write_failure(
    kind: WriteErrorKind,
    context: &'static str,
    message: String,
    exit_code: Option<i32>,
    stderr: String,
) -> MergeRebaseError {
    MergeRebaseError::Failed {
        error: Box::new(WriteError {
            kind,
            context,
            message,
            lock_conflict: kind == WriteErrorKind::LockConflict,
            hook_rejected: None,
            exit_code,
            stderr,
        }),
    }
}

fn exit_suffix(exit_code: Option<i32>) -> String {
    exit_code
        .map(|code| format!(" (exit {code})"))
        .unwrap_or_default()
}

fn classify_operation_failure(
    context: &'static str,
    output: OperationOutput,
    failed_hooks: &[(String, i64)],
) -> MergeRebaseError {
    let combined = git::combine_output(&output.stdout, &output.stderr);
    if !failed_hooks.is_empty() || git::looks_like_hook_failure(&combined) {
        let names: Vec<&str> = failed_hooks.iter().map(|(name, _)| name.as_str()).collect();
        let message = if names.is_empty() {
            format!("git hook rejected {context}")
        } else {
            format!("git hook rejected {context}: {}", names.join(", "))
        };
        return MergeRebaseError::Failed {
            error: Box::new(WriteError {
                kind: WriteErrorKind::HookRejected,
                context,
                message,
                lock_conflict: false,
                hook_rejected: Some(combined),
                exit_code: output.exit_code,
                stderr: output.stderr,
            }),
        };
    }
    let lower = format!("{}\n{}", output.stderr, output.stdout).to_ascii_lowercase();
    let summary = git::first_nonempty_line(&output.stderr)
        .or_else(|| git::first_nonempty_line(&output.stdout))
        .unwrap_or("no output")
        .to_owned();
    let lock = git::is_lock_conflict(&lower);
    let permission = !lock && git::is_permission_failure(&lower);
    let hint = if lock {
        git::lock_conflict_hint(git::extract_lock_path(&output.stdout, &output.stderr).as_deref())
    } else if permission {
        git::permission_hint().to_owned()
    } else {
        String::new()
    };
    let message = format!(
        "git {context} failed{}: {summary}{hint}",
        exit_suffix(output.exit_code)
    );
    if lock {
        return write_failure(
            WriteErrorKind::LockConflict,
            context,
            message,
            output.exit_code,
            output.stderr,
        );
    }
    let kind = if permission {
        WriteErrorKind::Other
    } else if is_precondition(&lower) {
        WriteErrorKind::Precondition
    } else {
        WriteErrorKind::Other
    };
    write_failure(kind, context, message, output.exit_code, output.stderr)
}

fn is_precondition(lower: &str) -> bool {
    [
        "not possible to fast-forward",
        "refusing to merge unrelated histories",
        "would be overwritten",
        "not something we can merge",
        "cannot rebase",
        "you have unstaged changes",
        "you have uncommitted changes",
        "your index contains uncommitted changes",
        "please commit or stash them",
        "invalid upstream",
        "does not have any commits yet",
        "unknown revision",
        "bad revision",
        "not a valid object name",
        "invalid reference",
        "did not match any",
        "could not apply",
        "empty commit message",
        "no changes",
        "nothing to commit",
        "unmerged files",
        "conflict",
        "you have not concluded your merge",
        "there is no merge to abort",
        "no rebase in progress",
        "cannot abort",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}
