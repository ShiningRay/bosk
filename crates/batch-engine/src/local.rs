//! 本地 git 命令执行器（非网络操作：precheck / status / stash / autostash）。
//!
//! 与 `git-engine::remote` 保持相同环境纪律：`GIT_TERMINAL_PROMPT=0`、
//! `GIT_EDITOR=:`、`GIT_OPTIONAL_LOCKS=0`，stdin 为 null，stdout/stderr
//! 由独立读线程排空；取消或超时时复用 `task_scheduler::kill_tree` 杀进程树。
//! 网络 fetch/pull/push 不走这里，统一走 `git_engine::remote::GitRemote`。

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use task_scheduler::{CancelToken, kill_tree};

/// 注入到本地 git 进程的运行参数。
#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalRunOptions<'a> {
    pub(crate) git_binary: &'a str,
    pub(crate) extra_config: &'a [(String, String)],
    pub(crate) timeout: Option<Duration>,
    pub(crate) cancel: &'a CancelToken,
}

/// 本地 git 命令结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalOutcome {
    Exited {
        success: bool,
        code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    Cancelled,
    TimedOut {
        timeout: Duration,
    },
    SpawnError(String),
}

/// 执行一条本地 git 命令（带 `-C repo` 与额外 `-c k=v` 配置）。
pub(crate) fn run_git_local(
    repo: &Path,
    args: &[&str],
    opts: &LocalRunOptions<'_>,
) -> LocalOutcome {
    if opts.cancel.is_cancelled() {
        return LocalOutcome::Cancelled;
    }
    let mut cmd = Command::new(opts.git_binary);
    for (key, value) in opts.extra_config {
        cmd.arg("-c").arg(format!("{key}={value}"));
    }
    cmd.arg("-C").arg(repo);
    cmd.args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", ":")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return LocalOutcome::SpawnError(format!("{}: {err}", opts.git_binary));
        }
    };
    let Some(mut stdout) = child.stdout.take() else {
        return LocalOutcome::SpawnError("git stdout pipe unavailable".into());
    };
    let Some(mut stderr) = child.stderr.take() else {
        return LocalOutcome::SpawnError("git stderr pipe unavailable".into());
    };
    let stdout_reader = thread::Builder::new()
        .name("batch-local-stdout".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            buf
        });
    let stderr_reader = thread::Builder::new()
        .name("batch-local-stderr".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        });
    let (Ok(stdout_reader), Ok(stderr_reader)) = (stdout_reader, stderr_reader) else {
        kill_tree(&mut child);
        return LocalOutcome::SpawnError("failed to spawn output reader threads".into());
    };

    let deadline = opts.timeout.map(|timeout| Instant::now() + timeout);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = stdout_reader.join().unwrap_or_default();
                let stderr = stderr_reader.join().unwrap_or_default();
                return LocalOutcome::Exited {
                    success: status.success(),
                    code: status.code(),
                    stdout: String::from_utf8_lossy(&stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                };
            }
            Ok(None) => {}
            Err(err) => {
                kill_tree(&mut child);
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return LocalOutcome::SpawnError(format!("wait failed: {err}"));
            }
        }
        if opts.cancel.is_cancelled() {
            kill_tree(&mut child);
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return LocalOutcome::Cancelled;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            kill_tree(&mut child);
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return LocalOutcome::TimedOut {
                timeout: opts.timeout.unwrap_or_default(),
            };
        }
        thread::sleep(Duration::from_millis(5));
    }
}
