//! 执行层：启动 `git -C <repo> -c core.quotepath=false log ...`，流式解析 stdout，
//! 支持取消与条数上限。
//!
//! # 内存模型
//! - stdout 读取线程按 LF 切行，经有界 `sync_channel`（容量
//!   [`STREAM_QUEUE_CAPACITY`] 行）交给调用线程；队列满时读取线程阻塞，形成
//!   背压，不整段缓存 git 输出。
//! - 单行上限 [`MAX_LINE_BYTES`]（16 MiB）；超长行返回 `MalformedOutput`，
//!   避免无换行大块输出撑爆内存。
//! - stderr 由独立线程排空，最多保留 64 KiB 用于错误分类。
//! - git 侧以 `--max-count=<limit + 1>` 限制输出条数；解析器最多保存
//!   `limit + 1` 条提交，最终截断为 `limit` 条并置 `truncated`。
//! - 取消时 [`task_scheduler::kill_tree`] 终止整棵 git 进程树（Unix 进程组 /
//!   Windows `taskkill /T /F`），先丢弃接收端解除有界队列阻塞，再 join 读取
//!   线程并回收子进程。

use std::io::Read;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use task_scheduler::{CancelToken, kill_tree};

use crate::error::{FileHistoryError, FileHistoryErrorKind, classify_stderr};
use crate::model::FileHistoryResult;
use crate::options::{FileHistoryExecOptions, FileHistoryOptions, file_history_argv};
use crate::parser::LogParser;

/// 有界行队列容量（行数）。
pub(crate) const STREAM_QUEUE_CAPACITY: usize = 256;

/// 单行最大字节数（16 MiB）；超过后以 `MalformedOutput` 终止。
pub(crate) const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// stderr 保留上限（错误消息/分类用）。
const STDERR_CAP_BYTES: usize = 64 * 1024;

/// 查询单个文件的历史（默认执行选项、不可取消）。
///
/// 需要取消或自定义 git 可执行文件时使用 [`file_history_cancellable`] /
/// [`file_history_with`]。
pub fn file_history(
    repo: impl AsRef<Path>,
    path: impl AsRef<Path>,
    options: &FileHistoryOptions,
) -> Result<FileHistoryResult, FileHistoryError> {
    let cancel = CancelToken::new();
    file_history_with(
        repo,
        path,
        options,
        &FileHistoryExecOptions::default(),
        &cancel,
    )
}

/// 使用默认执行选项、可被 `cancel` 取消的 [`file_history`]。
pub fn file_history_cancellable(
    repo: impl AsRef<Path>,
    path: impl AsRef<Path>,
    options: &FileHistoryOptions,
    cancel: &CancelToken,
) -> Result<FileHistoryResult, FileHistoryError> {
    file_history_with(
        repo,
        path,
        options,
        &FileHistoryExecOptions::default(),
        cancel,
    )
}

/// 带执行选项与取消令牌的文件历史查询。
///
/// 取消时返回 [`FileHistoryErrorKind::Cancelled`]；预先取消的令牌不会 spawn
/// 子进程。路径在选定历史中没有任何提交时返回
/// [`FileHistoryErrorKind::PathNotFound`]。
pub fn file_history_with(
    repo: impl AsRef<Path>,
    path: impl AsRef<Path>,
    options: &FileHistoryOptions,
    exec: &FileHistoryExecOptions,
    cancel: &CancelToken,
) -> Result<FileHistoryResult, FileHistoryError> {
    let argv = file_history_argv(repo, path, options)?;
    let path_display = argv.last().cloned().unwrap_or_default();
    if cancel.is_cancelled() {
        return Err(FileHistoryError::cancelled());
    }

    let mut command = Command::new(&exec.git_binary);
    command
        .args(&argv)
        // 只读查询：禁用终端提示与可选锁，固定英文 stderr 便于分类。
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 直接子进程成为新进程组组长：取消时组杀才能带走 git 派生的孙进程。
        command.process_group(0);
    }

    let child = command.spawn().map_err(|err| {
        let kind = if err.kind() == std::io::ErrorKind::NotFound {
            FileHistoryErrorKind::GitNotFound
        } else {
            FileHistoryErrorKind::SpawnFailed
        };
        FileHistoryError::new(kind, "spawn git log", format!("{}: {err}", exec.git_binary))
    })?;
    let mut guard = ChildGuard::new(child);
    let (stdout, stderr) = {
        let child = guard.child_mut();
        let stdout = child.stdout.take().ok_or_else(|| {
            FileHistoryError::new(
                FileHistoryErrorKind::SpawnFailed,
                "spawn git log",
                "stdout pipe unavailable",
            )
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            FileHistoryError::new(
                FileHistoryErrorKind::SpawnFailed,
                "spawn git log",
                "stderr pipe unavailable",
            )
        })?;
        (stdout, stderr)
    };

    let (tx, rx) = mpsc::sync_channel::<StreamItem>(STREAM_QUEUE_CAPACITY);
    let stdout_thread = match thread::Builder::new()
        .name("file-history-stdout".to_owned())
        .spawn(move || read_stdout(stdout, tx))
    {
        Ok(handle) => handle,
        // guard 的 Drop 会杀掉已 spawn 的子进程。
        Err(err) => {
            return Err(FileHistoryError::new(
                FileHistoryErrorKind::SpawnFailed,
                "spawn stdout reader",
                err.to_string(),
            ));
        }
    };
    let stderr_capture = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_thread = {
        let capture = Arc::clone(&stderr_capture);
        match thread::Builder::new()
            .name("file-history-stderr".to_owned())
            .spawn(move || read_stderr(stderr, capture))
        {
            Ok(handle) => handle,
            Err(err) => {
                guard.kill();
                drop(rx);
                let _ = stdout_thread.join();
                return Err(FileHistoryError::new(
                    FileHistoryErrorKind::SpawnFailed,
                    "spawn stderr reader",
                    err.to_string(),
                ));
            }
        }
    };

    let poll = if exec.poll_interval.is_zero() {
        Duration::from_millis(1)
    } else {
        exec.poll_interval
    };
    let mut parser = LogParser::new();
    match run_loop(&mut guard, &rx, &mut parser, cancel, poll) {
        Ok(LoopEnd::Cancelled) => {
            guard.kill();
            // 丢弃接收端，解除读取线程在有界队列满时的阻塞，再 join。
            drop(rx);
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            Err(FileHistoryError::cancelled())
        }
        Ok(LoopEnd::Exited(status)) => {
            guard.disarm();
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            let stderr_text = stderr_snapshot(&stderr_capture);
            if status.success() {
                let mut commits = parser.finish()?;
                let truncated = match options.limit {
                    Some(limit) if commits.len() > limit => {
                        commits.truncate(limit);
                        true
                    }
                    _ => false,
                };
                if commits.is_empty() {
                    return Err(FileHistoryError::path_not_found(&path_display));
                }
                Ok(FileHistoryResult { commits, truncated })
            } else {
                let kind = classify_stderr(&stderr_text);
                let detail = stderr_first_line(&stderr_text);
                let message = if detail.is_empty() {
                    format!("git log exited with {status}")
                } else {
                    format!("git log exited with {status}: {detail}")
                };
                Err(FileHistoryError::with_stderr(
                    kind,
                    "git log",
                    message,
                    stderr_text,
                ))
            }
        }
        Err(err) => {
            guard.kill();
            drop(rx);
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            Err(err)
        }
    }
}

/// 子进程守卫：未正常收尾时在 Drop 中终止整棵进程树（含解析错误场景）。
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("child present")
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            kill_tree(&mut child);
        }
    }

    /// 子进程已自然退出并回收：解除守卫，避免 Drop 再对已退出 PID 发 kill。
    fn disarm(&mut self) {
        self.child = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

enum LoopEnd {
    Exited(ExitStatus),
    Cancelled,
}

enum StreamItem {
    Line(Vec<u8>),
    LineTooLong,
}

fn run_loop(
    guard: &mut ChildGuard,
    rx: &Receiver<StreamItem>,
    parser: &mut LogParser,
    cancel: &CancelToken,
    poll: Duration,
) -> Result<LoopEnd, FileHistoryError> {
    loop {
        if cancel.is_cancelled() {
            return Ok(LoopEnd::Cancelled);
        }
        match rx.recv_timeout(poll) {
            Ok(StreamItem::Line(line)) => parser.feed_line(&line)?,
            Ok(StreamItem::LineTooLong) => {
                return Err(FileHistoryError::new(
                    FileHistoryErrorKind::MalformedOutput,
                    "parse git log output",
                    format!("line exceeds maximum supported size of {MAX_LINE_BYTES} bytes"),
                ));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // stdout 已关闭：等待子进程退出并回收，同时保持可取消。
                loop {
                    if cancel.is_cancelled() {
                        return Ok(LoopEnd::Cancelled);
                    }
                    if let Some(status) = guard.child_mut().try_wait().map_err(wait_error)? {
                        return Ok(LoopEnd::Exited(status));
                    }
                    thread::sleep(poll);
                }
            }
        }
    }
}

fn wait_error(err: std::io::Error) -> FileHistoryError {
    FileHistoryError::new(FileHistoryErrorKind::Io, "wait git log", err.to_string())
}

/// 读取 stdout，按 LF 切行并通过有界队列发送（不整段缓存输出）。
fn read_stdout(mut pipe: ChildStdout, tx: SyncSender<StreamItem>) {
    let mut buf = [0u8; 16 * 1024];
    let mut pending = Vec::new();
    let mut too_long = false;
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut start = 0;
                for i in 0..n {
                    if buf[i] != b'\n' {
                        continue;
                    }
                    if too_long {
                        if tx.send(StreamItem::LineTooLong).is_err() {
                            return;
                        }
                        too_long = false;
                    } else {
                        let segment = i - start;
                        if pending.len() + segment > MAX_LINE_BYTES {
                            pending.clear();
                            if tx.send(StreamItem::LineTooLong).is_err() {
                                return;
                            }
                        } else {
                            pending.extend_from_slice(&buf[start..i]);
                            let line = std::mem::take(&mut pending);
                            if tx.send(StreamItem::Line(line)).is_err() {
                                return;
                            }
                        }
                    }
                    start = i + 1;
                }
                if start < n && !too_long {
                    let segment = n - start;
                    if pending.len() + segment > MAX_LINE_BYTES {
                        pending.clear();
                        too_long = true;
                    } else {
                        pending.extend_from_slice(&buf[start..n]);
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if too_long {
        let _ = tx.send(StreamItem::LineTooLong);
    } else if !pending.is_empty() {
        let _ = tx.send(StreamItem::Line(pending));
    }
}

/// 排空 stderr 并保留前 64 KiB（错误分类用）。
fn read_stderr(mut pipe: ChildStderr, capture: Arc<Mutex<Vec<u8>>>) {
    let mut buf = [0u8; 4 * 1024];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut guard = capture.lock().unwrap_or_else(|poison| poison.into_inner());
                let room = STDERR_CAP_BYTES.saturating_sub(guard.len());
                if room > 0 {
                    let take = n.min(room);
                    guard.extend_from_slice(&buf[..take]);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn stderr_snapshot(capture: &Mutex<Vec<u8>>) -> String {
    capture
        .lock()
        .map(|guard| String::from_utf8_lossy(&guard).into_owned())
        .unwrap_or_default()
}

fn stderr_first_line(stderr: &str) -> &str {
    stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_poll_interval_is_ten_millis() {
        use crate::options::DEFAULT_POLL_INTERVAL;

        assert_eq!(DEFAULT_POLL_INTERVAL, Duration::from_millis(10));
        assert_eq!(
            FileHistoryExecOptions::default().poll_interval,
            DEFAULT_POLL_INTERVAL
        );
    }
}
