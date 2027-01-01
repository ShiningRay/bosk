//! git CLI 子进程薄封装：参数数组传递（绝不拼 shell），捕获原始字节。

use std::path::Path;
use std::process::{Command, Stdio};

use crate::error::ConflictError;

pub(crate) struct RawGitOutput {
    pub(crate) success: bool,
    pub(crate) code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

pub(crate) fn argv_strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_string()).collect()
}

pub(crate) fn run_git_raw(
    repo: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> Result<RawGitOutput, ConflictError> {
    let argv = argv_strings(args);
    let mut command = Command::new("git");
    command
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.args(args);
    let output = command
        .output()
        .map_err(|source| ConflictError::Spawn { argv, source })?;
    Ok(RawGitOutput {
        success: output.status.success(),
        code: output.status.code(),
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

pub(crate) fn git_failure(repo: &Path, args: &[&str], raw: RawGitOutput) -> ConflictError {
    let stderr = String::from_utf8_lossy(&raw.stderr).into_owned();
    if stderr.to_ascii_lowercase().contains("not a git repository") {
        return ConflictError::NotARepository {
            repo: repo.to_path_buf(),
        };
    }
    ConflictError::Git {
        argv: argv_strings(args),
        code: raw.code,
        stdout: String::from_utf8_lossy(&raw.stdout).into_owned(),
        stderr,
    }
}

pub(crate) fn run_git_checked(
    repo: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> Result<RawGitOutput, ConflictError> {
    let raw = run_git_raw(repo, args, extra_env)?;
    if raw.success {
        Ok(raw)
    } else {
        Err(git_failure(repo, args, raw))
    }
}
