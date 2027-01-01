//! fetch 执行驱动（issue #61「动作 / 跳过与退避」）。
//!
//! [`FetchDriver`] 是调度核与真实 git 之间的可注入边界：生产实现
//! [`GitFetchDriver`] 走 [`git_engine::remote::GitRemote::fetch`]（系统 git
//! CLI 子进程、argv 数组、`GIT_TERMINAL_PROMPT=0`、可取消、错误脱敏）；
//! 测试可注入脚本化驱动模拟网络失败 / 离线，无需真实网络等待。
//!
//! 动作恒为 fetch：`git fetch --all --prune`（或按配置仅 fetch 指定
//! remote）。只更新远端引用与远程跟踪分支，不触碰工作区与本地分支。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use git_engine::remote::{
    CredentialProvider, FetchOptions, GitRemote, RemoteError, RemoteOutcome, RunOptions,
};
use task_scheduler::CancelToken;

use crate::status::{FailureReason, FetchOutcome, SkipReason};

/// 连接性探测（离线状态处理）。默认 [`AlwaysOnline`]；上层可接入真实探测
/// 或测试开关。
pub trait Connectivity: Send + Sync {
    /// 当前是否在线。
    fn is_online(&self) -> bool;
}

/// 恒在线（默认）。
#[derive(Debug, Default, Clone, Copy)]
pub struct AlwaysOnline;

impl Connectivity for AlwaysOnline {
    fn is_online(&self) -> bool {
        true
    }
}

/// 一次到点 fetch 的请求参数（已合并全局与仓库覆盖）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
    /// 仓库工作区路径。
    pub repo: PathBuf,
    /// 解析出的 gitdir。
    pub gitdir: PathBuf,
    /// 是否 `--prune`。
    pub auto_prune: bool,
    /// remote 白名单；空 = 全部 remote（`--all`）。
    pub remotes: Vec<String>,
}

/// fetch 驱动：对单个仓库执行一次到点 fetch 并返回四态结果。
pub trait FetchDriver: Send + Sync {
    /// 执行 fetch；阻塞调用，调度器保证它在后台工作线程上运行。
    fn fetch(&self, request: &FetchRequest, cancel: &CancelToken) -> FetchOutcome;
}

/// 真实 git 驱动：经 `git_engine::remote::GitRemote` 执行 fetch。
pub struct GitFetchDriver {
    git_binary: String,
    credential_provider: Option<Arc<dyn CredentialProvider>>,
    timeout: Option<Duration>,
}

impl std::fmt::Debug for GitFetchDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitFetchDriver")
            .field("git_binary", &self.git_binary)
            .field("credential_provider", &self.credential_provider.is_some())
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl GitFetchDriver {
    /// 默认驱动：PATH 上的 `git`，5 分钟单次 fetch 超时，无凭据提供者
    /// （`GIT_TERMINAL_PROMPT=0` 下缺凭据会快速 AuthFailed，不挂起）。
    pub fn new() -> Self {
        Self {
            git_binary: "git".into(),
            credential_provider: None,
            timeout: Some(Duration::from_secs(300)),
        }
    }

    /// 覆盖 git 可执行入口。
    pub fn with_git_binary(mut self, binary: impl Into<String>) -> Self {
        self.git_binary = binary.into();
        self
    }

    /// 挂凭据提供者（askpass 桥；每主机一次弹窗由上层实现）。
    pub fn with_credential_provider(mut self, provider: Arc<dyn CredentialProvider>) -> Self {
        self.credential_provider = Some(provider);
        self
    }

    /// 单次 fetch 超时（`None` = 不限时，取消令牌仍是出口）。
    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// 探测仓库已配置的 remote 名（`git remote`）。
    fn list_remotes(&self, repo: &Path) -> Result<Vec<String>, String> {
        let exe = resolve_git_exe(&self.git_binary);
        let output = Command::new(&exe)
            .arg("-C")
            .arg(repo)
            .arg("remote")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .map_err(|err| format!("failed to run git remote: {err}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let combined = format!("{}{}", stdout.trim(), stderr.trim());
            let detail = combined.trim();
            return Err(if detail.is_empty() {
                format!("git remote exited with {}", output.status)
            } else {
                detail.to_string()
            });
        }
        let mut remotes = Vec::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let name = line.trim();
            if !name.is_empty() && !remotes.iter().any(|existing| existing == name) {
                remotes.push(name.to_string());
            }
        }
        Ok(remotes)
    }

    fn remote(&self, repo: &Path) -> GitRemote {
        let mut remote = GitRemote::open(repo).with_git_binary(&self.git_binary);
        if let Some(provider) = &self.credential_provider {
            remote = remote.with_credential_provider(provider.clone());
        }
        remote
    }

    fn run_options(&self, cancel: &CancelToken) -> RunOptions {
        RunOptions {
            cancel: cancel.clone(),
            timeout: self.timeout,
            poll_interval: Duration::from_millis(10),
        }
    }
}

impl Default for GitFetchDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl FetchDriver for GitFetchDriver {
    fn fetch(&self, request: &FetchRequest, cancel: &CancelToken) -> FetchOutcome {
        if cancel.is_cancelled() {
            return FetchOutcome::Failed(FailureReason::cancelled());
        }
        let available = match self.list_remotes(&request.repo) {
            Ok(remotes) => remotes,
            Err(message) => return FetchOutcome::Failed(FailureReason::other(message)),
        };
        if available.is_empty() {
            return FetchOutcome::Skipped(SkipReason::NoRemote);
        }

        let wanted: Vec<String> = request
            .remotes
            .iter()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect();
        let selected: Vec<String> = if wanted.is_empty() {
            Vec::new()
        } else {
            let matched: Vec<String> = wanted
                .iter()
                .filter(|name| available.iter().any(|existing| existing == *name))
                .cloned()
                .collect();
            if matched.is_empty() {
                // 配置指定的 remote 均不存在：与无 remote 同样跳过并标注。
                return FetchOutcome::Skipped(SkipReason::NoRemote);
            }
            matched
        };

        let remote = self.remote(&request.repo);
        let run = self.run_options(cancel);
        let mut noop = |_event: git_engine::RemoteEvent| {};

        if selected.is_empty() {
            let opts = FetchOptions {
                remote: String::new(),
                refspec: None,
                prune: request.auto_prune,
                all_remotes: true,
            };
            return match remote.fetch(opts, &run, &mut noop) {
                Ok(outcome) => classify_fetch_outcome(outcome),
                Err(err) => FetchOutcome::Failed(failure_from_remote_error(&err)),
            };
        }

        let mut any_updated = false;
        for name in selected {
            let opts = FetchOptions {
                remote: name,
                refspec: None,
                prune: request.auto_prune,
                all_remotes: false,
            };
            match remote.fetch(opts, &run, &mut noop) {
                Ok(RemoteOutcome::Fetched) => any_updated = true,
                Ok(RemoteOutcome::UpToDate) => {}
                Ok(other) => return classify_fetch_outcome(other),
                Err(err) => return FetchOutcome::Failed(failure_from_remote_error(&err)),
            }
        }
        if any_updated {
            FetchOutcome::Updated
        } else {
            FetchOutcome::UpToDate
        }
    }
}

fn classify_fetch_outcome(outcome: RemoteOutcome) -> FetchOutcome {
    match outcome {
        RemoteOutcome::UpToDate => FetchOutcome::UpToDate,
        RemoteOutcome::Fetched => FetchOutcome::Updated,
        RemoteOutcome::AuthFailed { message } => FetchOutcome::Failed(FailureReason::auth(message)),
        RemoteOutcome::Rejected { message } | RemoteOutcome::Conflict { message } => {
            FetchOutcome::Failed(FailureReason::other(message))
        }
        other => FetchOutcome::Failed(FailureReason::other(format!(
            "unexpected fetch outcome: {}",
            other.kind()
        ))),
    }
}

/// 把 [`RemoteError`] 归类为状态模型里的 [`FailureReason`]，并保证消息经
/// `redact_url_credentials` 脱敏（构造器兜底，不依赖上游输出纪律）。
pub fn failure_from_remote_error(err: &RemoteError) -> FailureReason {
    match err {
        RemoteError::Cancelled => FailureReason::cancelled(),
        RemoteError::Timeout { .. } => FailureReason::timeout(),
        RemoteError::Spawn { message } => FailureReason::other(message.clone()),
        RemoteError::Git { message, .. } => {
            if looks_like_network_failure(message) {
                FailureReason::network(message.clone())
            } else {
                FailureReason::other(message.clone())
            }
        }
    }
}

fn looks_like_network_failure(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "could not resolve host",
        "could not resolve hostname",
        "failed to connect",
        "unable to connect",
        "unable to access",
        "could not read from remote repository",
        "connection refused",
        "connection timed out",
        "operation timed out",
        "timed out",
        "network is unreachable",
        "no route to host",
        "temporary failure in name resolution",
        "remote end hung up",
        "early eof",
        "proxy connect",
    ];
    MARKERS.iter().any(|marker| lowered.contains(marker))
}

/// 解析直连 git 二进制：Windows 上绕开 `cmd\git.exe` 包装进程（与
/// git-engine 的 `resolve_direct_git` 同一实测结论），其它平台直接用配置值。
fn resolve_git_exe(binary: &str) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(direct) = windows_direct_git(binary) {
            return direct;
        }
    }
    PathBuf::from(binary)
}

#[cfg(windows)]
fn windows_direct_git(binary: &str) -> Option<PathBuf> {
    let output = Command::new(binary).arg("--exec-path").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let exec = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    // <…>/mingw64/libexec/git-core → 上两级 → <…>/mingw64/bin/git.exe
    let candidate = exec.ancestors().nth(2)?.join("bin").join("git.exe");
    if !candidate.is_file() {
        return None;
    }
    let status = Command::new(&candidate)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    status.success().then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::FailureKind;

    #[test]
    fn failure_from_remote_error_redacts_credentials() {
        let err = RemoteError::Git {
            exit_code: Some(128),
            message: "fatal: unable to access 'https://alice:hunter2@example.com/repo.git': Failed to connect"
                .into(),
        };
        let reason = failure_from_remote_error(&err);
        assert_eq!(reason.kind(), FailureKind::Network);
        let text = format!("{reason} {:?}", reason.message());
        assert!(!text.contains("hunter2"), "{text}");
        assert!(!text.contains("alice:"), "{text}");
        assert!(text.contains("***@example.com"), "{text}");
    }

    #[test]
    fn failure_from_remote_error_classifies_cancel_timeout_other() {
        assert_eq!(
            failure_from_remote_error(&RemoteError::Cancelled).kind(),
            FailureKind::Cancelled
        );
        assert_eq!(
            failure_from_remote_error(&RemoteError::Timeout {
                timeout: Duration::from_secs(1)
            })
            .kind(),
            FailureKind::Timeout
        );
        let err = RemoteError::Git {
            exit_code: Some(128),
            message: "fatal: not a git repository".into(),
        };
        assert_eq!(failure_from_remote_error(&err).kind(), FailureKind::Other);
    }

    #[test]
    fn auth_outcome_is_redacted_by_status_model() {
        let outcome = classify_fetch_outcome(RemoteOutcome::AuthFailed {
            message: "fatal: could not read Username for 'https://user:secret@example.com': terminal prompts disabled"
                .into(),
        });
        let FetchOutcome::Failed(reason) = outcome else {
            panic!("expected failed");
        };
        assert_eq!(reason.kind(), FailureKind::Auth);
        assert!(!format!("{reason} {:?}", reason.message()).contains("secret"));
    }
}
