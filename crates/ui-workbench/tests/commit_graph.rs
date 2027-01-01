//! Commit Graph 集成测试（issue #18 验收）：
//! - 泳道模型增量同步 / 窗口淘汰裁剪 / 流重启重放（纯模型，无 GPUI）；
//! - hash 前缀 / 分支名（分支头）查找与跳转（GPUI 面板，合成流喂入）；
//! - Workbench 接线：每仓库标签一个 RepoSession、活动标签启动流式读取、
//!   Ctrl+N 切签启动新会话流、会话注册表 attach/detach 的 drop 语义。
//!
//! 真实 git 仓库夹具需要 PATH 中的 `git`（与 viewmodels 测试同一约束）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use git_engine::{CommitRow, Oid, StreamEvent};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use ui_workbench::commit_graph::{
    CommitGraphSession, GraphModel, GraphShared, SessionEntry, SessionRegistry,
};
use ui_workbench::{CommitListPanel, LayoutStore, SettingsGlobal, SettingsStore, WorkbenchView};

// ---------------------------------------------------------------------------
// 确定性提交行构造（oid=索引，parents/refs 显式给定）
// ---------------------------------------------------------------------------

fn oid_of(i: usize) -> Oid {
    Oid::from_hex(&format!("{:040x}", i)).expect("deterministic hex oid")
}

fn row_of(i: usize, parents: &[usize], refs: &[&str]) -> CommitRow {
    CommitRow {
        oid: oid_of(i),
        parents: parents.iter().map(|p| oid_of(*p)).collect(),
        author: format!("author {i}"),
        commit_time: 1_700_000_000 - i as i64,
        subject: format!("row {i}"),
        refs: refs
            .iter()
            .map(|name| git_engine::RefDecoration {
                name: (*name).to_string(),
                kind: git_engine::RefKind::LocalBranch,
                is_head: *name == "main",
            })
            .collect(),
        generation: None,
    }
}

/// 线性链行，**topo 序（子先父后 / 新→旧）**：row i 的父提交是 i+1，
/// `i + 1 >= chain_end`（链尾）时无父。喂入顺序必须从新到旧。
fn chain_rows(start: usize, end: usize, chain_end: usize) -> Vec<CommitRow> {
    (start..end)
        .map(|i| {
            let parents: Vec<usize> = if i + 1 < chain_end {
                vec![i + 1]
            } else {
                Vec::new()
            };
            row_of(i, &parents, &[])
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 真实 git 仓库夹具（git CLI；drop 时删除目录）
// ---------------------------------------------------------------------------

struct TestRepo {
    path: PathBuf,
}

impl TestRepo {
    fn new(name: &str, commits: usize) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-workbench-it-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test repo dir");
        git(&path, &["init", "-b", "main"]);
        git(&path, &["config", "user.email", "test@bosk.local"]);
        git(&path, &["config", "user.name", "Bosk Test"]);
        for i in 0..commits {
            let file = path.join(format!("file{i}.txt"));
            std::fs::write(&file, format!("content {i}")).expect("write file");
            git(&path, &["add", "."]);
            git(&path, &["commit", "-m", &format!("commit {i}"), "-q"]);
        }
        if commits >= 2 {
            git(&path, &["branch", "feature", "HEAD~1"]);
            git(&path, &["tag", "v0.1.0", "HEAD~1"]);
        }
        Self { path }
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 真实时间轮询（后台泵是真实 OS 线程；GPUI 测试时钟不推进真实线程）。
fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < timeout, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------------
// GraphModel：增量同步 / 窗口淘汰 / 流重启重放
// ---------------------------------------------------------------------------

#[test]
fn graph_model_syncs_incrementally_and_trims_window() {
    // 容量 16 的窗口模型；灌 40 行（线性链，新→旧）触发窗口淘汰。
    let model = viewmodels::CommitListModel::with_capacity(16);
    for batch in 0..4usize {
        let start = batch * 10;
        model.apply_batch(start, chain_rows(start, start + 10, 40));
    }
    let snap = model.snapshot();
    assert_eq!(snap.window_start(), 24, "容量 16，40 行后窗口起点应为 24");

    let mut graph = GraphModel::new();
    assert!(graph.sync(&snap), "首次同步应有变化");
    assert!(graph.covers(&snap), "泳道必须覆盖快照窗口");
    assert_eq!(graph.window_start(), snap.window_start());
    assert_eq!(graph.lanes().len(), snap.rows().len());
    // 线性历史：每行都在泳道 0，颜色不轮换。
    for lane in graph.lanes() {
        assert_eq!(lane.dot_lane, 0);
        assert_eq!(lane.dot_color, 0);
    }
    // hash 索引只含窗口内行（24..40）。
    assert!(graph.hash_to_row().contains_key(&oid_of(39)));
    assert!(!graph.hash_to_row().contains_key(&oid_of(23)));
    assert_eq!(graph.max_lanes(), 1);

    // revision 未变 → 同步 no-op。
    let before = graph.lanes().len();
    assert!(!graph.sync(&snap), "revision 未变不得重算");
    assert_eq!(graph.lanes().len(), before);
}

#[test]
fn graph_model_rebuilds_after_stream_reset() {
    // 先灌一轮（consumed > 0），再 reset → total_seen 回落 → 全量重放。
    let model = viewmodels::CommitListModel::with_capacity(16);
    model.apply_batch(0, chain_rows(0, 10, 10));
    let first = model.snapshot();
    let mut graph = GraphModel::new();
    graph.sync(&first);

    model.reset();
    model.apply_batch(0, chain_rows(0, 6, 6));
    let second = model.snapshot();
    assert!(second.total_seen() < 10, "reset 后 total_seen 回落");

    assert!(graph.sync(&second), "流重启必须重放");
    assert_eq!(graph.lanes().len(), 6);
    assert_eq!(graph.window_start(), 0);
    assert!(graph.hash_to_row().contains_key(&oid_of(5)));
    assert!(!graph.hash_to_row().contains_key(&oid_of(9)));
}

#[test]
fn graph_model_tracks_merge_topology_and_refs() {
    // m = merge(a, b)，按 topo 序（子先父后）喂入；m 行带 main/feature 装饰。
    let model = viewmodels::CommitListModel::new();
    let rows = vec![
        row_of(7, &[5, 6], &["main"]),
        row_of(6, &[4], &[]),
        row_of(5, &[4], &["feature"]),
        row_of(4, &[], &[]),
    ];
    model.apply_batch(0, rows);
    let snap = model.snapshot();
    let mut graph = GraphModel::new();
    graph.sync(&snap);

    // merge 行应有两条出边（直线 + 弧线），泳道峰值 ≥ 2。
    let merge_lane = graph.lane(0).expect("lane of row 0");
    assert_eq!(merge_lane.exits.len(), 2);
    assert!(graph.max_lanes() >= 2);
    // ref 装饰落在正确行（分支头跳转索引）。
    let refs = graph.ref_rows();
    assert!(
        refs.iter()
            .any(|r| r.name == "main" && r.row == 0 && r.is_head)
    );
    assert!(refs.iter().any(|r| r.name == "feature" && r.row == 2));
}

// ---------------------------------------------------------------------------
// GraphShared：查找入口（hash 前缀 / 分支名）与快照装载
// ---------------------------------------------------------------------------

#[test]
fn graph_shared_finds_by_hash_prefix_and_ref_name() {
    let mut shared = GraphShared::default();
    let model = viewmodels::CommitListModel::new();
    let rows = vec![
        row_of(7, &[5, 6], &["main"]),
        row_of(6, &[4], &[]),
        row_of(5, &[4], &["feature"]),
        row_of(4, &[], &[]),
    ];
    model.apply_batch(0, rows);
    assert!(shared.load_snapshot(&model.snapshot()));

    // 完整 hash 精确命中。
    assert_eq!(shared.find_by_hash(&oid_of(6).to_string()), Some(1));
    // 前缀命中取「首条」匹配：oid_of(6)/oid_of(7) 是前导零 oid，短前缀
    // 同时命中两行 → 返回最前面的行（绝对行 0）。
    let shared_prefix = oid_of(7).hex_prefix(35);
    assert_eq!(shared.find_by_hash(&shared_prefix), Some(0));
    // 不存在的前缀。
    assert_eq!(shared.find_by_hash("ffffff"), None);
    // 分支名 → tip 行（分支头跳转）。
    assert_eq!(shared.find_by_ref_name("main"), Some(0));
    assert_eq!(shared.find_by_ref_name("feature"), Some(2));
    // 未知名 / 空查询。
    assert_eq!(shared.find_by_ref_name("nope"), None);
    assert_eq!(shared.find_by_hash(""), None);
    // revision 未变 → no-op。
    assert!(!shared.load_snapshot(&model.snapshot()));
}

// ---------------------------------------------------------------------------
// GPUI 面板测试：合成流喂入 → 刷新 → 跳转（hash / 分支头 / 窗口外）
// ---------------------------------------------------------------------------

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        // 键盘动作（Ctrl+1..9 切签）与真机 main.rs 同一套绑定。
        cx.bind_keys(ui_workbench::tab_action_bindings());
        cx.bind_keys(ui_workbench::preferences_key_bindings());
    });
}

/// 合成 200 行事件流（topo 序，新→旧）：0..9 主线链（row 9 的父提交是
/// 12）；10=m(9,11)；11=f→12（feature tip）；12..199 主线链延伸。
/// 200 行 ≈ 5200px 内容高，超过测试窗口可视区，才能验证跳转驱动滚动。
fn synthetic_rows() -> Vec<CommitRow> {
    let mut rows = Vec::new();
    for i in 0..9usize {
        rows.push(row_of(i, &[i + 1], &[]));
    }
    rows.push(row_of(9, &[12], &[]));
    rows.push(row_of(10, &[9, 11], &["main"]));
    rows.push(row_of(11, &[12], &["feature"]));
    rows.extend(chain_rows(12, 200, 200));
    rows
}

#[gpui_kit::test]
fn panel_streams_synthetic_rows_and_jumps(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("panel-synthetic", 0); // 空仓（unborn HEAD）
    let session = Arc::new(CommitGraphSession::open(&repo.path).expect("open empty repo"));

    // 合成事件流（确定性）：3 批 + Done；经 viewmodels 后台泵灌入模型。
    let (tx, rx) = std::sync::mpsc::channel::<StreamEvent>();
    let rows = synthetic_rows();
    tx.send(StreamEvent::Batch {
        start_index: 0,
        rows: rows[0..70].to_vec(),
    })
    .unwrap();
    tx.send(StreamEvent::Batch {
        start_index: 70,
        rows: rows[70..140].to_vec(),
    })
    .unwrap();
    tx.send(StreamEvent::Batch {
        start_index: 140,
        rows: rows[140..200].to_vec(),
    })
    .unwrap();
    tx.send(StreamEvent::Done {
        total: 200,
        elapsed_ms: 1,
        cutoff_applied: false,
    })
    .unwrap();
    drop(tx);
    session.session().pump_receiver(rx);
    wait_until("synthetic stream complete", Duration::from_secs(5), || {
        session.session().commit_snapshot().is_complete()
    });

    let mut window_handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        CommitListPanel::with_session(window, cx, Arc::clone(&session))
    });

    // 主线程刷新：快照进共享模型 → 行数/泳道对齐。
    cx.update_entity(&panel, |panel, cx| {
        panel
            .graph_view_mut()
            .expect("graph view attached")
            .refresh(cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).graph_view().expect("graph view");
        let shared = view.shared().lock().expect("shared mutex");
        assert_eq!(shared.snapshot().rows().len(), 200);
        assert_eq!(shared.graph().lanes().len(), 200);
        assert!(shared.graph().max_lanes() >= 2, "merge 拓扑应有 ≥2 泳道");
    });

    // hash 跳转：row 17。
    let hash17 = oid_of(17).to_string();
    cx.update_entity(&panel, |panel, cx| {
        let view = panel.graph_view_mut().expect("graph view");
        view.resolve_and_jump(&hash17, cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).graph_view().expect("graph view");
        let shared = view.shared().lock().expect("shared mutex");
        assert_eq!(shared.selected(), Some(17), "hash 跳转应选中 row 17");
    });

    // 分支头跳转（窗口内装饰命中 tip 行）：feature → row 11。
    cx.update_entity(&panel, |panel, cx| {
        let view = panel.graph_view_mut().expect("graph view");
        view.resolve_and_jump("feature", cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).graph_view().expect("graph view");
        let shared = view.shared().lock().expect("shared mutex");
        assert_eq!(shared.selected(), Some(11), "分支名跳转应命中 tip 行");
    });

    // 跳转驱动滚动：row 150 在可视区之外，渲染一帧后 offset 应离开原点
    //（row 150 × 26px ≈ 3900px > 测试窗口可视区高度）。
    let window_handle = window_handle.expect("window handle captured");
    cx.update_entity(&panel, |panel, cx| {
        let view = panel.graph_view_mut().expect("graph view");
        view.jump_to_row(150, cx);
    });
    cx.update_window(window_handle, |_view, window, cx| window.render_frame(cx))
        .expect("render frame");
    let offset_y = cx
        .update_window(window_handle, |_view, _window, cx| {
            let view = panel.read(cx).graph_view().expect("graph view");
            view.list()
                .read(cx)
                .scroll_handle()
                .base_handle()
                .offset()
                .y
        })
        .expect("read offset");
    assert!(
        f32::from(offset_y) < -1000.0,
        "jump_to_row(150) 渲染一帧后滚动 offset 应大幅离开原点，实测 {offset_y:?}"
    );

    // 窗口外 hash：hex 形查询 → 明示「不在已加载窗口」，不改选择。
    cx.update_entity(&panel, |panel, cx| {
        let view = panel.graph_view_mut().expect("graph view");
        view.resolve_and_jump(&oid_of(500).to_string(), cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).graph_view().expect("graph view");
        let shared = view.shared().lock().expect("shared mutex");
        assert_eq!(shared.selected(), Some(150), "窗口外目标不得改变选择");
        let notice = view.notice().expect("notice set").to_string();
        assert!(
            notice.contains("不在已加载窗口"),
            "应明示窗口外语义：{notice}"
        );
    });
}

// ---------------------------------------------------------------------------
// GPUI Workbench 接线：真实仓库 + 活动标签流式读取 + 切签启动
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn workbench_opens_repo_and_streams_active_tab(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("workbench-stream", 3);
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(
                std::env::temp_dir().join("bosk-workbench-it-settings"),
                None,
            ),
        });
    });

    let (view, cx) = cx.add_window_view(|window, cx| {
        WorkbenchView::new(
            LayoutStore::new(std::env::temp_dir().join("bosk-workbench-it-layout")),
            vec![repo.path.clone()],
            None,
            window,
            cx,
        )
    });

    // 会话已挂注册表；活动标签的流式读取已随创建启动（issue #18）。
    let session = cx
        .update(|_window, cx| {
            assert_eq!(SessionRegistry::len(cx), 1, "每仓库标签一个会话条目");
            view.read(cx).active_session().cloned()
        })
        .expect("active tab session");
    assert_eq!(session.repo_path(), repo.path.as_path());
    wait_until(
        "active tab stream loads 3 commits",
        Duration::from_secs(10),
        || session.session().commit_snapshot().rows().len() >= 3,
    );
    let snap = session.session().commit_snapshot();
    assert_eq!(snap.rows().len(), 3);
    assert!(snap.is_complete());
    // 泳道模型可从该快照推进（线性 3 提交 → 单泳道）。
    let mut graph = GraphModel::new();
    graph.sync(&snap);
    assert_eq!(graph.lanes().len(), 3);
    for lane in graph.lanes() {
        assert_eq!(lane.dot_lane, 0);
    }
    // ensure_stream_started 幂等。
    session.ensure_stream_started().expect("idempotent start");
}

#[gpui_kit::test]
fn tab_switch_starts_second_session_stream(cx: &mut TestAppContext) {
    init_app(cx);
    let repo_a = TestRepo::new("tabs-a", 2);
    let repo_b = TestRepo::new("tabs-b", 2);
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(
                std::env::temp_dir().join("bosk-workbench-it-settings2"),
                None,
            ),
        });
        cx.bind_keys(ui_workbench::tab_action_bindings());
        cx.bind_keys(ui_workbench::preferences_key_bindings());
    });

    let (view, cx) = cx.add_window_view(|window, cx| {
        WorkbenchView::new(
            LayoutStore::new(std::env::temp_dir().join("bosk-workbench-it-layout2")),
            vec![repo_a.path.clone(), repo_b.path.clone()],
            None,
            window,
            cx,
        )
    });

    // 标签 2 未激活 → 流未启动（快照 0 行）。
    let session_b = cx
        .update(|_window, cx| view.read(cx).session_at(1).cloned())
        .expect("session b");
    assert_eq!(
        session_b.session().commit_snapshot().rows().len(),
        0,
        "未激活标签不得启动流"
    );

    // Ctrl+2 切换 → 流启动（键盘路径经 GPUI keymap，与真机一致）。
    cx.simulate_keystrokes("ctrl-2");
    wait_until(
        "tab 2 stream loads 2 commits",
        Duration::from_secs(10),
        || session_b.session().commit_snapshot().rows().len() >= 2,
    );
    let active_path = cx.read(|cx| {
        view.read(cx)
            .active_session()
            .map(|s| s.repo_path().to_path_buf())
    });
    assert_eq!(active_path, Some(repo_b.path.clone()));
    // 注册表仍恰好 2 条（无泄漏、无重复）。
    cx.update(|_window, cx| {
        assert_eq!(SessionRegistry::len(cx), 2);
    });
}

#[gpui_kit::test]
fn registry_detach_drops_session(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("registry-drop", 0);
    let probe = cx.update(|cx| {
        // 任一实体提供真实 EntityId（此处模拟 DockArea 的键）。
        gpui_kit::AppContext::new(cx, |_cx| ()).entity_id()
    });

    let session = Arc::new(CommitGraphSession::open(&repo.path).expect("open repo"));
    let weak = Arc::downgrade(&session);
    cx.update(|cx| {
        SessionRegistry::attach(
            cx,
            probe,
            SessionEntry {
                session: Some(Arc::clone(&session)),
                error: None,
                diff: None,
            },
        );
        assert_eq!(SessionRegistry::len(cx), 1);
        assert!(SessionRegistry::lookup(cx, probe).is_some());
        // detach → 注册表释放强引用（测试侧仍持 1 个）。
        let detached = SessionRegistry::detach(cx, probe).expect("detach");
        assert!(detached.session.is_some());
        assert_eq!(SessionRegistry::len(cx), 0);
    });
    assert_eq!(
        Arc::strong_count(&session),
        1,
        "detach 后注册表不再持有强引用"
    );
    drop(session);
    assert!(
        weak.upgrade().is_none(),
        "最后引用 drop → 会话释放（后台泵任务随 viewmodels drop 语义取消）"
    );
}
