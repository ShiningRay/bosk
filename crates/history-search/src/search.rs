//! 执行层：启动 `git -C <repo> log ...` 子进程，流式解析 stdout，支持取消。
//!
//! # 并发模型
//! - stdout 由独立读取线程按 NUL 切分记录，经 `mpsc` 交给调用线程；
//!   调用线程逐条解析并调用 `on_hit`，不会一次载入全量输出（git 侧由
//!   `--max-count=<limit + 1>` 限流，进程内最多缓存 `limit + 1` 条）。
//! - stderr 由另一个读取线程排空并保留最多 64 KiB，供失败分类使用；
//!   两个管道始终被排空，子进程不会因管道写满而阻塞。
//! - 调用线程以 `poll_interval`（默认 10ms）轮询 `CancelToken` 与子进程状态；
//!   取消时通过 [`task_scheduler::kill_tree`] 终止整棵进程树并回收子进程
//!   （Unix 以 `process_group(0)` 组杀；Windows `taskkill /T /F`）。
//! - 取消不进入错误通道：返回 `Ok(SearchOutcome::Cancelled(..))`，已流式
//!   回调的命中数保留在 summary 中。

use std::io::Read;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use task_scheduler::{CancelToken, kill_tree};

use crate::error::{SearchError, SearchErrorKind};
use crate::query::{SearchQuery, search_argv};

/// 默认取消/子进程状态轮询间隔。
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// stderr 保留上限（错误消息/分类用）。
const STDERR_CAP_BYTES: usize = 64 * 1024;

/// `RECORD_FORMAT` 的字段分隔符（ASCII unit separator）。
const FIELD_SEP: u8 = 0x1f;

/// 流式回调返回的一条命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    /// 提交完整 OID（`%H`）。
    pub oid: String,
    /// 作者名（`%an`）。
    pub author: String,
    /// 作者邮箱（`%ae`）。
    pub email: String,
    /// 作者日期，严格 ISO 8601（`%aI`）。
    pub date: String,
    /// 提交标题（`%s`）。
    pub subject: String,
}

/// 一次搜索的最终摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchSummary {
    /// 实际回调给 `on_hit` 的条数（≤ `query.limit`）。
    pub total_returned: usize,
    /// 是否还有更多命中（通过 `--max-count=limit+1` 多取一条判定）。
    pub truncated: bool,
    /// 从调用开始到返回的总耗时（含取消清理/子进程回收）。
    pub duration: Duration,
}

/// 搜索结局：正常完成或取消。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchOutcome {
    /// 搜索正常结束（含空结果与空仓库）。
    Completed(SearchSummary),
    /// 被 [`CancelToken`] 取消；已回调的命中数在 summary 中。
    Cancelled(SearchSummary),
}

impl SearchOutcome {
    /// 结局对应的摘要。
    pub fn summary(&self) -> &SearchSummary {
        match self {
            SearchOutcome::Completed(summary) | SearchOutcome::Cancelled(summary) => summary,
        }
    }

    /// 是否因取消而结束。
    pub fn is_cancelled(&self) -> bool {
        matches!(self, SearchOutcome::Cancelled(_))
    }

    /// 取出摘要。
    pub fn into_summary(self) -> SearchSummary {
        match self {
            SearchOutcome::Completed(summary) | SearchOutcome::Cancelled(summary) => summary,
        }
    }
}

/// 收集式搜索的结果：命中的全部条目 + 结局摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectedSearch {
    /// 按输出顺序收集的命中（≤ `query.limit`）。
    pub hits: Vec<SearchHit>,
    /// 完成/取消结局与耗时。
    pub outcome: SearchOutcome,
}

/// 执行选项（默认 `git` + 10ms 轮询）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOptions {
    /// git 可执行文件（默认 `"git"`）。
    pub git_binary: String,
    /// 取消/子进程状态轮询间隔（默认 [`DEFAULT_POLL_INTERVAL`]）。
    pub poll_interval: Duration,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            git_binary: "git".to_owned(),
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }
}

impl SearchOptions {
    /// 默认执行选项（`git` + 10ms）。
    pub fn new() -> Self {
        Self::default()
    }
}

/// 执行一次历史搜索（默认选项），逐条回调命中。
///
/// 阻塞当前线程直到搜索完成或取消；调用方可在 `task_scheduler::Scheduler`
/// 工作线程或其他后台线程中调用。`cancel` 可在任意线程触发，触发后本函数
/// 会终止 git 子进程树、回收资源并返回 [`SearchOutcome::Cancelled`]。
///
/// # Errors
/// 查询非法、仓库无效、正则非法、git 缺失/失败或输出畸形时返回
/// [`SearchError`]（按 [`SearchErrorKind`] 分类）。
pub fn search_repo<F>(
    repo: impl AsRef<Path>,
    query: &SearchQuery,
    cancel: &CancelToken,
    on_hit: F,
) -> Result<SearchOutcome, SearchError>
where
    F: FnMut(SearchHit),
{
    search_repo_with(repo, query, &SearchOptions::default(), cancel, on_hit)
}

/// 带执行选项的 [`search_repo`]。
pub fn search_repo_with<F>(
    repo: impl AsRef<Path>,
    query: &SearchQuery,
    options: &SearchOptions,
    cancel: &CancelToken,
    mut on_hit: F,
) -> Result<SearchOutcome, SearchError>
where
    F: FnMut(SearchHit),
{
    let started = Instant::now();
    let argv = search_argv(query)?;
    if cancel.is_cancelled() {
        return Ok(SearchOutcome::Cancelled(SearchSummary {
            total_returned: 0,
            truncated: false,
            duration: started.elapsed(),
        }));
    }

    let mut command = Command::new(&options.git_binary);
    command
        .arg("-C")
        .arg(repo.as_ref())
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
            SearchErrorKind::GitNotFound
        } else {
            SearchErrorKind::SpawnFailed
        };
        SearchError::new(
            kind,
            "spawn git log",
            format!("{}: {err}", options.git_binary),
        )
    })?;
    let mut guard = ChildGuard::new(child);
    let (stdout, stderr) = {
        let child = guard.child_mut();
        let stdout = child.stdout.take().ok_or_else(|| {
            SearchError::new(
                SearchErrorKind::SpawnFailed,
                "spawn git log",
                "stdout pipe unavailable",
            )
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            SearchError::new(
                SearchErrorKind::SpawnFailed,
                "spawn git log",
                "stderr pipe unavailable",
            )
        })?;
        (stdout, stderr)
    };

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let stdout_thread = match thread::Builder::new()
        .name("history-search-stdout".to_owned())
        .spawn(move || read_stdout(stdout, tx))
    {
        Ok(handle) => handle,
        Err(err) => {
            // guard 的 Drop 会杀掉已 spawn 的子进程。
            return Err(SearchError::new(
                SearchErrorKind::SpawnFailed,
                "spawn stdout reader",
                err.to_string(),
            ));
        }
    };
    let stderr_capture = Arc::new(Mutex::new(String::new()));
    let stderr_thread = {
        let capture = Arc::clone(&stderr_capture);
        match thread::Builder::new()
            .name("history-search-stderr".to_owned())
            .spawn(move || read_stderr(stderr, capture))
        {
            Ok(handle) => handle,
            Err(err) => {
                guard.kill();
                let _ = stdout_thread.join();
                return Err(SearchError::new(
                    SearchErrorKind::SpawnFailed,
                    "spawn stderr reader",
                    err.to_string(),
                ));
            }
        }
    };

    let poll = if options.poll_interval.is_zero() {
        Duration::from_millis(1)
    } else {
        options.poll_interval
    };
    let mut run = SearchRun {
        limit: query.limit,
        poll,
        cancel,
        on_hit: &mut on_hit,
        total_returned: 0,
        truncated: false,
    };

    match run.run_loop(&mut guard, &rx) {
        Ok(LoopEnd::Cancelled) => {
            guard.kill();
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            Ok(SearchOutcome::Cancelled(SearchSummary {
                total_returned: run.total_returned,
                truncated: run.truncated,
                duration: started.elapsed(),
            }))
        }
        Ok(LoopEnd::Exited(status)) => {
            // 子进程已退出并回收；先收束读取线程，再排空通道里剩余记录。
            guard.disarm();
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            for record in rx {
                run.accept(&record)?;
            }
            let stderr_text = stderr_snapshot(&stderr_capture);
            if status.success() {
                Ok(SearchOutcome::Completed(SearchSummary {
                    total_returned: run.total_returned,
                    truncated: run.truncated,
                    duration: started.elapsed(),
                }))
            } else if is_empty_history(&stderr_text) && run.total_returned == 0 {
                // 空仓库（尚无提交）：有效仓库上的空结果，不是错误。
                Ok(SearchOutcome::Completed(SearchSummary {
                    total_returned: 0,
                    truncated: false,
                    duration: started.elapsed(),
                }))
            } else {
                let kind = classify_failure(&stderr_text);
                let detail = stderr_first_line(&stderr_text);
                let message = if detail.is_empty() {
                    format!("git log exited with {status}")
                } else {
                    format!("git log exited with {status}: {detail}")
                };
                Err(SearchError::with_stderr(
                    kind,
                    "git log",
                    message,
                    stderr_text,
                ))
            }
        }
        Err(err) => {
            guard.kill();
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            Err(err)
        }
    }
}

/// 收集式搜索（默认选项）：返回命中数组与结局摘要。
pub fn search_repo_collect(
    repo: impl AsRef<Path>,
    query: &SearchQuery,
    cancel: &CancelToken,
) -> Result<CollectedSearch, SearchError> {
    search_repo_collect_with(repo, query, &SearchOptions::default(), cancel)
}

/// 带执行选项的收集式搜索。
pub fn search_repo_collect_with(
    repo: impl AsRef<Path>,
    query: &SearchQuery,
    options: &SearchOptions,
    cancel: &CancelToken,
) -> Result<CollectedSearch, SearchError> {
    let mut hits = Vec::new();
    let outcome = search_repo_with(repo, query, options, cancel, |hit| hits.push(hit))?;
    Ok(CollectedSearch { hits, outcome })
}

/// 子进程守卫：未正常收尾时在 Drop 中终止整棵进程树（含回调 panic 场景）。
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

struct SearchRun<'a, F: FnMut(SearchHit)> {
    limit: usize,
    poll: Duration,
    cancel: &'a CancelToken,
    on_hit: &'a mut F,
    total_returned: usize,
    truncated: bool,
}

impl<F: FnMut(SearchHit)> SearchRun<'_, F> {
    fn accept(&mut self, record: &[u8]) -> Result<(), SearchError> {
        if record.is_empty() {
            return Ok(());
        }
        let hit = parse_hit(record)?;
        if self.total_returned < self.limit {
            (self.on_hit)(hit);
            self.total_returned += 1;
        } else {
            self.truncated = true;
        }
        Ok(())
    }

    fn run_loop(
        &mut self,
        guard: &mut ChildGuard,
        rx: &Receiver<Vec<u8>>,
    ) -> Result<LoopEnd, SearchError> {
        loop {
            if self.cancel.is_cancelled() {
                return Ok(LoopEnd::Cancelled);
            }
            match rx.recv_timeout(self.poll) {
                Ok(record) => self.accept(&record)?,
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(status) = guard.child_mut().try_wait().map_err(wait_error)? {
                        return Ok(LoopEnd::Exited(status));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    // stdout 已关闭（EOF）：继续等子进程退出，同时保持可取消。
                    loop {
                        if self.cancel.is_cancelled() {
                            return Ok(LoopEnd::Cancelled);
                        }
                        if let Some(status) = guard.child_mut().try_wait().map_err(wait_error)? {
                            return Ok(LoopEnd::Exited(status));
                        }
                        thread::sleep(self.poll);
                    }
                }
            }
        }
    }
}

fn wait_error(err: std::io::Error) -> SearchError {
    SearchError::new(SearchErrorKind::Io, "wait git log", err.to_string())
}

/// 读取 stdout，按 NUL 分隔记录并通过 channel 发送（不整段缓存输出）。
fn read_stdout(mut pipe: ChildStdout, tx: Sender<Vec<u8>>) {
    let mut buf = [0u8; 8 * 1024];
    let mut pending = Vec::new();
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut start = 0;
                for i in 0..n {
                    if buf[i] == 0 {
                        pending.extend_from_slice(&buf[start..i]);
                        if !pending.is_empty() && tx.send(std::mem::take(&mut pending)).is_err() {
                            return;
                        }
                        pending.clear();
                        start = i + 1;
                    }
                }
                if start < n {
                    pending.extend_from_slice(&buf[start..n]);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if !pending.is_empty() {
        let _ = tx.send(pending);
    }
}

/// 排空 stderr 并保留前 64 KiB（错误分类用）。
fn read_stderr(mut pipe: ChildStderr, capture: Arc<Mutex<String>>) {
    let mut buf = [0u8; 4 * 1024];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut guard = capture.lock().unwrap_or_else(|poison| poison.into_inner());
                let room = STDERR_CAP_BYTES.saturating_sub(guard.len());
                if room > 0 {
                    let take = n.min(room);
                    guard.push_str(&String::from_utf8_lossy(&buf[..take]));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn stderr_snapshot(capture: &Mutex<String>) -> String {
    capture
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

fn stderr_first_line(stderr: &str) -> &str {
    stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

fn parse_hit(record: &[u8]) -> Result<SearchHit, SearchError> {
    let mut fields = record.splitn(5, |byte| *byte == FIELD_SEP);
    let (Some(oid), Some(author), Some(email), Some(date), Some(subject)) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(SearchError::new(
            SearchErrorKind::MalformedOutput,
            "parse git log record",
            "expected 5 separator-delimited fields",
        ));
    };
    if oid.is_empty() {
        return Err(SearchError::new(
            SearchErrorKind::MalformedOutput,
            "parse git log record",
            "empty commit oid",
        ));
    }
    Ok(SearchHit {
        oid: decode(oid),
        author: decode(author),
        email: decode(email),
        date: decode(date),
        subject: decode(subject),
    })
}

fn decode(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 将 git 非零退出时的 stderr 归类。
///
/// 正则错误文案随平台/正则库不同：
/// - Linux/glibc：`fatal: invalid regex: Invalid regular expression`（-G）/
///   `fatal: command line, '[': Invalid regular expression`（--grep）；
/// - macOS/BSD：`fatal: command line, '[': brackets ([ ]) not balanced` /
///   `fatal: header, '[': ...`。
fn classify_failure(stderr: &str) -> SearchErrorKind {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("invalid regular expression")
        || lower.contains("invalid regex")
        || lower.contains("invalid regexp")
        || lower.contains("regex error")
        || lower.contains("regcomp")
        || lower.contains("unmatched [")
        || lower.contains("missing ]")
        || lower.contains("not balanced")
        || lower.contains("fatal: command line, '")
        || lower.contains("fatal: header, '")
        || lower.contains("regular expression too big")
        || lower.contains("invalid character class")
        || lower.contains("invalid collating")
        || lower.contains("invalid back reference")
        || lower.contains("invalid repetition")
        || lower.contains("trailing backslash")
        || lower.contains("premature {")
    {
        SearchErrorKind::InvalidRegex
    } else if lower.contains("not a git repository")
        || lower.contains("cannot change to")
        || lower.contains("not a working tree")
    {
        SearchErrorKind::NotARepository
    } else {
        SearchErrorKind::ProcessFailed
    }
}

/// git 在尚无提交的仓库上 `git log` 的报错是否表示“空历史”。
fn is_empty_history(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("does not have any commits yet") || lower.contains("bad default revision 'head'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_regex_errors_across_platforms() {
        for stderr in [
            "fatal: invalid regex: Invalid regular expression",
            "fatal: command line, '[': Invalid regular expression",
            "fatal: header, '[': Invalid regular expression",
            "fatal: command line, '[': brackets ([ ]) not balanced",
            "fatal: header, '[': parentheses ( ) not balanced",
            "fatal: command line, 'a\\': trailing backslash (\\)",
            "fatal: command line, 'x': regular expression too big",
        ] {
            assert_eq!(
                classify_failure(stderr),
                SearchErrorKind::InvalidRegex,
                "stderr={stderr:?}"
            );
        }
    }

    #[test]
    fn classifies_repository_and_process_failures() {
        for stderr in [
            "fatal: not a git repository (or any of the parent directories): .git",
            "fatal: cannot change to 'missing': No such file or directory",
            "fatal: not a working tree",
        ] {
            assert_eq!(
                classify_failure(stderr),
                SearchErrorKind::NotARepository,
                "stderr={stderr:?}"
            );
        }
        assert_eq!(
            classify_failure("error: Could not read deadbeef\nfatal: bad object HEAD"),
            SearchErrorKind::ProcessFailed
        );
    }

    #[test]
    fn detects_empty_history_messages() {
        assert!(is_empty_history(
            "fatal: your current branch 'main' does not have any commits yet"
        ));
        assert!(is_empty_history("fatal: bad default revision 'HEAD'"));
        assert!(!is_empty_history("fatal: not a git repository"));
    }
}
