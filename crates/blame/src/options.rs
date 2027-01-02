//! blame 选项、执行选项与精确 argv 规划。
//!
//! 所有参数都以独立 argv 元素传给 `git`，绝不经过 shell 拼接；`--` 分隔
//! revision 与路径，路径可以安全地以 `-` 开头。

use std::path::Path;
use std::time::Duration;

use crate::error::{BlameError, BlameErrorKind};

/// 默认取消/子进程状态轮询间隔。
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// blame 查询选项。
///
/// 默认：`rev = None`（按工作区文件 blame）、无行范围、不启用 `-M` / `-C`。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlameOptions {
    /// 可选 revision（commit/ref）；`None` 时按工作区当前内容 blame。
    pub rev: Option<String>,
    /// 可选闭区间行范围 `(start, end)`（1-based，含两端）→ `-L start,end`。
    pub line_range: Option<(u32, u32)>,
    /// 是否启用 `-M`（检测文件内移动/复制的行；默认关）。
    pub detect_moves: bool,
    /// 是否启用 `-C`（检测跨文件复制的行；默认关，开销更高）。
    pub detect_copies: bool,
}

impl BlameOptions {
    /// 默认选项。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置 revision。
    pub fn rev(mut self, rev: impl Into<String>) -> Self {
        self.rev = Some(rev.into());
        self
    }

    /// 设置 1-based 闭区间行范围。
    pub fn line_range(mut self, start: u32, end: u32) -> Self {
        self.line_range = Some((start, end));
        self
    }

    /// 设置是否启用 `-M`。
    pub fn detect_moves(mut self, enabled: bool) -> Self {
        self.detect_moves = enabled;
        self
    }

    /// 设置是否启用 `-C`。
    pub fn detect_copies(mut self, enabled: bool) -> Self {
        self.detect_copies = enabled;
        self
    }

    /// 校验选项（spawn 前；不访问文件系统）。
    pub fn validate(&self) -> Result<(), BlameError> {
        if let Some(rev) = &self.rev {
            if rev.is_empty() {
                return Err(BlameError::invalid_revision("revision must not be empty"));
            }
            if rev.as_bytes().contains(&0) {
                return Err(BlameError::invalid_revision(
                    "revision must not contain NUL",
                ));
            }
            if rev.starts_with('-') {
                return Err(BlameError::invalid_revision(
                    "revision must not start with '-' (option injection protection)",
                ));
            }
        }
        if let Some((start, end)) = self.line_range {
            if start == 0 || end == 0 {
                return Err(BlameError::invalid_range(
                    "line numbers are 1-based and must be >= 1",
                ));
            }
            if start > end {
                return Err(BlameError::invalid_range(format!(
                    "range start {start} is greater than end {end}"
                )));
            }
        }
        Ok(())
    }
}

/// 执行选项（默认 `git` + 10ms 轮询）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameExecOptions {
    /// git 可执行文件（默认 `"git"`）。
    pub git_binary: String,
    /// 取消/子进程状态轮询间隔（默认 [`DEFAULT_POLL_INTERVAL`]）。
    pub poll_interval: Duration,
}

impl Default for BlameExecOptions {
    fn default() -> Self {
        Self {
            git_binary: "git".to_owned(),
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }
}

impl BlameExecOptions {
    /// 默认执行选项（`git` + 10ms）。
    pub fn new() -> Self {
        Self::default()
    }
}

/// 规划传给 git 的完整参数（不含可执行文件本身）。
///
/// 顺序固定：
/// `-C <repo> blame --line-porcelain [-L <start>,<end>] [-M] [-C] [<rev>] -- <path>`。
pub fn blame_argv(
    repo: impl AsRef<Path>,
    path: impl AsRef<Path>,
    options: &BlameOptions,
) -> Result<Vec<String>, BlameError> {
    options.validate()?;
    let repo = path_to_utf8(repo.as_ref(), "repo")?;
    let path = path_to_utf8(path.as_ref(), "path")?;
    if repo.is_empty() || repo.as_bytes().contains(&0) {
        return Err(BlameError::invalid_path(
            "repo path must be non-empty and must not contain NUL",
        ));
    }
    if path.is_empty() || path.as_bytes().contains(&0) {
        return Err(BlameError::invalid_path(
            "file path must be non-empty and must not contain NUL",
        ));
    }

    let mut argv = Vec::with_capacity(10);
    argv.push("-C".to_owned());
    argv.push(repo.to_owned());
    argv.push("blame".to_owned());
    argv.push("--line-porcelain".to_owned());
    if let Some((start, end)) = options.line_range {
        argv.push("-L".to_owned());
        argv.push(format!("{start},{end}"));
    }
    if options.detect_moves {
        argv.push("-M".to_owned());
    }
    if options.detect_copies {
        argv.push("-C".to_owned());
    }
    if let Some(rev) = &options.rev {
        argv.push(rev.clone());
    }
    argv.push("--".to_owned());
    argv.push(path.to_owned());
    Ok(argv)
}

fn path_to_utf8<'a>(path: &'a Path, label: &'static str) -> Result<&'a str, BlameError> {
    path.to_str().ok_or_else(|| {
        BlameError::new(
            BlameErrorKind::InvalidPath,
            "validate path",
            format!("{label} path is not valid UTF-8"),
        )
    })
}
