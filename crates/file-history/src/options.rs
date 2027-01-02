//! 文件历史选项、执行选项与精确 argv 规划。
//!
//! 所有参数都以独立 argv 元素传给 `git`，绝不经过 shell 拼接；`--` 分隔
//! revision 与路径，路径可以安全地以 `-` 开头。

use std::path::Path;
use std::time::Duration;

use crate::error::{FileHistoryError, FileHistoryErrorKind};

/// 默认取消/子进程状态轮询间隔。
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// `git log --format` 记录格式：RS 开头，US 分隔字段
/// （`oid` / `author` / `author_time` / `committer_time` / `subject`）。
pub const LOG_FORMAT: &str = "%x1e%H%x1f%an%x1f%at%x1f%ct%x1f%s";

/// 文件历史查询选项。
///
/// 默认：`rev = None`（从 HEAD 回溯）、`follow = true`（跨改名追踪）、
/// `limit = None`（不截断）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHistoryOptions {
    /// 可选 revision（commit/ref）；`None` 时从 HEAD 回溯。
    pub rev: Option<String>,
    /// 是否启用 `--follow` 跨重命名追踪历史（默认 `true`）。
    pub follow: bool,
    /// 可选返回条数上限（`>= 1`）；`None` 表示不截断。
    pub limit: Option<usize>,
}

impl Default for FileHistoryOptions {
    fn default() -> Self {
        Self {
            rev: None,
            follow: true,
            limit: None,
        }
    }
}

impl FileHistoryOptions {
    /// 默认选项（`rev = None`、`follow = true`、`limit = None`）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置 revision。
    pub fn rev(mut self, rev: impl Into<String>) -> Self {
        self.rev = Some(rev.into());
        self
    }

    /// 设置是否跨重命名追踪。
    pub fn follow(mut self, follow: bool) -> Self {
        self.follow = follow;
        self
    }

    /// 设置返回条数上限（必须 `>= 1`）。
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// 校验选项（spawn 前；不访问文件系统）。
    pub fn validate(&self) -> Result<(), FileHistoryError> {
        if let Some(rev) = &self.rev {
            validate_revision(rev)?;
        }
        if let Some(limit) = self.limit {
            if limit == 0 {
                return Err(FileHistoryError::invalid_options("limit must be >= 1"));
            }
            if limit.checked_add(1).is_none() {
                return Err(FileHistoryError::invalid_options(
                    "limit is too large (limit + 1 overflows usize)",
                ));
            }
        }
        Ok(())
    }
}

/// 执行选项（默认 `git` + 10ms 轮询）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHistoryExecOptions {
    /// git 可执行文件（默认 `"git"`）。
    pub git_binary: String,
    /// 取消/子进程状态轮询间隔（默认 [`DEFAULT_POLL_INTERVAL`]）。
    pub poll_interval: Duration,
}

impl Default for FileHistoryExecOptions {
    fn default() -> Self {
        Self {
            git_binary: "git".to_owned(),
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }
}

impl FileHistoryExecOptions {
    /// 默认执行选项（`git` + 10ms）。
    pub fn new() -> Self {
        Self::default()
    }
}

/// 规划传给 git 的完整参数（不含可执行文件本身）。
///
/// 顺序固定：
/// ```text
/// -C <repo> -c core.quotepath=false log
/// [--follow] --diff-merges=first-parent --name-status -M --format=<LOG_FORMAT>
/// [--max-count=<limit + 1>] [<rev>] -- <path>
/// ```
///
/// - `--follow` 仅在 `options.follow` 时出现。
/// - `--max-count` 多取一条用于判定 `truncated`。
/// - `--diff-merges=first-parent` 让合并提交也有相对第一父提交的 `--name-status`
///   输出（同一提交只出现一次，不会像 `-m` 那样重复）。
/// - `-c core.quotepath=false` 让非 ASCII（中文）路径以原始 UTF-8 输出；
///   引号/控制字符路径仍按 git 的 C 风格转义并由解析器解码。
/// - `--` 之后只有一个路径参数，路径以 `-` 开头也安全。
pub fn file_history_argv(
    repo: impl AsRef<Path>,
    path: impl AsRef<Path>,
    options: &FileHistoryOptions,
) -> Result<Vec<String>, FileHistoryError> {
    options.validate()?;
    let repo = path_to_utf8(repo.as_ref(), "repo")?;
    let path = path_to_utf8(path.as_ref(), "path")?;
    if repo.is_empty() || repo.as_bytes().contains(&0) {
        return Err(FileHistoryError::invalid_path(
            "repo path must be non-empty and must not contain NUL",
        ));
    }
    if path.is_empty() || path.as_bytes().contains(&0) {
        return Err(FileHistoryError::invalid_path(
            "file path must be non-empty and must not contain NUL",
        ));
    }

    let mut argv = Vec::with_capacity(16);
    argv.push("-C".to_owned());
    argv.push(repo.to_owned());
    argv.push("-c".to_owned());
    argv.push("core.quotepath=false".to_owned());
    argv.push("log".to_owned());
    if options.follow {
        argv.push("--follow".to_owned());
    }
    argv.push("--diff-merges=first-parent".to_owned());
    argv.push("--name-status".to_owned());
    argv.push("-M".to_owned());
    argv.push(format!("--format={LOG_FORMAT}"));
    if let Some(limit) = options.limit {
        argv.push(format!("--max-count={}", limit + 1));
    }
    if let Some(rev) = &options.rev {
        argv.push(rev.clone());
    }
    argv.push("--".to_owned());
    argv.push(path.to_owned());
    Ok(argv)
}

/// 规划「查看某 commit 对某 path 的 diff」的 `git diff-tree` 参数（不含可执行
/// 文件本身），供 UI 调用 diff 渲染层查看单文件提交差异。
///
/// 固定顺序：
/// ```text
/// -C <repo> -c core.quotepath=false diff-tree --no-commit-id --patch --root
/// --diff-merges=first-parent -M <commit> -- <path>
/// ```
///
/// `--root` 让根提交也能输出新增文件补丁；`--diff-merges=first-parent` 让合并
/// 提交输出相对第一父提交的单份补丁；`<commit>` 与 `<path>` 以 `--` 分隔。
pub fn file_diff_argv(
    repo: impl AsRef<Path>,
    commit: &str,
    path: impl AsRef<Path>,
) -> Result<Vec<String>, FileHistoryError> {
    let repo = path_to_utf8(repo.as_ref(), "repo")?;
    let path = path_to_utf8(path.as_ref(), "path")?;
    if repo.is_empty() || repo.as_bytes().contains(&0) {
        return Err(FileHistoryError::invalid_path(
            "repo path must be non-empty and must not contain NUL",
        ));
    }
    if path.is_empty() || path.as_bytes().contains(&0) {
        return Err(FileHistoryError::invalid_path(
            "file path must be non-empty and must not contain NUL",
        ));
    }
    validate_revision(commit)?;
    Ok(vec![
        "-C".to_owned(),
        repo.to_owned(),
        "-c".to_owned(),
        "core.quotepath=false".to_owned(),
        "diff-tree".to_owned(),
        "--no-commit-id".to_owned(),
        "--patch".to_owned(),
        "--root".to_owned(),
        "--diff-merges=first-parent".to_owned(),
        "-M".to_owned(),
        commit.to_owned(),
        "--".to_owned(),
        path.to_owned(),
    ])
}

fn path_to_utf8<'a>(path: &'a Path, label: &'static str) -> Result<&'a str, FileHistoryError> {
    path.to_str().ok_or_else(|| {
        FileHistoryError::new(
            FileHistoryErrorKind::InvalidPath,
            "validate path",
            format!("{label} path is not valid UTF-8"),
        )
    })
}

fn validate_revision(rev: &str) -> Result<(), FileHistoryError> {
    if rev.is_empty() {
        return Err(FileHistoryError::invalid_revision(
            "revision must not be empty",
        ));
    }
    if rev.as_bytes().contains(&0) {
        return Err(FileHistoryError::invalid_revision(
            "revision must not contain NUL",
        ));
    }
    if rev.starts_with('-') {
        return Err(FileHistoryError::invalid_revision(
            "revision must not start with '-' (option injection protection)",
        ));
    }
    Ok(())
}
