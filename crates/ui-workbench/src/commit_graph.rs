//! Commit Graph 集成（issue #18 / docs/plan.md §6.3「Commit Graph 分支泳道图」
//! §6.4 性能预算）：`CommitListPanel` 的真实内容实现。
//!
//! 数据流（0 主线程 IO）：
//! `RepoSession::start_commit_stream`（viewmodels）→ 后台泵线程把
//! `GitEngine::stream_commits` 的 chunk 批量灌进窗口化 `CommitListModel`
//! → `Notifier`（≤60 次/秒）合并 → `ChangeNotice` channel → 主线程泵任务
//! 非阻塞排空 → **每批合并只 `cx.notify()` 一次** → 虚拟 List 重绘可视行。
//!
//! 泳道：[`git_graph::GraphBuilder`] 状态机随快照增量推进（不重放全历史），
//! 输出与「绝对行索引」对齐的 [`LaneRow`]，窗口淘汰（最旧端出窗）时同步
//! 裁剪前端——内存只随已加载窗口（≤ [`COMMIT_GRAPH_WINDOW`] = 10 万行）增长。
//!
//! 跳转：hash 前缀 / 分支名 / 标签名 → 已加载窗口内定位行号 → 虚拟列表
//! 滚动到该行（分支头跳转：分支/标签装饰只出现在其 tip 提交上，名字命中
//! 即 tip 行）。目标不在已加载窗口时（窗口化语义：更早历史尚未加载）：
//! hex 形查询直接明示「不在已加载窗口」；分支/标签名再后台调
//! `GitEngine::list_refs` 解析 tip oid（0 主线程 IO），tip 仍在窗口内才
//! 跳转，否则状态栏明示「不在已加载窗口（仅加载最近 N 行）」。
//!
//! 生命周期：每仓库标签一个 [`CommitGraphSession`]（含 viewmodels
//! `RepoSession`）；面板经 `SessionRegistry`（以 DockArea EntityId 为键）
//! 在「默认装配」与「布局恢复 builder」两条路径上取到同一会话。会话最后
//! 一个引用 drop（标签清理 / 窗口关闭）即取消其后台泵任务并关停调度器
//!（viewmodels drop 语义），无泄漏。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use git_engine::{CommitQuery, CommitRow, GitEngine, Oid, RefInfo, RefKind, StatusImpl};
use git_graph::{GraphBuilder, LaneRow};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::{List, ListState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, ScrollStrategy, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, TestSupportExt as _, WeakEntity, Window, canvas, div, fill, point,
    px, rgb, size,
};
use viewmodels::{ChangeNotice, CommitListSnapshot, CommitListStatus, RepoSession};

use crate::diff_view::{DiffBridge, SelectionHub};
use crate::github_pr::{PrDisplayState, PrHub, PrPhase, pr_display_state};
use crate::panels::{CommitListPanel, activate_pr_panel};
use crate::status_view::{StatusHub, StatusSnapshot};
use crate::virtual_list::{RowProvider, virtual_list_state};
use github::{CommitTextSegment, parse_commit_issue_refs, split_issue_segments};

/// 默认加载窗口上限（issue #18「10 万提交预算」；§6.3.1 常驻内存几十 MB）。
pub const COMMIT_GRAPH_WINDOW: usize = 100_000;
/// 行高与泳道列布局（逻辑像素；与 ui-graph 切片一致）。
pub const ROW_HEIGHT: f32 = 26.0;
const LANE_SPACING: f32 = 16.0;
const CANVAS_W: f32 = 150.0;

/// 泳道 8 色调色板（与 `git_graph::DEFAULT_PALETTE_LEN` 对齐）。
const PALETTE: [u32; 8] = [
    0x4c8bf5, 0x2fbf71, 0xe5b445, 0xef6e5e, 0x9a6ee8, 0x3fc1c9, 0xd17bb8, 0x8a9299,
];

fn lane_color(i: u8) -> gpui_kit::Hsla {
    rgb(PALETTE[i as usize % PALETTE.len()]).into()
}

// ---------------------------------------------------------------------------
// 泳道模型：随快照增量推进的窗口化布局
// ---------------------------------------------------------------------------

/// 一行提交上的 ref 装饰（含其所在绝对行号；分支头跳转的查找索引）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefRow {
    pub name: String,
    pub kind: RefKind,
    pub is_head: bool,
    /// 绝对行索引（0 == 历史最新一条）。
    pub row: usize,
}

/// 泳道布局层：`lanes[i]` 对应绝对行 `base + i`；`hash_to_row` / `ref_rows`
/// 同样按绝对行索引。[`CommitListSnapshot`] 每次可见变化（revision 前进）
/// 调一次 [`GraphModel::sync`]：连续追加增量推进，窗口淘汰同步裁剪。
#[derive(Debug)]
pub struct GraphModel {
    builder: GraphBuilder<Oid>,
    lanes: VecDeque<LaneRow>,
    /// `lanes[0]` 的绝对行索引。
    base: usize,
    hash_to_row: HashMap<Oid, usize>,
    ref_rows: Vec<RefRow>,
    /// 本流纪元已喂进 builder 的总行数（检测流重启 → 全量重放）。
    consumed: usize,
    max_lanes: usize,
    lane_reuse: usize,
}

impl Default for GraphModel {
    fn default() -> Self {
        Self::new()
    }
}

impl GraphModel {
    pub fn new() -> Self {
        Self {
            builder: GraphBuilder::new(git_graph::DEFAULT_PALETTE_LEN),
            lanes: VecDeque::new(),
            base: 0,
            hash_to_row: HashMap::new(),
            ref_rows: Vec::new(),
            consumed: 0,
            max_lanes: 0,
            lane_reuse: 0,
        }
    }

    /// 泳道布局（与绝对行索引对齐，见 [`Self::window_start`]）。
    pub fn lanes(&self) -> &VecDeque<LaneRow> {
        &self.lanes
    }

    /// 绝对行 `absolute_row` 的泳道布局。
    pub fn lane(&self, absolute_row: usize) -> Option<&LaneRow> {
        self.lanes.get(absolute_row.checked_sub(self.base)?)
    }

    pub fn max_lanes(&self) -> usize {
        self.max_lanes
    }

    pub fn lane_reuse(&self) -> usize {
        self.lane_reuse
    }

    /// `lanes[0]` 的绝对行索引（随窗口淘汰前移）。
    pub fn window_start(&self) -> usize {
        self.base
    }

    /// hash → 绝对行索引（仅含已加载窗口内的行）。
    pub fn hash_to_row(&self) -> &HashMap<Oid, usize> {
        &self.hash_to_row
    }

    /// 行上的 ref 装饰（分支头跳转索引；仅含已加载窗口内的行）。
    pub fn ref_rows(&self) -> &[RefRow] {
        &self.ref_rows
    }

    /// 泳道与快照窗口对齐（绝对行 `window_start..window_start+len` 全覆盖）。
    pub fn covers(&self, snapshot: &CommitListSnapshot) -> bool {
        let end = snapshot.window_start() + snapshot.rows().len();
        self.base <= snapshot.window_start() && self.base + self.lanes.len() >= end
    }

    /// 同步一次快照（revision 未变且泳道已覆盖 → no-op）。流重启（reset
    /// 后 total_seen 回落）或窗口回退时全量重放；否则只追加新行并裁剪
    /// 已淘汰的前端。返回是否有任何变化。
    pub fn sync(&mut self, snapshot: &CommitListSnapshot) -> bool {
        let window_start = snapshot.window_start();
        let end = window_start + snapshot.rows().len();
        if snapshot.total_seen() < self.consumed || window_start < self.base {
            self.rebuild(snapshot);
            return true;
        }

        // 1) 追加：快照窗口内尚未喂过 builder 的行逐行推入状态机。
        //    图落后于窗口首行（首同步遇到已淘汰窗口）→ 丢弃窗口外旧泳道，
        //    对齐到窗口首行起喂。
        let our_end = self.base + self.lanes.len();
        let first_missing = our_end.max(window_start);
        let mut changed = false;
        if first_missing > our_end {
            self.base = first_missing;
            self.lanes.clear();
            self.hash_to_row.clear();
            self.ref_rows.clear();
        }
        if end > first_missing {
            for (i, row) in snapshot.rows()[(first_missing - window_start)..]
                .iter()
                .enumerate()
            {
                self.append_row(first_missing + i, row);
                changed = true;
            }
        }

        // 2) 裁剪：窗口最旧端淘汰时，泳道/索引同步前移（builder 状态只
        //    依赖仍在等待父提交落地的活跃泳道，无需重放已出窗历史）。
        let mut dropped = 0usize;
        while self.base < window_start {
            self.lanes.pop_front();
            self.base += 1;
            dropped += 1;
        }
        if dropped > 0 {
            let keep_from = window_start;
            self.hash_to_row.retain(|_, row| *row >= keep_from);
            self.ref_rows.retain(|ref_row| ref_row.row >= keep_from);
            changed = true;
        }

        let stats = self.builder.stats();
        self.max_lanes = stats.max_lanes;
        self.lane_reuse = stats.lane_reuse_count;
        changed
    }

    /// 流重启后的全量重放（reset 清空窗口 → 从当前快照窗口重放本纪元）。
    fn rebuild(&mut self, snapshot: &CommitListSnapshot) {
        self.builder = GraphBuilder::new(git_graph::DEFAULT_PALETTE_LEN);
        self.lanes.clear();
        self.base = snapshot.window_start();
        self.hash_to_row.clear();
        self.ref_rows.clear();
        self.consumed = 0;
        self.max_lanes = 0;
        self.lane_reuse = 0;
        for (i, row) in snapshot.rows().iter().enumerate() {
            self.append_row(self.base + i, row);
        }
        let stats = self.builder.stats();
        self.max_lanes = stats.max_lanes;
        self.lane_reuse = stats.lane_reuse_count;
    }

    fn append_row(&mut self, absolute_row: usize, row: &CommitRow) {
        let parents: Vec<Oid> = row.parents.clone();
        let lane = self.builder.push(row.oid, &parents);
        self.lanes.push_back(lane);
        self.hash_to_row.insert(row.oid, absolute_row);
        for r in &row.refs {
            self.ref_rows.push(RefRow {
                name: r.name.clone(),
                kind: r.kind,
                is_head: r.is_head,
                row: absolute_row,
            });
        }
        self.consumed += 1;
    }
}

// ---------------------------------------------------------------------------
// 共享模型：面板 / List 委托共读的快照 + 泳道 + 选择。主线程独占访问，
// Mutex 仅为让委托持有共享所有权而非实体弱引用（无实际锁竞争）。
// ---------------------------------------------------------------------------

/// 面板与虚拟列表委托共享的图状态（主线程独占；Mutex 仅共享所有权）。
#[derive(Debug)]
pub struct GraphShared {
    snapshot: CommitListSnapshot,
    graph: GraphModel,
    selected: Option<usize>,
}

impl Default for GraphShared {
    fn default() -> Self {
        Self {
            // 空快照：来自全新 CommitListModel（revision 0，无行）。
            snapshot: viewmodels::CommitListModel::new().snapshot(),
            graph: GraphModel::new(),
            selected: None,
        }
    }
}

/// 把当前选中行（若有）发布到 Diff 桥的选中广播（issue #19：Commit Graph
/// 选中 → Diff 面板联动）。仅窗口内命中时发布。
fn publish_selection_to_hub(shared: &GraphShared, hub: &SelectionHub) {
    let Some(absolute) = shared.selected else {
        return;
    };
    let Some(relative) = absolute.checked_sub(shared.snapshot.window_start()) else {
        return;
    };
    let Some(row) = shared.snapshot.rows().get(relative) else {
        return;
    };
    let base = row.parents.first().copied();
    hub.publish(row.oid, base, row.subject.clone());
}

impl GraphShared {
    pub fn snapshot(&self) -> &CommitListSnapshot {
        &self.snapshot
    }

    pub fn graph(&self) -> &GraphModel {
        &self.graph
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    /// 把会话最新快照同步进来（revision 未变 → no-op）。返回是否有变化。
    fn refresh(&mut self, session: &CommitGraphSession) -> bool {
        self.load_snapshot(&session.session().commit_snapshot())
    }

    /// hash 前缀查找（完整 hash 精确命中优先，前缀取首条）；仅限已加载窗口。
    pub fn find_by_hash(&self, query: &str) -> Option<usize> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        if let Ok(oid) = Oid::from_hex(q) {
            return self.graph.hash_to_row.get(&oid).copied();
        }
        self.snapshot
            .rows()
            .iter()
            .position(|row| row.oid.starts_with_hex(q))
            .map(|i| self.snapshot.window_start() + i)
    }

    /// 分支 / 标签名精确查找（先区分大小写，再退化为不区分大小写）。
    /// 分支/标签装饰只出现在其 tip 提交上，故命中即「分支头跳转」。
    pub fn find_by_ref_name(&self, name: &str) -> Option<usize> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        self.graph
            .ref_rows()
            .iter()
            .find(|r| r.name == name)
            .or_else(|| {
                self.graph
                    .ref_rows()
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(name))
            })
            .map(|r| r.row)
    }

    /// 把一份快照同步进来（revision 未变且泳道已覆盖 → no-op）。
    /// 返回是否有变化。通知泵与测试共用的入口。
    pub fn load_snapshot(&mut self, snapshot: &CommitListSnapshot) -> bool {
        if snapshot.revision() == self.snapshot.revision() && self.graph.covers(snapshot) {
            return false;
        }
        self.graph.sync(snapshot);
        self.snapshot = snapshot.clone();
        true
    }
}

// ---------------------------------------------------------------------------
// 跨面板通道（Sidebar → Commit Graph 跳转 / Sidebar refs 快照）
// ---------------------------------------------------------------------------

/// Sidebar 发起的跳转请求（Commit Graph 泵消费一条）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JumpRequest {
    /// 单调递增代数（泵去重）。
    pub generation: u64,
    /// ref 短名（本地分支 / 远程分支 / 标签）。
    pub name: String,
    pub kind: RefKind,
    /// 解析后的提交（annotated tag 为 peeled 指向的 commit）。
    pub oid: Oid,
}

#[derive(Debug, Default)]
struct JumpInner {
    generation: u64,
    latest: Option<JumpRequest>,
}

/// 跳转广播桥（一个仓库标签一份；无 GPUI 实体依赖，跨面板解耦）。
#[derive(Clone, Debug, Default)]
pub struct JumpHub(Arc<Mutex<JumpInner>>);

impl JumpHub {
    /// 发布一次跳转请求（Sidebar 行点击 / 右键菜单）。
    pub fn request(&self, name: impl Into<String>, kind: RefKind, oid: Oid) -> u64 {
        let mut inner = self.0.lock().expect("jump hub mutex poisoned");
        inner.generation += 1;
        inner.latest = Some(JumpRequest {
            generation: inner.generation,
            name: name.into(),
            kind,
            oid,
        });
        inner.generation
    }

    pub fn generation(&self) -> u64 {
        self.0.lock().expect("jump hub mutex poisoned").generation
    }

    /// 取走比 `last_seen` 新的跳转请求（有则回填 `last_seen`）。
    pub fn take_if_newer(&self, last_seen: &mut u64) -> Option<JumpRequest> {
        let inner = self.0.lock().expect("jump hub mutex poisoned");
        if inner.generation > *last_seen {
            *last_seen = inner.generation;
            inner.latest.clone()
        } else {
            None
        }
    }
}

/// Blame / 文件历史发起的 commit 聚焦请求（Commit Graph 泵消费一条）：
/// 在已加载窗口内命中则选中并滚动到该行（同时发布给 Diff 面板）；未命中
/// 则给出「不在已加载窗口」提示。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFocusRequest {
    /// 单调递增代数（泵去重）。
    pub generation: u64,
    /// 目标 commit。
    pub oid: Oid,
    /// 提交主题（提示用）。
    pub subject: String,
}

#[derive(Debug, Default)]
struct FocusInner {
    generation: u64,
    latest: Option<CommitFocusRequest>,
}

/// commit 聚焦广播桥（一个仓库标签一份；无 GPUI 实体依赖）。
#[derive(Clone, Debug, Default)]
pub struct CommitFocusHub(Arc<Mutex<FocusInner>>);

impl CommitFocusHub {
    /// 发布一次聚焦请求。
    pub fn request(&self, oid: Oid, subject: impl Into<String>) -> u64 {
        let mut inner = self.0.lock().expect("commit focus hub mutex poisoned");
        inner.generation += 1;
        inner.latest = Some(CommitFocusRequest {
            generation: inner.generation,
            oid,
            subject: subject.into(),
        });
        inner.generation
    }

    pub fn generation(&self) -> u64 {
        self.0
            .lock()
            .expect("commit focus hub mutex poisoned")
            .generation
    }

    /// 取走比 `last_seen` 新的聚焦请求（有则回填 `last_seen`）。
    pub fn take_if_newer(&self, last_seen: &mut u64) -> Option<CommitFocusRequest> {
        let inner = self.0.lock().expect("commit focus hub mutex poisoned");
        if inner.generation > *last_seen {
            *last_seen = inner.generation;
            inner.latest.clone()
        } else {
            None
        }
    }
}

/// refs 列表快照（后台线程加载；Sidebar 数据源）。
#[derive(Clone, Debug, Default)]
pub struct RefsSnapshot {
    /// 单调递增 revision（开始加载 / 加载完成各推进一次）。
    pub revision: u64,
    pub refs: Option<Arc<Vec<RefInfo>>>,
    pub error: Option<String>,
    pub loading: bool,
}

#[derive(Default)]
struct RefsInner {
    revision: u64,
    refs: Option<Arc<Vec<RefInfo>>>,
    error: Option<String>,
    loading: bool,
    in_flight: bool,
}

/// refs 后台加载状态（一个仓库标签一份；并发刷新合并为一次）。
#[derive(Default)]
pub struct RefsHub {
    inner: Mutex<RefsInner>,
}

impl RefsHub {
    fn begin(&self) -> bool {
        let mut inner = self.inner.lock().expect("refs hub mutex poisoned");
        if inner.in_flight {
            return false;
        }
        inner.in_flight = true;
        inner.loading = true;
        inner.error = None;
        inner.revision += 1;
        true
    }

    fn finish(&self, result: Result<Vec<RefInfo>, String>) {
        let mut inner = self.inner.lock().expect("refs hub mutex poisoned");
        inner.in_flight = false;
        inner.loading = false;
        match result {
            Ok(refs) => {
                inner.refs = Some(Arc::new(refs));
                inner.error = None;
            }
            Err(err) => {
                inner.error = Some(err);
            }
        }
        inner.revision += 1;
    }

    pub fn snapshot(&self) -> RefsSnapshot {
        let inner = self.inner.lock().expect("refs hub mutex poisoned");
        RefsSnapshot {
            revision: inner.revision,
            refs: inner.refs.clone(),
            error: inner.error.clone(),
            loading: inner.loading,
        }
    }
}

// ---------------------------------------------------------------------------
// 每仓库会话
// ---------------------------------------------------------------------------

/// 一个仓库标签的 Commit Graph 会话：viewmodels [`RepoSession`] 的薄包装。
/// `Arc` 共享；最后一个引用 drop 即取消后台泵任务并关停调度器
///（viewmodels drop 语义；TaskHandle drop 即取消 + Scheduler 关停 join）。
pub struct CommitGraphSession {
    repo_path: PathBuf,
    session: RepoSession,
    created: Instant,
    stream_started: AtomicBool,
    /// 加载窗口上限（默认 [`COMMIT_GRAPH_WINDOW`]；bench 模式可覆盖）。
    window_limit: std::sync::atomic::AtomicUsize,
    /// 启动失败的错误消息（状态栏透出；None = 正常）。
    stream_error: Mutex<Option<String>>,
    /// Sidebar → Commit Graph 跳转通道（issue #17）。
    jump: JumpHub,
    /// Blame / 文件历史 → Commit Graph 聚焦通道（issue #117）。
    focus: CommitFocusHub,
    /// Sidebar refs 后台加载状态（issue #17）。
    refs: Arc<RefsHub>,
    /// Status 工作区扫描 + watcher 监听（issue #20）。
    status: Arc<StatusHub>,
    /// GitHub PR Hub（issue #66；面板与分支徽标共享）。
    pr: Mutex<Option<Arc<PrHub>>>,
}

impl CommitGraphSession {
    /// 打开仓库并创建会话（尚未开始流式读取）。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, git_engine::EngineError> {
        let session = RepoSession::open_repo(path.as_ref())?;
        let status = Arc::new(StatusHub::new(
            Arc::clone(session.engine()),
            path.as_ref().to_path_buf(),
        ));
        Ok(Self {
            repo_path: path.as_ref().to_path_buf(),
            session,
            created: Instant::now(),
            stream_started: AtomicBool::new(false),
            window_limit: std::sync::atomic::AtomicUsize::new(COMMIT_GRAPH_WINDOW),
            stream_error: Mutex::new(None),
            jump: JumpHub::default(),
            focus: CommitFocusHub::default(),
            refs: Arc::new(RefsHub::default()),
            status,
            pr: Mutex::new(None),
        })
    }

    /// 已有引擎创建会话（测试注入用）。
    pub fn with_engine(engine: Arc<dyn GitEngine>) -> Self {
        let repo_path = engine.repo_path().to_path_buf();
        let status = Arc::new(StatusHub::new(Arc::clone(&engine), repo_path.clone()));
        Self {
            repo_path,
            session: RepoSession::with_engine(engine),
            created: Instant::now(),
            stream_started: AtomicBool::new(false),
            window_limit: std::sync::atomic::AtomicUsize::new(COMMIT_GRAPH_WINDOW),
            stream_error: Mutex::new(None),
            jump: JumpHub::default(),
            focus: CommitFocusHub::default(),
            refs: Arc::new(RefsHub::default()),
            status,
            pr: Mutex::new(None),
        }
    }

    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    pub fn session(&self) -> &RepoSession {
        &self.session
    }

    pub fn engine(&self) -> &Arc<dyn GitEngine> {
        self.session.engine()
    }

    /// 挂载该仓库标签的 GitHub PR Hub（issue #66；面板 / 徽标共享）。
    pub fn attach_pr_hub(&self, hub: Arc<PrHub>) {
        if let Ok(mut guard) = self.pr.lock() {
            *guard = Some(hub);
        }
    }

    /// 该标签的 GitHub PR Hub（未挂载返回 None）。
    pub fn pr_hub(&self) -> Option<Arc<PrHub>> {
        self.pr.lock().ok().and_then(|guard| guard.clone())
    }

    /// 会话创建时刻（首屏预算的计时锚点：open → 首帧可见）。
    pub fn created(&self) -> Instant {
        self.created
    }

    /// 覆盖加载窗口上限（必须在 `ensure_stream_started` 之前调用；
    /// bench 模式按 `--count` 设置）。
    pub fn set_window_limit(&self, max_count: usize) {
        self.window_limit.store(max_count.max(1), Ordering::SeqCst);
    }

    pub fn window_limit(&self) -> usize {
        self.window_limit.load(Ordering::SeqCst)
    }

    pub fn stream_error(&self) -> Option<String> {
        self.stream_error
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// 标签激活时调用：首次启动窗口上限内的后台流式读取（幂等）。
    /// 先首屏（第一批 [`git_engine::CHUNK_SIZE`] 行）后后台继续流式加载。
    pub fn ensure_stream_started(&self) -> Result<(), String> {
        if self.stream_started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let query = CommitQuery {
            max_count: self.window_limit(),
            ..CommitQuery::default()
        };
        let result = self
            .session
            .start_commit_stream(query)
            .map_err(|err| err.to_string());
        if let Err(err) = &result
            && let Ok(mut guard) = self.stream_error.lock()
        {
            *guard = Some(err.clone());
        }
        result
    }

    /// 强制重载提交流（写操作成功后的 Commit Graph 刷新，issue #96）。
    ///
    /// 取消旧泵、reset 模型并从引擎重新流式读取；与
    /// [`Self::ensure_stream_started`] 不同，即使流已启动也会重启。
    pub fn reload_commits(&self) -> Result<(), String> {
        let query = CommitQuery {
            max_count: self.window_limit(),
            ..CommitQuery::default()
        };
        self.stream_started.store(true, Ordering::SeqCst);
        let result = self
            .session
            .start_commit_stream(query)
            .map_err(|err| err.to_string());
        if let Ok(mut guard) = self.stream_error.lock() {
            *guard = result.as_ref().err().cloned();
        }
        result
    }

    /// 订阅限频变更通知（channel 由主线程泵排空；句柄 drop 即退订）。
    pub fn subscribe_channel(&self) -> (Receiver<ChangeNotice>, viewmodels::Subscription) {
        self.session.subscribe_channel()
    }

    /// Sidebar 跳转通道（Commit Graph 泵消费）。
    pub fn jump_hub(&self) -> &JumpHub {
        &self.jump
    }

    /// 发布一次侧栏跳转请求（Sidebar 行点击 / 右键菜单共用）。
    pub fn request_jump(&self, name: impl Into<String>, kind: RefKind, oid: Oid) -> u64 {
        self.jump.request(name, kind, oid)
    }

    /// 取走尚未消费的跳转请求（Commit Graph 泵去重）。
    pub fn take_jump(&self, last_seen: &mut u64) -> Option<JumpRequest> {
        self.jump.take_if_newer(last_seen)
    }

    /// commit 聚焦通道（Blame / 文件历史点击行）。
    pub fn focus_hub(&self) -> &CommitFocusHub {
        &self.focus
    }

    /// 发布一次 commit 聚焦请求（Blame / 文件历史点击行）。
    pub fn request_commit_focus(&self, oid: Oid, subject: impl Into<String>) -> u64 {
        self.focus.request(oid, subject)
    }

    /// 取走尚未消费的聚焦请求（Commit Graph 泵去重）。
    pub fn take_commit_focus(&self, last_seen: &mut u64) -> Option<CommitFocusRequest> {
        self.focus.take_if_newer(last_seen)
    }

    /// refs 列表快照（Sidebar 数据源；无主线程 IO）。
    pub fn refs_snapshot(&self) -> RefsSnapshot {
        self.refs.snapshot()
    }

    /// 触发一次后台 refs 刷新（切标签 / 手动刷新 / watcher 钩子共用）。
    ///
    /// 后台线程调用 `GitEngine::list_refs()`，完成后写入 [`RefsHub`]；
    /// 已有请求在飞时合并为一次并返回 `false`。
    pub fn refresh_refs(&self) -> bool {
        if !self.refs.begin() {
            return false;
        }
        let engine = Arc::clone(self.session.engine());
        let refs = Arc::clone(&self.refs);
        let spawned = std::thread::Builder::new()
            .name("bosk-sidebar-refs".into())
            .spawn(move || {
                let result = engine.list_refs().map_err(|err| err.to_string());
                refs.finish(result);
            });
        if let Err(err) = spawned {
            self.refs
                .finish(Err(format!("无法启动 refs 加载线程：{err}")));
        }
        true
    }

    // -----------------------------------------------------------------------
    // Status 工作区列表（issue #20）
    // -----------------------------------------------------------------------

    /// Status 后台扫描快照（Status 面板数据源；无主线程 IO）。
    pub fn status_snapshot(&self) -> StatusSnapshot {
        self.status.snapshot()
    }

    /// 触发一次后台 status 扫描（切标签 / 手动刷新 / watcher 批次共用；
    /// 在飞期间合并为一次 pending 重扫）。
    pub fn refresh_status(&self) -> bool {
        self.status.refresh()
    }

    /// 当前 status 后端（默认 [`StatusImpl::Gix`]；可配留后续界面）。
    pub fn status_impl(&self) -> StatusImpl {
        self.status.backend()
    }

    /// 切换 status 后端并触发重扫（`Gix` / `GitCli`）。
    pub fn set_status_impl(&self, backend: StatusImpl) -> bool {
        self.status.set_backend(backend)
    }

    /// 建立该标签仓库的 watcher 监听（幂等；切到该标签时调用）。
    pub fn start_status_watch(&self) -> bool {
        self.status.start_watch()
    }

    /// 停止该标签仓库的 watcher 监听（切走标签 / 关闭标签时调用；幂等）。
    pub fn stop_status_watch(&self) {
        self.status.stop_watch();
    }

    /// 该标签仓库的 watcher 是否在监听。
    pub fn is_status_watching(&self) -> bool {
        self.status.is_watching()
    }

    /// watcher 建立失败时的错误文本（None = 正常）。
    pub fn status_watch_error(&self) -> Option<String> {
        self.status.watch_error()
    }
}

// ---------------------------------------------------------------------------
// 会话注册表：DockArea EntityId → 该标签的会话
// ---------------------------------------------------------------------------

/// 注册表条目：会话（可能打开失败 → None + error 文本）。
#[derive(Clone, Default)]
pub struct SessionEntry {
    pub session: Option<Arc<CommitGraphSession>>,
    pub error: Option<String>,
    /// Diff 集成桥（issue #19）：hub + 两条 diff 流水线模型 + 缓存。
    pub diff: Option<Arc<DiffBridge>>,
}

/// 全局注册表（GPUI Global）：DockArea EntityId → [`SessionEntry`]。
/// 面板构建的两条路径（默认装配 / 布局恢复 builder）都经它取会话；
/// `WorkbenchView` 释放时清空自己的条目（会话随之 drop → 任务取消）。
#[derive(Default)]
pub struct SessionRegistry {
    entries: HashMap<gpui_kit::EntityId, SessionEntry>,
}

impl gpui_kit::Global for SessionRegistry {}

impl SessionRegistry {
    /// 注册一个标签的会话条目（在面板构建之前调用）。
    pub fn attach(cx: &mut App, area_id: gpui_kit::EntityId, entry: SessionEntry) {
        cx.default_global::<SessionRegistry>()
            .entries
            .insert(area_id, entry);
    }

    /// 移除并取回条目（标签清理 / 窗口关闭清理）；返回 None = 无此条目。
    pub fn detach(cx: &mut App, area_id: gpui_kit::EntityId) -> Option<SessionEntry> {
        if !cx.has_global::<SessionRegistry>() {
            return None;
        }
        cx.global_mut::<SessionRegistry>().entries.remove(&area_id)
    }

    /// 查找条目。
    pub fn lookup(cx: &App, area_id: gpui_kit::EntityId) -> Option<SessionEntry> {
        cx.try_global::<SessionRegistry>()
            .and_then(|registry| registry.entries.get(&area_id).cloned())
    }

    /// 全部条目数（测试用）。
    pub fn len(cx: &App) -> usize {
        cx.try_global::<SessionRegistry>()
            .map(|registry| registry.entries.len())
            .unwrap_or(0)
    }

    /// 是否为空（测试用）。
    pub fn is_empty(cx: &App) -> bool {
        Self::len(cx) == 0
    }
}

// ---------------------------------------------------------------------------
// 虚拟列表行数据源
// ---------------------------------------------------------------------------

/// 虚拟 List 的行数据源：每行 = 泳道 canvas + hash + refs 装饰 chip +
/// subject + author + 时间。只对可视行被调用（虚拟化纪律 §8 R3）。
pub struct CommitGraphRows {
    shared: Arc<Mutex<GraphShared>>,
    /// Diff 桥的选中广播（issue #19）；点击选中即发布。
    hub: SelectionHub,
    /// GitHub PR Hub（issue #66）：当前分支关联 PR 徽标。
    pr: Option<Arc<PrHub>>,
    /// 所属 DockArea（点击 PR 徽标切换到 PR 面板）。
    area: Option<WeakEntity<gpui_kit::component::dock::DockArea>>,
    /// 本地签名验证状态映射（issue #105；oid hex → `%G?` 状态）。
    signatures: Arc<Mutex<crate::signing_ui::RowSignatureMap>>,
}

impl CommitGraphRows {
    pub fn new(
        shared: Arc<Mutex<GraphShared>>,
        hub: SelectionHub,
        pr: Option<Arc<PrHub>>,
        area: Option<WeakEntity<gpui_kit::component::dock::DockArea>>,
        signatures: Arc<Mutex<crate::signing_ui::RowSignatureMap>>,
    ) -> Self {
        Self {
            shared,
            hub,
            pr,
            area,
            signatures,
        }
    }
}

impl RowProvider for CommitGraphRows {
    fn rows(&self, _cx: &App) -> usize {
        let shared = self.shared.lock().expect("commit graph shared mutex");
        shared.snapshot.rows().len()
    }

    fn selected_row(&self) -> Option<usize> {
        let shared = self.shared.lock().expect("commit graph shared mutex");
        shared.selected
    }

    fn on_selected(&mut self, row: Option<usize>) {
        let mut shared = self.shared.lock().expect("commit graph shared mutex");
        // 行点击给的是窗口内相对行号；统一换算成绝对行号存储（修复：之前
        // 直接存相对行号，window_start>0 时高亮与跳转索引错位）。
        shared.selected = row.map(|relative| shared.snapshot.window_start() + relative);
        publish_selection_to_hub(&shared, &self.hub);
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let shared = self.shared.lock().expect("commit graph shared mutex");
        let absolute = shared.snapshot.window_start() + row;
        let (Some(commit), Some(lane)) =
            (shared.snapshot.rows().get(row), shared.graph.lane(absolute))
        else {
            return div().h(px(ROW_HEIGHT)).w_full().into_any_element();
        };
        let selected = shared.selected == Some(absolute);
        let foreground = cx.theme().foreground;
        let muted = cx.theme().muted_foreground;
        let hash = SharedString::from(commit.oid.hex_prefix(7));
        let subject_text = commit.subject.clone();
        let author = SharedString::from(commit.author.clone());
        let date = SharedString::from(format_commit_time(commit.commit_time));
        type RefChip = (String, gpui_kit::Hsla, Vec<(u64, PrDisplayState)>);
        let pr_snapshot = self.pr.as_ref().map(|hub| hub.snapshot());
        // 仅在 GitHub remote 仓库启用 `#123` 链接（#68）。
        let issue_base: Option<(String, String, String)> = pr_snapshot
            .as_ref()
            .and_then(|snap| issue_base_from_phase(&snap.phase));
        let refs: Vec<RefChip> = commit
            .refs
            .iter()
            .map(|r| {
                let color = match r.kind {
                    RefKind::LocalBranch => {
                        if r.is_head {
                            0x4c8bf5
                        } else {
                            0x2fbf71
                        }
                    }
                    RefKind::RemoteBranch => 0x9a6ee8,
                    RefKind::Tag => 0xe5b445,
                };
                let badges = if r.kind == RefKind::LocalBranch {
                    pr_snapshot
                        .as_ref()
                        .map(|snap| {
                            snap.branch_prs_for(&r.name)
                                .iter()
                                .take(3)
                                .map(|pr| (pr.number, pr_display_state(pr)))
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                (r.name.clone(), rgb(color).into(), badges)
            })
            .collect();
        let pr_hub = self.pr.clone();
        let area = self.area.clone();
        let signature = {
            let signatures = self
                .signatures
                .lock()
                .expect("commit graph signatures mutex");
            let oid = commit.oid.to_string();
            signatures
                .status_for_oid(&oid)
                .map(|status| (status, signatures.signer_for_oid(&oid).map(str::to_string)))
        };
        let lane = lane.clone();
        drop(shared);
        let issue_refs = issue_base
            .as_ref()
            .map(|(web_base, owner, repo)| {
                parse_commit_issue_refs(&subject_text, web_base, owner, repo)
            })
            .unwrap_or_default();

        let mut line = div()
            .h(px(ROW_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_2()
            .text_size(px(12.0))
            .when(selected, |el| el.bg(rgb(0x24304a)))
            .child(
                div()
                    .w(px(CANVAS_W))
                    .h(px(ROW_HEIGHT))
                    .flex_none()
                    .child(lane_canvas(&lane)),
            )
            .child(div().w(px(64.0)).flex_none().text_color(muted).child(hash));
        if let Some((status, signer)) = signature {
            let label = crate::signing_ui::local_signature_badge_label(status);
            let color = crate::signing_ui::local_signature_badge_color(status);
            let aria = match &signer {
                Some(signer) if !signer.is_empty() => format!("签名 {label} · {signer}"),
                _ => format!("签名 {label}"),
            };
            line = line.child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(format!(
                        "commit-row-signature-{absolute}"
                    ))))
                    .test_support()
                    .flex_none()
                    .px_1()
                    .rounded_sm()
                    .bg(rgb(color).opacity(0.18))
                    .text_color(rgb(color))
                    .text_size(px(10.0))
                    .aria_label(aria)
                    .child(SharedString::from(label)),
            );
        }
        for (name, color, badges) in refs {
            line = line.child(
                div()
                    .flex_none()
                    .max_w(px(140.0))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .px_1()
                    .rounded_sm()
                    .bg(color.opacity(0.18))
                    .text_color(color)
                    .text_size(px(11.0))
                    .child(SharedString::from(name)),
            );
            for (number, badge_state) in badges {
                let badge_color: gpui_kit::Hsla = rgb(badge_state.color_u32()).into();
                let hub = pr_hub.clone();
                let area = area.clone();
                line = line.child(
                    div()
                        .id(gpui_kit::ElementId::Name(SharedString::from(format!(
                            "pr-badge-commit-{number}"
                        ))))
                        .test_support()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .bg(badge_color.opacity(0.2))
                        .text_color(badge_color)
                        .text_size(px(10.0))
                        .hover(|el| el.bg(badge_color.opacity(0.35)))
                        .on_click(move |_event, window, cx: &mut App| {
                            if let Some(hub) = &hub {
                                hub.select_pr(number);
                            }
                            activate_pr_panel(area.as_ref(), window, cx);
                        })
                        .child(SharedString::from(format!(
                            "{}{number}",
                            badge_state.icon()
                        ))),
                );
            }
        }
        let subject_el: AnyElement = if issue_refs.is_empty() {
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_color(foreground)
                .child(SharedString::from(subject_text))
                .into_any_element()
        } else {
            let mut row = h_flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_color(foreground);
            let segments = split_issue_segments(&subject_text, &issue_refs);
            for (ix, segment) in segments.into_iter().enumerate() {
                match segment {
                    CommitTextSegment::Text(text) => {
                        row = row.child(
                            div()
                                .flex_none()
                                .whitespace_nowrap()
                                .text_color(foreground)
                                .child(SharedString::from(text.to_string())),
                        );
                    }
                    CommitTextSegment::IssueLink { text, number, url } => {
                        let _ = number;
                        let url = SharedString::from(url.to_string());
                        row = row.child(
                            div()
                                .id(gpui_kit::ElementId::Name(SharedString::from(format!(
                                    "commit-issue-link-{absolute}-{ix}"
                                ))))
                                .test_support()
                                .flex_none()
                                .text_color(rgb(0x58a6ff))
                                .hover(|el| el.bg(rgb(0x1f2937)))
                                .on_click(move |_event, _window, cx: &mut App| {
                                    cx.open_url(url.as_ref());
                                })
                                .child(SharedString::from(text.to_string())),
                        );
                    }
                }
            }
            row.into_any_element()
        };
        line = line
            .child(subject_el)
            .child(
                div()
                    .w(px(110.0))
                    .flex_none()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(muted)
                    .text_size(px(11.0))
                    .child(author),
            )
            .child(
                div()
                    .w(px(120.0))
                    .flex_none()
                    .text_color(muted)
                    .text_size(px(11.0))
                    .child(date),
            );
        line.into_any_element()
    }
}

/// 单行泳道 canvas：竖线（上行/贯通）、dot、直线/弧线下行边
///（移植自 ui-graph 切片 1 的 `lane_canvas`，渲染约定见 git-graph lib 文档）。
fn lane_canvas(lane: &LaneRow) -> impl IntoElement {
    let lane = lane.clone();
    canvas(
        move |bounds, _window, _cx| bounds,
        move |bounds, _prep, window, _cx| {
            let origin = bounds.origin;
            let h = bounds.size.height;
            let lane_x = |l: u16| origin.x + px(LANE_SPACING * l as f32 + 8.0);

            for (l, c) in &lane.entering {
                let x = lane_x(*l);
                let height = if *l == lane.dot_lane { h / 2.0 } else { h };
                window.paint_quad(fill(
                    gpui_kit::Bounds {
                        origin: point(x - px(1.0), origin.y),
                        size: size(px(2.0), height),
                    },
                    lane_color(*c),
                ));
            }

            let dot_c = lane_x(lane.dot_lane);
            let dot_bounds = gpui_kit::Bounds {
                origin: point(dot_c - px(4.0), origin.y + h / 2.0 - px(4.0)),
                size: size(px(8.0), px(8.0)),
            };
            window.paint_quad(fill(dot_bounds, lane_color(lane.dot_color)).corner_radii(px(4.0)));

            for (_, to, c) in &lane.exits {
                let x_to = lane_x(*to);
                let color = lane_color(*c);
                if *to == lane.dot_lane {
                    window.paint_quad(fill(
                        gpui_kit::Bounds {
                            origin: point(dot_c - px(1.0), origin.y + h / 2.0),
                            size: size(px(2.0), h / 2.0),
                        },
                        color,
                    ));
                } else {
                    let mut path = gpui_kit::PathBuilder::stroke(px(2.0));
                    path.move_to(point(dot_c, origin.y + h / 2.0));
                    path.curve_to(point(x_to, origin.y + h), point(x_to, origin.y + h / 2.0));
                    if let Ok(path) = path.build() {
                        window.paint_path(path, color);
                    }
                }
            }
        },
    )
}

/// unix 秒 → `YYYY-MM-DD HH:MM`（与 git 同样按 UTC 展示，与 ui-graph 一致）。
pub fn format_commit_time(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        y,
        m,
        d,
        secs / 3600,
        (secs % 3600) / 60
    )
}

/// GitHub remote 解析成功（`PrPhase::Ready`）时返回 `(web_base, owner, repo)`；
/// 其它阶段（无 GitHub remote / 未连接 / 初始化中）返回 `None`，commit 消息
/// 不做 `#123` 链接（#68：仅对 GitHub 远端仓库生效）。
pub fn issue_base_from_phase(phase: &PrPhase) -> Option<(String, String, String)> {
    match phase {
        PrPhase::Ready {
            host, full_name, ..
        } => {
            let (owner, repo) = full_name.split_once('/')?;
            let web_base = if host.eq_ignore_ascii_case("github.com") {
                "https://github.com".to_string()
            } else {
                format!("https://{host}")
            };
            Some((web_base, owner.to_string(), repo.to_string()))
        }
        _ => None,
    }
}

/// 天数 → 公历年月日（Howard Hinnant civil_from_days 算法）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------------------------------------------------------------------------
// 面板内容视图：状态栏 + 跳转输入 + 虚拟列表
// ---------------------------------------------------------------------------

/// 通知泵轮询间隔：加载中 12ms（配合 ≤60/s 的限频通知）；流结束后降到
/// 100ms（此后不再有批量事件；try_recv + timer 均为主线程无 IO 轻量操作）。
const PUMP_POLL_LOADING: Duration = Duration::from_millis(12);
const PUMP_POLL_IDLE: Duration = Duration::from_millis(100);

/// CommitListPanel 的真实内容（issue #18）。生命周期与面板一致；会话经
/// [`SessionRegistry`] 注入（见 `CommitListPanel::for_area`）。
pub struct CommitGraphView {
    session: Arc<CommitGraphSession>,
    shared: Arc<Mutex<GraphShared>>,
    list: Entity<ListState<crate::virtual_list::VirtualListDelegate<CommitGraphRows>>>,
    input: Entity<InputState>,
    status: SharedString,
    /// 跳转/搜索结果消息（状态栏右侧透出）。
    notice: Option<SharedString>,
    /// 通知接收端（保活 = 保持订阅；泵任务逐批排空；断开 = 会话已关闭）。
    notice_rx: Receiver<ChangeNotice>,
    /// Diff 桥选中广播（issue #19；跳转选中时发布）。
    hub: SelectionHub,
    /// Sidebar 跳转请求已消费的代数（issue #17；泵去重）。
    jump_seen: u64,
    /// Blame / 文件历史聚焦请求已消费的代数（issue #117；泵去重）。
    focus_seen: u64,
    /// viewmodels 订阅句柄（drop 即退订）。
    _notice_subscription: viewmodels::Subscription,
    /// GPUI 订阅句柄（跳转输入的 PressEnter）。
    _input_subscription: Subscription,
    /// GitHub PR Hub（issue #66；状态栏徽标）。
    pr: Option<Arc<PrHub>>,
    /// PR 快照 revision 已观测值（泵去重）。
    pr_seen: u64,
    /// 所属 DockArea（点击 PR 徽标切换标签）。
    area: Option<WeakEntity<gpui_kit::component::dock::DockArea>>,
    /// 本地签名验证状态（issue #105；后台批量 `git log %G?`）。
    signatures: Arc<Mutex<crate::signing_ui::RowSignatureMap>>,
    signature_seen: (usize, Option<Oid>),
    signature_loading: bool,
    signature_generation: u64,
    bench: Option<BenchState>,
}

impl CommitGraphView {
    /// 构建视图（由 `CommitListPanel::with_session` 调用）。
    pub(crate) fn new(
        session: Arc<CommitGraphSession>,
        hub: SelectionHub,
        area: Option<WeakEntity<gpui_kit::component::dock::DockArea>>,
        window: &mut Window,
        cx: &mut Context<CommitListPanel>,
    ) -> Self {
        let shared: Arc<Mutex<GraphShared>> = Arc::new(Mutex::new(GraphShared::default()));
        let pr = session.pr_hub();
        let pr_seen = pr.as_ref().map(|hub| hub.snapshot().revision).unwrap_or(0);
        let signatures: Arc<Mutex<crate::signing_ui::RowSignatureMap>> =
            Arc::new(Mutex::new(crate::signing_ui::RowSignatureMap::default()));
        let list = virtual_list_state(
            CommitGraphRows::new(
                Arc::clone(&shared),
                hub.clone(),
                pr.clone(),
                area.clone(),
                Arc::clone(&signatures),
            ),
            window,
            cx,
        );
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("hash 前缀 / 分支名 / 标签名，回车跳转")
        });
        let (notice_rx, notice_subscription) = session.subscribe_channel();

        // 跳转输入：回车 → 解析 → 滚动到行。
        let input_subscription = cx.subscribe_in(
            &input,
            window,
            move |this, state, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let query = state.read(cx).value().trim().to_string();
                    if let Some(view) = this.graph_view_mut() {
                        view.resolve_and_jump(&query, cx);
                    }
                }
            },
        );

        let mut view = Self {
            session,
            shared,
            hub,
            jump_seen: 0,
            focus_seen: 0,
            list,
            input,
            status: SharedString::from("等待流式加载…"),
            notice: None,
            notice_rx,
            _notice_subscription: notice_subscription,
            _input_subscription: input_subscription,
            pr,
            pr_seen,
            area,
            signatures,
            signature_seen: (0, None),
            signature_loading: false,
            signature_generation: 0,
            bench: None,
        };

        // bench 模式（issue #18 实测）：安装帧回调状态机。
        if cx.has_global::<BenchRun>() {
            let max_count = cx.global::<BenchRun>().max_count;
            view.bench = Some(BenchState::new(max_count));
            let weak = cx.weak_entity();
            window.on_next_frame(move |window, cx| bench_frame_tick(weak, window, cx));
        }

        // 启动主线程通知泵：排空 ChangeNotice → 每批合并只 notify 一次。
        spawn_notice_pump(cx);
        // Sidebar 跳转泵（issue #17）：消费侧栏请求 → resolve_and_jump / 行跳转。
        spawn_jump_pump(window, cx);
        view.refresh_status();
        view
    }

    pub fn session(&self) -> &Arc<CommitGraphSession> {
        &self.session
    }

    pub fn shared(&self) -> &Arc<Mutex<GraphShared>> {
        &self.shared
    }

    /// 状态栏文本。
    pub fn status(&self) -> &SharedString {
        &self.status
    }

    /// 跳转结果消息。
    pub fn notice(&self) -> Option<&SharedString> {
        self.notice.as_ref()
    }

    /// 跳转输入实体（GPUI 测试驱动用）。
    pub fn input(&self) -> &Entity<InputState> {
        &self.input
    }

    /// 虚拟列表实体（GPUI 测试驱动用）。
    pub fn list(
        &self,
    ) -> &Entity<ListState<crate::virtual_list::VirtualListDelegate<CommitGraphRows>>> {
        &self.list
    }

    /// 把会话最新快照同步进共享模型并刷新 UI。每次排空的批量合并只触发
    /// 一次 GPUI notify（限频纪律）。通知泵与测试共用的入口。
    pub fn refresh(&mut self, cx: &mut Context<CommitListPanel>) {
        let changed = {
            let mut shared = self.shared.lock().expect("commit graph shared mutex");
            shared.refresh(&self.session)
        };
        if changed {
            self.record_bench_progress();
            self.refresh_status();
            // List 是独立实体：内容变化必须显式通知，否则其渲染被缓存。
            self.list.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
        // 签名状态批量刷新（issue #105）：与提交列表分开的独立后台任务；
        // 只在窗口行数/首行变化时触发，旧结果按 generation 丢弃。
        self.refresh_signature_badges(cx);
    }

    /// 后台读取已加载窗口的本地 `%G?` 签名状态并刷新列表徽标。
    ///
    /// 不阻塞主线程；单个 `git log --format=%H%x1f%G?…` 子进程（argv 数组）
    /// 覆盖已加载窗口。返回 true 表示启动了新的后台任务。
    pub fn refresh_signature_badges(&mut self, cx: &mut Context<CommitListPanel>) -> bool {
        let key = {
            let shared = self.shared.lock().expect("commit graph shared mutex");
            let rows = shared.snapshot.rows();
            (rows.len(), rows.first().map(|row| row.oid))
        };
        if key.0 == 0 || key == self.signature_seen || self.signature_loading {
            return false;
        }
        self.signature_seen = key;
        self.signature_loading = true;
        self.signature_generation = self.signature_generation.wrapping_add(1);
        let generation = self.signature_generation;
        let repo = self.session.repo_path().to_path_buf();
        let max_count = key.0;
        let signatures = Arc::clone(&self.signatures);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::signing_ui::load_row_signatures(&repo, max_count) })
                .await;
            let _ = this.update(cx, |view, cx| {
                let Some(view) = view.graph_view_mut() else {
                    return;
                };
                if view.signature_generation != generation {
                    return;
                }
                view.signature_loading = false;
                match result {
                    Ok(map) => {
                        let mut guard = signatures
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        *guard = map;
                    }
                    Err(err) => {
                        let mut guard = signatures
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.error = Some(err);
                    }
                }
                // 加载期间快照可能继续流式增长：完成后若窗口键已变化，补发一次。
                view.refresh_signature_badges(cx);
                view.list.update(cx, |_, cx| cx.notify());
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// 某个 commit 的本地签名状态（测试 / UI 断言用）。
    pub fn signature_status_for_oid(&self, oid: &str) -> Option<signing::SigningStatus> {
        self.signatures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .status_for_oid(oid)
    }

    pub fn signature_loading(&self) -> bool {
        self.signature_loading
    }

    pub fn signature_map(&self) -> crate::signing_ui::RowSignatureMap {
        self.signatures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 轮询 GitHub PR Hub 快照（分支徽标 / 状态栏）；revision 变化时刷新
    /// 列表行与面板。通知泵每轮调用；有变化返回 true。
    pub fn poll_pr(&mut self, cx: &mut Context<CommitListPanel>) -> bool {
        let Some(hub) = self.pr.as_ref() else {
            return false;
        };
        let revision = hub.snapshot().revision;
        if revision == self.pr_seen {
            return false;
        }
        self.pr_seen = revision;
        self.list.update(cx, |_, cx| cx.notify());
        cx.notify();
        true
    }

    fn pr_busy(&self) -> bool {
        self.pr.as_ref().is_some_and(|hub| hub.snapshot().is_busy())
    }

    fn record_bench_progress(&mut self) {
        let Some(bench) = self.bench.as_mut() else {
            return;
        };
        let shared = self.shared.lock().expect("commit graph shared mutex");
        if bench.first_batch_ms.is_none() && !shared.snapshot.rows().is_empty() {
            bench.first_batch_ms = Some(self.session.created().elapsed().as_secs_f64() * 1000.0);
        }
        if bench.load_ms.is_none() && shared.snapshot.is_complete() {
            bench.load_ms = Some(self.session.created().elapsed().as_secs_f64() * 1000.0);
        }
    }

    fn refresh_status(&mut self) {
        let shared = self.shared.lock().expect("commit graph shared mutex");
        let snap = &shared.snapshot;
        let state = match snap.status() {
            CommitListStatus::Loading => "loading".to_string(),
            CommitListStatus::Complete => "complete".to_string(),
            CommitListStatus::Error(message) => format!("error: {message}"),
        };
        let status = if let Some(err) = self.session.stream_error() {
            format!("启动读取失败：{err} · 已加载 {} 条", snap.rows().len())
        } else {
            format!(
                "已加载 {} / 已见 {} 条 · 泳道峰值 {} · 窗口起点 {} · {state}",
                snap.rows().len(),
                snap.total_seen(),
                shared.graph.max_lanes(),
                snap.window_start(),
            )
        };
        self.status = SharedString::from(status);
    }

    /// 跳转解析：hash 前缀 → 分支/标签名（窗口内装饰，即分支头）→ 后台
    /// `list_refs` 解析 ref tip oid（0 主线程 IO）。命中 → 滚动到行；
    /// 未命中 → 状态栏明示（含「目标不在已加载窗口」的设计语义）。
    pub fn resolve_and_jump(&mut self, query: &str, cx: &mut Context<CommitListPanel>) {
        let query = query.trim().to_string();
        if query.is_empty() {
            return;
        }
        let hit = {
            let shared = self.shared.lock().expect("commit graph shared mutex");
            shared
                .find_by_hash(&query)
                .or_else(|| shared.find_by_ref_name(&query))
        };
        if let Some(row) = hit {
            let loaded = self.loaded_rows();
            self.set_notice(format!(
                "跳转 {query} → 行 {}（已加载窗口内，共 {loaded} 行）",
                row + 1
            ));
            self.jump_to_row(row, cx);
            return;
        }

        // hex 形查询按 hash 前缀语义处理：窗口内没有 → 不在已加载窗口。
        //（窗口化设计：仅加载最近 N 条，更早历史不回读，属后续切片。）
        let hex_like =
            !query.is_empty() && query.len() <= 40 && query.chars().all(|c| c.is_ascii_hexdigit());
        if hex_like {
            self.set_notice(format!(
                "未找到 {query}：不在已加载窗口（当前窗口 {} 行，仅加载最近提交；更早历史未加载）",
                self.loaded_rows()
            ));
            cx.notify();
            return;
        }

        // 分支/标签名窗口内未命中：后台解析 ref tip，tip 在窗口内才跳转。
        self.set_notice(format!("窗口内未命中 {query}，后台解析 refs…"));
        cx.notify();
        let engine = Arc::clone(self.session.engine());
        let (window_start, window_end) = {
            let shared = self.shared.lock().expect("commit graph shared mutex");
            (
                shared.snapshot.window_start(),
                shared.snapshot.window_start() + shared.snapshot.rows().len(),
            )
        };
        cx.spawn(async move |this, cx| {
            let refs = cx
                .background_executor()
                .spawn(async move { engine.list_refs() })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(view) = this.graph_view_mut() else {
                    return;
                };
                let resolved = refs.iter().flatten().find(|r| {
                    r.name == query || r.name.eq_ignore_ascii_case(&query)
                });
                match resolved {
                    Some(r) => {
                        let in_window = {
                            let shared = view.shared.lock().expect("commit graph shared mutex");
                            shared.graph.hash_to_row().get(&r.target).copied()
                        };
                        match in_window {
                            Some(row) => {
                                view.set_notice(format!(
                                    "分支 {query} → tip {} → 行 {}（分支头跳转）",
                                    r.target.hex_prefix(7),
                                    row + 1
                                ));
                                view.jump_to_row(row, cx);
                            }
                            None => {
                                view.set_notice(format!(
                                    "{query} 的 tip {} 不在已加载窗口（当前窗口行 {}..{}，仅加载最近提交）",
                                    r.target.hex_prefix(7),
                                    window_start + 1,
                                    window_end
                                ));
                                cx.notify();
                            }
                        }
                    }
                    None => {
                        view.set_notice(format!("未找到 {query}（分支/标签/hash 均未命中）"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// 滚动虚拟列表到绝对行 `row` 并高亮。目标必须在已加载窗口内
    ///（调用方负责先解析；窗口外目标见 `resolve_and_jump` 的状态说明）。
    pub fn jump_to_row(&mut self, row: usize, cx: &mut Context<CommitListPanel>) {
        let in_window = {
            let mut shared = self.shared.lock().expect("commit graph shared mutex");
            let window_start = shared.snapshot.window_start();
            let end = window_start + shared.snapshot.rows().len();
            let inside = row >= window_start && row < end;
            if inside {
                shared.selected = Some(row);
            }
            inside
        };
        if in_window {
            self.list
                .read(cx)
                .scroll_handle()
                .scroll_to_item(row, ScrollStrategy::Top);
            // 跳转选中同样广播给 Diff 面板（issue #19 联动）。
            {
                let shared = self.shared.lock().expect("commit graph shared mutex");
                publish_selection_to_hub(&shared, &self.hub);
            }
            cx.notify();
        }
    }

    fn loaded_rows(&self) -> usize {
        self.shared
            .lock()
            .expect("commit graph shared mutex")
            .snapshot
            .rows()
            .len()
    }

    /// 消费 Sidebar 发来的跳转请求（issue #17）：优先直接命中
    /// ref 解析出的提交（annotated tag 的 peeled commit）；未在当前加载窗口
    /// 时退回 #18 的 [`Self::resolve_and_jump`]（背景 `list_refs` 解析 + 状态
    /// 栏明示窗口外语义）。返回本次是否处理了请求。
    pub fn apply_pending_jump(&mut self, cx: &mut Context<CommitListPanel>) -> bool {
        let Some(request) = self.session.take_jump(&mut self.jump_seen) else {
            return false;
        };
        let row = {
            let shared = self.shared.lock().expect("commit graph shared mutex");
            shared.graph.hash_to_row().get(&request.oid).copied()
        };
        if let Some(row) = row {
            self.set_notice(format!(
                "侧栏跳转 {} → {} → 行 {}（{}）",
                request.name,
                request.oid.hex_prefix(7),
                row + 1,
                match request.kind {
                    RefKind::LocalBranch => "本地分支",
                    RefKind::RemoteBranch => "远程分支",
                    RefKind::Tag => "标签",
                }
            ));
            self.jump_to_row(row, cx);
        } else {
            self.resolve_and_jump(&request.name, cx);
        }
        true
    }

    /// 消费 Blame / 文件历史发来的 commit 聚焦请求（issue #117）：命中已加载
    /// 窗口则选中并滚动到该行（同时经 [`SelectionHub`] 联动 Diff）；未命中
    /// 在 notice 明确「不在已加载窗口」。返回是否处理了请求。
    pub fn apply_pending_focus(&mut self, cx: &mut Context<CommitListPanel>) -> bool {
        let Some(request) = self.session.take_commit_focus(&mut self.focus_seen) else {
            return false;
        };
        let row = {
            let shared = self.shared.lock().expect("commit graph shared mutex");
            shared.graph.hash_to_row().get(&request.oid).copied()
        };
        match row {
            Some(row) => {
                self.set_notice(format!(
                    "Blame / 文件历史跳转 {}（{}）→ 行 {}",
                    request.oid.hex_prefix(7),
                    request.subject,
                    row + 1,
                ));
                self.jump_to_row(row, cx);
            }
            None => {
                self.set_notice(format!(
                    "commit {} 不在已加载窗口（仅加载最近提交；Diff 仍可查看）",
                    request.oid.hex_prefix(7)
                ));
                cx.notify();
            }
        }
        true
    }

    fn set_notice(&mut self, message: impl Into<SharedString>) {
        self.notice = Some(message.into());
    }

    /// 渲染面板内容：状态栏（加载进度 / 泳道峰值 / 跳转结果）+ 跳转输入 +
    /// 虚拟 List（泳道 canvas 行）。容器给列表有约束高度（虚拟化前提）。
    pub fn render(&mut self, cx: &mut Context<CommitListPanel>) -> gpui_kit::Div {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let status = self.status.clone();
        let notice = self.notice.clone();
        let branch_prs: Vec<(u64, PrDisplayState)> = self
            .pr
            .as_ref()
            .map(|hub| {
                let snapshot = hub.snapshot();
                snapshot
                    .current_branch
                    .as_deref()
                    .map(|branch| {
                        snapshot
                            .branch_prs_for(branch)
                            .iter()
                            .take(3)
                            .map(|pr| (pr.number, pr_display_state(pr)))
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let mut header = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(border)
            .text_size(px(11.0))
            .text_color(muted)
            .child(SharedString::from(format!("Commit Graph · {status}")));
        for (number, state) in branch_prs {
            let color: gpui_kit::Hsla = rgb(state.color_u32()).into();
            let hub = self.pr.clone();
            let area = self.area.clone();
            header = header.child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(format!(
                        "pr-badge-header-{number}"
                    ))))
                    .test_support()
                    .flex_none()
                    .px_1()
                    .rounded_sm()
                    .bg(color.opacity(0.2))
                    .text_color(color)
                    .text_size(px(10.0))
                    .hover(|el| el.bg(color.opacity(0.35)))
                    .on_click(cx.listener(move |_this, _event, window, cx| {
                        if let Some(hub) = &hub {
                            hub.select_pr(number);
                        }
                        activate_pr_panel(area.as_ref(), window, cx);
                    }))
                    .child(SharedString::from(format!("#{number} {}", state.label()))),
            );
        }
        header = header.when_some(notice, |el, notice| {
            el.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(cx.theme().foreground)
                    .child(notice),
            )
        });
        v_flex()
            .size_full()
            .text_color(cx.theme().foreground)
            .child(header)
            .child(
                div()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(border)
                    .child(Input::new(&self.input)),
            )
            .child(
                // 有约束高度：虚拟化裁剪的前提（§8 R3）。
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(List::new(&self.list)),
            )
    }
}

// ---------------------------------------------------------------------------
// 通知泵
// ---------------------------------------------------------------------------

/// 主线程通知泵：非阻塞排空 `ChangeNotice` channel，每批合并后只刷新一次。
/// 会话关闭（channel 断开）或面板释放（update 失败）即退出。
fn spawn_notice_pump(cx: &mut Context<CommitListPanel>) {
    cx.spawn(async move |this, cx| {
        loop {
            let mut changed = 0usize;
            let mut disconnected = false;
            // 非阻塞排空本轮积压的合并通知。
            loop {
                let next = this.read_with(cx, |this, _| {
                    this.graph_view().map(|view| view.notice_rx.try_recv())
                });
                match next {
                    Ok(Some(Ok(_))) => changed += 1,
                    Ok(Some(Err(std::sync::mpsc::TryRecvError::Empty))) => break,
                    Ok(Some(Err(std::sync::mpsc::TryRecvError::Disconnected))) => {
                        disconnected = true;
                        break;
                    }
                    // 面板已释放。
                    Err(_) => return,
                    Ok(None) => return,
                }
            }
            let result = this.update(cx, |this, cx| {
                let view = this.graph_view_mut()?;
                if changed > 0 {
                    view.refresh(cx);
                }
                let pr_changed = view.poll_pr(cx);
                if changed > 0 || pr_changed {
                    cx.notify();
                }
                let loading = view
                    .shared
                    .lock()
                    .expect("commit graph shared mutex")
                    .snapshot
                    .is_loading()
                    || view.pr_busy();
                Some(loading)
            });
            let loading = match result {
                Ok(Some(loading)) => loading,
                _ => return,
            };
            if disconnected {
                return;
            }
            let interval = if loading {
                PUMP_POLL_LOADING
            } else {
                PUMP_POLL_IDLE
            };
            cx.background_executor().timer(interval).await;
        }
    })
    .detach();
}

/// Sidebar → Commit Graph 跳转泵（issue #17）：每 10ms 轮询会话跳转通道，
/// 处理请求并强制呈现新帧。面板释放（update 失败）即退出。
fn spawn_jump_pump(window: &Window, cx: &mut Context<CommitListPanel>) {
    cx.spawn_in(window, async move |this, cx| {
        loop {
            let applied = this.update_in(cx, |this, window, cx| {
                let Some(view) = this.graph_view_mut() else {
                    return false;
                };
                let jumped = view.apply_pending_jump(cx);
                let focused = view.apply_pending_focus(cx);
                let jumped = jumped || focused;
                if jumped {
                    window.refresh();
                }
                jumped
            });
            if applied.is_err() {
                return;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// bench 状态机（issue #18 实测埋点；`ui-workbench --bench` 启用）
// ---------------------------------------------------------------------------

/// bench 全局配置（main.rs 解析 CLI 后设置；CommitGraphView 构建时读取）。
pub struct BenchRun {
    pub max_count: usize,
}

impl gpui_kit::Global for BenchRun {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BenchPhase {
    WaitFirstPaint,
    WaitLoaded,
    Scroll,
    JumpQueue,
    Done,
}

/// bench 观测状态（存于视图内；每帧回调推进）。
struct BenchState {
    max_count: usize,
    phase: BenchPhase,
    frames: Vec<(Instant, f64)>,
    first_batch_ms: Option<f64>,
    first_paint_ms: Option<f64>,
    load_ms: Option<f64>,
    scroll_start_frame: usize,
    scroll_frames: usize,
    scroll_distance_px: f64,
    jump_queue: Vec<usize>,
    jump_pending: Option<(usize, Instant, Pixels)>,
    jump_results: Vec<(usize, f64)>,
    done_at: Option<Instant>,
}

impl BenchState {
    fn new(max_count: usize) -> Self {
        Self {
            max_count,
            phase: BenchPhase::WaitFirstPaint,
            frames: Vec::new(),
            first_batch_ms: None,
            first_paint_ms: None,
            load_ms: None,
            scroll_start_frame: 0,
            scroll_frames: 0,
            scroll_distance_px: 0.0,
            jump_queue: Vec::new(),
            jump_pending: None,
            jump_results: Vec::new(),
            done_at: None,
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

    fn print_report(&self, loaded_rows: usize) {
        println!("BENCH window_max_count={}", self.max_count);
        if let Some(t) = self.first_batch_ms {
            println!("BENCH first_batch_ms={t:.1}");
        }
        if let Some(t) = self.first_paint_ms {
            println!("BENCH first_paint_ms={t:.1}");
        }
        if let Some(t) = self.load_ms {
            println!("BENCH load_ms={t:.1}");
        }
        println!("BENCH loaded_rows={loaded_rows}");
        let deltas = self.scroll_deltas();
        println!(
            "BENCH scroll_frames={} distance_px={:.0}",
            deltas.len(),
            self.scroll_distance_px
        );
        if let Some(p99) = self.percentile_of_scroll(0.99) {
            let p50 = self.percentile_of_scroll(0.50).unwrap_or(0.0);
            println!("BENCH scroll_frame_p50_ms={p50:.2}");
            println!("BENCH scroll_frame_p99_ms={p99:.2}");
            println!("BENCH scroll_fps_median_est={:.1}", 1000.0 / p50);
            println!(
                "BENCH scroll_fps_110_ok={}",
                1000.0 / p50 >= 110.0 && p99 < 16.0
            );
        }
        for (row, ms) in &self.jump_results {
            println!("BENCH jump_row={row} latency_ms={ms:.2}");
        }
        println!("BENCH done");
    }
}

/// bench 每帧节拍：记录帧间隔、推进相位（首屏 → 加载完成 → 脚本化滚动 →
/// 跳转队列 → 报告）。报告打印后保留 2.5s 供外部 RSS 采样，然后关窗。
fn bench_frame_tick(panel: WeakEntity<CommitListPanel>, window: &mut Window, cx: &mut App) {
    let now = Instant::now();

    // 记录帧间隔（无论相位）。
    let _ = panel.update(cx, |this, _cx| {
        if let Some(view) = this.graph_view_mut()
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
            this.graph_view()
                .and_then(|view| view.bench.as_ref())
                .map(|bench| bench.phase)
        })
        .unwrap_or(None)
        .unwrap_or(BenchPhase::Done);

    match phase {
        BenchPhase::WaitFirstPaint => {
            let has_rows = panel
                .read_with(cx, |this, _| {
                    this.graph_view().map(|view| {
                        !view
                            .shared
                            .lock()
                            .expect("commit graph shared mutex")
                            .snapshot
                            .rows()
                            .is_empty()
                    })
                })
                .unwrap_or(None);
            if has_rows == Some(true) {
                let _ = panel.update(cx, |this, _cx| {
                    if let Some(view) = this.graph_view_mut()
                        && let Some(bench) = view.bench.as_mut()
                        && bench.phase == BenchPhase::WaitFirstPaint
                    {
                        bench.first_paint_ms =
                            Some(view.session.created().elapsed().as_secs_f64() * 1000.0);
                        bench.phase = BenchPhase::WaitLoaded;
                    }
                });
            }
        }
        BenchPhase::WaitLoaded => {
            let complete = panel
                .read_with(cx, |this, _| {
                    this.graph_view().map(|view| {
                        view.shared
                            .lock()
                            .expect("commit graph shared mutex")
                            .snapshot
                            .is_complete()
                    })
                })
                .unwrap_or(None);
            if complete == Some(true) {
                let _ = panel.update(cx, |this, _cx| {
                    if let Some(view) = this.graph_view_mut()
                        && let Some(bench) = view.bench.as_mut()
                        && bench.phase == BenchPhase::WaitLoaded
                    {
                        let rows = view
                            .shared
                            .lock()
                            .expect("commit graph shared mutex")
                            .snapshot
                            .rows()
                            .len();
                        let mid = rows / 2;
                        let tail = rows.saturating_sub(3);
                        bench.jump_queue = vec![mid, tail, 0];
                        bench.phase = BenchPhase::Scroll;
                        bench.scroll_start_frame = bench.frames.len().saturating_sub(1);
                    }
                });
            }
        }
        BenchPhase::Scroll => {
            // 读当前滚动状态（offset 采用负值区间 [-max, 0]）。
            let scrolled = panel
                .read_with(cx, |this, cx| {
                    this.graph_view().map(|view| {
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
                let _ = panel.update(cx, |this, cx| {
                    let Some(view) = this.graph_view_mut() else {
                        return;
                    };
                    let Some(bench) = view.bench.as_mut() else {
                        return;
                    };
                    if bench.scroll_frames == 0 {
                        bench.scroll_start_frame = bench.frames.len().saturating_sub(1);
                    }
                    let target = (cur + 240.0).min(max_y);
                    let handle = view.list.read(cx).scroll_handle().base_handle().clone();
                    handle.set_offset(point(px(0.0), px(-target)));
                    bench.scroll_frames += 1;
                    bench.scroll_distance_px = target as f64;
                    // 上限兜底：极小可视区（max_y==0）时最多滚 200 帧。
                    done = target >= max_y - 0.5 || bench.scroll_frames > 200;
                    // 让虚拟列表按新 offset 真正重算可视行（等价真实滚轮
                    // 滚动的每帧工作），帧间隔才反映实际渲染成本。
                    view.list.update(cx, |_, cx| cx.notify());
                    cx.notify();
                });
                if done {
                    let _ = panel.update(cx, |this, _cx| {
                        if let Some(view) = this.graph_view_mut()
                            && let Some(bench) = view.bench.as_mut()
                            && bench.phase == BenchPhase::Scroll
                        {
                            bench.phase = BenchPhase::JumpQueue;
                        }
                    });
                }
            }
        }
        BenchPhase::JumpQueue => {
            // 进行中的跳转：观测 offset 变化（生效）或 2s 超时兜底。
            let pending = panel
                .read_with(cx, |this, _| {
                    this.graph_view()
                        .and_then(|view| view.bench.as_ref())
                        .and_then(|bench| bench.jump_pending)
                })
                .unwrap_or(None);
            if let Some((row, t0, pre_y)) = pending {
                let now_y = panel
                    .read_with(cx, |this, cx| {
                        this.graph_view()
                            .map(|view| view.list.read(cx).scroll_handle().base_handle().offset().y)
                    })
                    .unwrap_or(Some(pre_y))
                    .unwrap_or(pre_y);
                if (f32::from(now_y) - f32::from(pre_y)).abs() > 0.5
                    || t0.elapsed() > Duration::from_secs(2)
                {
                    let ms = t0.elapsed().as_secs_f64() * 1000.0;
                    println!("JUMP measured row={row} latency_ms={ms:.2}");
                    let _ = panel.update(cx, |this, _cx| {
                        if let Some(view) = this.graph_view_mut()
                            && let Some(bench) = view.bench.as_mut()
                        {
                            bench.jump_results.push((row, ms));
                            bench.jump_pending = None;
                        }
                    });
                }
            }
            // 队列首跳（无进行中跳转时派发）。
            let next = panel
                .read_with(cx, |this, _| {
                    this.graph_view().and_then(|view| {
                        view.bench.as_ref().map(|bench| {
                            (
                                bench.jump_queue.first().copied(),
                                bench.jump_pending.is_some(),
                            )
                        })
                    })
                })
                .unwrap_or(None);
            if let Some((Some(row), false)) = next {
                let _ = panel.update(cx, |this, cx| {
                    let Some(view) = this.graph_view_mut() else {
                        return;
                    };
                    println!("JUMP dispatch row={row}");
                    if let Some(bench) = view.bench.as_mut() {
                        bench.jump_queue.remove(0);
                    }
                    let pre_y = view.list.read(cx).scroll_handle().base_handle().offset().y;
                    if let Some(bench) = view.bench.as_mut() {
                        bench.jump_pending = Some((row, Instant::now(), pre_y));
                    }
                    view.jump_to_row(row, cx);
                });
            }
        }
        BenchPhase::Done => {}
    }

    // 相位推进：跳转队列空 → Done → 打印报告；Done 后 2.5s 关窗
    //（留给外部 RSS 采样稳态内存）。
    let mut keep_ticking = false;
    let _ = panel.update(cx, |this, _cx| {
        let Some(view) = this.graph_view_mut() else {
            return;
        };
        let Some(bench) = view.bench.as_mut() else {
            return;
        };
        if bench.phase == BenchPhase::JumpQueue
            && bench.jump_pending.is_none()
            && bench.jump_queue.is_empty()
        {
            bench.phase = BenchPhase::Done;
            let loaded = view
                .shared
                .lock()
                .expect("commit graph shared mutex")
                .snapshot
                .rows()
                .len();
            bench.print_report(loaded);
            bench.done_at = Some(Instant::now());
        }
        match bench.done_at {
            Some(done_at) if done_at.elapsed() > Duration::from_millis(2500) => {
                window.remove_window();
            }
            Some(_) => keep_ticking = true,
            None => keep_ticking = true,
        }
    });
    if keep_ticking {
        window.on_next_frame(move |window, cx| bench_frame_tick(panel, window, cx));
    }
}
