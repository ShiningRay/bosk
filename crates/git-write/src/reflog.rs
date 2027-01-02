//! reflog 读写（issue #30 核心部分）：列表、单条详情与恢复到某条 reflog 记录。
//!
//! - **列表**：`git -C <repo> reflog show <ref> --format=<NUL 分隔字段>`（默认
//!   `HEAD`），解析为 [`ReflogEntry`]（selector / index / old_oid / new_oid /
//!   reflog 身份人 / commit author 与 committer / subject / action / message）。
//! - **详情**：[`reflog_show`] 按 `<ref>@{<n>}` 返回单条 [`ReflogEntry`]。
//! - **恢复**：[`reset_to_reflog_entry`] 先把 selector 或 oid 解析为完整 commit
//!   oid，再显式执行 `git -C <repo> reset --hard|--mixed|--soft <oid>`（默认
//!   `--hard`）。API 本身就是调用方的显式确认；本 crate 绝不自动调用 reset，
//!   也绝不 push / force push。
//!
//! 安全策略：
//! - 所有 git 调用均为 argv 数组，绝不拼 shell 字符串，也不经 `sh -c` / `cmd /C`；
//! - reset argv 永不含 `--force`、`-f`、`--force-with-lease`、`--no-verify`；
//! - 默认拒绝脏工作区（staged / unstaged / untracked 任一非空 →
//!   [`ReflogError::DirtyWorktree`]，HEAD、index、worktree 与 reflog 均不变）；
//!   调用方显式设置 `allow_dirty = true` 才放行。`--hard` 会**永久丢弃**已跟踪
//!   文件的本地改动，并覆盖/删除与目标树路径冲突的未跟踪文件（不与目标树冲突
//!   的未跟踪文件保留）；
//! - `--soft` / `--mixed` 不丢工作区文件内容，但本 crate 同样默认要求干净工作区
//!   （与分支 / merge / rebase 的 `allow_dirty` 约定一致）；
//! - 写 reset 前做 `index.lock` / 只读仓库预检（[`crate::safety`]），锁冲突映射
//!   [`git_engine::WriteErrorKind::LockConflict`]，可用 `retry_on_lock` 重试。

use std::fs;
use std::path::Path;

use git_engine::{WriteError, WriteErrorKind};

use crate::engine::GitCliWriteEngine;
use crate::error::ReflogError;
use crate::git;

/// `refname: None` 时使用的缺省 reflog 引用。
pub const DEFAULT_REFLOG_REF: &str = "HEAD";

/// `git reflog show --format=...` 的 NUL 分隔字段：
/// new oid / reflog selector / reflog message / reflog 身份名 / 身份邮箱 /
/// author 名 / author 邮箱 / author 时间 / committer 名 / committer 邮箱 /
/// committer 时间 / commit subject。
pub const REFLOG_LIST_FORMAT: &str =
    "%H%x00%gD%x00%gs%x00%gn%x00%ge%x00%an%x00%ae%x00%at%x00%cn%x00%ce%x00%ct%x00%s";

const REFLOG_LIST_FIELD_COUNT: usize = 12;

/// reflog 中的一条记录（[`reflog_list`] / [`reflog_show`] 的返回元素）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReflogEntry {
    /// 完整 reflog selector，如 `HEAD@{0}`、`main@{2}`（来自 `--format=%gD`；
    /// 传入 `refs/heads/main` 时为 `refs/heads/main@{0}`）。
    pub selector: String,
    /// selector 中的序号（`@{n}` 的 `n`；`0` 为最新记录）。
    pub index: usize,
    /// selector 前缀中的引用名（如 `HEAD`、`main`、`refs/heads/main`）。
    pub refname: String,
    /// 该次 reflog 更新前的完整 oid（40/64 位小写 hex；初始提交或新建分支的
    /// 首条记录为全零 oid）。
    pub old_oid: String,
    /// 该次 reflog 更新后的完整 oid（`git reflog show` 的 `%H`）。
    pub new_oid: String,
    /// 执行该次更新的人名（reflog identity，`%gn`，通常来自 committer 配置）。
    pub reflog_name: String,
    /// 执行该次更新的人邮箱（reflog identity，`%ge`，不含尖括号）。
    pub reflog_email: String,
    /// 指向提交的 author 名（`%an`）。
    pub author_name: String,
    /// 指向提交的 author 邮箱（`%ae`，不含尖括号）。
    pub author_email: String,
    /// 指向提交的 author 时间（Unix 秒，UTC；`%at`）。
    pub author_time: i64,
    /// 指向提交的 committer 名（`%cn`）。
    pub committer_name: String,
    /// 指向提交的 committer 邮箱（`%ce`，不含尖括号）。
    pub committer_email: String,
    /// 指向提交的 committer 时间（Unix 秒，UTC；`%ct`）。
    pub committer_time: i64,
    /// 指向提交的标题行（`%s`）。
    pub subject: String,
    /// 从 reflog message 解析出的动作基词（小写）：如 `commit`、`reset`、
    /// `rebase`、`checkout`、`merge`、`branch`、`clone`；无法识别时为空串或
    /// 首个词（见 [`parse_reflog_action`]）。
    pub action: String,
    /// 完整 reflog message（`%gs`），如 `commit: 修复 x`、
    /// `reset: moving to <oid>`、`checkout: moving from main to feature`。
    pub message: String,
}

impl ReflogEntry {
    /// 该条目是否把 HEAD/引用从 `old_oid` 移动到了 `new_oid`（两者不同）。
    pub fn moves_ref(&self) -> bool {
        self.old_oid != self.new_oid
    }
}

/// `git reset` 模式（[`ResetToReflogOptions::mode`]，默认 [`ResetMode::Hard`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResetMode {
    /// `git reset --soft <oid>`：只移动 HEAD（及当前分支），index 与工作区不变。
    Soft,
    /// `git reset --mixed <oid>`：移动 HEAD 并把 index 重置到目标树，工作区文件不变。
    Mixed,
    /// `git reset --hard <oid>`（默认）：移动 HEAD、重置 index 与工作区；
    /// **永久丢弃已跟踪文件的本地改动**。
    #[default]
    Hard,
}

impl ResetMode {
    /// 传给 `git reset` 的精确模式参数。
    pub fn flag(self) -> &'static str {
        match self {
            Self::Soft => "--soft",
            Self::Mixed => "--mixed",
            Self::Hard => "--hard",
        }
    }

    /// 是否可能丢弃工作区/暂存区内容（`--hard`）。
    pub fn is_destructive(self) -> bool {
        matches!(self, Self::Hard)
    }
}

/// [`GitCliWriteEngine::reset_to_reflog_entry`] 的选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ResetToReflogOptions {
    /// reset 模式（默认 `Hard`）。
    pub mode: ResetMode,
    /// 是否允许工作区处于脏状态（staged / unstaged / untracked）。
    ///
    /// 默认 `false`：脏工作区直接返回 [`ReflogError::DirtyWorktree`]，不执行
    /// reset。设为 `true` 才真正运行 `git reset <flag> <oid>`；`--hard` 会丢弃
    /// 已跟踪文件的本地改动，并覆盖与目标树冲突的未跟踪文件（实测 git 2.55），
    /// 调用方必须自行确认。
    pub allow_dirty: bool,
}

impl ResetToReflogOptions {
    /// 默认选项：`mode = Hard`、`allow_dirty = false`。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置 reset 模式。
    pub fn with_mode(mut self, mode: ResetMode) -> Self {
        self.mode = mode;
        self
    }

    /// 设置是否允许脏工作区。
    pub fn with_allow_dirty(mut self, allow_dirty: bool) -> Self {
        self.allow_dirty = allow_dirty;
        self
    }
}

/// [`GitCliWriteEngine::reset_to_reflog_entry`] 成功结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetOutcome {
    /// reset 前的 HEAD oid（仓库尚无提交时为 `None`）。
    pub previous_head: Option<String>,
    /// reset 后从 git 读回的 HEAD oid（通常等于 `target_oid`）。
    pub head: String,
    /// 解析 selector / oid 得到的完整 commit oid（实际传给 `git reset` 的参数）。
    pub target_oid: String,
    /// 实际使用的 reset 模式。
    pub mode: ResetMode,
    /// `git reset` 的 stdout（如 `HEAD is now at <short> <subject>`）。
    pub stdout: String,
}

/// `git -C <repo> reflog show <ref> --format=...` 的精确 argv（列表）。
///
/// `refname: None` 显式写成 `HEAD`；`refname` 作为单个 argv 元素传递，绝不拼
/// shell 字符串。该 argv 同时是 [`reflog_list`] 的 plan。
pub fn reflog_list_argv(repo: &Path, refname: Option<&str>) -> Vec<String> {
    let mut argv = git::base_argv(repo, "reflog");
    argv.push("show".to_owned());
    argv.push(refname.unwrap_or(DEFAULT_REFLOG_REF).to_owned());
    argv.push(format!("--format={REFLOG_LIST_FORMAT}"));
    argv
}

/// `git -C <repo> reset <--soft|--mixed|--hard> <target>` 的精确 argv。
///
/// `target` 作为单个 argv 元素传递；`reset_to_reflog_entry` 执行时会传入先解析
/// 得到的完整 commit oid。argv 永不含 `--force` / `-f` / `--force-with-lease` /
/// `--no-verify`，也绝不包含 `push`。
pub fn reset_to_reflog_argv(repo: &Path, target: &str, mode: ResetMode) -> Vec<String> {
    let mut argv = git::base_argv(repo, "reset");
    argv.push(mode.flag().to_owned());
    argv.push(target.to_owned());
    argv
}

/// 列出 `refname` 的 reflog（默认 `HEAD`），按 git 输出顺序（最新在前：
/// `@{0}`、`@{1}`、…）。
///
/// - 空 / 已过期 reflog（git 退出 0 且无输出）返回空 `Vec`；
/// - `refname` 指向不存在的引用或尚无提交的未出生分支返回
///   [`ReflogError::RefNotFound`]（`Precondition`）；
/// - 空引用名 / 前导 `-` / 含 NUL 的 `refname` 在 spawn 前拒绝
///   （[`ReflogError::Failed`] + `Precondition`）；
/// - `old_oid` 优先从只读的 reflog 原始日志行核对（`git reflog show` 的格式串
///   没有 old oid 占位符），读不到时退化为相邻条目的 `new_oid` 链（最旧条目
///   落为同长度全零 oid）。
pub fn reflog_list(repo: &Path, refname: Option<&str>) -> Result<Vec<ReflogEntry>, ReflogError> {
    GitCliWriteEngine::new(repo).reflog_list(refname)
}

/// 按 selector（`<ref>@{<n>}`，如 `HEAD@{0}`、`main@{2}`）读取单条 reflog 记录。
///
/// 无效 / 越界 selector、无 reflog 或引用不存在均返回
/// [`ReflogError::InvalidSelector`]（`Precondition`）。
pub fn reflog_show(repo: &Path, selector: &str) -> Result<ReflogEntry, ReflogError> {
    GitCliWriteEngine::new(repo).reflog_show(selector)
}

/// 恢复到某条 reflog 记录：`target` 可为 reflog selector（`HEAD@{1}`）或
/// 任意能解析为 commit 的完整/缩写 oid / revision。
///
/// 等价于对 [`GitCliWriteEngine::new(repo)`] 调用
/// [`GitCliWriteEngine::reset_to_reflog_entry`]；默认 `--hard` 且默认拒绝脏工作区
/// （见 [`ResetToReflogOptions`]）。
pub fn reset_to_reflog_entry(
    repo: &Path,
    target: &str,
    options: ResetToReflogOptions,
) -> Result<ResetOutcome, ReflogError> {
    GitCliWriteEngine::new(repo).reset_to_reflog_entry(target, options)
}

/// 从 reflog message 解析动作基词：取首个 `:` 之前部分的首个空白分隔词并转小写。
///
/// 例：`commit (initial): msg` → `commit`，`rebase (finish): returning ...` →
/// `rebase`，`reset: moving to HEAD~1` → `reset`，`checkout: moving from ...` →
/// `checkout`；无冒号的自定义消息取首个词；空消息返回空串。
pub fn parse_reflog_action(message: &str) -> String {
    let head = message.split(':').next().unwrap_or("").trim();
    let token = head.split_whitespace().next().unwrap_or("");
    token.to_ascii_lowercase()
}

impl GitCliWriteEngine {
    /// [`reflog_list_argv`] 的引擎方法版本。
    pub fn reflog_list_argv(&self, refname: Option<&str>) -> Vec<String> {
        reflog_list_argv(self.repo(), refname)
    }

    /// [`reset_to_reflog_argv`] 的引擎方法版本。
    pub fn reset_to_reflog_argv(&self, target: &str, mode: ResetMode) -> Vec<String> {
        reset_to_reflog_argv(self.repo(), target, mode)
    }

    /// 列出 `refname` 的 reflog（默认 `HEAD`）；行为见 [`reflog_list`]。
    pub fn reflog_list(&self, refname: Option<&str>) -> Result<Vec<ReflogEntry>, ReflogError> {
        validate_optional_refname(refname)?;
        let ref_arg = refname.unwrap_or(DEFAULT_REFLOG_REF);
        let argv = reflog_list_argv(self.repo(), Some(ref_arg));
        // argv = ["git", "-C", <repo>, "reflog", "show", <ref>, "--format=..."]；
        // 传给 run_git_in 的参数与 plan argv 逐元素一致（run_git_in 补 -C <repo>）。
        let args: Vec<&str> = argv[3..].iter().map(String::as_str).collect();
        let capture = git::run_git_in(self.repo(), &args)
            .map_err(|error| spawn_failure("reflog list", error))?;
        if !capture.success {
            let combined = git::combine_output(&capture.stdout, &capture.stderr)
                .trim()
                .to_owned();
            let lower = combined.to_ascii_lowercase();
            if is_empty_reflog_error(&lower) {
                // 旧版 git 可能对空 reflog 报 "log for 'HEAD' only has 0 entries"
                // 而不是退出 0 + 空输出；按空列表处理。
                return Ok(Vec::new());
            }
            if is_missing_reflog(&lower) {
                return Err(ReflogError::RefNotFound {
                    refname: ref_arg.to_owned(),
                    stderr: combined,
                });
            }
            return Err(capture_failure("reflog list", &capture));
        }
        if capture.stdout.trim().is_empty() {
            return Ok(Vec::new());
        }
        let mut entries =
            parse_reflog_list(&capture.stdout).map_err(|detail| ReflogError::Failed {
                error: Box::new(WriteError {
                    kind: WriteErrorKind::Other,
                    context: "reflog list",
                    message: format!("failed to parse git reflog show output: {detail}"),
                    lock_conflict: false,
                    hook_rejected: None,
                    exit_code: capture.exit_code,
                    stderr: capture.stderr.clone(),
                }),
            })?;
        enrich_old_oids(self.repo(), ref_arg, &mut entries);
        Ok(entries)
    }

    /// 读取单条 reflog 记录（`<ref>@{<n>}`）；行为见 [`reflog_show`]。
    pub fn reflog_show(&self, selector: &str) -> Result<ReflogEntry, ReflogError> {
        validate_selector(selector)?;
        let (refname, index) =
            parse_selector_parts(selector).map_err(|reason| ReflogError::InvalidSelector {
                selector: selector.to_owned(),
                stderr: reason,
            })?;
        let entries = match self.reflog_list(Some(&refname)) {
            Ok(entries) => entries,
            Err(ReflogError::RefNotFound { stderr, .. }) => {
                return Err(ReflogError::InvalidSelector {
                    selector: selector.to_owned(),
                    stderr,
                });
            }
            Err(other) => return Err(other),
        };
        let count = entries.len();
        entries
            .into_iter()
            .find(|entry| entry.index == index)
            .ok_or_else(|| ReflogError::InvalidSelector {
                selector: selector.to_owned(),
                stderr: format!(
                    "reflog entry {selector} not found (reflog for '{refname}' has {count} entr{})",
                    if count == 1 { "y" } else { "ies" }
                ),
            })
    }

    /// 恢复到某条 reflog 记录（默认 `git reset --hard <oid>`）。
    ///
    /// 流程（任何预检失败都不会执行 reset，也不改变 HEAD/index/worktree/reflog）：
    /// 1. 校验 `target`（非空、前导 `-` / NUL 在 spawn 前拒绝 →
    ///    [`ReflogError::InvalidSelector`]）；
    /// 2. `index.lock` / 只读仓库预检（[`crate::safety`]）；
    /// 3. 解析 `target`：含 `@{` 的 selector 必须是已存在的 `<ref>@{<n>}` reflog
    ///    条目（读其 `new_oid`）；否则用 `git rev-parse --verify <target>^{commit}`
    ///    解析 oid / revision，失败 → [`ReflogError::InvalidSelector`]；
    /// 4. 若 `!options.allow_dirty`，`git status --porcelain=v1 --untracked-files=normal`
    ///    非空 → [`ReflogError::DirtyWorktree`]；
    /// 5. 执行 [`reset_to_reflog_argv`]（显式 `--soft` / `--mixed` / `--hard` +
    ///    已解析的完整 oid），成功后读回 HEAD oid 返回 [`ResetOutcome`]。
    ///
    /// 无效 selector/oid 与脏工作区均映射 `Precondition`；锁冲突映射
    /// `LockConflict`（可配合 `retry_on_lock`）；权限拒绝保留清晰提示且不
    /// 误报锁冲突。绝不 push / force push。
    pub fn reset_to_reflog_entry(
        &self,
        target: &str,
        options: ResetToReflogOptions,
    ) -> Result<ResetOutcome, ReflogError> {
        validate_reset_target(target)?;
        crate::safety::preflight_write(self.repo(), "reset").map_err(|error| {
            ReflogError::Failed {
                error: Box::new(error),
            }
        })?;
        let target_oid = self.resolve_reset_target(target)?;
        if !options.allow_dirty {
            let status = worktree_status(self.repo())?;
            if !status.trim().is_empty() {
                return Err(ReflogError::DirtyWorktree { status });
            }
        }
        let previous_head = git::read_head_oid(self.repo()).ok();
        let argv = reset_to_reflog_argv(self.repo(), &target_oid, options.mode);
        let output =
            git::run_write_command(&argv).map_err(|error| spawn_failure("reflog reset", error))?;
        if !output.success {
            return Err(classify_reset_failure(target, &output));
        }
        let head = git::read_head_oid(self.repo()).map_err(|error| ReflogError::Failed {
            error: Box::new(WriteError {
                kind: WriteErrorKind::Other,
                context: "reflog reset",
                message: format!(
                    "git reset succeeded but reading new HEAD failed (reset may have completed): {error}"
                ),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            }),
        })?;
        Ok(ResetOutcome {
            previous_head,
            head,
            target_oid,
            mode: options.mode,
            stdout: output.stdout,
        })
    }

    fn resolve_reset_target(&self, target: &str) -> Result<String, ReflogError> {
        if target.contains("@{") {
            // 通过真实 reflog 条目解析，避免 `git rev-parse HEAD@{0}` 在 reflog
            // 为空/过期时仍可能回落到 HEAD 的歧义。
            let entry = self.reflog_show(target)?;
            return Ok(entry.new_oid);
        }
        let arg = format!("{target}^{{commit}}");
        let capture = git::run_git_in(self.repo(), &["rev-parse", "--verify", &arg])
            .map_err(|error| spawn_failure("reflog reset resolve", error))?;
        if !capture.success {
            return Err(ReflogError::InvalidSelector {
                selector: target.to_owned(),
                stderr: git::combine_output(&capture.stdout, &capture.stderr)
                    .trim()
                    .to_owned(),
            });
        }
        let oid = capture.stdout.trim();
        if oid.is_empty() {
            return Err(ReflogError::InvalidSelector {
                selector: target.to_owned(),
                stderr: String::new(),
            });
        }
        Ok(oid.to_owned())
    }
}

fn validate_optional_refname(refname: Option<&str>) -> Result<(), ReflogError> {
    let Some(refname) = refname else {
        return Ok(());
    };
    if refname.trim().is_empty() {
        return Err(argument_failure(
            "reflog list",
            "refname must not be empty or whitespace-only",
        ));
    }
    if refname.starts_with('-') {
        return Err(argument_failure(
            "reflog list",
            format!("invalid refname {refname:?}: must not start with '-'"),
        ));
    }
    if refname.contains('\0') {
        return Err(argument_failure(
            "reflog list",
            format!("invalid refname {refname:?}: must not contain NUL"),
        ));
    }
    Ok(())
}

fn validate_selector(selector: &str) -> Result<(), ReflogError> {
    if selector.trim().is_empty() {
        return Err(ReflogError::InvalidSelector {
            selector: selector.to_owned(),
            stderr: "reflog selector must not be empty".to_owned(),
        });
    }
    if selector.starts_with('-') {
        return Err(ReflogError::InvalidSelector {
            selector: selector.to_owned(),
            stderr: format!("invalid reflog selector {selector:?}: must not start with '-'"),
        });
    }
    if selector.contains('\0') {
        return Err(ReflogError::InvalidSelector {
            selector: selector.to_owned(),
            stderr: format!("invalid reflog selector {selector:?}: must not contain NUL"),
        });
    }
    Ok(())
}

fn validate_reset_target(target: &str) -> Result<(), ReflogError> {
    if target.trim().is_empty() {
        return Err(ReflogError::InvalidSelector {
            selector: target.to_owned(),
            stderr: "reset target must not be empty".to_owned(),
        });
    }
    if target.starts_with('-') {
        return Err(ReflogError::InvalidSelector {
            selector: target.to_owned(),
            stderr: format!("invalid reset target {target:?}: must not start with '-'"),
        });
    }
    if target.contains('\0') {
        return Err(ReflogError::InvalidSelector {
            selector: target.to_owned(),
            stderr: format!("invalid reset target {target:?}: must not contain NUL"),
        });
    }
    Ok(())
}

/// 拆解 `<ref>@{<n>}`；`@{<n>}`（空前缀）按 `HEAD@{<n>}` 处理。
fn parse_selector_parts(selector: &str) -> Result<(String, usize), String> {
    let Some((ref_part, idx_part)) = selector.rsplit_once("@{") else {
        return Err(format!(
            "invalid reflog selector {selector:?}: expected <ref>@{{<n>}} (e.g. HEAD@{{0}})"
        ));
    };
    let Some(idx_str) = idx_part.strip_suffix('}') else {
        return Err(format!(
            "invalid reflog selector {selector:?}: missing closing '}}'"
        ));
    };
    if idx_str.is_empty() || !idx_str.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "invalid reflog selector {selector:?}: index must be a non-negative decimal integer"
        ));
    }
    let index = idx_str
        .parse::<usize>()
        .map_err(|_| format!("invalid reflog selector {selector:?}: index out of range"))?;
    let refname = if ref_part.is_empty() {
        DEFAULT_REFLOG_REF.to_owned()
    } else {
        ref_part.to_owned()
    };
    Ok((refname, index))
}

fn parse_reflog_list(raw: &str) -> Result<Vec<ReflogEntry>, String> {
    let mut entries = Vec::new();
    for (line_no, line) in raw.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\0').collect();
        if fields.len() != REFLOG_LIST_FIELD_COUNT {
            return Err(format!(
                "line {}: expected {REFLOG_LIST_FIELD_COUNT} NUL-separated fields, got {}",
                line_no + 1,
                fields.len()
            ));
        }
        let new_oid = fields[0].trim();
        if new_oid.is_empty() {
            return Err(format!("line {}: empty new oid", line_no + 1));
        }
        let selector = fields[1].trim();
        let (refname, index) = parse_selector_parts(selector)
            .map_err(|reason| format!("line {}: {reason}", line_no + 1))?;
        let author_time = fields[7]
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("line {}: invalid author time {:?}", line_no + 1, fields[7]))?;
        let committer_time = fields[10].trim().parse::<i64>().map_err(|_| {
            format!(
                "line {}: invalid committer time {:?}",
                line_no + 1,
                fields[10]
            )
        })?;
        let message = fields[2].to_owned();
        let action = parse_reflog_action(&message);
        entries.push(ReflogEntry {
            selector: selector.to_owned(),
            index,
            refname,
            old_oid: String::new(),
            new_oid: new_oid.to_owned(),
            reflog_name: fields[3].to_owned(),
            reflog_email: fields[4].to_owned(),
            author_name: fields[5].to_owned(),
            author_email: fields[6].to_owned(),
            author_time,
            committer_name: fields[8].to_owned(),
            committer_email: fields[9].to_owned(),
            committer_time,
            subject: fields[11].to_owned(),
            action,
            message,
        });
    }
    Ok(entries)
}

/// 填充 `old_oid`：`git reflog show` 的格式占位符不暴露 old oid，因此优先只读
/// 解析当前 reflog 日志文件（`<git-path>/logs/<ref>`，oldest-first → 反转为
/// newest-first）逐条对应；数量/长度不匹配或读取失败时退化为相邻条目的
/// `new_oid` 链，最旧条目落为同长度全零 oid。
fn enrich_old_oids(repo: &Path, ref_arg: &str, entries: &mut [ReflogEntry]) {
    if entries.is_empty() {
        return;
    }
    let oid_len = entries[0].new_oid.len().max(40);
    if let Some(raw_old_oids) = raw_reflog_old_oids(repo, ref_arg)
        && raw_old_oids.len() == entries.len()
        && raw_old_oids.iter().all(|oid| oid.len() == oid_len)
    {
        for (entry, old_oid) in entries.iter_mut().zip(raw_old_oids) {
            entry.old_oid = old_oid;
        }
        return;
    }
    let new_oids: Vec<String> = entries.iter().map(|entry| entry.new_oid.clone()).collect();
    let count = entries.len();
    for (position, entry) in entries.iter_mut().enumerate() {
        entry.old_oid = if position + 1 < count {
            new_oids[position + 1].clone()
        } else {
            "0".repeat(entry.new_oid.len().max(40))
        };
    }
}

fn raw_reflog_old_oids(repo: &Path, ref_arg: &str) -> Option<Vec<String>> {
    let log_rel = if ref_arg == "HEAD" || ref_arg == "@" {
        "logs/HEAD".to_owned()
    } else {
        let capture =
            git::run_git_in(repo, &["rev-parse", "--symbolic-full-name", ref_arg]).ok()?;
        if !capture.success {
            return None;
        }
        let full_ref = capture.stdout.trim();
        if full_ref.is_empty() {
            return None;
        }
        format!("logs/{full_ref}")
    };
    let capture = git::run_git_in(repo, &["rev-parse", "--git-path", &log_rel]).ok()?;
    if !capture.success {
        return None;
    }
    let raw_path = capture.stdout.trim();
    if raw_path.is_empty() {
        return None;
    }
    let raw_path = Path::new(raw_path);
    let log_path = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        repo.join(raw_path)
    };
    let text = fs::read_to_string(log_path).ok()?;
    let mut old_oids = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            return None;
        }
        let mut parts = line.split_whitespace();
        let old = parts.next()?;
        let new = parts.next()?;
        if !is_oid_token(old) || !is_oid_token(new) || old.len() != new.len() {
            return None;
        }
        old_oids.push(old.to_owned());
    }
    // reflog 文件 oldest-first；git reflog show 输出 newest-first。
    old_oids.reverse();
    Some(old_oids)
}

fn is_oid_token(token: &str) -> bool {
    (token.len() == 40 || token.len() == 64) && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn worktree_status(repo: &Path) -> Result<String, ReflogError> {
    let capture = git::run_git_in(
        repo,
        &["status", "--porcelain=v1", "--untracked-files=normal"],
    )
    .map_err(|error| spawn_failure("reflog reset", error))?;
    if !capture.success {
        return Err(capture_failure("reflog reset", &capture));
    }
    Ok(capture.stdout)
}

fn is_missing_reflog(lower: &str) -> bool {
    [
        "unknown revision",
        "ambiguous argument",
        "bad revision",
        "bad default revision",
        "does not have any commits",
        "does not have any commits yet",
        "no reflog",
        "unknown ref",
        "needed a single revision",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn is_empty_reflog_error(lower: &str) -> bool {
    lower.contains("only has 0 entries") || lower.contains("only has 0 entry")
}

fn argument_failure(context: &'static str, message: impl Into<String>) -> ReflogError {
    ReflogError::Failed {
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

fn spawn_failure(context: &'static str, error: std::io::Error) -> ReflogError {
    ReflogError::Failed {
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

fn capture_failure(context: &'static str, capture: &git::GitCapture) -> ReflogError {
    let lower = format!("{}\n{}", capture.stderr, capture.stdout).to_ascii_lowercase();
    let lock = git::is_lock_conflict(&lower);
    let permission = !lock && git::is_permission_failure(&lower);
    let kind = if lock {
        WriteErrorKind::LockConflict
    } else if permission {
        WriteErrorKind::Other
    } else {
        WriteErrorKind::Precondition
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
    ReflogError::Failed {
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

fn classify_reset_failure(target: &str, output: &git::WriteCommandOutput) -> ReflogError {
    let lower = format!("{}\n{}", output.stderr, output.stdout).to_ascii_lowercase();
    let lock = git::is_lock_conflict(&lower);
    let permission = !lock && git::is_permission_failure(&lower);
    let kind = if lock {
        WriteErrorKind::LockConflict
    } else if permission {
        WriteErrorKind::Other
    } else {
        WriteErrorKind::Precondition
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
    ReflogError::Failed {
        error: Box::new(WriteError {
            kind,
            context: "reflog reset",
            message: format!(
                "git reset failed for '{target}'{}: {summary}{hint}",
                exit_suffix(output.exit_code)
            ),
            lock_conflict: lock,
            hook_rejected: None,
            exit_code: output.exit_code,
            stderr: output.stderr.clone(),
        }),
    }
}

fn exit_suffix(exit_code: Option<i32>) -> String {
    exit_code
        .map(|code| format!(" (exit {code})"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_line(new_oid: &str, selector: &str, message: &str, subject: &str) -> String {
        [
            new_oid,
            selector,
            message,
            "Reflog Actor",
            "actor@example.com",
            "Alice",
            "alice@example.com",
            "1700000000",
            "Bob",
            "bob@example.com",
            "1700000001",
            subject,
        ]
        .join("\0")
    }

    #[test]
    fn parses_reflog_list_fields_selectors_and_actions() {
        let a = "1111111111111111111111111111111111111111";
        let b = "2222222222222222222222222222222222222222";
        let raw = format!(
            "{}\n{}\n",
            sample_line(b, "HEAD@{0}", "reset: moving to 1111111", "reset target"),
            sample_line(a, "HEAD@{1}", "commit (initial): first", "first"),
        );
        let entries = parse_reflog_list(&raw).expect("valid reflog list");
        assert_eq!(entries.len(), 2);

        let newest = &entries[0];
        assert_eq!(newest.selector, "HEAD@{0}");
        assert_eq!(newest.index, 0);
        assert_eq!(newest.refname, "HEAD");
        assert_eq!(newest.new_oid, b);
        assert_eq!(newest.action, "reset");
        assert_eq!(newest.message, "reset: moving to 1111111");
        assert_eq!(newest.subject, "reset target");
        assert_eq!(newest.reflog_name, "Reflog Actor");
        assert_eq!(newest.reflog_email, "actor@example.com");
        assert_eq!(newest.author_name, "Alice");
        assert_eq!(newest.author_email, "alice@example.com");
        assert_eq!(newest.committer_name, "Bob");
        assert_eq!(newest.committer_email, "bob@example.com");
        assert_eq!(newest.author_time, 1_700_000_000);
        assert_eq!(newest.committer_time, 1_700_000_001);

        let oldest = &entries[1];
        assert_eq!(oldest.selector, "HEAD@{1}");
        assert_eq!(oldest.index, 1);
        assert_eq!(oldest.action, "commit");
        assert_eq!(oldest.message, "commit (initial): first");
        assert_eq!(oldest.subject, "first");
    }

    #[test]
    fn empty_reflog_list_parses_to_empty_vec() {
        assert!(parse_reflog_list("").expect("empty").is_empty());
        assert!(parse_reflog_list("\n").expect("blank").is_empty());
    }

    #[test]
    fn malformed_reflog_list_lines_are_rejected() {
        assert!(parse_reflog_list("only-one-field").is_err());
        let bad_selector = [
            "1111111111111111111111111111111111111111",
            "not-a-selector",
            "commit: msg",
            "n",
            "e",
            "an",
            "ae",
            "1700000000",
            "cn",
            "ce",
            "1700000000",
            "subj",
        ]
        .join("\0");
        assert!(parse_reflog_list(&bad_selector).is_err());
        let bad_time = [
            "1111111111111111111111111111111111111111",
            "HEAD@{0}",
            "commit: msg",
            "n",
            "e",
            "an",
            "ae",
            "not-a-time",
            "cn",
            "ce",
            "1700000000",
            "subj",
        ]
        .join("\0");
        assert!(parse_reflog_list(&bad_time).is_err());
    }

    #[test]
    fn parses_selector_refs_indexes_and_shorthand() {
        assert_eq!(
            parse_selector_parts("HEAD@{12}").unwrap(),
            ("HEAD".to_owned(), 12)
        );
        assert_eq!(
            parse_selector_parts("refs/heads/feature@{0}").unwrap(),
            ("refs/heads/feature".to_owned(), 0)
        );
        assert_eq!(
            parse_selector_parts("@{3}").unwrap(),
            ("HEAD".to_owned(), 3)
        );
        assert!(parse_selector_parts("HEAD").is_err());
        assert!(parse_selector_parts("HEAD@{-1}").is_err());
        assert!(parse_selector_parts("HEAD@{x}").is_err());
        assert!(parse_selector_parts("HEAD@{0").is_err());
        assert!(parse_selector_parts("HEAD@{999999999999999999999999999}").is_err());
    }

    #[test]
    fn parses_reflog_action_base_verbs() {
        assert_eq!(parse_reflog_action("commit (initial): first"), "commit");
        assert_eq!(parse_reflog_action("commit (amend): fix"), "commit");
        assert_eq!(parse_reflog_action("reset: moving to HEAD~1"), "reset");
        assert_eq!(
            parse_reflog_action("rebase (finish): returning to refs/heads/feature"),
            "rebase"
        );
        assert_eq!(
            parse_reflog_action("checkout: moving from main to feature"),
            "checkout"
        );
        assert_eq!(parse_reflog_action("merge feature: Fast-forward"), "merge");
        assert_eq!(parse_reflog_action("branch: Created from HEAD"), "branch");
        assert_eq!(parse_reflog_action("pull: Fast-forward"), "pull");
        assert_eq!(parse_reflog_action("custom update"), "custom");
        assert_eq!(parse_reflog_action(""), "");
    }

    #[test]
    fn reset_mode_flags_are_explicit_and_never_force() {
        assert_eq!(ResetMode::Hard.flag(), "--hard");
        assert_eq!(ResetMode::Mixed.flag(), "--mixed");
        assert_eq!(ResetMode::Soft.flag(), "--soft");
        assert!(ResetMode::Hard.is_destructive());
        assert!(!ResetMode::Mixed.is_destructive());
        assert!(!ResetMode::Soft.is_destructive());
        let repo = Path::new("/tmp/repo");
        for mode in [ResetMode::Hard, ResetMode::Mixed, ResetMode::Soft] {
            let argv = reset_to_reflog_argv(repo, "abc123", mode);
            assert_eq!(argv.len(), 6);
            assert_eq!(&argv[..4], ["git", "-C", "/tmp/repo", "reset"]);
            assert_eq!(argv[4], mode.flag());
            assert_eq!(argv[5], "abc123");
            for banned in ["--force", "-f", "--force-with-lease", "--no-verify", "push"] {
                assert!(
                    !argv.iter().any(|arg| arg == banned),
                    "argv must not contain {banned}: {argv:?}"
                );
            }
        }
    }

    #[test]
    fn empty_and_missing_reflog_error_markers_are_classified() {
        assert!(is_empty_reflog_error(
            "fatal: log for 'head' only has 0 entries"
        ));
        assert!(!is_empty_reflog_error(
            "fatal: log for 'head' only has 3 entries"
        ));
        assert!(is_missing_reflog(
            "fatal: ambiguous argument 'head': unknown revision"
        ));
        assert!(is_missing_reflog("fatal: bad default revision 'head'"));
        assert!(is_missing_reflog(
            "fatal: your current branch 'main' does not have any commits yet"
        ));
        assert!(!is_missing_reflog("fatal: not a git repository"));
    }

    #[test]
    fn reflog_list_argv_is_exact_and_single_argument_ref() {
        let repo = Path::new("/tmp/repo");
        let argv = reflog_list_argv(repo, None);
        assert_eq!(
            argv,
            vec![
                "git".to_owned(),
                "-C".to_owned(),
                "/tmp/repo".to_owned(),
                "reflog".to_owned(),
                "show".to_owned(),
                "HEAD".to_owned(),
                format!("--format={REFLOG_LIST_FORMAT}"),
            ]
        );
        let argv = reflog_list_argv(repo, Some("feature; touch pwned"));
        assert_eq!(argv.len(), 7);
        assert_eq!(argv[5], "feature; touch pwned");
    }

    #[test]
    fn entry_moves_ref_compares_old_and_new_oid() {
        let mut entry = ReflogEntry {
            selector: "HEAD@{0}".to_owned(),
            index: 0,
            refname: "HEAD".to_owned(),
            old_oid: "1111111111111111111111111111111111111111".to_owned(),
            new_oid: "2222222222222222222222222222222222222222".to_owned(),
            reflog_name: String::new(),
            reflog_email: String::new(),
            author_name: String::new(),
            author_email: String::new(),
            author_time: 0,
            committer_name: String::new(),
            committer_email: String::new(),
            committer_time: 0,
            subject: String::new(),
            action: String::new(),
            message: String::new(),
        };
        assert!(entry.moves_ref());
        entry.old_oid = entry.new_oid.clone();
        assert!(!entry.moves_ref());
    }
}
