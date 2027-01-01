//! 推送自动同步（docs/plan.md §10.11 B / issue #60）。
//!
//! [`push_with_autosync`] 执行一次 push；当 push 被拒（non-fast-forward /
//! 远端领先）时按 [`PushSyncStrategy`] 处理：
//!
//! - `AutoRebase`（默认）：`fetch` → 远端领先 → `git rebase <upstream>` →
//!   重试 push（最多 [`DEFAULT_MAX_PUSH_RETRIES`] = 2 次重试）；成功后远端
//!   历史保持线性、无 merge commit；
//! - `AutoMerge`：`fetch` → 远端领先 → `git merge --no-edit <upstream>` →
//!   重试 push；分叉时产生 merge commit；
//! - `Ask`：返回 [`PushSyncClassification::NeedsConfirmation`]，不自动 fetch /
//!   rebase / merge / 重试；
//! - `Never`：保留原始 push 失败（[`PushSyncClassification::PushRejected`]，
//!   原始拒绝信息保存在 `original_rejection`）。
//!
//! 安全红线：
//! - 绝不 force-push；`--force-with-lease` 仅当 [`PushSyncOptions::force_with_lease`]
//!   显式为 `true`（来自仓库级显式配置）时才出现，默认关闭；
//! - 冲突时停止并返回 [`PushSyncClassification::Conflict`]，不自动 `add` /
//!   `commit` / `continue` / `abort` / force；冲突状态持久化到
//!   `<gitdir>/bosk-push-sync-state`，由用户解决后调用
//!   [`continue_push_with_autosync`] 继续并重试 push；
//! - 不跳过 hooks（绝不传 `--no-verify`）；
//! - 安全检测：`AutoRebase` 若会重写已存在于远端的提交（`upstream..HEAD`
//!   中的提交仍被任一远端跟踪引用包含），返回
//!   [`PushSyncClassification::WouldRewritePublished`]，不执行 rebase；
//! - 脏工作区在需要自动 rebase/merge 时返回
//!   [`PushSyncClassification::SkippedDirty`]，不擅自 stash 或覆盖工作区。

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use git_engine::remote::{
    CredentialProvider, FetchOptions, GitRemote, PushOptions, RemoteError, RemoteEvent,
    RemoteOutcome, RunOptions,
};
use task_scheduler::CancelToken;

use crate::credentials::HostCredentialBroker;
use crate::layout::{RepoLayout, resolve_repo_layout};
use crate::local::{LocalOutcome, LocalRunOptions, run_git_local};
use crate::operation::{GitCommand, PUSH_REFSPEC};
use crate::precheck::{InProgress, Precheck, PrecheckOutcome, classify_repo, detect_in_progress};
use crate::push_sync_config::{PushSyncConfig, PushSyncStrategy};
use crate::sync::DEFAULT_MAX_PUSH_RETRIES;

/// gitdir 下的推送自动同步持久化状态文件名（冲突恢复用）。
pub const PUSH_SYNC_STATE_FILE: &str = "bosk-push-sync-state";
/// 单条 git 命令默认超时。
const DEFAULT_PUSH_SYNC_TIMEOUT: Duration = Duration::from_secs(300);
/// 日志捕获上限。
const MAX_PUSH_SYNC_LOG_BYTES: usize = 256 * 1024;
const PUSH_STATE_VERSION: &str = "1";

/// 推送自动同步结果分类（对齐 docs/plan.md §10.5 的同步分类，并补充
/// Ask / Never / 安全提示等推送专属状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PushSyncClassification {
    /// 直接推送成功（无需自动同步）。
    Synced,
    /// 本地落后于远端：快进到 upstream 后推送成功。
    FastForwarded,
    /// 自动 rebase 本地未推提交到远端之上后推送成功。
    Rebased,
    /// 自动 merge 远端更新（产生 merge commit）后推送成功。
    Merged,
    /// 自动 rebase/merge 停在冲突：已停止，未推送，等待用户解决后继续。
    Conflict,
    /// 工作区脏，拒绝自动 rebase/merge。
    SkippedDirty,
    /// 认证失败（push 或 fetch）。
    AuthFailed,
    /// 策略 `Ask`：需要用户确认后才自动同步 / 重试。
    NeedsConfirmation,
    /// 自动 rebase 会重写已存在于远端的历史：不自动执行，仅提示。
    WouldRewritePublished,
    /// push 仍被拒（`Never` 保留原失败，或重试耗尽）。
    PushRejected,
    /// 预检阻塞（detached HEAD / 非 rebase/merge 的进行中操作等）。
    SkippedPrecheck,
    /// 其他失败（网络/本地命令错误/超时等）。
    Failed,
    /// 用户取消。
    Cancelled,
}

impl PushSyncClassification {
    /// 稳定短标签（结果展示 / CSV / 断言）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::FastForwarded => "fast-forwarded",
            Self::Rebased => "rebased",
            Self::Merged => "merged",
            Self::Conflict => "conflict",
            Self::SkippedDirty => "skipped-dirty",
            Self::AuthFailed => "auth-failed",
            Self::NeedsConfirmation => "needs-confirmation",
            Self::WouldRewritePublished => "would-rewrite-published",
            Self::PushRejected => "push-rejected",
            Self::SkippedPrecheck => "skipped-precheck",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// 是否达成推送目标（Synced / FastForwarded / Rebased / Merged）。
    pub fn is_success(self) -> bool {
        matches!(
            self,
            Self::Synced | Self::FastForwarded | Self::Rebased | Self::Merged
        )
    }

    /// 是否需要人工处理冲突。
    pub fn is_conflict(self) -> bool {
        matches!(self, Self::Conflict)
    }
}

impl fmt::Display for PushSyncClassification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// 持久化到 gitdir 的推送自动同步状态（冲突后可恢复/继续）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PushSyncState {
    /// 无待决冲突。
    #[default]
    Idle,
    /// 自动 rebase/merge 停在冲突，等待用户解决后调用
    /// [`continue_push_with_autosync`]。
    Conflict {
        /// 进行中的 git 操作（`rebase-merge` / `rebase-apply` / `merge` 等）。
        kind: InProgress,
        /// 同步所基于的 upstream（如 `origin/main`）。
        upstream: String,
        /// 触发本次同步的策略。
        strategy: PushSyncStrategy,
    },
}

impl PushSyncState {
    /// 是否空闲。
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    /// 冲突状态中的进行中操作。
    pub fn kind(&self) -> Option<InProgress> {
        match self {
            Self::Idle => None,
            Self::Conflict { kind, .. } => Some(*kind),
        }
    }
}

/// 单仓库推送自动同步选项。
pub struct PushSyncOptions {
    /// 自动同步策略（默认 [`PushSyncStrategy::AutoRebase`]）。
    pub strategy: PushSyncStrategy,
    /// push 被拒后允许的最大自动同步重试次数（默认 2，硬上限 2）。
    pub max_push_retries: u8,
    /// 显式允许 `--force-with-lease`（默认 false；绝不隐式开启）。
    pub force_with_lease: bool,
    /// remote 名（默认 `origin`）。
    pub remote: String,
    /// git 可执行入口（默认 `git`）。
    pub git_binary: String,
    /// 追加 `-c key=value`。
    pub extra_config: Vec<(String, String)>,
    /// 单条命令超时（默认 300s；`None` = 不限时）。
    pub timeout: Option<Duration>,
    /// 取消令牌。
    pub cancel: CancelToken,
    /// 凭据提供者（复用 `git-engine` 的 `GIT_ASKPASS` 桥）。
    pub credential_provider: Option<Arc<dyn CredentialProvider>>,
}

impl Default for PushSyncOptions {
    fn default() -> Self {
        Self {
            strategy: PushSyncStrategy::AutoRebase,
            max_push_retries: DEFAULT_MAX_PUSH_RETRIES,
            force_with_lease: false,
            remote: "origin".into(),
            git_binary: "git".into(),
            extra_config: Vec::new(),
            timeout: Some(DEFAULT_PUSH_SYNC_TIMEOUT),
            cancel: CancelToken::new(),
            credential_provider: None,
        }
    }
}

impl fmt::Debug for PushSyncOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushSyncOptions")
            .field("strategy", &self.strategy)
            .field("max_push_retries", &self.max_push_retries)
            .field("force_with_lease", &self.force_with_lease)
            .field("remote", &self.remote)
            .field("git_binary", &self.git_binary)
            .field("extra_config", &self.extra_config)
            .field("timeout", &self.timeout)
            .field("cancel", &self.cancel.is_cancelled())
            .field("credential_provider", &self.credential_provider.is_some())
            .finish()
    }
}

impl PushSyncOptions {
    /// 默认选项（AutoRebase、重试上限 2、不启用 force、`origin`）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 由持久化配置 + 仓库路径构造（应用全局默认与仓库级覆盖）。
    pub fn from_config(config: &PushSyncConfig, repo: &Path) -> Self {
        let resolved = config.resolve(repo);
        Self {
            strategy: resolved.strategy,
            force_with_lease: resolved.allow_force_with_lease,
            ..Self::default()
        }
    }

    /// 设置自动同步策略。
    pub fn strategy(mut self, strategy: PushSyncStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// 最大重试次数（plan 约定上限 2，超出会被钳制为 2）。
    pub fn max_push_retries(mut self, retries: u8) -> Self {
        self.max_push_retries = retries.min(DEFAULT_MAX_PUSH_RETRIES);
        self
    }

    /// 显式开启 `--force-with-lease`（默认关闭；仅仓库显式开关使用）。
    pub fn force_with_lease(mut self, enabled: bool) -> Self {
        self.force_with_lease = enabled;
        self
    }

    /// remote 名。
    pub fn remote(mut self, remote: impl Into<String>) -> Self {
        self.remote = remote.into();
        self
    }

    /// 覆盖 git 可执行入口。
    pub fn git_binary(mut self, binary: impl Into<String>) -> Self {
        self.git_binary = binary.into();
        self
    }

    /// 追加 `-c key=value`。
    pub fn extra_git_config(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_config.push((key.into(), value.into()));
        self
    }

    /// 单条命令超时。
    pub fn timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// 取消令牌。
    pub fn cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// 凭据提供者。
    pub fn credential_provider(mut self, provider: Arc<dyn CredentialProvider>) -> Self {
        self.credential_provider = Some(provider);
        self
    }
}

/// 推送自动同步单仓库结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushSyncOutcome {
    /// 仓库路径。
    pub repo: PathBuf,
    /// 结果分类。
    pub classification: PushSyncClassification,
    /// 本次使用的策略。
    pub strategy: PushSyncStrategy,
    /// 是否成功 push 到远端（`Pushed`；up-to-date 不算新推送）。
    pub pushed: bool,
    /// 实际执行 `git push` 的次数（含首次与重试）。
    pub push_attempts: u8,
    /// 实际执行的自动同步重试次数（最多 2）。
    pub retries: u8,
    /// 首次 push 被拒时的原始信息（已脱敏；`Never` / `Ask` / 冲突等场景保留）。
    pub original_rejection: Option<String>,
    /// 当前持久化状态（成功后为 `Idle`；冲突时为 `Conflict`）。
    pub state: PushSyncState,
    /// 过程标注。
    pub notes: Vec<String>,
    /// 实际执行的命令序列（推送/取回/同步；不含只读探针；默认绝不含 force）。
    pub commands: Vec<GitCommand>,
    /// 详细日志（已脱敏 URL userinfo）。
    pub log: String,
    /// 总耗时。
    pub duration: Duration,
}

impl PushSyncOutcome {
    /// 是否达成推送目标。
    pub fn is_success(&self) -> bool {
        self.classification.is_success()
    }

    /// 稳定分类标签。
    pub fn label(&self) -> &'static str {
        self.classification.label()
    }

    /// 一行摘要（分类 + notes；已脱敏）。
    pub fn summary(&self) -> String {
        let body = self.notes.join("; ");
        if body.is_empty() {
            self.classification.label().to_string()
        } else {
            format!("{}: {body}", self.classification.label())
        }
    }

    /// 所有已执行命令中是否出现任何 force 参数（安全断言辅助）。
    pub fn has_force_argument(&self) -> bool {
        self.commands
            .iter()
            .any(|command| command_has_force(&command.argv))
    }

    /// 所有已执行命令中是否出现 `--no-verify`（hooks 绝不跳过）。
    pub fn has_no_verify_argument(&self) -> bool {
        self.commands
            .iter()
            .any(|command| command.argv.iter().any(|arg| arg == "--no-verify"))
    }
}

/// 推送被拒时的自动同步入口（单仓库）。
///
/// 正常推送成功返回 [`PushSyncClassification::Synced`]；被拒后按
/// `options.strategy` 自动 fetch → rebase/merge → 重试 push（最多 2 次）。
pub fn push_with_autosync(repo: &Path, options: &PushSyncOptions) -> PushSyncOutcome {
    let layout = resolve_repo_layout(repo);
    Runner::new(repo, layout, options).run_fresh()
}

/// 用户解决冲突后继续并重试 push。
///
/// - rebase 冲突：执行 `git rebase --continue`，成功后重试 push；
/// - merge 冲突：要求用户已解决冲突并提交 merge（`MERGE_HEAD` 消失），
///   否则继续返回 [`PushSyncClassification::Conflict`]；
/// - 成功后按策略循环；绝不自动 `add` / `commit` / `abort` / force。
pub fn continue_push_with_autosync(repo: &Path, options: &PushSyncOptions) -> PushSyncOutcome {
    let layout = resolve_repo_layout(repo);
    Runner::new(repo, layout, options).run_continue()
}

/// 读取仓库持久化的推送自动同步状态（不存在/无法解析时返回 `Idle`）。
pub fn push_sync_state(repo: &Path) -> PushSyncState {
    let layout = resolve_repo_layout(repo);
    read_push_state(&layout.gitdir)
}

/// 推送自动同步状态文件路径（`<gitdir>/bosk-push-sync-state`）。
pub fn push_sync_state_path(repo: &Path) -> PathBuf {
    resolve_repo_layout(repo).gitdir.join(PUSH_SYNC_STATE_FILE)
}

// ---------------------------------------------------------------------------
// 持久化状态文件（key=value；零新增依赖）
// ---------------------------------------------------------------------------

fn read_push_state(gitdir: &Path) -> PushSyncState {
    match fs::read_to_string(gitdir.join(PUSH_SYNC_STATE_FILE)) {
        Ok(text) => parse_push_state(&text),
        Err(_) => PushSyncState::Idle,
    }
}

fn parse_push_state(text: &str) -> PushSyncState {
    let mut state_name = None;
    let mut kind = None;
    let mut upstream = String::new();
    let mut strategy = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "state" => state_name = Some(value.trim().to_string()),
            "kind" => kind = Some(value.trim().to_string()),
            "upstream" => upstream = value.trim().to_string(),
            "strategy" => strategy = PushSyncStrategy::from_label(value),
            _ => {}
        }
    }
    if state_name.as_deref() != Some("conflict") {
        return PushSyncState::Idle;
    }
    let Some(kind) = kind.as_deref().and_then(parse_in_progress_code) else {
        return PushSyncState::Idle;
    };
    PushSyncState::Conflict {
        kind,
        upstream,
        strategy: strategy.unwrap_or_default(),
    }
}

fn write_push_state(gitdir: &Path, state: &PushSyncState) -> io::Result<()> {
    let path = gitdir.join(PUSH_SYNC_STATE_FILE);
    if matches!(state, PushSyncState::Idle) {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
    }
    let PushSyncState::Conflict {
        kind,
        upstream,
        strategy,
    } = state
    else {
        unreachable!("idle handled above");
    };
    let text = format!(
        "version={PUSH_STATE_VERSION}\nstate=conflict\nkind={}\nupstream={}\nstrategy={}\n",
        kind.code(),
        upstream,
        strategy.label()
    );
    fs::write(path, text)
}

fn parse_in_progress_code(code: &str) -> Option<InProgress> {
    match code {
        "rebase-merge" => Some(InProgress::RebaseMerge),
        "rebase-apply" => Some(InProgress::RebaseApply),
        "merge" => Some(InProgress::Merge),
        "cherry-pick" => Some(InProgress::CherryPick),
        "revert" => Some(InProgress::Revert),
        "bisect" => Some(InProgress::Bisect),
        "sequencer" => Some(InProgress::Sequencer),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 执行器
// ---------------------------------------------------------------------------

enum PrecheckLookup {
    Failed(String),
    Cancelled,
}

enum SyncStepResult {
    Applied(PushSyncClassification),
    Published,
    Conflict(InProgress),
    Failed(String),
    Cancelled,
}

struct Runner<'a> {
    repo: &'a Path,
    layout: RepoLayout,
    options: &'a PushSyncOptions,
    broker: Option<Arc<HostCredentialBroker>>,
    log: String,
    commands: Vec<GitCommand>,
    notes: Vec<String>,
    push_attempts: u8,
    retries: u8,
    pushed: bool,
    original_rejection: Option<String>,
    started: Instant,
}

impl<'a> Runner<'a> {
    fn new(repo: &'a Path, layout: RepoLayout, options: &'a PushSyncOptions) -> Self {
        let broker = options
            .credential_provider
            .as_ref()
            .map(|provider| Arc::new(HostCredentialBroker::new(provider.clone())));
        Self {
            repo,
            layout,
            options,
            broker,
            log: String::new(),
            commands: Vec::new(),
            notes: Vec::new(),
            push_attempts: 0,
            retries: 0,
            pushed: false,
            original_rejection: None,
            started: Instant::now(),
        }
    }

    fn push_log(&mut self, text: &str) {
        if text.is_empty() || self.log.len() >= MAX_PUSH_SYNC_LOG_BYTES {
            return;
        }
        let remaining = MAX_PUSH_SYNC_LOG_BYTES - self.log.len();
        if text.len() <= remaining {
            self.log.push_str(text);
            if !text.ends_with('\n') {
                self.log.push('\n');
            }
        } else {
            let mut end = remaining;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            self.log.push_str(&text[..end]);
            self.log.push_str("\n…(log truncated)\n");
        }
    }

    fn local_opts(&self) -> LocalRunOptions<'_> {
        LocalRunOptions {
            git_binary: &self.options.git_binary,
            extra_config: &self.options.extra_config,
            timeout: self.options.timeout,
            cancel: &self.options.cancel,
        }
    }

    fn run_aux(&self, args: &[&str]) -> LocalOutcome {
        run_git_local(self.repo, args, &self.local_opts())
    }

    fn run_step(&mut self, args: &[String]) -> LocalOutcome {
        let command = GitCommand::new(args.to_vec()).with_extra_config(&self.options.extra_config);
        self.commands.push(command.clone());
        self.push_log(&format!("$ {command}"));
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let outcome = run_git_local(self.repo, &arg_refs, &self.local_opts());
        match &outcome {
            LocalOutcome::Exited {
                success,
                code,
                stdout,
                stderr,
            } => {
                self.push_log(stdout);
                self.push_log(stderr);
                if !success {
                    self.push_log(&format!("(exit {code:?})"));
                }
            }
            LocalOutcome::Cancelled => self.push_log("(cancelled)"),
            LocalOutcome::TimedOut { timeout } => {
                self.push_log(&format!("(timed out after {timeout:?})"));
            }
            LocalOutcome::SpawnError(message) => {
                self.push_log(&format!("(spawn failed: {message})"));
            }
        }
        outcome
    }

    fn classify(&self) -> Result<Precheck, PrecheckLookup> {
        match classify_repo(
            self.repo,
            &self.layout,
            &self.options.git_binary,
            &self.options.extra_config,
            self.options.timeout,
            &self.options.cancel,
        ) {
            PrecheckOutcome::Ready(precheck) => Ok(precheck),
            PrecheckOutcome::Failed(message) => Err(PrecheckLookup::Failed(message)),
            PrecheckOutcome::Cancelled => Err(PrecheckLookup::Cancelled),
        }
    }

    fn remote(&self) -> GitRemote {
        let mut remote =
            GitRemote::open(self.repo).with_git_binary(self.options.git_binary.clone());
        for (key, value) in &self.options.extra_config {
            remote = remote.with_extra_config(key.clone(), value.clone());
        }
        if let Some(broker) = &self.broker {
            remote =
                remote.with_credential_provider(Arc::clone(broker) as Arc<dyn CredentialProvider>);
        }
        remote
    }

    fn run_options(&self) -> RunOptions {
        RunOptions {
            cancel: self.options.cancel.clone(),
            timeout: self.options.timeout,
            poll_interval: Duration::from_millis(10),
        }
    }

    fn remote_push(&mut self) -> Result<RemoteOutcome, RemoteError> {
        let remote = self.remote();
        let opts = PushOptions {
            remote: self.options.remote.clone(),
            branch: PUSH_REFSPEC.to_string(),
            remote_branch: None,
            set_upstream: false,
            force_with_lease: self.options.force_with_lease,
        };
        let command = GitCommand::from_argv(remote.plan_push(&opts));
        self.commands.push(command.clone());
        self.push_log(&format!("$ {command}"));
        let run = self.run_options();
        let mut events = Vec::new();
        let result = {
            let mut on_event = |event: RemoteEvent| match event {
                RemoteEvent::Progress(progress) => events.push(progress.raw),
                RemoteEvent::Log(line) => events.push(line),
            };
            remote.push(opts, &run, &mut on_event)
        };
        for line in events {
            self.push_log(&line);
        }
        result
    }

    fn remote_fetch(&mut self) -> Result<RemoteOutcome, RemoteError> {
        let remote = self.remote();
        let opts = FetchOptions {
            remote: self.options.remote.clone(),
            refspec: None,
            prune: false,
            all_remotes: false,
        };
        let command = GitCommand::from_argv(remote.plan_fetch(&opts));
        self.commands.push(command.clone());
        self.push_log(&format!("$ {command}"));
        let run = self.run_options();
        let mut events = Vec::new();
        let result = {
            let mut on_event = |event: RemoteEvent| match event {
                RemoteEvent::Progress(progress) => events.push(progress.raw),
                RemoteEvent::Log(line) => events.push(line),
            };
            remote.fetch(opts, &run, &mut on_event)
        };
        for line in events {
            self.push_log(&line);
        }
        result
    }

    fn rev_parse(&self, rev: &str) -> Option<String> {
        match self.run_aux(&["rev-parse", "--verify", "--quiet", rev]) {
            LocalOutcome::Exited {
                success: true,
                stdout,
                ..
            } => {
                let value = stdout.trim().to_string();
                (!value.is_empty()).then_some(value)
            }
            _ => None,
        }
    }

    fn ahead_behind(&self, upstream: &str) -> Option<(usize, usize)> {
        let ahead = match self.run_aux(&["rev-list", "--count", &format!("{upstream}..HEAD")]) {
            LocalOutcome::Exited {
                success: true,
                stdout,
                ..
            } => stdout.trim().parse::<usize>().ok()?,
            _ => return None,
        };
        let behind = match self.run_aux(&["rev-list", "--count", &format!("HEAD..{upstream}")]) {
            LocalOutcome::Exited {
                success: true,
                stdout,
                ..
            } => stdout.trim().parse::<usize>().ok()?,
            _ => return None,
        };
        Some((ahead, behind))
    }

    fn remote_tracking_refs(&self) -> Vec<(String, String)> {
        let prefix = format!("refs/remotes/{}/", self.options.remote);
        let LocalOutcome::Exited {
            success: true,
            stdout,
            ..
        } = self.run_aux(&["for-each-ref", "--format=%(refname) %(objectname)", &prefix])
        else {
            return Vec::new();
        };
        stdout
            .lines()
            .filter_map(|line| {
                let (name, oid) = line.trim().split_once(' ')?;
                Some((name.to_string(), oid.trim().to_string()))
            })
            .collect()
    }

    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> bool {
        matches!(
            self.run_aux(&["merge-base", "--is-ancestor", ancestor, descendant]),
            LocalOutcome::Exited { success: true, .. }
        )
    }

    /// `upstream..HEAD` 中是否存在已存在于远端（任一远端跟踪引用包含）的提交。
    fn has_published_commits(&self, upstream: &str) -> bool {
        let LocalOutcome::Exited {
            success: true,
            stdout,
            ..
        } = self.run_aux(&["rev-list", &format!("{upstream}..HEAD")])
        else {
            return false;
        };
        let refs = self.remote_tracking_refs();
        for commit in stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            for (_, oid) in &refs {
                if self.is_ancestor(commit, oid) {
                    return true;
                }
            }
        }
        false
    }

    fn has_unmerged(&self) -> bool {
        match self.run_aux(&["diff", "--name-only", "--diff-filter=U"]) {
            LocalOutcome::Exited {
                success: true,
                stdout,
                ..
            } => !stdout.trim().is_empty(),
            _ => false,
        }
    }

    fn resolve_upstream(&self, precheck: &Precheck) -> Option<String> {
        if let Some(upstream) = precheck.upstream.clone() {
            return Some(upstream);
        }
        let branch = precheck.branch.as_deref()?;
        let candidate = format!("{}/{}", self.options.remote, branch);
        self.rev_parse(&candidate).map(|_| candidate)
    }

    fn clear_persisted(&mut self) {
        if let Err(err) = write_push_state(&self.layout.gitdir, &PushSyncState::Idle) {
            self.notes
                .push(format!("failed to clear push sync state: {err}"));
        }
    }

    fn persist_conflict(&mut self, kind: InProgress, upstream: &str) -> PushSyncState {
        let state = PushSyncState::Conflict {
            kind,
            upstream: upstream.to_string(),
            strategy: self.options.strategy,
        };
        if let Err(err) = write_push_state(&self.layout.gitdir, &state) {
            self.notes
                .push(format!("failed to persist push sync state: {err}"));
        }
        state
    }

    fn finish(
        &mut self,
        classification: PushSyncClassification,
        state: PushSyncState,
    ) -> PushSyncOutcome {
        let log = git_engine::redact_url_credentials(&self.log);
        let notes = self
            .notes
            .iter()
            .map(|note| git_engine::redact_url_credentials(note))
            .collect();
        let original_rejection = self
            .original_rejection
            .as_deref()
            .map(git_engine::redact_url_credentials);
        PushSyncOutcome {
            repo: self.repo.to_path_buf(),
            classification,
            strategy: self.options.strategy,
            pushed: self.pushed,
            push_attempts: self.push_attempts,
            retries: self.retries,
            original_rejection,
            state,
            notes,
            commands: std::mem::take(&mut self.commands),
            log,
            duration: self.started.elapsed(),
        }
    }

    fn apply_sync(&mut self, upstream: &str, ahead: usize, behind: usize) -> SyncStepResult {
        match self.options.strategy {
            PushSyncStrategy::AutoRebase => {
                if self.has_published_commits(upstream) {
                    self.notes.push(format!(
                        "rebase onto {upstream} would rewrite commits already published on the remote; refusing automatic rebase"
                    ));
                    return SyncStepResult::Published;
                }
                let args = vec!["rebase".to_string(), upstream.to_string()];
                match self.run_step(&args) {
                    LocalOutcome::Exited { success: true, .. } => {
                        let classification = if ahead == 0 {
                            self.notes.push(format!(
                                "fast-forwarded local branch to {upstream} (behind by {behind} commit(s))"
                            ));
                            PushSyncClassification::FastForwarded
                        } else {
                            self.notes.push(format!(
                                "rebased {ahead} local commit(s) onto {upstream} (remote ahead by {behind})"
                            ));
                            PushSyncClassification::Rebased
                        };
                        SyncStepResult::Applied(classification)
                    }
                    LocalOutcome::Exited { success: false, .. } => {
                        if let Some(kind) = detect_in_progress(&self.layout.gitdir)
                            && matches!(kind, InProgress::RebaseMerge | InProgress::RebaseApply)
                        {
                            self.notes.push(format!(
                                "rebase stopped on conflict ({}); stopping without push; resolve conflicts then call continue_push_with_autosync",
                                kind.code()
                            ));
                            return SyncStepResult::Conflict(kind);
                        }
                        self.notes.push(format!("rebase onto {upstream} failed"));
                        SyncStepResult::Failed(format!("rebase onto {upstream} failed"))
                    }
                    LocalOutcome::Cancelled => SyncStepResult::Cancelled,
                    LocalOutcome::TimedOut { timeout } => {
                        SyncStepResult::Failed(format!("rebase timed out after {timeout:?}"))
                    }
                    LocalOutcome::SpawnError(message) => {
                        SyncStepResult::Failed(format!("rebase spawn failed: {message}"))
                    }
                }
            }
            PushSyncStrategy::AutoMerge => {
                let args = if ahead == 0 {
                    vec![
                        "merge".to_string(),
                        "--ff-only".to_string(),
                        upstream.to_string(),
                    ]
                } else {
                    vec![
                        "merge".to_string(),
                        "--no-edit".to_string(),
                        upstream.to_string(),
                    ]
                };
                match self.run_step(&args) {
                    LocalOutcome::Exited { success: true, .. } => {
                        let classification = if ahead == 0 {
                            self.notes.push(format!(
                                "fast-forwarded local branch to {upstream} (behind by {behind} commit(s))"
                            ));
                            PushSyncClassification::FastForwarded
                        } else {
                            self.notes.push(format!(
                                "merged {upstream} into local branch with a merge commit (remote ahead by {behind})"
                            ));
                            PushSyncClassification::Merged
                        };
                        SyncStepResult::Applied(classification)
                    }
                    LocalOutcome::Exited { success: false, .. } => {
                        let in_progress = detect_in_progress(&self.layout.gitdir);
                        if matches!(in_progress, Some(InProgress::Merge)) || self.has_unmerged() {
                            let kind = in_progress.unwrap_or(InProgress::Merge);
                            self.notes.push(format!(
                                "merge stopped on conflict ({}); stopping without push; resolve conflicts and commit the merge, then call continue_push_with_autosync",
                                kind.code()
                            ));
                            return SyncStepResult::Conflict(kind);
                        }
                        self.notes.push(format!("merge of {upstream} failed"));
                        SyncStepResult::Failed(format!("merge of {upstream} failed"))
                    }
                    LocalOutcome::Cancelled => SyncStepResult::Cancelled,
                    LocalOutcome::TimedOut { timeout } => {
                        SyncStepResult::Failed(format!("merge timed out after {timeout:?}"))
                    }
                    LocalOutcome::SpawnError(message) => {
                        SyncStepResult::Failed(format!("merge spawn failed: {message}"))
                    }
                }
            }
            PushSyncStrategy::Ask | PushSyncStrategy::Never => {
                SyncStepResult::Failed("internal: non-automatic strategy reached sync step".into())
            }
        }
    }

    fn run_push_loop(
        mut self,
        mut precheck: Precheck,
        upstream: Option<String>,
        mut sync_result: Option<PushSyncClassification>,
    ) -> PushSyncOutcome {
        let max_retries = self.options.max_push_retries.min(DEFAULT_MAX_PUSH_RETRIES);
        loop {
            if self.options.cancel.is_cancelled() {
                return self.finish(PushSyncClassification::Cancelled, PushSyncState::Idle);
            }
            self.push_attempts = self.push_attempts.saturating_add(1);
            match self.remote_push() {
                Ok(RemoteOutcome::Pushed) => {
                    self.pushed = true;
                    self.notes
                        .push(format!("push succeeded (attempt {})", self.push_attempts));
                    self.clear_persisted();
                    let classification = sync_result.unwrap_or(PushSyncClassification::Synced);
                    return self.finish(classification, PushSyncState::Idle);
                }
                Ok(RemoteOutcome::UpToDate) => {
                    self.notes.push("push: everything up-to-date".into());
                    self.clear_persisted();
                    let classification = sync_result.unwrap_or(PushSyncClassification::Synced);
                    return self.finish(classification, PushSyncState::Idle);
                }
                Ok(RemoteOutcome::Rejected { message }) => {
                    self.original_rejection
                        .get_or_insert_with(|| message.clone());
                    self.notes.push(format!(
                        "push rejected (attempt {}): {message}",
                        self.push_attempts
                    ));
                    match self.options.strategy {
                        PushSyncStrategy::Never => {
                            self.notes.push(
                                "strategy Never: preserving original push rejection; no automatic sync or retry"
                                    .into(),
                            );
                            return self
                                .finish(PushSyncClassification::PushRejected, PushSyncState::Idle);
                        }
                        PushSyncStrategy::Ask => {
                            self.notes.push(
                                "strategy Ask: remote may be ahead; awaiting explicit user confirmation before fetch/sync/retry"
                                    .into(),
                            );
                            return self.finish(
                                PushSyncClassification::NeedsConfirmation,
                                PushSyncState::Idle,
                            );
                        }
                        PushSyncStrategy::AutoRebase | PushSyncStrategy::AutoMerge => {}
                    }
                    if self.retries >= max_retries {
                        self.notes.push(format!(
                            "push still rejected after {} retries; stopping for manual resolution (never force)",
                            self.retries
                        ));
                        return self
                            .finish(PushSyncClassification::PushRejected, PushSyncState::Idle);
                    }
                    match self.remote_fetch() {
                        Ok(RemoteOutcome::Fetched | RemoteOutcome::UpToDate) => {}
                        Ok(RemoteOutcome::AuthFailed { message }) => {
                            self.notes.push(format!("fetch auth failed: {message}"));
                            return self
                                .finish(PushSyncClassification::AuthFailed, PushSyncState::Idle);
                        }
                        Ok(other) => {
                            self.notes
                                .push(format!("fetch failed: {}: {other:?}", other.kind()));
                            return self
                                .finish(PushSyncClassification::Failed, PushSyncState::Idle);
                        }
                        Err(RemoteError::Cancelled) => {
                            return self
                                .finish(PushSyncClassification::Cancelled, PushSyncState::Idle);
                        }
                        Err(err) => {
                            self.notes.push(format!("fetch failed: {err}"));
                            return self
                                .finish(PushSyncClassification::Failed, PushSyncState::Idle);
                        }
                    }
                    let Some(upstream) = upstream.clone() else {
                        self.notes
                            .push("no upstream tracking branch; cannot auto-sync".into());
                        return self.finish(PushSyncClassification::Failed, PushSyncState::Idle);
                    };
                    let Some((ahead, behind)) = self.ahead_behind(&upstream) else {
                        self.notes.push(format!(
                            "could not determine ahead/behind counts against {upstream}"
                        ));
                        return self.finish(PushSyncClassification::Failed, PushSyncState::Idle);
                    };
                    if behind == 0 {
                        self.notes.push(
                            "remote has no new commits after fetch; retrying push without rebase/merge"
                                .into(),
                        );
                        self.retries += 1;
                        continue;
                    }
                    if let Ok(fresh) = self.classify() {
                        precheck = fresh;
                    }
                    if precheck.dirty {
                        self.notes.push(format!(
                            "skipped-dirty: untracked={}, modified={}; refusing automatic rebase/merge on dirty worktree",
                            precheck.untracked, precheck.modified
                        ));
                        return self
                            .finish(PushSyncClassification::SkippedDirty, PushSyncState::Idle);
                    }
                    self.notes.push(format!(
                        "remote {upstream} ahead by {behind} commit(s), local ahead by {ahead}; applying {}",
                        self.options.strategy
                    ));
                    match self.apply_sync(&upstream, ahead, behind) {
                        SyncStepResult::Applied(classification) => {
                            sync_result = Some(classification);
                            self.retries += 1;
                            continue;
                        }
                        SyncStepResult::Published => {
                            return self.finish(
                                PushSyncClassification::WouldRewritePublished,
                                PushSyncState::Idle,
                            );
                        }
                        SyncStepResult::Conflict(kind) => {
                            let state = self.persist_conflict(kind, &upstream);
                            return self.finish(PushSyncClassification::Conflict, state);
                        }
                        SyncStepResult::Failed(message) => {
                            self.notes.push(message);
                            return self
                                .finish(PushSyncClassification::Failed, PushSyncState::Idle);
                        }
                        SyncStepResult::Cancelled => {
                            return self
                                .finish(PushSyncClassification::Cancelled, PushSyncState::Idle);
                        }
                    }
                }
                Ok(RemoteOutcome::AuthFailed { message }) => {
                    self.notes.push(format!("push auth failed: {message}"));
                    return self.finish(PushSyncClassification::AuthFailed, PushSyncState::Idle);
                }
                Ok(RemoteOutcome::Conflict { message }) => {
                    self.notes
                        .push(format!("push reported conflict: {message}"));
                    return self.finish(PushSyncClassification::Conflict, PushSyncState::Idle);
                }
                Ok(other) => {
                    self.notes.push(format!(
                        "push failed: {}: {}",
                        other.kind(),
                        remote_outcome_message(&other)
                    ));
                    return self.finish(PushSyncClassification::Failed, PushSyncState::Idle);
                }
                Err(RemoteError::Cancelled) => {
                    return self.finish(PushSyncClassification::Cancelled, PushSyncState::Idle);
                }
                Err(err) => {
                    self.notes.push(format!("push failed: {err}"));
                    return self.finish(PushSyncClassification::Failed, PushSyncState::Idle);
                }
            }
        }
    }

    fn run_fresh(mut self) -> PushSyncOutcome {
        if self.options.cancel.is_cancelled() {
            return self.finish(PushSyncClassification::Cancelled, PushSyncState::Idle);
        }
        let precheck = match self.classify() {
            Ok(precheck) => precheck,
            Err(PrecheckLookup::Failed(message)) => {
                self.notes.push(message);
                return self.finish(PushSyncClassification::Failed, PushSyncState::Idle);
            }
            Err(PrecheckLookup::Cancelled) => {
                return self.finish(PushSyncClassification::Cancelled, PushSyncState::Idle);
            }
        };
        let persisted = read_push_state(&self.layout.gitdir);
        if let Some(kind) = precheck.in_progress {
            if matches!(
                kind,
                InProgress::RebaseMerge | InProgress::RebaseApply | InProgress::Merge
            ) {
                let upstream = persisted_upstream(&persisted)
                    .or_else(|| self.resolve_upstream(&precheck))
                    .unwrap_or_else(|| format!("{}/{}", self.options.remote, "main"));
                let state = self.persist_conflict(kind, &upstream);
                self.notes.push(format!(
                    "repository already has {} in progress; stopping without push; resolve conflicts then call continue_push_with_autosync",
                    kind.code()
                ));
                return self.finish(PushSyncClassification::Conflict, state);
            }
            self.notes
                .push(format!("in-progress {} blocks push auto-sync", kind.code()));
            return self.finish(PushSyncClassification::SkippedPrecheck, PushSyncState::Idle);
        }
        if precheck.detached_head {
            self.notes
                .push("precheck: HEAD is detached; skipping push auto-sync".into());
            return self.finish(PushSyncClassification::SkippedPrecheck, PushSyncState::Idle);
        }
        if !persisted.is_idle() {
            self.notes.push(
                "clearing stale push sync conflict state (no rebase/merge in progress)".into(),
            );
            self.clear_persisted();
        }
        let upstream = self.resolve_upstream(&precheck);
        self.run_push_loop(precheck, upstream, None)
    }

    fn run_continue(mut self) -> PushSyncOutcome {
        if self.options.cancel.is_cancelled() {
            return self.finish(PushSyncClassification::Cancelled, PushSyncState::Idle);
        }
        let persisted = read_push_state(&self.layout.gitdir);
        let precheck = match self.classify() {
            Ok(precheck) => precheck,
            Err(PrecheckLookup::Failed(message)) => {
                self.notes.push(message);
                return self.finish(PushSyncClassification::Failed, PushSyncState::Idle);
            }
            Err(PrecheckLookup::Cancelled) => {
                return self.finish(PushSyncClassification::Cancelled, PushSyncState::Idle);
            }
        };
        let in_progress = detect_in_progress(&self.layout.gitdir);
        let sync_result;
        match in_progress {
            Some(kind @ (InProgress::RebaseMerge | InProgress::RebaseApply)) => {
                let args = vec!["rebase".to_string(), "--continue".to_string()];
                match self.run_step(&args) {
                    LocalOutcome::Exited { success: true, .. } => {
                        self.notes.push(format!(
                            "rebase --continue completed ({}); retrying push",
                            kind.code()
                        ));
                        sync_result = Some(PushSyncClassification::Rebased);
                    }
                    LocalOutcome::Exited { success: false, .. } => {
                        if let Some(still) = detect_in_progress(&self.layout.gitdir)
                            && matches!(still, InProgress::RebaseMerge | InProgress::RebaseApply)
                        {
                            let upstream = persisted_upstream(&persisted)
                                .or_else(|| self.resolve_upstream(&precheck))
                                .unwrap_or_else(|| format!("{}/{}", self.options.remote, "main"));
                            let state = self.persist_conflict(still, &upstream);
                            self.notes.push(format!(
                                "rebase --continue did not finish ({} still in progress); resolve conflicts and continue again",
                                still.code()
                            ));
                            return self.finish(PushSyncClassification::Conflict, state);
                        }
                        self.notes.push("rebase --continue failed".into());
                        return self.finish(PushSyncClassification::Failed, PushSyncState::Idle);
                    }
                    LocalOutcome::Cancelled => {
                        return self.finish(PushSyncClassification::Cancelled, PushSyncState::Idle);
                    }
                    LocalOutcome::TimedOut { timeout } => {
                        let upstream = persisted_upstream(&persisted)
                            .or_else(|| self.resolve_upstream(&precheck))
                            .unwrap_or_else(|| format!("{}/{}", self.options.remote, "main"));
                        let state = self.persist_conflict(kind, &upstream);
                        self.notes.push(format!(
                            "rebase --continue timed out after {timeout:?}; remaining in Conflict"
                        ));
                        return self.finish(PushSyncClassification::Conflict, state);
                    }
                    LocalOutcome::SpawnError(message) => {
                        self.notes
                            .push(format!("rebase --continue spawn failed: {message}"));
                        return self.finish(PushSyncClassification::Failed, PushSyncState::Idle);
                    }
                }
            }
            Some(InProgress::Merge) => {
                let upstream = persisted_upstream(&persisted)
                    .or_else(|| self.resolve_upstream(&precheck))
                    .unwrap_or_else(|| format!("{}/{}", self.options.remote, "main"));
                let state = self.persist_conflict(InProgress::Merge, &upstream);
                self.notes.push(
                    "merge conflict still in progress (MERGE_HEAD present); resolve conflicts and commit the merge, then call continue_push_with_autosync again"
                        .into(),
                );
                return self.finish(PushSyncClassification::Conflict, state);
            }
            Some(other) => {
                self.notes.push(format!(
                    "continue_push_with_autosync: in-progress {} is not a rebase or merge",
                    other.code()
                ));
                return self.finish(PushSyncClassification::SkippedPrecheck, persisted);
            }
            None => match &persisted {
                PushSyncState::Conflict { kind, .. } => {
                    sync_result = Some(match kind {
                        InProgress::Merge => PushSyncClassification::Merged,
                        _ => PushSyncClassification::Rebased,
                    });
                    self.notes.push(
                        "no rebase/merge remains in progress; assuming user finished resolving and retrying push"
                            .into(),
                    );
                }
                PushSyncState::Idle => {
                    self.notes.push(
                        "continue_push_with_autosync: no in-progress rebase/merge or pending conflict"
                            .into(),
                    );
                    return self.finish(PushSyncClassification::Failed, PushSyncState::Idle);
                }
            },
        }
        let precheck = match self.classify() {
            Ok(precheck) => precheck,
            Err(PrecheckLookup::Failed(message)) => {
                self.notes.push(message);
                return self.finish(PushSyncClassification::Failed, PushSyncState::Idle);
            }
            Err(PrecheckLookup::Cancelled) => {
                return self.finish(PushSyncClassification::Cancelled, PushSyncState::Idle);
            }
        };
        let upstream = persisted_upstream(&persisted).or_else(|| self.resolve_upstream(&precheck));
        self.clear_persisted();
        self.run_push_loop(precheck, upstream, sync_result)
    }
}

fn persisted_upstream(state: &PushSyncState) -> Option<String> {
    match state {
        PushSyncState::Idle => None,
        PushSyncState::Conflict { upstream, .. } => {
            (!upstream.is_empty()).then(|| upstream.clone())
        }
    }
}

fn remote_outcome_message(outcome: &RemoteOutcome) -> String {
    match outcome {
        RemoteOutcome::Rejected { message }
        | RemoteOutcome::AuthFailed { message }
        | RemoteOutcome::Conflict { message } => message.clone(),
        _ => outcome.kind().to_string(),
    }
}

fn command_has_force(argv: &[String]) -> bool {
    argv.iter().any(|arg| {
        arg == "--force"
            || arg == "-f"
            || arg == "--force-with-lease"
            || arg.starts_with("--force-with-lease=")
            || arg == "--force-if-includes"
    })
}
