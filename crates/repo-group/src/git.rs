//! git CLI 执行器：argv 数组（绝不拼 shell 字符串）、固定只读/非交互环境、
//! 按 gitdir 串行（[`GitExecutor::serialized`]）。

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::{GitErrorKind, GroupError};
use crate::lock::{GitdirLockGuard, RepoGroupLock};

/// git 执行选项：可执行文件路径与额外 `-c key=value` 配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOptions {
    git_binary: String,
    config: Vec<(String, String)>,
}

impl Default for GitOptions {
    fn default() -> Self {
        Self {
            git_binary: "git".to_owned(),
            config: Vec::new(),
        }
    }
}

impl GitOptions {
    /// 默认选项（`git`、无额外配置）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 覆盖 git 可执行入口（空字符串回退为 `git`）。
    pub fn git_binary(mut self, binary: impl Into<String>) -> Self {
        let binary = binary.into();
        self.git_binary = if binary.is_empty() {
            "git".to_owned()
        } else {
            binary
        };
        self
    }

    /// 追加 `-c <key>=<value>` 配置（插在 `-C <repo>` 与子命令之间）。
    pub fn with_config(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.config.push((key.into(), value.into()));
        self
    }

    /// git 可执行入口。
    pub fn binary(&self) -> &str {
        &self.git_binary
    }

    /// 额外 `-c key=value` 配置列表。
    pub fn config(&self) -> &[(String, String)] {
        &self.config
    }
}

/// git 命令原始输出（成功与失败都保留 stdout/stderr/exit code）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutput {
    /// 实际执行的完整 argv。
    pub argv: Vec<String>,
    /// 标准输出（UTF-8 lossy）。
    pub stdout: String,
    /// 标准错误（UTF-8 lossy）。
    pub stderr: String,
    /// 退出码（被信号终止时为 `None`）。
    pub exit_code: Option<i32>,
    /// 是否成功（退出码 0）。
    pub success: bool,
}

/// 成功执行的 git 命令结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutcome {
    /// 实际执行的完整 argv。
    pub argv: Vec<String>,
    /// 标准输出。
    pub stdout: String,
    /// 标准错误。
    pub stderr: String,
    /// 退出码（成功时为 `Some(0)`）。
    pub exit_code: Option<i32>,
}

/// git 执行器：持有执行选项与 gitdir 锁表（克隆共享）。
#[derive(Debug, Clone)]
pub struct GitExecutor {
    options: GitOptions,
    lock: RepoGroupLock,
}

impl Default for GitExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl GitExecutor {
    /// 默认执行器：`git` 可执行文件 + 进程级全局 gitdir 锁。
    pub fn new() -> Self {
        Self::with_lock(RepoGroupLock::global(), GitOptions::new())
    }

    /// 使用自定义 git 选项 + 进程级全局 gitdir 锁。
    pub fn with_options(options: GitOptions) -> Self {
        Self::with_lock(RepoGroupLock::global(), options)
    }

    /// 使用指定锁表与 git 选项。
    pub fn with_lock(lock: RepoGroupLock, options: GitOptions) -> Self {
        Self { options, lock }
    }

    /// 底层 gitdir 锁表。
    pub fn lock(&self) -> &RepoGroupLock {
        &self.lock
    }

    /// 底层 git 选项。
    pub fn options(&self) -> &GitOptions {
        &self.options
    }

    /// 构造仓库内 git 命令的完整 argv（纯函数，不执行）。
    pub fn argv(&self, repo: &Path, args: &[String]) -> Vec<String> {
        build_argv(&self.options, repo, args)
    }

    /// 在仓库对应 gitdir 的串行区内执行闭包；闭包拿到已持锁的 [`LockedRepo`]。
    pub fn serialized<T>(&self, repo: &Path, task: impl FnOnce(&LockedRepo) -> T) -> T {
        let guard = self.lock.acquire(repo);
        let locked = LockedRepo {
            executor: self.clone(),
            repo: repo.to_path_buf(),
            _guard: guard,
        };
        task(&locked)
    }

    /// 在 gitdir 串行区内执行单条 git 命令（失败返回分类错误）。
    pub fn run(&self, repo: &Path, args: &[String]) -> Result<CommandOutcome, GroupError> {
        self.serialized(repo, |git| git.run_checked(args))
    }

    /// 在 gitdir 串行区内执行单条 git 命令（不因非零退出码报错）。
    pub fn run_capture(&self, repo: &Path, args: &[String]) -> Result<GitOutput, GroupError> {
        self.serialized(repo, |git| git.run_capture(args))
    }
}

/// 已持有对应 gitdir 串行锁的仓库执行句柄（由 [`GitExecutor::serialized`] 提供）。
///
/// 在闭包内执行的一条或多条 git 命令都在同一个 gitdir 串行区内完成。
pub struct LockedRepo {
    executor: GitExecutor,
    repo: PathBuf,
    _guard: GitdirLockGuard,
}

impl fmt::Debug for LockedRepo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LockedRepo")
            .field("repo", &self.repo)
            .field("lock_key", &self._guard.key())
            .finish_non_exhaustive()
    }
}

impl LockedRepo {
    /// 当前锁定的仓库路径。
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// 当前持有的 gitdir 锁键。
    pub fn lock_key(&self) -> &str {
        self._guard.key()
    }

    /// 以当前仓库构造完整 argv（不执行）。
    pub fn argv(&self, args: &[String]) -> Vec<String> {
        build_argv(&self.executor.options, &self.repo, args)
    }

    /// 执行命令（不因非零退出码报错）；spawn 失败或参数非法返回错误。
    pub fn run_capture(&self, args: &[String]) -> Result<GitOutput, GroupError> {
        self.run_capture_in(&self.repo, args)
    }

    /// 在当前已持有的锁区内，对另一路径执行命令（例如读取 submodule 工作树
    /// 的提交信息）；**不**重新获取锁。
    pub fn run_capture_in(&self, repo: &Path, args: &[String]) -> Result<GitOutput, GroupError> {
        let argv = build_argv(&self.executor.options, repo, args);
        execute_argv(argv)
    }

    /// 执行命令并在非零退出码时返回分类错误。
    pub fn run_checked(&self, args: &[String]) -> Result<CommandOutcome, GroupError> {
        let output = self.run_capture(args)?;
        if output.success {
            return Ok(CommandOutcome {
                argv: output.argv,
                stdout: output.stdout,
                stderr: output.stderr,
                exit_code: output.exit_code,
            });
        }
        Err(git_failure(output))
    }
}

fn build_argv(options: &GitOptions, repo: &Path, args: &[String]) -> Vec<String> {
    let mut argv = Vec::with_capacity(3 + options.config.len() * 2 + args.len());
    argv.push(options.git_binary.clone());
    argv.push("-C".to_owned());
    argv.push(repo.to_string_lossy().into_owned());
    for (key, value) in &options.config {
        argv.push("-c".to_owned());
        argv.push(format!("{key}={value}"));
    }
    argv.extend(args.iter().cloned());
    argv
}

fn execute_argv(argv: Vec<String>) -> Result<GitOutput, GroupError> {
    if argv.iter().any(|part| part.contains('\0')) {
        return Err(GroupError::invalid("git argv must not contain NUL bytes"));
    }
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_SEQUENCE_EDITOR", "true");
    let output = command.output().map_err(|error| GroupError::Git {
        kind: GitErrorKind::Spawn,
        argv: argv.clone(),
        exit_code: None,
        message: format!("failed to spawn git ({}): {error}", argv[0]),
        stderr: String::new(),
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok(GitOutput {
        success: output.status.success(),
        exit_code: output.status.code(),
        argv,
        stdout,
        stderr,
    })
}

fn git_failure(output: GitOutput) -> GroupError {
    let kind = classify_git_failure(&output.stdout, &output.stderr);
    let summary = first_nonempty_line(&output.stderr)
        .or_else(|| first_nonempty_line(&output.stdout))
        .unwrap_or("no output");
    let summary = truncate_chars(summary.trim(), 300);
    let message = format!("git {} failed: {summary}", subcommand_summary(&output.argv));
    GroupError::Git {
        kind,
        argv: output.argv,
        exit_code: output.exit_code,
        message,
        stderr: output.stderr,
    }
}

fn subcommand_summary(argv: &[String]) -> String {
    // 跳过 git_binary / -C <repo> / -c key=value，仅保留子命令与参数用于摘要。
    let mut index = 1;
    while index < argv.len() {
        match argv[index].as_str() {
            "-C" | "-c" => index += 2,
            _ => break,
        }
    }
    argv.get(index..).unwrap_or(&[]).join(" ")
}

fn first_nonempty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// 把 git 失败输出归类为 [`GitErrorKind`]（纯文本规则；spawn 失败单独归类）。
pub fn classify_git_failure(stdout: &str, stderr: &str) -> GitErrorKind {
    let lower = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    if is_lock_conflict(&lower) {
        return GitErrorKind::LockConflict;
    }
    if lower.contains("not a git repository")
        || lower.contains("cannot change to")
        || lower.contains("this operation must be run in a work tree")
    {
        return GitErrorKind::NotARepository;
    }
    if is_network_failure(&lower) {
        return GitErrorKind::Network;
    }
    if is_permission_failure(&lower) {
        return GitErrorKind::Permission;
    }
    if is_precondition(&lower) {
        return GitErrorKind::Precondition;
    }
    GitErrorKind::Other
}

fn is_lock_conflict(lower: &str) -> bool {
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

fn is_network_failure(lower: &str) -> bool {
    [
        "could not resolve host",
        "failed to connect",
        "authentication failed",
        "repository not found",
        "unable to access",
        "connection refused",
        "connection timed out",
        "could not read from remote repository",
        "permission denied (publickey)",
        "transport 'file' not allowed",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn is_permission_failure(lower: &str) -> bool {
    [
        "permission denied",
        "access is denied",
        "operation not permitted",
        "read-only file system",
        "is read-only",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn is_precondition(lower: &str) -> bool {
    [
        "already exists",
        "already used by worktree",
        "is already checked out",
        "is not a working tree",
        "contains local modifications",
        "has local modifications",
        "contains modified or untracked files",
        "use --force",
        "not fully merged",
        "did not match any file(s)",
        "is locked",
        "not something we can merge",
        "invalid reference",
        "unknown revision",
        "not a valid",
        "pathspec",
        "no such remote",
        "does not exist",
        "unable to delete",
        "refusing to",
        "not initialized",
        "not a directory",
        "is a bare repository",
        "would be overwritten",
        "cannot delete branch",
        "is not a branch",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_git_failures() {
        assert_eq!(
            classify_git_failure(
                "",
                "fatal: Unable to create 'C:/r/.git/index.lock': File exists."
            ),
            GitErrorKind::LockConflict
        );
        assert_eq!(
            classify_git_failure(
                "",
                "fatal: not a git repository (or any of the parent directories): .git"
            ),
            GitErrorKind::NotARepository
        );
        assert_eq!(
            classify_git_failure("", "fatal: 'feat' is already used by worktree at 'C:/wt'"),
            GitErrorKind::Precondition
        );
        assert_eq!(
            classify_git_failure(
                "",
                "fatal: Submodule work tree 'sub' contains local modifications; use '-f' to discard them"
            ),
            GitErrorKind::Precondition
        );
        assert_eq!(
            classify_git_failure(
                "",
                "fatal: unable to access 'https://example.invalid/x.git/': Could not resolve host: example.invalid"
            ),
            GitErrorKind::Network
        );
        assert_eq!(
            classify_git_failure("", "warning: unable to unlink 'x': Permission denied"),
            GitErrorKind::Permission
        );
        assert_eq!(
            classify_git_failure("", "fatal: something unexpected"),
            GitErrorKind::Other
        );
    }

    #[test]
    fn builds_argv_with_config_between_repo_and_subcommand() {
        let options = GitOptions::new()
            .git_binary("git")
            .with_config("protocol.file.allow", "always");
        let argv = build_argv(
            &options,
            Path::new("C:/repo"),
            &["submodule".to_owned(), "status".to_owned(), "--".to_owned()],
        );
        assert_eq!(
            argv,
            vec![
                "git",
                "-C",
                "C:/repo",
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "status",
                "--"
            ]
        );
    }
}
