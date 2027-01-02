//! 仓库列表面板的纯数据模型（无 GPUI 依赖，便于单测与性能验证）：
//! - Workspace 根列表与排除项持久化（`<state-dir>/workspaces.json`）；
//! - 缓存路径约定（`<state-dir>/workspace-cache/<fnv64>.json`）；
//! - 仓库行数据（扫描结果 + 轻量 git 状态）、过滤 / 分组 / 排序投影；
//! - 状态刷新限频门（可注入 `Instant`，测试确定性）。

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use workspace_scan::{DiscoveredRepo, RepoKind, ScanConfig};

/// Workspace 根列表与排除项的文件名（位于 `<state-dir>`）。
pub const WORKSPACES_FILE_NAME: &str = "workspaces.json";
/// 缓存子目录（每个根一个 `ScanCache` JSON）。
pub const WORKSPACE_CACHE_DIR: &str = "workspace-cache";
/// `workspaces.json` schema 版本。
pub const WORKSPACE_STATE_VERSION: u32 = 1;
/// 仓库列表单行高度（虚拟列表固定行高，逻辑像素）。
pub const REPO_LIST_ROW_HEIGHT: f32 = 40.0;
/// 仓库轻量状态刷新最小间隔（自动刷新合并限频；手动强制刷新可绕过）。
pub const STATUS_REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(1);
/// 仓库轻量状态后台并发度默认值（限制并发，不阻塞 UI）。
pub const DEFAULT_STATUS_WORKERS: usize = 4;

// ---------------------------------------------------------------------------
// 路径工具
// ---------------------------------------------------------------------------

/// 词法规范化路径（与 workspace-scan 的根规范化一致）：去掉 `.`、消解 `..`、
/// 保留平台前缀；Windows 下剥离 `\\?\` 前缀。
pub fn normalize_absolute_path(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let last_is_normal =
                    matches!(out.components().next_back(), Some(Component::Normal(_)));
                if last_is_normal {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    #[cfg(windows)]
    {
        let text = out.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    out
}

/// 路径比较/排序/缓存键：统一 `/` 分隔，Windows 下大小写不敏感。
pub fn path_key(path: &Path) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

/// 路径展示（统一 `/`，保留原大小写）。
pub fn display_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// 根目录显示名（basename；根路径无 basename 时退回完整路径）。
pub fn workspace_name(root: &Path) -> String {
    root.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| display_path(root))
}

/// FNV-1a 64 位哈希（缓存文件名稳定且无新依赖）。
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 某 Workspace 根的 `ScanCache` 路径：`<state-dir>/workspace-cache/<fnv64>.json`。
pub fn workspace_cache_path(state_dir: &Path, root: &Path) -> PathBuf {
    let key = path_key(&normalize_absolute_path(root));
    let hash = fnv1a64(key.as_bytes());
    state_dir
        .join(WORKSPACE_CACHE_DIR)
        .join(format!("{hash:016x}.json"))
}

// ---------------------------------------------------------------------------
// persistent workspace store
// ---------------------------------------------------------------------------

/// `<state-dir>/workspaces.json`：Workspace 根列表 + 从列表排除的仓库路径。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceStore {
    pub version: u32,
    #[serde(default)]
    pub roots: Vec<PathBuf>,
    /// 右键「从 Workspace 移除」的仓库路径（不删除磁盘目录，仅从列表隐藏）。
    #[serde(default)]
    pub excluded: Vec<PathBuf>,
}

impl Default for WorkspaceStore {
    fn default() -> Self {
        Self {
            version: WORKSPACE_STATE_VERSION,
            roots: Vec::new(),
            excluded: Vec::new(),
        }
    }
}

impl WorkspaceStore {
    pub fn file(state_dir: &Path) -> PathBuf {
        state_dir.join(WORKSPACES_FILE_NAME)
    }

    pub fn load(state_dir: &Path) -> std::io::Result<Self> {
        let path = Self::file(state_dir);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        let mut store: Self = serde_json::from_str(&text)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        if store.version != WORKSPACE_STATE_VERSION {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "unsupported workspaces.json version {} (expected {})",
                    store.version, WORKSPACE_STATE_VERSION
                ),
            ));
        }
        store.roots = store
            .roots
            .into_iter()
            .map(|root| normalize_absolute_path(&root))
            .collect();
        store.dedup_roots();
        Ok(store)
    }

    pub fn save(&self, state_dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(state_dir)?;
        let text = serde_json::to_string_pretty(self)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let path = Self::file(state_dir);
        let tmp = state_dir.join(format!("{WORKSPACES_FILE_NAME}.tmp"));
        fs::write(&tmp, text)?;
        fs::rename(&tmp, &path)
    }

    fn dedup_roots(&mut self) {
        let mut seen = HashSet::new();
        self.roots.retain(|root| seen.insert(path_key(root)));
    }

    pub fn contains_root(&self, root: &Path) -> bool {
        let key = path_key(root);
        self.roots.iter().any(|existing| path_key(existing) == key)
    }

    /// 加入根（已存在返回 false）。
    pub fn add_root(&mut self, root: &Path) -> bool {
        let root = normalize_absolute_path(root);
        if self.contains_root(&root) {
            return false;
        }
        self.roots.push(root);
        true
    }

    /// 移除根（不存在返回 false）。
    pub fn remove_root(&mut self, root: &Path) -> bool {
        let key = path_key(root);
        let before = self.roots.len();
        self.roots.retain(|existing| path_key(existing) != key);
        self.roots.len() != before
    }

    pub fn exclude(&mut self, repo: &Path) {
        let repo = normalize_absolute_path(repo);
        let key = path_key(&repo);
        if !self.excluded.iter().any(|p| path_key(p) == key) {
            self.excluded.push(repo);
        }
    }

    pub fn is_excluded(&self, repo: &Path) -> bool {
        let key = path_key(repo);
        self.excluded.iter().any(|p| path_key(p) == key)
    }
}

// ---------------------------------------------------------------------------
// hub config / status model
// ---------------------------------------------------------------------------

/// `WorkspaceHub` 的可注入配置（测试与 bench 用；生产走默认值）。
#[derive(Debug, Clone)]
pub struct WorkspaceHubConfig {
    pub scan_config: ScanConfig,
    /// 根目录 watcher 事件 → 增量重扫的防抖窗口（默认 workspace-scan 2s）。
    pub rescan_debounce: Duration,
    /// 是否启用后台轻量状态加载（分支 / ahead-behind / dirty / submodules）。
    pub status_enabled: bool,
    /// 状态加载并发线程数。
    pub status_workers: usize,
    /// 自动状态刷新最小间隔（合并限频）。
    pub status_refresh_min_interval: Duration,
    /// 是否启动根目录 watcher（测试可关闭以单独验证手动刷新）。
    pub watch_enabled: bool,
}

impl Default for WorkspaceHubConfig {
    fn default() -> Self {
        Self {
            scan_config: ScanConfig::default(),
            rescan_debounce: workspace_scan::DEFAULT_RESCAN_DEBOUNCE,
            status_enabled: true,
            status_workers: DEFAULT_STATUS_WORKERS,
            status_refresh_min_interval: STATUS_REFRESH_MIN_INTERVAL,
            watch_enabled: true,
        }
    }
}

/// 单个仓库轻量状态的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepoStatusPhase {
    /// 未启用状态加载（例如 1,000+ 虚拟滚动 bench）。
    #[default]
    Disabled,
    /// 已排队等待后台加载。
    Pending,
    /// 后台加载中（与 Pending 同样显示占位）。
    Loading,
    /// 已加载。
    Ready,
    /// 加载失败（行内仍可显示错误 chip）。
    Error,
}

/// 单个仓库的轻量状态（git-engine status/refs + 上游 ahead/behind）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStatusInfo {
    pub phase: RepoStatusPhase,
    /// 当前分支短名（detached 时通常为 None）。
    pub branch: Option<String>,
    pub detached: bool,
    pub unborn: bool,
    /// HEAD 短 SHA（detached / 展示用）。
    pub head_short: Option<String>,
    /// 本地领先上游的提交数（无 upstream 时为 None）。
    pub ahead: Option<u32>,
    /// 本地落后上游的提交数（无 upstream 时为 None）。
    pub behind: Option<u32>,
    /// 工作区 dirty 条目总数（status 条目数，含 untracked）。
    pub dirty: Option<u32>,
    /// 暂存区（index 侧）有条目的文件数。
    pub staged: Option<u32>,
    /// 未跟踪文件（条目）数。
    pub untracked: Option<u32>,
    /// `.gitmodules` 声明的 submodule 相对路径（关联展示用）。
    pub submodules: Vec<String>,
    pub error: Option<String>,
}

impl Default for RepoStatusInfo {
    fn default() -> Self {
        Self {
            phase: RepoStatusPhase::Disabled,
            branch: None,
            detached: false,
            unborn: false,
            head_short: None,
            ahead: None,
            behind: None,
            dirty: None,
            staged: None,
            untracked: None,
            submodules: Vec::new(),
            error: None,
        }
    }
}

impl RepoStatusInfo {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn pending() -> Self {
        Self {
            phase: RepoStatusPhase::Pending,
            ..Self::default()
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            phase: RepoStatusPhase::Error,
            error: Some(message.into()),
            ..Self::default()
        }
    }

    pub fn is_ready(&self) -> bool {
        self.phase == RepoStatusPhase::Ready
    }

    /// 展示用分支文案：`main` / `detached@abc1234` / `(unborn)` / `—`。
    pub fn branch_label(&self) -> String {
        if self.detached {
            return format!(
                "detached@{}",
                self.head_short.as_deref().unwrap_or("unknown")
            );
        }
        match &self.branch {
            Some(branch) if self.unborn => format!("{branch} (unborn)"),
            Some(branch) => branch.clone(),
            None => "—".to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// merged repo entry + list projection
// ---------------------------------------------------------------------------

/// 列表中的一条仓库（扫描结果 + 所属根 + 轻量状态 + 关联 submodules）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoEntry {
    pub path: PathBuf,
    pub rel_path: PathBuf,
    /// 相对根路径展示：`"."` 或 `apps/beta` 这类 `/` 分隔文本。
    pub rel_path_display: String,
    pub name: String,
    pub kind: RepoKind,
    pub is_bare: bool,
    pub worktree_of: Option<PathBuf>,
    pub workspace_root: PathBuf,
    pub workspace_name: String,
    /// 相对根的父目录（`""` 表示根下的直接仓库）。
    pub group_dir: String,
    /// 关联 submodule 相对路径（关联条目，不进主列表）。
    pub submodules: Vec<String>,
    pub status: RepoStatusInfo,
}

impl RepoEntry {
    /// 由扫描条目 / 根 / 状态 / 扫描归组的 submodule 路径构造。
    pub fn from_discovered(
        repo: &DiscoveredRepo,
        workspace_root: &Path,
        status: RepoStatusInfo,
        group_submodules: &[PathBuf],
    ) -> Self {
        let rel_display = display_path(&repo.rel_path);
        let rel_path_display = if rel_display.is_empty() {
            ".".to_string()
        } else {
            rel_display
        };
        let group_dir = repo.rel_path.parent().map(display_path).unwrap_or_default();
        let mut submodules: Vec<String> = status
            .submodules
            .iter()
            .map(|path| normalize_rel_display(path))
            .collect();
        for sub in group_submodules {
            let rel = sub
                .strip_prefix(&repo.path)
                .or_else(|_| sub.strip_prefix(workspace_root))
                .map(display_path)
                .unwrap_or_else(|_| {
                    sub.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| display_path(sub))
                });
            submodules.push(normalize_rel_display(&rel));
        }
        submodules.sort();
        submodules.dedup();
        Self {
            path: repo.path.clone(),
            rel_path: repo.rel_path.clone(),
            rel_path_display,
            name: repo.name.clone(),
            kind: repo.kind,
            is_bare: repo.is_bare,
            worktree_of: repo.worktree_of.clone(),
            workspace_root: workspace_root.to_path_buf(),
            workspace_name: workspace_name(workspace_root),
            group_dir,
            submodules,
            status,
        }
    }

    pub fn path_key(&self) -> String {
        path_key(&self.path)
    }

    /// 行内完整可访问文案（测试与辅助技术读取）。
    pub fn accessible_label(&self) -> String {
        let mut parts = vec![self.name.clone(), self.rel_path_display.clone()];
        match self.kind {
            RepoKind::Repo => {}
            RepoKind::Worktree => parts.push("worktree".to_string()),
            RepoKind::Submodule => parts.push("submodule".to_string()),
        }
        if self.is_bare {
            parts.push("bare".to_string());
        }
        if let Some(main) = &self.worktree_of {
            let main_name = main
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| display_path(main));
            parts.push(format!("worktree of {main_name}"));
        }
        match self.status.phase {
            RepoStatusPhase::Disabled => {}
            RepoStatusPhase::Pending | RepoStatusPhase::Loading => {
                parts.push("state loading".to_string());
            }
            RepoStatusPhase::Error => parts.push("state error".to_string()),
            RepoStatusPhase::Ready => {
                parts.push(format!("branch {}", self.status.branch_label()));
                if let (Some(ahead), Some(behind)) = (self.status.ahead, self.status.behind) {
                    parts.push(format!("ahead {ahead} behind {behind}"));
                }
                if let Some(dirty) = self.status.dirty {
                    parts.push(format!("dirty {dirty}"));
                }
            }
        }
        if !self.submodules.is_empty() {
            parts.push(format!("submodules {}", self.submodules.join(",")));
        }
        parts.join(" · ")
    }
}

fn normalize_rel_display(path: &str) -> String {
    path.trim()
        .trim_start_matches("./")
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

/// 排序方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepoSort {
    #[default]
    Name,
    Path,
    Status,
}

impl RepoSort {
    pub const ALL: [RepoSort; 3] = [RepoSort::Name, RepoSort::Path, RepoSort::Status];

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "名称",
            Self::Path => "路径",
            Self::Status => "状态",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Name => Self::Path,
            Self::Path => Self::Status,
            Self::Status => Self::Name,
        }
    }
}

/// 右键菜单动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoRowAction {
    OpenSplit,
    OpenFullView,
    RemoveFromWorkspace,
}

impl RepoRowAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenSplit => "打开为分列（#50 后续接入）",
            Self::OpenFullView => "打开为全视图",
            Self::RemoveFromWorkspace => "从 Workspace 移除",
        }
    }
}

/// 过滤 / 分组 / 排序选项。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepoListOptions {
    pub query: String,
    pub group_by_dir: bool,
    pub sort: RepoSort,
}

/// 目录分组头行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRow {
    pub key: String,
    pub label: String,
    pub count: usize,
    pub workspace_root: PathBuf,
}

/// 虚拟列表行（固定行高；分组头与仓库行共用高度，保证虚拟滚动均匀）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoListRow {
    Group(GroupRow),
    Repo(std::sync::Arc<RepoEntry>),
}

impl RepoListRow {
    pub fn accessible_label(&self) -> String {
        match self {
            Self::Group(group) => format!("{} · {} 个仓库", group.label, group.count),
            Self::Repo(entry) => entry.accessible_label(),
        }
    }
}

/// 行 id（测试与右键菜单定位用）。
pub fn row_element_id(index: usize) -> String {
    format!("repo-list-row-{index}")
}

/// 投影结果：虚拟列表行 + 计数。
#[derive(Debug, Clone, Default)]
pub struct RepoListProjection {
    pub rows: Vec<RepoListRow>,
    pub matched_repos: usize,
    pub total_repos: usize,
    pub group_count: usize,
}

/// 过滤（名称 / 相对路径，大小写不敏感子串）+ 排序 + 可选按目录分组。
pub fn build_repo_projection(
    entries: &[RepoEntry],
    options: &RepoListOptions,
) -> RepoListProjection {
    let query = options.query.trim().to_lowercase();
    let filtered: Vec<&RepoEntry> = entries
        .iter()
        .filter(|entry| entry_matches(entry, &query))
        .collect();
    let matched_repos = filtered.len();
    let total_repos = entries.len();

    if !options.group_by_dir {
        let mut ordered = filtered;
        ordered.sort_by(|a, b| compare_entries(a, b, options.sort));
        let rows = ordered
            .into_iter()
            .map(|entry| RepoListRow::Repo(std::sync::Arc::new(entry.clone())))
            .collect();
        return RepoListProjection {
            rows,
            matched_repos,
            total_repos,
            group_count: 0,
        };
    }

    let mut groups: BTreeMap<(String, String, String), (GroupRow, Vec<&RepoEntry>)> =
        BTreeMap::new();
    for entry in filtered {
        let key = format!(
            "{}\u{1f}{}",
            path_key(&entry.workspace_root),
            entry.group_dir.to_lowercase()
        );
        let label = if entry.group_dir.is_empty() {
            entry.workspace_name.clone()
        } else {
            format!("{}/{}", entry.workspace_name, entry.group_dir)
        };
        let sort_key = (
            entry.workspace_name.to_lowercase(),
            entry.group_dir.to_lowercase(),
            path_key(&entry.workspace_root),
        );
        let bucket = groups.entry(sort_key).or_insert_with(|| {
            (
                GroupRow {
                    key,
                    label,
                    count: 0,
                    workspace_root: entry.workspace_root.clone(),
                },
                Vec::new(),
            )
        });
        bucket.1.push(entry);
    }
    let group_count = groups.len();
    let mut rows = Vec::new();
    for (_, (mut group, mut members)) in groups {
        members.sort_by(|a, b| compare_entries(a, b, options.sort));
        group.count = members.len();
        rows.push(RepoListRow::Group(group));
        for entry in members {
            rows.push(RepoListRow::Repo(std::sync::Arc::new(entry.clone())));
        }
    }
    RepoListProjection {
        rows,
        matched_repos,
        total_repos,
        group_count,
    }
}

fn entry_matches(entry: &RepoEntry, query_lower: &str) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    entry.name.to_lowercase().contains(query_lower)
        || entry.rel_path_display.to_lowercase().contains(query_lower)
}

fn compare_entries(a: &RepoEntry, b: &RepoEntry, sort: RepoSort) -> std::cmp::Ordering {
    let tie = |a: &RepoEntry, b: &RepoEntry| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| {
                a.rel_path_display
                    .to_lowercase()
                    .cmp(&b.rel_path_display.to_lowercase())
            })
            .then_with(|| path_key(&a.path).cmp(&path_key(&b.path)))
    };
    match sort {
        RepoSort::Name => tie(a, b),
        RepoSort::Path => a
            .rel_path_display
            .to_lowercase()
            .cmp(&b.rel_path_display.to_lowercase())
            .then_with(|| {
                a.workspace_name
                    .to_lowercase()
                    .cmp(&b.workspace_name.to_lowercase())
            })
            .then_with(|| tie(a, b)),
        RepoSort::Status => {
            let key = |entry: &RepoEntry| {
                let dirty = entry.status.dirty.unwrap_or(0);
                let ahead = entry.status.ahead.unwrap_or(0);
                let behind = entry.status.behind.unwrap_or(0);
                let error = usize::from(entry.status.phase == RepoStatusPhase::Error);
                (dirty, ahead, behind, error)
            };
            key(b).cmp(&key(a)).then_with(|| tie(a, b))
        }
    }
}

// ---------------------------------------------------------------------------
// status refresh limiter (pure, deterministic with injected Instant)
// ---------------------------------------------------------------------------

/// 状态刷新限频决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusGateDecision {
    /// 立即开始。
    RunNow,
    /// 距上次开始不足最小间隔，需延后到该时长后。
    Delay(Duration),
    /// 已有刷新在运行（请求合并进 pending）。
    Busy,
}

/// 自动刷新限频门：非强制请求在最小间隔内合并；强制请求立即开始。
#[derive(Debug, Clone)]
pub struct StatusRefreshGate {
    min_interval: Duration,
    last_started: Option<Instant>,
    running: bool,
}

impl StatusRefreshGate {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_started: None,
            running: false,
        }
    }

    pub fn min_interval(&self) -> Duration {
        self.min_interval
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    /// 尝试开始一次刷新（`force = true` 绕过最小间隔）。
    pub fn try_start(&mut self, now: Instant, force: bool) -> StatusGateDecision {
        if self.running {
            return StatusGateDecision::Busy;
        }
        if !force && let Some(last) = self.last_started {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < self.min_interval {
                return StatusGateDecision::Delay(self.min_interval - elapsed);
            }
        }
        self.running = true;
        self.last_started = Some(now);
        StatusGateDecision::RunNow
    }

    pub fn finish(&mut self) {
        self.running = false;
    }
}

/// 扫描 diff 摘要（列表状态栏展示发布的增量变化）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanDiffSummary {
    pub added: usize,
    pub removed: usize,
    pub changed: usize,
    pub groups_changed: bool,
}

impl ScanDiffSummary {
    pub fn is_empty(&self) -> bool {
        self.added == 0 && self.removed == 0 && self.changed == 0 && !self.groups_changed
    }

    pub fn summary_text(&self) -> String {
        let mut parts = Vec::new();
        if self.added > 0 {
            parts.push(format!("+{}", self.added));
        }
        if self.removed > 0 {
            parts.push(format!("-{}", self.removed));
        }
        if self.changed > 0 {
            parts.push(format!("~{}", self.changed));
        }
        if parts.is_empty() && self.groups_changed {
            parts.push("分组变更".to_string());
        }
        parts.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_entry(
        root: &str,
        rel: &str,
        name: &str,
        kind: RepoKind,
        branch: &str,
        dirty: u32,
        ahead: u32,
    ) -> RepoEntry {
        let root_path = PathBuf::from(root);
        let rel_path = PathBuf::from(rel);
        let full = root_path.join(&rel_path);
        RepoEntry {
            path: full,
            rel_path: rel_path.clone(),
            rel_path_display: if rel.is_empty() {
                ".".to_string()
            } else {
                rel.replace('\\', "/")
            },
            name: name.to_string(),
            kind,
            is_bare: false,
            worktree_of: None,
            workspace_root: root_path,
            workspace_name: Path::new(root)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| root.to_string()),
            group_dir: rel_path.parent().map(display_path).unwrap_or_default(),
            submodules: Vec::new(),
            status: RepoStatusInfo {
                phase: RepoStatusPhase::Ready,
                branch: Some(branch.to_string()),
                dirty: Some(dirty),
                ahead: Some(ahead),
                behind: Some(0),
                ..RepoStatusInfo::default()
            },
        }
    }

    #[test]
    fn store_roundtrip_and_dedupe_through_temp_dir() {
        let dir = std::env::temp_dir().join(format!(
            "bosk-repo-list-store-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = WorkspaceStore::default();
        let root_a = normalize_absolute_path(Path::new("a"));
        let root_b = normalize_absolute_path(Path::new("b"));
        let excluded = root_a.join("repo-one");
        assert!(store.add_root(&root_a));
        assert!(!store.add_root(&root_a));
        assert!(store.add_root(&root_b));
        store.exclude(&excluded);
        store.save(&dir).expect("save workspaces.json");
        assert!(WorkspaceStore::file(&dir).is_file());
        let mut loaded = WorkspaceStore::load(&dir).expect("load workspaces.json");
        assert_eq!(loaded.roots.len(), 2);
        assert!(loaded.contains_root(&root_a));
        assert!(loaded.is_excluded(&excluded));
        assert!(loaded.remove_root(&root_a));
        assert!(!loaded.remove_root(&root_a));
        let loaded_again = WorkspaceStore::load(&dir).unwrap();
        assert_eq!(loaded_again.roots.len(), 2, "磁盘未改动（load 不保存）");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_workspace_store_is_empty_default() {
        let dir =
            std::env::temp_dir().join(format!("bosk-repo-list-missing-{}", std::process::id()));
        let store = WorkspaceStore::load(&dir).expect("missing file -> default");
        assert_eq!(store, WorkspaceStore::default());
    }

    #[test]
    fn cache_path_is_stable_and_inside_state_dir() {
        let state = Path::new("state");
        let a = workspace_cache_path(state, Path::new(r"C:\work\ws"));
        let b = workspace_cache_path(state, Path::new("C:/work/ws/"));
        assert_eq!(a, b, "等价路径映射到同一缓存文件");
        assert!(a.starts_with(state.join(WORKSPACE_CACHE_DIR)));
        assert_eq!(a.extension().and_then(|e| e.to_str()), Some("json"));
    }

    #[test]
    fn filter_matches_name_and_relative_path_case_insensitively() {
        let entries = vec![
            synthetic_entry("ws", "apps/beta", "beta", RepoKind::Repo, "main", 0, 0),
            synthetic_entry("ws", "group/gamma", "gamma", RepoKind::Repo, "main", 0, 0),
            synthetic_entry("ws", "", "alpha", RepoKind::Repo, "main", 0, 0),
        ];
        let opts = RepoListOptions {
            query: "GAMMA".to_string(),
            ..RepoListOptions::default()
        };
        let proj = build_repo_projection(&entries, &opts);
        assert_eq!(proj.matched_repos, 1);
        assert_eq!(proj.total_repos, 3);
        assert!(matches!(&proj.rows[0], RepoListRow::Repo(e) if e.name == "gamma"));

        let by_path = RepoListOptions {
            query: "apps/".to_string(),
            ..RepoListOptions::default()
        };
        let proj = build_repo_projection(&entries, &by_path);
        assert_eq!(proj.matched_repos, 1);
        assert!(matches!(&proj.rows[0], RepoListRow::Repo(e) if e.name == "beta"));
    }

    #[test]
    fn grouping_by_directory_and_sorting_modes() {
        let entries = vec![
            synthetic_entry("ws", "apps/zeta", "zeta", RepoKind::Repo, "main", 3, 0),
            synthetic_entry("ws", "apps/beta", "beta", RepoKind::Repo, "main", 0, 2),
            synthetic_entry("ws", "group/gamma", "gamma", RepoKind::Repo, "main", 1, 0),
            synthetic_entry("ws", "", "rootrepo", RepoKind::Repo, "main", 0, 0),
        ];
        let grouped = build_repo_projection(
            &entries,
            &RepoListOptions {
                group_by_dir: true,
                sort: RepoSort::Name,
                ..RepoListOptions::default()
            },
        );
        assert_eq!(grouped.group_count, 3);
        let labels: Vec<String> = grouped
            .rows
            .iter()
            .filter_map(|row| match row {
                RepoListRow::Group(group) => Some(group.label.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, vec!["ws", "ws/apps", "ws/group"]);
        // apps 组内按名称：beta, zeta。
        let names: Vec<String> = grouped
            .rows
            .iter()
            .filter_map(|row| match row {
                RepoListRow::Repo(entry) => Some(entry.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["rootrepo", "beta", "zeta", "gamma"]);

        let path_sorted = build_repo_projection(
            &entries,
            &RepoListOptions {
                sort: RepoSort::Path,
                ..RepoListOptions::default()
            },
        );
        let names: Vec<String> = path_sorted
            .rows
            .iter()
            .filter_map(|row| match row {
                RepoListRow::Repo(entry) => Some(entry.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["rootrepo", "beta", "zeta", "gamma"]);

        let status_sorted = build_repo_projection(
            &entries,
            &RepoListOptions {
                sort: RepoSort::Status,
                ..RepoListOptions::default()
            },
        );
        let names: Vec<String> = status_sorted
            .rows
            .iter()
            .filter_map(|row| match row {
                RepoListRow::Repo(entry) => Some(entry.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["zeta", "gamma", "beta", "rootrepo"]);
    }

    #[test]
    fn status_gate_limits_auto_refresh_and_allows_force() {
        let start = Instant::now();
        let mut gate = StatusRefreshGate::new(Duration::from_secs(1));
        assert_eq!(gate.try_start(start, false), StatusGateDecision::RunNow);
        assert_eq!(gate.try_start(start, true), StatusGateDecision::Busy);
        gate.finish();
        assert_eq!(
            gate.try_start(start + Duration::from_millis(200), false),
            StatusGateDecision::Delay(Duration::from_millis(800))
        );
        assert_eq!(
            gate.try_start(start + Duration::from_millis(200), true),
            StatusGateDecision::RunNow
        );
        gate.finish();
        assert_eq!(
            gate.try_start(start + Duration::from_millis(1200), false),
            StatusGateDecision::RunNow
        );
    }

    #[test]
    fn status_info_labels_cover_branch_detached_unborn_and_error() {
        let mut info = RepoStatusInfo::pending();
        assert_eq!(info.branch_label(), "—");
        info.phase = RepoStatusPhase::Ready;
        info.branch = Some("main".to_string());
        assert_eq!(info.branch_label(), "main");
        info.unborn = true;
        assert_eq!(info.branch_label(), "main (unborn)");
        info.detached = true;
        info.head_short = Some("abc1234".to_string());
        assert_eq!(info.branch_label(), "detached@abc1234");
        let err = RepoStatusInfo::error("boom");
        assert_eq!(err.phase, RepoStatusPhase::Error);
        assert_eq!(err.error.as_deref(), Some("boom"));
    }
}
