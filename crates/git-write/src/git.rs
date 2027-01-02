//! git 子进程执行、临时文件、trace2 钩子检测与失败分类（零第三方依赖）。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use git_engine::{WriteError, WriteErrorKind};
use signing::{SigningFailureKind, classify_signing_failure};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn unique_path(dir: &Path, tag: &str, suffix: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    dir.join(format!(
        "bosk-{tag}-{}-{id}-{nanos}{suffix}",
        std::process::id()
    ))
}

/// 临时提交消息文件；Drop 时删除（成功或失败都不遗留）。
pub(crate) struct TempMessageFile {
    path: PathBuf,
}

impl TempMessageFile {
    /// 把 `message` 原样写入新建的唯一文件（`create_new`，Unix 权限 0600）。
    pub(crate) fn write(dir: &Path, message: &str) -> Result<Self, WriteError> {
        fs::create_dir_all(dir).map_err(|error| temp_file_error(dir, &error))?;
        let mut last_error: Option<io::Error> = None;
        for _ in 0..16 {
            let path = unique_path(dir, "commit-message", ".txt");
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(mut file) => {
                    let guard = Self { path };
                    if let Err(error) = file
                        .write_all(message.as_bytes())
                        .and_then(|()| file.flush())
                    {
                        return Err(temp_file_error(&guard.path, &error));
                    }
                    return Ok(guard);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    last_error = Some(error);
                }
                Err(error) => return Err(temp_file_error(&path, &error)),
            }
        }
        Err(temp_file_error(
            dir,
            &last_error.unwrap_or_else(|| io::Error::other("could not allocate unique temp file")),
        ))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempMessageFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn temp_file_error(path: &Path, error: &io::Error) -> WriteError {
    WriteError {
        kind: WriteErrorKind::Other,
        context: "commit temp file",
        message: format!(
            "failed to write temp message file under {}: {error}",
            path.display()
        ),
        lock_conflict: false,
        hook_rejected: None,
        exit_code: None,
        stderr: String::new(),
    }
}

/// git trace2 event 记录文件（用于精确检测钩子是否运行及其退出码）。
/// 目录不可创建时退化为无 trace（仍可凭 stderr 文本兜底）。
pub(crate) struct TraceRecorder {
    path: Option<PathBuf>,
}

impl TraceRecorder {
    pub(crate) fn new(dir: &Path) -> Self {
        if fs::create_dir_all(dir).is_err() {
            return Self { path: None };
        }
        Self {
            path: Some(unique_path(dir, "trace2", ".json")),
        }
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub(crate) fn read(&self) -> String {
        match &self.path {
            Some(path) => fs::read(path)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default(),
            None => String::new(),
        }
    }
}

impl Drop for TraceRecorder {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = fs::remove_file(path);
        }
    }
}

/// 执行 argv（`argv[0] == "git"`），返回 `(stdout, stderr, exit_code, success)`。
///
/// 子进程环境固定：
/// - `GIT_TERMINAL_PROMPT=0`：不等待终端凭据输入；
/// - `GIT_EDITOR=true`、`GIT_SEQUENCE_EDITOR=true`：兜底禁止编辑器阻塞；
/// - `GIT_TRACE2_EVENT=<temp>`：记录 hook 子进程启动/退出码（按需）。
pub(crate) fn run_git_with_trace(
    argv: &[String],
    trace_path: Option<&Path>,
) -> io::Result<(String, String, Option<i32>, bool)> {
    run_git_with_env(argv, &[], trace_path)
}

/// 执行 argv（`argv[0] == "git"`），允许调用方覆盖默认子进程环境变量。
///
/// 默认环境与 [`run_git_with_trace`] 相同（`GIT_TERMINAL_PROMPT=0`、
/// `GIT_EDITOR=true`、`GIT_SEQUENCE_EDITOR=true`）；`extra_env` 中同名变量
/// （Windows 下大小写不敏感）覆盖默认值，用于交互式 rebase 的自定义
/// `GIT_SEQUENCE_EDITOR` / `GIT_EDITOR` 与其状态文件路径。
pub(crate) fn run_git_with_env(
    argv: &[String],
    extra_env: &[(String, String)],
    trace_path: Option<&Path>,
) -> io::Result<(String, String, Option<i32>, bool)> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_EDITOR", "true"),
        ("GIT_SEQUENCE_EDITOR", "true"),
    ] {
        if !extra_env
            .iter()
            .any(|(extra_key, _)| extra_key.eq_ignore_ascii_case(key))
        {
            command.env(key, value);
        }
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    if let Some(path) = trace_path {
        command.env("GIT_TRACE2_EVENT", path);
    }
    let output = command.output()?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((
        stdout,
        stderr,
        output.status.code(),
        output.status.success(),
    ))
}

/// 只读 git 命令的完整结果（保留 exit code 与 stderr，供分支预检区分
/// spawn 失败与 git 拒绝）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitCapture {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) exit_code: Option<i32>,
    pub(crate) success: bool,
}

/// 写命令执行结果（stdout / stderr / exit code / success）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WriteCommandOutput {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) exit_code: Option<i32>,
    pub(crate) success: bool,
}

/// `git -C <repo> <subcommand>` argv 前缀（stash / tag 写路径共用）。
pub(crate) fn base_argv(repo: &Path, subcommand: &str) -> Vec<String> {
    vec![
        "git".to_owned(),
        "-C".to_owned(),
        repo.to_string_lossy().into_owned(),
        subcommand.to_owned(),
    ]
}

/// 执行写命令（argv 数组），固定 `GIT_TERMINAL_PROMPT=0`、`GIT_EDITOR=true`、
/// `GIT_SEQUENCE_EDITOR=true`。
pub(crate) fn run_write_command(argv: &[String]) -> io::Result<WriteCommandOutput> {
    let (stdout, stderr, exit_code, success) = run_git_with_trace(argv, None)?;
    Ok(WriteCommandOutput {
        stdout,
        stderr,
        exit_code,
        success,
    })
}

/// 执行 `git -C <repo> <args...>`（argv 数组），用于只读预检。
pub(crate) fn run_git_in(repo: &Path, args: &[&str]) -> io::Result<GitCapture> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_SEQUENCE_EDITOR", "true")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = command.output()?;
    Ok(GitCapture {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        exit_code: output.status.code(),
        success: output.status.success(),
    })
}

fn run_git_read_only(repo: &Path, args: &[&str]) -> io::Result<String> {
    let output = run_git_in(repo, args)?;
    if !output.success {
        return Err(io::Error::other(format!(
            "git {} failed (exit {:?}): {}",
            args.join(" "),
            output.exit_code,
            output.stderr.trim()
        )));
    }
    Ok(output.stdout)
}

/// 读取新 HEAD 的完整 oid（`git rev-parse --verify HEAD`）。
pub(crate) fn read_head_oid(repo: &Path) -> io::Result<String> {
    let text = run_git_read_only(repo, &["rev-parse", "--verify", "HEAD"])?;
    Ok(text.trim().to_owned())
}

/// 读取 git 实际写入的最终提交消息（`git cat-file commit HEAD` 的正文部分）。
pub(crate) fn read_head_message(repo: &Path) -> io::Result<String> {
    let raw = run_git_read_only(repo, &["cat-file", "commit", "HEAD"])?;
    Ok(message_from_commit_object(&raw).to_owned())
}

/// 从 `git cat-file commit` 输出提取消息：首个空行（`\n\n`）之后全部字节。
pub(crate) fn message_from_commit_object(raw: &str) -> &str {
    raw.find("\n\n")
        .map(|index| &raw[index + 2..])
        .unwrap_or(raw)
}

/// 合并 stdout / stderr 作为钩子输出（不丢任何一路）。
pub(crate) fn combine_output(stdout: &str, stderr: &str) -> String {
    if stdout.is_empty() {
        return stderr.to_owned();
    }
    if stderr.is_empty() {
        return stdout.to_owned();
    }
    let mut combined = String::with_capacity(stdout.len() + stderr.len() + 1);
    combined.push_str(stdout);
    if !stdout.ends_with('\n') {
        combined.push('\n');
    }
    combined.push_str(stderr);
    combined
}

/// 解析 GIT_TRACE2_EVENT 文本，返回退出码非零的钩子 `(hook_name, code)`。
pub(crate) fn parse_failed_hooks(trace_text: &str) -> Vec<(String, i64)> {
    use std::collections::HashMap;
    let mut names: HashMap<i64, String> = HashMap::new();
    let mut failed: Vec<(String, i64)> = Vec::new();
    for line in trace_text.lines() {
        if line.contains("\"event\":\"child_start\"")
            && line.contains("\"child_class\":\"hook\"")
            && let (Some(child_id), Some(name)) = (
                json_i64_field(line, "child_id"),
                json_string_field(line, "hook_name"),
            )
        {
            names.insert(child_id, name.to_owned());
        } else if line.contains("\"event\":\"child_exit\"")
            && let (Some(child_id), Some(code)) = (
                json_i64_field(line, "child_id"),
                json_i64_field(line, "code"),
            )
            && code != 0
            && let Some(name) = names.get(&child_id)
        {
            failed.push((name.clone(), code));
        }
    }
    failed
}

fn json_string_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn json_i64_field(line: &str, key: &str) -> Option<i64> {
    let needle = format!("\"{key}\":");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// 兜底文本识别（trace2 不可用时的通用 git 钩子失败提示）。
pub(crate) fn looks_like_hook_failure(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "hook exited with code",
        "hook failed",
        "hook declined",
        "commit-msg hook",
        "pre-commit hook",
        "prepare-commit-msg hook",
        "post-commit hook",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// 非钩子失败映射到 [`WriteErrorKind`]（LockConflict / Precondition / Other）。
pub(crate) fn classify_commit_failure(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> WriteError {
    let combined = format!("{stderr}\n{stdout}");
    let combined_lower = combined.to_ascii_lowercase();
    let summary = first_nonempty_line(stderr)
        .or_else(|| first_nonempty_line(stdout))
        .unwrap_or("no output");
    if is_lock_conflict(&combined_lower) {
        let lock_path = extract_lock_path(stdout, stderr);
        let hint = lock_conflict_hint(lock_path.as_deref());
        return WriteError {
            kind: WriteErrorKind::LockConflict,
            context: "commit",
            message: format!(
                "git commit failed{}: {summary}{hint}",
                exit_code
                    .map(|code| format!(" (exit {code})"))
                    .unwrap_or_default()
            ),
            lock_conflict: true,
            hook_rejected: None,
            exit_code,
            stderr: stderr.to_owned(),
        };
    }
    if let Some(signing_kind) = classify_signing_failure(&format!("{stderr}\n{stdout}")) {
        return signing_write_error("commit signing", exit_code, stderr, signing_kind);
    }
    let permission = is_permission_failure(&combined_lower);
    let message = format!(
        "git commit failed{}: {}{}",
        exit_code
            .map(|code| format!(" (exit {code})"))
            .unwrap_or_default(),
        summary,
        if permission { permission_hint() } else { "" }
    );
    let kind = if permission {
        WriteErrorKind::Other
    } else if is_precondition(&combined_lower) {
        WriteErrorKind::Precondition
    } else {
        WriteErrorKind::Other
    };
    WriteError {
        kind,
        context: "commit",
        message,
        lock_conflict: false,
        hook_rejected: None,
        exit_code,
        stderr: stderr.to_owned(),
    }
}

/// 签名失败到 [`WriteError`] 的清晰错误（带分类与修复提示）。
pub(crate) fn signing_write_error(
    context: &'static str,
    exit_code: Option<i32>,
    stderr: &str,
    signing_kind: SigningFailureKind,
) -> WriteError {
    let summary = first_nonempty_line(stderr).unwrap_or("no output");
    let kind = match signing_kind {
        SigningFailureKind::ToolMissing => WriteErrorKind::Spawn,
        SigningFailureKind::NoSigningKey | SigningFailureKind::KeyExpired => {
            WriteErrorKind::Precondition
        }
        SigningFailureKind::PinentryCancelled | SigningFailureKind::Other => WriteErrorKind::Other,
    };
    WriteError {
        kind,
        context,
        message: format!(
            "git {context} failed{}: {summary}; {}; no unsigned fallback is attempted",
            exit_code
                .map(|code| format!(" (exit {code})"))
                .unwrap_or_default(),
            signing_kind.hint()
        ),
        lock_conflict: false,
        hook_rejected: None,
        exit_code,
        stderr: stderr.to_owned(),
    }
}

pub(crate) fn first_nonempty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

pub(crate) fn is_lock_conflict(lower: &str) -> bool {
    if is_permission_failure(lower)
        && !lower.contains("file exists")
        && !lower.contains("already exists")
    {
        return false;
    }
    lower.contains("index.lock")
        || lower.contains("head.lock")
        || (lower.contains("unable to create") && lower.contains(".lock"))
        || lower.contains("another git process seems to be running")
}

/// 权限拒绝 / 只读仓库（不是锁冲突，重试无意义）。
pub(crate) fn is_permission_failure(lower: &str) -> bool {
    [
        "permission denied",
        "access is denied",
        "operation not permitted",
        "read-only file system",
        "readonly database",
        "read-only database",
        "is read-only",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// 权限失败时的恢复提示（追加到错误消息）。
pub(crate) fn permission_hint() -> &'static str {
    "; permission denied or read-only repository: git-write made no changes to index/HEAD/worktree. Restore write permission (or clear the read-only attribute/ACL) on the repository .git directory/index, then retry."
}

/// 从 git 输出中提取锁文件路径（`Unable to create '<path>': File exists` 等）。
pub(crate) fn extract_lock_path(stdout: &str, stderr: &str) -> Option<String> {
    let combined = format!("{stderr}\n{stdout}");
    for line in combined.lines() {
        for marker in ["Unable to create '", "unable to create '"] {
            if let Some(start) = line.find(marker) {
                let rest = &line[start + marker.len()..];
                if let Some(end) = rest.find('\'') {
                    let raw = &rest[..end];
                    if !raw.is_empty() {
                        return Some(normalize_display_path_str(raw));
                    }
                }
            }
        }
    }
    for line in combined.lines() {
        for token in line.split_whitespace() {
            let cleaned = token
                .trim_matches(|ch: char| matches!(ch, '\'' | '"' | ':' | ',' | ';' | '(' | ')'));
            if cleaned.ends_with(".lock") && cleaned.len() > ".lock".len() {
                return Some(normalize_display_path_str(cleaned));
            }
        }
    }
    None
}

/// 锁冲突恢复提示（含路径时带出路径；默认绝不自动删除锁）。
pub(crate) fn lock_conflict_hint(lock_path: Option<&str>) -> String {
    let location = lock_path
        .map(|path| format!("lock file: {path}; "))
        .unwrap_or_default();
    format!(
        "; {location}another git process may be using this repository (running git command, IDE/GUI, watcher or background fetch) or a stale lock was left behind. Wait for active git operations to finish, confirm no git process is using the repository, then manually remove the stale lock file if needed; git-write never deletes locks automatically."
    )
}

/// 把路径字符串统一为当前平台的原生分隔符（Windows 将 `/` 转为 `\\`）。
pub(crate) fn normalize_display_path_str(path: &str) -> String {
    #[cfg(windows)]
    {
        path.replace('/', "\\")
    }
    #[cfg(not(windows))]
    {
        path.to_owned()
    }
}

/// 把 `PathBuf` 统一为当前平台的原生分隔符。
pub(crate) fn normalize_native_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(path.to_string_lossy().replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        path
    }
}

fn is_precondition(lower: &str) -> bool {
    [
        "nothing to commit",
        "nothing added to commit",
        "no changes added to commit",
        "empty commit message",
        "you have nothing to amend",
        "cannot amend in the middle of a merge",
        "cannot do a partial commit during a merge",
        "could not read log file",
        "pathspec",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_failed_hooks_from_trace2_lines() {
        let trace = concat!(
            r#"{"event":"child_start","child_id":0,"child_class":"hook","hook_name":"prepare-commit-msg"}"#,
            "\n",
            r#"{"event":"child_exit","child_id":0,"code":0}"#,
            "\n",
            r#"{"event":"child_start","child_id":1,"child_class":"hook","hook_name":"commit-msg"}"#,
            "\n",
            r#"{"event":"child_start","child_id":2,"child_class":"?","argv":["git","maintenance"]}"#,
            "\n",
            r#"{"event":"child_exit","child_id":1,"code":7}"#,
            "\n",
            r#"{"event":"child_exit","child_id":2,"code":0}"#,
            "\n",
        );
        assert_eq!(
            parse_failed_hooks(trace),
            vec![("commit-msg".to_owned(), 7)]
        );
    }

    #[test]
    fn successful_trace_has_no_failed_hooks() {
        let trace = concat!(
            r#"{"event":"child_start","child_id":0,"child_class":"hook","hook_name":"pre-commit"}"#,
            "\n",
            r#"{"event":"child_exit","child_id":0,"code":0}"#,
            "\n",
        );
        assert!(parse_failed_hooks(trace).is_empty());
    }

    #[test]
    fn commit_object_message_extraction() {
        let raw = concat!(
            "tree abc\n",
            "author A <a@e> 1 +0000\n",
            "committer A <a@e> 1 +0000\n",
            "gpgsig -----BEGIN PGP SIGNATURE-----\n",
            " abcdef\n",
            " -----END PGP SIGNATURE-----\n",
            "\n",
            "subj\n",
            "\n",
            "body\n",
        );
        assert_eq!(message_from_commit_object(raw), "subj\n\nbody\n");
    }

    #[test]
    fn combine_output_keeps_both_streams_separated() {
        assert_eq!(combine_output("out", "err"), "out\nerr");
        assert_eq!(combine_output("out\n", "err"), "out\nerr");
        assert_eq!(combine_output("", "err"), "err");
        assert_eq!(combine_output("out", ""), "out");
    }

    #[test]
    fn corrupt_code_not_parsed_as_field() {
        let line = r#"{"event":"child_exit","child_id":1,"code":2,"elapsed":1}"#;
        assert_eq!(json_i64_field(line, "child_id"), Some(1));
        assert_eq!(json_i64_field(line, "code"), Some(2));
    }
}
