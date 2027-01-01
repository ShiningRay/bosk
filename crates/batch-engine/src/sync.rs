//! Quick Sync 守护状态机（docs/plan.md §10.5，issue #52）。
//!
//! v1 使用**显式状态机 + 命名 stash**（不使用 `pull --rebase --autostash`），
//! 按用户描述的字面序列执行：
//!
//! 1. 工作区脏（untracked / 已修改）→ `git stash push -u -m "autobak:<时间戳>"`
//!    （命名 stash，标识与消息持久化到 gitdir 状态文件，崩溃后可寻回）；
//! 2. `git pull --progress --no-edit --rebase origin`；
//! 3. **仅当 rebase 干净完成** → 若本地领先 upstream 才
//!    `git push --progress origin HEAD`（无 upstream 跳过并标注 `no upstream`；
//!    不领先则不 push；绝不 force）；
//! 4. `git stash pop`（恢复本地改动；pop 冲突时 stash 保留不丢并转冲突状态）。
//!
//! 冲突分支：
//! - rebase 停止 → **不 pop stash** → 持久化 [`SyncState::Conflict`]
//!   （含 rebase 进行中状态与 stash 标识），结果 [`SyncClassification::Conflict`]；
//!   [`continue_sync`] 执行 `git rebase --continue`，成功后回到第 3 步
//!   （push 若领先）再 pop stash；[`abort_sync`] 执行 `git rebase --abort`
//!   后再 pop stash 恢复原状；
//! - push 被拒 → `fetch` → `rebase` → 重试 push 最多
//!   [`DEFAULT_MAX_PUSH_RETRIES`] 次（2 次），仍失败则停下交人工，绝不自动 force；
//! - 安全不变量：任何命令都不带 `--force` / `--force-with-lease`；不改写/删除
//!   分支；rebase 冲突时绝不 pop stash；stash 永远以 `autobak:<时间戳>` 命名。

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use git_engine::remote::{
    CredentialProvider, FetchOptions, GitRemote, PullOptions, PushOptions, RemoteError,
    RemoteEvent, RemoteOutcome, RunOptions,
};
use task_scheduler::CancelToken;

use crate::credentials::HostCredentialBroker;
use crate::layout::{RepoLayout, resolve_repo_layout};
use crate::local::{LocalOutcome, LocalRunOptions, run_git_local};
use crate::operation::{
    DEFAULT_REMOTE, GitCommand, PUSH_REFSPEC, SYNC_STASH_MESSAGE_PREFIX, PullStrategy,
};
use crate::precheck::{
    DirtyPolicy, InProgress, Precheck, PrecheckIssue, PrecheckOutcome, classify_repo,
    detect_in_progress,
};

/// 首次 push 被拒后允许的最大重试次数（每次重试 = fetch → rebase → push）。
pub const DEFAULT_MAX_PUSH_RETRIES: u8 = 2;
/// gitdir 下的 Quick Sync 持久化状态文件名（崩溃恢复用）。
pub const SYNC_STATE_FILE: &str = "bosk-sync-state";
/// 默认单条 git 命令超时。
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);
/// 日志捕获上限。
const MAX_SYNC_LOG_BYTES: usize = 256 * 1024;
const STATE_VERSION: &str = "1";

/// Quick Sync 结果分类（docs/plan.md §10.5）。
///
/// 主分类：`Synced` / `FastForwarded` / `Rebased` / `Conflict` /
/// `SkippedDirty` / `AuthFailed`；另含必要的失败/恢复分类（`SkippedNoUpstream`
/// 标注无 upstream、`PushRejected` 重试耗尽、`Aborted` 等）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyncClassification {
    /// 已同步：pull 无变化（或仅 push 本地领先提交）且工作区恢复。
    Synced,
    /// pull 快进到 upstream。
    FastForwarded,
    /// pull --rebase 将本地提交重放到 upstream 之上。
    Rebased,
    /// 需要人工处理冲突（rebase 冲突或 stash pop 冲突，stash 保留）。
    Conflict,
    /// 脏工作区按策略跳过（未执行任何 git 命令）。
    SkippedDirty,
    /// 无 upstream：跳过并标注 `no upstream`。
    SkippedNoUpstream,
    /// 其他预检问题（detached HEAD / submodule 脏 / 非 rebase 的进行中操作）跳过。
    SkippedPrecheck,
    /// 认证失败（pull / fetch / push 任一环节）。
    AuthFailed,
    /// push 被拒且 fetch → rebase 重试耗尽（绝不 force）。
    PushRejected,
    /// 其他失败（命令错误、超时等）。
    Failed,
    /// 用户取消（stash 保留可寻回）。
    Cancelled,
    /// 用户显式 `abort_sync` 取消 rebase 并恢复原状。
    Aborted,
}

impl SyncClassification {
    /// 稳定短标签（结果展示 / CSV / 断言）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::FastForwarded => "fast-forwarded",
            Self::Rebased => "rebased",
            Self::Conflict => "conflict",
            Self::SkippedDirty => "skipped-dirty",
            Self::SkippedNoUpstream => "skipped-no-upstream",
            Self::SkippedPrecheck => "skipped-precheck",
            Self::AuthFailed => "auth-failed",
            Self::PushRejected => "push-rejected",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Aborted => "aborted",
        }
    }

    /// 是否达成同步目标（Synced / FastForwarded / Rebased）。
    pub fn is_success(self) -> bool {
        matches!(self, Self::Synced | Self::FastForwarded | Self::Rebased)
    }

    /// 是否处于需要人工处理的冲突状态。
    pub fn is_conflict(self) -> bool {
        matches!(self, Self::Conflict)
    }
}

impl fmt::Display for SyncClassification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// 本次/待决 Quick Sync 的命名 stash 标识。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncStash {
    /// stash 提交 oid（`refs/stash` / `git stash list --format=%H`）。
    pub oid: String,
    /// 命名消息（`autobak:<时间戳>`）。
    pub message: String,
    /// 最近一次解析到的 stash ref（如 `stash@{0}`）；仅作寻回提示。
    pub ref_name: Option<String>,
}

impl SyncStash {
    /// 该消息是否符合命名 stash 约定（`autobak:` 前缀）。
    pub fn is_autobak(&self) -> bool {
        self.message.starts_with(SYNC_STASH_MESSAGE_PREFIX)
    }
}

/// 持久化到 gitdir 的 Quick Sync 状态（崩溃后可恢复）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SyncState {
    /// 无待决状态（完成或未开始）。
    #[default]
    Idle,
    /// stash 已创建但同步尚未收尾（瞬态；崩溃后可据此寻回 stash）。
    InProgress {
        /// 已创建的命名 stash。
        stash: Option<SyncStash>,
    },
    /// rebase 停在冲突，stash **未 pop**，等待 [`continue_sync`] / [`abort_sync`]。
    Conflict {
        /// 保留中的命名 stash（干净工作区同步时可能为 `None`）。
        stash: Option<SyncStash>,
        /// rebase 进行中状态（`rebase-merge` / `rebase-apply`）。
        rebase: InProgress,
    },
    /// stash pop 冲突：stash 保留不丢，工作区带冲突标记，交冲突面板人工处理。
    PopConflict {
        /// 保留中的命名 stash。
        stash: SyncStash,
    },
}

impl SyncState {
    /// 是否无待决状态。
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    /// 状态里记录的命名 stash。
    pub fn stash(&self) -> Option<&SyncStash> {
        match self {
            Self::Idle => None,
            Self::InProgress { stash } => stash.as_ref(),
            Self::Conflict { stash, .. } => stash.as_ref(),
            Self::PopConflict { stash } => Some(stash),
        }
    }

    /// rebase 进行中状态（仅 `Conflict`）。
    pub fn rebase(&self) -> Option<InProgress> {
        match self {
            Self::Conflict { rebase, .. } => Some(*rebase),
            _ => None,
        }
    }
}

/// 单仓库 Quick Sync 选项。
///
/// 默认 `dirty_policy = AutoStash`（单仓 Quick Sync 按字面序列自动 stash）；
/// 批量引擎的 `Operation::Sync` 仍遵循 §10.4 预检默认跳过（`SkippedDirty`），
/// 只有逐仓库设置 `DirtyPolicy::AutoStash` 才执行 stash 序列。
pub struct SyncOptions {
    /// 脏工作区策略（默认 [`DirtyPolicy::AutoStash`]）。
    pub dirty_policy: DirtyPolicy,
    /// git 可执行入口（默认 `git`）。
    pub git_binary: String,
    /// 追加 `-c key=value`（如清空 `credential.helper` 隔离系统 GCM）。
    pub extra_config: Vec<(String, String)>,
    /// 单条命令超时（默认 300s；`None` = 不限时）。
    pub timeout: Option<Duration>,
    /// 取消令牌。
    pub cancel: CancelToken,
    /// 凭据提供者（复用 `git-engine` 的 `GIT_ASKPASS` 桥；本调用内每主机缓存复用）。
    pub credential_provider: Option<Arc<dyn CredentialProvider>>,
    /// push 被拒后的最大重试次数（默认 2；状态机硬上限为 2）。
    pub max_push_retries: u8,
    /// 可选固定时间戳（毫秒）；`None` = 当前 Unix 毫秒。用于测试/审计。
    pub timestamp: Option<u64>,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            dirty_policy: DirtyPolicy::AutoStash,
            git_binary: "git".into(),
            extra_config: Vec::new(),
            timeout: Some(DEFAULT_TIMEOUT),
            cancel: CancelToken::new(),
            credential_provider: None,
            max_push_retries: DEFAULT_MAX_PUSH_RETRIES,
            timestamp: None,
        }
    }
}

impl fmt::Debug for SyncOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncOptions")
            .field("dirty_policy", &self.dirty_policy)
            .field("git_binary", &self.git_binary)
            .field("extra_config", &self.extra_config)
            .field("timeout", &self.timeout)
            .field("cancel", &self.cancel.is_cancelled())
            .field("credential_provider", &self.credential_provider.is_some())
            .field("max_push_retries", &self.max_push_retries)
            .field("timestamp", &self.timestamp)
            .finish()
    }
}

impl SyncOptions {
    /// 默认选项（`AutoStash`、`git`、300s 超时、push 重试 2 次）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置脏工作区策略。
    pub fn dirty_policy(mut self, policy: DirtyPolicy) -> Self {
        self.dirty_policy = policy;
        self
    }

    /// 覆盖 git 可执行入口。
    pub fn git_binary(mut self, binary: impl Into<String>) -> Self {
        self.git_binary = binary.into();
        self
    }

    /// 追加 `-c key=value`。
    pub fn extra_git_config(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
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

    /// push 被拒后的最大重试次数（plan 约定上限为 2，超出会被钳制为 2）。
    pub fn max_push_retries(mut self, retries: u8) -> Self {
        self.max_push_retries = retries.min(DEFAULT_MAX_PUSH_RETRIES);
        self
    }

    /// 固定 `autobak:<timestamp>` 的时间戳（毫秒；测试/审计用）。
    pub fn timestamp(mut self, timestamp: u64) -> Self {
        self.timestamp = Some(timestamp);
        self
    }
}

/// Quick Sync 单仓库结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    /// 仓库路径。
    pub repo: PathBuf,
    /// 结果分类。
    pub classification: SyncClassification,
    /// 当前持久化状态（成功/失败收尾后为 `Idle`；冲突时为 `Conflict`/`PopConflict`）。
    pub state: SyncState,
    /// 本次创建/沿用的命名 stash（即使已成功 pop 也保留标识供审计）。
    pub stash: Option<SyncStash>,
    /// stash 是否仍保留在 `git stash list`（冲突/取消时为 true）。
    pub stash_retained: bool,
    /// rebase 进行中状态（`Conflict` 时有值）。
    pub rebase_in_progress: Option<InProgress>,
    /// 实际执行 `git push` 的次数（含首次与重试）。
    pub push_attempts: u8,
    /// 是否成功 push 到远端。
    pub pushed: bool,
    /// 过程标注（如 `no upstream`、重试说明、冲突说明）。
    pub notes: Vec<String>,
    /// 实际执行的状态机命令序列（含重试；不含只读探针；绝不 force）。
    pub commands: Vec<GitCommand>,
    /// 详细日志（已脱敏 URL userinfo）。
    pub log: String,
    /// 总耗时。
    pub duration: Duration,
}

impl SyncOutcome {
    /// 是否达成同步目标。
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

    /// 构造预检阶段跳过/失败的 Sync 结果（批量引擎复用）。
    pub(crate) fn from_precheck_skip(
        repo: PathBuf,
        classification: SyncClassification,
        notes: Vec<String>,
        log: String,
        duration: Duration,
        rebase_in_progress: Option<InProgress>,
    ) -> Self {
        Self {
            repo,
            classification,
            state: SyncState::Idle,
            stash: None,
            stash_retained: false,
            rebase_in_progress,
            push_attempts: 0,
            pushed: false,
            notes,
            commands: Vec::new(),
            log,
            duration,
        }
    }
}

/// 单仓库 Quick Sync 入口（新同步）。
///
/// 行为遵循 docs/plan.md §10.5 字面序列：脏工作区按策略 `stash push -u -m
/// "autobak:<时间戳>"` → `pull --rebase` → 仅 rebase 干净完成且本地领先时才
/// `push` → `stash pop`。rebase 冲突时**不 pop stash**，返回
/// [`SyncClassification::Conflict`] 并持久化状态，后续用 [`continue_sync`] 或
/// [`abort_sync`] 收尾。
pub fn sync_repo(repo: &Path, options: &SyncOptions) -> SyncOutcome {
    let layout = resolve_repo_layout(repo);
    Runner::new(repo, layout, options).run_fresh()
}

/// 继续一个停在 rebase 冲突的 Quick Sync：`git rebase --continue` 成功后回到
/// 第 3 步（若本地领先则 push，push 被拒仍按 fetch → rebase 重试 ≤2 次），
/// 最后 `git stash pop` 恢复本地改动。
pub fn continue_sync(repo: &Path, options: &SyncOptions) -> SyncOutcome {
    let layout = resolve_repo_layout(repo);
    Runner::new(repo, layout, options).run_continue()
}

/// 中止一个停在 rebase 冲突的 Quick Sync：`git rebase --abort` 后执行
/// `git stash pop` 恢复同步前的脏工作区。
pub fn abort_sync(repo: &Path, options: &SyncOptions) -> SyncOutcome {
    let layout = resolve_repo_layout(repo);
    Runner::new(repo, layout, options).run_abort()
}

/// 读取仓库持久化的 Quick Sync 状态（状态文件不存在/无法解析时返回 `Idle`）。
pub fn sync_state(repo: &Path) -> SyncState {
    let layout = resolve_repo_layout(repo);
    read_sync_state(&layout.gitdir)
}

/// Quick Sync 状态文件路径（`<gitdir>/bosk-sync-state`）。
pub fn sync_state_path(repo: &Path) -> PathBuf {
    resolve_repo_layout(repo).gitdir.join(SYNC_STATE_FILE)
}

// ---------------------------------------------------------------------------
// 持久化状态文件（简单 key=value；零新增依赖）
// ---------------------------------------------------------------------------

fn read_sync_state(gitdir: &Path) -> SyncState {
    match fs::read_to_string(gitdir.join(SYNC_STATE_FILE)) {
        Ok(text) => parse_sync_state(&text),
        Err(_) => SyncState::Idle,
    }
}

fn parse_sync_state(text: &str) -> SyncState {
    let mut state_name = None;
    let mut stash_oid = None;
    let mut stash_message = None;
    let mut stash_ref = None;
    let mut rebase_name = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "state" => state_name = Some(value.trim().to_string()),
            "stash_oid" => stash_oid = Some(value.trim().to_string()),
            "stash_message" => stash_message = Some(value.trim().to_string()),
            "stash_ref" => stash_ref = Some(value.trim().to_string()),
            "rebase" => rebase_name = Some(value.trim().to_string()),
            _ => {}
        }
    }
    let stash = stash_oid.filter(|oid| !oid.is_empty()).map(|oid| SyncStash {
        oid,
        message: stash_message.unwrap_or_default(),
        ref_name: stash_ref.filter(|name| !name.is_empty()),
    });
    match state_name.as_deref() {
        Some("in_progress") => SyncState::InProgress { stash },
        Some("conflict") => {
            let rebase = match rebase_name.as_deref() {
                Some("rebase-apply") => InProgress::RebaseApply,
                _ => InProgress::RebaseMerge,
            };
            SyncState::Conflict { stash, rebase }
        }
        Some("pop_conflict") => match stash {
            Some(stash) => SyncState::PopConflict { stash },
            None => SyncState::Idle,
        },
        _ => SyncState::Idle,
    }
}

fn write_sync_state(gitdir: &Path, state: &SyncState) -> std::io::Result<()> {
    let path = gitdir.join(SYNC_STATE_FILE);
    if matches!(state, SyncState::Idle) {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
    }
    let mut text = format!("version={STATE_VERSION}\n");
    let (name, stash, rebase) = match state {
        SyncState::Idle => unreachable!("idle handled above"),
        SyncState::InProgress { stash } => ("in_progress", stash.as_ref(), None),
        SyncState::Conflict { stash, rebase } => ("conflict", stash.as_ref(), Some(*rebase)),
        SyncState::PopConflict { stash } => ("pop_conflict", Some(stash), None),
    };
    text.push_str(&format!("state={name}\n"));
    if let Some(rebase) = rebase {
        text.push_str(&format!("rebase={}\n", rebase.code()));
    }
    if let Some(stash) = stash {
        text.push_str(&format!("stash_oid={}\n", stash.oid));
        text.push_str(&format!("stash_message={}\n", stash.message));
        if let Some(ref_name) = &stash.ref_name {
            text.push_str(&format!("stash_ref={ref_name}\n"));
        }
    }
    text.push_str(&format!(
        "updated_at={}\n",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default()
    ));
    fs::write(path, text)
}

// ---------------------------------------------------------------------------
// 执行器
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum PopResult {
    Popped,
    Nothing,
    Conflict(SyncStash),
    Failed(String),
    Cancelled,
    TimedOut(Duration),
}

struct Runner<'a> {
    repo: &'a Path,
    layout: RepoLayout,
    options: &'a SyncOptions,
    broker: Option<Arc<HostCredentialBroker>>,
    log: String,
    commands: Vec<GitCommand>,
    notes: Vec<String>,
    push_attempts: u8,
    pushed: bool,
    stash: Option<SyncStash>,
    stash_retained: bool,
    started: Instant,
}

impl<'a> Runner<'a> {
    fn new(repo: &'a Path, layout: RepoLayout, options: &'a SyncOptions) -> Self {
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
            pushed: false,
            stash: None,
            stash_retained: false,
            started: Instant::now(),
        }
    }

    fn push_log(&mut self, text: &str) {
        if text.is_empty() || self.log.len() >= MAX_SYNC_LOG_BYTES {
            return;
        }
        let remaining = MAX_SYNC_LOG_BYTES - self.log.len();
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

    /// 只读探针（不进 `commands`/日志，不参与状态机序列）。
    fn run_aux(&self, args: &[&str]) -> LocalOutcome {
        run_git_local(self.repo, args, &self.local_opts())
    }

    /// 状态机本地命令（记录命令与输出到日志）。
    fn run_step(&mut self, args: &[String]) -> LocalOutcome {
        let command =
            GitCommand::new(args.to_vec()).with_extra_config(&self.options.extra_config);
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
            remote = remote.with_credential_provider(Arc::clone(broker) as Arc<dyn CredentialProvider>);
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

    fn remote_pull(&mut self) -> Result<RemoteOutcome, RemoteError> {
        let remote = self.remote();
        let opts = PullOptions {
            remote: DEFAULT_REMOTE.into(),
            branch: None,
            strategy: PullStrategy::Rebase,
            autostash: false,
        };
        let command = GitCommand::from_argv(remote.plan_pull(&opts));
        self.commands.push(command.clone());
        self.push_log(&format!("$ {command}"));
        let run = self.run_options();
        let mut events = Vec::new();
        let result = {
            let mut on_event = |event: RemoteEvent| match event {
                RemoteEvent::Progress(progress) => events.push(progress.raw),
                RemoteEvent::Log(line) => events.push(line),
            };
            remote.pull(opts, &run, &mut on_event)
        };
        for line in events {
            self.push_log(&line);
        }
        result
    }

    fn remote_push(&mut self) -> Result<RemoteOutcome, RemoteError> {
        let remote = self.remote();
        let opts = PushOptions {
            remote: DEFAULT_REMOTE.into(),
            branch: PUSH_REFSPEC.to_string(),
            remote_branch: None,
            set_upstream: false,
            // 红线：绝不隐式或自动 force（包括 --force-with-lease）。
            force_with_lease: false,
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
            remote: DEFAULT_REMOTE.into(),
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

    fn current_stash_oid(&self) -> Option<String> {
        match self.run_aux(&["rev-parse", "--verify", "refs/stash"]) {
            LocalOutcome::Exited {
                success: true,
                stdout,
                ..
            } => {
                let oid = stdout.trim().to_string();
                if oid.is_empty() { None } else { Some(oid) }
            }
            _ => None,
        }
    }

    /// 在 `git stash list` 中按 oid（优先）或命名消息定位 stash ref。
    fn find_stash_ref(&self, stash: &SyncStash) -> Option<String> {
        let LocalOutcome::Exited {
            success: true,
            stdout,
            ..
        } = self.run_aux(&["stash", "list", "--format=%H %gd %gs"])
        else {
            return None;
        };
        let mut by_message = None;
        for line in stdout.lines() {
            let mut fields = line.splitn(3, ' ');
            let Some(oid) = fields.next() else { continue };
            let Some(ref_name) = fields.next() else { continue };
            let subject = fields.next().unwrap_or("");
            if oid == stash.oid {
                return Some(ref_name.to_string());
            }
            if by_message.is_none() && !stash.message.is_empty() && subject.contains(&stash.message) {
                by_message = Some(ref_name.to_string());
            }
        }
        by_message
    }

    fn ahead_count(&self, upstream: &str) -> Option<usize> {
        let range = format!("{upstream}..HEAD");
        match self.run_aux(&["rev-list", "--count", &range]) {
            LocalOutcome::Exited {
                success: true,
                stdout,
                ..
            } => stdout.trim().parse::<usize>().ok(),
            _ => None,
        }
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

    fn persist(&mut self, state: &SyncState) {
        if let Err(err) = write_sync_state(&self.layout.gitdir, state) {
            self.notes
                .push(format!("failed to persist sync state: {err}"));
        }
    }

    fn clear_persisted(&mut self) {
        if let Err(err) = write_sync_state(&self.layout.gitdir, &SyncState::Idle) {
            self.notes
                .push(format!("failed to clear sync state: {err}"));
        }
    }

    fn finish(
        &mut self,
        classification: SyncClassification,
        state: SyncState,
        rebase_in_progress: Option<InProgress>,
    ) -> SyncOutcome {
        let log = git_engine::redact_url_credentials(&self.log);
        let notes = self
            .notes
            .iter()
            .map(|note| git_engine::redact_url_credentials(note))
            .collect();
        SyncOutcome {
            repo: self.repo.to_path_buf(),
            classification,
            state,
            stash: self.stash.clone(),
            stash_retained: self.stash_retained,
            rebase_in_progress,
            push_attempts: self.push_attempts,
            pushed: self.pushed,
            notes,
            commands: std::mem::take(&mut self.commands),
            log,
            duration: self.started.elapsed(),
        }
    }

    /// 取消/中断时保留 stash 与持久化状态（可恢复）。
    fn finish_retained(mut self, classification: SyncClassification) -> SyncOutcome {
        let state = if let Some(stash) = self.stash.clone() {
            self.stash_retained = true;
            let state = SyncState::InProgress {
                stash: Some(stash),
            };
            self.persist(&state);
            state
        } else {
            SyncState::InProgress { stash: None }
        };
        let rebase = detect_in_progress(&self.layout.gitdir);
        self.finish(classification, state, rebase)
    }

    /// rebase 冲突：持久化 `Conflict` 状态、**不 pop stash**。
    fn conflict_outcome(&mut self, kind: InProgress) -> SyncOutcome {
        let stash = self.stash.clone();
        self.stash_retained = stash.is_some();
        let state = SyncState::Conflict {
            stash,
            rebase: kind,
        };
        self.persist(&state);
        if self.stash_retained {
            self.notes.push(format!(
                "rebase stopped ({}) and repository marked Conflict; stash kept and NOT popped",
                kind.code()
            ));
        } else {
            self.notes.push(format!(
                "rebase stopped ({}) and repository marked Conflict",
                kind.code()
            ));
        }
        self.finish(SyncClassification::Conflict, state, Some(kind))
    }

    fn pop_stash_after(&mut self) -> PopResult {
        let Some(stash) = self.stash.clone() else {
            return PopResult::Nothing;
        };
        let Some(ref_name) = self.find_stash_ref(&stash) else {
            self.notes
                .push("named stash not found in stash list (already restored or removed)".into());
            self.stash_retained = false;
            return PopResult::Nothing;
        };
        if let Some(stored) = self.stash.as_mut() {
            stored.ref_name = Some(ref_name.clone());
        }
        // 仅当仍在栈顶（stash@{0}）时使用与 plan 一致的 `git stash pop`；
        // 否则显式指定解析出的 ref，避免误弹其他 stash。
        let args = if ref_name == "stash@{0}" {
            vec!["stash".to_string(), "pop".to_string()]
        } else {
            vec!["stash".to_string(), "pop".to_string(), ref_name.clone()]
        };
        match self.run_step(&args) {
            LocalOutcome::Exited { success: true, .. } => {
                self.stash_retained = false;
                self.notes.push(format!("stash restored ({ref_name})"));
                PopResult::Popped
            }
            LocalOutcome::Exited {
                success: false,
                stdout,
                stderr,
                ..
            } => {
                let still_present = self.find_stash_ref(&stash).is_some();
                if still_present {
                    self.stash_retained = true;
                }
                let combined = format!("{stdout}\n{stderr}");
                if self.has_unmerged()
                    || combined.contains("CONFLICT")
                    || combined.contains("The stash entry is kept")
                {
                    let stash = SyncStash {
                        ref_name: Some(ref_name),
                        ..stash
                    };
                    if still_present {
                        PopResult::Conflict(stash)
                    } else {
                        PopResult::Failed(
                            "stash pop reported conflict but stash entry is missing".into(),
                        )
                    }
                } else {
                    PopResult::Failed(if still_present {
                        format!("stash pop failed; stash retained ({ref_name})")
                    } else {
                        "stash pop failed; stash entry not found afterwards".into()
                    })
                }
            }
            LocalOutcome::Cancelled => PopResult::Cancelled,
            LocalOutcome::TimedOut { timeout } => PopResult::TimedOut(timeout),
            LocalOutcome::SpawnError(message) => {
                PopResult::Failed(format!("stash pop spawn failed: {message}"))
            }
        }
    }

    /// 第 4 步：恢复 stash 并收尾（成功/失败/认证失败都尽量恢复本地改动；
    /// pop 冲突时 stash 保留并转 `PopConflict` 冲突状态）。
    fn restore_and_finish(
        &mut self,
        classification: SyncClassification,
        rebase_in_progress: Option<InProgress>,
    ) -> SyncOutcome {
        match self.pop_stash_after() {
            PopResult::Popped | PopResult::Nothing => {
                self.stash_retained = false;
                self.clear_persisted();
                self.finish(classification, SyncState::Idle, rebase_in_progress)
            }
            PopResult::Conflict(stash) => {
                self.stash = Some(stash.clone());
                self.stash_retained = true;
                let state = SyncState::PopConflict { stash };
                self.persist(&state);
                self.notes.push(
                    "stash pop conflict: stash retained (not dropped); resolve conflicts in worktree"
                        .into(),
                );
                if classification != SyncClassification::Conflict {
                    self.notes.push(format!(
                        "before stash pop conflict, sync result was {}",
                        classification.label()
                    ));
                }
                self.finish(SyncClassification::Conflict, state, rebase_in_progress)
            }
            PopResult::Cancelled => {
                self.stash_retained = self.stash.is_some();
                let state = SyncState::InProgress {
                    stash: self.stash.clone(),
                };
                self.persist(&state);
                self.notes
                    .push("cancelled during stash pop; stash retained for recovery".into());
                self.finish(SyncClassification::Cancelled, state, rebase_in_progress)
            }
            PopResult::TimedOut(timeout) => {
                self.stash_retained = self.stash.is_some();
                let state = SyncState::InProgress {
                    stash: self.stash.clone(),
                };
                self.persist(&state);
                self.notes.push(format!(
                    "stash pop timed out after {timeout:?}; stash retained for recovery"
                ));
                let final_class = if classification.is_success()
                    || classification == SyncClassification::Aborted
                {
                    SyncClassification::Failed
                } else {
                    classification
                };
                self.finish(final_class, state, rebase_in_progress)
            }
            PopResult::Failed(message) => {
                self.stash_retained = self.stash.is_some();
                let state = SyncState::InProgress {
                    stash: self.stash.clone(),
                };
                self.persist(&state);
                self.notes.push(message);
                let final_class = if classification.is_success()
                    || classification == SyncClassification::Aborted
                {
                    SyncClassification::Failed
                } else {
                    classification
                };
                self.finish(final_class, state, rebase_in_progress)
            }
        }
    }

    /// 第 3 步：仅当本地领先 upstream 时 push；被拒则 fetch → rebase → 重试
    /// 最多 2 次（[`DEFAULT_MAX_PUSH_RETRIES`]）；绝不 force。
    fn push_phase(
        &mut self,
        base: SyncClassification,
        upstream: Option<String>,
    ) -> SyncClassification {
        let Some(upstream) = upstream else {
            self.notes.push("no upstream: skipped push".into());
            return base;
        };
        let ahead = self.ahead_count(&upstream);
        match ahead {
            Some(count) if count > 0 => {
                self.notes.push(format!(
                    "local branch is ahead of {upstream} by {count} commit(s): pushing"
                ));
            }
            Some(_) => {
                self.notes
                    .push(format!("no local commits ahead of {upstream}: skipped push"));
                return base;
            }
            None => {
                self.notes
                    .push(format!("could not determine ahead count vs {upstream}: skipped push"));
                return base;
            }
        }

        let mut retries_done: u8 = 0;
        let mut rebased_on_retry = false;
        loop {
            if self.options.cancel.is_cancelled() {
                return SyncClassification::Cancelled;
            }
            self.push_attempts = self.push_attempts.saturating_add(1);
            match self.remote_push() {
                Ok(RemoteOutcome::Pushed) => {
                    self.pushed = true;
                    self.notes
                        .push(format!("push succeeded (attempt {})", self.push_attempts));
                    return if rebased_on_retry {
                        SyncClassification::Rebased
                    } else {
                        base
                    };
                }
                Ok(RemoteOutcome::UpToDate) => {
                    self.notes.push("push: everything up-to-date".into());
                    return if rebased_on_retry {
                        SyncClassification::Rebased
                    } else {
                        base
                    };
                }
                Ok(RemoteOutcome::Rejected { message }) => {
                    self.notes.push(format!(
                        "push rejected (attempt {}): {message}",
                        self.push_attempts
                    ));
                    let max_retries = self
                        .options
                        .max_push_retries
                        .min(DEFAULT_MAX_PUSH_RETRIES);
                    if retries_done >= max_retries {
                        self.notes.push(format!(
                            "push still rejected after {} retries; stopping for manual resolution (never force)",
                            retries_done
                        ));
                        return SyncClassification::PushRejected;
                    }
                    retries_done += 1;
                    self.notes.push(format!(
                        "push retry {retries_done}/{}: fetch -> rebase -> retry push",
                        max_retries
                    ));
                    match self.remote_fetch() {
                        Ok(RemoteOutcome::Fetched | RemoteOutcome::UpToDate) => {}
                        Ok(RemoteOutcome::AuthFailed { message }) => {
                            self.notes.push(format!("fetch auth failed: {message}"));
                            return SyncClassification::AuthFailed;
                        }
                        Ok(other) => {
                            self.notes
                                .push(format!("fetch failed: {}: {other:?}", other.kind()));
                            return SyncClassification::Failed;
                        }
                        Err(RemoteError::Cancelled) => return SyncClassification::Cancelled,
                        Err(err) => {
                            self.notes.push(format!("fetch failed: {err}"));
                            return SyncClassification::Failed;
                        }
                    }
                    let rebase_args = vec!["rebase".to_string(), upstream.clone()];
                    match self.run_step(&rebase_args) {
                        LocalOutcome::Exited { success: true, .. } => {
                            rebased_on_retry = true;
                            self.notes
                                .push("rebase after rejected push succeeded".into());
                        }
                        LocalOutcome::Exited { success: false, .. } => {
                            if let Some(kind) = detect_in_progress(&self.layout.gitdir)
                                && matches!(
                                    kind,
                                    InProgress::RebaseMerge | InProgress::RebaseApply
                                )
                            {
                                self.notes.push(format!(
                                    "rebase stopped on conflict during push retry ({}); stash kept and NOT popped",
                                    kind.code()
                                ));
                                let state = SyncState::Conflict {
                                    stash: self.stash.clone(),
                                    rebase: kind,
                                };
                                self.stash_retained = self.stash.is_some();
                                self.persist(&state);
                                return SyncClassification::Conflict;
                            }
                            self.notes.push("rebase after rejected push failed".into());
                            return SyncClassification::Failed;
                        }
                        LocalOutcome::Cancelled => return SyncClassification::Cancelled,
                        LocalOutcome::TimedOut { timeout } => {
                            self.notes
                                .push(format!("rebase after rejected push timed out after {timeout:?}"));
                            return SyncClassification::Failed;
                        }
                        LocalOutcome::SpawnError(message) => {
                            self.notes
                                .push(format!("rebase after rejected push spawn failed: {message}"));
                            return SyncClassification::Failed;
                        }
                    }
                }
                Ok(RemoteOutcome::AuthFailed { message }) => {
                    self.notes.push(format!("push auth failed: {message}"));
                    return SyncClassification::AuthFailed;
                }
                Ok(other) => {
                    self.notes.push(format!(
                        "push failed: {}: {}",
                        other.kind(),
                        remote_outcome_message(&other)
                    ));
                    return SyncClassification::Failed;
                }
                Err(RemoteError::Cancelled) => return SyncClassification::Cancelled,
                Err(err) => {
                    self.notes.push(format!("push failed: {err}"));
                    return SyncClassification::Failed;
                }
            }
        }
    }

    fn run_fresh(mut self) -> SyncOutcome {
        if self.options.cancel.is_cancelled() {
            return self.finish(SyncClassification::Cancelled, SyncState::Idle, None);
        }
        let precheck = match self.classify() {
            Ok(precheck) => precheck,
            Err(PrecheckLookup::Failed(message)) => {
                self.notes.push(message);
                return self.finish(SyncClassification::Failed, SyncState::Idle, None);
            }
            Err(PrecheckLookup::Cancelled) => {
                return self.finish(SyncClassification::Cancelled, SyncState::Idle, None);
            }
        };
        let persisted = read_sync_state(&self.layout.gitdir);

        if let Some(kind) = precheck.in_progress {
            if matches!(
                kind,
                InProgress::RebaseMerge | InProgress::RebaseApply
            ) {
                let stash = persisted.stash().cloned();
                self.stash = stash.clone();
                self.stash_retained = stash.is_some();
                let state = SyncState::Conflict { stash, rebase: kind };
                self.notes.push(format!(
                    "repository already has {} in progress; use continue_sync or abort_sync (stash kept)",
                    kind.code()
                ));
                self.persist(&state);
                return self.finish(SyncClassification::Conflict, state, Some(kind));
            }
            self.notes
                .push(format!("in-progress {} blocks sync", kind.code()));
            return self.finish(SyncClassification::SkippedPrecheck, persisted, Some(kind));
        }
        if let SyncState::PopConflict { stash } = persisted.clone() {
            self.stash = Some(stash.clone());
            self.stash_retained = true;
            self.notes.push(
                "previous stash pop conflict is pending: resolve conflicts in worktree (stash retained)"
                    .into(),
            );
            return self.finish(SyncClassification::Conflict, persisted, None);
        }
        if precheck.no_upstream {
            self.notes.push("no upstream: skipped sync".into());
            return self.finish(SyncClassification::SkippedNoUpstream, SyncState::Idle, None);
        }
        if precheck.detached_head || precheck.submodule_dirty {
            for issue in precheck.issues() {
                if !matches!(issue, PrecheckIssue::Dirty { .. }) {
                    self.notes.push(format!("precheck: {issue}"));
                }
            }
            return self.finish(SyncClassification::SkippedPrecheck, SyncState::Idle, None);
        }

        let need_stash = match (precheck.dirty, self.options.dirty_policy) {
            (false, _) => false,
            (true, DirtyPolicy::AutoStash) => true,
            (true, DirtyPolicy::Skip) => {
                self.notes.push(format!(
                    "skipped-dirty: untracked={}, modified={}",
                    precheck.untracked, precheck.modified
                ));
                return self.finish(SyncClassification::SkippedDirty, SyncState::Idle, None);
            }
            (true, DirtyPolicy::Fail) => {
                self.notes.push(format!(
                    "dirty working tree rejected by policy: untracked={}, modified={}",
                    precheck.untracked, precheck.modified
                ));
                return self.finish(SyncClassification::Failed, SyncState::Idle, None);
            }
        };

        // 1) 有本地改动 → 命名 stash（autobak:<时间戳>）。
        if need_stash {
            let timestamp = self.options.timestamp.unwrap_or_else(now_unix_millis);
            let message = format!("{SYNC_STASH_MESSAGE_PREFIX}{timestamp}");
            let args = vec![
                "stash".to_string(),
                "push".to_string(),
                "-u".to_string(),
                "-m".to_string(),
                message.clone(),
            ];
            match self.run_step(&args) {
                LocalOutcome::Exited {
                    success: true,
                    stdout,
                    stderr,
                    ..
                } => {
                    if stdout.contains("No local changes to save")
                        || stderr.contains("No local changes to save")
                    {
                        self.notes.push("stash: no local changes to save".into());
                    } else {
                        let Some(oid) = self.current_stash_oid() else {
                            self.notes.push(
                                "stash push succeeded but refs/stash oid could not be read; stopping"
                                    .into(),
                            );
                            return self.finish(SyncClassification::Failed, SyncState::Idle, None);
                        };
                        let stash = SyncStash {
                            oid,
                            message,
                            ref_name: Some("stash@{0}".into()),
                        };
                        self.stash = Some(stash.clone());
                        self.stash_retained = true;
                        self.persist(&SyncState::InProgress {
                            stash: Some(stash),
                        });
                    }
                }
                LocalOutcome::Exited { success: false, .. } => {
                    self.notes.push("stash push failed; nothing changed".into());
                    return self.finish(SyncClassification::Failed, SyncState::Idle, None);
                }
                LocalOutcome::Cancelled => {
                    return self.finish(SyncClassification::Cancelled, SyncState::Idle, None);
                }
                LocalOutcome::TimedOut { timeout } => {
                    self.notes.push(format!(
                        "stash push timed out after {timeout:?}; stopping"
                    ));
                    return self.finish(SyncClassification::Failed, SyncState::Idle, None);
                }
                LocalOutcome::SpawnError(message) => {
                    self.notes
                        .push(format!("stash push spawn failed: {message}"));
                    return self.finish(SyncClassification::Failed, SyncState::Idle, None);
                }
            }
        }

        // 2) git pull --rebase。
        let upstream = precheck.upstream.clone();
        let base = match self.remote_pull() {
            Ok(RemoteOutcome::Rebased) => SyncClassification::Rebased,
            Ok(RemoteOutcome::FastForward) => SyncClassification::FastForwarded,
            Ok(
                RemoteOutcome::UpToDate
                | RemoteOutcome::Fetched
                | RemoteOutcome::Merged
                | RemoteOutcome::Pushed,
            ) => SyncClassification::Synced,
            Ok(RemoteOutcome::Conflict { message }) => {
                let kind =
                    detect_in_progress(&self.layout.gitdir).unwrap_or(InProgress::RebaseMerge);
                self.notes.push(format!("pull --rebase conflict: {message}"));
                return self.conflict_outcome(kind);
            }
            Ok(RemoteOutcome::AuthFailed { message }) => {
                self.notes.push(format!("pull auth failed: {message}"));
                return self.restore_and_finish(SyncClassification::AuthFailed, None);
            }
            Ok(RemoteOutcome::Rejected { message }) => {
                self.notes.push(format!("pull rejected: {message}"));
                return self.restore_and_finish(SyncClassification::Failed, None);
            }
            Err(RemoteError::Cancelled) => {
                self.notes
                    .push("cancelled during pull --rebase; stash retained".into());
                return self.finish_retained(SyncClassification::Cancelled);
            }
            Err(err) => {
                if let Some(kind) = detect_in_progress(&self.layout.gitdir)
                    && matches!(
                        kind,
                        InProgress::RebaseMerge | InProgress::RebaseApply
                    )
                {
                    self.notes.push(format!("pull --rebase stopped: {err}"));
                    return self.conflict_outcome(kind);
                }
                self.notes.push(format!("pull --rebase failed: {err}"));
                return self.restore_and_finish(SyncClassification::Failed, None);
            }
        };

        // 3) 仅当 rebase 干净完成 → 若本地领先则 push（被拒重试 ≤2 次，不 force）。
        let classification = self.push_phase(base, upstream);
        if classification == SyncClassification::Conflict {
            let state = read_sync_state(&self.layout.gitdir);
            let rebase = detect_in_progress(&self.layout.gitdir);
            return self.finish(SyncClassification::Conflict, state, rebase);
        }
        if classification == SyncClassification::Cancelled {
            return self.finish_retained(SyncClassification::Cancelled);
        }

        // 4) git stash pop（冲突时 stash 保留不丢并转冲突状态）。
        self.restore_and_finish(classification, None)
    }

    fn run_continue(mut self) -> SyncOutcome {
        if self.options.cancel.is_cancelled() {
            return self.finish(SyncClassification::Cancelled, SyncState::Idle, None);
        }
        let precheck = match self.classify() {
            Ok(precheck) => Some(precheck),
            Err(PrecheckLookup::Failed(message)) => {
                self.notes.push(message);
                None
            }
            Err(PrecheckLookup::Cancelled) => {
                return self.finish(SyncClassification::Cancelled, SyncState::Idle, None);
            }
        };
        let persisted = read_sync_state(&self.layout.gitdir);
        let stash = persisted.stash().cloned();
        self.stash = stash.clone();
        self.stash_retained = stash.is_some();
        let in_progress = detect_in_progress(&self.layout.gitdir)
            .or_else(|| precheck.as_ref().and_then(|p| p.in_progress));
        let Some(kind) = in_progress else {
            if let SyncState::PopConflict { .. } = persisted {
                self.notes.push(
                    "continue_sync: stash pop conflict is pending; resolve conflicts manually (stash retained)"
                        .into(),
                );
                return self.finish(SyncClassification::Conflict, persisted, None);
            }
            self.notes
                .push("continue_sync: no rebase in progress".into());
            return self.finish(SyncClassification::Failed, SyncState::Idle, None);
        };
        if !matches!(kind, InProgress::RebaseMerge | InProgress::RebaseApply) {
            self.notes.push(format!(
                "continue_sync: in-progress {} is not a rebase; nothing continued",
                kind.code()
            ));
            return self.finish(SyncClassification::Failed, persisted, Some(kind));
        }
        let cont = self.run_step(&["rebase".to_string(), "--continue".to_string()]);
        match cont {
            LocalOutcome::Exited { success: true, .. } => {
                self.notes
                    .push("rebase --continue completed; returning to push/stash-pop steps".into());
            }
            LocalOutcome::Exited { success: false, .. } => {
                if let Some(still) = detect_in_progress(&self.layout.gitdir)
                    && matches!(
                        still,
                        InProgress::RebaseMerge | InProgress::RebaseApply
                    )
                {
                    let state = SyncState::Conflict {
                        stash: stash.clone(),
                        rebase: still,
                    };
                    self.stash_retained = stash.is_some();
                    self.persist(&state);
                    self.notes.push(format!(
                        "rebase --continue did not finish ({} still in progress); stash kept and NOT popped",
                        still.code()
                    ));
                    return self.finish(SyncClassification::Conflict, state, Some(still));
                }
                self.notes.push("rebase --continue failed".into());
                return self.restore_and_finish(SyncClassification::Failed, None);
            }
            LocalOutcome::Cancelled => {
                return self.finish_retained(SyncClassification::Cancelled);
            }
            LocalOutcome::TimedOut { timeout } => {
                let state = SyncState::Conflict {
                    stash: stash.clone(),
                    rebase: kind,
                };
                self.stash_retained = stash.is_some();
                self.persist(&state);
                self.notes.push(format!(
                    "rebase --continue timed out after {timeout:?}; remaining in Conflict"
                ));
                return self.finish(SyncClassification::Conflict, state, Some(kind));
            }
            LocalOutcome::SpawnError(message) => {
                self.notes
                    .push(format!("rebase --continue spawn failed: {message}"));
                return self.restore_and_finish(SyncClassification::Failed, None);
            }
        }

        // rebase 完成：刷新 upstream 信息并进入第 3 步（push 若领先）。
        let upstream = match self.classify() {
            Ok(refreshed) => refreshed.upstream,
            Err(PrecheckLookup::Cancelled) => {
                return self.finish_retained(SyncClassification::Cancelled);
            }
            Err(PrecheckLookup::Failed(message)) => {
                self.notes.push(format!(
                    "post-continue precheck failed ({message}); falling back to persisted upstream"
                ));
                None
            }
        };
        if let Some(stash) = stash.clone() {
            self.persist(&SyncState::InProgress {
                stash: Some(stash),
            });
        }
        let classification = self.push_phase(SyncClassification::Rebased, upstream);
        if classification == SyncClassification::Conflict {
            let state = read_sync_state(&self.layout.gitdir);
            let rebase = detect_in_progress(&self.layout.gitdir);
            return self.finish(SyncClassification::Conflict, state, rebase);
        }
        if classification == SyncClassification::Cancelled {
            return self.finish_retained(SyncClassification::Cancelled);
        }
        self.restore_and_finish(classification, None)
    }

    fn run_abort(mut self) -> SyncOutcome {
        if self.options.cancel.is_cancelled() {
            return self.finish(SyncClassification::Cancelled, SyncState::Idle, None);
        }
        let persisted = read_sync_state(&self.layout.gitdir);
        let stash = persisted.stash().cloned();
        self.stash = stash;
        self.stash_retained = self.stash.is_some();
        let in_progress = detect_in_progress(&self.layout.gitdir);
        match in_progress {
            Some(kind) if matches!(kind, InProgress::RebaseMerge | InProgress::RebaseApply) => {
                match self.run_step(&["rebase".to_string(), "--abort".to_string()]) {
                    LocalOutcome::Exited { success: true, .. } => {
                        self.notes
                            .push(format!("rebase --abort completed ({})", kind.code()));
                        self.restore_and_finish(SyncClassification::Aborted, None)
                    }
                    LocalOutcome::Exited { success: false, .. } => {
                        self.notes.push("rebase --abort failed".into());
                        self.finish(SyncClassification::Failed, persisted, Some(kind))
                    }
                    LocalOutcome::Cancelled => {
                        self.finish_retained(SyncClassification::Cancelled)
                    }
                    LocalOutcome::TimedOut { timeout } => {
                        self.notes
                            .push(format!("rebase --abort timed out after {timeout:?}"));
                        self.finish(SyncClassification::Failed, persisted, Some(kind))
                    }
                    LocalOutcome::SpawnError(message) => {
                        self.notes
                            .push(format!("rebase --abort spawn failed: {message}"));
                        self.finish(SyncClassification::Failed, persisted, Some(kind))
                    }
                }
            }
            Some(kind) => {
                self.notes.push(format!(
                    "abort_sync: in-progress {} is not a rebase",
                    kind.code()
                ));
                self.finish(SyncClassification::Failed, persisted, Some(kind))
            }
            None => match persisted {
                SyncState::InProgress { stash } => {
                    if stash.is_some() {
                        self.notes
                            .push("no rebase in progress; restoring retained stash".into());
                        self.restore_and_finish(SyncClassification::Aborted, None)
                    } else {
                        self.notes
                            .push("abort_sync: no rebase or pending sync in progress".into());
                        self.finish(SyncClassification::Failed, SyncState::Idle, None)
                    }
                }
                SyncState::PopConflict { .. } => {
                    self.notes.push(
                        "abort_sync cannot resolve a stash pop conflict automatically; resolve conflicts manually (stash retained)"
                            .into(),
                    );
                    self.finish(SyncClassification::Failed, persisted, None)
                }
                SyncState::Idle | SyncState::Conflict { .. } => {
                    self.notes
                        .push("abort_sync: no rebase or pending sync in progress".into());
                    self.finish(SyncClassification::Failed, SyncState::Idle, None)
                }
            },
        }
    }
}

enum PrecheckLookup {
    Failed(String),
    Cancelled,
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

fn now_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}
