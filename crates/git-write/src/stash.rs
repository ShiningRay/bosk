//! stash 写路径：push / list / apply / pop / drop。
//!
//! 所有操作经系统 `git` CLI 子进程执行，argv 数组传参，绝不拼 shell 字符串；
//! 子进程固定 `GIT_TERMINAL_PROMPT=0`、`GIT_EDITOR=true`。冲突文件与状态来自
//! `conflict` crate 的 [`list_conflicts`] / [`detect_conflict_state`]。

use std::time::Instant;

use conflict::{ConflictEntry, ConflictState, detect_conflict_state, list_conflicts};
use git_engine::{WriteError, WriteErrorKind, WriteEvent};

use crate::engine::GitCliWriteEngine;
use crate::error::StashError;
use crate::git;

/// `stash_ref: None` 时使用的缺省 stash 引用。
pub const DEFAULT_STASH_REF: &str = "stash@{0}";

/// `git stash list --format=...` 的 NUL 分隔格式：oid / reflog selector /
/// committer unix 时间 / reflog subject。
const STASH_LIST_FORMAT: &str = "%H%x00%gd%x00%ct%x00%gs";

/// `git stash push` 选项。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StashPushOptions {
    /// `true` → `-u`（同时 stash 未跟踪文件）。
    pub include_untracked: bool,
    /// `Some(msg)` → `-m <msg>`（命名 stash）；`None` 时由 git 生成默认
    /// `WIP on <branch>: <oid> <subject>` 消息。消息不能为空/全空白或含 NUL。
    pub message: Option<String>,
    /// 可选 pathspec 列表；非空时以 `-- <path>...` 传给 `git stash push`，
    /// 只 stash 匹配路径的改动。每个元素是独立 argv，不经过 shell。
    pub paths: Vec<String>,
}

impl StashPushOptions {
    /// 默认选项（不包含 untracked、无消息、无 pathspec）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置是否包含未跟踪文件（`-u`）。
    pub fn with_include_untracked(mut self, include_untracked: bool) -> Self {
        self.include_untracked = include_untracked;
        self
    }

    /// 设置命名 stash 消息（`-m <message>`）。
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// 设置 pathspec 列表（`-- <paths...>`）。
    pub fn with_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.paths = paths.into_iter().map(Into::into).collect();
        self
    }
}

/// `git stash list` 中的一条 stash。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashEntry {
    /// reflog 引用名，如 `stash@{0}`。
    pub stash_ref: String,
    /// reflog 序号（`stash@{n}` 中的 `n`）。
    pub index: usize,
    /// stash 提交的完整 40 位 hex oid。
    pub oid: String,
    /// reflog subject，如 `WIP on main: abc1234 subject` 或
    /// `On main: <命名消息>`（git 会为命名消息加 `On <branch>: ` 前缀）。
    pub message: String,
    /// stash 提交的 committer 时间（Unix 秒，UTC）。
    pub timestamp: i64,
}

/// `stash push` 成功创建新 stash 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashPushOutcome {
    /// 新建 stash 的引用名（通常 `stash@{0}`）。
    pub stash_ref: String,
    /// 新建 stash 提交的完整 oid。
    pub oid: String,
    /// 新建 stash 的 reflog subject。
    pub message: String,
    /// 新建 stash 提交的 committer 时间（Unix 秒）。
    pub timestamp: i64,
    /// `git stash push` stdout。
    pub stdout: String,
}

/// `stash push` 结果：创建了新 stash，或因无本地改动而没有操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StashPushResult {
    /// 创建了新 stash（引用名 / oid / 消息 / 时间见 [`StashPushOutcome`]）。
    Created(StashPushOutcome),
    /// 无本地改动（或指定 pathspec 无改动）：git 退出 0 但未创建 stash。
    NoChanges { stdout: String },
}

impl StashPushResult {
    /// 是否创建了新 stash。
    pub fn is_created(&self) -> bool {
        matches!(self, Self::Created(_))
    }

    /// 是否因无本地改动而没有操作。
    pub fn is_no_changes(&self) -> bool {
        matches!(self, Self::NoChanges { .. })
    }

    /// 创建结果（无改动时为 `None`）。
    pub fn outcome(&self) -> Option<&StashPushOutcome> {
        match self {
            Self::Created(outcome) => Some(outcome),
            Self::NoChanges { .. } => None,
        }
    }

    /// git stdout（两种变体都有）。
    pub fn stdout(&self) -> &str {
        match self {
            Self::Created(outcome) => &outcome.stdout,
            Self::NoChanges { stdout } => stdout,
        }
    }
}

/// `stash apply` / `stash pop` 干净完成的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashApplyOutcome {
    /// 使用的 stash 引用（`None` 时为 `stash@{0}`）。
    pub stash_ref: String,
    /// 解析并应用的 stash 提交 oid。
    pub oid: String,
    /// 操作完成后 stash 是否仍在 `git stash list` 中（由实际列表核对）：
    /// `apply` 成功恒为 `true`；`pop` 成功为 `false`。
    pub stash_preserved: bool,
    /// `git stash apply/pop` stdout。
    pub stdout: String,
    /// `git stash apply/pop` stderr。
    pub stderr: String,
}

/// `stash apply` / `stash pop` 冲突的结果。
///
/// `git stash pop` 冲突时按 git 默认语义**保留 stash 不丢**（不会 drop）；
/// `stash_preserved` 已通过冲突后的 `git stash list` 实际核对。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashConflict {
    /// 使用的 stash 引用（`None` 时为 `stash@{0}`）。
    pub stash_ref: String,
    /// 解析并尝试应用的 stash 提交 oid。
    pub oid: String,
    /// stash 是否仍保留在列表中（冲突路径应为 `true`，实际核对）。
    pub stash_preserved: bool,
    /// 冲突路径与 stage 1/2/3 OID（`conflict::list_conflicts`，按路径字典序）。
    pub files: Vec<ConflictEntry>,
    /// `conflict::detect_conflict_state` 的结果。stash 冲突不写 `MERGE_HEAD` /
    /// `rebase-merge/` 等标记，因此通常为 `None`；若仓库另有进行中操作则保留。
    pub state: Option<ConflictState>,
    /// `git stash apply/pop` stdout（实测 Git 2.55 把 `CONFLICT` 与
    /// `The stash entry is kept ...` 等进度/冲突提示写到 stdout，stderr 可能为空）。
    pub stdout: String,
    /// `git stash apply/pop` stderr（可能为空，冲突信息优先看 stdout 或两者合并）。
    pub stderr: String,
    /// git 进程退出码（冲突时通常为 `Some(1)`）。
    pub exit_code: Option<i32>,
}

impl StashConflict {
    /// 冲突路径列表（仓库相对路径）。
    pub fn paths(&self) -> Vec<&str> {
        self.files.iter().map(|entry| entry.path.as_str()).collect()
    }

    /// stash 是否仍保留（冲突时应为 `true`）。
    pub fn is_stash_preserved(&self) -> bool {
        self.stash_preserved
    }
}

/// `stash apply` / `stash pop` 结果：干净应用或冲突。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StashApplyResult {
    /// 干净应用（`apply` 保留 stash；`pop` 成功时 drop）。
    Applied(StashApplyOutcome),
    /// 冲突：工作区/index 留有冲突条目；stash 保留（见 [`StashConflict`]）。
    Conflict(StashConflict),
}

impl StashApplyResult {
    /// 是否干净应用。
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied(_))
    }

    /// 是否冲突。
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict(_))
    }

    /// 干净应用结果（冲突时为 `None`）。
    pub fn applied(&self) -> Option<&StashApplyOutcome> {
        match self {
            Self::Applied(outcome) => Some(outcome),
            Self::Conflict(_) => None,
        }
    }

    /// 冲突结果（非冲突时为 `None`）。
    pub fn conflict(&self) -> Option<&StashConflict> {
        match self {
            Self::Conflict(conflict) => Some(conflict),
            Self::Applied(_) => None,
        }
    }

    /// 操作完成后 stash 是否仍保留（实际核对结果）。
    pub fn stash_preserved(&self) -> bool {
        match self {
            Self::Applied(outcome) => outcome.stash_preserved,
            Self::Conflict(conflict) => conflict.stash_preserved,
        }
    }
}

/// `stash drop` 成功结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashDropOutcome {
    /// 被删除的 stash 引用（`None` 时为 `stash@{0}`）。
    pub stash_ref: String,
    /// 被删除 stash 提交的完整 oid。
    pub oid: String,
    /// `git stash drop` stdout。
    pub stdout: String,
}

/// apply / pop 的内部操作区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StashOperation {
    Apply,
    Pop,
}

impl StashOperation {
    fn subcommand(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::Pop => "pop",
        }
    }

    fn context(self) -> &'static str {
        match self {
            Self::Apply => "stash apply",
            Self::Pop => "stash pop",
        }
    }
}

impl GitCliWriteEngine {
    /// `git -C <repo> stash push [-u] [-m <message>] [-- <paths...>]` 的精确 argv。
    ///
    /// 纯函数：不做参数校验（执行时由 [`Self::stash_push`] 在 spawn 前校验）。
    pub fn stash_push_argv(&self, options: &StashPushOptions) -> Vec<String> {
        let mut argv = git::base_argv(self.repo(), "stash");
        argv.push("push".to_owned());
        if options.include_untracked {
            argv.push("-u".to_owned());
        }
        if let Some(message) = &options.message {
            argv.push("-m".to_owned());
            argv.push(message.clone());
        }
        if !options.paths.is_empty() {
            argv.push("--".to_owned());
            argv.extend(options.paths.iter().cloned());
        }
        argv
    }

    /// `git -C <repo> stash apply <stash_ref>` 的精确 argv。
    pub fn stash_apply_argv(&self, stash_ref: &str) -> Vec<String> {
        let mut argv = git::base_argv(self.repo(), "stash");
        argv.push(StashOperation::Apply.subcommand().to_owned());
        argv.push(stash_ref.to_owned());
        argv
    }

    /// `git -C <repo> stash pop <stash_ref>` 的精确 argv。
    pub fn stash_pop_argv(&self, stash_ref: &str) -> Vec<String> {
        let mut argv = git::base_argv(self.repo(), "stash");
        argv.push(StashOperation::Pop.subcommand().to_owned());
        argv.push(stash_ref.to_owned());
        argv
    }

    /// `git -C <repo> stash drop <stash_ref>` 的精确 argv。
    pub fn stash_drop_argv(&self, stash_ref: &str) -> Vec<String> {
        let mut argv = git::base_argv(self.repo(), "stash");
        argv.push("drop".to_owned());
        argv.push(stash_ref.to_owned());
        argv
    }

    /// 列出全部 stash（`git stash list --format=...`）。
    pub fn stash_list(&self) -> Result<Vec<StashEntry>, StashError> {
        let format = format!("--format={STASH_LIST_FORMAT}");
        let capture = git::run_git_in(self.repo(), &["stash", "list", &format])
            .map_err(|error| spawn_failure("stash list", error))?;
        if !capture.success {
            return Err(capture_failure("stash list", &capture));
        }
        parse_stash_list(&capture.stdout).map_err(|detail| StashError::Failed {
            error: Box::new(WriteError {
                kind: WriteErrorKind::Other,
                context: "stash list",
                message: format!("failed to parse git stash list output: {detail}"),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: capture.exit_code,
                stderr: capture.stderr,
            }),
        })
    }

    /// 推送一条 stash（`git stash push [-u] [-m <message>] [-- <paths...>]`）。
    ///
    /// 无本地改动（或指定 pathspec 无改动）时 git 退出 0 且不创建 stash，
    /// 返回 [`StashPushResult::NoChanges`]；创建时返回
    /// [`StashPushResult::Created`] 并回读新建 stash 的引用名/oid/消息/时间。
    pub fn stash_push(&self, options: StashPushOptions) -> Result<StashPushResult, StashError> {
        self.execute_stash_push(options, &mut |_| {})
    }

    pub(crate) fn execute_stash_push(
        &self,
        options: StashPushOptions,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<StashPushResult, StashError> {
        validate_stash_push_options(&options)?;
        crate::safety::preflight_write(self.repo(), "stash push").map_err(|error| {
            StashError::Failed {
                error: Box::new(error),
            }
        })?;
        let before = self.stash_list()?;
        let before_top = before.first().map(|entry| entry.oid.clone());
        let argv = self.stash_push_argv(&options);
        on_event(WriteEvent::Command { argv: argv.clone() });
        let started = Instant::now();
        let output =
            git::run_write_command(&argv).map_err(|error| spawn_failure("stash push", error))?;
        if !output.success {
            return Err(classify_stash_failure("stash push", &output));
        }
        let after = self.stash_list().map_err(|error| {
            readback_failure(
                "stash push",
                format!(
                    "git stash push succeeded but listing stashes failed (stash may have been created): {error}"
                ),
            )
        })?;
        let elapsed_ms = started.elapsed().as_millis();
        let after_top = after.first().map(|entry| entry.oid.clone());
        if after.len() == before.len() && after_top == before_top {
            on_event(WriteEvent::CommandDone { argv, elapsed_ms });
            return Ok(StashPushResult::NoChanges {
                stdout: output.stdout,
            });
        }
        let top = after.first().cloned().ok_or_else(|| {
            readback_failure(
                "stash push",
                format!(
                    "git stash push succeeded but no stash entry was found in git stash list{}",
                    exit_suffix(output.exit_code)
                ),
            )
        })?;
        on_event(WriteEvent::CommandDone { argv, elapsed_ms });
        Ok(StashPushResult::Created(StashPushOutcome {
            stash_ref: top.stash_ref,
            oid: top.oid,
            message: top.message,
            timestamp: top.timestamp,
            stdout: output.stdout,
        }))
    }

    /// 应用 stash（默认 `stash@{0}`），**不删除** stash。
    ///
    /// 冲突时返回 [`StashApplyResult::Conflict`]（含冲突文件与 stash 保留状态，
    /// 不丢 stash）；其它失败返回 [`StashError`]。
    pub fn stash_apply(&self, stash_ref: Option<&str>) -> Result<StashApplyResult, StashError> {
        self.execute_stash_apply(stash_ref, StashOperation::Apply, &mut |_| {})
    }

    /// 弹出 stash（默认 `stash@{0}`）。
    ///
    /// 冲突时按 git 默认语义**保留 stash 不丢**，返回
    /// [`StashApplyResult::Conflict`]（`stash_preserved == true`）；干净弹出
    /// 成功才 drop，返回 [`StashApplyResult::Applied`]（`stash_preserved == false`）。
    pub fn stash_pop(&self, stash_ref: Option<&str>) -> Result<StashApplyResult, StashError> {
        self.execute_stash_apply(stash_ref, StashOperation::Pop, &mut |_| {})
    }

    pub(crate) fn execute_stash_apply(
        &self,
        stash_ref: Option<&str>,
        operation: StashOperation,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<StashApplyResult, StashError> {
        let stash_ref = stash_ref.unwrap_or(DEFAULT_STASH_REF);
        validate_stash_ref(stash_ref)?;
        crate::safety::preflight_write(self.repo(), "stash").map_err(|error| {
            StashError::Failed {
                error: Box::new(error),
            }
        })?;
        let oid = self.resolve_stash_ref(stash_ref)?;
        let context = operation.context();
        let argv = match operation {
            StashOperation::Apply => self.stash_apply_argv(stash_ref),
            StashOperation::Pop => self.stash_pop_argv(stash_ref),
        };
        on_event(WriteEvent::Command { argv: argv.clone() });
        let started = Instant::now();
        let output =
            git::run_write_command(&argv).map_err(|error| spawn_failure(context, error))?;
        if output.success {
            let after = self.stash_list().map_err(|error| {
                readback_failure(
                    context,
                    format!(
                        "git {context} succeeded but listing stashes failed (operation may have completed): {error}"
                    ),
                )
            })?;
            let stash_preserved = after.iter().any(|entry| entry.oid == oid);
            on_event(WriteEvent::CommandDone {
                argv,
                elapsed_ms: started.elapsed().as_millis(),
            });
            return Ok(StashApplyResult::Applied(StashApplyOutcome {
                stash_ref: stash_ref.to_owned(),
                oid,
                stash_preserved,
                stdout: output.stdout,
                stderr: output.stderr,
            }));
        }
        let files = list_conflicts(self.repo())
            .map_err(|error| conflict_detection_failure(context, error))?;
        if files.is_empty() {
            return Err(classify_stash_failure(context, &output));
        }
        let state = detect_conflict_state(self.repo())
            .map_err(|error| conflict_detection_failure(context, error))?;
        let after = self.stash_list().map_err(|error| {
            readback_failure(
                context,
                format!(
                    "git {context} conflicted but listing stashes failed (stash may still exist): {error}"
                ),
            )
        })?;
        let stash_preserved = after.iter().any(|entry| entry.oid == oid);
        Ok(StashApplyResult::Conflict(StashConflict {
            stash_ref: stash_ref.to_owned(),
            oid,
            stash_preserved,
            files,
            state,
            stdout: output.stdout,
            stderr: output.stderr,
            exit_code: output.exit_code,
        }))
    }

    /// 删除一条 stash（默认 `stash@{0}`），返回被删项引用与 oid。
    pub fn stash_drop(&self, stash_ref: Option<&str>) -> Result<StashDropOutcome, StashError> {
        self.execute_stash_drop(stash_ref, &mut |_| {})
    }

    pub(crate) fn execute_stash_drop(
        &self,
        stash_ref: Option<&str>,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<StashDropOutcome, StashError> {
        let stash_ref = stash_ref.unwrap_or(DEFAULT_STASH_REF);
        validate_stash_ref(stash_ref)?;
        crate::safety::preflight_write(self.repo(), "stash drop").map_err(|error| {
            StashError::Failed {
                error: Box::new(error),
            }
        })?;
        let oid = self.resolve_stash_ref(stash_ref)?;
        let argv = self.stash_drop_argv(stash_ref);
        on_event(WriteEvent::Command { argv: argv.clone() });
        let started = Instant::now();
        let output =
            git::run_write_command(&argv).map_err(|error| spawn_failure("stash drop", error))?;
        if !output.success {
            return Err(classify_stash_drop_failure(stash_ref, &output));
        }
        on_event(WriteEvent::CommandDone {
            argv,
            elapsed_ms: started.elapsed().as_millis(),
        });
        Ok(StashDropOutcome {
            stash_ref: stash_ref.to_owned(),
            oid,
            stdout: output.stdout,
        })
    }

    fn resolve_stash_ref(&self, stash_ref: &str) -> Result<String, StashError> {
        let arg = format!("{stash_ref}^{{commit}}");
        let capture = git::run_git_in(self.repo(), &["rev-parse", "--verify", &arg])
            .map_err(|error| spawn_failure("stash resolve", error))?;
        if !capture.success {
            return Err(StashError::NotFound {
                stash_ref: stash_ref.to_owned(),
                stderr: git::combine_output(&capture.stdout, &capture.stderr)
                    .trim()
                    .to_owned(),
            });
        }
        let oid = capture.stdout.trim();
        if oid.is_empty() {
            return Err(StashError::NotFound {
                stash_ref: stash_ref.to_owned(),
                stderr: capture.stderr,
            });
        }
        Ok(oid.to_owned())
    }
}

fn validate_stash_push_options(options: &StashPushOptions) -> Result<(), StashError> {
    if let Some(message) = &options.message {
        if message.contains('\0') {
            return Err(argument_failure(
                "stash push",
                "stash message must not contain NUL",
            ));
        }
        if message.trim().is_empty() {
            return Err(argument_failure(
                "stash push",
                "stash message must not be empty or whitespace-only",
            ));
        }
    }
    for path in &options.paths {
        if path.is_empty() {
            return Err(argument_failure(
                "stash push",
                "stash pathspec must not be empty",
            ));
        }
        if path.contains('\0') {
            return Err(argument_failure(
                "stash push",
                "stash pathspec must not contain NUL",
            ));
        }
    }
    Ok(())
}

fn validate_stash_ref(stash_ref: &str) -> Result<(), StashError> {
    if stash_ref.trim().is_empty() {
        return Err(argument_failure(
            "stash",
            "stash reference must not be empty",
        ));
    }
    if stash_ref.starts_with('-') {
        return Err(argument_failure(
            "stash",
            format!("invalid stash reference {stash_ref:?}: must not start with '-'"),
        ));
    }
    if stash_ref.contains('\0') {
        return Err(argument_failure(
            "stash",
            format!("invalid stash reference {stash_ref:?}: must not contain NUL"),
        ));
    }
    Ok(())
}

fn parse_stash_list(raw: &str) -> Result<Vec<StashEntry>, String> {
    let mut entries = Vec::new();
    for (line_no, line) in raw.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\0').collect();
        if fields.len() != 4 {
            return Err(format!(
                "line {}: expected 4 NUL-separated fields, got {}",
                line_no + 1,
                fields.len()
            ));
        }
        let oid = fields[0].trim();
        if oid.is_empty() {
            return Err(format!("line {}: empty stash oid", line_no + 1));
        }
        let stash_ref = fields[1].trim();
        let index = stash_ref
            .strip_prefix("stash@{")
            .and_then(|rest| rest.strip_suffix('}'))
            .and_then(|number| number.parse::<usize>().ok())
            .ok_or_else(|| {
                format!(
                    "line {}: invalid stash reference {:?}",
                    line_no + 1,
                    stash_ref
                )
            })?;
        let timestamp = fields[2].trim().parse::<i64>().map_err(|_| {
            format!(
                "line {}: invalid stash timestamp {:?}",
                line_no + 1,
                fields[2]
            )
        })?;
        entries.push(StashEntry {
            stash_ref: stash_ref.to_owned(),
            index,
            oid: oid.to_owned(),
            message: fields[3].to_owned(),
            timestamp,
        });
    }
    Ok(entries)
}

fn spawn_failure(context: &'static str, error: std::io::Error) -> StashError {
    StashError::Failed {
        error: Box::new(WriteError {
            kind: WriteErrorKind::Spawn,
            context,
            message: format!("failed to spawn git: {error}"),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: None,
            stderr: String::new(),
        }),
    }
}

fn argument_failure(context: &'static str, message: impl Into<String>) -> StashError {
    StashError::Failed {
        error: Box::new(WriteError {
            kind: WriteErrorKind::Precondition,
            context,
            message: message.into(),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: None,
            stderr: String::new(),
        }),
    }
}

fn readback_failure(context: &'static str, message: String) -> StashError {
    StashError::Failed {
        error: Box::new(WriteError {
            kind: WriteErrorKind::Other,
            context,
            message,
            lock_conflict: false,
            hook_rejected: None,
            exit_code: None,
            stderr: String::new(),
        }),
    }
}

fn capture_failure(context: &'static str, capture: &git::GitCapture) -> StashError {
    let lower = format!("{}\n{}", capture.stderr, capture.stdout).to_ascii_lowercase();
    let lock = git::is_lock_conflict(&lower);
    let permission = !lock && git::is_permission_failure(&lower);
    let kind = if lock {
        WriteErrorKind::LockConflict
    } else {
        WriteErrorKind::Other
    };
    let summary = git::first_nonempty_line(&capture.stderr)
        .or_else(|| git::first_nonempty_line(&capture.stdout))
        .unwrap_or("no output");
    let hint = if lock {
        git::lock_conflict_hint(git::extract_lock_path(&capture.stdout, &capture.stderr).as_deref())
    } else if permission {
        git::permission_hint().to_owned()
    } else {
        String::new()
    };
    StashError::Failed {
        error: Box::new(WriteError {
            kind,
            context,
            message: format!(
                "git {context} failed{}: {summary}{hint}",
                exit_suffix(capture.exit_code)
            ),
            lock_conflict: lock,
            hook_rejected: None,
            exit_code: capture.exit_code,
            stderr: capture.stderr.clone(),
        }),
    }
}

fn conflict_detection_failure(context: &'static str, error: impl std::fmt::Display) -> StashError {
    StashError::Failed {
        error: Box::new(WriteError {
            kind: WriteErrorKind::Other,
            context,
            message: format!("git conflict state detection failed: {error}"),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: None,
            stderr: String::new(),
        }),
    }
}

fn classify_stash_failure(context: &'static str, output: &git::WriteCommandOutput) -> StashError {
    let lower = format!("{}\n{}", output.stderr, output.stdout).to_ascii_lowercase();
    let lock = git::is_lock_conflict(&lower);
    let permission = !lock && git::is_permission_failure(&lower);
    let kind = if lock {
        WriteErrorKind::LockConflict
    } else if permission {
        WriteErrorKind::Other
    } else if is_stash_precondition(&lower) {
        WriteErrorKind::Precondition
    } else {
        WriteErrorKind::Other
    };
    let summary = git::first_nonempty_line(&output.stderr)
        .or_else(|| git::first_nonempty_line(&output.stdout))
        .unwrap_or("no output");
    let hint = if lock {
        git::lock_conflict_hint(git::extract_lock_path(&output.stdout, &output.stderr).as_deref())
    } else if permission {
        git::permission_hint().to_owned()
    } else {
        String::new()
    };
    StashError::Failed {
        error: Box::new(WriteError {
            kind,
            context,
            message: format!(
                "git {context} failed{}: {summary}{hint}",
                exit_suffix(output.exit_code)
            ),
            lock_conflict: lock,
            hook_rejected: None,
            exit_code: output.exit_code,
            stderr: output.stderr.clone(),
        }),
    }
}

fn classify_stash_drop_failure(stash_ref: &str, output: &git::WriteCommandOutput) -> StashError {
    let lower = format!("{}\n{}", output.stderr, output.stdout).to_ascii_lowercase();
    if !git::is_lock_conflict(&lower)
        && (lower.contains("not found")
            || lower.contains("not a valid reference")
            || lower.contains("log for 'stash' only has")
            || lower.contains("no stash entries"))
    {
        return StashError::NotFound {
            stash_ref: stash_ref.to_owned(),
            stderr: git::combine_output(&output.stdout, &output.stderr)
                .trim()
                .to_owned(),
        };
    }
    classify_stash_failure("stash drop", output)
}

fn is_stash_precondition(lower: &str) -> bool {
    [
        "would be overwritten",
        "please commit your changes",
        "cannot save",
        "could not save",
        "could not restore",
        "already exists, no checkout",
        "not a valid reference",
        "not a valid stash",
        "needed a single revision",
        "log for 'stash' only has",
        "no stash entries",
        "is not a stash",
        "could not write index",
        "conflict",
        "unstaged changes",
        "unmerged",
        "cannot apply",
        "cannot drop",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn exit_suffix(exit_code: Option<i32>) -> String {
    exit_code
        .map(|code| format!(" (exit {code})"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stash_list_entries_with_refs_messages_and_time() {
        let raw = concat!(
            "1111111111111111111111111111111111111111\0stash@{0}\0 1700000000\0On main: newer stash\n",
            "2222222222222222222222222222222222222222\x00stash@{1}\x001700000001\x00WIP on main: abc1234 subject\n",
        );
        let entries = parse_stash_list(raw).expect("valid stash list");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].stash_ref, "stash@{0}");
        assert_eq!(entries[0].index, 0);
        assert_eq!(entries[0].oid, "1111111111111111111111111111111111111111");
        assert_eq!(entries[0].message, "On main: newer stash");
        assert_eq!(entries[0].timestamp, 1_700_000_000);
        assert_eq!(entries[1].stash_ref, "stash@{1}");
        assert_eq!(entries[1].index, 1);
        assert_eq!(entries[1].timestamp, 1_700_000_001);
        assert_eq!(entries[1].message, "WIP on main: abc1234 subject");
    }

    #[test]
    fn empty_stash_list_parses_to_empty_vec() {
        assert!(parse_stash_list("").expect("empty list").is_empty());
        assert!(parse_stash_list("\n").expect("blank line").is_empty());
    }

    #[test]
    fn malformed_stash_list_is_rejected() {
        assert!(parse_stash_list("only-one-field").is_err());
        assert!(
            parse_stash_list(
                "1111111111111111111111111111111111111111\0bad-ref\0 1700000000\0msg\n"
            )
            .is_err()
        );
        assert!(
            parse_stash_list(
                "1111111111111111111111111111111111111111\0stash@{0}\0not-a-time\0msg\n"
            )
            .is_err()
        );
    }
}
