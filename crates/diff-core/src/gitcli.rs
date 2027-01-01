//! git CLI 子进程执行器（docs/plan.md §6.2 写操作纪律）。
//!
//! 铁律：参数**数组**传递，绝不拼接 shell 字符串（防注入）；
//! `GIT_TERMINAL_PROMPT=0` 防止后台卡死；stdout/stderr 全量捕获。

use std::path::Path;
use std::process::{Command, Stdio};

/// git 子进程执行错误。
#[derive(Debug)]
pub enum GitError {
    /// 进程未能启动（找不到 git 等）。
    Spawn(std::io::Error),
    /// git 以非零码退出；携带 stderr 文本。
    Failed { args: String, stderr: String },
    /// stdout 不是合法 UTF-8。
    NonUtf8,
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitError::Spawn(e) => write!(f, "failed to spawn git: {e}"),
            GitError::Failed { args, stderr } => {
                write!(f, "git {args} failed:\n{stderr}")
            }
            GitError::NonUtf8 => write!(f, "git stdout is not valid UTF-8"),
        }
    }
}

impl std::error::Error for GitError {}

/// 在 `repo` 里运行 git（无 stdin），返回 stdout 文本。
pub fn git_text(repo: &Path, args: &[&str]) -> Result<String, GitError> {
    let out = git_raw(repo, args, None)?;
    String::from_utf8(out).map_err(|_| GitError::NonUtf8)
}

/// 在 `repo` 里运行 git（无 stdin），返回原始 stdout 字节。
pub fn git_bytes(repo: &Path, args: &[&str]) -> Result<Vec<u8>, GitError> {
    git_raw(repo, args, None)
}

/// 在 `repo` 里运行 git，经 stdin 喂 `input`，返回 stdout 文本。
pub fn git_text_with_stdin(repo: &Path, args: &[&str], input: &[u8]) -> Result<String, GitError> {
    let out = git_raw(repo, args, Some(input))?;
    String::from_utf8(out).map_err(|_| GitError::NonUtf8)
}

/// 核心实现：spawn git 子进程（参数数组 + 可选 stdin）。
fn git_raw(repo: &Path, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, GitError> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo)
        // 后台执行绝不等待终端提示（plan §8 R5）。
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for a in args {
        cmd.arg(a);
    }
    let mut child = cmd.spawn().map_err(GitError::Spawn)?;
    if let Some(data) = input {
        use std::io::Write as _;
        if let Some(mut stdin) = child.stdin.take() {
            // 子进程 stdin 管道容量足以容纳我们的 patch；关闭写端以交付 EOF。
            // 注意：patch 超过管道容量（64 KiB）时 write_all 需要子进程边读边
            // 消费——git apply 正是流式读取 stdin，死锁风险不存在。
            stdin
                .write_all(data)
                .map_err(GitError::Spawn)?;
            drop(stdin);
        }
    }
    let output = child.wait_with_output().map_err(GitError::Spawn)?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(GitError::Failed {
            args: format!("git {}", args.join(" ")),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}
