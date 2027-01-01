//! 带取消的子进程辅助（issue #14：取消时 kill 进程树）。
//!
//! [`run_cancelable`] 轮询「子进程退出 / 取消信号」，取消时终止**整棵进程树**：
//! - Unix：spawn 时以 [`process_group(0)`](std::os::unix::process::CommandExt::process_group)
//!   让直接子进程成为新进程组组长（孙进程默认继承该组）；取消时对整组发 SIGKILL
//!   （借助系统 `kill` 工具 `-9 -<pgid>`，零 libc 依赖）；
//! - Windows：`taskkill /PID <pid> /T /F`；
//! - 两条路径都以 `child.kill()` + `wait()` 兜底（回收子进程，不留僵尸）。
//!
//! # stdio 提示（文档化模式）
//! 若使用 `Stdio::piped()` 而不排空，子进程可能因管道写满而阻塞，取消也会正常工作，
//! 但进程会滞留到 kill 为止。对大输出请：`Stdio::null()` / 继承，或自行派生读取线程
//! 排空管道（bosk 的 git CLI 封装即后者模式），不要在任务线程里同步 `read_to_end`。
//!
//! 取消延迟 ≈ `poll_interval`（默认 10ms）+ 进程终止开销；对交互路径可调小 interval。

use std::io;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

use crate::cancel::CancelToken;

/// 默认取消轮询间隔。
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 子进程结局。
#[derive(Debug)]
pub enum SubprocessOutcome {
    /// 自行退出。
    Exited(ExitStatus),
    /// 被取消（`pid`：子进程 PID，已 spawn 时为 `Some`；spawn 前就取消则为 `None`）。
    Cancelled {
        /// 子进程 PID（未 spawn 则为 `None`）。
        pid: Option<u32>,
    },
}

/// 运行 `command`，取消时终止其进程树（默认 10ms 轮询间隔）。
///
/// 注意 stdio：若使用 `Stdio::piped()` 而不排空，子进程可能因管道写满而阻塞——
/// 请用 `Stdio::null()` / 继承，或自行派生读取线程排空管道（见模块文档）。
pub fn run_cancelable(token: &CancelToken, command: &mut Command) -> io::Result<SubprocessOutcome> {
    run_cancelable_with_interval(token, command, DEFAULT_POLL_INTERVAL)
}

/// 同 [`run_cancelable`]，但显式指定取消轮询间隔。
pub fn run_cancelable_with_interval(
    token: &CancelToken,
    command: &mut Command,
    poll_interval: Duration,
) -> io::Result<SubprocessOutcome> {
    if token.is_cancelled() {
        return Ok(SubprocessOutcome::Cancelled { pid: None });
    }
    prepare_command(command);
    let mut child = command.spawn()?;
    let pid = child.id();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(SubprocessOutcome::Exited(status));
        }
        if token.is_cancelled() {
            kill_tree(&mut child);
            return Ok(SubprocessOutcome::Cancelled { pid: Some(pid) });
        }
        thread::sleep(poll_interval);
    }
}

/// 终止 `child` 及其整棵进程树，并回收直接子进程（幂等、失败降级）。
///
/// - Unix：`kill -9 -<pgid>`（子进程为组长，见 [`run_cancelable`]）；
/// - Windows：`taskkill /PID <pid> /T /F`；
/// - 均以 `child.kill()` + `wait()` 兜底。
pub fn kill_tree(child: &mut Child) {
    let pid = child.id().to_string();
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .arg("-9")
            .arg(format!("-{pid}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid, "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
fn prepare_command(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // 直接子进程成为新进程组组长：组 kill 才能带走它派生的孙进程。
    command.process_group(0);
}

#[cfg(not(unix))]
fn prepare_command(_command: &mut Command) {}
