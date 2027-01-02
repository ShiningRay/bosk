//! 分列式多仓库展示集成测试（issue #50 / docs/plan.md §10.1）：
//! - 多列打开 / 列头聚焦 / 折叠为标签 / 恢复 / 列宽拖拽（真实 GPUI 事件）/
//!   `Cmd/Ctrl+1..9` 切列焦点；
//! - Project 保存 / 恢复 / 切换 roundtrip（仓库集合 + repo_path + 列宽与顺序
//!   + 折叠 + 焦点 + Project 名）；重启恢复；
//! - 断言证据：非焦点列只加载轻量状态，**绝不**发起提交历史流与 Diff 请求；
//! - watcher 三档降频（焦点实时 / 可见 ≥2s 慢轮询防抖合并 / 隐藏切回按需）；
//! - 列级错误边界（一个仓库路径失效不影响其他列，可重试/关闭）；
//! - 6 列同屏滚动 / 切换帧耗时实测（GPUI headless test renderer，真实 git 仓库）。

mod repo_list_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, SharedString, TestAppContext, VisualContext as _,
    VisualTestContext,
};
use repo_list_support::{TempDir, commit_file, init_repo};
use ui_workbench::{
    ColumnLoadKind, ColumnsOptions, ColumnsView, LayoutStore, ProjectStore, RepoRowAction,
    SettingsGlobal, SettingsStore, WorkbenchView, WorkspaceHub, install_workspace_hub,
    register_workbench_panels, tab_action_bindings,
};

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        cx.bind_keys(tab_action_bindings());
        cx.bind_keys(ui_workbench::preferences_key_bindings());
        register_workbench_panels(cx);
    });
}

fn write_file(path: &Path, rel: &str, content: &str) {
    let target = path.join(rel);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(target, content).expect("write file");
}

fn make_repo(root: &Path, name: &str, commits: usize) -> PathBuf {
    let repo = root.join(name);
    init_repo(&repo);
    for step in 0..commits {
        commit_file(
            &repo,
            &format!("src/step_{step}.txt"),
            &format!("repo {name} step {step}\n"),
            &format!("{name} commit {step}"),
        );
    }
    repo
}

fn options_deterministic(watch_enabled: bool) -> ColumnsOptions {
    ColumnsOptions {
        auto_pump: false,
        watch_enabled,
        ..ColumnsOptions::default()
    }
}

fn render(cx: &mut VisualTestContext, window_handle: AnyWindowHandle) {
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("render frame");
}

fn click_id(cx: &mut VisualTestContext, window_handle: AnyWindowHandle, id: &str) {
    render(cx, window_handle);
    cx.update_window(window_handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from(id.to_string())), cx);
    })
    .expect("click element");
    cx.run_until_parked();
    render(cx, window_handle);
}

fn visible_id(cx: &mut VisualTestContext, window_handle: AnyWindowHandle, id: &str) -> bool {
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
        window
            .try_find(ElementId::Name(SharedString::from(id.to_string())))
            .is_some_and(|snapshot| snapshot.visible())
    })
    .expect("find element")
}

fn wait_columns(
    cx: &mut VisualTestContext,
    view: &gpui_kit::Entity<ColumnsView>,
    what: &str,
    timeout: Duration,
    mut pred: impl FnMut(&ColumnsView) -> bool,
) {
    let started = Instant::now();
    loop {
        cx.update_entity(view, |view, cx| {
            view.poll_pump(cx);
        });
        cx.run_until_parked();
        if cx.read(|cx| pred(view.read(cx))) {
            return;
        }
        assert!(
            started.elapsed() < timeout,
            "等待超时：{what}（已等 {:?}）",
            started.elapsed()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_statuses_ready(
    cx: &mut VisualTestContext,
    view: &gpui_kit::Entity<ColumnsView>,
    paths: &[PathBuf],
    timeout: Duration,
) {
    wait_columns(cx, view, "所有列轻量状态加载", timeout, |view| {
        paths.iter().all(|path| {
            view.status_for_path(path).is_some_and(|status| {
                matches!(
                    status.phase,
                    ui_workbench::RepoStatusPhase::Ready | ui_workbench::RepoStatusPhase::Error
                )
            })
        })
    });
}

fn wait_focused_rows(
    cx: &mut VisualTestContext,
    view: &gpui_kit::Entity<ColumnsView>,
    rows: usize,
    timeout: Duration,
) {
    wait_columns(cx, view, "焦点列提交历史加载", timeout, |view| {
        view.focused_commit_rows() >= rows
    });
}

fn columns_view_entity(
    cx: &mut TestAppContext,
    state_dir: PathBuf,
    options: ColumnsOptions,
) -> (
    gpui_kit::Entity<ColumnsView>,
    &mut VisualTestContext,
    AnyWindowHandle,
) {
    let mut window_handle = None;
    let (view, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        ColumnsView::with_options(state_dir.clone(), options.clone(), cx)
    });
    (view, cx, window_handle.expect("window handle"))
}

// ---------------------------------------------------------------------------
// 1) 多列打开 / 列头聚焦 / 折叠恢复 / 列宽模型与真实拖拽
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn columns_open_switch_collapse_restore_header_click_and_resize(cx: &mut TestAppContext) {
    init_app(cx);
    let temp = TempDir::new("columns-layout");
    let root = temp.join("repos");
    fs::create_dir_all(&root).unwrap();
    let a = make_repo(&root, "alpha", 2);
    let b = make_repo(&root, "beta", 2);
    let c = make_repo(&root, "gamma", 2);
    let state_dir = temp.join("state");

    let (view, cx, window_handle) =
        columns_view_entity(cx, state_dir, options_deterministic(false));
    cx.update_window_entity(&view, |view, window, cx| {
        view.add_repo(&a, true, window, cx);
        view.add_repo(&b, false, window, cx);
        view.add_repo(&c, false, window, cx);
        view.activate(window, cx);
    });
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.model().len(), 3);
        assert_eq!(view.focused_index(), Some(0));
        assert_eq!(view.visible_indices(), vec![0, 1, 2]);
        assert_eq!(view.tier(0), ui_workbench::ColumnTier::Focused);
        assert_eq!(view.tier(1), ui_workbench::ColumnTier::Visible);
        assert_eq!(view.tier(2), ui_workbench::ColumnTier::Visible);
    });
    wait_statuses_ready(
        cx,
        &view,
        &[a.clone(), b.clone(), c.clone()],
        Duration::from_secs(20),
    );
    wait_focused_rows(cx, &view, 3, Duration::from_secs(20));
    render(cx, window_handle);
    for ix in 0..3 {
        assert!(
            visible_id(cx, window_handle, &format!("column-header-{ix}")),
            "列头 {ix} 应可见"
        );
        assert!(
            visible_id(cx, window_handle, &format!("column-body-{ix}")),
            "列体 {ix} 应可见"
        );
    }

    // 点击列头 1 聚焦该列。
    click_id(cx, window_handle, "column-header-1");
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.focused_index(), Some(1));
        assert_eq!(view.focused_path(), Some(b.as_path()));
        let trace = view.trace();
        assert!(trace.cancel_count(&a) >= 1, "旧焦点列运行时取消");
        assert!(trace.history_loads(&b) >= 1, "新焦点列按需加载历史");
        assert!(trace.diff_loads(&b) >= 1, "新焦点列按需加载 Diff");
        assert_eq!(trace.history_loads(&c), 0, "非焦点列保持无历史请求");
    });
    wait_focused_rows(cx, &view, 3, Duration::from_secs(20));

    // 折叠列 0 为标签：列 0 变 Hidden，折叠栏出现可点击标签。
    click_id(cx, window_handle, "column-collapse-0");
    cx.read(|cx| {
        let view = view.read(cx);
        assert!(view.model().entry(0).unwrap().collapsed);
        assert_eq!(view.tier(0), ui_workbench::ColumnTier::Hidden);
        assert_eq!(view.visible_indices(), vec![1, 2]);
    });
    assert!(
        visible_id(cx, window_handle, "column-collapsed-tab-0"),
        "折叠标签应可见"
    );

    // 点击折叠标签恢复：重新可见但不抢焦点（仍为列 1）。
    click_id(cx, window_handle, "column-collapsed-tab-0");
    cx.read(|cx| {
        let view = view.read(cx);
        assert!(!view.model().entry(0).unwrap().collapsed);
        assert_eq!(view.tier(0), ui_workbench::ColumnTier::Visible);
        assert_eq!(view.visible_indices(), vec![0, 1, 2]);
        assert_eq!(view.focused_index(), Some(1));
    });
    assert!(
        !visible_id(cx, window_handle, "column-collapsed-tab-0"),
        "恢复后折叠标签消失"
    );

    // 模型级列宽变更（可测模型变化）：
    cx.update_entity(&view, |view, cx| {
        assert_eq!(view.resize_column(0, 444.0, cx), Some(444.0));
        assert_eq!(
            view.resize_column(0, 1.0, cx),
            Some(ui_workbench::MIN_COLUMN_WIDTH)
        );
        assert_eq!(view.resize_column(0, 444.0, cx), Some(444.0));
    });
    cx.read(|cx| {
        assert_eq!(view.read(cx).model().entry(0).unwrap().width, 444.0);
    });

    // 真实拖拽 resize handle：向右拖 60px → 列 0 宽度增加（夹取上限内）。
    render(cx, window_handle);
    let handle_bounds = cx
        .update_window(window_handle, |_root, window, cx| {
            window.render_frame(cx);
            window
                .find(ElementId::Name(SharedString::from("column-resize-0")))
                .bounds()
        })
        .expect("resize handle bounds");
    let from = handle_bounds.center();
    let to = gpui_kit::point(gpui_kit::px(f32::from(from.x) + 60.0), from.y);
    cx.update_window(window_handle, |_root, window, cx| {
        window.drag(from, to, cx);
    })
    .expect("drag resize handle");
    cx.run_until_parked();
    cx.read(|cx| {
        let width = view.read(cx).model().entry(0).unwrap().width;
        assert!(
            width > 444.0,
            "拖拽 resize handle 应增大列宽（模型从 444 变为 {width}）"
        );
    });
}

// ---------------------------------------------------------------------------
// 2) Project 保存 / 恢复 / 切换 roundtrip
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn columns_project_save_restore_roundtrip_and_switch(cx: &mut TestAppContext) {
    init_app(cx);
    let temp = TempDir::new("columns-project");
    let root = temp.join("repos");
    fs::create_dir_all(&root).unwrap();
    let a = make_repo(&root, "p-alpha", 1);
    let b = make_repo(&root, "p-beta", 1);
    let c = make_repo(&root, "p-gamma", 1);
    let state_dir = temp.join("state");

    let (view, cx, window_handle) =
        columns_view_entity(cx, state_dir.clone(), options_deterministic(false));
    cx.update_window_entity(&view, |view, window, cx| {
        view.add_repo(&a, true, window, cx);
        view.add_repo(&b, false, window, cx);
        view.add_repo(&c, false, window, cx);
        view.resize_column(0, 410.0, cx);
        view.resize_column(1, 260.0, cx);
        view.resize_column(2, 305.0, cx);
        assert!(view.collapse_column(1, window, cx));
        assert!(view.focus_column(2, window, cx));
        view.activate(window, cx);
        view.save_project_as("release-1.0", cx)
            .expect("save project");
    });
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.project_name(), "release-1.0");
        assert_eq!(view.model().focused_index(), Some(2));
        assert!(view.model().entry(1).unwrap().collapsed);
    });

    // 文件 schema 断言：Project 名 + repo_path + 列宽与顺序 + 折叠/焦点。
    let file_path = ui_workbench::projects_file(&state_dir);
    assert!(file_path.is_file(), "projects.json 应写入 state dir");
    let json = fs::read_to_string(&file_path).unwrap();
    assert!(json.contains("release-1.0"), "Project 名持久化：{json}");
    assert!(json.contains("repo_path"));
    assert!(json.contains("\"width\": 410.0"));
    assert!(json.contains("\"width\": 260.0"));
    assert!(json.contains("\"width\": 305.0"));
    assert!(json.contains("\"collapsed\": true"));
    let stored: ui_workbench::ProjectsFile =
        serde_json::from_str(&json).expect("projects.json schema parses");
    assert_eq!(stored.version, ui_workbench::PROJECTS_VERSION);
    assert_eq!(stored.active_project, "release-1.0");
    let project = stored.active().expect("active project");
    assert_eq!(project.name, "release-1.0");
    assert_eq!(project.focused, Some(2));
    assert_eq!(project.repo_paths(), vec![a.clone(), b.clone(), c.clone()]);

    // 另一个 Project（不同仓库集合 / 宽度 / 顺序），验证切换恢复。
    let mut second = cx.read(|cx| view.read(cx).model().clone());
    second.set_project_name("compact");
    second.apply_project(&ui_workbench::ColumnProject::new(
        "compact",
        vec![
            ui_workbench::ProjectColumn {
                repo_path: c.to_string_lossy().into_owned(),
                width: 222.0,
                collapsed: false,
            },
            ui_workbench::ProjectColumn {
                repo_path: a.to_string_lossy().into_owned(),
                width: 333.0,
                collapsed: false,
            },
        ],
        Some(1),
    ));
    // 用切换到 compact 的等价路径：直接通过 store 保存再切换。
    let mut file = ProjectStore::new(&state_dir).load().expect("load");
    file.upsert_project(second.to_project(), false);
    ProjectStore::new(&state_dir)
        .save(&file)
        .expect("save compact");
    cx.update_window_entity(&view, |view, window, cx| {
        assert!(view.switch_project("compact", window, cx));
    });
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.project_name(), "compact");
        assert_eq!(view.model().len(), 2);
        assert_eq!(view.model().entry(0).unwrap().path, c);
        assert_eq!(view.model().entry(0).unwrap().width, 222.0);
        assert_eq!(view.model().entry(1).unwrap().path, a);
        assert_eq!(view.model().entry(1).unwrap().width, 333.0);
        assert_eq!(view.model().focused_index(), Some(1));
    });
    render(cx, window_handle);
    // 切回 release-1.0：恢复 3 列 + 列宽/顺序/折叠/焦点。
    cx.update_window_entity(&view, |view, window, cx| {
        assert!(view.switch_project("release-1.0", window, cx));
    });
    cx.read(|cx| {
        let view = view.read(cx);
        let model = view.model();
        assert_eq!(view.project_name(), "release-1.0");
        assert_eq!(model.len(), 3);
        assert_eq!(model.entry(0).unwrap().path, a);
        assert_eq!(model.entry(1).unwrap().path, b);
        assert_eq!(model.entry(2).unwrap().path, c);
        assert_eq!(model.entry(0).unwrap().width, 410.0);
        assert_eq!(model.entry(1).unwrap().width, 260.0);
        assert_eq!(model.entry(2).unwrap().width, 305.0);
        assert!(model.entry(1).unwrap().collapsed);
        assert_eq!(model.focused_index(), Some(2));
    });
    let stored = ProjectStore::new(&state_dir)
        .load()
        .expect("reload projects");
    assert_eq!(stored.active_project, "release-1.0");
    assert_eq!(stored.project_names(), vec!["release-1.0", "compact"]);

    // 新实体从同一 state-dir 恢复（重启语义）。
    let (restored, cx2) = cx.add_window_view(|_window, cx| {
        ColumnsView::with_options(state_dir.clone(), options_deterministic(false), cx)
    });
    cx2.read(|cx| {
        let view = restored.read(cx);
        let model = view.model();
        assert_eq!(view.project_name(), "release-1.0");
        assert_eq!(model.len(), 3);
        assert_eq!(model.entry(0).unwrap().width, 410.0);
        assert_eq!(model.entry(1).unwrap().width, 260.0);
        assert!(model.entry(1).unwrap().collapsed);
        assert_eq!(model.entry(2).unwrap().width, 305.0);
        assert_eq!(model.focused_index(), Some(2));
        assert!(view.restored_columns_mode(), "上次处于分列模式应被记录");
    });
}

// ---------------------------------------------------------------------------
// 3) 非焦点列绝不加载历史与 Diff（模型计数/轨迹断言）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn non_focused_columns_never_load_history_or_diff(cx: &mut TestAppContext) {
    init_app(cx);
    let temp = TempDir::new("columns-no-heavy");
    let root = temp.join("repos");
    fs::create_dir_all(&root).unwrap();
    let a = make_repo(&root, "focus-a", 3);
    let b = make_repo(&root, "visible-b", 3);
    let c = make_repo(&root, "visible-c", 3);
    let d = make_repo(&root, "visible-d", 3);
    write_file(&b, "dirty-b.txt", "dirty b\n");
    let state_dir = temp.join("state");

    let (view, cx, _window_handle) =
        columns_view_entity(cx, state_dir, options_deterministic(false));
    cx.update_window_entity(&view, |view, window, cx| {
        view.add_repo(&a, true, window, cx);
        view.add_repo(&b, false, window, cx);
        view.add_repo(&c, false, window, cx);
        view.add_repo(&d, false, window, cx);
        view.activate(window, cx);
    });
    wait_statuses_ready(
        cx,
        &view,
        &[a.clone(), b.clone(), c.clone(), d.clone()],
        Duration::from_secs(20),
    );
    wait_focused_rows(cx, &view, 4, Duration::from_secs(20));

    cx.read(|cx| {
        let view = view.read(cx);
        let trace = view.trace();
        // 焦点列：历史流 + Diff 视图都已加载。
        assert!(trace.history_loads(&a) >= 1, "焦点列应加载提交历史");
        assert!(trace.diff_loads(&a) >= 1, "焦点列应加载 Diff 桥/视图");
        assert!(trace.status_loads(&a) >= 1);
        // 非焦点列：只有轻量状态加载，无任何历史 / Diff 请求。
        for path in [&b, &c, &d] {
            assert!(
                trace.status_loads(path) >= 1,
                "非焦点列应有轻量状态加载：{}",
                path.display()
            );
            assert_eq!(
                trace.history_loads(path),
                0,
                "非焦点列不得发起提交历史流：{}",
                path.display()
            );
            assert_eq!(
                trace.diff_loads(path),
                0,
                "非焦点列不得发起 Diff 请求：{}",
                path.display()
            );
            assert_eq!(trace.cancel_count(path), 0);
            assert!(
                !trace.events().iter().any(|event| event.path == *path
                    && matches!(
                        event.kind,
                        ColumnLoadKind::HistoryStart | ColumnLoadKind::DiffCreated
                    )),
                "非焦点列轨迹里不得出现 HistoryStart / DiffCreated：{}",
                path.display()
            );
        }
        // 仅存在一个重加载运行时（焦点列 a）。
        assert_eq!(view.heavy_runtime_path(), Some(a.as_path()));
        assert!(view.focused_commit_panel().is_some());
        assert!(view.focused_diff_panel().is_some());
        // 非焦点列的轻量状态行数据（分支 + 状态）真实可用（#87 数据）。
        let b_status = view.status_for_path(&b).expect("b status");
        assert_eq!(b_status.branch.as_deref(), Some("main"));
        assert_eq!(b_status.dirty, Some(1));
        let c_status = view.status_for_path(&c).expect("c status");
        assert_eq!(c_status.branch.as_deref(), Some("main"));
        assert_eq!(c_status.dirty, Some(0));
    });

    // 记录旧焦点会话弱引用，切换焦点后旧运行时必须被丢弃并取消。
    let old_session = cx.read(|cx| view.read(cx).focused_session().expect("session a"));
    let old_weak = Arc::downgrade(&old_session);
    drop(old_session);

    cx.update_window_entity(&view, |view, window, cx| {
        assert!(view.focus_column(1, window, cx));
    });
    wait_focused_rows(cx, &view, 4, Duration::from_secs(20));
    cx.run_until_parked();
    cx.read(|cx| {
        let view = view.read(cx);
        let trace = view.trace();
        assert!(trace.history_loads(&b) >= 1, "新焦点列 b 按需加载历史");
        assert!(trace.diff_loads(&b) >= 1, "新焦点列 b 按需加载 Diff");
        assert!(trace.cancel_count(&a) >= 1, "旧焦点列 a 运行时被取消");
        assert_eq!(
            trace.history_loads(&a),
            1,
            "旧列不重复加载历史（仅首次焦点时一次）"
        );
        assert_eq!(trace.history_loads(&c), 0);
        assert_eq!(trace.diff_loads(&c), 0);
        assert_eq!(trace.history_loads(&d), 0);
        assert_eq!(trace.diff_loads(&d), 0);
        assert_eq!(view.heavy_runtime_path(), Some(b.as_path()));
        assert_eq!(
            view.scheduler().stats_for(&a).map(|stats| stats.tier),
            Some(Some(ui_workbench::ColumnTier::Visible))
        );
        assert_eq!(
            view.scheduler().stats_for(&b).map(|stats| stats.tier),
            Some(Some(ui_workbench::ColumnTier::Focused))
        );
        assert!(!view.scheduler().watcher_active(&a));
        assert!(view.scheduler().watcher_active(&b));
        assert_eq!(view.scheduler().active_watcher_count(), 1);
    });
    assert!(
        old_weak.upgrade().is_none(),
        "焦点切换后旧列会话应被丢弃（弱引用不可升级）"
    );
}

// ---------------------------------------------------------------------------
// 4) watcher 三档降频（可见列 ≥2s 慢轮询 / 隐藏列切回按需刷新一次）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn watcher_three_tier_visible_poll_and_hidden_on_demand(cx: &mut TestAppContext) {
    init_app(cx);
    let temp = TempDir::new("columns-throttle");
    let root = temp.join("repos");
    fs::create_dir_all(&root).unwrap();
    let a = make_repo(&root, "focus", 2);
    let b = make_repo(&root, "visible", 2);
    let c = make_repo(&root, "hidden", 2);
    let state_dir = temp.join("state");

    let (view, cx, _window_handle) = columns_view_entity(
        cx,
        state_dir,
        ColumnsOptions {
            auto_pump: false,
            watch_enabled: true,
            ..ColumnsOptions::default()
        },
    );
    let t0 = Instant::now();
    cx.update_window_entity(&view, |view, window, cx| {
        view.add_repo(&a, true, window, cx);
        view.add_repo(&b, false, window, cx);
        view.add_repo(&c, false, window, cx);
        view.activate_at(window, cx, t0);
    });
    wait_statuses_ready(
        cx,
        &view,
        &[a.clone(), b.clone(), c.clone()],
        Duration::from_secs(20),
    );
    wait_focused_rows(cx, &view, 3, Duration::from_secs(20));
    cx.read(|cx| {
        let view = view.read(cx);
        let stats_a = view.scheduler().stats_for(&a).unwrap();
        let stats_b = view.scheduler().stats_for(&b).unwrap();
        assert_eq!(stats_a.tier, Some(ui_workbench::ColumnTier::Focused));
        assert!(stats_a.watcher_active);
        assert_eq!(stats_b.tier, Some(ui_workbench::ColumnTier::Visible));
        assert!(!stats_b.watcher_active);
        assert_eq!(view.trace().status_loads(&b), 1, "可见列初始一次轻量状态");
    });

    // 折叠隐藏列 c：进入 Hidden，不再监听/轮询（当前状态保留）。
    cx.update_window_entity(&view, |view, window, cx| {
        assert!(view.collapse_column(2, window, cx));
    });
    wait_columns(
        cx,
        &view,
        "隐藏列状态未变",
        Duration::from_secs(2),
        |view| view.tier(2) == ui_workbench::ColumnTier::Hidden,
    );
    let hidden_loads_before = cx.read(|cx| view.read(cx).trace().status_loads(&c));
    write_file(&c, "hidden-dirty.txt", "hidden dirty\n");
    write_file(&b, "visible-dirty.txt", "visible dirty\n");

    // 推进 1.0s（< 2s）：可见列不得慢轮询；隐藏列不加载。
    cx.update_entity(&view, |view, cx| {
        view.poll_pump_at(t0 + Duration::from_millis(1000), cx);
    });
    cx.run_until_parked();
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.trace().status_loads(&b), 1, "可见列不足 2s 不得慢轮询");
        assert_eq!(view.trace().status_loads(&c), hidden_loads_before);
    });

    // 推进到 2.0s：可见列 b 慢轮询一次（≥2s），隐藏列 c 仍不加载。
    cx.update_entity(&view, |view, cx| {
        view.poll_pump_at(t0 + Duration::from_secs(2), cx);
    });
    wait_columns(
        cx,
        &view,
        "可见列慢轮询更新状态",
        Duration::from_secs(10),
        |view| {
            view.status_for_path(&b)
                .is_some_and(|status| status.dirty == Some(1))
        },
    );
    cx.read(|cx| {
        let view = view.read(cx);
        let trace = view.trace();
        assert!(trace.status_loads(&b) >= 2, "可见列按 ≥2s 慢轮询刷新");
        assert!(trace.event_count(&b, ColumnLoadKind::VisiblePoll) >= 1);
        assert_eq!(
            trace.status_loads(&c),
            hidden_loads_before,
            "隐藏列不得后台轮询"
        );
        assert!(
            view.status_for_path(&c)
                .is_some_and(|status| status.dirty == Some(0)),
            "隐藏列状态仍是折叠前快照"
        );
        let stats_b = view.scheduler().stats_for(&b).unwrap();
        assert!(stats_b.visible_polls >= 1);
        assert_eq!(stats_b.merged_requests, 0);
        assert!(!stats_b.watcher_active);
        let stats_c = view.scheduler().stats_for(&c).unwrap();
        assert_eq!(stats_c.tier, Some(ui_workbench::ColumnTier::Hidden));
        assert_eq!(stats_c.visible_polls, 0);
        assert!(!stats_c.watcher_active);
    });

    // 2.5s：距上次 2.0s 刷新不足 2s，不得再次轮询（防抖合并窗口）。
    let b_loads_after_poll = cx.read(|cx| view.read(cx).trace().status_loads(&b));
    cx.update_entity(&view, |view, cx| {
        view.poll_pump_at(t0 + Duration::from_millis(2500), cx);
    });
    cx.run_until_parked();
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).trace().status_loads(&b),
            b_loads_after_poll,
            "两次可见列轮询间隔必须 ≥2s"
        );
    });

    // 推进到 5.0s：隐藏列仍不加载（期间多次 tick 也不会轮询隐藏列）。
    cx.update_entity(&view, |view, cx| {
        view.poll_pump_at(t0 + Duration::from_secs(5), cx);
    });
    cx.run_until_parked();
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).trace().status_loads(&c),
            hidden_loads_before,
            "隐藏列持续 tick 也不加载"
        );
    });

    // 切回隐藏列 c（恢复到可见）：立即按需刷新恰好一次。
    cx.update_window_entity(&view, |view, window, cx| {
        assert!(view.restore_column(2, window, cx));
    });
    wait_columns(
        cx,
        &view,
        "隐藏列切回刷新一次",
        Duration::from_secs(10),
        |view| {
            view.status_for_path(&c)
                .is_some_and(|status| status.dirty == Some(1))
        },
    );
    cx.read(|cx| {
        let view = view.read(cx);
        let trace = view.trace();
        assert_eq!(
            trace.status_loads(&c),
            hidden_loads_before + 1,
            "隐藏列切回恰好刷新一次"
        );
        assert_eq!(
            trace.event_count(&c, ColumnLoadKind::ShownOnDemand),
            1,
            "events={:?}",
            trace.events()
        );
        let stats_c = view.scheduler().stats_for(&c).unwrap();
        assert_eq!(stats_c.tier, Some(ui_workbench::ColumnTier::Visible));
        assert_eq!(stats_c.shown_on_show, 1);
        assert!(!view.scheduler().watcher_active(&c));
    });
}

// ---------------------------------------------------------------------------
// 5) 焦点列 watcher 实时事件（修改文件 / 新提交）+ 可见列不实时刷新
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn focused_watcher_realtime_updates_status_and_commits(cx: &mut TestAppContext) {
    init_app(cx);
    let temp = TempDir::new("columns-watch");
    let root = temp.join("repos");
    fs::create_dir_all(&root).unwrap();
    let a = make_repo(&root, "focus-watch", 2);
    let b = make_repo(&root, "visible-watch", 2);
    let state_dir = temp.join("state");

    let (view, cx, _window_handle) = columns_view_entity(
        cx,
        state_dir,
        ColumnsOptions {
            auto_pump: false,
            watch_enabled: true,
            visible_poll_interval: Duration::from_secs(3600),
            ..ColumnsOptions::default()
        },
    );
    cx.update_window_entity(&view, |view, window, cx| {
        view.add_repo(&a, true, window, cx);
        view.add_repo(&b, false, window, cx);
        view.activate(window, cx);
    });
    wait_statuses_ready(cx, &view, &[a.clone(), b.clone()], Duration::from_secs(20));
    wait_focused_rows(cx, &view, 3, Duration::from_secs(20));
    let b_loads_before = cx.read(|cx| view.read(cx).trace().status_loads(&b));

    // 焦点列工作区新增文件 → watcher 实时刷新轻量状态。
    write_file(&a, "watched-dirty.txt", "watched\n");
    wait_columns(
        cx,
        &view,
        "焦点列 watcher 实时刷新状态",
        Duration::from_secs(15),
        |view| {
            view.status_for_path(&a)
                .is_some_and(|status| status.dirty == Some(1))
        },
    );
    cx.read(|cx| {
        let view = view.read(cx);
        let stats_a = view.scheduler().stats_for(&a).unwrap();
        assert!(
            stats_a.focused_events >= 1,
            "焦点列收到实时 watcher 事件：{stats_a:?}"
        );
        assert!(stats_a.watcher_active);
        assert!(
            view.status_for_path(&a)
                .is_some_and(|status| status.dirty == Some(1))
        );
        // 可见列 b 未监听 watcher，也未被轮询（间隔 3600s）→ 无新加载。
        assert!(!view.scheduler().watcher_active(&b));
        assert_eq!(view.trace().status_loads(&b), b_loads_before);
    });

    // 焦点列新增提交（refs 变化）→ watcher 触发 reload_commits，历史自动更新。
    commit_file(&a, "realtime.txt", "realtime commit\n", "realtime commit");
    wait_columns(
        cx,
        &view,
        "焦点列 watcher 实时重载提交",
        Duration::from_secs(20),
        |view| view.focused_commit_rows() >= 4,
    );
    cx.read(|cx| {
        let view = view.read(cx);
        assert!(
            view.trace().history_loads(&a) >= 2,
            "refs 变化触发焦点列重新加载提交历史"
        );
        assert_eq!(
            view.trace().status_loads(&b),
            b_loads_before,
            "可见列不因焦点列 watcher 事件而刷新"
        );
    });
}

// ---------------------------------------------------------------------------
// 6) 列级错误边界：单仓库路径失效不影响其他列，可重试/关闭
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn column_error_boundary_isolates_invalid_repo_retry_and_close(cx: &mut TestAppContext) {
    init_app(cx);
    let temp = TempDir::new("columns-error");
    let root = temp.join("repos");
    fs::create_dir_all(&root).unwrap();
    let a = make_repo(&root, "good-a", 2);
    let b = make_repo(&root, "good-b", 2);
    let invalid = root.join("missing-repo");
    assert!(!invalid.exists());
    let state_dir = temp.join("state");

    let (view, cx, window_handle) =
        columns_view_entity(cx, state_dir, options_deterministic(false));
    cx.update_window_entity(&view, |view, window, cx| {
        view.add_repo(&a, true, window, cx);
        view.add_repo(&invalid, false, window, cx);
        view.add_repo(&b, false, window, cx);
        view.activate(window, cx);
    });
    wait_statuses_ready(
        cx,
        &view,
        &[a.clone(), invalid.clone(), b.clone()],
        Duration::from_secs(20),
    );
    wait_focused_rows(cx, &view, 3, Duration::from_secs(20));
    cx.read(|cx| {
        let view = view.read(cx);
        assert!(view.column_error(1).is_some(), "失效路径列应显示错误态");
        assert!(view.status_for_path(&a).is_some_and(|s| s.is_ready()));
        assert!(view.status_for_path(&b).is_some_and(|s| s.is_ready()));
        assert_eq!(view.focused_path(), Some(a.as_path()));
    });
    render(cx, window_handle);
    assert!(visible_id(cx, window_handle, "column-error-1"));
    assert!(visible_id(cx, window_handle, "column-header-0"));
    assert!(visible_id(cx, window_handle, "column-header-2"));

    // 聚焦失效列：该列进入错误边界，旧焦点列被取消；其它列状态仍可用。
    click_id(cx, window_handle, "column-header-1");
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.focused_index(), Some(1));
        let error = view.column_error(1).expect("focused error");
        assert!(
            error.contains("打开仓库失败") || error.contains("仓库"),
            "error: {error}"
        );
        assert_eq!(view.heavy_runtime_path(), None);
        assert!(view.trace().cancel_count(&a) >= 1);
        assert!(view.status_for_path(&a).is_some_and(|s| s.is_ready()));
        assert!(view.status_for_path(&b).is_some_and(|s| s.is_ready()));
    });
    render(cx, window_handle);
    assert!(visible_id(cx, window_handle, "column-error-1"));
    assert!(visible_id(cx, window_handle, "column-retry-1"));
    assert!(visible_id(cx, window_handle, "column-error-close-1"));

    // 错误边界关闭：只移除失效列，其它两列继续工作（焦点移到相邻列并加载）。
    click_id(cx, window_handle, "column-error-close-1");
    wait_focused_rows(cx, &view, 3, Duration::from_secs(20));
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.model().len(), 2, "关闭只移除失效列");
        assert!(!view.model().contains_path(&invalid));
        assert!(view.model().contains_path(&a));
        assert!(view.model().contains_path(&b));
        assert_eq!(view.focused_path(), Some(b.as_path()));
        assert!(view.trace().history_loads(&b) >= 1);
        assert_eq!(view.heavy_runtime_path(), Some(b.as_path()));
    });

    // 重新加入失效列并聚焦：重试在路径仍失效时保持错误态，不 panic。
    cx.update_window_entity(&view, |view, window, cx| {
        let ix = view.add_repo(&invalid, true, window, cx);
        assert_eq!(ix, 2);
    });
    wait_columns(
        cx,
        &view,
        "失效列错误态",
        Duration::from_secs(10),
        |view| view.column_error(2).is_some(),
    );
    render(cx, window_handle);
    click_id(cx, window_handle, "column-retry-2");
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.focused_index(), Some(2));
        assert!(view.column_error(2).is_some(), "路径仍失效时重试保持错误态");
        assert!(view.status_for_path(&a).is_some_and(|s| s.is_ready()));
        assert!(view.status_for_path(&b).is_some_and(|s| s.is_ready()));
    });

    // 修复路径（创建真实仓库）后点击重试：该列恢复加载历史与 Diff，其他列不受影响。
    init_repo(&invalid);
    commit_file(&invalid, "fixed.txt", "fixed\n", "fixed commit");
    click_id(cx, window_handle, "column-retry-2");
    wait_focused_rows(cx, &view, 2, Duration::from_secs(20));
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.focused_path(), Some(invalid.as_path()));
        assert!(view.column_error(2).is_none(), "修复后错误态清除");
        assert!(view.trace().history_loads(&invalid) >= 1);
        assert!(view.trace().diff_loads(&invalid) >= 1);
        assert_eq!(view.heavy_runtime_path(), Some(invalid.as_path()));
        assert!(view.status_for_path(&a).is_some_and(|s| s.is_ready()));
        assert!(view.status_for_path(&b).is_some_and(|s| s.is_ready()));
    });
    render(cx, window_handle);
    assert!(visible_id(cx, window_handle, "column-header-0"));
    assert!(visible_id(cx, window_handle, "column-header-2"));
}

// ---------------------------------------------------------------------------
// 7) Workbench 接线：Cmd/Ctrl+1..9 切列焦点 + 重启恢复 Project
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn workbench_columns_mode_ctrl_number_focuses_columns(cx: &mut TestAppContext) {
    init_app(cx);
    let temp = TempDir::new("workbench-columns-keys");
    let root = temp.join("repos");
    fs::create_dir_all(&root).unwrap();
    let a = make_repo(&root, "kb-a", 2);
    let b = make_repo(&root, "kb-b", 2);
    let c = make_repo(&root, "kb-c", 2);
    let layout_dir = temp.join("layout");
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(temp.join("settings"), None),
        });
    });

    let mut window_handle = None;
    let (workbench, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        WorkbenchView::new(
            LayoutStore::new(layout_dir.clone()),
            vec![a.clone(), b.clone(), c.clone()],
            None,
            window,
            cx,
        )
    });
    let window_handle = window_handle.expect("window handle");
    cx.update_window_entity(&workbench, |view, window, cx| {
        view.set_columns_mode(true, window, cx);
    });
    cx.read(|cx| {
        let view = workbench.read(cx);
        assert!(view.columns_mode());
        assert_eq!(view.columns_view().read(cx).model().len(), 3);
        assert_eq!(view.columns_view().read(cx).focused_index(), Some(0));
    });

    cx.simulate_keystrokes("ctrl-2");
    cx.read(|cx| {
        let columns = workbench.read(cx).columns_view().read(cx);
        assert_eq!(columns.focused_index(), Some(1), "Ctrl+2 聚焦第 2 列");
        assert_eq!(columns.focused_path(), Some(b.as_path()));
    });
    cx.simulate_keystrokes("ctrl-3");
    cx.read(|cx| {
        let columns = workbench.read(cx).columns_view().read(cx);
        assert_eq!(columns.focused_index(), Some(2), "Ctrl+3 聚焦第 3 列");
        assert_eq!(columns.focused_path(), Some(c.as_path()));
    });
    cx.simulate_keystrokes("ctrl-1");
    cx.read(|cx| {
        let columns = workbench.read(cx).columns_view().read(cx);
        assert_eq!(columns.focused_index(), Some(0), "Ctrl+1 聚焦第 1 列");
        assert_eq!(columns.focused_path(), Some(a.as_path()));
        assert!(workbench.read(cx).columns_mode());
    });

    // 工具栏切换按钮：回到标签视图再切回分列视图。
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
        window.click(
            ElementId::Name(SharedString::from("workbench-columns-toggle")),
            cx,
        );
    })
    .expect("click columns toggle");
    cx.run_until_parked();
    cx.read(|cx| {
        assert!(!workbench.read(cx).columns_mode());
        assert!(!workbench.read(cx).columns_view().read(cx).is_active());
    });
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
        window.click(
            ElementId::Name(SharedString::from("workbench-columns-toggle")),
            cx,
        );
    })
    .expect("click columns toggle back");
    cx.run_until_parked();
    cx.read(|cx| {
        assert!(workbench.read(cx).columns_mode());
        assert!(workbench.read(cx).columns_view().read(cx).is_active());
    });
}

#[gpui_kit::test]
fn workbench_restores_columns_project_after_restart(cx: &mut TestAppContext) {
    init_app(cx);
    let temp = TempDir::new("workbench-columns-restart");
    let root = temp.join("repos");
    fs::create_dir_all(&root).unwrap();
    let a = make_repo(&root, "rs-a", 2);
    let b = make_repo(&root, "rs-b", 2);
    let c = make_repo(&root, "rs-c", 2);
    let layout_dir = temp.join("layout");
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(temp.join("settings"), None),
        });
    });

    let mut window_handle = None;
    let (first, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        WorkbenchView::new(
            LayoutStore::new(layout_dir.clone()),
            vec![a.clone(), b.clone(), c.clone()],
            None,
            window,
            cx,
        )
    });
    let window_handle = window_handle.expect("window handle");
    cx.update_window_entity(&first, |view, window, cx| {
        view.set_columns_mode(true, window, cx);
    });
    cx.update_window_entity(&first, |view, window, cx| {
        let columns = view.columns_view().clone();
        columns.update(cx, |columns, cx| {
            columns.resize_column(0, 421.0, cx);
            columns.resize_column(1, 263.0, cx);
            columns.resize_column(2, 307.0, cx);
            assert!(columns.collapse_column(1, window, cx));
            assert!(columns.focus_column(2, window, cx));
            columns
                .save_project_as("restart-project", cx)
                .expect("save project");
        });
    });
    cx.read(|cx| {
        let columns = first.read(cx).columns_view().read(cx);
        assert_eq!(columns.project_name(), "restart-project");
        assert_eq!(columns.model().len(), 3);
        assert!(columns.model().entry(1).unwrap().collapsed);
        assert_eq!(columns.focused_index(), Some(2));
    });

    let saved = LayoutStore::new(layout_dir.clone())
        .load()
        .expect("load layout");
    drop(first);
    cx.update_window(window_handle, |_root, window, _cx| {
        window.remove_window();
    })
    .expect("remove first window");
    cx.run_until_parked();

    // 重启：新 WorkbenchView 读取同一 state-dir（layout + projects.json）。
    let (second, cx2) = cx.add_window_view(|window, cx| {
        WorkbenchView::new(
            LayoutStore::new(layout_dir.clone()),
            Vec::new(),
            saved.clone(),
            window,
            cx,
        )
    });
    cx2.read(|cx| {
        let view = second.read(cx);
        assert!(view.columns_mode(), "重启后恢复分列视图模式");
        let columns = view.columns_view().read(cx);
        let model = columns.model();
        assert_eq!(columns.project_name(), "restart-project");
        assert_eq!(model.len(), 3);
        assert_eq!(model.entry(0).unwrap().path, a);
        assert_eq!(model.entry(1).unwrap().path, b);
        assert_eq!(model.entry(2).unwrap().path, c);
        assert_eq!(model.entry(0).unwrap().width, 421.0);
        assert_eq!(model.entry(1).unwrap().width, 263.0);
        assert_eq!(model.entry(2).unwrap().width, 307.0);
        assert!(model.entry(1).unwrap().collapsed);
        assert_eq!(model.focused_index(), Some(2));
        assert_eq!(columns.focused_path(), Some(c.as_path()));
    });
}

// ---------------------------------------------------------------------------
// 8) 6 列同时可见：滚动 / 切换帧耗时实测（GPUI headless test renderer）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn six_visible_columns_scroll_and_switch_frame_timing(cx: &mut TestAppContext) {
    init_app(cx);
    const COLUMNS: usize = 6;
    const COMMITS_PER_REPO: usize = 30;
    let temp = TempDir::new("columns-six-bench");
    let root = temp.join("repos");
    fs::create_dir_all(&root).unwrap();
    let mut repos = Vec::new();
    for index in 0..COLUMNS {
        repos.push(make_repo(
            &root,
            &format!("bench-{}", index + 1),
            COMMITS_PER_REPO - 1,
        ));
    }
    let state_dir = temp.join("state");

    let (view, cx, window_handle) = columns_view_entity(
        cx,
        state_dir,
        ColumnsOptions {
            auto_pump: false,
            watch_enabled: false,
            visible_poll_interval: Duration::from_secs(2),
            max_visible: COLUMNS,
        },
    );
    let seed_started = Instant::now();
    cx.update_window_entity(&view, |view, window, cx| {
        for (ix, repo) in repos.iter().enumerate() {
            let _ = view.add_repo(repo, ix == 0, window, cx);
            view.resize_column(ix, 218.0, cx);
        }
        view.activate(window, cx);
    });
    wait_statuses_ready(cx, &view, &repos, Duration::from_secs(30));
    wait_focused_rows(cx, &view, COMMITS_PER_REPO, Duration::from_secs(30));
    let seed_ready_ms = seed_started.elapsed().as_secs_f64() * 1000.0;

    cx.read(|cx| {
        let view = view.read(cx);
        let visible = view.visible_indices();
        assert_eq!(visible, vec![0, 1, 2, 3, 4, 5], "6 列同时可见");
        assert_eq!(view.model().max_visible(), 6);
        assert_eq!(view.model().len(), 6);
        assert_eq!(view.focused_index(), Some(0));
    });
    render(cx, window_handle);
    for ix in 0..COLUMNS {
        assert!(
            visible_id(cx, window_handle, &format!("column-header-{ix}")),
            "6 列同屏时列头 {ix} 应可见"
        );
    }

    // 让焦点列 Commit Graph 虚拟列表完成布局（max_offset > 0）。
    let graph_panel = cx.read(|cx| {
        view.read(cx)
            .focused_commit_panel()
            .expect("focused commit panel")
    });
    let mut max_y = 0.0f32;
    for _ in 0..20 {
        let state = cx.read(|cx| {
            let panel = graph_panel.read(cx);
            let graph = panel.graph_view().expect("graph view");
            let handle = graph.list().read(cx).scroll_handle().base_handle();
            (
                f32::from(handle.max_offset().y),
                -f32::from(handle.offset().y),
            )
        });
        max_y = state.0;
        if max_y > 0.0 {
            break;
        }
        render(cx, window_handle);
    }
    assert!(max_y > 50.0, "焦点列提交列表应可滚动（max_y={max_y}）");

    // 脚本化滚动采帧：40 步覆盖整个可滚动范围，测每帧 render_frame 耗时。
    const SCROLL_STEPS: usize = 40;
    let step = (max_y / SCROLL_STEPS as f32).max(4.0);
    let mut current = 0.0f32;
    let mut scroll_frames_ms = Vec::new();
    for _ in 0..(SCROLL_STEPS + 4) {
        let target = (current + step).min(max_y);
        if target <= current {
            break;
        }
        let handle = cx.read(|cx| {
            graph_panel
                .read(cx)
                .graph_view()
                .expect("graph view")
                .list()
                .read(cx)
                .scroll_handle()
                .base_handle()
                .clone()
        });
        handle.set_offset(gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(-target)));
        let started = Instant::now();
        render(cx, window_handle);
        scroll_frames_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        current = target;
    }
    assert!(scroll_frames_ms.len() >= 30, "应采到足够滚动帧");
    let mut sorted_scroll = scroll_frames_ms.clone();
    sorted_scroll.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let scroll_p50 = sorted_scroll[sorted_scroll.len() / 2];
    let scroll_p99 = sorted_scroll[((sorted_scroll.len() as f64 - 1.0) * 0.99).round() as usize];

    // 切换采帧：在 6 列间循环聚焦 12 次，测「焦点切换 + 渲染帧」耗时以及
    // 切换后到首屏提交行可用的延迟。
    let mut switch_frames_ms = Vec::new();
    let mut switch_first_rows_ms = Vec::new();
    let mut target = 1usize;
    let mut last_target = 0usize;
    for round in 0..12usize {
        let target_path = repos[target].clone();
        last_target = target;
        let started = Instant::now();
        cx.update_window_entity(&view, |view, window, cx| {
            assert!(
                view.focus_column(target, window, cx),
                "切换焦点到列 {target}"
            );
        });
        render(cx, window_handle);
        switch_frames_ms.push(started.elapsed().as_secs_f64() * 1000.0);

        let rows_started = Instant::now();
        wait_columns(
            cx,
            &view,
            &format!("切换后焦点列 {target} 首屏提交行"),
            Duration::from_secs(20),
            |view| {
                view.focused_commit_rows() >= COMMITS_PER_REPO
                    && view.focused_path() == Some(target_path.as_path())
            },
        );
        switch_first_rows_ms.push(rows_started.elapsed().as_secs_f64() * 1000.0);
        cx.read(|cx| {
            let view = view.read(cx);
            assert_eq!(view.heavy_runtime_path(), Some(target_path.as_path()));
            assert_eq!(view.visible_indices().len(), COLUMNS);
        });
        render(cx, window_handle);
        // 下一目标：1→2→...→5→0→1...
        target = if target == 0 {
            1
        } else {
            (target + 1) % COLUMNS
        };
        if round == 11 {
            break;
        }
    }
    let mut sorted_switch = switch_frames_ms.clone();
    sorted_switch.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let switch_p50 = sorted_switch[sorted_switch.len() / 2];
    let switch_p99 = sorted_switch[((sorted_switch.len() as f64 - 1.0) * 0.99).round() as usize];
    let mut sorted_rows = switch_first_rows_ms.clone();
    sorted_rows.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let rows_p50 = sorted_rows[sorted_rows.len() / 2];
    let rows_p99 = sorted_rows[((sorted_rows.len() as f64 - 1.0) * 0.99).round() as usize];

    cx.read(|cx| {
        let trace = view.read(cx).trace();
        for repo in &repos {
            assert!(
                trace.history_loads(repo) >= 1,
                "每列被聚焦时按需加载历史：{}",
                repo.display()
            );
            assert!(trace.diff_loads(repo) >= 1);
        }
        assert_eq!(
            view.read(cx).heavy_runtime_path(),
            Some(repos[last_target].as_path())
        );
    });

    eprintln!(
        "COLUMNSBENCH visible_columns={COLUMNS} commits_per_repo={COMMITS_PER_REPO} \
         seed_ready_ms={seed_ready_ms:.1} scroll_distance_px={max_y:.0} scroll_frames={} \
         scroll_frame_p50_ms={scroll_p50:.2} scroll_frame_p99_ms={scroll_p99:.2} \
         switch_count={} switch_frame_p50_ms={switch_p50:.2} switch_frame_p99_ms={switch_p99:.2} \
         switch_first_rows_p50_ms={rows_p50:.2} switch_first_rows_p99_ms={rows_p99:.2} \
         method=headless-gpui-test-renderer-render_frame",
        scroll_frames_ms.len(),
        switch_frames_ms.len(),
    );
    assert!(
        scroll_p99 < 100.0,
        "6 列同屏滚动 p99 帧耗时应 < 100ms，实测 {scroll_p99:.2}ms（p50 {scroll_p50:.2}ms）"
    );
    assert!(
        switch_p99 < 150.0,
        "6 列切换 p99 帧耗时应 < 150ms，实测 {switch_p99:.2}ms（p50 {switch_p50:.2}ms）"
    );
}

// ---------------------------------------------------------------------------
// 9) 仓库列表 #87 联动：打开为分列真实行为（面板级）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn repo_list_open_split_action_adds_to_workbench_columns(cx: &mut TestAppContext) {
    init_app(cx);
    let fixture = repo_list_support::Fixture::new("columns-split-link");
    let hub = WorkspaceHub::with_config(fixture.state_dir.clone(), fixture.config());
    assert!(hub.add_root(&fixture.ws).expect("add root"));
    repo_list_support::wait_hub_repos(&hub, fixture.expected_repo_count(), Duration::from_secs(30));
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(fixture.temp.join("settings"), None),
        });
        install_workspace_hub(cx, Arc::clone(&hub));
    });

    let layout_dir = fixture.temp.join("layout");
    let mut window_handle = None;
    let (workbench, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        WorkbenchView::new(
            LayoutStore::new(layout_dir.clone()),
            vec![fixture.alpha.clone()],
            None,
            window,
            cx,
        )
    });
    let window_handle = window_handle.expect("window handle");
    cx.update_window_entity(&workbench, |workbench, window, cx| {
        workbench.set_columns_mode(true, window, cx);
    });
    let columns = cx.read(|cx| workbench.read(cx).columns_view().clone());
    cx.read(|cx| {
        let columns = columns.read(cx);
        assert!(columns.model().contains_path(&fixture.alpha));
    });
    // 通过仓库列表右键动作（带窗口）走 WorkbenchOpener：打开为分列 gamma。
    let panel = cx.update(|_window, cx| {
        let area = workbench.read(cx).tab_area(0).expect("tab 0 area").clone();
        ui_workbench::panels::RepoListPanelRegistry::entity(cx, area.entity_id())
            .expect("repo list panel")
    });
    cx.update_window_entity(&panel, |panel, window, cx| {
        assert!(
            panel
                .repo_list_view_mut()
                .apply_action_for_path_with_window(
                    &fixture.gamma,
                    RepoRowAction::OpenSplit,
                    window,
                    cx
                ),
            "分列动作应由 workbench 真实处理"
        );
    });
    cx.read(|cx| {
        let columns = columns.read(cx);
        assert!(columns.model().contains_path(&fixture.gamma));
        assert_eq!(columns.focused_path(), Some(fixture.gamma.as_path()));
        assert_eq!(
            columns.model().len(),
            2,
            "alpha（来自标签初始化）与 gamma（打开为分列）两列"
        );
        let notice = panel
            .read(cx)
            .repo_list_view()
            .notice()
            .expect("notice")
            .to_string();
        assert!(notice.contains("已加入分列视图"), "notice: {notice}");
    });
    render(cx, window_handle);
    assert!(visible_id(cx, window_handle, "column-header-0"));
    assert!(visible_id(cx, window_handle, "column-header-1"));
}
