//! 批量操作面板的纯状态模型（无 GPUI 依赖）。
//!
//! 该模型直接复用 `batch-engine` 公开 API（`BatchEngine` / `dry_run` /
//! `start` / `retry_failed` / `evaluate_precheck` / `Operation::plan`），
//! 负责：
//! - 仓库选择集（显式勾选；只来自 Workspace 扫描 / 活动标签 / 手动加入，
//!   绝不隐式扩展）；
//! - Operation 选择（Fetch / Pull 三策略 / Push〔逐仓显式 force-with-lease〕
//!   / Sync / Status / Stash）与「批量三不」；
//! - dry-run 预检表（分类器五类问题 + 逐仓策略改写 + 精确命令序列）；
//! - 后台运行（`BatchEngine::start`，事件回调在独立泵线程，批流 ≤30/s）
//!   与取消句柄；
//! - 结果表、可展开日志、重试失败项、CSV 导出与 Quick Sync 冲突提示。
//!
//! GPUI 面板（[`super::view`]）只负责渲染与转发点击；全部业务逻辑与真实
//! git 全链路测试都直接驱动本模型。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use batch_engine::{
    AUTOSTASH_MESSAGE, BatchEngine, BatchEvent, BatchOutcome, BatchReport, BatchRequest,
    BatchStatus, BatchTask, DirtyPolicy, DryRunReport, GitCommand, IssuePolicy, Operation,
    Precheck, PrecheckDecision, PrecheckIssue, PrecheckRow, PullStrategy, RepoPolicy, SyncState,
};
use task_scheduler::CancelToken;

use crate::repo_list::{display_path, path_key};

/// 批量事件回调在任意滚动 1 秒内的上限（与 batch-engine 契约一致）。
pub const BATCH_EVENT_CALLBACKS_PER_SECOND: usize = 30;
/// 默认 CSV 导出路径（面板输入框初始值；用户可改）。
pub fn default_csv_path() -> PathBuf {
    std::env::temp_dir().join(format!("bosk-batch-report-{}.csv", std::process::id()))
}

/// 批量面板配置（构造 `BatchEngine` 与默认 CSV 路径）。
#[derive(Debug, Clone)]
pub struct BatchUiConfig {
    /// 全局并发上限（默认 6，与 batch-engine 一致）。
    pub max_concurrency: usize,
    /// 事件批流窗口（默认 33ms；实际回调另受滚动 1 秒 ≤30 次约束）。
    pub event_window: Duration,
    /// git 可执行入口（默认 `git`）。
    pub git_binary: String,
    /// 单条 git 命令超时（`None` = 不限时）。
    pub timeout: Option<Duration>,
    /// 默认 CSV 导出路径。
    pub csv_path: PathBuf,
}

impl Default for BatchUiConfig {
    fn default() -> Self {
        Self {
            max_concurrency: batch_engine::DEFAULT_MAX_CONCURRENCY,
            event_window: batch_engine::DEFAULT_EVENT_WINDOW,
            git_binary: "git".to_string(),
            timeout: Some(batch_engine::DEFAULT_COMMAND_TIMEOUT),
            csv_path: default_csv_path(),
        }
    }
}

/// 面板可选操作（Pull 按策略拆成三项；Push 的 force-with-lease 逐仓控制）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OperationChoice {
    #[default]
    Fetch,
    PullFfOnly,
    PullRebase,
    PullMerge,
    Push,
    Sync,
    Status,
    Stash,
}

impl OperationChoice {
    /// 全部可选操作（工具栏顺序）。
    pub const ALL: [Self; 8] = [
        Self::Fetch,
        Self::PullFfOnly,
        Self::PullRebase,
        Self::PullMerge,
        Self::Push,
        Self::Sync,
        Self::Status,
        Self::Stash,
    ];

    /// 展示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Fetch => "Fetch",
            Self::PullFfOnly => "Pull (ff-only)",
            Self::PullRebase => "Pull (rebase)",
            Self::PullMerge => "Pull (merge)",
            Self::Push => "Push",
            Self::Sync => "Sync",
            Self::Status => "Status",
            Self::Stash => "Stash",
        }
    }

    /// 稳定元素 id 后缀。
    pub fn key(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::PullFfOnly => "pull-ff",
            Self::PullRebase => "pull-rebase",
            Self::PullMerge => "pull-merge",
            Self::Push => "push",
            Self::Sync => "sync",
            Self::Status => "status",
            Self::Stash => "stash",
        }
    }

    /// 基础 Operation（Push 永远是不带 force 的安全默认）。
    pub fn base_operation(self) -> Operation {
        match self {
            Self::Fetch => Operation::Fetch,
            Self::PullFfOnly => Operation::pull(PullStrategy::FfOnly),
            Self::PullRebase => Operation::pull(PullStrategy::Rebase),
            Self::PullMerge => Operation::pull(PullStrategy::Merge),
            Self::Push => Operation::push(),
            Self::Sync => Operation::Sync,
            Self::Status => Operation::Status,
            Self::Stash => Operation::Stash,
        }
    }

    /// 该仓库实际使用的 Operation（只有 Push 且该仓显式开启时才带 force）。
    pub fn operation_for(self, force_with_lease: bool) -> Operation {
        match self {
            Self::Push => Operation::Push { force_with_lease },
            other => other.base_operation(),
        }
    }
}

/// 预检问题种类（逐仓策略改写的键）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IssueKind {
    Dirty,
    DetachedHead,
    InProgress,
    NoUpstream,
    SubmoduleDirty,
}

impl IssueKind {
    /// 稳定 code（与 `PrecheckIssue::code` 一致）。
    pub fn code(self) -> &'static str {
        match self {
            Self::Dirty => "dirty",
            Self::DetachedHead => "detached_head",
            Self::InProgress => "in_progress",
            Self::NoUpstream => "no_upstream",
            Self::SubmoduleDirty => "submodule_dirty",
        }
    }

    /// 由 `PrecheckIssue` 映射。
    pub fn from_issue(issue: &PrecheckIssue) -> Self {
        match issue {
            PrecheckIssue::Dirty { .. } => Self::Dirty,
            PrecheckIssue::DetachedHead => Self::DetachedHead,
            PrecheckIssue::InProgress(_) => Self::InProgress,
            PrecheckIssue::NoUpstream => Self::NoUpstream,
            PrecheckIssue::SubmoduleDirty => Self::SubmoduleDirty,
        }
    }
}

/// 脏工作区策略展示名。
pub fn dirty_policy_label(policy: DirtyPolicy) -> &'static str {
    match policy {
        DirtyPolicy::Skip => "Skip",
        DirtyPolicy::AutoStash => "AutoStash",
        DirtyPolicy::Fail => "Fail",
    }
}

/// 其他问题策略展示名。
pub fn issue_policy_label(policy: IssuePolicy) -> &'static str {
    match policy {
        IssuePolicy::Skip => "Skip",
        IssuePolicy::Fail => "Fail",
    }
}

/// 预检表一行（UI 展示快照；也用于 DataTable delegate）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrecheckDisplayRow {
    /// 仓库路径。
    pub repo: PathBuf,
    /// 仓库名。
    pub repo_name: String,
    /// 展示路径（`/` 分隔）。
    pub repo_display: String,
    /// 检测到的预检问题（`code: detail`）。
    pub issues: Vec<String>,
    /// 检测到的问题种类（策略按钮按此渲染）。
    pub issue_kinds: Vec<IssueKind>,
    /// 决策标签：`Run` / `RunWithAutoStash` / `Skip` / `Fail`。
    pub decision: String,
    /// 决策详情（跳过/失败原因；通过时为空）。
    pub decision_detail: String,
    /// dry-run 精确命令（`shell_display`）；跳过/失败为空。
    pub commands: Vec<String>,
    /// 当前脏工作区策略。
    pub dirty_policy: DirtyPolicy,
    /// 逐问题策略 chip：`(问题种类, 展示标签)`。
    pub policy_chips: Vec<(IssueKind, String)>,
}

/// 结果表一行（UI 展示快照）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultDisplayRow {
    /// 仓库路径。
    pub repo: PathBuf,
    /// 仓库名。
    pub repo_name: String,
    /// 展示路径。
    pub repo_display: String,
    /// 操作展示名。
    pub operation: String,
    /// 结果标签（Sync 用分类标签，如 `conflict`；其他用 `success/failed/skipped/cancelled`）。
    pub result: String,
    /// 基础状态标签。
    pub status_label: String,
    /// Quick Sync 冲突（Conflict / PopConflict）。
    pub is_conflict: bool,
    /// 耗时展示（毫秒三位小数）。
    pub duration: String,
    /// 错误/跳过摘要。
    pub summary: String,
    /// 日志是否展开。
    pub log_expanded: bool,
    /// 是否为运行中的实时行（尚未收到最终报告）。
    pub is_live: bool,
}

/// Quick Sync 冲突提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictNotice {
    /// 仓库路径。
    pub repo: PathBuf,
    /// 展示路径。
    pub repo_display: String,
    /// `conflict`（rebase 冲突）或 `pop_conflict`（stash pop 冲突）。
    pub kind: &'static str,
    /// 摘要（分类 + notes）。
    pub detail: String,
}

/// 运行阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchPhase {
    Idle,
    DryRunning,
    Running,
    Retrying,
}

/// 判断结果是否处于 Quick Sync 冲突（Conflict / PopConflict）。
pub fn conflict_kind(outcome: &BatchOutcome) -> Option<&'static str> {
    let sync = outcome.sync.as_ref()?;
    if matches!(sync.state, SyncState::PopConflict { .. }) {
        Some("pop_conflict")
    } else if sync.classification.is_conflict() || matches!(sync.state, SyncState::Conflict { .. })
    {
        Some("conflict")
    } else {
        None
    }
}

/// 由预检决策得到 dry-run 精确命令序列（与 batch-engine 的 `row_from_precheck` 同构）。
pub fn commands_for_decision(
    operation: &Operation,
    decision: &PrecheckDecision,
) -> Vec<GitCommand> {
    match decision {
        PrecheckDecision::Run => operation.plan(),
        PrecheckDecision::RunWithAutoStash { .. } => {
            if matches!(operation, Operation::Sync) {
                operation.plan()
            } else {
                let mut commands = vec![GitCommand::new([
                    "stash",
                    "push",
                    "--include-untracked",
                    "--message",
                    AUTOSTASH_MESSAGE,
                ])];
                commands.extend(operation.plan());
                commands.push(GitCommand::new(["stash", "pop"]));
                commands
            }
        }
        PrecheckDecision::Skip { .. } | PrecheckDecision::Fail { .. } => Vec::new(),
    }
}

fn decision_label(decision: &PrecheckDecision) -> (&'static str, String) {
    match decision {
        PrecheckDecision::Run => ("Run", String::new()),
        PrecheckDecision::RunWithAutoStash { .. } => ("RunWithAutoStash", String::new()),
        PrecheckDecision::Skip { reason, .. } => ("Skip", reason.clone()),
        PrecheckDecision::Fail { error, .. } => ("Fail", error.clone()),
    }
}

fn repo_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| display_path(path))
}

fn format_duration_ms(duration: Duration) -> String {
    format!("{:.3}ms", duration.as_secs_f64() * 1000.0)
}

enum WorkerMessage {
    Events {
        at: Instant,
        events: Vec<BatchEvent>,
    },
    DryRunFinished {
        seq: u64,
        report: DryRunReport,
    },
    RunFinished(BatchReport),
    RetryFinished(BatchReport),
}

/// 批量操作 UI 状态模型（所有方法可在无 GPUI 测试中直接驱动）。
pub struct BatchUiModel {
    engine: BatchEngine,
    config: BatchUiConfig,
    available: Vec<PathBuf>,
    active_repo: Option<PathBuf>,
    active_seeded: bool,
    selected: Vec<PathBuf>,
    operation: OperationChoice,
    force_with_lease: HashMap<String, bool>,
    policies: HashMap<String, RepoPolicy>,
    dry_run: Option<DryRunReport>,
    phase: BatchPhase,
    report: Option<BatchReport>,
    live_outcomes: Vec<BatchOutcome>,
    started_repos: Vec<PathBuf>,
    progress_total: usize,
    progress_done: usize,
    events_applied: usize,
    event_callback_times: Vec<Instant>,
    receiver: Option<Receiver<WorkerMessage>>,
    cancel: Option<CancelToken>,
    cancel_requested: bool,
    expanded_logs: std::collections::HashSet<String>,
    csv_path: PathBuf,
    notice: Option<String>,
    error: Option<String>,
    dry_run_seq: u64,
}

impl BatchUiModel {
    /// 按配置构造引擎与模型。
    pub fn new(config: BatchUiConfig) -> Result<Self, String> {
        let engine = BatchEngine::builder()
            .git_binary(config.git_binary.clone())
            .max_concurrency(config.max_concurrency)
            .event_window(config.event_window)
            .timeout(config.timeout)
            .build()
            .map_err(|err| format!("初始化批量引擎失败：{err}"))?;
        let csv_path = config.csv_path.clone();
        Ok(Self {
            engine,
            config,
            available: Vec::new(),
            active_repo: None,
            active_seeded: false,
            selected: Vec::new(),
            operation: OperationChoice::default(),
            force_with_lease: HashMap::new(),
            policies: HashMap::new(),
            dry_run: None,
            phase: BatchPhase::Idle,
            report: None,
            live_outcomes: Vec::new(),
            started_repos: Vec::new(),
            progress_total: 0,
            progress_done: 0,
            events_applied: 0,
            event_callback_times: Vec::new(),
            receiver: None,
            cancel: None,
            cancel_requested: false,
            expanded_logs: std::collections::HashSet::new(),
            csv_path,
            notice: None,
            error: None,
            dry_run_seq: 0,
        })
    }

    /// 默认配置构造。
    pub fn with_default_config() -> Result<Self, String> {
        Self::new(BatchUiConfig::default())
    }

    /// 配置。
    pub fn config(&self) -> &BatchUiConfig {
        &self.config
    }

    /// 当前阶段。
    pub fn phase(&self) -> BatchPhase {
        self.phase
    }

    /// 是否忙于预检 / 运行 / 重试。
    pub fn is_busy(&self) -> bool {
        self.phase != BatchPhase::Idle
    }

    /// 是否正在运行（可取消）。
    pub fn is_running(&self) -> bool {
        self.phase == BatchPhase::Running
    }

    /// 当前仓库是否已请求取消。
    pub fn cancel_requested(&self) -> bool {
        self.cancel_requested
    }

    /// 可用仓库（Workspace 扫描 + 活动标签 + 当前选择集）。
    pub fn available_repos(&self) -> &[PathBuf] {
        &self.available
    }

    /// 当前活动仓库（最近一次同步的活动标签仓库）。
    pub fn active_repo(&self) -> Option<&Path> {
        self.active_repo.as_deref()
    }

    /// 同步可用仓库（来自 Workspace 扫描快照与活动标签）。
    ///
    /// 首次同步到活动仓库时会把它预选进选择集（多标签跟随活动仓库上下文）；
    /// 之后绝不自动增选任何仓库。选择集之外的扫描仓库只出现在可选列表，
    /// 不会被写入请求。
    pub fn sync_context(&mut self, active_repo: Option<&Path>, workspace_repos: &[PathBuf]) {
        let previous_active = self.active_repo.clone();
        let mut next: Vec<PathBuf> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut push_unique = |path: PathBuf, items: &mut Vec<PathBuf>| {
            if seen.insert(path_key(&path)) {
                items.push(path);
            }
        };
        if let Some(active) = active_repo {
            push_unique(active.to_path_buf(), &mut next);
            self.active_repo = Some(active.to_path_buf());
        } else if self.active_repo.is_some() {
            // 活动标签仍保留（或由调用方显式清空时更新）。
            if let Some(active) = &self.active_repo {
                push_unique(active.clone(), &mut next);
            }
        }
        for repo in workspace_repos {
            push_unique(repo.clone(), &mut next);
        }
        for selected in &self.selected {
            push_unique(selected.clone(), &mut next);
        }
        self.available = next;

        if let Some(active) = self.active_repo.clone() {
            let first_seed = !self.active_seeded && active_repo.is_some();
            if first_seed {
                self.active_seeded = true;
                if !self
                    .selected
                    .iter()
                    .any(|p| path_key(p) == path_key(&active))
                {
                    self.selected.push(active.clone());
                    self.dry_run = None;
                }
            }
            // 活动标签切换（非首次）：若旧活动仓库仍在选择集中且未被用户移除，
            // 不自动改动选择集——选择集只由用户显式操作改变。
            if previous_active
                .as_ref()
                .is_some_and(|p| path_key(p) != path_key(&active))
                && !self
                    .selected
                    .iter()
                    .any(|p| path_key(p) == path_key(&active))
            {
                // 保持显式选择集；新活动仓库仍出现在可选列表中。
            }
        }
    }

    /// 显式加入一个仓库到可选列表（测试/手动路径）。
    pub fn add_available_repo(&mut self, repo: impl Into<PathBuf>) {
        let repo = repo.into();
        if !self
            .available
            .iter()
            .any(|p| path_key(p) == path_key(&repo))
        {
            self.available.push(repo);
        }
    }

    /// 可用仓库数。
    pub fn available_count(&self) -> usize {
        self.available.len()
    }

    /// 当前选择集（顺序即报告行顺序）。
    pub fn selected_repos(&self) -> &[PathBuf] {
        &self.selected
    }

    /// 某仓库是否被选中。
    pub fn is_selected(&self, repo: &Path) -> bool {
        let key = path_key(repo);
        self.selected.iter().any(|p| path_key(p) == key)
    }

    /// 切换仓库选中状态（返回切换后是否选中）。
    pub fn toggle_repo(&mut self, repo: &Path) -> bool {
        let key = path_key(repo);
        if let Some(index) = self.selected.iter().position(|p| path_key(p) == key) {
            self.selected.remove(index);
            self.force_with_lease.remove(&key);
            self.dry_run = None;
            false
        } else {
            self.selected.push(repo.to_path_buf());
            if !self.available.iter().any(|p| path_key(p) == key) {
                self.available.push(repo.to_path_buf());
            }
            self.dry_run = None;
            true
        }
    }

    /// 显式选中一个仓库（已选中返回 false）。
    pub fn select_repo(&mut self, repo: &Path) -> bool {
        if !self.is_selected(repo) {
            self.toggle_repo(repo);
            true
        } else {
            false
        }
    }

    /// 全选当前可用仓库（严格仅这些仓库）。
    pub fn select_all_available(&mut self) {
        let targets = self.available.clone();
        for repo in targets {
            if !self.is_selected(&repo) {
                self.selected.push(repo);
            }
        }
        self.dry_run = None;
    }

    /// 清空选择集。
    pub fn clear_selection(&mut self) {
        self.selected.clear();
        self.force_with_lease.clear();
        self.dry_run = None;
    }

    /// 当前操作选择。
    pub fn operation(&self) -> OperationChoice {
        self.operation
    }

    /// 切换操作选择（切换时清空所有逐仓 force 开关，默认关）。
    pub fn set_operation(&mut self, operation: OperationChoice) {
        if self.operation != operation {
            self.operation = operation;
            self.force_with_lease.clear();
            self.rebuild_dry_run_rows();
            self.error = None;
        }
    }

    /// 该仓库是否显式开启 `--force-with-lease`（默认 false）。
    pub fn force_with_lease(&self, repo: &Path) -> bool {
        if self.operation != OperationChoice::Push {
            return false;
        }
        self.force_with_lease
            .get(&path_key(repo))
            .copied()
            .unwrap_or(false)
    }

    /// 逐仓显式开关 `--force-with-lease`（仅 Push 生效）。
    pub fn set_force_with_lease(&mut self, repo: &Path, enabled: bool) {
        if self.operation != OperationChoice::Push {
            return;
        }
        let key = path_key(repo);
        if !self.is_selected(repo) {
            return;
        }
        if enabled {
            self.force_with_lease.insert(key, true);
        } else {
            self.force_with_lease.remove(&key);
        }
        self.rebuild_dry_run_rows();
    }

    /// 切换逐仓 force-with-lease（返回开启后是否 true）。
    pub fn toggle_force_with_lease(&mut self, repo: &Path) -> bool {
        let next = !self.force_with_lease(repo);
        self.set_force_with_lease(repo, next);
        next
    }

    /// 当前显式开启 force-with-lease 的仓库。
    pub fn force_with_lease_repos(&self) -> Vec<PathBuf> {
        if self.operation != OperationChoice::Push {
            return Vec::new();
        }
        self.selected
            .iter()
            .filter(|repo| self.force_with_lease(repo))
            .cloned()
            .collect()
    }

    /// 该仓库实际生效的 Operation。
    pub fn effective_operation(&self, repo: &Path) -> Operation {
        self.operation.operation_for(self.force_with_lease(repo))
    }

    /// 该仓库预检策略（未改选时为默认全部 Skip）。
    pub fn policy_for(&self, repo: &Path) -> RepoPolicy {
        self.policies
            .get(&path_key(repo))
            .copied()
            .unwrap_or_default()
    }

    /// 改选脏工作区策略。
    pub fn set_dirty_policy(&mut self, repo: &Path, dirty: DirtyPolicy) {
        let policy = self.policy_for(repo).with_dirty(dirty);
        self.policies.insert(path_key(repo), policy);
        self.rebuild_dry_run_rows();
    }

    /// 循环脏工作区策略 Skip → AutoStash → Fail → Skip。
    pub fn cycle_dirty_policy(&mut self, repo: &Path) -> DirtyPolicy {
        let next = match self.policy_for(repo).dirty {
            DirtyPolicy::Skip => DirtyPolicy::AutoStash,
            DirtyPolicy::AutoStash => DirtyPolicy::Fail,
            DirtyPolicy::Fail => DirtyPolicy::Skip,
        };
        self.set_dirty_policy(repo, next);
        next
    }

    /// 该仓库某类问题的当前策略。
    pub fn issue_policy(&self, repo: &Path, kind: IssueKind) -> IssuePolicy {
        let policy = self.policy_for(repo);
        match kind {
            IssueKind::Dirty => match policy.dirty {
                DirtyPolicy::Skip => IssuePolicy::Skip,
                DirtyPolicy::AutoStash => IssuePolicy::Skip,
                DirtyPolicy::Fail => IssuePolicy::Fail,
            },
            IssueKind::DetachedHead => policy.detached_head,
            IssueKind::InProgress => policy.in_progress,
            IssueKind::NoUpstream => policy.no_upstream,
            IssueKind::SubmoduleDirty => policy.submodule_dirty,
        }
    }

    /// 改选非脏问题策略。
    pub fn set_issue_policy(&mut self, repo: &Path, kind: IssueKind, value: IssuePolicy) {
        let mut policy = self.policy_for(repo);
        match kind {
            IssueKind::Dirty => {
                policy.dirty = match value {
                    IssuePolicy::Skip => DirtyPolicy::Skip,
                    IssuePolicy::Fail => DirtyPolicy::Fail,
                };
            }
            IssueKind::DetachedHead => policy.detached_head = value,
            IssueKind::InProgress => policy.in_progress = value,
            IssueKind::NoUpstream => policy.no_upstream = value,
            IssueKind::SubmoduleDirty => policy.submodule_dirty = value,
        }
        self.policies.insert(path_key(repo), policy);
        self.rebuild_dry_run_rows();
    }

    /// 循环非脏问题策略 Skip ↔ Fail。
    pub fn cycle_issue_policy(&mut self, repo: &Path, kind: IssueKind) -> IssuePolicy {
        let next = match self.issue_policy(repo, kind) {
            IssuePolicy::Skip => IssuePolicy::Fail,
            IssuePolicy::Fail => IssuePolicy::Skip,
        };
        self.set_issue_policy(repo, kind, next);
        next
    }

    /// 由当前选择集、操作与逐仓策略构造 batch-engine 请求。
    ///
    /// 选择集 = `selected`：不会包含任何未选仓库。
    pub fn build_request(&self) -> BatchRequest {
        let tasks = self
            .selected
            .iter()
            .map(|repo| {
                let operation = self.effective_operation(repo);
                let policy = self.policy_for(repo);
                BatchTask::new(repo.clone(), operation).with_policy(policy)
            })
            .collect();
        BatchRequest::from_tasks(tasks)
    }

    /// 已有 dry-run 时按最新操作/策略/force 重算每行决策与命令（复用预检快照，
    /// 不重复起 git status 进程）。
    fn rebuild_dry_run_rows(&mut self) {
        let Some(old) = self.dry_run.take() else {
            return;
        };
        let mut by_key: HashMap<String, PrecheckRow> = old
            .rows
            .into_iter()
            .map(|row| (path_key(&row.repo), row))
            .collect();
        let request = self.build_request();
        let mut rows = Vec::with_capacity(request.tasks.len());
        for task in &request.tasks {
            let key = path_key(&task.repo);
            let Some(mut row) = by_key.remove(&key) else {
                // 新选中的仓库尚未预检：丢弃旧的 dry-run 结果（需重新预检）。
                self.dry_run = None;
                return;
            };
            row.operation = task.operation.clone();
            if let Some(precheck) = row.precheck.clone() {
                let decision =
                    batch_engine::evaluate_precheck(&task.operation, &precheck, &task.policy);
                row.commands = commands_for_decision(&task.operation, &decision);
                row.decision = decision;
            }
            rows.push(row);
        }
        self.dry_run = Some(DryRunReport { rows });
    }

    /// 同步执行一次 dry-run 预检（真实 git status + 分类器 + plan）。
    pub fn dry_run_now(&mut self) -> DryRunReport {
        let request = self.build_request();
        let report = self.engine.dry_run(&request);
        self.dry_run = Some(report.clone());
        self.phase = BatchPhase::Idle;
        self.error = None;
        report
    }

    /// 后台执行 dry-run 预检（不阻塞 UI）。
    pub fn start_dry_run(&mut self) -> Result<(), String> {
        if self.selected.is_empty() {
            return Err("请先选择至少一个仓库".into());
        }
        if self.is_busy() {
            return Err("当前有任务正在执行".into());
        }
        self.dry_run_seq = self.dry_run_seq.wrapping_add(1);
        let seq = self.dry_run_seq;
        let request = self.build_request();
        let engine = self.engine.clone();
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("batch-ui-dry-run".into())
            .spawn(move || {
                let report = engine.dry_run(&request);
                let _ = tx.send(WorkerMessage::DryRunFinished { seq, report });
            })
            .map_err(|err| format!("启动预检线程失败：{err}"))?;
        self.receiver = Some(rx);
        self.phase = BatchPhase::DryRunning;
        self.error = None;
        self.notice = Some(format!("预检中：{} 个仓库…", self.selected.len()));
        Ok(())
    }

    /// 当前 dry-run 报告（若有）。
    pub fn dry_run(&self) -> Option<&DryRunReport> {
        self.dry_run.as_ref()
    }

    /// 后台启动批量运行；事件经 batch-engine 限频泵送入模型，可取消。
    pub fn start_run(&mut self) -> Result<(), String> {
        if self.selected.is_empty() {
            return Err("请先选择至少一个仓库".into());
        }
        if self.is_busy() {
            return Err("当前有任务正在执行".into());
        }
        let request = self.build_request();
        let (tx, rx): (Sender<WorkerMessage>, Receiver<WorkerMessage>) = mpsc::channel();
        let engine = self.engine.clone();
        let events_tx = tx.clone();
        let handle = engine
            .start(request.clone(), move |events| {
                let at = Instant::now();
                let _ = events_tx.send(WorkerMessage::Events { at, events });
            })
            .map_err(|err| format!("启动批量运行失败：{err}"))?;
        let cancel = handle.cancel_token();
        let wait_tx = tx;
        thread::Builder::new()
            .name("batch-ui-wait".into())
            .spawn(move || {
                let report = handle.wait();
                let _ = wait_tx.send(WorkerMessage::RunFinished(report));
            })
            .map_err(|err| format!("启动结果等待线程失败：{err}"))?;
        self.receiver = Some(rx);
        self.cancel = Some(cancel);
        self.cancel_requested = false;
        self.phase = BatchPhase::Running;
        self.report = None;
        self.live_outcomes.clear();
        self.started_repos.clear();
        self.progress_total = request.tasks.len();
        self.progress_done = 0;
        self.events_applied = 0;
        self.event_callback_times.clear();
        self.expanded_logs.clear();
        self.error = None;
        self.notice = Some(format!("运行中：{} 个仓库…", request.tasks.len()));
        Ok(())
    }

    /// 取消正在运行的批量任务（幂等）。返回是否发出了取消请求。
    pub fn cancel(&mut self) -> bool {
        let Some(token) = self.cancel.as_ref() else {
            return false;
        };
        if token.is_cancelled() {
            return false;
        }
        token.cancel();
        self.cancel_requested = true;
        self.notice = Some("已请求取消：正在终止在途 git 进程…".into());
        true
    }

    /// 后台重试失败项（调用 `BatchEngine::retry_failed`，保留逐仓操作与策略）。
    pub fn retry_failed_async(&mut self) -> Result<(), String> {
        if self.is_busy() {
            return Err("当前有任务正在执行".into());
        }
        let Some(report) = self.report.clone() else {
            return Err("尚无可重试的结果".into());
        };
        if report.failed_count() == 0 {
            return Err("没有失败项需要重试".into());
        }
        let failed_count = report.failed_count();
        let (tx, rx) = mpsc::channel();
        let engine = self.engine.clone();
        thread::Builder::new()
            .name("batch-ui-retry".into())
            .spawn(move || {
                let report = engine.retry_failed(&report);
                let _ = tx.send(WorkerMessage::RetryFinished(report));
            })
            .map_err(|err| format!("启动重试线程失败：{err}"))?;
        self.receiver = Some(rx);
        self.phase = BatchPhase::Retrying;
        self.cancel = None;
        self.cancel_requested = false;
        self.error = None;
        self.notice = Some(format!("重试失败项：{failed_count} 个仓库…"));
        Ok(())
    }

    /// 同步重试失败项（测试/脚本便捷入口；同样调用 `retry_failed`）。
    pub fn retry_failed_now(&mut self) -> Result<BatchReport, String> {
        let Some(report) = self.report.clone() else {
            return Err("尚无可重试的结果".into());
        };
        if report.failed_count() == 0 {
            return Err("没有失败项需要重试".into());
        }
        let retried = self.engine.retry_failed(&report);
        self.report = Some(retried.clone());
        self.error = None;
        self.notice = Some(format!("重试完成：{} 个仓库", retried.outcomes.len()));
        Ok(retried)
    }

    /// 排空后台消息并更新状态（返回是否有变化）。GPUI 泵与非 GPUI 测试共用。
    pub fn poll_worker(&mut self) -> bool {
        let mut changed = false;
        loop {
            let next = match self.receiver.as_ref() {
                Some(rx) => match rx.try_recv() {
                    Ok(message) => Some(message),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => {
                        self.receiver = None;
                        if self.is_busy() {
                            self.phase = BatchPhase::Idle;
                            self.cancel = None;
                            self.cancel_requested = false;
                            self.error = Some("后台任务通道已断开".into());
                            changed = true;
                        }
                        break;
                    }
                },
                None => None,
            };
            let Some(message) = next else {
                break;
            };
            changed = true;
            match message {
                WorkerMessage::Events { at, events } => {
                    self.apply_event_batch(at, events);
                }
                WorkerMessage::DryRunFinished { seq, report } => {
                    if seq == self.dry_run_seq {
                        self.dry_run = Some(report);
                        self.phase = BatchPhase::Idle;
                        self.receiver = None;
                        self.notice = Some(format!(
                            "预检完成：{} 行（dry-run，不修改任何仓库）",
                            self.dry_run.as_ref().map_or(0, |r| r.rows.len())
                        ));
                    }
                }
                WorkerMessage::RunFinished(report) => {
                    self.progress_total = report.outcomes.len();
                    self.progress_done = report.outcomes.len();
                    self.report = Some(report);
                    self.phase = BatchPhase::Idle;
                    self.cancel = None;
                    self.cancel_requested = false;
                    self.receiver = None;
                    self.live_outcomes.clear();
                    let summary = self.report.as_ref().map(|r| r.summary.clone());
                    if let Some(summary) = summary {
                        self.notice = Some(format!(
                            "运行完成：成功 {} / 失败 {} / 跳过 {} / 取消 {}",
                            summary.succeeded, summary.failed, summary.skipped, summary.cancelled
                        ));
                    }
                }
                WorkerMessage::RetryFinished(report) => {
                    self.progress_total = report.outcomes.len();
                    self.progress_done = report.outcomes.len();
                    self.report = Some(report);
                    self.phase = BatchPhase::Idle;
                    self.receiver = None;
                    self.live_outcomes.clear();
                    let count = self.report.as_ref().map_or(0, |r| r.outcomes.len());
                    self.notice = Some(format!("重试完成：{count} 个仓库"));
                }
            }
        }
        changed
    }

    fn apply_event_batch(&mut self, at: Instant, events: Vec<BatchEvent>) {
        self.event_callback_times.push(at);
        for event in events {
            self.events_applied += 1;
            match event {
                BatchEvent::RunStarted { total } => {
                    self.progress_total = total;
                    self.progress_done = 0;
                }
                BatchEvent::Prechecked { row } => {
                    let key = path_key(&row.repo);
                    let report = self
                        .dry_run
                        .get_or_insert_with(|| DryRunReport { rows: Vec::new() });
                    if let Some(existing) = report
                        .rows
                        .iter_mut()
                        .find(|existing| path_key(&existing.repo) == key)
                    {
                        *existing = row;
                    } else {
                        report.rows.push(row);
                    }
                }
                BatchEvent::Started { repo, .. } => {
                    self.started_repos.push(repo);
                }
                BatchEvent::Finished { outcome } => {
                    self.progress_done = self.progress_done.saturating_add(1);
                    self.live_outcomes.push(outcome);
                }
                BatchEvent::RunFinished { .. } => {}
            }
        }
    }

    /// 阻塞等待后台任务完成（轮询消息；测试与同步脚本使用）。
    pub fn wait_for_idle(&mut self, timeout: Duration) -> bool {
        let started = Instant::now();
        loop {
            self.poll_worker();
            if !self.is_busy() {
                return true;
            }
            if started.elapsed() >= timeout {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// 运行进度 `(已完成, 总数)`。
    pub fn progress(&self) -> (usize, usize) {
        (self.progress_done, self.progress_total)
    }

    /// 已处理的 batch 事件总数。
    pub fn events_applied(&self) -> usize {
        self.events_applied
    }

    /// 事件回调次数（每批一次回调）。
    pub fn event_callback_count(&self) -> usize {
        self.event_callback_times.len()
    }

    /// 任意滚动 1 秒窗口内的最大回调次数（限频断言用）。
    pub fn max_callbacks_in_rolling_second(&self) -> usize {
        let times = &self.event_callback_times;
        let mut max = 0usize;
        for (index, stamp) in times.iter().enumerate() {
            let count = times[..=index]
                .iter()
                .filter(|other| stamp.duration_since(**other) < Duration::from_secs(1))
                .count();
            max = max.max(count);
        }
        max
    }

    /// 事件回调时间戳（测试用快照）。
    pub fn event_callback_times(&self) -> &[Instant] {
        &self.event_callback_times
    }

    /// 本次运行已开始执行的仓库（按 `Started` 事件顺序）。
    pub fn started_repos(&self) -> &[PathBuf] {
        &self.started_repos
    }

    /// 最近一次完整报告（若有）。
    pub fn report(&self) -> Option<&BatchReport> {
        self.report.as_ref()
    }

    /// 当前展示结果（最终报告优先；运行中为实时 `Finished` 事件）。
    pub fn outcomes(&self) -> &[BatchOutcome] {
        if let Some(report) = &self.report {
            &report.outcomes
        } else {
            &self.live_outcomes
        }
    }

    /// 切换某仓库日志展开状态（返回更新后的展开状态）。
    pub fn toggle_log(&mut self, repo: &Path) -> bool {
        let key = path_key(repo);
        if self.expanded_logs.contains(&key) {
            self.expanded_logs.remove(&key);
            false
        } else {
            self.expanded_logs.insert(key);
            true
        }
    }

    /// 按当前结果行号切换日志展开（返回 `(repo, expanded)`）。
    pub fn toggle_log_at(&mut self, index: usize) -> Option<(PathBuf, bool)> {
        let repo = self.outcomes().get(index)?.repo.clone();
        let expanded = self.toggle_log(&repo);
        Some((repo, expanded))
    }

    /// 日志是否展开。
    pub fn is_log_expanded(&self, repo: &Path) -> bool {
        self.expanded_logs.contains(&path_key(repo))
    }

    /// 已展开日志列表 `(仓库, 日志文本)`（按结果顺序）。
    pub fn expanded_logs(&self) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();
        for outcome in self.outcomes() {
            if self.is_log_expanded(&outcome.repo) {
                out.push((outcome.repo.clone(), outcome.log.clone()));
            }
        }
        out
    }

    /// Quick Sync 冲突结果（Conflict / PopConflict）。
    pub fn conflict_notices(&self) -> Vec<ConflictNotice> {
        let mut notices = Vec::new();
        for outcome in self.outcomes() {
            let Some(kind) = conflict_kind(outcome) else {
                continue;
            };
            let detail = outcome
                .sync
                .as_ref()
                .map(|sync| sync.summary())
                .unwrap_or_else(|| outcome.status.summary());
            notices.push(ConflictNotice {
                repo: outcome.repo.clone(),
                repo_display: display_path(&outcome.repo),
                kind,
                detail,
            });
        }
        notices
    }

    /// 当前 CSV 导出路径。
    pub fn csv_path(&self) -> &Path {
        &self.csv_path
    }

    /// 设置 CSV 导出路径。
    pub fn set_csv_path(&mut self, path: impl Into<PathBuf>) {
        self.csv_path = path.into();
    }

    /// 按当前路径导出 CSV（调用 `BatchReport::to_csv`；原文写入）。
    pub fn export_csv(&mut self) -> Result<usize, String> {
        let path = self.csv_path.clone();
        self.export_csv_to(&path)
    }

    /// 导出 CSV 到指定路径（原文写入 `BatchReport::to_csv`）。
    pub fn export_csv_to(&mut self, path: &Path) -> Result<usize, String> {
        let Some(report) = self.report.as_ref() else {
            return Err("尚无可导出的结果".into());
        };
        let csv = report.to_csv();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| format!("创建 CSV 目录失败：{err}"))?;
        }
        fs::write(path, csv.as_bytes()).map_err(|err| format!("写入 CSV 失败：{err}"))?;
        let bytes = csv.len();
        self.notice = Some(format!("CSV 已导出：{}（{bytes} 字节）", path.display()));
        self.error = None;
        Ok(bytes)
    }

    /// 预检表展示行（来自当前 dry-run 报告与逐仓策略）。
    pub fn precheck_display_rows(&self) -> Vec<PrecheckDisplayRow> {
        let Some(report) = self.dry_run.as_ref() else {
            return Vec::new();
        };
        report
            .rows
            .iter()
            .map(|row| {
                let kind = row
                    .precheck
                    .as_ref()
                    .map(|precheck| {
                        precheck
                            .issues()
                            .into_iter()
                            .map(|issue| IssueKind::from_issue(&issue))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let issues = match &row.precheck {
                    Some(precheck) => precheck
                        .issues()
                        .into_iter()
                        .map(|issue| format!("{}: {}", issue.code(), issue.detail()))
                        .collect(),
                    None => vec![
                        row.error
                            .clone()
                            .unwrap_or_else(|| "precheck failed".to_string()),
                    ],
                };
                let (decision, detail) = decision_label(&row.decision);
                let policy_chips = kind
                    .iter()
                    .map(|kind| {
                        let label = match kind {
                            IssueKind::Dirty => {
                                format!(
                                    "dirty: {}",
                                    dirty_policy_label(self.policy_for(&row.repo).dirty)
                                )
                            }
                            other => format!(
                                "{}: {}",
                                other.code(),
                                issue_policy_label(self.issue_policy(&row.repo, *other))
                            ),
                        };
                        (*kind, label)
                    })
                    .collect();
                PrecheckDisplayRow {
                    repo: row.repo.clone(),
                    repo_name: repo_name(&row.repo),
                    repo_display: display_path(&row.repo),
                    issues,
                    issue_kinds: kind,
                    decision: decision.to_string(),
                    decision_detail: detail,
                    commands: row.commands.iter().map(GitCommand::shell_display).collect(),
                    dirty_policy: self.policy_for(&row.repo).dirty,
                    policy_chips,
                }
            })
            .collect()
    }

    /// 结果表展示行（最终报告或运行中实时结果）。
    pub fn result_display_rows(&self) -> Vec<ResultDisplayRow> {
        let is_live = self.report.is_none();
        self.outcomes()
            .iter()
            .map(|outcome| {
                let result = match &outcome.sync {
                    Some(sync) => sync.classification.label().to_string(),
                    None => outcome.status.label().to_string(),
                };
                ResultDisplayRow {
                    repo: outcome.repo.clone(),
                    repo_name: repo_name(&outcome.repo),
                    repo_display: display_path(&outcome.repo),
                    operation: outcome.operation.to_string(),
                    result,
                    status_label: outcome.status.label().to_string(),
                    is_conflict: conflict_kind(outcome).is_some(),
                    duration: format_duration_ms(outcome.duration),
                    summary: outcome.status.summary(),
                    log_expanded: self.is_log_expanded(&outcome.repo),
                    is_live,
                }
            })
            .collect()
    }

    /// dry-run 命令序列文本（逐行 `[repo] $ git ...`；跳过/失败行标注原因）。
    pub fn dry_run_commands_text(&self) -> String {
        let rows = self.precheck_display_rows();
        if rows.is_empty() {
            return "尚未预检：选择仓库与操作后点击「预检 (dry-run)」".to_string();
        }
        let mut lines = Vec::new();
        for row in rows {
            if row.commands.is_empty() {
                lines.push(format!(
                    "[{}] ({}: {})",
                    row.repo_display, row.decision, row.decision_detail
                ));
            } else {
                for command in row.commands {
                    lines.push(format!("[{}] $ {command}", row.repo_display));
                }
            }
        }
        lines.join("\n")
    }

    /// 状态栏摘要文本。
    pub fn status_text(&self) -> String {
        match self.phase {
            BatchPhase::DryRunning => format!("预检中：{} 个仓库…", self.selected.len()),
            BatchPhase::Retrying => "重试失败项中…".to_string(),
            BatchPhase::Running => {
                let (done, total) = self.progress();
                if self.cancel_requested {
                    format!("正在取消…（{done}/{total}）")
                } else {
                    format!(
                        "运行中：{done}/{total}（事件 {} 批 {}）",
                        self.events_applied,
                        self.event_callback_count()
                    )
                }
            }
            BatchPhase::Idle => {
                if let Some(report) = &self.report {
                    format!(
                        "结果：{} 项（成功 {} / 失败 {} / 跳过 {} / 取消 {}）",
                        report.outcomes.len(),
                        report.summary.succeeded,
                        report.summary.failed,
                        report.summary.skipped,
                        report.summary.cancelled
                    )
                } else if self.dry_run.is_some() {
                    format!(
                        "预检完成：{} 行（dry-run，未执行任何写操作）",
                        self.dry_run.as_ref().map_or(0, |r| r.rows.len())
                    )
                } else {
                    "空闲：选择仓库 → 选择操作 → 预检 (dry-run) → 运行".to_string()
                }
            }
        }
    }

    /// 最近提示（操作结果/进度）。
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// 最近错误。
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// 设置错误（UI 操作失败时）。
    pub fn set_error(&mut self, error: impl Into<String>) {
        self.error = Some(error.into());
    }

    /// 设置提示。
    pub fn set_notice(&mut self, notice: impl Into<String>) {
        self.notice = Some(notice.into());
    }

    /// 仓库展示名（测试/UI 共用）。
    pub fn display_name(path: &Path) -> String {
        repo_name(path)
    }
}

/// 校验结果是否为失败（便捷函数，供测试/UI 文案）。
pub fn is_failed_outcome(outcome: &BatchOutcome) -> bool {
    matches!(outcome.status, BatchStatus::Failed { .. })
}

/// 校验结果是否为跳过（便捷函数）。
pub fn is_skipped_outcome(outcome: &BatchOutcome) -> bool {
    matches!(outcome.status, BatchStatus::Skipped { .. })
}

/// 校验预检问题列表是否包含某 code（测试用）。
pub fn precheck_has_issue(precheck: &Precheck, code: &str) -> bool {
    precheck.issues().iter().any(|issue| issue.code() == code)
}
