//! Status 工作区文件列表（issue #20 / docs/plan.md §7 Phase 1）：底 dock
//! [`crate::panels::StatusPanel`] 的真实内容实现。
//!
//! # 数据（0 主线程 IO）
//!
//! 当前活动标签的仓库会话经 [`crate::commit_graph::CommitGraphSession`] 的
//! 引擎在后台线程调用 `GitEngine::status()` / `status_with(StatusImpl)`，
//! 结果写入 [`StatusHub`]（单调 revision + loading/error 快照）；面板泵
//! 以固定间隔非阻塞读快照，有变化才更新共享行表并 `cx.notify()`（避免每次
//! 事件逐条刷新）。
//!
//! # 分组（staged / unstaged / untracked / unmerged）
//!
//! [`StatusViewData::from_entries`] 把统一 [`StatusEntry`] 模型分组：
//! - **未解决冲突（Unmerged）**：`kind == Unmerged`（porcelain `u` 记录），
//!   独立分组 + 红色 `U` + 「冲突」标记；
//! - **已暂存（Staged）**：`index` 位存在（index vs HEAD），字母取
//!   [`state_letter`]（M/A/D/R/C/T/U）；
//! - **未暂存（Unstaged）**：`worktree` 位存在（worktree vs index）；
//! - **未跟踪（Untracked）**：`kind == Untracked`，字母 `?`；
//! - 同一文件可同时出现在 Staged 与 Unstaged（如 `MM`）；
//! - rename/copy 行显示 `orig_path → path`（`StatusRow::display`）。
//!
//! # 虚拟列表（§8 R3）
//!
//! 展平后的 [`FlatRow`]（分组头 + 文件行）交给 [`crate::virtual_list`] 的
//! 虚拟 `List`（固定行高 [`STATUS_ROW_HEIGHT`]）；只对可视行生成元素，
//! 50k 级脏区不把整表铺进元素树。
//!
//! # watcher 驱动刷新（防抖合并）
//!
//! 每仓库标签会话用 `watcher::watch_repo(repo_path)` 建立监听：worker 线程
//! 在 800ms 防抖窗口结束后交付一个 [`watcher::ChangeBatch`]；本模块的监听
//! 线程收到非空批次 → 触发 `StatusHub::refresh()`（与在飞扫描合并：期间
//! 到达的批次合并为一次 pending 重扫）→ 后台重读 status → 更新快照 →
//! 面板泵通知虚拟列表重绘。切标签/关闭标签时 [`StatusHub::stop_watch`]
//! 停止监听并 join 线程（`RepoWatcher` drop 即停，无泄漏）；手动刷新按钮
//! 走同一 `refresh()` 入口。
//!
//! # 暂存 / 取消暂存（issue #115 / #112 UI 部分）
//!
//! 每行右侧提供显式操作按钮：已暂存行「取消暂存」（`unstage_paths`），
//! 未暂存 / 未跟踪 / 未解决冲突行「暂存」（`stage_paths`）；rename 行同时
//! 传递 `orig_path` 与 `path`（git 的 rename 在索引中由「删旧 + 加新」两个
//! 条目构成，只传一侧会留下半暂存状态）。工具栏提供「全部暂存」
//! （`stage_all`）与「全部取消暂存」（`unstage_all`）。
//!
//! 写操作全部经 `git-write` 公开 API（后台线程执行，不拼 shell 字符串），
//! 仅由用户显式点击触发，绝不自动暂存 / 取消暂存。操作在飞时禁用全部
//! 暂存按钮并显示「正在暂存…」；成功后触发会话 status 重扫（Status 面板
//! 与提交/Amend 面板共享同一 [`CommitGraphSession`] 的 status 快照，因此
//! 提交面板的暂存列表同步刷新；暂存只改索引不改 refs / 提交历史，Commit
//! Graph 无需重载）；失败（如 `index.lock` 冲突）以红色错误条展示并保留
//! 可重试能力（`git-write` 的 `retry_on_lock` 对锁冲突退避重试，耗尽后
//! 提示用户稍后重试，绝不自动删除别人的 `index.lock`）。
//!
//! # 生命周期
//!
//! 每仓库标签一份 [`StatusHub`]（挂在 `CommitGraphSession` 上）；监听线程
//! 只持 `Weak<StatusHub>`，会话/面板释放时 watcher 与线程随 hub drop 停止。

use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use git_engine::{GitEngine, StatusEntry, StatusImpl, StatusKind, StatusState, WriteErrorKind};
use git_write::{GitCliWriteEngine, RetryPolicy, StageError, retry_on_lock};
use gpui_kit::component::list::{List, ListState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, ElementId, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, WeakEntity, Window, div, point, px, rgb,
};
use watcher::{ChangeBatch, RepoWatcher, watch_repo};

use crate::commit_graph::CommitGraphSession;
use crate::panels::StatusPanel;
use crate::virtual_list::{RowProvider, VirtualListDelegate, virtual_list_state};

/// 单行高度（逻辑像素；虚拟 List 固定行高）。
pub const STATUS_ROW_HEIGHT: f32 = 22.0;
/// status 泵轮询间隔（加载中）。
const STATUS_POLL_LOADING: Duration = Duration::from_millis(30);
/// status 泵轮询间隔（空闲）。
const STATUS_POLL_IDLE: Duration = Duration::from_millis(120);
/// 默认 bench 报告后保留窗口时长（留给外部截图/采样）。
const STATUS_BENCH_HOLD: Duration = Duration::from_millis(2500);

// ---------------------------------------------------------------------------
// 纯数据模型：分组 / 字母映射 / 展平行
// ---------------------------------------------------------------------------

/// status 列表分组（未解决冲突优先，其后 staged / unstaged / untracked）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StatusGroup {
    Unmerged,
    Staged,
    Unstaged,
    Untracked,
}

impl StatusGroup {
    /// 所有分组（展示顺序）。
    pub const ALL: [StatusGroup; 4] = [
        StatusGroup::Unmerged,
        StatusGroup::Staged,
        StatusGroup::Unstaged,
        StatusGroup::Untracked,
    ];

    /// 分组标题（中文 + 英文）。
    pub fn label(self) -> &'static str {
        match self {
            StatusGroup::Unmerged => "未解决冲突 · Unmerged",
            StatusGroup::Staged => "已暂存 · Staged",
            StatusGroup::Unstaged => "未暂存 · Unstaged",
            StatusGroup::Untracked => "未跟踪 · Untracked",
        }
    }

    /// 稳定键（测试 / 持久化 / 日志）。
    pub fn key(self) -> &'static str {
        match self {
            StatusGroup::Unmerged => "unmerged",
            StatusGroup::Staged => "staged",
            StatusGroup::Unstaged => "unstaged",
            StatusGroup::Untracked => "untracked",
        }
    }

    fn color(self) -> u32 {
        match self {
            StatusGroup::Unmerged => 0xef6e5e,
            StatusGroup::Staged => 0x2fbf71,
            StatusGroup::Unstaged => 0xe5b445,
            StatusGroup::Untracked => 0x4c8bf5,
        }
    }
}

/// index / worktree 单字符状态 → porcelain v2 字母（M/A/D/R/C/T/U）。
pub fn state_letter(state: StatusState) -> &'static str {
    match state {
        StatusState::Modified => "M",
        StatusState::TypeChanged => "T",
        StatusState::Added => "A",
        StatusState::Deleted => "D",
        StatusState::Renamed => "R",
        StatusState::Copied => "C",
        StatusState::Unmerged => "U",
    }
}

/// 主分类 → 字母（untracked `?` / ignored `!` 也覆盖）。
pub fn kind_letter(kind: StatusKind) -> &'static str {
    match kind {
        StatusKind::Modified => "M",
        StatusKind::TypeChanged => "T",
        StatusKind::Added => "A",
        StatusKind::Deleted => "D",
        StatusKind::Renamed => "R",
        StatusKind::Copied => "C",
        StatusKind::Unmerged => "U",
        StatusKind::Untracked => "?",
        StatusKind::Ignored => "!",
    }
}

/// 一行文件（属于某个分组；同一文件可能因 staged + unstaged 出现两次，
/// 以 `(entry_index, group)` 区分）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusRow {
    /// 所属分组。
    pub group: StatusGroup,
    /// 原始 `StatusEntry` 下标（便于回查完整字段）。
    pub entry_index: usize,
    /// 仓库相对路径。
    pub path: String,
    /// rename/copy 的源路径（仅 rename/copy 侧出现）。
    pub orig_path: Option<String>,
    /// 展示文本：rename 为 `orig → path`，其余为 `path`。
    pub display: String,
    /// 状态字母（M/A/D/R/C/T/U/?）。
    pub letter: &'static str,
    /// 该侧状态（untracked 为 None）。
    pub state: Option<StatusState>,
    /// 主分类（porcelain v2 语义）。
    pub kind: StatusKind,
    /// rename / copy（用于箭头展示）。
    pub renamed: bool,
    /// 未解决冲突（porcelain `u` 记录）。
    pub conflicted: bool,
    /// 子模块状态（非子模块为 None）。
    pub submodule: Option<git_engine::SubmoduleState>,
}

impl StatusRow {
    /// 该行是否 rename/copy（`orig_path → path`）。
    pub fn is_rename(&self) -> bool {
        self.renamed && self.orig_path.is_some()
    }
}

/// 单个 Status 行可执行的显式写操作（issue #115）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageRowAction {
    /// `git-write::stage_paths`（未暂存 / 未跟踪 / 未解决冲突行）。
    Stage,
    /// `git-write::unstage_paths`（已暂存行）。
    Unstage,
}

impl StageRowAction {
    /// 按钮文案。
    pub fn label(self) -> &'static str {
        match self {
            StageRowAction::Stage => "暂存",
            StageRowAction::Unstage => "取消暂存",
        }
    }

    /// 稳定键（元素 id / 测试 / 日志）。
    pub fn key(self) -> &'static str {
        match self {
            StageRowAction::Stage => "stage",
            StageRowAction::Unstage => "unstage",
        }
    }
}

/// 依据条目所在分组决定可用操作：
/// - 已暂存（Staged）→ [`StageRowAction::Unstage`]；
/// - 未暂存（Unstaged）/ 未跟踪（Untracked）/ 未解决冲突（Unmerged）
///   → [`StageRowAction::Stage`]（对冲突文件执行 `git add` 即标记已解决）。
///
/// 同一文件的 staged + unstaged 两侧是两行，各自只提供对应方向的操作。
pub fn row_stage_action(row: &StatusRow) -> Option<StageRowAction> {
    match row.group {
        StatusGroup::Staged => Some(StageRowAction::Unstage),
        StatusGroup::Unstaged | StatusGroup::Untracked | StatusGroup::Unmerged => {
            Some(StageRowAction::Stage)
        }
    }
}

/// 行操作传给 `git-write` 的路径集。
///
/// rename/copy 行同时包含 `orig_path` 与 `path`：git 索引中的 rename 是
/// 删除旧路径 + 新增新路径两个条目，只传一侧会留下半暂存状态（例如只
/// 取消暂存新路径会残留「旧路径已删除」的暂存项）。
pub fn row_stage_paths(row: &StatusRow) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if row.is_rename()
        && let Some(orig) = &row.orig_path
        && orig != &row.path
    {
        paths.push(PathBuf::from(orig));
    }
    paths.push(PathBuf::from(&row.path));
    paths
}

/// Status 面板发起的一次写操作（工具栏 / 行按钮共用后台任务槽）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageOperation {
    /// 暂存指定路径集（`stage_paths`）。
    StagePaths,
    /// 取消暂存指定路径集（`unstage_paths`）。
    UnstagePaths,
    /// 暂存整个工作区（`stage_all`）。
    StageAll,
    /// 取消暂存整个工作区（`unstage_all`）。
    UnstageAll,
}

impl StageOperation {
    /// 操作进行中的提示文案。
    pub fn progress_label(self) -> &'static str {
        match self {
            StageOperation::StagePaths => "正在暂存…",
            StageOperation::UnstagePaths => "正在取消暂存…",
            StageOperation::StageAll => "正在全部暂存…",
            StageOperation::UnstageAll => "正在全部取消暂存…",
        }
    }

    /// 操作失败时的动作名（拼入错误文案）。
    pub fn label(self) -> &'static str {
        match self {
            StageOperation::StagePaths => "暂存",
            StageOperation::UnstagePaths => "取消暂存",
            StageOperation::StageAll => "全部暂存",
            StageOperation::UnstageAll => "全部取消暂存",
        }
    }
}

/// 暂存 / 取消暂存失败类别（UI 展示 + 测试断言）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageFailureKind {
    /// `index.lock` / git 锁冲突（`WriteErrorKind::LockConflict`），可重试。
    LockConflict,
    /// 路径被 git 拒绝（`StageError::PathsRejected` / `InvalidPath`）。
    Rejected,
    /// 其它失败（spawn / 权限 / 未知 git 错误）。
    Failed,
}

/// 把 `StageError` 归类为 UI 失败类别。
pub fn classify_stage_error(error: &StageError) -> StageFailureKind {
    match error {
        StageError::InvalidPath { .. } | StageError::PathsRejected { .. } => {
            StageFailureKind::Rejected
        }
        StageError::Failed { error } => match error.kind {
            WriteErrorKind::LockConflict => StageFailureKind::LockConflict,
            WriteErrorKind::Precondition => StageFailureKind::Rejected,
            _ => StageFailureKind::Failed,
        },
    }
}

/// 生成给用户看的失败说明（中文动作名 + git 原始错误 + 恢复建议）。
pub fn describe_stage_error(error: &StageError, operation: StageOperation) -> String {
    let write_error = error.to_write_error();
    match classify_stage_error(error) {
        StageFailureKind::LockConflict => format!(
            "{}失败：仓库被 index.lock 锁定（LockConflict）——{}。请确认其它 git 操作已结束后重试（可重试；Bosk 不会自动删除锁文件）",
            operation.label(),
            write_error.message
        ),
        StageFailureKind::Rejected => {
            format!("{}被 git 拒绝：{}", operation.label(), write_error.message)
        }
        StageFailureKind::Failed => format!(
            "{}失败：{}（可重试）",
            operation.label(),
            write_error.message
        ),
    }
}

/// 分组后的 status 数据（纯数据，无 GPUI 依赖，便于单测与 bench）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusViewData {
    pub unmerged: Vec<StatusRow>,
    pub staged: Vec<StatusRow>,
    pub unstaged: Vec<StatusRow>,
    pub untracked: Vec<StatusRow>,
    /// 非 ignored 的唯一路径条目数（同一文件 staged+unstaged 只计 1）。
    pub total_entries: usize,
}

/// 列表汇总计数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatusCounts {
    pub staged: usize,
    pub unstaged: usize,
    pub untracked: usize,
    pub unmerged: usize,
    pub total_entries: usize,
}

impl StatusViewData {
    /// 按 staged / unstaged / untracked / unmerged 分组。ignored 不透出。
    pub fn from_entries(entries: &[StatusEntry]) -> Self {
        let mut data = Self::default();
        for (entry_index, entry) in entries.iter().enumerate() {
            match entry.kind {
                StatusKind::Ignored => continue,
                StatusKind::Unmerged => {
                    data.unmerged.push(StatusRow {
                        group: StatusGroup::Unmerged,
                        entry_index,
                        path: entry.path.clone(),
                        orig_path: None,
                        display: entry.path.clone(),
                        letter: "U",
                        state: entry.index.or(entry.worktree),
                        kind: entry.kind,
                        renamed: false,
                        conflicted: true,
                        submodule: entry.submodule,
                    });
                }
                StatusKind::Untracked => {
                    data.untracked.push(StatusRow {
                        group: StatusGroup::Untracked,
                        entry_index,
                        path: entry.path.clone(),
                        orig_path: None,
                        display: entry.path.clone(),
                        letter: "?",
                        state: None,
                        kind: entry.kind,
                        renamed: false,
                        conflicted: false,
                        submodule: None,
                    });
                }
                _ => {
                    let mut pushed_side = false;
                    if let Some(state) = entry.index {
                        data.staged.push(row_for_side(
                            entry,
                            entry_index,
                            StatusGroup::Staged,
                            state,
                        ));
                        pushed_side = true;
                    }
                    if let Some(state) = entry.worktree {
                        data.unstaged.push(row_for_side(
                            entry,
                            entry_index,
                            StatusGroup::Unstaged,
                            state,
                        ));
                        pushed_side = true;
                    }
                    if !pushed_side {
                        // 兜底：无 XY 位（罕见后端边界）仍按主分类展示，不丢条目。
                        data.unstaged.push(StatusRow {
                            group: StatusGroup::Unstaged,
                            entry_index,
                            path: entry.path.clone(),
                            orig_path: None,
                            display: entry.path.clone(),
                            letter: kind_letter(entry.kind),
                            state: None,
                            kind: entry.kind,
                            renamed: false,
                            conflicted: false,
                            submodule: entry.submodule,
                        });
                    }
                }
            }
            data.total_entries += 1;
        }
        let by_path = |a: &StatusRow, b: &StatusRow| {
            a.path
                .cmp(&b.path)
                .then_with(|| a.entry_index.cmp(&b.entry_index))
                .then_with(|| a.group.cmp(&b.group))
        };
        data.unmerged.sort_by(by_path);
        data.staged.sort_by(by_path);
        data.unstaged.sort_by(by_path);
        data.untracked.sort_by(by_path);
        data
    }

    pub fn group(&self, group: StatusGroup) -> &[StatusRow] {
        match group {
            StatusGroup::Unmerged => &self.unmerged,
            StatusGroup::Staged => &self.staged,
            StatusGroup::Unstaged => &self.unstaged,
            StatusGroup::Untracked => &self.untracked,
        }
    }

    pub fn counts(&self) -> StatusCounts {
        StatusCounts {
            staged: self.staged.len(),
            unstaged: self.unstaged.len(),
            untracked: self.untracked.len(),
            unmerged: self.unmerged.len(),
            total_entries: self.total_entries,
        }
    }

    /// 展平为虚拟列表行：非空分组 = 分组头 + 条目行。
    pub fn flatten(&self) -> Vec<FlatRow> {
        let mut out = Vec::with_capacity(
            4 + self.staged.len()
                + self.unstaged.len()
                + self.untracked.len()
                + self.unmerged.len(),
        );
        for group in StatusGroup::ALL {
            let rows = self.group(group);
            if rows.is_empty() {
                continue;
            }
            out.push(FlatRow::Header {
                group,
                count: rows.len(),
            });
            out.extend(rows.iter().cloned().map(FlatRow::Entry));
        }
        out
    }
}

fn row_for_side(
    entry: &StatusEntry,
    entry_index: usize,
    group: StatusGroup,
    state: StatusState,
) -> StatusRow {
    let renamed = matches!(state, StatusState::Renamed | StatusState::Copied)
        || matches!(entry.kind, StatusKind::Renamed | StatusKind::Copied);
    let orig_path = if renamed {
        entry.orig_path.clone()
    } else {
        None
    };
    let display = match &orig_path {
        Some(orig) => format!("{orig} → {}", entry.path),
        None => entry.path.clone(),
    };
    StatusRow {
        group,
        entry_index,
        path: entry.path.clone(),
        orig_path,
        display,
        letter: state_letter(state),
        state: Some(state),
        kind: entry.kind,
        renamed,
        conflicted: false,
        submodule: entry.submodule,
    }
}

/// 虚拟列表的展平行：分组头或文件行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlatRow {
    Header { group: StatusGroup, count: usize },
    Entry(StatusRow),
}

// ---------------------------------------------------------------------------
// StatusHub：后台扫描状态 + watcher 生命周期（每仓库标签一份）
// ---------------------------------------------------------------------------

/// status 快照（后台线程写，主线程读；单调 revision）。
#[derive(Clone, Debug)]
pub struct StatusSnapshot {
    pub revision: u64,
    pub entries: Option<Arc<Vec<StatusEntry>>>,
    pub error: Option<String>,
    pub loading: bool,
    pub last_scan_ms: Option<f64>,
}

struct StatusHubInner {
    revision: u64,
    entries: Option<Arc<Vec<StatusEntry>>>,
    error: Option<String>,
    loading: bool,
    in_flight: bool,
    pending: bool,
    backend: StatusImpl,
    last_scan_ms: Option<f64>,
}

#[derive(Default)]
struct WatchSlot {
    watcher: Option<RepoWatcher>,
    thread: Option<std::thread::JoinHandle<()>>,
    watch_error: Option<String>,
}

/// 一个仓库标签的 status 后台扫描 + watcher 监听中心。
///
/// - [`StatusHub::refresh`]：后台线程 `engine.status_with(backend)`；
///   在飞期间再次触发会合并为一次 pending 重扫（不并发多个扫描）；
/// - [`StatusHub::start_watch`] / [`StatusHub::stop_watch`]：建立/停止
///   `watcher::watch_repo` 监听，收到非空 `ChangeBatch` 即触发 refresh；
/// - drop 自动停止监听并 join 线程（幂等，无泄漏）。
pub struct StatusHub {
    engine: Arc<dyn GitEngine>,
    repo_path: PathBuf,
    inner: Mutex<StatusHubInner>,
    watch: Mutex<WatchSlot>,
}

impl StatusHub {
    pub fn new(engine: Arc<dyn GitEngine>, repo_path: PathBuf) -> Self {
        Self {
            engine,
            repo_path,
            inner: Mutex::new(StatusHubInner {
                revision: 0,
                entries: None,
                error: None,
                loading: false,
                in_flight: false,
                pending: false,
                backend: StatusImpl::default(),
                last_scan_ms: None,
            }),
            watch: Mutex::new(WatchSlot::default()),
        }
    }

    /// 当前快照。
    pub fn snapshot(&self) -> StatusSnapshot {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        StatusSnapshot {
            revision: inner.revision,
            entries: inner.entries.clone(),
            error: inner.error.clone(),
            loading: inner.loading,
            last_scan_ms: inner.last_scan_ms,
        }
    }

    pub fn backend(&self) -> StatusImpl {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .backend
    }

    /// 切换 status 后端（`Gix` / `GitCli`）；切换后触发重扫。
    pub fn set_backend(self: &Arc<Self>, backend: StatusImpl) -> bool {
        let changed = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.backend == backend {
                false
            } else {
                inner.backend = backend;
                true
            }
        };
        self.refresh();
        changed
    }

    /// 触发一次后台 status 扫描（非阻塞）。在飞时合并为一次 pending 重扫。
    /// 返回 true 表示本次真正启动了扫描线程。
    pub fn refresh(self: &Arc<Self>) -> bool {
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.in_flight {
                inner.pending = true;
                return false;
            }
            inner.in_flight = true;
            inner.pending = false;
            inner.loading = true;
            inner.error = None;
            inner.revision += 1;
        }
        self.spawn_scan();
        true
    }

    fn spawn_scan(self: &Arc<Self>) {
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-status-scan".into())
            .spawn(move || {
                loop {
                    let (engine, backend) = {
                        let inner = hub
                            .inner
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        (Arc::clone(&hub.engine), inner.backend)
                    };
                    let started = Instant::now();
                    let result = engine.status_with(backend).map_err(|err| err.to_string());
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let again = hub.finish_scan(result, elapsed_ms);
                    if !again {
                        break;
                    }
                }
            });
        if let Err(err) = spawned {
            self.finish_scan(Err(format!("无法启动 status 扫描线程：{err}")), 0.0);
        }
    }

    fn finish_scan(&self, result: Result<Vec<StatusEntry>, String>, elapsed_ms: f64) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match result {
            Ok(entries) => {
                inner.entries = Some(Arc::new(entries));
                inner.error = None;
            }
            Err(err) => {
                inner.error = Some(err);
            }
        }
        inner.last_scan_ms = Some(elapsed_ms);
        inner.revision += 1;
        if inner.pending {
            inner.pending = false;
            inner.loading = true;
            true
        } else {
            inner.in_flight = false;
            inner.loading = false;
            false
        }
    }

    /// 建立 watcher 监听（幂等：已在监听返回 false）。成功返回 true。
    pub fn start_watch(self: &Arc<Self>) -> bool {
        let mut slot = self
            .watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.watcher.is_some() {
            return false;
        }
        slot.watch_error = None;
        match watch_repo(&self.repo_path) {
            Ok((watcher, rx)) => {
                let weak: Weak<StatusHub> = Arc::downgrade(self);
                let spawned = std::thread::Builder::new()
                    .name("bosk-status-watch".into())
                    .spawn(move || watch_loop(weak, rx));
                match spawned {
                    Ok(handle) => {
                        slot.watcher = Some(watcher);
                        slot.thread = Some(handle);
                        true
                    }
                    Err(err) => {
                        slot.watch_error = Some(format!("无法启动 status 监听线程：{err}"));
                        drop(watcher);
                        false
                    }
                }
            }
            Err(err) => {
                slot.watch_error = Some(err.to_string());
                false
            }
        }
    }

    /// 停止 watcher 监听并等待监听线程退出（幂等；不持有锁 join）。
    pub fn stop_watch(&self) {
        let (watcher, thread) = {
            let mut slot = self
                .watch
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.watch_error = None;
            (slot.watcher.take(), slot.thread.take())
        };
        // 先 drop watcher：其 worker 退出 → batch_tx 关闭 → rx.recv 返回错。
        drop(watcher);
        if let Some(thread) = thread
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }

    pub fn is_watching(&self) -> bool {
        self.watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .watcher
            .is_some()
    }

    pub fn watch_error(&self) -> Option<String> {
        self.watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .watch_error
            .clone()
    }
}

impl Drop for StatusHub {
    fn drop(&mut self) {
        self.stop_watch();
    }
}

/// watcher 监听线程：阻塞收批 → 非空批次触发后台重扫（合并由 hub 处理）。
fn watch_loop(weak: Weak<StatusHub>, rx: std::sync::mpsc::Receiver<ChangeBatch>) {
    while let Ok(batch) = rx.recv() {
        if batch.is_empty() {
            continue;
        }
        let Some(hub) = weak.upgrade() else {
            break;
        };
        hub.refresh();
    }
}

// ---------------------------------------------------------------------------
// 虚拟列表数据源
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StatusShared {
    flat: Arc<Vec<FlatRow>>,
    selected: Option<usize>,
    /// 暂存写操作在飞时禁用所有行操作按钮。
    busy: bool,
}

/// 虚拟 List 的行数据源：只对可视行被调用（虚拟化纪律 §8 R3）。
pub struct StatusRows {
    shared: Arc<Mutex<StatusShared>>,
    panel: WeakEntity<StatusPanel>,
}

impl RowProvider for StatusRows {
    fn rows(&self, _cx: &App) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .flat
            .len()
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let (flat_row, busy) = {
            let shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (shared.flat.get(row).cloned(), shared.busy)
        };
        match flat_row {
            Some(FlatRow::Header { group, count }) => render_header(group, count, cx),
            Some(FlatRow::Entry(entry)) => render_entry(row, &entry, &self.panel, busy, cx),
            None => div().h(px(STATUS_ROW_HEIGHT)).w_full().into_any_element(),
        }
    }

    fn selected_row(&self) -> Option<usize> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .selected
    }

    fn on_selected(&mut self, row: Option<usize>) {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .selected = row;
    }
}

fn render_header(group: StatusGroup, count: usize, cx: &App) -> AnyElement {
    let bg = cx.theme().secondary;
    let fg = cx.theme().secondary_foreground;
    let color = group.color();
    h_flex()
        .h(px(STATUS_ROW_HEIGHT))
        .w_full()
        .items_center()
        .gap_1()
        .px_2()
        .bg(bg)
        .child(
            div()
                .w(px(10.0))
                .flex_none()
                .text_size(px(10.0))
                .text_color(fg)
                .child("▾"),
        )
        .child(
            div()
                .w(px(4.0))
                .h(px(12.0))
                .flex_none()
                .rounded_sm()
                .bg(rgb(color)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_size(px(11.0))
                .text_color(fg)
                .child(SharedString::from(format!("{} ({count})", group.label()))),
        )
        .into_any_element()
}

fn render_entry(
    flat_row: usize,
    row: &StatusRow,
    panel: &WeakEntity<StatusPanel>,
    busy: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let color = row.group.color();
    let badge = div()
        .w(px(16.0))
        .h(px(16.0))
        .flex_none()
        .rounded_sm()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgb(color).opacity(0.18))
        .text_color(rgb(color))
        .text_size(px(10.0))
        .child(SharedString::from(row.letter));

    let mut path_row = h_flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap_1()
        .overflow_hidden();
    if row.is_rename()
        && let Some(orig) = &row.orig_path
    {
        path_row = path_row
            .child(
                div()
                    .flex_none()
                    .max_w(px(240.0))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(orig.clone())),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .child("→"),
            );
    }
    path_row = path_row.child(
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .text_color(theme.foreground)
            .child(SharedString::from(row.path.clone())),
    );

    let mut line = h_flex()
        .h(px(STATUS_ROW_HEIGHT))
        .w_full()
        .items_center()
        .gap_2()
        .px_2()
        .child(badge)
        .child(path_row);
    if row.conflicted {
        line = line.child(
            div()
                .flex_none()
                .px_1()
                .rounded_sm()
                .bg(rgb(0xef6e5e).opacity(0.2))
                .text_color(rgb(0xef6e5e))
                .text_size(px(10.0))
                .child("冲突"),
        );
    }
    if let Some(action) = row_stage_action(row) {
        let id = format!("status-row-{flat_row}-{}", action.key());
        let aria_label = format!("{} {}", action.label(), row.display);
        line = line.child(row_action_chip(
            id,
            action,
            aria_label,
            !busy,
            panel.clone(),
            row_stage_paths(row),
            cx,
        ));
    }
    let path_blame = row.path.clone();
    let panel_blame = panel.clone();
    line = line.child(row_view_chip(
        format!("status-row-{flat_row}-blame"),
        "Blame",
        format!("Blame {}", row.path),
        move |window, cx| {
            let area = panel_blame
                .read_with(cx, |panel, _| panel.area.clone())
                .ok()
                .flatten();
            if let Some(area) = area {
                crate::panels::open_blame_panel_for_area(
                    area,
                    path_blame.clone(),
                    None,
                    window,
                    cx,
                );
            }
        },
        cx,
    ));
    let path_history = row.path.clone();
    let panel_history = panel.clone();
    line = line.child(row_view_chip(
        format!("status-row-{flat_row}-history"),
        "历史",
        format!("文件历史 {}", row.path),
        move |window, cx| {
            let area = panel_history
                .read_with(cx, |panel, _| panel.area.clone())
                .ok()
                .flatten();
            if let Some(area) = area {
                crate::panels::open_file_history_panel_for_area(
                    area,
                    path_history.clone(),
                    window,
                    cx,
                );
            }
        },
        cx,
    ));
    line.into_any_element()
}

/// Status 文件行上的视图入口按钮（「Blame」/「文件历史」）。
fn row_view_chip(
    id: String,
    label: &'static str,
    aria_label: String,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    div()
        .id(ElementId::Name(SharedString::from(id)))
        .test_support()
        .aria_label(aria_label)
        .flex_none()
        .px_1()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .text_size(px(10.0))
        .text_color(theme.muted_foreground)
        .hover(|el| el.bg(rgb(0x1f2937)))
        .on_click(move |_event, window, cx: &mut App| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .child(label)
        .into_any_element()
}

/// 单行操作按钮（「暂存」/「取消暂存」）：显式点击才触发写操作。
fn row_action_chip(
    id: String,
    action: StageRowAction,
    aria_label: String,
    enabled: bool,
    panel: WeakEntity<StatusPanel>,
    paths: Vec<PathBuf>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let border = theme.border;
    let muted = theme.muted_foreground;
    let accent: gpui_kit::Hsla = match action {
        StageRowAction::Stage => rgb(0x2fbf71).into(),
        StageRowAction::Unstage => rgb(0xe5b445).into(),
    };
    let label: SharedString = action.label().into();
    let mut chip = div()
        .id(ElementId::Name(SharedString::from(id)))
        .test_support()
        .aria_label(aria_label)
        .flex_none()
        .px_1()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .text_size(px(10.0))
        .text_color(if enabled { accent } else { muted })
        .child(label);
    if enabled {
        chip = chip
            .hover(|el| el.bg(rgb(0x1f2937)))
            .on_click(move |_event, _window, cx| {
                let paths = paths.clone();
                panel
                    .update(cx, |panel, cx| {
                        if let Some(view) = panel.status_view_mut() {
                            match action {
                                StageRowAction::Stage => {
                                    view.request_stage_paths(paths, cx);
                                }
                                StageRowAction::Unstage => {
                                    view.request_unstage_paths(paths, cx);
                                }
                            }
                        }
                    })
                    .ok();
            });
    }
    chip.into_any_element()
}

// ---------------------------------------------------------------------------
// StatusView：面板内容（工具栏 + 状态栏 + 虚拟列表）
// ---------------------------------------------------------------------------

/// 后台暂存任务槽：主线程发起，工作线程写回结果，泵轮询收尾。
#[derive(Default)]
struct StageJobSlot {
    in_flight: bool,
    result: Option<Result<String, StageError>>,
}

type StageJob = Arc<Mutex<StageJobSlot>>;

fn backend_label(backend: StatusImpl) -> &'static str {
    match backend {
        StatusImpl::Gix => "gix",
        StatusImpl::GitCli => "git-cli",
    }
}

/// StatusPanel 的真实内容（issue #20）。
pub struct StatusView {
    session: Arc<CommitGraphSession>,
    engine: GitCliWriteEngine,
    list: Entity<ListState<VirtualListDelegate<StatusRows>>>,
    shared: Arc<Mutex<StatusShared>>,
    revision_seen: u64,
    loading: bool,
    error: Option<String>,
    watch_error: Option<String>,
    watching: bool,
    backend: StatusImpl,
    entries: Option<Arc<Vec<StatusEntry>>>,
    data: Option<Arc<StatusViewData>>,
    counts: StatusCounts,
    flat_count: usize,
    last_scan_ms: Option<f64>,
    status: SharedString,
    notice: Option<SharedString>,
    bench: Option<StatusBenchState>,
    job: StageJob,
    staging: bool,
    staging_operation: Option<StageOperation>,
    action_error: Option<String>,
    action_failure_kind: Option<StageFailureKind>,
}

impl StatusView {
    /// 构建 StatusView（由 `StatusPanel::with_entry` 调用）。
    pub(crate) fn new(
        session: Arc<CommitGraphSession>,
        window: &mut Window,
        cx: &mut Context<StatusPanel>,
    ) -> Self {
        let shared = Arc::new(Mutex::new(StatusShared::default()));
        let repo_path = session.repo_path().to_path_buf();
        let list = virtual_list_state(
            StatusRows {
                shared: Arc::clone(&shared),
                panel: cx.weak_entity(),
            },
            window,
            cx,
        );
        let mut view = Self {
            engine: GitCliWriteEngine::new(repo_path),
            session,
            list,
            shared,
            revision_seen: u64::MAX,
            loading: false,
            error: None,
            watch_error: None,
            watching: false,
            backend: StatusImpl::default(),
            entries: None,
            data: None,
            counts: StatusCounts::default(),
            flat_count: 0,
            last_scan_ms: None,
            status: SharedString::from("正在加载 status…"),
            notice: None,
            bench: None,
            job: Arc::new(Mutex::new(StageJobSlot::default())),
            staging: false,
            staging_operation: None,
            action_error: None,
            action_failure_kind: None,
        };
        view.session.refresh_status();
        view.poll_status(cx);
        if cx.has_global::<StatusBenchRun>() {
            let hold = match cx.try_global::<StatusBenchRun>() {
                Some(run) if run.hold_ms > 0 => Duration::from_millis(run.hold_ms),
                _ => STATUS_BENCH_HOLD,
            };
            view.bench = Some(StatusBenchState::new(hold));
            let weak = cx.weak_entity();
            window.on_next_frame(move |window, cx| status_bench_tick(weak, window, cx));
        }
        spawn_status_pump(cx);
        view
    }

    pub fn session(&self) -> &Arc<CommitGraphSession> {
        &self.session
    }

    /// 虚拟列表实体（测试 / bench 驱动用）。
    pub fn list(&self) -> &Entity<ListState<VirtualListDelegate<StatusRows>>> {
        &self.list
    }

    pub fn status(&self) -> &SharedString {
        &self.status
    }

    pub fn notice(&self) -> Option<&SharedString> {
        self.notice.as_ref()
    }

    pub fn counts(&self) -> StatusCounts {
        self.counts
    }

    pub fn flat_count(&self) -> usize {
        self.flat_count
    }

    pub fn data(&self) -> Option<&Arc<StatusViewData>> {
        self.data.as_ref()
    }

    pub fn entries(&self) -> Option<&Arc<Vec<StatusEntry>>> {
        self.entries.as_ref()
    }

    pub fn backend(&self) -> StatusImpl {
        self.backend
    }

    pub fn is_watching(&self) -> bool {
        self.watching
    }

    /// 当前展平行（测试断言用）。
    pub fn flat_rows(&self) -> Vec<FlatRow> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .flat
            .as_ref()
            .clone()
    }

    /// 消费会话 status hub 的最新快照；有变化返回 true。
    /// 泵、测试与手动刷新共用入口。
    pub fn poll_status(&mut self, cx: &mut Context<StatusPanel>) -> bool {
        let snapshot = self.session.status_snapshot();
        let watching = self.session.is_status_watching();
        let backend = self.session.status_impl();
        let watch_error = self.session.status_watch_error();
        let state_changed = snapshot.revision != self.revision_seen
            || watching != self.watching
            || backend != self.backend
            || watch_error != self.watch_error;
        if !state_changed {
            return false;
        }
        self.revision_seen = snapshot.revision;
        self.loading = snapshot.loading;
        self.error = snapshot.error.clone();
        self.last_scan_ms = snapshot.last_scan_ms;
        self.watching = watching;
        self.backend = backend;
        self.watch_error = watch_error;

        let mut entries_changed = false;
        if let Some(entries) = &snapshot.entries {
            let same = self
                .entries
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(old, entries));
            if !same {
                self.entries = Some(Arc::clone(entries));
                let data = StatusViewData::from_entries(entries);
                let flat = data.flatten();
                self.counts = data.counts();
                self.flat_count = flat.len();
                self.data = Some(Arc::new(data));
                let mut shared = self
                    .shared
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                shared.flat = Arc::new(flat);
                shared.selected = None;
                entries_changed = true;
            }
        }
        if entries_changed {
            self.list.update(cx, |_, cx| cx.notify());
        }
        self.refresh_status_text();
        cx.notify();
        true
    }

    /// 手动刷新按钮入口：触发后台重扫并立即更新提示。
    pub fn refresh_now(&mut self, cx: &mut Context<StatusPanel>) {
        let started = self.session.refresh_status();
        self.notice = Some(SharedString::from(if started {
            "正在刷新 status…"
        } else {
            "status 刷新已排队…"
        }));
        if !self.poll_status(cx) {
            self.refresh_status_text();
            cx.notify();
        }
    }

    /// 切换 status 后端（`Gix` / `GitCli`）并触发重扫；保留给后续配置界面。
    pub fn set_status_impl(&mut self, backend: StatusImpl, cx: &mut Context<StatusPanel>) -> bool {
        let changed = self.session.set_status_impl(backend);
        self.notice = Some(SharedString::from(format!(
            "Status 后端：{}（{}）",
            backend_label(backend),
            if changed { "已切换" } else { "未变化" }
        )));
        if !self.poll_status(cx) {
            self.refresh_status_text();
            cx.notify();
        }
        changed
    }

    /// 是否有暂存 / 取消暂存写操作在飞。
    pub fn is_staging(&self) -> bool {
        self.staging
    }

    /// 在飞的写操作类型（空闲时为 None）。
    pub fn staging_operation(&self) -> Option<StageOperation> {
        self.staging_operation
    }

    /// 最近一次暂存 / 取消暂存失败说明（成功或新操作开始时清空）。
    pub fn action_error(&self) -> Option<&str> {
        self.action_error.as_deref()
    }

    /// 最近一次暂存 / 取消暂存失败类别。
    pub fn action_failure_kind(&self) -> Option<StageFailureKind> {
        self.action_failure_kind
    }

    /// 显式暂存指定路径集（行按钮 / 测试共用；后台线程调 `stage_paths`）。
    pub fn request_stage_paths(
        &mut self,
        paths: Vec<PathBuf>,
        cx: &mut Context<StatusPanel>,
    ) -> bool {
        if paths.is_empty() {
            self.action_failure_kind = Some(StageFailureKind::Rejected);
            self.action_error = Some("暂存失败：路径列表为空".to_string());
            self.refresh_status_text();
            cx.notify();
            return false;
        }
        let notice = if paths.len() == 1 {
            format!("已暂存 {}", paths[0].as_os_str().to_string_lossy())
        } else {
            format!("已暂存 {} 个路径", paths.len())
        };
        self.start_stage_operation(StageOperation::StagePaths, paths, notice, cx)
    }

    /// 显式取消暂存指定路径集（行按钮 / 测试共用；后台线程调 `unstage_paths`）。
    pub fn request_unstage_paths(
        &mut self,
        paths: Vec<PathBuf>,
        cx: &mut Context<StatusPanel>,
    ) -> bool {
        if paths.is_empty() {
            self.action_failure_kind = Some(StageFailureKind::Rejected);
            self.action_error = Some("取消暂存失败：路径列表为空".to_string());
            self.refresh_status_text();
            cx.notify();
            return false;
        }
        let notice = if paths.len() == 1 {
            format!("已取消暂存 {}", paths[0].as_os_str().to_string_lossy())
        } else {
            format!("已取消暂存 {} 个路径", paths.len())
        };
        self.start_stage_operation(StageOperation::UnstagePaths, paths, notice, cx)
    }

    /// 「全部暂存」按钮：`git-write::stage_all`（遵守 `.gitignore`）。
    pub fn request_stage_all(&mut self, cx: &mut Context<StatusPanel>) -> bool {
        self.start_stage_operation(
            StageOperation::StageAll,
            Vec::new(),
            "已全部暂存".to_string(),
            cx,
        )
    }

    /// 「全部取消暂存」按钮：`git-write::unstage_all`（保留工作区内容）。
    pub fn request_unstage_all(&mut self, cx: &mut Context<StatusPanel>) -> bool {
        self.start_stage_operation(
            StageOperation::UnstageAll,
            Vec::new(),
            "已全部取消暂存".to_string(),
            cx,
        )
    }

    fn set_shared_busy(&mut self, busy: bool, cx: &mut Context<StatusPanel>) {
        {
            let mut shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            shared.busy = busy;
        }
        self.list.update(cx, |_, cx| cx.notify());
    }

    fn start_stage_operation(
        &mut self,
        operation: StageOperation,
        paths: Vec<PathBuf>,
        notice: String,
        cx: &mut Context<StatusPanel>,
    ) -> bool {
        if self.staging {
            self.notice = Some(SharedString::from("已有暂存操作进行中，请稍候…"));
            self.refresh_status_text();
            cx.notify();
            return false;
        }
        self.staging = true;
        self.staging_operation = Some(operation);
        self.action_error = None;
        self.action_failure_kind = None;
        self.notice = Some(SharedString::from(operation.progress_label()));
        self.set_shared_busy(true, cx);
        {
            let mut slot = self
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.in_flight = true;
            slot.result = None;
        }

        let engine = self.engine.clone();
        let job = Arc::clone(&self.job);
        let spawned = std::thread::Builder::new()
            .name("bosk-status-stage".into())
            .spawn(move || {
                let result = run_stage_operation(&engine, operation, &paths, notice);
                let mut slot = job.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                slot.result = Some(result);
            });
        if let Err(error) = spawned {
            self.staging = false;
            self.staging_operation = None;
            self.action_failure_kind = Some(StageFailureKind::Failed);
            self.action_error = Some(format!(
                "{}失败：无法启动暂存线程（{error}）；可重试",
                operation.label()
            ));
            self.notice = Some(SharedString::from("暂存未完成，可重试"));
            self.set_shared_busy(false, cx);
            {
                let mut slot = self
                    .job
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                slot.in_flight = false;
                slot.result = None;
            }
            self.refresh_status_text();
            cx.notify();
            return false;
        }
        self.refresh_status_text();
        cx.notify();
        true
    }

    /// 取回后台暂存结果并更新 UI / 触发刷新；有结果返回 true（泵与测试共用）。
    pub fn poll_action(&mut self, cx: &mut Context<StatusPanel>) -> bool {
        let (result, in_flight) = {
            let mut slot = self
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let result = slot.result.take();
            if result.is_some() {
                slot.in_flight = false;
            }
            (result, slot.in_flight)
        };
        let was_staging = self.staging;
        self.staging = in_flight;
        if !in_flight && was_staging {
            self.set_shared_busy(false, cx);
        }
        let Some(result) = result else {
            return false;
        };
        let operation = self.staging_operation.take();
        match result {
            Ok(notice) => {
                self.action_error = None;
                self.action_failure_kind = None;
                self.notice = Some(SharedString::from(notice));
                // 写后刷新：共享 status hub 重扫 → Status 面板与提交面板的
                // staged 列表都会收到新快照；暂存不改变 refs / 提交历史。
                self.session.refresh_status();
                self.poll_status(cx);
            }
            Err(error) => {
                let operation = operation.unwrap_or(StageOperation::StagePaths);
                let failure = classify_stage_error(&error);
                let message = describe_stage_error(&error, operation);
                self.action_failure_kind = Some(failure);
                self.action_error = Some(message);
                self.notice = Some(SharedString::from("暂存操作未完成，可重试"));
                // 失败后也重扫一次：若因工作区变化导致路径被拒绝，列表应
                // 立即反映最新状态（错误条保留供用户查看）。
                self.session.refresh_status();
                self.poll_status(cx);
            }
        }
        self.refresh_status_text();
        cx.notify();
        true
    }

    fn refresh_status_text(&mut self) {
        let counts = self.counts;
        let mut status = format!(
            "已暂存 {} · 未暂存 {} · 未跟踪 {} · 冲突 {}",
            counts.staged, counts.unstaged, counts.untracked, counts.unmerged
        );
        status.push_str(" · ");
        status.push_str(backend_label(self.backend));
        status.push_str(if self.watching {
            " · 监听中"
        } else {
            " · 监听停止"
        });
        if let Some(ms) = self.last_scan_ms {
            status.push_str(&format!(" · 扫描 {ms:.0}ms"));
        }
        if self.loading {
            status.push_str(" · 刷新中…");
        }
        if let Some(error) = &self.error {
            status.push_str(" · 失败：");
            status.push_str(error);
        }
        if let Some(error) = &self.watch_error {
            status.push_str(" · 监听失败：");
            status.push_str(error);
        }
        if let Some(operation) = self.staging_operation {
            status.push_str(" · ");
            status.push_str(operation.progress_label());
        }
        if let Some(error) = &self.action_error {
            status.push_str(" · 操作失败：");
            status.push_str(error);
        }
        if let Some(notice) = &self.notice {
            status.push_str(" · ");
            status.push_str(notice.as_ref());
        }
        self.status = SharedString::from(status);
    }

    /// 渲染面板内容：工具栏（汇总 + 全部暂存/取消暂存 + 后端 chip + 手动刷新）
    /// + 错误条 + 虚拟列表。
    pub fn render(&mut self, cx: &mut Context<StatusPanel>) -> gpui_kit::Div {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let status = self.status.clone();
        let backend = backend_label(self.backend);
        let busy = self.staging;
        let can_stage_all =
            !busy && (self.counts.unstaged + self.counts.untracked + self.counts.unmerged > 0);
        let can_unstage_all = !busy && self.counts.staged > 0;
        let staging_label = self
            .staging_operation
            .map(|operation| operation.progress_label());
        let action_error = self.action_error.clone();

        let toolbar = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .id(ElementId::Name(SharedString::from("status-summary")))
                    .test_support()
                    .aria_label(status.clone())
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(status),
            )
            .when_some(staging_label, |toolbar, label| {
                toolbar.child(
                    div()
                        .id(ElementId::Name(SharedString::from("status-staging")))
                        .test_support()
                        .aria_label(SharedString::from(label))
                        .flex_none()
                        .px_1()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(rgb(0x4c8bf5))
                        .text_size(px(10.0))
                        .text_color(rgb(0x4c8bf5))
                        .child(SharedString::from(label)),
                )
            })
            .child(stage_toolbar_chip(
                "status-stage-all",
                "全部暂存",
                can_stage_all,
                rgb(0x2fbf71).into(),
                cx,
                |this, cx| {
                    if let Some(view) = this.status_view_mut() {
                        view.request_stage_all(cx);
                    }
                },
            ))
            .child(stage_toolbar_chip(
                "status-unstage-all",
                "全部取消暂存",
                can_unstage_all,
                rgb(0xe5b445).into(),
                cx,
                |this, cx| {
                    if let Some(view) = this.status_view_mut() {
                        view.request_unstage_all(cx);
                    }
                },
            ))
            .child(
                div()
                    .flex_none()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(border)
                    .text_size(px(10.0))
                    .text_color(muted)
                    .child(SharedString::from(backend)),
            )
            .child(
                div()
                    .id(ElementId::Name(SharedString::from("status-refresh")))
                    .test_support()
                    .flex_none()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(border)
                    .text_size(px(11.0))
                    .text_color(muted)
                    .hover(|el| el.bg(rgb(0x1f2937)).text_color(foreground))
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        if let Some(view) = this.status_view_mut() {
                            view.refresh_now(cx);
                        }
                    }))
                    .child("刷新"),
            );

        let body: AnyElement = if self.data.is_none() {
            let text = if self.loading {
                "正在读取 status…".to_string()
            } else if let Some(error) = &self.error {
                format!("status 读取失败：{error}")
            } else {
                "暂无 status 数据".to_string()
            };
            status_placeholder(text, muted)
        } else if self.counts.total_entries == 0 {
            let text = if let Some(error) = &self.error {
                format!("status 读取失败：{error}")
            } else {
                "工作区干净（无已暂存 / 未暂存 / 未跟踪变更）".to_string()
            };
            status_placeholder(text, muted)
        } else {
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(List::new(&self.list))
                .into_any_element()
        };

        let mut layout = v_flex().size_full().text_color(foreground).child(toolbar);
        if let Some(error) = action_error {
            layout = layout.child(
                div()
                    .id(ElementId::Name(SharedString::from("status-action-error")))
                    .test_support()
                    .aria_label(SharedString::from(error.clone()))
                    .w_full()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .bg(rgb(0x2a1f1a))
                    .border_b_1()
                    .border_color(rgb(0xef6e5e))
                    .text_size(px(11.0))
                    .text_color(rgb(0xef6e5e))
                    .whitespace_normal()
                    .child(SharedString::from(error)),
            );
        }
        layout.child(body)
    }
}

/// 工具栏操作 chip（「全部暂存」/「全部取消暂存」）：禁用时不挂 on_click。
fn stage_toolbar_chip(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    accent: gpui_kit::Hsla,
    cx: &mut Context<StatusPanel>,
    on_click: impl Fn(&mut StatusPanel, &mut Context<StatusPanel>) + 'static,
) -> AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let label: SharedString = label.into();
    let mut chip = div()
        .id(ElementId::Name(SharedString::from(id)))
        .test_support()
        .aria_label(label.clone())
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .text_size(px(11.0))
        .text_color(if enabled { accent } else { muted })
        .child(label);
    if enabled {
        chip = chip.hover(|el| el.bg(rgb(0x1f2937))).on_click(cx.listener(
            move |this, _event, _window, cx| {
                on_click(this, cx);
            },
        ));
    }
    chip.into_any_element()
}

/// 后台线程执行的写操作：全部经 `git-write` API（`retry_on_lock` 仅对
/// `index.lock` / 锁冲突退避重试，其它错误立即返回；绝不删除锁文件）。
fn run_stage_operation(
    engine: &GitCliWriteEngine,
    operation: StageOperation,
    paths: &[PathBuf],
    notice: String,
) -> Result<String, StageError> {
    let policy = RetryPolicy::default();
    match operation {
        StageOperation::StagePaths => {
            retry_on_lock(|| engine.stage_paths(paths), policy).map(|_| notice.clone())
        }
        StageOperation::UnstagePaths => {
            retry_on_lock(|| engine.unstage_paths(paths), policy).map(|_| notice.clone())
        }
        StageOperation::StageAll => {
            retry_on_lock(|| engine.stage_all(), policy).map(|_| notice.clone())
        }
        StageOperation::UnstageAll => {
            retry_on_lock(|| engine.unstage_all(), policy).map(|_| notice.clone())
        }
    }
}

fn status_placeholder(text: String, muted: gpui_kit::Hsla) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .flex()
        .items_center()
        .justify_center()
        .px_2()
        .text_size(px(12.0))
        .text_color(muted)
        .child(SharedString::from(text))
        .into_any_element()
}

/// status 泵：轮询会话 hub，有变化则重绘（面板释放即退出）。
fn spawn_status_pump(cx: &mut Context<StatusPanel>) {
    cx.spawn(async move |this, cx| {
        loop {
            let result = this.update(cx, |this, cx| {
                let Some(view) = this.status_view_mut() else {
                    return false;
                };
                view.poll_status(cx);
                view.poll_action(cx);
                view.loading || view.staging
            });
            let busy = match result {
                Ok(busy) => busy,
                Err(_) => return,
            };
            let interval = if busy {
                STATUS_POLL_LOADING
            } else {
                STATUS_POLL_IDLE
            };
            cx.background_executor().timer(interval).await;
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// bench（issue #20 大数据量实测；`ui-workbench --status-bench`）
// ---------------------------------------------------------------------------

/// bench 全局配置（main.rs 解析 CLI 后设置；StatusView 构建时读取）。
pub struct StatusBenchRun {
    /// 报告打印后保留窗口时长（毫秒；留给外部截图/采样）。
    pub hold_ms: u64,
}

impl gpui_kit::Global for StatusBenchRun {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StatusBenchPhase {
    WaitLoaded,
    Scroll,
    Done,
}

struct StatusBenchState {
    phase: StatusBenchPhase,
    created: Instant,
    frames: Vec<(Instant, f64)>,
    load_ms: Option<f64>,
    scan_ms: Option<f64>,
    counts: StatusCounts,
    rows: usize,
    scroll_start_frame: usize,
    scroll_frames: usize,
    scroll_distance_px: f64,
    done_at: Option<Instant>,
    hold: Duration,
}

impl StatusBenchState {
    fn new(hold: Duration) -> Self {
        Self {
            phase: StatusBenchPhase::WaitLoaded,
            created: Instant::now(),
            frames: Vec::new(),
            load_ms: None,
            scan_ms: None,
            counts: StatusCounts::default(),
            rows: 0,
            scroll_start_frame: 0,
            scroll_frames: 0,
            scroll_distance_px: 0.0,
            done_at: None,
            hold,
        }
    }

    fn scroll_deltas(&self) -> Vec<f64> {
        self.frames
            .iter()
            .skip(self.scroll_start_frame)
            .take(self.scroll_frames)
            .map(|(_, delta)| *delta)
            .filter(|delta| *delta > 0.0)
            .collect()
    }

    fn percentile_of_scroll(&self, p: f64) -> Option<f64> {
        let mut deltas = self.scroll_deltas();
        if deltas.is_empty() {
            return None;
        }
        deltas.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let ix = ((deltas.len() as f64 - 1.0) * p).round() as usize;
        Some(deltas[ix.min(deltas.len() - 1)])
    }

    fn print_report(&self) {
        println!("STATUSBENCH entries={}", self.counts.total_entries);
        println!("STATUSBENCH staged={}", self.counts.staged);
        println!("STATUSBENCH unstaged={}", self.counts.unstaged);
        println!("STATUSBENCH untracked={}", self.counts.untracked);
        println!("STATUSBENCH unmerged={}", self.counts.unmerged);
        println!("STATUSBENCH rows={}", self.rows);
        if let Some(ms) = self.load_ms {
            println!("STATUSBENCH load_ms={ms:.1}");
        }
        if let Some(ms) = self.scan_ms {
            println!("STATUSBENCH scan_ms={ms:.1}");
        }
        let deltas = self.scroll_deltas();
        println!(
            "STATUSBENCH scroll_frames={} distance_px={:.0}",
            deltas.len(),
            self.scroll_distance_px
        );
        if let Some(p99) = self.percentile_of_scroll(0.99) {
            let p50 = self.percentile_of_scroll(0.50).unwrap_or(0.0);
            println!("STATUSBENCH scroll_frame_p50_ms={p50:.2}");
            println!("STATUSBENCH scroll_frame_p99_ms={p99:.2}");
            println!("STATUSBENCH scroll_fps_median_est={:.1}", 1000.0 / p50);
        }
        println!("STATUSBENCH done");
    }
}

/// bench 每帧节拍：等 status 加载 → 脚本化滚动虚拟列表采帧 → 打印报告并
/// 保留窗口（hold）供截图/采样 → 关窗。
fn status_bench_tick(panel: WeakEntity<StatusPanel>, window: &mut Window, cx: &mut App) {
    let now = Instant::now();
    let _ = panel.update(cx, |this, _cx| {
        if let Some(view) = this.status_view_mut()
            && let Some(bench) = view.bench.as_mut()
        {
            let delta = bench
                .frames
                .last()
                .map(|(t, _)| now.duration_since(*t).as_secs_f64() * 1000.0)
                .unwrap_or(0.0);
            bench.frames.push((now, delta));
        }
    });

    let phase = panel
        .read_with(cx, |this, _| {
            this.status_view()
                .and_then(|view| view.bench.as_ref())
                .map(|bench| bench.phase)
        })
        .unwrap_or(None)
        .unwrap_or(StatusBenchPhase::Done);

    match phase {
        StatusBenchPhase::WaitLoaded => {
            let ready = panel
                .read_with(cx, |this, _| {
                    this.status_view().and_then(|view| {
                        view.data.as_ref().map(|data| {
                            (
                                data.total_entries,
                                view.loading,
                                view.counts,
                                view.flat_count,
                                view.last_scan_ms,
                            )
                        })
                    })
                })
                .unwrap_or(None);
            if let Some((total, loading, counts, rows, scan_ms)) = ready
                && !loading
                && total > 0
            {
                let _ = panel.update(cx, |this, _cx| {
                    if let Some(view) = this.status_view_mut()
                        && let Some(bench) = view.bench.as_mut()
                        && bench.phase == StatusBenchPhase::WaitLoaded
                    {
                        bench.load_ms = Some(bench.created.elapsed().as_secs_f64() * 1000.0);
                        bench.scan_ms = scan_ms;
                        bench.counts = counts;
                        bench.rows = rows;
                        bench.phase = StatusBenchPhase::Scroll;
                        bench.scroll_start_frame = bench.frames.len().saturating_sub(1);
                    }
                });
            }
        }
        StatusBenchPhase::Scroll => {
            let scrolled = panel
                .read_with(cx, |this, cx| {
                    this.status_view().map(|view| {
                        let handle = view.list.read(cx).scroll_handle().base_handle();
                        (
                            f32::from(handle.max_offset().y),
                            -f32::from(handle.offset().y),
                        )
                    })
                })
                .unwrap_or(None);
            if let Some((max_y, cur)) = scrolled {
                let mut done = false;
                if max_y > 0.0 {
                    let _ = panel.update(cx, |this, cx| {
                        let Some(view) = this.status_view_mut() else {
                            return;
                        };
                        let Some(bench) = view.bench.as_mut() else {
                            return;
                        };
                        if bench.scroll_frames == 0 {
                            bench.scroll_start_frame = bench.frames.len().saturating_sub(1);
                        }
                        let step = (max_y / 200.0).max(240.0);
                        let target = (cur + step).min(max_y);
                        let handle = view.list.read(cx).scroll_handle().base_handle().clone();
                        handle.set_offset(point(px(0.0), px(-target)));
                        bench.scroll_frames += 1;
                        bench.scroll_distance_px = target as f64;
                        done = target >= max_y - 0.5 || bench.scroll_frames > 200;
                        view.list.update(cx, |_, cx| cx.notify());
                        cx.notify();
                    });
                } else {
                    // 可视区尚未布局（max_y == 0）：下一帧再试，最多 200 帧。
                    let _ = panel.update(cx, |this, _cx| {
                        if let Some(view) = this.status_view_mut()
                            && let Some(bench) = view.bench.as_mut()
                        {
                            bench.scroll_frames += 1;
                            done = bench.scroll_frames > 200;
                        }
                    });
                }
                if done {
                    let _ = panel.update(cx, |this, cx| {
                        let Some(view) = this.status_view_mut() else {
                            return;
                        };
                        // 报告后回到列表顶部，截图/人工查看可见分组头与首屏行。
                        let handle = view.list.read(cx).scroll_handle().base_handle().clone();
                        handle.set_offset(point(px(0.0), px(0.0)));
                        view.list.update(cx, |_, cx| cx.notify());
                        if let Some(bench) = view.bench.as_mut()
                            && bench.phase == StatusBenchPhase::Scroll
                        {
                            bench.phase = StatusBenchPhase::Done;
                            bench.print_report();
                            bench.done_at = Some(Instant::now());
                        }
                        cx.notify();
                    });
                }
            }
        }
        StatusBenchPhase::Done => {}
    }

    let mut keep_ticking = false;
    let _ = panel.update(cx, |this, _cx| {
        let Some(view) = this.status_view_mut() else {
            return;
        };
        let Some(bench) = view.bench.as_mut() else {
            return;
        };
        match bench.done_at {
            Some(done_at) if done_at.elapsed() > bench.hold => {
                window.remove_window();
            }
            Some(_) => keep_ticking = true,
            None => keep_ticking = true,
        }
    });
    if keep_ticking {
        window.on_next_frame(move |window, cx| status_bench_tick(panel, window, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use git_engine::SubmoduleState;

    fn entry(
        path: &str,
        orig_path: Option<&str>,
        index: Option<StatusState>,
        worktree: Option<StatusState>,
        kind: StatusKind,
    ) -> StatusEntry {
        StatusEntry {
            path: path.to_string(),
            orig_path: orig_path.map(str::to_string),
            index,
            worktree,
            kind,
            submodule: None,
        }
    }

    fn sample_entries() -> Vec<StatusEntry> {
        vec![
            entry(
                "staged-mod.txt",
                None,
                Some(StatusState::Modified),
                None,
                StatusKind::Modified,
            ),
            entry(
                "staged-add.txt",
                None,
                Some(StatusState::Added),
                None,
                StatusKind::Added,
            ),
            entry(
                "staged-del.txt",
                None,
                Some(StatusState::Deleted),
                None,
                StatusKind::Deleted,
            ),
            entry(
                "ren-new.txt",
                Some("ren-old.txt"),
                Some(StatusState::Renamed),
                None,
                StatusKind::Renamed,
            ),
            entry(
                "unstaged-mod.txt",
                None,
                None,
                Some(StatusState::Modified),
                StatusKind::Modified,
            ),
            entry(
                "unstaged-del.txt",
                None,
                None,
                Some(StatusState::Deleted),
                StatusKind::Deleted,
            ),
            entry(
                "both.txt",
                None,
                Some(StatusState::Modified),
                Some(StatusState::Modified),
                StatusKind::Modified,
            ),
            entry("new.txt", None, None, None, StatusKind::Untracked),
            entry(
                "conflict.txt",
                None,
                Some(StatusState::Unmerged),
                Some(StatusState::Unmerged),
                StatusKind::Unmerged,
            ),
            entry("ignored.log", None, None, None, StatusKind::Ignored),
        ]
    }

    #[test]
    fn state_and_kind_letters_cover_all_variants() {
        assert_eq!(state_letter(StatusState::Modified), "M");
        assert_eq!(state_letter(StatusState::TypeChanged), "T");
        assert_eq!(state_letter(StatusState::Added), "A");
        assert_eq!(state_letter(StatusState::Deleted), "D");
        assert_eq!(state_letter(StatusState::Renamed), "R");
        assert_eq!(state_letter(StatusState::Copied), "C");
        assert_eq!(state_letter(StatusState::Unmerged), "U");

        assert_eq!(kind_letter(StatusKind::Modified), "M");
        assert_eq!(kind_letter(StatusKind::TypeChanged), "T");
        assert_eq!(kind_letter(StatusKind::Added), "A");
        assert_eq!(kind_letter(StatusKind::Deleted), "D");
        assert_eq!(kind_letter(StatusKind::Renamed), "R");
        assert_eq!(kind_letter(StatusKind::Copied), "C");
        assert_eq!(kind_letter(StatusKind::Unmerged), "U");
        assert_eq!(kind_letter(StatusKind::Untracked), "?");
        assert_eq!(kind_letter(StatusKind::Ignored), "!");
    }

    #[test]
    fn groups_entries_into_staged_unstaged_untracked_unmerged() {
        let data = StatusViewData::from_entries(&sample_entries());
        let counts = data.counts();
        assert_eq!(counts.unmerged, 1);
        assert_eq!(counts.staged, 5, "4 条纯 staged + both.txt 的 index 侧");
        assert_eq!(
            counts.unstaged, 3,
            "2 条纯 unstaged + both.txt 的 worktree 侧"
        );
        assert_eq!(counts.untracked, 1);
        assert_eq!(counts.total_entries, 9, "ignored 不计入");
        assert_eq!(data.staged.len(), 5);
        assert_eq!(data.unstaged.len(), 3);
        assert_eq!(data.untracked.len(), 1);
        assert_eq!(data.unmerged.len(), 1);

        // staged 字母
        let by_path = |rows: &[StatusRow], path: &str| {
            rows.iter()
                .find(|row| row.path == path)
                .unwrap_or_else(|| panic!("missing row {path}"))
                .clone()
        };
        assert_eq!(by_path(&data.staged, "staged-mod.txt").letter, "M");
        assert_eq!(by_path(&data.staged, "staged-add.txt").letter, "A");
        assert_eq!(by_path(&data.staged, "staged-del.txt").letter, "D");
        assert_eq!(by_path(&data.staged, "both.txt").letter, "M");
        // unstaged 字母
        assert_eq!(by_path(&data.unstaged, "unstaged-mod.txt").letter, "M");
        assert_eq!(by_path(&data.unstaged, "unstaged-del.txt").letter, "D");
        assert_eq!(by_path(&data.unstaged, "both.txt").letter, "M");
        // untracked / unmerged
        assert_eq!(by_path(&data.untracked, "new.txt").letter, "?");
        let conflict = by_path(&data.unmerged, "conflict.txt");
        assert_eq!(conflict.letter, "U");
        assert!(conflict.conflicted);
        // ignored 不出现在任何分组
        assert!(!data.staged.iter().any(|r| r.path == "ignored.log"));
        assert!(!data.unstaged.iter().any(|r| r.path == "ignored.log"));
        assert!(!data.untracked.iter().any(|r| r.path == "ignored.log"));
    }

    #[test]
    fn rename_rows_show_orig_path_arrow_path() {
        let data = StatusViewData::from_entries(&sample_entries());
        let rename = data
            .staged
            .iter()
            .find(|row| row.path == "ren-new.txt")
            .expect("rename row");
        assert_eq!(rename.letter, "R");
        assert!(rename.is_rename());
        assert_eq!(rename.orig_path.as_deref(), Some("ren-old.txt"));
        assert_eq!(rename.display, "ren-old.txt → ren-new.txt");

        // unstaged 侧的 rename（worktree 位 Renamed）同样展示 orig → path。
        let wt_rename = vec![entry(
            "new-name.txt",
            Some("old-name.txt"),
            None,
            Some(StatusState::Renamed),
            StatusKind::Renamed,
        )];
        let data = StatusViewData::from_entries(&wt_rename);
        assert_eq!(data.staged.len(), 0);
        let row = &data.unstaged[0];
        assert_eq!(row.letter, "R");
        assert_eq!(row.display, "old-name.txt → new-name.txt");
    }

    #[test]
    fn flatten_orders_groups_and_hides_empty_ones() {
        let data = StatusViewData::from_entries(&sample_entries());
        let flat = data.flatten();
        let headers: Vec<(StatusGroup, usize)> = flat
            .iter()
            .filter_map(|row| match row {
                FlatRow::Header { group, count } => Some((*group, *count)),
                FlatRow::Entry(_) => None,
            })
            .collect();
        assert_eq!(
            headers,
            vec![
                (StatusGroup::Unmerged, 1),
                (StatusGroup::Staged, 5),
                (StatusGroup::Unstaged, 3),
                (StatusGroup::Untracked, 1),
            ]
        );
        assert_eq!(flat.len(), 4 + 1 + 5 + 3 + 1);

        // 只有 untracked：只为非空分组生成表头。
        let only_untracked = StatusViewData::from_entries(&[entry(
            "u.txt",
            None,
            None,
            None,
            StatusKind::Untracked,
        )]);
        let flat = only_untracked.flatten();
        assert_eq!(flat.len(), 2);
        assert!(matches!(
            flat[0],
            FlatRow::Header {
                group: StatusGroup::Untracked,
                count: 1
            }
        ));
        assert_eq!(StatusGroup::ALL.len(), 4);
        assert_eq!(StatusGroup::Unmerged.key(), "unmerged");
        assert_eq!(StatusGroup::Staged.key(), "staged");
        assert_eq!(StatusGroup::Unstaged.key(), "unstaged");
        assert_eq!(StatusGroup::Untracked.key(), "untracked");
    }

    #[test]
    fn empty_and_submodule_entries_keep_fields() {
        let data = StatusViewData::from_entries(&[]);
        assert_eq!(data.counts(), StatusCounts::default());
        assert!(data.flatten().is_empty());

        let sm = StatusEntry {
            path: "mysub".into(),
            orig_path: None,
            index: None,
            worktree: Some(StatusState::Modified),
            kind: StatusKind::Modified,
            submodule: Some(SubmoduleState {
                content_modified: true,
                ..Default::default()
            }),
        };
        let data = StatusViewData::from_entries(&[sm]);
        let row = &data.unstaged[0];
        assert_eq!(row.letter, "M");
        assert!(row.submodule.expect("submodule state").content_modified);
    }

    #[test]
    fn row_actions_and_paths_follow_group_and_rename() {
        let data = StatusViewData::from_entries(&sample_entries());
        let find = |rows: &[StatusRow], path: &str| {
            rows.iter()
                .find(|row| row.path == path)
                .unwrap_or_else(|| panic!("missing row {path}"))
                .clone()
        };

        let staged_mod = find(&data.staged, "staged-mod.txt");
        assert_eq!(row_stage_action(&staged_mod), Some(StageRowAction::Unstage));
        assert_eq!(
            row_stage_paths(&staged_mod),
            vec![PathBuf::from("staged-mod.txt")]
        );

        let staged_rename = find(&data.staged, "ren-new.txt");
        assert_eq!(
            row_stage_action(&staged_rename),
            Some(StageRowAction::Unstage)
        );
        assert_eq!(
            row_stage_paths(&staged_rename),
            vec![PathBuf::from("ren-old.txt"), PathBuf::from("ren-new.txt")],
            "rename 取消暂存必须同时恢复旧路径删除与新路径新增"
        );

        let staged_del = find(&data.staged, "staged-del.txt");
        assert_eq!(row_stage_action(&staged_del), Some(StageRowAction::Unstage));

        let unstaged_mod = find(&data.unstaged, "unstaged-mod.txt");
        assert_eq!(row_stage_action(&unstaged_mod), Some(StageRowAction::Stage));
        assert_eq!(
            row_stage_paths(&unstaged_mod),
            vec![PathBuf::from("unstaged-mod.txt")]
        );
        let unstaged_del = find(&data.unstaged, "unstaged-del.txt");
        assert_eq!(row_stage_action(&unstaged_del), Some(StageRowAction::Stage));

        let untracked = find(&data.untracked, "new.txt");
        assert_eq!(row_stage_action(&untracked), Some(StageRowAction::Stage));
        assert_eq!(row_stage_paths(&untracked), vec![PathBuf::from("new.txt")]);

        let unmerged = find(&data.unmerged, "conflict.txt");
        assert_eq!(row_stage_action(&unmerged), Some(StageRowAction::Stage));
        assert_eq!(
            row_stage_paths(&unmerged),
            vec![PathBuf::from("conflict.txt")]
        );

        // 同一文件 staged + unstaged 两侧各自提供相反方向的操作。
        let both_staged = find(&data.staged, "both.txt");
        let both_unstaged = find(&data.unstaged, "both.txt");
        assert_eq!(
            row_stage_action(&both_staged),
            Some(StageRowAction::Unstage)
        );
        assert_eq!(
            row_stage_action(&both_unstaged),
            Some(StageRowAction::Stage)
        );

        // 未暂存侧 rename 行同样带上旧路径。
        let wt_rename = StatusViewData::from_entries(&[entry(
            "new-name.txt",
            Some("old-name.txt"),
            None,
            Some(StatusState::Renamed),
            StatusKind::Renamed,
        )]);
        let row = &wt_rename.unstaged[0];
        assert_eq!(row_stage_action(row), Some(StageRowAction::Stage));
        assert_eq!(
            row_stage_paths(row),
            vec![PathBuf::from("old-name.txt"), PathBuf::from("new-name.txt")]
        );
    }

    #[test]
    fn stage_errors_classify_lock_conflict_and_rejections() {
        let lock = StageError::Failed {
            error: Box::new(git_engine::WriteError {
                kind: WriteErrorKind::LockConflict,
                context: "stage",
                message: "git stage failed: fatal: Unable to create index.lock: File exists"
                    .to_string(),
                lock_conflict: true,
                hook_rejected: None,
                exit_code: Some(128),
                stderr: "fatal: Unable to create index.lock: File exists".to_string(),
            }),
        };
        assert_eq!(classify_stage_error(&lock), StageFailureKind::LockConflict);
        let message = describe_stage_error(&lock, StageOperation::StagePaths);
        assert!(message.contains("index.lock"), "{message}");
        assert!(message.contains("LockConflict"), "{message}");
        assert!(message.contains("可重试"), "{message}");
        assert!(message.contains("不会自动删除锁文件"), "{message}");

        let rejected = StageError::PathsRejected {
            context: "stage",
            paths: vec![PathBuf::from("ignored.log")],
            stderr: "The following paths are ignored by one of your .gitignore files".to_string(),
        };
        assert_eq!(classify_stage_error(&rejected), StageFailureKind::Rejected);
        let message = describe_stage_error(&rejected, StageOperation::StagePaths);
        assert!(message.contains("被 git 拒绝"), "{message}");

        let invalid = StageError::InvalidPath {
            context: "unstage",
            reason: "path list must not be empty".to_string(),
        };
        assert_eq!(classify_stage_error(&invalid), StageFailureKind::Rejected);

        let spawn = StageError::Failed {
            error: Box::new(git_engine::WriteError {
                kind: WriteErrorKind::Spawn,
                context: "unstage",
                message: "failed to spawn git unstage: not found".to_string(),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: None,
                stderr: String::new(),
            }),
        };
        assert_eq!(classify_stage_error(&spawn), StageFailureKind::Failed);
        let message = describe_stage_error(&spawn, StageOperation::UnstageAll);
        assert!(message.contains("全部取消暂存失败"), "{message}");
        assert!(message.contains("可重试"), "{message}");
    }
}
