//! Sidebar（issue #17 / docs/plan.md §5.1、§6.1）：左 dock
//! [`crate::panels::SidebarPanel`] 的真实内容实现。
//!
//! # 数据
//!
//! 当前活动标签的仓库会话经 `CommitEngine::list_refs()`（后台线程，0 主线程
//! IO）取 refs，按 **本地分支 / 远程分支（按 remote 分组）/ 标签** 建树：
//! - 本地分支标 `HEAD`（`RefInfo::is_head`）；
//! - 远程分支按首个 `/` 前的 remote 名分组（`origin/feature/x` → remote
//!   `origin`、分支 `feature/x`）；
//! - annotated tag 的跳转与展示使用 `RefInfo::peeled` 指向的 commit
//!   （`→ <short>` chip）；轻量 tag 用 `target`。
//!
//! 刷新时机：面板构建 / 切标签（`WorkbenchView::activate_tab` 调
//! [`CommitGraphSession::refresh_refs`]）/ 手动刷新按钮 / watcher 钩子（预留
//! 同一入口 `CommitGraphSession::refresh_refs`；本 crate 不直接依赖 watcher，
//! 不做过度耦合）。
//!
//! # 虚拟 Tree（§8 R3）
//!
//! 使用 GPUI Kit 虚拟 `Tree`（`gpui_kit::component::tree`，底层
//! `gpui_base::Tree` 的 `uniform_list`）：树先由 [`SidebarTreeData`] 分组、
//! 过滤并展开为 [`TreeItem`]，可见行由 `TreeState` 展平后只对可视区回调
//! `render_item`；不把大集合铺进普通 `div().children`。
//!
//! # 过滤搜索
//!
//! 输入框（GPUI Kit `Input`）按名称做大小写不敏感子串过滤（本地分支 /
//! 远程分支 / 标签），只保留命中叶子的分组并自动展开；命中文本用
//! `Label::highlights` 高亮。
//!
//! # 右键菜单骨架（Phase 2 占位）
//!
//! GPUI Kit `Tree::context_menu`（`PopupMenu`）：启用的「在 Commit Graph
//! 跳转」「复制名称」+ 分隔线 + 禁用的 Phase 2 占位项（Checkout / Merge /
//! Rebase / Delete）。支持右键与 Shift+F10 + 键盘方向键/回车。
//!
//! # 与 Commit Graph 联动
//!
//! 点击叶子行或右键「在 Commit Graph 跳转」→ 写入该仓库会话的
//! [`crate::commit_graph::JumpHub`]（[`CommitGraphSession::request_jump`]）→
//! `CommitGraphView` 的跳转泵消费后直接命中该 ref 解析出的 commit（peeled
//! tag 同样精确命中）；不在已加载窗口时退回 #18 的 `resolve_and_jump`
//!（状态栏明示窗口外语义）。跨面板无实体耦合，不破坏 #18/#19 测试。
//!
//! # 生命周期
//!
//! 每仓库标签一个 `SidebarView`（经 `SessionEntry` 取会话）；后台 refs 加载
//! 线程只持有引擎与 hub 的 `Arc`，完成后即退出；面板释放（窗口关闭 / 注册表
//! detach）时泵任务退出。无泄漏。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use git_engine::{Oid, RefInfo, RefKind};
use github::PullRequest;
use gpui_kit::component::dock::DockArea;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::tree::{TreeEvent, TreeItem, TreeState, tree};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, ElementId, Entity, InteractiveElement as _,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    TestSupportExt as _, WeakEntity, Window, div, px, rgb,
};

use crate::commit_graph::CommitGraphSession;
use crate::github_pr::{PrHub, pr_display_state};
use crate::panels::{SidebarPanel, activate_pr_panel};

/// 侧栏单行高度（逻辑像素；虚拟 Tree 固定行高）。
pub const SIDEBAR_ROW_HEIGHT: f32 = 24.0;
/// 侧栏 refs 泵轮询间隔（加载中）。
const REFS_POLL_LOADING: Duration = Duration::from_millis(16);
/// 侧栏 refs 泵轮询间隔（空闲）。
const REFS_POLL_IDLE: Duration = Duration::from_millis(200);

/// 本地分支分组节点 id。
pub const LOCAL_GROUP_ID: &str = "group:local";
/// 远程分支根分组节点 id。
pub const REMOTES_GROUP_ID: &str = "group:remote";
/// 标签分组节点 id。
pub const TAGS_GROUP_ID: &str = "group:tag";

/// 远程 remote 子分组节点 id。
pub fn remote_group_id(remote: &str) -> SharedString {
    SharedString::from(format!("group:remote:{remote}"))
}

/// ref 叶子节点 id。
pub fn leaf_id(kind: RefKind, name: &str) -> SharedString {
    let prefix = match kind {
        RefKind::LocalBranch => "local",
        RefKind::RemoteBranch => "remote",
        RefKind::Tag => "tag",
    };
    SharedString::from(format!("ref:{prefix}:{name}"))
}

/// 一个 ref 叶子（分组树的跳转/展示元数据）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefLeaf {
    /// 树节点 id（稳定，用于选择/菜单/测试定位）。
    pub id: SharedString,
    /// ref 短名：`main`、`origin/main`、`v1.0`。
    pub name: String,
    /// 行内显示名（远程分支去掉 remote 前缀，仍保留完整 name 用于跳转/复制）。
    pub display: String,
    pub kind: RefKind,
    /// ref 直指对象（annotated tag 为 tag 对象）。
    pub target: Oid,
    /// 解析后的提交（annotated tag 为 peeled commit）。
    pub commit: Oid,
    /// 本地分支是否 HEAD 当前分支。
    pub is_head: bool,
    /// annotated tag（peeled 与 target 不同）。
    pub annotated: bool,
    /// 远程分支所属 remote。
    pub remote: Option<String>,
}

/// 一个 remote 下的远程分支分组。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteGroup {
    pub remote: String,
    pub leaves: Vec<RefLeaf>,
}

/// 分组后的 refs 树数据（纯数据，无 GPUI 依赖，便于单测与过滤基准）。
#[derive(Clone, Debug, Default)]
pub struct SidebarTreeData {
    pub local: Vec<RefLeaf>,
    pub remotes: Vec<RemoteGroup>,
    pub tags: Vec<RefLeaf>,
    pub local_count: usize,
    pub remote_count: usize,
    pub tag_count: usize,
}

impl SidebarTreeData {
    /// 按 本地分支 / 远程分支（按 remote 分组）/ 标签 分组。
    pub fn from_refs(refs: &[RefInfo]) -> Self {
        let mut local: Vec<RefLeaf> = Vec::new();
        let mut remotes: BTreeMap<String, Vec<RefLeaf>> = BTreeMap::new();
        let mut tags: Vec<RefLeaf> = Vec::new();

        for info in refs {
            let commit = info.peeled.unwrap_or(info.target);
            let annotated = info.kind == RefKind::Tag && info.peeled.is_some();
            match info.kind {
                RefKind::LocalBranch => local.push(RefLeaf {
                    id: leaf_id(RefKind::LocalBranch, &info.name),
                    name: info.name.clone(),
                    display: info.name.clone(),
                    kind: info.kind,
                    target: info.target,
                    commit,
                    is_head: info.is_head,
                    annotated,
                    remote: None,
                }),
                RefKind::RemoteBranch => {
                    let (remote, display) = match info.name.split_once('/') {
                        Some((remote, rest)) => (remote.to_string(), rest.to_string()),
                        None => ("(unknown)".to_string(), info.name.clone()),
                    };
                    remotes.entry(remote.clone()).or_default().push(RefLeaf {
                        id: leaf_id(RefKind::RemoteBranch, &info.name),
                        name: info.name.clone(),
                        display,
                        kind: info.kind,
                        target: info.target,
                        commit,
                        is_head: info.is_head,
                        annotated,
                        remote: Some(remote),
                    });
                }
                RefKind::Tag => tags.push(RefLeaf {
                    id: leaf_id(RefKind::Tag, &info.name),
                    name: info.name.clone(),
                    display: info.name.clone(),
                    kind: info.kind,
                    target: info.target,
                    commit,
                    is_head: info.is_head,
                    annotated,
                    remote: None,
                }),
            }
        }

        let by_name = |a: &RefLeaf, b: &RefLeaf| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        };
        local.sort_by(by_name);
        tags.sort_by(by_name);
        let remotes: Vec<RemoteGroup> = remotes
            .into_iter()
            .map(|(remote, mut leaves)| {
                leaves.sort_by(by_name);
                RemoteGroup { remote, leaves }
            })
            .collect();

        let local_count = local.len();
        let remote_count = remotes.iter().map(|group| group.leaves.len()).sum();
        let tag_count = tags.len();
        Self {
            local,
            remotes,
            tags,
            local_count,
            remote_count,
            tag_count,
        }
    }

    pub fn total(&self) -> usize {
        self.local_count + self.remote_count + self.tag_count
    }
}

/// 默认展开的分组：三个顶层分组展开，remote 子分组折叠。
pub fn default_expanded() -> HashSet<String> {
    [
        LOCAL_GROUP_ID.to_string(),
        REMOTES_GROUP_ID.to_string(),
        TAGS_GROUP_ID.to_string(),
    ]
    .into_iter()
    .collect()
}

/// 匹配过滤（大小写不敏感子串；空查询匹配全部）。
fn leaf_matches(leaf: &RefLeaf, query_lower: &str) -> bool {
    query_lower.is_empty() || leaf.name.to_lowercase().contains(query_lower)
}

/// 一次树构建结果：给 `TreeState` 的 items + 行渲染/菜单用的叶子索引。
struct TreeBuild {
    items: Vec<TreeItem>,
    leaves: HashMap<SharedString, RefLeaf>,
    group_counts: HashMap<SharedString, usize>,
    matched: usize,
    flat_count: usize,
}

impl TreeBuild {
    fn empty() -> Self {
        Self {
            items: Vec::new(),
            leaves: HashMap::new(),
            group_counts: HashMap::new(),
            matched: 0,
            flat_count: 0,
        }
    }
}

fn count_visible(item: &TreeItem) -> usize {
    1 + if item.is_expanded() {
        item.children.iter().map(count_visible).sum()
    } else {
        0
    }
}

/// 分组 + 过滤 + 展开状态 → `TreeItem` 森林。
fn build_tree(data: &SidebarTreeData, query: &str, expanded: &HashSet<String>) -> TreeBuild {
    let query_lower = query.trim().to_lowercase();
    let filtering = !query_lower.is_empty();
    let mut leaves = HashMap::new();
    let mut group_counts = HashMap::new();
    let mut items = Vec::new();
    let mut matched = 0usize;

    // 本地分支
    let local: Vec<RefLeaf> = data
        .local
        .iter()
        .filter(|leaf| leaf_matches(leaf, &query_lower))
        .cloned()
        .collect();
    if !filtering || !local.is_empty() {
        let count = local.len();
        group_counts.insert(SharedString::from(LOCAL_GROUP_ID), count);
        let mut group = TreeItem::new(
            SharedString::from(LOCAL_GROUP_ID),
            format!("本地分支 ({count})"),
        )
        .folder(true)
        .expanded(filtering || expanded.contains(LOCAL_GROUP_ID));
        for leaf in local {
            matched += 1;
            leaves.insert(leaf.id.clone(), leaf.clone());
            group = group.child(TreeItem::new(leaf.id.clone(), leaf.name.clone()));
        }
        items.push(group);
    }

    // 远程分支（按 remote 分组）
    let mut remote_groups: Vec<(String, Vec<RefLeaf>)> = Vec::new();
    let mut remote_total = 0usize;
    for group in &data.remotes {
        let matched_leaves: Vec<RefLeaf> = group
            .leaves
            .iter()
            .filter(|leaf| leaf_matches(leaf, &query_lower))
            .cloned()
            .collect();
        if !filtering || !matched_leaves.is_empty() {
            remote_total += matched_leaves.len();
            remote_groups.push((group.remote.clone(), matched_leaves));
        }
    }
    if !filtering || remote_total > 0 {
        group_counts.insert(SharedString::from(REMOTES_GROUP_ID), remote_total);
        let mut root = TreeItem::new(
            SharedString::from(REMOTES_GROUP_ID),
            format!("远程分支 ({remote_total})"),
        )
        .folder(true)
        .expanded((filtering && remote_total > 0) || expanded.contains(REMOTES_GROUP_ID));
        for (remote, group_leaves) in remote_groups {
            let rg_id = remote_group_id(&remote);
            group_counts.insert(rg_id.clone(), group_leaves.len());
            let mut remote_item =
                TreeItem::new(rg_id.clone(), format!("{remote} ({})", group_leaves.len()))
                    .folder(true)
                    .expanded(
                        (filtering && !group_leaves.is_empty())
                            || expanded.contains(rg_id.as_str()),
                    );
            for leaf in group_leaves {
                matched += 1;
                leaves.insert(leaf.id.clone(), leaf.clone());
                remote_item = remote_item.child(TreeItem::new(leaf.id.clone(), leaf.name.clone()));
            }
            root = root.child(remote_item);
        }
        items.push(root);
    }

    // 标签
    let tags: Vec<RefLeaf> = data
        .tags
        .iter()
        .filter(|leaf| leaf_matches(leaf, &query_lower))
        .cloned()
        .collect();
    if !filtering || !tags.is_empty() {
        let count = tags.len();
        group_counts.insert(SharedString::from(TAGS_GROUP_ID), count);
        let mut group = TreeItem::new(SharedString::from(TAGS_GROUP_ID), format!("标签 ({count})"))
            .folder(true)
            .expanded(filtering || expanded.contains(TAGS_GROUP_ID));
        for leaf in tags {
            matched += 1;
            leaves.insert(leaf.id.clone(), leaf.clone());
            group = group.child(TreeItem::new(leaf.id.clone(), leaf.name.clone()));
        }
        items.push(group);
    }

    let flat_count = items.iter().map(count_visible).sum();
    TreeBuild {
        items,
        leaves,
        group_counts,
        matched,
        flat_count,
    }
}

/// 行渲染/右键菜单读取的当前投影（主线程独占；Mutex 仅为共享所有权）。
#[derive(Default)]
struct SidebarShared {
    leaves: HashMap<SharedString, RefLeaf>,
    group_counts: HashMap<SharedString, usize>,
    query: String,
    matched: usize,
}

/// SidebarPanel 的真实内容（issue #17）。
pub struct SidebarView {
    session: Arc<CommitGraphSession>,
    tree: Entity<TreeState>,
    input: Entity<InputState>,
    shared: Arc<Mutex<SidebarShared>>,
    weak: WeakEntity<SidebarPanel>,
    data: Option<Arc<SidebarTreeData>>,
    loaded_refs: Option<Arc<Vec<RefInfo>>>,
    refs_seen: u64,
    loading: bool,
    error: Option<String>,
    query: String,
    expanded: HashSet<String>,
    matched: usize,
    flat_count: usize,
    status: SharedString,
    notice: Option<SharedString>,
    /// GitHub PR Hub（issue #66；分支行 PR 徽标）。
    pr: Option<Arc<PrHub>>,
    /// 所属 DockArea（PR 徽标点击切换 PR 标签页）。
    area: Option<WeakEntity<DockArea>>,
    /// PR 快照已观测 revision（泵去重）。
    pr_seen: u64,
    /// 当前分支 → 关联 PR（按 open/draft > merged > closed 排序）。
    branch_prs: Arc<HashMap<String, Vec<PullRequest>>>,
    current_branch: Option<String>,
    _tree_subscription: Subscription,
    _input_subscription: Subscription,
    bench: Option<SidebarBenchState>,
}

impl SidebarView {
    /// 构建 Sidebar（由 `SidebarPanel::with_entry` 调用）。
    pub(crate) fn new(
        session: Arc<CommitGraphSession>,
        window: &mut Window,
        cx: &mut Context<SidebarPanel>,
    ) -> Self {
        let shared = Arc::new(Mutex::new(SidebarShared::default()));
        let tree = cx.new(|cx| TreeState::new(cx));
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("过滤分支 / 远程 / 标签…"));
        let weak = cx.weak_entity();

        let tree_subscription = cx.subscribe_in(
            &tree,
            window,
            |this, _tree, event: &TreeEvent, _window, cx| {
                if let Some(view) = this.sidebar_view_mut() {
                    view.on_tree_event(event);
                    cx.notify();
                }
            },
        );
        let input_subscription = cx.subscribe_in(
            &input,
            window,
            move |this, state, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = state.read(cx).value().to_string();
                    if let Some(view) = this.sidebar_view_mut() {
                        view.set_filter(query, cx);
                    }
                }
            },
        );

        let mut view = Self {
            pr: session.pr_hub(),
            session,
            tree,
            input,
            shared,
            weak,
            data: None,
            loaded_refs: None,
            refs_seen: u64::MAX,
            loading: false,
            error: None,
            query: String::new(),
            expanded: default_expanded(),
            matched: 0,
            flat_count: 0,
            status: SharedString::from("正在加载 refs…"),
            notice: None,
            area: None,
            pr_seen: 0,
            branch_prs: Arc::new(HashMap::new()),
            current_branch: None,
            _tree_subscription: tree_subscription,
            _input_subscription: input_subscription,
            bench: None,
        };
        if let Some(hub) = view.pr.clone() {
            let snapshot = hub.snapshot();
            view.pr_seen = snapshot.revision;
            view.branch_prs = Arc::clone(&snapshot.branch_prs);
            view.current_branch = snapshot.current_branch.clone();
        }
        view.session.refresh_refs();
        view.poll_refs(cx);
        if cx.has_global::<SidebarBenchRun>() {
            view.bench = Some(SidebarBenchState::new());
            let weak_panel = cx.weak_entity();
            window.on_next_frame(move |window, cx| sidebar_bench_tick(weak_panel, window, cx));
        }
        spawn_refs_pump(cx);
        view
    }

    pub fn session(&self) -> &Arc<CommitGraphSession> {
        &self.session
    }

    /// 关联所属 DockArea（PR 徽标点击时切换到 PR 面板标签）。
    pub fn set_area(&mut self, area: Option<WeakEntity<DockArea>>) {
        self.area = area;
    }

    /// 虚拟树状态实体（测试/bench 驱动用）。
    pub fn tree_state(&self) -> &Entity<TreeState> {
        &self.tree
    }

    /// 过滤输入框实体（测试驱动用）。
    pub fn input(&self) -> &Entity<InputState> {
        &self.input
    }

    pub fn status(&self) -> &SharedString {
        &self.status
    }

    pub fn notice(&self) -> Option<&SharedString> {
        self.notice.as_ref()
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn matched(&self) -> usize {
        self.matched
    }

    pub fn flat_count(&self) -> usize {
        self.flat_count
    }

    pub fn data(&self) -> Option<&Arc<SidebarTreeData>> {
        self.data.as_ref()
    }

    pub fn is_expanded(&self, id: &str) -> bool {
        self.expanded.contains(id)
    }

    /// 当前可见行（展平后的 `TreeState` entries；测试与 bench 断言用）。
    pub fn visible_entries(&self, cx: &App) -> Vec<(String, SharedString, usize, bool)> {
        let tree = self.tree.read(cx);
        let mut out = Vec::new();
        let mut ix = 0usize;
        while let Some(entry) = tree.entry(ix) {
            out.push((
                entry.item().id.to_string(),
                entry.item().label.clone(),
                entry.depth(),
                entry.is_expanded(),
            ));
            ix += 1;
        }
        out
    }

    /// 当前已加载的 refs 数（未加载完成时为 0）。
    pub fn loaded_refs_count(&self) -> usize {
        self.data.as_ref().map(|data| data.total()).unwrap_or(0)
    }

    /// 当前分支关联的 PR 列表（测试/状态栏用）。
    pub fn branch_prs(&self) -> &[PullRequest] {
        self.current_branch
            .as_deref()
            .and_then(|branch| self.branch_prs.get(branch))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// 轮询 GitHub PR Hub 快照（分支徽标）；有变化返回 true。
    pub fn poll_pr(&mut self, cx: &mut Context<SidebarPanel>) -> bool {
        let Some(hub) = self.pr.as_ref() else {
            return false;
        };
        let snapshot = hub.snapshot();
        if snapshot.revision == self.pr_seen {
            return false;
        }
        self.pr_seen = snapshot.revision;
        self.branch_prs = Arc::clone(&snapshot.branch_prs);
        self.current_branch = snapshot.current_branch.clone();
        self.refresh_status();
        cx.notify();
        true
    }

    fn pr_busy(&self) -> bool {
        self.pr.as_ref().is_some_and(|hub| hub.snapshot().is_busy())
    }

    /// 消费会话 refs hub 的最新快照；有变化返回 true。
    /// 泵、测试与手动刷新共用入口。
    pub fn poll_refs(&mut self, cx: &mut Context<SidebarPanel>) -> bool {
        let snapshot = self.session.refs_snapshot();
        if snapshot.revision == self.refs_seen {
            return self.poll_pr(cx);
        }
        self.refs_seen = snapshot.revision;
        self.loading = snapshot.loading;
        self.error = snapshot.error.clone();
        let refs_changed = match &snapshot.refs {
            Some(refs) => {
                let same = self
                    .loaded_refs
                    .as_ref()
                    .is_some_and(|old| Arc::ptr_eq(old, refs));
                if !same {
                    self.loaded_refs = Some(Arc::clone(refs));
                    true
                } else {
                    false
                }
            }
            None => false,
        };
        if refs_changed {
            self.data = snapshot
                .refs
                .as_ref()
                .map(|refs| Arc::new(SidebarTreeData::from_refs(refs)));
            self.rebuild_tree(cx);
        }
        self.refresh_status();
        cx.notify();
        let _ = self.poll_pr(cx);
        true
    }

    /// 手动刷新 refs（按钮 / 切标签 / watcher 钩子统一入口）。
    pub fn refresh_refs(&mut self, cx: &mut Context<SidebarPanel>) {
        let started = self.session.refresh_refs();
        self.notice = Some(SharedString::from(if started {
            "刷新 refs…"
        } else {
            "refs 刷新进行中…"
        }));
        self.poll_refs(cx);
        self.refresh_status();
        cx.notify();
    }

    /// 设置过滤查询并重建虚拟树（输入框 Change 回调 / 测试入口）。
    pub fn set_filter(&mut self, query: impl Into<String>, cx: &mut Context<SidebarPanel>) {
        let query = query.into().trim().to_string();
        if self.query == query {
            return;
        }
        self.query = query;
        self.rebuild_tree(cx);
        self.refresh_status();
        cx.notify();
    }

    /// 设置状态栏提示（复制名称 / 跳转反馈）。
    pub fn set_notice(&mut self, message: impl Into<SharedString>, cx: &mut Context<SidebarPanel>) {
        self.notice = Some(message.into());
        self.refresh_status();
        cx.notify();
    }

    /// 展开 / 折叠指定分组（测试与 bench 入口）。
    pub fn toggle_group(&mut self, id: &str, cx: &mut Context<SidebarPanel>) {
        if !self.expanded.remove(id) {
            self.expanded.insert(id.to_string());
        }
        self.rebuild_tree(cx);
        cx.notify();
    }

    /// 展开所有分组（bench / 测试用）。
    pub fn expand_all(&mut self, cx: &mut Context<SidebarPanel>) {
        self.expanded.insert(LOCAL_GROUP_ID.to_string());
        self.expanded.insert(REMOTES_GROUP_ID.to_string());
        self.expanded.insert(TAGS_GROUP_ID.to_string());
        if let Some(data) = &self.data {
            for group in &data.remotes {
                self.expanded
                    .insert(remote_group_id(&group.remote).to_string());
            }
        }
        self.rebuild_tree(cx);
        cx.notify();
    }

    /// 折叠所有分组（测试用）。
    pub fn collapse_all(&mut self, cx: &mut Context<SidebarPanel>) {
        self.expanded.clear();
        self.rebuild_tree(cx);
        cx.notify();
    }

    /// 点击/右键跳转：发布到 Commit Graph 跳转桥（复用 #18 跳转），并选中该行。
    pub fn jump_to_leaf(&mut self, leaf: &RefLeaf, cx: &mut Context<SidebarPanel>) {
        self.session
            .request_jump(leaf.name.clone(), leaf.kind, leaf.commit);
        let kind = match leaf.kind {
            RefKind::LocalBranch => "本地分支",
            RefKind::RemoteBranch => "远程分支",
            RefKind::Tag => "标签",
        };
        let detail = if leaf.annotated {
            format!(
                "{kind} {}{} → {}",
                leaf.name,
                if leaf.target == leaf.commit {
                    String::new()
                } else {
                    format!("（annotated {}）", leaf.target.hex_prefix(7))
                },
                leaf.commit.hex_prefix(7),
            )
        } else {
            format!("{kind} {} → {}", leaf.name, leaf.commit.hex_prefix(7))
        };
        self.notice = Some(SharedString::from(format!("已跳转 {detail}")));
        let id = leaf.id.clone();
        self.tree.update(cx, |tree, cx| {
            if let Some(ix) = tree.index_of(&id) {
                tree.set_selected_index(Some(ix), cx);
            }
        });
        self.refresh_status();
        cx.notify();
    }

    fn focus_tree(&mut self, window: &mut Window, cx: &mut Context<SidebarPanel>) {
        self.tree.update(cx, |tree, cx| tree.focus(window, cx));
    }

    fn on_tree_event(&mut self, event: &TreeEvent) {
        match event {
            TreeEvent::Expanded(id) => {
                self.expanded.insert(id.to_string());
            }
            TreeEvent::Collapsed(id) => {
                self.expanded.remove(id.as_ref());
            }
        }
    }

    fn refresh_status(&mut self) {
        let status = if let Some(data) = &self.data {
            let mut status = format!(
                "本地 {} · 远程 {} · 标签 {} · 显示 {} / {}{}{}",
                data.local_count,
                data.remote_count,
                data.tag_count,
                self.matched,
                data.total(),
                if self.query.is_empty() {
                    ""
                } else {
                    " · 过滤中"
                },
                if self.loading { " · 刷新中…" } else { "" },
            );
            if let Some(error) = &self.error {
                status.push_str(" · 刷新失败：");
                status.push_str(error);
            }
            if let Some(notice) = &self.notice {
                status.push_str(" · ");
                status.push_str(notice.as_ref());
            }
            if let Some(branch) = &self.current_branch
                && let Some(prs) = self.branch_prs.get(branch)
                && let Some(pr) = prs.first()
            {
                status.push_str(&format!(
                    " · 分支 PR #{}{}",
                    pr.number,
                    if prs.len() > 1 {
                        format!(" (+{})", prs.len() - 1)
                    } else {
                        String::new()
                    }
                ));
            }
            status
        } else if let Some(error) = &self.error {
            format!("refs 加载失败：{error}")
        } else if self.loading {
            "正在加载 refs…".to_string()
        } else {
            "没有 refs".to_string()
        };
        self.status = SharedString::from(status);
    }

    fn rebuild_tree(&mut self, cx: &mut Context<SidebarPanel>) {
        let build = match &self.data {
            Some(data) => build_tree(data, &self.query, &self.expanded),
            None => TreeBuild::empty(),
        };
        let TreeBuild {
            items,
            leaves,
            group_counts,
            matched,
            flat_count,
        } = build;
        let old_selected = self
            .tree
            .read(cx)
            .selected_entry()
            .map(|entry| entry.item().id.clone());
        let tree = self.tree.clone();
        tree.update(cx, |tree, cx| {
            tree.set_items(items, cx);
            if let Some(id) = old_selected
                && let Some(ix) = tree.index_of(&id)
            {
                tree.set_selected_index(Some(ix), cx);
            }
        });
        {
            let mut shared = self.shared.lock().expect("sidebar shared mutex");
            shared.leaves = leaves;
            shared.group_counts = group_counts;
            shared.query = self.query.clone();
            shared.matched = matched;
        }
        self.matched = matched;
        self.flat_count = flat_count;
    }

    /// 渲染面板内容：过滤输入 + 手动刷新 + 状态栏 + 虚拟 Tree。
    pub fn render(&mut self, cx: &mut Context<SidebarPanel>) -> gpui_kit::Div {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let status = self.status.clone();
        let shared_row = Arc::clone(&self.shared);
        let weak_row = self.weak.clone();
        let shared_menu = Arc::clone(&self.shared);
        let weak_menu = self.weak.clone();
        let branch_prs = Arc::clone(&self.branch_prs);
        let pr_hub = self.pr.clone();
        let pr_area = self.area.clone();

        let tree_element = tree(&self.tree, move |_ix, entry, _selected, _window, cx| {
            let id = entry.item().id.clone();
            let (leaf, query) = {
                let shared = shared_row.lock().expect("sidebar shared mutex");
                (shared.leaves.get(&id).cloned(), shared.query.clone())
            };
            let row_height = px(SIDEBAR_ROW_HEIGHT);
            let depth_pad = px(8.0 + 12.0 * entry.depth() as f32);

            let Some(leaf) = leaf else {
                // 分组行：展开箭头 + 名称 + 计数。
                let arrow = if entry.is_expanded() { "▾" } else { "▸" };
                let label_text = entry.item().label.clone();
                let label = Label::new(label_text.clone())
                    .text_size(px(11.0))
                    .text_color(muted);
                let row = h_flex()
                    .h(row_height)
                    .w_full()
                    .items_center()
                    .gap_1()
                    .pl(depth_pad)
                    .pr_2()
                    .child(
                        div()
                            .w(px(12.0))
                            .flex_none()
                            .text_size(px(11.0))
                            .text_color(muted)
                            .child(SharedString::from(arrow)),
                    )
                    .child(div().flex_1().min_w_0().overflow_hidden().child(label));
                return ListItem::new(ElementId::Name(id))
                    .h(row_height)
                    .px_0()
                    .py_0()
                    .accessibility_label(label_text)
                    .child(row);
            };

            let color = match leaf.kind {
                RefKind::LocalBranch => {
                    if leaf.is_head {
                        rgb(0x4c8bf5)
                    } else {
                        rgb(0x2fbf71)
                    }
                }
                RefKind::RemoteBranch => rgb(0x9a6ee8),
                RefKind::Tag => rgb(0xe5b445),
            };
            let mut name_label = Label::new(SharedString::from(leaf.display.clone()))
                .text_size(px(12.0))
                .text_color(cx.theme().foreground);
            if !query.is_empty() {
                name_label = name_label.highlights(query);
            }
            let mut row = h_flex()
                .h(row_height)
                .w_full()
                .items_center()
                .gap_1()
                .pl(depth_pad)
                .pr_2()
                .child(
                    div()
                        .w(px(6.0))
                        .h(px(6.0))
                        .flex_none()
                        .rounded_full()
                        .bg(color),
                )
                .child(div().flex_1().min_w_0().overflow_hidden().child(name_label));
            if leaf.is_head {
                row = row.child(
                    div()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .bg(color.opacity(0.2))
                        .text_color(color)
                        .text_size(px(10.0))
                        .child("HEAD"),
                );
            }
            if leaf.kind == RefKind::Tag && leaf.annotated {
                row = row.child(
                    div()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .bg(color.opacity(0.15))
                        .text_color(color)
                        .text_size(px(10.0))
                        .child(SharedString::from(format!(
                            "→ {}",
                            leaf.commit.hex_prefix(7)
                        ))),
                );
            }
            if leaf.kind == RefKind::LocalBranch
                && let Some(prs) = branch_prs.get(&leaf.name)
            {
                for pr in prs.iter().take(3) {
                    let state = pr_display_state(pr);
                    let badge_color: gpui_kit::Hsla = rgb(state.color_u32()).into();
                    let number = pr.number;
                    let hub = pr_hub.clone();
                    let area = pr_area.clone();
                    let weak_badge = weak_row.clone();
                    row = row.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "pr-badge-sidebar-{}-{number}",
                                leaf.name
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
                                if let Some(panel) = weak_badge.upgrade() {
                                    panel.update(cx, |_panel, cx| cx.notify());
                                }
                            })
                            .child(SharedString::from(format!("{}{number}", state.icon()))),
                    );
                }
            }

            let click_leaf = leaf.clone();
            let weak = weak_row.clone();
            let accessibility = leaf.name.clone();
            ListItem::new(ElementId::Name(id))
                .h(row_height)
                .px_0()
                .py_0()
                .accessibility_label(accessibility)
                .child(row)
                .on_click(move |_event, window, cx| {
                    if let Some(panel) = weak.upgrade() {
                        panel.update(cx, |panel, cx| {
                            if let Some(view) = panel.sidebar_view_mut() {
                                view.jump_to_leaf(&click_leaf, cx);
                                view.focus_tree(window, cx);
                            }
                        });
                    }
                })
        })
        .context_menu(move |_ix, entry, menu, _window, _cx| {
            let id = entry.item().id.clone();
            let leaf = {
                let shared = shared_menu.lock().expect("sidebar shared mutex");
                shared.leaves.get(&id).cloned()
            };
            let Some(leaf) = leaf else {
                // 分组行无菜单（返回空菜单，库不打开，不抢焦点）。
                return menu;
            };
            let jump_leaf = leaf.clone();
            let jump_weak = weak_menu.clone();
            let copy_name = leaf.name.clone();
            let copy_message = copy_name.clone();
            let copy_weak = weak_menu.clone();
            menu.item(
                PopupMenuItem::new("在 Commit Graph 跳转").on_click(move |_, _, cx| {
                    if let Some(panel) = jump_weak.upgrade() {
                        panel.update(cx, |panel, cx| {
                            if let Some(view) = panel.sidebar_view_mut() {
                                view.jump_to_leaf(&jump_leaf, cx);
                            }
                        });
                    }
                }),
            )
            .item(PopupMenuItem::new("复制名称").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy_name.clone()));
                if let Some(panel) = copy_weak.upgrade() {
                    panel.update(cx, |panel, cx| {
                        if let Some(view) = panel.sidebar_view_mut() {
                            view.set_notice(format!("已复制名称：{copy_message}"), cx);
                        }
                    });
                }
            }))
            .separator()
            .item(PopupMenuItem::new("Checkout（Phase 2 占位）").disabled(true))
            .item(PopupMenuItem::new("Merge（Phase 2 占位）").disabled(true))
            .item(PopupMenuItem::new("Rebase（Phase 2 占位）").disabled(true))
            .item(PopupMenuItem::new("Delete（Phase 2 占位）").disabled(true))
        });

        v_flex()
            .size_full()
            .text_color(theme.foreground)
            .child(
                h_flex()
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .items_center()
                    .border_b_1()
                    .border_color(border)
                    .child(div().flex_1().min_w_0().child(Input::new(&self.input)))
                    .child(
                        div()
                            .id("sidebar-refresh")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(border)
                            .text_size(px(11.0))
                            .text_color(muted)
                            .hover(|el| el.bg(rgb(0x1f2937)).text_color(theme.foreground))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                if let Some(view) = this.sidebar_view_mut() {
                                    view.refresh_refs(cx);
                                }
                            }))
                            .child("刷新"),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .px_2()
                    .py_0p5()
                    .border_b_1()
                    .border_color(border)
                    .text_size(px(11.0))
                    .text_color(muted)
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(status),
            )
            .child(div().flex_1().min_h_0().min_w_0().child(tree_element))
    }
}

/// refs 泵：轮询会话 refs hub，有变化则重绘（面板释放即退出）。
fn spawn_refs_pump(cx: &mut Context<SidebarPanel>) {
    cx.spawn(async move |this, cx| {
        loop {
            let result = this.update(cx, |this, cx| {
                let Some(view) = this.sidebar_view_mut() else {
                    return false;
                };
                view.poll_refs(cx);
                view.loading || view.pr_busy()
            });
            let loading = match result {
                Ok(loading) => loading,
                Err(_) => return,
            };
            let interval = if loading {
                REFS_POLL_LOADING
            } else {
                REFS_POLL_IDLE
            };
            cx.background_executor().timer(interval).await;
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// bench（issue #17 大数据量虚拟滚动 / 过滤实测；`ui-workbench --sidebar-bench`）
// ---------------------------------------------------------------------------

/// bench 全局配置（main.rs 解析 CLI 后设置；SidebarView 构建时读取）。
pub struct SidebarBenchRun {
    /// 过滤响应实测查询串。
    pub filter_query: String,
}

impl gpui_kit::Global for SidebarBenchRun {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SidebarBenchPhase {
    WaitRefs,
    Scroll,
    Filter,
    ClearFilter,
    Done,
}

struct SidebarBenchState {
    phase: SidebarBenchPhase,
    started: Instant,
    frames: Vec<(Instant, f64)>,
    refs_loaded_ms: Option<f64>,
    refs_total: usize,
    visible_rows: usize,
    scroll_start_frame: usize,
    scroll_frames: usize,
    scroll_distance_px: f64,
    filter_query: String,
    filter_ms: Option<f64>,
    filter_matched: Option<usize>,
    clear_filter_ms: Option<f64>,
    done_at: Option<Instant>,
}

impl SidebarBenchState {
    fn new() -> Self {
        Self {
            phase: SidebarBenchPhase::WaitRefs,
            started: Instant::now(),
            frames: Vec::new(),
            refs_loaded_ms: None,
            refs_total: 0,
            visible_rows: 0,
            scroll_start_frame: 0,
            scroll_frames: 0,
            scroll_distance_px: 0.0,
            filter_query: String::new(),
            filter_ms: None,
            filter_matched: None,
            clear_filter_ms: None,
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

    fn print_report(&self) {
        println!("SIDEBARBENCH refs_total={}", self.refs_total);
        if let Some(ms) = self.refs_loaded_ms {
            println!("SIDEBARBENCH refs_load_ms={ms:.1}");
        }
        println!("SIDEBARBENCH visible_rows={}", self.visible_rows);
        let deltas = self.scroll_deltas();
        println!(
            "SIDEBARBENCH scroll_frames={} distance_px={:.0}",
            deltas.len(),
            self.scroll_distance_px
        );
        if let Some(p99) = self.percentile_of_scroll(0.99) {
            let p50 = self.percentile_of_scroll(0.50).unwrap_or(0.0);
            println!("SIDEBARBENCH scroll_frame_p50_ms={p50:.2}");
            println!("SIDEBARBENCH scroll_frame_p99_ms={p99:.2}");
            println!("SIDEBARBENCH scroll_fps_median_est={:.1}", 1000.0 / p50);
        }
        if let Some(ms) = self.filter_ms {
            println!("SIDEBARBENCH filter_query={}", self.filter_query);
            println!("SIDEBARBENCH filter_ms={ms:.2}");
            println!(
                "SIDEBARBENCH filter_matched={}",
                self.filter_matched.unwrap_or(0)
            );
        }
        if let Some(ms) = self.clear_filter_ms {
            println!("SIDEBARBENCH clear_filter_ms={ms:.2}");
        }
        println!("SIDEBARBENCH done");
    }
}

/// bench 每帧节拍：等 refs 加载 → 展开全部分组 → 脚本化滚动测帧间隔 →
/// 过滤查询计时 → 清空过滤计时 → 打印报告并保留 2.5s 后关窗。
fn sidebar_bench_tick(panel: WeakEntity<SidebarPanel>, window: &mut Window, cx: &mut App) {
    let now = Instant::now();
    let _ = panel.update(cx, |this, _cx| {
        if let Some(view) = this.sidebar_view_mut()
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
            this.sidebar_view()
                .and_then(|view| view.bench.as_ref())
                .map(|bench| bench.phase)
        })
        .unwrap_or(None)
        .unwrap_or(SidebarBenchPhase::Done);

    match phase {
        SidebarBenchPhase::WaitRefs => {
            let ready = panel
                .read_with(cx, |this, _| {
                    this.sidebar_view().and_then(|view| {
                        view.data.as_ref().map(|data| (data.total(), view.loading))
                    })
                })
                .unwrap_or(None);
            if let Some((total, loading)) = ready
                && !loading
                && total > 0
            {
                let _ = panel.update(cx, |this, cx| {
                    if let Some(view) = this.sidebar_view_mut() {
                        let elapsed = view
                            .bench
                            .as_ref()
                            .map(|bench| bench.started.elapsed().as_secs_f64() * 1000.0)
                            .unwrap_or(0.0);
                        if let Some(bench) = view.bench.as_mut() {
                            bench.refs_total = total;
                            bench.refs_loaded_ms = Some(elapsed);
                        }
                        view.expand_all(cx);
                        let rows = view.flat_count();
                        if let Some(bench) = view.bench.as_mut() {
                            bench.visible_rows = rows;
                            bench.phase = SidebarBenchPhase::Scroll;
                            bench.scroll_start_frame = bench.frames.len().saturating_sub(1);
                        }
                    }
                });
            }
        }
        SidebarBenchPhase::Scroll => {
            let scrolled = panel
                .read_with(cx, |this, cx| {
                    this.sidebar_view().map(|view| {
                        let tree = view.tree.read(cx);
                        let handle = tree.scroll_handle().0.borrow().base_handle.clone();
                        (
                            f32::from(handle.max_offset().y),
                            f32::from(handle.offset().y),
                        )
                    })
                })
                .unwrap_or(None);
            if let Some((max_y, _)) = scrolled {
                let mut done = false;
                let _ = panel.update(cx, |this, cx| {
                    let Some(view) = this.sidebar_view_mut() else {
                        return;
                    };
                    let handle = view
                        .tree
                        .read(cx)
                        .scroll_handle()
                        .0
                        .borrow()
                        .base_handle
                        .clone();
                    let current = f32::from(handle.offset().y);
                    let target = (current.abs() + 240.0).min(max_y.max(0.0));
                    handle.set_offset(gpui_kit::point(px(0.0), px(-target)));
                    if let Some(bench) = view.bench.as_mut() {
                        if bench.scroll_frames == 0 {
                            bench.scroll_start_frame = bench.frames.len().saturating_sub(1);
                        }
                        bench.scroll_frames += 1;
                        bench.scroll_distance_px = target as f64;
                        done = target >= max_y - 0.5 || bench.scroll_frames > 200;
                    }
                    view.tree.update(cx, |_, cx| cx.notify());
                    cx.notify();
                });
                if done {
                    let _ = panel.update(cx, |this, cx| {
                        if let Some(view) = this.sidebar_view_mut() {
                            let filter_query = cx
                                .try_global::<SidebarBenchRun>()
                                .map(|run| run.filter_query.clone())
                                .unwrap_or_else(|| "branch-001".to_string());
                            let started = Instant::now();
                            view.set_filter(filter_query.clone(), cx);
                            let ms = started.elapsed().as_secs_f64() * 1000.0;
                            let matched = view.matched();
                            if let Some(bench) = view.bench.as_mut() {
                                bench.filter_query = filter_query;
                                bench.filter_ms = Some(ms);
                                bench.filter_matched = Some(matched);
                                bench.phase = SidebarBenchPhase::Filter;
                            }
                        }
                    });
                }
            }
        }
        SidebarBenchPhase::Filter => {
            // 过滤后的树已渲染一帧 → 清空过滤并计时（同步含 rebuild）。
            let _ = panel.update(cx, |this, cx| {
                let Some(view) = this.sidebar_view_mut() else {
                    return;
                };
                let started = Instant::now();
                view.set_filter(String::new(), cx);
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                if let Some(bench) = view.bench.as_mut() {
                    bench.clear_filter_ms = Some(ms);
                    bench.phase = SidebarBenchPhase::ClearFilter;
                }
            });
        }
        SidebarBenchPhase::ClearFilter => {
            let _ = panel.update(cx, |this, _cx| {
                let Some(view) = this.sidebar_view_mut() else {
                    return;
                };
                if let Some(bench) = view.bench.as_mut()
                    && bench.phase == SidebarBenchPhase::ClearFilter
                {
                    bench.phase = SidebarBenchPhase::Done;
                    bench.print_report();
                    bench.done_at = Some(Instant::now());
                }
            });
        }
        SidebarBenchPhase::Done => {}
    }

    let mut keep_ticking = false;
    let _ = panel.update(cx, |this, _cx| {
        let Some(view) = this.sidebar_view_mut() else {
            return;
        };
        let Some(bench) = view.bench.as_mut() else {
            return;
        };
        match bench.done_at {
            Some(done_at) if done_at.elapsed() > Duration::from_millis(2500) => {
                window.remove_window();
            }
            Some(_) => keep_ticking = true,
            None => keep_ticking = true,
        }
    });
    if keep_ticking {
        window.on_next_frame(move |window, cx| sidebar_bench_tick(panel, window, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid_of(i: usize) -> Oid {
        Oid::from_hex(&format!("{:040x}", i)).expect("hex oid")
    }

    fn ref_info(
        name: &str,
        kind: RefKind,
        is_head: bool,
        target: usize,
        peeled: Option<usize>,
    ) -> RefInfo {
        RefInfo {
            name: name.to_string(),
            kind,
            target: oid_of(target),
            peeled: peeled.map(oid_of),
            is_head,
        }
    }

    fn sample_refs() -> Vec<RefInfo> {
        vec![
            ref_info("main", RefKind::LocalBranch, true, 7, None),
            ref_info("feature/sidebar", RefKind::LocalBranch, false, 7, None),
            ref_info("origin/main", RefKind::RemoteBranch, false, 7, None),
            ref_info(
                "origin/feature/sidebar",
                RefKind::RemoteBranch,
                false,
                7,
                None,
            ),
            ref_info("upstream/main", RefKind::RemoteBranch, false, 7, None),
            ref_info("v0.1.0", RefKind::Tag, false, 7, None),
            ref_info("v1.0.0", RefKind::Tag, false, 100, Some(9)),
        ]
    }

    #[test]
    fn groups_refs_by_kind_and_remote_and_peels_annotated_tag() {
        let data = SidebarTreeData::from_refs(&sample_refs());
        assert_eq!(data.local_count, 2);
        assert_eq!(data.remote_count, 3);
        assert_eq!(data.tag_count, 2);
        assert_eq!(data.total(), 7);
        // 本地分支按名字排序，HEAD 标记保留。
        assert_eq!(data.local[0].name, "feature/sidebar");
        assert!(!data.local[0].is_head);
        assert_eq!(data.local[1].name, "main");
        assert!(data.local[1].is_head);
        // 远程按 remote 分组（BTreeMap 序）。
        let remotes: Vec<&str> = data.remotes.iter().map(|g| g.remote.as_str()).collect();
        assert_eq!(remotes, vec!["origin", "upstream"]);
        assert_eq!(data.remotes[0].leaves.len(), 2);
        assert_eq!(data.remotes[0].leaves[0].name, "origin/feature/sidebar");
        assert_eq!(data.remotes[0].leaves[0].display, "feature/sidebar");
        assert_eq!(data.remotes[1].leaves[0].display, "main");
        // annotated tag 用 peeled commit 跳转，轻量 tag 用 target。
        let annotated = data.tags.iter().find(|t| t.name == "v1.0.0").unwrap();
        assert!(annotated.annotated);
        assert_eq!(annotated.target, oid_of(100));
        assert_eq!(annotated.commit, oid_of(9));
        let lightweight = data.tags.iter().find(|t| t.name == "v0.1.0").unwrap();
        assert!(!lightweight.annotated);
        assert_eq!(lightweight.commit, oid_of(7));
    }

    #[test]
    fn annotated_tag_uses_peeled_commit_not_tag_object() {
        let refs = vec![RefInfo {
            name: "v2.0.0".into(),
            kind: RefKind::Tag,
            target: oid_of(100),
            peeled: Some(oid_of(55)),
            is_head: false,
        }];
        let data = SidebarTreeData::from_refs(&refs);
        let tag = &data.tags[0];
        assert_eq!(tag.target, oid_of(100));
        assert_eq!(tag.commit, oid_of(55));
        assert!(tag.annotated);
    }

    #[test]
    fn filter_is_case_insensitive_and_keeps_matching_groups_expanded() {
        let data = SidebarTreeData::from_refs(&sample_refs());
        let build = build_tree(&data, "FEATURE", &default_expanded());
        assert_eq!(build.matched, 2, "本地 + 远程各一条 feature 命中");
        assert_eq!(build.items.len(), 2, "只保留本地分支与远程分支分组");
        assert!(!build.leaves.is_empty());
        assert!(
            build
                .leaves
                .contains_key(&leaf_id(RefKind::LocalBranch, "feature/sidebar"))
        );
        assert!(
            build
                .leaves
                .contains_key(&leaf_id(RefKind::RemoteBranch, "origin/feature/sidebar"))
        );
        // 过滤时命中分组强制展开（远程根 + origin 子分组）。
        assert!(build.items[0].is_expanded());
        assert!(build.items[1].is_expanded());
        assert!(build.items[1].children[0].is_expanded());

        // 匹配 remote 名前缀也能命中其下分支。
        let build = build_tree(&data, "upstream", &default_expanded());
        assert_eq!(build.matched, 1);
        assert!(
            build
                .leaves
                .contains_key(&leaf_id(RefKind::RemoteBranch, "upstream/main"))
        );

        // 无命中：无分组。
        let build = build_tree(&data, "zzz-not-found", &default_expanded());
        assert_eq!(build.matched, 0);
        assert!(build.items.is_empty());
    }

    #[test]
    fn empty_query_includes_all_and_respects_expand_state() {
        let data = SidebarTreeData::from_refs(&sample_refs());
        let mut expanded = default_expanded();
        // 本地/标签默认展开，remote 子分组默认折叠。
        assert!(expanded.contains(LOCAL_GROUP_ID));
        assert!(expanded.contains(REMOTES_GROUP_ID));
        assert!(expanded.contains(TAGS_GROUP_ID));
        assert!(!expanded.contains(remote_group_id("origin").as_str()));
        let build = build_tree(&data, "", &expanded);
        assert_eq!(build.matched, 7);
        assert_eq!(build.items.len(), 3);
        // 可见行：本地 1+2 + 远程 1+2 个子分组 + 标签 1+2 = 9。
        assert_eq!(build.flat_count, 9);

        expanded.insert(remote_group_id("origin").to_string());
        let build = build_tree(&data, "", &expanded);
        // origin 子分组展开后可见其 2 个远程分支叶子：9 + 2 = 11。
        assert_eq!(build.flat_count, 11);

        expanded.remove(REMOTES_GROUP_ID);
        let build = build_tree(&data, "", &expanded);
        // remote 子分组折叠（即使 expanded 里留着 origin，因为父级折叠不可见）。
        assert_eq!(build.flat_count, 7);
    }

    #[test]
    fn large_refs_grouping_and_filter_stay_fast() {
        // 5,000 refs：2,500 本地分支 + 1,500 远程分支（3 个 remote）+ 1,000 标签。
        let mut refs = Vec::with_capacity(5_000);
        for i in 0..2_500 {
            refs.push(ref_info(
                &format!("branch-{i:04}"),
                RefKind::LocalBranch,
                i == 0,
                1,
                None,
            ));
        }
        for i in 0..1_500 {
            let remote = ["origin", "upstream", "fork"][i % 3];
            refs.push(ref_info(
                &format!("{remote}/feature-{i:04}"),
                RefKind::RemoteBranch,
                false,
                1,
                None,
            ));
        }
        for i in 0..1_000 {
            refs.push(ref_info(
                &format!("v1.0.{i:04}"),
                RefKind::Tag,
                false,
                1,
                None,
            ));
        }
        let started = Instant::now();
        let data = SidebarTreeData::from_refs(&refs);
        let grouped_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(data.total(), 5_000);
        assert_eq!(data.remotes.len(), 3);

        let started = Instant::now();
        let build = build_tree(&data, "branch-125", &default_expanded());
        let filter_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(build.matched, 10, "branch-1250..branch-1259 共 10 条");
        assert!(filter_ms < 200.0, "过滤应快速完成，实测 {filter_ms:.2}ms");
        println!(
            "SIDEBAR_MODEL refs=5000 group_ms={grouped_ms:.2} filter_ms={filter_ms:.2} matched={}",
            build.matched
        );
    }
}
