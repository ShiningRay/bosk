//! WorkspaceHub：多 Workspace 根的扫描 / 缓存 / watcher 增量重扫 / GitHub
//! 无关的轻量 git 状态加载中心。
//!
//! 线程模型（不阻塞 UI）：
//! - 扫描：每个根至多一个后台扫描线程；`WorkspaceScanner::scan/rescan`；
//!   完成写回 `Mutex<HubInner>` 并递增 revision（UI 泵按 revision 拉快照）；
//! - 缓存：每个根一个 `ScanCache` JSON（`<state-dir>/workspace-cache/`），
//!   构造时同步读缓存（列表立即可见），扫描完成后在后台线程保存；
//! - watcher：每根一个 `watcher::watch_repo(root)`，事件喂给
//!   `workspace_scan::RescanDebouncer`（默认 2s）后在后台触发 `rescan`；
//! - 状态：后台线程池（默认 4 并发）调用 `git-engine` status/refs 取分支 /
//!   ahead-behind / dirty / submodules；自动刷新经 [`StatusRefreshGate`]
//!   合并限频（默认 1s，强制刷新绕过）。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use git_engine::{GitEngine as _, RefKind, StatusKind};
use workspace_scan::{
    DiscoveredRepo, RepoKind, RescanDebouncer, ScanCache, ScanDiff, ScanReport, ScanStats,
    WorkspaceScanner,
};

use super::model::{
    RepoEntry, RepoStatusInfo, RepoStatusPhase, ScanDiffSummary, StatusGateDecision,
    StatusRefreshGate, WORKSPACE_CACHE_DIR, WorkspaceHubConfig, WorkspaceStore, fnv1a64,
    normalize_absolute_path, path_key, workspace_cache_path, workspace_name,
};

/// 根扫描阶段（快照对外展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootScanPhase {
    Idle,
    Scanning,
    Ready,
    Error(String),
}

/// 单个 Workspace 根的快照。
#[derive(Debug, Clone)]
pub struct WorkspaceRootSnapshot {
    pub path: PathBuf,
    pub name: String,
    pub phase: RootScanPhase,
    pub error: Option<String>,
    pub from_cache: bool,
    pub cache_timestamp_unix_secs: Option<u64>,
    pub last_scan_ms: Option<f64>,
    pub last_diff: Option<ScanDiffSummary>,
    pub scanning: bool,
    pub watch_active: bool,
    pub watch_error: Option<String>,
    pub repo_count: usize,
    pub worktree_count: usize,
    pub submodule_count: usize,
    pub stats: Option<ScanStats>,
}

/// 列表快照中的一条仓库（可直接转为 [`RepoEntry`]）。
#[derive(Debug, Clone)]
pub struct RepoSnapshot {
    pub repo: DiscoveredRepo,
    pub workspace_root: PathBuf,
    pub status: RepoStatusInfo,
    pub group_submodules: Vec<PathBuf>,
}

/// 多根合并后的完整快照（同一 revision 下一致）。
#[derive(Debug, Clone, Default)]
pub struct WorkspaceSnapshot {
    pub revision: u64,
    pub roots: Vec<WorkspaceRootSnapshot>,
    pub repos: Vec<RepoSnapshot>,
    pub excluded_count: usize,
    pub scanning: bool,
    pub statuses_pending: usize,
    pub status_running: bool,
    pub started: bool,
}

impl WorkspaceSnapshot {
    /// 转为行模型输入（保持快照中根顺序与仓库排序）。
    pub fn entries(&self) -> Vec<RepoEntry> {
        self.repos
            .iter()
            .map(|repo| {
                RepoEntry::from_discovered(
                    &repo.repo,
                    &repo.workspace_root,
                    repo.status.clone(),
                    &repo.group_submodules,
                )
            })
            .collect()
    }

    pub fn is_busy(&self) -> bool {
        self.scanning || self.status_running || self.statuses_pending > 0
    }
}

/// 右键「从 Workspace 移除」的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveRepoOutcome {
    /// 该仓库自身就是一个 Workspace 根：移除整个根。
    RemovedRoot,
    /// 仅从列表中排除该仓库（不删除磁盘目录，可被持久化）。
    Excluded,
    NotFound,
}

#[derive(Default)]
struct WatchSlot {
    watcher: Option<watcher::RepoWatcher>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    active: bool,
    error: Option<String>,
}

fn stop_watch_slot(mut slot: WatchSlot) {
    slot.stop.store(true, Ordering::Release);
    // 先 drop watcher：其 worker 退出并关闭 batch_tx → 我们的 watcher 线程
    // 的 recv_timeout 返回 Disconnected → 线程退出可 join。
    drop(slot.watcher.take());
    if let Some(handle) = slot.thread.take() {
        let _ = handle.join();
    }
}

struct RootState {
    path: PathBuf,
    report: Option<Arc<ScanReport>>,
    phase: RootScanPhase,
    error: Option<String>,
    from_cache: bool,
    cache_timestamp_unix_secs: Option<u64>,
    last_scan_ms: Option<f64>,
    last_diff: Option<ScanDiffSummary>,
    scan_running: bool,
    scan_again: bool,
    started: bool,
    watch: WatchSlot,
}

struct HubInner {
    store: WorkspaceStore,
    root_order: Vec<String>,
    roots: HashMap<String, RootState>,
    statuses: HashMap<String, RepoStatusInfo>,
    excluded_keys: HashSet<String>,
    revision: u64,
    started: bool,
    pending_status_all: bool,
    pending_status_paths: HashMap<String, PathBuf>,
    pending_status_force: bool,
    status_gate: StatusRefreshGate,
    status_deferred_scheduled: bool,
    status_generation: u64,
    status_refresh_starts: u64,
}

impl HubInner {
    /// 当前所有根中未排除的仓库（path_key → 路径）。
    fn current_repo_map(&self) -> HashMap<String, PathBuf> {
        let mut map = HashMap::new();
        for key in &self.root_order {
            let Some(root) = self.roots.get(key) else {
                continue;
            };
            let Some(report) = &root.report else {
                continue;
            };
            for repo in &report.repos {
                let repo_key = path_key(&repo.path);
                if !self.excluded_keys.contains(&repo_key) {
                    map.entry(repo_key).or_insert_with(|| repo.path.clone());
                }
            }
        }
        map
    }

    fn cleanup_statuses(&mut self) {
        let current = self.current_repo_map();
        self.statuses.retain(|key, _| current.contains_key(key));
        self.pending_status_paths
            .retain(|key, _| current.contains_key(key));
    }
}

/// 多 Workspace 根的扫描 / 缓存 / watcher / 状态中心（全局共享）。
pub struct WorkspaceHub {
    state_dir: PathBuf,
    config: WorkspaceHubConfig,
    inner: Mutex<HubInner>,
    revision: AtomicU64,
}

impl WorkspaceHub {
    /// 默认配置构造（仅加载 `workspaces.json` 与已存缓存，不启动后台线程）。
    pub fn new(state_dir: impl Into<PathBuf>) -> Arc<Self> {
        Self::with_config(state_dir, WorkspaceHubConfig::default())
    }

    pub fn with_config(state_dir: impl Into<PathBuf>, config: WorkspaceHubConfig) -> Arc<Self> {
        let raw_state_dir: PathBuf = state_dir.into();
        let state_dir = normalize_absolute_path(&raw_state_dir);
        let store = match WorkspaceStore::load(&state_dir) {
            Ok(store) => store,
            Err(err) => {
                eprintln!(
                    "ui-workbench: load {} failed, using empty workspace list: {err}",
                    WorkspaceStore::file(&state_dir).display()
                );
                WorkspaceStore::default()
            }
        };
        let excluded_keys: HashSet<String> =
            store.excluded.iter().map(|path| path_key(path)).collect();
        let mut inner = HubInner {
            store: store.clone(),
            root_order: Vec::new(),
            roots: HashMap::new(),
            statuses: HashMap::new(),
            excluded_keys,
            revision: 0,
            started: false,
            pending_status_all: false,
            pending_status_paths: HashMap::new(),
            pending_status_force: false,
            status_gate: StatusRefreshGate::new(config.status_refresh_min_interval),
            status_deferred_scheduled: false,
            status_generation: 0,
            status_refresh_starts: 0,
        };
        for root in &store.roots {
            let key = path_key(root);
            if inner.roots.contains_key(&key) {
                continue;
            }
            let cached = load_cached_report(&config, &state_dir, root);
            let (report, from_cache, cache_ts) = match cached {
                Some((report, ts)) => (Some(report), true, Some(ts)),
                None => (None, false, None),
            };
            inner.root_order.push(key.clone());
            inner.roots.insert(
                key,
                RootState {
                    path: root.clone(),
                    phase: if report.is_some() {
                        RootScanPhase::Ready
                    } else {
                        RootScanPhase::Idle
                    },
                    report,
                    error: None,
                    from_cache,
                    cache_timestamp_unix_secs: cache_ts,
                    last_scan_ms: None,
                    last_diff: None,
                    scan_running: false,
                    scan_again: false,
                    started: false,
                    watch: WatchSlot {
                        stop: Arc::new(AtomicBool::new(false)),
                        ..WatchSlot::default()
                    },
                },
            );
        }
        Arc::new(Self {
            state_dir,
            config,
            inner: Mutex::new(inner),
            revision: AtomicU64::new(0),
        })
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn config(&self) -> &WorkspaceHubConfig {
        &self.config
    }

    /// 当前变更代数（UI 泵低成本轮询）。
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn bump(&self, inner: &mut HubInner) {
        inner.revision += 1;
        self.revision.store(inner.revision, Ordering::Release);
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, HubInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 启动所有已持久化根（读缓存已就绪）的 watcher / 首次扫描 / 状态加载。
    /// 幂等；面板构造或 main 启动时调用。
    pub fn start(self: &Arc<Self>) {
        let (keys, had_new_cached) = {
            let mut inner = self.lock_inner();
            inner.started = true;
            let mut keys = Vec::new();
            let mut had_new_cached = false;
            for key in inner.root_order.clone() {
                let Some(root) = inner.roots.get(&key) else {
                    continue;
                };
                if root.started {
                    continue;
                }
                if root.report.is_some() {
                    had_new_cached = true;
                }
                keys.push(key);
            }
            (keys, had_new_cached)
        };
        for key in &keys {
            self.start_root(key);
        }
        if had_new_cached {
            self.request_status_refresh(None, false);
        }
    }

    /// 添加 Workspace 根：校验目录、读缓存（如有）、持久化、启动 watcher 与
    /// 后台扫描。`Ok(false)` = 已存在。
    pub fn add_root(self: &Arc<Self>, root: impl AsRef<Path>) -> Result<bool, String> {
        let root = normalize_absolute_path(root.as_ref());
        match std::fs::metadata(&root) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(format!("不是目录：{}", root.display())),
            Err(_) => return Err(format!("目录不存在：{}", root.display())),
        }
        let cached = load_cached_report(&self.config, &self.state_dir, &root);
        let (root_key, store_to_save, added) = {
            let mut inner = self.lock_inner();
            if inner.store.contains_root(&root) {
                return Ok(false);
            }
            inner.store.add_root(&root);
            let key = path_key(&root);
            let (report, from_cache, cache_ts) = match cached {
                Some((report, ts)) => (Some(report), true, Some(ts)),
                None => (None, false, None),
            };
            inner.root_order.push(key.clone());
            inner.roots.insert(
                key.clone(),
                RootState {
                    path: root.clone(),
                    phase: if report.is_some() {
                        RootScanPhase::Ready
                    } else {
                        RootScanPhase::Idle
                    },
                    report: report.clone(),
                    error: None,
                    from_cache,
                    cache_timestamp_unix_secs: cache_ts,
                    last_scan_ms: None,
                    last_diff: None,
                    scan_running: false,
                    scan_again: false,
                    started: false,
                    watch: WatchSlot {
                        stop: Arc::new(AtomicBool::new(false)),
                        ..WatchSlot::default()
                    },
                },
            );
            self.bump(&mut inner);
            (key, inner.store.clone(), report.is_some())
        };
        if let Err(err) = store_to_save.save(&self.state_dir) {
            eprintln!(
                "ui-workbench: save {} failed: {err}",
                WorkspaceStore::file(&self.state_dir).display()
            );
        }
        self.start_root(&root_key);
        if added {
            self.request_status_refresh(None, false);
        }
        Ok(true)
    }

    /// 移除整个 Workspace 根（停止 watcher + 从持久化删除）。
    pub fn remove_root(self: &Arc<Self>, root: &Path) -> bool {
        let root = normalize_absolute_path(root);
        let key = path_key(&root);
        let (slot, store_to_save) = {
            let mut inner = self.lock_inner();
            let removed_store = inner.store.remove_root(&root);
            let removed_state = inner.roots.remove(&key);
            if !removed_store && removed_state.is_none() {
                return false;
            }
            inner.root_order.retain(|existing| existing != &key);
            let slot = removed_state.map(|mut root_state| {
                root_state.watch.stop.store(true, Ordering::Release);
                std::mem::take(&mut root_state.watch)
            });
            inner.cleanup_statuses();
            self.bump(&mut inner);
            (slot, inner.store.clone())
        };
        if let Some(slot) = slot {
            stop_watch_slot(slot);
        }
        if let Err(err) = store_to_save.save(&self.state_dir) {
            eprintln!(
                "ui-workbench: save {} failed: {err}",
                WorkspaceStore::file(&self.state_dir).display()
            );
        }
        true
    }

    /// 右键「从 Workspace 移除」：若仓库即 Workspace 根则移除根，否则仅从
    /// 列表排除该仓库（不删除磁盘目录，持久化到 `workspaces.json`）。
    pub fn remove_repo(self: &Arc<Self>, repo: &Path) -> RemoveRepoOutcome {
        let repo = normalize_absolute_path(repo);
        let repo_key = path_key(&repo);
        let root_match = {
            let inner = self.lock_inner();
            inner
                .store
                .roots
                .iter()
                .find(|root| path_key(root) == repo_key)
                .cloned()
        };
        if let Some(root) = root_match {
            if self.remove_root(&root) {
                return RemoveRepoOutcome::RemovedRoot;
            }
            return RemoveRepoOutcome::NotFound;
        }
        let store_to_save = {
            let mut inner = self.lock_inner();
            inner.store.exclude(&repo);
            inner.excluded_keys.insert(repo_key.clone());
            inner.statuses.remove(&repo_key);
            inner.pending_status_paths.remove(&repo_key);
            self.bump(&mut inner);
            inner.store.clone()
        };
        if let Err(err) = store_to_save.save(&self.state_dir) {
            eprintln!(
                "ui-workbench: save {} failed: {err}",
                WorkspaceStore::file(&self.state_dir).display()
            );
        }
        RemoveRepoOutcome::Excluded
    }

    /// 手动刷新全部根（立即重扫）；`force_status` 时同时强制刷新全部状态
    /// （绕过自动刷新限频）。
    pub fn refresh_all(self: &Arc<Self>, force_status: bool) {
        let keys: Vec<String> = {
            let inner = self.lock_inner();
            inner.root_order.clone()
        };
        for key in &keys {
            self.spawn_scan_for(key);
        }
        if force_status {
            self.request_status_refresh(None, true);
        }
    }

    fn start_root(self: &Arc<Self>, key: &str) {
        let (path, should_start) = {
            let mut inner = self.lock_inner();
            let Some(root) = inner.roots.get_mut(key) else {
                return;
            };
            if root.started {
                return;
            }
            root.started = true;
            (root.path.clone(), true)
        };
        if !should_start {
            return;
        }
        let _ = path;
        if self.config.watch_enabled {
            self.start_watcher_for(key);
        }
        self.spawn_scan_for(key);
    }

    // -----------------------------------------------------------------------
    // scanning + cache
    // -----------------------------------------------------------------------

    fn spawn_scan_for(self: &Arc<Self>, key: &str) {
        let job = {
            let mut inner = self.lock_inner();
            let Some(root) = inner.roots.get_mut(key) else {
                return;
            };
            if root.scan_running {
                root.scan_again = true;
                return;
            }
            root.scan_running = true;
            if root.report.is_none() {
                root.phase = RootScanPhase::Scanning;
            }
            let job = (root.path.clone(), root.report.clone());
            self.bump(&mut inner);
            job
        };
        let (root_path, previous) = job;
        let weak = Arc::downgrade(self);
        let root_key = key.to_string();
        let config = self.config.clone();
        let spawned = thread::Builder::new()
            .name("bosk-workspace-scan".into())
            .spawn(move || {
                run_scan_thread(weak, root_key, root_path, previous, config);
            });
        if let Err(err) = spawned {
            let mut inner = self.lock_inner();
            if let Some(root) = inner.roots.get_mut(key) {
                root.scan_running = false;
                root.scan_again = false;
                root.phase = RootScanPhase::Error(format!("无法启动扫描线程：{err}"));
                root.error = Some(format!("无法启动扫描线程：{err}"));
            }
            self.bump(&mut inner);
        }
    }

    /// 供 watcher 线程调用：触发某根的增量重扫（后台线程，不阻塞）。
    pub(crate) fn request_rescan_key(self: &Arc<Self>, key: &str) {
        self.spawn_scan_for(key);
    }

    fn finish_scan_success(
        self: &Arc<Self>,
        key: &str,
        report: ScanReport,
        diff: ScanDiffSummary,
        status_paths: Vec<PathBuf>,
        elapsed_ms: f64,
    ) {
        let report = Arc::new(report);
        let cache_path = workspace_cache_path(&self.state_dir, &report.root);
        let again = {
            let mut inner = self.lock_inner();
            let Some(root) = inner.roots.get_mut(key) else {
                return;
            };
            root.report = Some(Arc::clone(&report));
            root.phase = RootScanPhase::Ready;
            root.error = None;
            root.from_cache = false;
            root.cache_timestamp_unix_secs = Some(now_unix_secs());
            root.last_scan_ms = Some(elapsed_ms);
            if !diff.is_empty() {
                root.last_diff = Some(diff);
            }
            root.scan_running = false;
            let again = root.scan_again;
            root.scan_again = false;
            inner.cleanup_statuses();
            self.bump(&mut inner);
            again
        };
        // 缓存保存（后台扫描线程内完成）。
        let scanner_config = self.config.scan_config.clone();
        let cache = ScanCache::now(&report, &scanner_config);
        if let Err(err) = cache.save(&cache_path) {
            eprintln!(
                "ui-workbench: save scan cache {} failed: {err}",
                cache_path.display()
            );
        }
        if !status_paths.is_empty() {
            self.request_status_refresh(Some(status_paths), false);
        }
        if again {
            self.spawn_scan_for(key);
        }
    }

    fn finish_scan_error(self: &Arc<Self>, key: &str, message: String, elapsed_ms: f64) {
        let again = {
            let mut inner = self.lock_inner();
            let Some(root) = inner.roots.get_mut(key) else {
                return;
            };
            root.last_scan_ms = Some(elapsed_ms);
            root.error = Some(message.clone());
            if root.report.is_none() {
                root.phase = RootScanPhase::Error(message);
            }
            root.scan_running = false;
            let again = root.scan_again;
            root.scan_again = false;
            self.bump(&mut inner);
            again
        };
        if again {
            self.spawn_scan_for(key);
        }
    }

    // -----------------------------------------------------------------------
    // root watcher + RescanDebouncer
    // -----------------------------------------------------------------------

    fn start_watcher_for(self: &Arc<Self>, key: &str) {
        let root_path = {
            let inner = self.lock_inner();
            let Some(root) = inner.roots.get(key) else {
                return;
            };
            if root.watch.watcher.is_some() || root.watch.thread.is_some() {
                return;
            }
            root.path.clone()
        };
        match watcher::watch_repo(&root_path) {
            Ok((repo_watcher, rx)) => {
                let stop = Arc::new(AtomicBool::new(false));
                let weak = Arc::downgrade(self);
                let root_key = key.to_string();
                let debounce = self.config.rescan_debounce;
                let event_path = root_path.clone();
                let stop_thread = Arc::clone(&stop);
                let spawned = thread::Builder::new()
                    .name("bosk-workspace-watch".into())
                    .spawn(move || {
                        watcher_loop(weak, root_key, event_path, rx, stop_thread, debounce);
                    });
                match spawned {
                    Ok(handle) => {
                        let mut repo_watcher = Some(repo_watcher);
                        let mut handle = Some(handle);
                        let mut inserted = false;
                        {
                            let mut inner = self.lock_inner();
                            if let Some(root) = inner.roots.get_mut(key) {
                                root.watch.watcher = repo_watcher.take();
                                root.watch.stop = Arc::clone(&stop);
                                root.watch.thread = handle.take();
                                root.watch.active = true;
                                root.watch.error = None;
                                self.bump(&mut inner);
                                inserted = true;
                            }
                        }
                        if !inserted {
                            // 根已被移除：停止刚建立的 watcher/线程。
                            stop.store(true, Ordering::Release);
                            drop(repo_watcher.take());
                            if let Some(handle) = handle.take() {
                                let _ = handle.join();
                            }
                        }
                    }
                    Err(err) => {
                        drop(repo_watcher);
                        let mut inner = self.lock_inner();
                        if let Some(root) = inner.roots.get_mut(key) {
                            root.watch.error = Some(format!("无法启动根目录 watcher 线程：{err}"));
                            self.bump(&mut inner);
                        }
                    }
                }
            }
            Err(err) => {
                let mut inner = self.lock_inner();
                if let Some(root) = inner.roots.get_mut(key) {
                    root.watch.error = Some(err.to_string());
                    self.bump(&mut inner);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // lightweight repo status (bounded concurrency, coalesced refresh)
    // -----------------------------------------------------------------------

    /// 请求刷新仓库轻量状态。`paths = None` 表示当前全部仓库；`force = true`
    /// 绕过自动刷新最小间隔（手动刷新按钮）。请求会合并（running 期间的新
    /// 请求进 pending，限频窗口内的自动请求延后一次执行）。
    pub fn request_status_refresh(self: &Arc<Self>, paths: Option<Vec<PathBuf>>, force: bool) {
        if !self.config.status_enabled {
            return;
        }
        {
            let mut inner = self.lock_inner();
            match paths {
                Some(paths) => {
                    for path in paths {
                        inner.pending_status_paths.insert(path_key(&path), path);
                    }
                }
                None => inner.pending_status_all = true,
            }
            if force {
                inner.pending_status_force = true;
            }
        }
        self.maybe_start_status_refresh();
    }

    fn maybe_start_status_refresh(self: &Arc<Self>) {
        let (paths, generation) = {
            let mut inner = self.lock_inner();
            if inner.pending_status_paths.is_empty() && !inner.pending_status_all {
                return;
            }
            if inner.status_gate.is_running() {
                return;
            }
            let now = Instant::now();
            let force = inner.pending_status_force;
            match inner.status_gate.try_start(now, force) {
                StatusGateDecision::RunNow => {}
                StatusGateDecision::Busy => return,
                StatusGateDecision::Delay(delay) => {
                    if !inner.status_deferred_scheduled {
                        inner.status_deferred_scheduled = true;
                        drop(inner);
                        self.schedule_status_deferred(delay);
                    }
                    return;
                }
            }
            let pending_all = std::mem::take(&mut inner.pending_status_all);
            let pending_paths = std::mem::take(&mut inner.pending_status_paths);
            inner.pending_status_force = false;
            let current = inner.current_repo_map();
            let mut paths: Vec<PathBuf> = if pending_all {
                let mut all: Vec<PathBuf> = current.values().cloned().collect();
                all.sort_by_key(|path| path_key(path));
                all
            } else {
                let mut selected = Vec::new();
                for (key, path) in pending_paths {
                    if let Some(current_path) = current.get(&key) {
                        selected.push(current_path.clone());
                    } else {
                        let _ = path;
                    }
                }
                selected.sort_by_key(|path| path_key(path));
                selected
            };
            paths.dedup_by(|a, b| path_key(a) == path_key(b));
            if paths.is_empty() {
                inner.status_gate.finish();
                return;
            }
            inner.status_generation += 1;
            inner.status_refresh_starts += 1;
            let generation = inner.status_generation;
            for path in &paths {
                let key = path_key(path);
                let needs_pending = match inner.statuses.get(&key) {
                    Some(info) => info.phase != RepoStatusPhase::Ready,
                    None => true,
                };
                if needs_pending {
                    inner.statuses.insert(key, RepoStatusInfo::pending());
                }
            }
            self.bump(&mut inner);
            (paths, generation)
        };
        self.spawn_status_workers(paths, generation);
    }

    fn schedule_status_deferred(self: &Arc<Self>, delay: Duration) {
        let weak = Arc::downgrade(self);
        let _ = thread::Builder::new()
            .name("bosk-status-defer".into())
            .spawn(move || {
                thread::sleep(delay);
                if let Some(hub) = weak.upgrade() {
                    {
                        let mut inner = hub.lock_inner();
                        inner.status_deferred_scheduled = false;
                    }
                    hub.maybe_start_status_refresh();
                }
            });
    }

    fn spawn_status_workers(self: &Arc<Self>, paths: Vec<PathBuf>, generation: u64) {
        if paths.is_empty() {
            return;
        }
        let workers = self.config.status_workers.clamp(1, 16).min(paths.len());
        let queue = Arc::new(Mutex::new(VecDeque::from(paths)));
        let weak = Arc::downgrade(self);
        let spawned = thread::Builder::new()
            .name("bosk-repo-status".into())
            .spawn(move || {
                std::thread::scope(|scope| {
                    for _ in 0..workers {
                        let queue = Arc::clone(&queue);
                        let weak = weak.clone();
                        scope.spawn(move || {
                            loop {
                                let path = {
                                    let mut queue = queue
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                                    queue.pop_front()
                                };
                                let Some(path) = path else {
                                    break;
                                };
                                if weak.upgrade().is_none() {
                                    break;
                                }
                                let info = load_repo_status(&path);
                                let Some(hub) = weak.upgrade() else {
                                    break;
                                };
                                let mut inner = hub.lock_inner();
                                if inner.status_generation != generation {
                                    break;
                                }
                                let key = path_key(&path);
                                inner.statuses.insert(key, info);
                                hub.bump(&mut inner);
                            }
                        });
                    }
                });
                if let Some(hub) = weak.upgrade() {
                    {
                        let mut inner = hub.lock_inner();
                        if inner.status_generation == generation {
                            inner.status_gate.finish();
                            hub.bump(&mut inner);
                        }
                    }
                    hub.maybe_start_status_refresh();
                }
            });
        if let Err(err) = spawned {
            let mut inner = self.lock_inner();
            if inner.status_generation == generation {
                inner.status_gate.finish();
                self.bump(&mut inner);
            }
            eprintln!("ui-workbench: spawn status workers failed: {err}");
        }
    }

    // -----------------------------------------------------------------------
    // snapshots
    // -----------------------------------------------------------------------

    /// 当前完整快照（根 + 仓库 + 状态）。UI 仅在 revision 变化时调用。
    pub fn snapshot(&self) -> WorkspaceSnapshot {
        let inner = self.lock_inner();
        let mut roots = Vec::with_capacity(inner.root_order.len());
        let mut repos = Vec::new();
        let mut statuses_pending = 0usize;
        for key in &inner.root_order {
            let Some(root) = inner.roots.get(key) else {
                continue;
            };
            let report = root.report.as_ref();
            let (repo_count, worktree_count, submodule_count) = match report {
                Some(report) => (
                    report.repos.len(),
                    report
                        .repos
                        .iter()
                        .filter(|repo| repo.kind == RepoKind::Worktree)
                        .count(),
                    report
                        .groups
                        .iter()
                        .map(|group| group.submodules.len())
                        .sum(),
                ),
                None => (0, 0, 0),
            };
            roots.push(WorkspaceRootSnapshot {
                path: root.path.clone(),
                name: workspace_name(&root.path),
                phase: root.phase.clone(),
                error: root.error.clone(),
                from_cache: root.from_cache,
                cache_timestamp_unix_secs: root.cache_timestamp_unix_secs,
                last_scan_ms: root.last_scan_ms,
                last_diff: root.last_diff,
                scanning: root.scan_running,
                watch_active: root.watch.active && root.watch.watcher.is_some(),
                watch_error: root.watch.error.clone(),
                repo_count,
                worktree_count,
                submodule_count,
                stats: report.map(|report| report.stats.clone()),
            });
            let Some(report) = report else {
                continue;
            };
            let group_subs: HashMap<String, Vec<PathBuf>> = report
                .groups
                .iter()
                .map(|group| (path_key(&group.main), group.submodules.clone()))
                .collect();
            for repo in &report.repos {
                let repo_key = path_key(&repo.path);
                if inner.excluded_keys.contains(&repo_key) {
                    continue;
                }
                let status = match inner.statuses.get(&repo_key) {
                    Some(info) => info.clone(),
                    None if self.config.status_enabled => RepoStatusInfo::pending(),
                    None => RepoStatusInfo::disabled(),
                };
                if matches!(
                    status.phase,
                    RepoStatusPhase::Pending | RepoStatusPhase::Loading
                ) {
                    statuses_pending += 1;
                }
                repos.push(RepoSnapshot {
                    repo: repo.clone(),
                    workspace_root: root.path.clone(),
                    status,
                    group_submodules: group_subs.get(&repo_key).cloned().unwrap_or_default(),
                });
            }
        }
        WorkspaceSnapshot {
            revision: inner.revision,
            roots,
            repos,
            excluded_count: inner.excluded_keys.len(),
            scanning: inner.roots.values().any(|root| root.scan_running),
            statuses_pending,
            status_running: inner.status_gate.is_running(),
            started: inner.started,
        }
    }

    /// 状态刷新启动次数（测试断言合并限频用）。
    pub fn status_refresh_starts(&self) -> u64 {
        self.lock_inner().status_refresh_starts
    }

    /// 某根根目录 watcher 是否活跃（测试用）。
    pub fn root_watch_active(&self, root: &Path) -> bool {
        let key = path_key(root);
        let inner = self.lock_inner();
        inner
            .roots
            .get(&key)
            .is_some_and(|state| state.watch.active && state.watch.watcher.is_some())
    }
}

impl Drop for WorkspaceHub {
    fn drop(&mut self) {
        let slots: Vec<WatchSlot> = {
            let mut inner = self.lock_inner();
            let mut slots = Vec::new();
            for key in inner.root_order.clone() {
                if let Some(root) = inner.roots.get_mut(&key) {
                    root.watch.stop.store(true, Ordering::Release);
                    slots.push(std::mem::take(&mut root.watch));
                }
            }
            slots
        };
        for slot in slots {
            stop_watch_slot(slot);
        }
    }
}

fn load_cached_report(
    config: &WorkspaceHubConfig,
    state_dir: &Path,
    root: &Path,
) -> Option<(Arc<ScanReport>, u64)> {
    let cache_path = workspace_cache_path(state_dir, root);
    if !cache_path.is_file() {
        return None;
    }
    match ScanCache::load_if_valid(&cache_path, root, &config.scan_config) {
        Ok(Some(cache)) => {
            let ts = cache.timestamp_unix_secs;
            Some((Arc::new(cache.to_report()), ts))
        }
        Ok(None) => None,
        Err(err) => {
            eprintln!(
                "ui-workbench: load scan cache {} failed: {err}",
                cache_path.display()
            );
            None
        }
    }
}

fn run_scan_thread(
    weak: Weak<WorkspaceHub>,
    key: String,
    root_path: PathBuf,
    previous: Option<Arc<ScanReport>>,
    config: WorkspaceHubConfig,
) {
    let started = Instant::now();
    let scanner = WorkspaceScanner::new(config.scan_config.clone());
    enum Outcome {
        Ok {
            report: ScanReport,
            diff: ScanDiffSummary,
            paths: Vec<PathBuf>,
        },
        Err(String),
    }
    let outcome = match previous {
        Some(previous) => match scanner.rescan(&root_path, &previous) {
            Ok(incremental) => {
                let paths = status_refresh_paths_from_diff(&incremental.diff);
                Outcome::Ok {
                    report: incremental.report,
                    diff: summary_from_diff(&incremental.diff),
                    paths,
                }
            }
            Err(err) => Outcome::Err(err.to_string()),
        },
        None => match scanner.scan(&root_path) {
            Ok(report) => {
                let paths = report.repos.iter().map(|repo| repo.path.clone()).collect();
                Outcome::Ok {
                    report,
                    diff: ScanDiffSummary::default(),
                    paths,
                }
            }
            Err(err) => Outcome::Err(err.to_string()),
        },
    };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let Some(hub) = weak.upgrade() else {
        return;
    };
    match outcome {
        Outcome::Ok {
            report,
            diff,
            paths,
        } => hub.finish_scan_success(&key, report, diff, paths, elapsed_ms),
        Outcome::Err(message) => hub.finish_scan_error(&key, message, elapsed_ms),
    }
}

fn summary_from_diff(diff: &ScanDiff) -> ScanDiffSummary {
    ScanDiffSummary {
        added: diff.added.len(),
        removed: diff.removed.len(),
        changed: diff.changed.len(),
        groups_changed: diff.groups_changed,
    }
}

fn status_refresh_paths_from_diff(diff: &ScanDiff) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = diff
        .added
        .iter()
        .map(|repo| repo.path.clone())
        .chain(diff.changed.iter().map(|change| change.after.path.clone()))
        .collect();
    paths.sort_by_key(|path| path_key(path));
    paths.dedup_by(|a, b| path_key(a) == path_key(b));
    paths
}

fn watcher_loop(
    weak: Weak<WorkspaceHub>,
    root_key: String,
    event_path: PathBuf,
    rx: std::sync::mpsc::Receiver<watcher::ChangeBatch>,
    stop: Arc<AtomicBool>,
    debounce: Duration,
) {
    let mut debouncer = RescanDebouncer::new(debounce);
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let now = Instant::now();
        if debouncer.poll_due(now).is_some() {
            if let Some(hub) = weak.upgrade() {
                hub.request_rescan_key(&root_key);
            } else {
                break;
            }
        }
        let now = Instant::now();
        let timeout = debouncer
            .next_deadline()
            .map(|deadline| deadline.saturating_duration_since(now))
            .unwrap_or(Duration::from_millis(100))
            .min(Duration::from_millis(100));
        match rx.recv_timeout(timeout) {
            Ok(_batch) => {
                debouncer.record_event(event_path.clone(), Instant::now());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// lightweight per-repo git status
// ---------------------------------------------------------------------------

/// 后台取单仓轻量状态：git-engine HEAD/refs/status + 上游 ahead/behind +
/// `.gitmodules` 关联。失败返回 `Error` 阶段（不影响其它仓库）。
fn load_repo_status(path: &Path) -> RepoStatusInfo {
    let engine = match git_engine::open(path) {
        Ok(engine) => engine,
        Err(err) => return RepoStatusInfo::error(format!("打开仓库失败：{err}")),
    };
    let head = match engine.resolve_head() {
        Ok(head) => head,
        Err(err) => return RepoStatusInfo::error(format!("解析 HEAD 失败：{err}")),
    };
    let refs = engine.list_refs().unwrap_or_default();
    let branch = head.branch.clone().or_else(|| {
        refs.iter()
            .find(|info| info.kind == RefKind::LocalBranch && info.is_head)
            .map(|info| info.name.clone())
    });
    let detached = head.detached;
    let unborn = head.unborn;
    let head_short = head.commit.map(|oid| oid.hex_prefix(7));
    let entries = match engine.status() {
        Ok(entries) => entries,
        Err(err) => {
            return RepoStatusInfo {
                phase: RepoStatusPhase::Error,
                branch,
                detached,
                unborn,
                head_short,
                error: Some(format!("status 失败：{err}")),
                ..RepoStatusInfo::default()
            };
        }
    };
    let dirty = entries.len() as u32;
    let staged = entries.iter().filter(|entry| entry.index.is_some()).count() as u32;
    let untracked = entries
        .iter()
        .filter(|entry| entry.kind == StatusKind::Untracked)
        .count() as u32;
    let has_remote_ref = refs.iter().any(|info| info.kind == RefKind::RemoteBranch);
    let (ahead, behind) = if !detached && !unborn && has_remote_ref {
        ahead_behind_via_git(path)
    } else {
        (None, None)
    };
    let submodules = read_gitmodules(path);
    RepoStatusInfo {
        phase: RepoStatusPhase::Ready,
        branch,
        detached,
        unborn,
        head_short,
        ahead,
        behind,
        dirty: Some(dirty),
        staged: Some(staged),
        untracked: Some(untracked),
        submodules,
        error: None,
    }
}

/// `git rev-list --left-right --count HEAD...@{upstream}` → (ahead, behind)。
fn ahead_behind_via_git(path: &Path) -> (Option<u32>, Option<u32>) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output();
    let Ok(output) = output else {
        return (None, None);
    };
    if !output.status.success() {
        return (None, None);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.split_whitespace();
    let ahead = parts.next().and_then(|part| part.parse::<u32>().ok());
    let behind = parts.next().and_then(|part| part.parse::<u32>().ok());
    match (ahead, behind) {
        (Some(ahead), Some(behind)) => (Some(ahead), Some(behind)),
        _ => (None, None),
    }
}

/// 解析 `.gitmodules` 中的 `path = ...` 条目（相对仓库根，`/` 分隔）。
fn read_gitmodules(repo: &Path) -> Vec<String> {
    let gitmodules = repo.join(".gitmodules");
    if !gitmodules.is_file() {
        return Vec::new();
    }
    let Ok(contents) = std::fs::read_to_string(&gitmodules) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("path") {
            continue;
        }
        let value = value.trim().trim_matches('"').replace('\\', "/");
        if !value.is_empty() {
            paths.push(value);
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// 缓存目录路径（测试/诊断用）。
pub fn workspace_cache_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(WORKSPACE_CACHE_DIR)
}

/// 缓存文件名哈希（测试用）。
pub fn workspace_cache_file_name(root: &Path) -> String {
    let hash = fnv1a64(path_key(&normalize_absolute_path(root)).as_bytes());
    format!("{hash:016x}.json")
}

/// ahead/behind 辅助函数对外测试（真实 git 仓库）。
pub fn ahead_behind_for_test(path: &Path) -> (Option<u32>, Option<u32>) {
    ahead_behind_via_git(path)
}

/// 单仓轻量状态对外测试入口（真实仓库）。
pub fn load_repo_status_for_test(path: &Path) -> RepoStatusInfo {
    load_repo_status(path)
}

/// 单仓轻量状态（分支 / ahead-behind / dirty / submodules）生产入口。
///
/// 分列视图（#50）的非焦点列只调用本函数取轻量状态行，绝不启动提交历史
/// 流或 Diff 请求；失败以 `RepoStatusPhase::Error` 返回，不影响其它列。
pub fn load_lightweight_status(path: &Path) -> RepoStatusInfo {
    load_repo_status(path)
}
