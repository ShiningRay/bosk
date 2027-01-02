//! 仓库列表面板 UI 集成测试（issue #87 验收）：
//! - GPUI 面板真实渲染 + 过滤输入 + 分组 / 排序 / 刷新按钮；
//! - 右键菜单：打开为全视图（真实打开 workbench 标签）、打开为分列（#50
//!   真实加入 workbench 分列视图）、从 Workspace 移除（持久化排除）；
//! - 添加 Workspace 根：内置目录浏览器选择 + 路径输入；
//! - 1,050 仓库 fixture 虚拟滚动帧耗时实测（R3：只渲染可视行）。

mod repo_list_support;

use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::dock::PanelId;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, SharedString, TestAppContext, VisualContext as _,
    VisualTestContext,
};
use repo_list_support::{Fixture, TempDir, find_entry, init_repo, wait_hub_repos};
use ui_workbench::panels::{RepoListPanel, RepoListPanelRegistry};
use ui_workbench::{
    LayoutStore, RootScanPhase, SettingsGlobal, SettingsStore, WorkbenchView, WorkspaceHub,
    WorkspaceHubConfig, WorkspaceStore, install_workspace_hub, register_workbench_panels,
    row_element_id, tab_action_bindings,
};
use workspace_scan::ScanConfig;

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        cx.bind_keys(tab_action_bindings());
        cx.bind_keys(ui_workbench::preferences_key_bindings());
    });
}

fn drive_view(cx: &mut VisualTestContext, panel: &gpui_kit::Entity<RepoListPanel>) {
    cx.update_entity(panel, |panel, cx| {
        panel.repo_list_view_mut().poll_hub(cx);
    });
}

fn wait_until_view(
    cx: &mut VisualTestContext,
    panel: &gpui_kit::Entity<RepoListPanel>,
    what: &str,
    timeout: Duration,
    mut pred: impl FnMut(&RepoListPanel) -> bool,
) {
    let started = Instant::now();
    loop {
        drive_view(cx, panel);
        if cx.read(|cx| pred(panel.read(cx))) {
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

fn right_click_row(cx: &mut VisualTestContext, window_handle: AnyWindowHandle, row: usize) {
    let id = ElementId::Name(SharedString::from(row_element_id(row)));
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
        assert!(
            window.find(id.clone()).visible(),
            "right-click target {id:?} 应可见"
        );
    })
    .expect("render before right click");
    cx.update_window(window_handle, |_root, window, cx| {
        window.right_click(id, cx);
    })
    .expect("right click row");
    cx.run_until_parked();
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("render menu frame");
}

fn press_menu(cx: &mut VisualTestContext, window_handle: AnyWindowHandle, downs: usize) {
    cx.update_window(window_handle, |_root, window, cx| {
        for _ in 0..downs {
            window.press("down", cx);
        }
        window.press("enter", cx);
    })
    .expect("menu keyboard confirm");
    cx.run_until_parked();
}

// ---------------------------------------------------------------------------
// 1) 过滤 / 分组 / 排序 / 刷新 / 右键菜单（面板级）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn repo_list_panel_filters_groups_sorts_refreshes_and_context_menu(cx: &mut TestAppContext) {
    init_app(cx);
    let fixture = Fixture::new("panel-ui");
    let hub = WorkspaceHub::with_config(fixture.state_dir.clone(), fixture.config());
    assert!(hub.add_root(&fixture.ws).expect("add fixture root"));
    wait_hub_repos(&hub, fixture.expected_repo_count(), Duration::from_secs(30));

    let mut window_handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        RepoListPanel::with_hub(Arc::clone(&hub), window, cx)
    });
    let window_handle = window_handle.expect("window handle");
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("initial render");

    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        assert_eq!(view.total(), 5);
        assert_eq!(view.row_count(), 5);
        assert!(!view.group_by_dir());
        assert_eq!(view.sort(), ui_workbench::RepoSort::Name);
        let alpha = find_entry(view.entries(), "alpha");
        assert_eq!(alpha.status.branch.as_deref(), Some("main"));
        assert_eq!(alpha.status.ahead, Some(1));
        assert_eq!(alpha.status.behind, Some(1));
        assert_eq!(alpha.status.dirty, Some(2));
        let main = find_entry(view.entries(), "main");
        assert_eq!(main.submodules, vec!["libs/sub".to_string()]);
        let wt = find_entry(view.entries(), "main-wt");
        assert_eq!(wt.kind, workspace_scan::RepoKind::Worktree);
    });

    // 过滤输入框：真实键入（GPUI 键盘事件 → InputEvent::Change）。
    let input = cx.read(|cx| panel.read(cx).repo_list_view().input().clone());
    cx.update_window(window_handle, |_root, window, cx| {
        input.update(cx, |state, cx| state.focus(window, cx));
    })
    .expect("focus filter input");
    cx.update_window(window_handle, |_root, window, cx| {
        window.input("gamma", cx);
    })
    .expect("type filter");
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        assert_eq!(view.query(), "gamma");
        assert_eq!(view.matched(), 1);
        assert_eq!(view.row_count(), 1);
    });
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
        let row = window.find(ElementId::Name(SharedString::from(row_element_id(0))));
        assert!(row.visible(), "过滤后的 gamma 行应可见");
    })
    .expect("render filtered frame");

    // 清空过滤按钮（真实点击）。
    cx.update_window(window_handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("repo-list-clear-filter")),
            cx,
        );
    })
    .expect("click clear filter");
    cx.run_until_parked();
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("render after clear");
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        assert_eq!(view.query(), "");
        assert_eq!(view.matched(), 5);
        assert_eq!(view.row_count(), 5);
    });

    // 分组按钮（真实点击）：分组行参与虚拟列表。
    cx.update_window(window_handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("repo-list-group-toggle")),
            cx,
        );
    })
    .expect("click group toggle");
    cx.run_until_parked();
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("render grouped frame");
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        assert!(view.group_by_dir());
        assert_eq!(view.group_count(), 3);
        assert_eq!(view.row_count(), 8, "3 分组头 + 5 仓库行");
        assert!(matches!(
            view.row_at(0),
            Some(ui_workbench::RepoListRow::Group(_))
        ));
    });
    cx.update_window(window_handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("repo-list-group-toggle")),
            cx,
        );
    })
    .expect("click group toggle off");
    cx.run_until_parked();
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        assert!(!view.group_by_dir());
        assert_eq!(view.row_count(), 5);
    });

    // 排序按钮（真实点击循环 name → path → status → name）。
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
        for _ in 0..3 {
            window.click(ElementId::Name(SharedString::from("repo-list-sort")), cx);
            window.render_frame(cx);
        }
    })
    .expect("cycle sort");
    cx.run_until_parked();
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        assert_eq!(view.sort(), ui_workbench::RepoSort::Name);
        assert!(matches!(
            view.row_at(0),
            Some(ui_workbench::RepoListRow::Repo(entry)) if entry.name == "alpha"
        ));
    });

    // 刷新按钮：新增仓库 delta，仅手动刷新（watcher 在测试配置关闭）。
    let delta = fixture.ws.join("delta");
    init_repo(&delta);
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
        window.click(ElementId::Name(SharedString::from("repo-list-refresh")), cx);
    })
    .expect("click refresh");
    wait_until_view(
        cx,
        &panel,
        "manual refresh shows delta",
        Duration::from_secs(20),
        |panel| {
            let view = panel.repo_list_view();
            view.total() == 6
                && !view.is_busy()
                && find_entry(view.entries(), "delta").status.is_ready()
        },
    );
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("render after refresh");

    // 右键菜单：打开为全视图（无 workbench 时明确提示）、打开为分列（无 workbench
    // 时同样明确提示，不改变列表）、
    // 从 Workspace 移除（持久化排除，但不删除磁盘目录）。
    let gamma_row = cx.read(|cx| panel.read(cx).repo_list_view().row_index_of(&fixture.gamma));
    assert!(gamma_row.is_some());
    let gamma_row = gamma_row.unwrap();
    right_click_row(cx, window_handle, gamma_row);
    press_menu(cx, window_handle, 1);
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        let notice = view.notice().expect("open full view notice").to_string();
        assert!(
            notice.contains("未找到可用的 workbench 窗口"),
            "notice: {notice}"
        );
    });

    // menu second item：打开为分列（无 workbench 窗口：明确提示，不改变列表）。
    right_click_row(cx, window_handle, gamma_row);
    press_menu(cx, window_handle, 2);
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        let notice = view.notice().expect("open split notice").to_string();
        assert!(
            notice.contains("未找到可用的 workbench 窗口"),
            "notice: {notice}"
        );
        assert_eq!(view.total(), 6, "无 workbench 窗口时不改变列表");
    });

    // menu third item：从 Workspace 移除。
    right_click_row(cx, window_handle, gamma_row);
    press_menu(cx, window_handle, 3);
    wait_until_view(
        cx,
        &panel,
        "remove gamma from workspace",
        Duration::from_secs(10),
        |panel| {
            let view = panel.repo_list_view();
            view.total() == 5 && view.entries().iter().all(|entry| entry.name != "gamma")
        },
    );
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        let notice = view.notice().expect("remove notice").to_string();
        assert!(notice.contains("已从 Workspace 移除"), "notice: {notice}");
    });
    let store = WorkspaceStore::load(&fixture.state_dir).expect("load store");
    assert!(store.is_excluded(&fixture.gamma), "排除项应持久化");
    assert!(fixture.gamma.is_dir(), "移除不删除磁盘目录");

    drop(panel);
    drop(hub);
}

// ---------------------------------------------------------------------------
// 2) 添加 Workspace 根：内置目录浏览器 + 路径输入
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn repo_list_panel_adds_workspace_roots_via_browser_and_input(cx: &mut TestAppContext) {
    init_app(cx);
    let temp = TempDir::new("add-root");
    let ws_a = temp.join("ws-a");
    fs::create_dir_all(ws_a.join("aaa")).expect("ws-a/aaa");
    fs::create_dir_all(ws_a.join("bbb")).expect("ws-a/bbb");
    init_repo(&ws_a.join("aaa").join("repo-one"));
    let ws_b = temp.join("ws-b");
    init_repo(&ws_b.join("repo-two"));
    let state_dir = temp.join("state");
    fs::create_dir_all(&state_dir).expect("state");
    let hub = WorkspaceHub::with_config(
        state_dir.clone(),
        WorkspaceHubConfig {
            watch_enabled: false,
            status_refresh_min_interval: Duration::from_millis(50),
            ..WorkspaceHubConfig::default()
        },
    );

    let mut window_handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        RepoListPanel::with_hub(Arc::clone(&hub), window, cx)
    });
    let window_handle = window_handle.expect("window handle");
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("render empty panel");
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        assert_eq!(view.total(), 0);
        assert!(!view.show_add_root());
    });

    // 打开添加面板 → 目录浏览器进入 aaa → 上一级 → 选择当前目录 ws-a。
    cx.update_window(window_handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("repo-list-add-root")),
            cx,
        );
        window.render_frame(cx);
    })
    .expect("click add root");
    cx.run_until_parked();
    cx.read(|cx| assert!(panel.read(cx).repo_list_view().show_add_root()));
    cx.update_entity(&panel, |panel, cx| {
        panel.repo_list_view_mut().browse_to(&ws_a, cx);
    });
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("render add panel");
    let first_dir = cx.read(|cx| panel.read(cx).repo_list_view().browse_dirs()[0].clone());
    assert_eq!(
        first_dir.file_name().and_then(|n| n.to_str()),
        Some("aaa"),
        "目录按名称排序"
    );
    cx.update_window(window_handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("repo-list-browse-dir-0")),
            cx,
        );
        window.render_frame(cx);
    })
    .expect("click subdirectory");
    cx.run_until_parked();
    assert!(
        cx.read(|cx| panel.read(cx).repo_list_view().browse_path().to_path_buf())
            == ws_a.join("aaa")
    );
    cx.update_window(window_handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("repo-list-browse-up")),
            cx,
        );
    })
    .expect("click browse up");
    cx.run_until_parked();
    assert!(cx.read(|cx| panel.read(cx).repo_list_view().browse_path().to_path_buf()) == ws_a);
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
        window.click(
            ElementId::Name(SharedString::from("repo-list-browse-select")),
            cx,
        );
    })
    .expect("click select current dir");
    wait_until_view(
        cx,
        &panel,
        "workspace root ws-a scanned",
        Duration::from_secs(20),
        |panel| {
            let view = panel.repo_list_view();
            view.total() == 1
                && !view.is_busy()
                && find_entry(view.entries(), "repo-one").status.is_ready()
        },
    );
    cx.read(|cx| assert!(!panel.read(cx).repo_list_view().show_add_root()));

    // 路径输入添加第二个根 ws-b。
    cx.update_window(window_handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("repo-list-add-root")),
            cx,
        );
        window.render_frame(cx);
    })
    .expect("open add panel again");
    cx.run_until_parked();
    let add_input = cx.read(|cx| panel.read(cx).repo_list_view().add_root_input().clone());
    cx.update_window(window_handle, |_root, window, cx| {
        add_input.update(cx, |state, cx| state.focus(window, cx));
    })
    .expect("focus add input");
    cx.update_window(window_handle, |_root, window, cx| {
        window.input(ws_b.to_string_lossy().as_ref(), cx);
    })
    .expect("type root path");
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
        window.click(
            ElementId::Name(SharedString::from("repo-list-add-confirm")),
            cx,
        );
    })
    .expect("click confirm add");
    wait_until_view(
        cx,
        &panel,
        "second workspace root added",
        Duration::from_secs(20),
        |panel| {
            let view = panel.repo_list_view();
            view.snapshot().roots.len() == 2
                && view.total() == 2
                && !view.is_busy()
                && view
                    .entries()
                    .iter()
                    .any(|entry| entry.name == "repo-two" && entry.status.is_ready())
        },
    );
    let store = WorkspaceStore::load(&state_dir).expect("store");
    assert_eq!(store.roots.len(), 2);

    // 无效路径：给出错误提示且不新增根。
    cx.update_window(window_handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("repo-list-add-root")),
            cx,
        );
        window.render_frame(cx);
    })
    .expect("open add panel for invalid path");
    cx.run_until_parked();
    let add_input = cx.read(|cx| panel.read(cx).repo_list_view().add_root_input().clone());
    cx.update_window(window_handle, |_root, window, cx| {
        add_input.update(cx, |state, cx| state.set_value("", window, cx));
        window.render_frame(cx);
        add_input.update(cx, |state, cx| {
            state.set_value(
                temp.join("missing-dir").to_string_lossy().as_ref(),
                window,
                cx,
            )
        });
        window.render_frame(cx);
        window.click(
            ElementId::Name(SharedString::from("repo-list-add-confirm")),
            cx,
        );
    })
    .expect("submit invalid root path");
    cx.run_until_parked();
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        assert!(
            view.notice()
                .map(|notice| notice.contains("目录不存在"))
                .unwrap_or(false),
            "notice: {:?}",
            view.notice()
        );
        assert_eq!(view.snapshot().roots.len(), 2);
    });

    drop(panel);
    drop(hub);
}

// ---------------------------------------------------------------------------
// 3) 打开为全视图：在真实 Workbench 中打开仓库标签 + 从 Workspace 移除
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn repo_list_context_menu_opens_workbench_tab_and_removes_repo(cx: &mut TestAppContext) {
    init_app(cx);
    let fixture = Fixture::new("workbench-open");
    let hub = WorkspaceHub::with_config(fixture.state_dir.clone(), fixture.config());
    assert!(hub.add_root(&fixture.ws).expect("add fixture root"));
    wait_hub_repos(&hub, fixture.expected_repo_count(), Duration::from_secs(30));
    let dummy_temp = TempDir::new("dummy-repo");
    let dummy = dummy_temp.join("dummy");
    init_repo(&dummy);
    let layout_dir = fixture.temp.join("layout");
    let settings_dir = fixture.temp.join("settings");

    let mut window_handle = None;
    let (workbench, cx) = {
        cx.update(|cx| {
            cx.bind_keys(ui_workbench::preferences_key_bindings());
            register_workbench_panels(cx);
            install_workspace_hub(cx, Arc::clone(&hub));
            cx.set_global(SettingsGlobal {
                store: SettingsStore::new(settings_dir.clone(), Some(dummy.clone())),
            });
        });
        cx.add_window_view(|window, cx| {
            window_handle = Some(window.window_handle());
            WorkbenchView::new(
                LayoutStore::new(layout_dir.clone()),
                vec![dummy.clone()],
                None,
                window,
                cx,
            )
        })
    };
    let window_handle = window_handle.expect("window handle");

    // 取 tab 0 的仓库列表面板，并在 dock 中选中 RepoListPanel 标签使其真正渲染。
    let (panel, area) = cx.update(|_window, cx| {
        let area = workbench.read(cx).tab_area(0).expect("tab 0 area").clone();
        let area_id = area.entity_id();
        let panel = RepoListPanelRegistry::entity(cx, area_id).expect("repo list panel registered");
        (panel, area)
    });
    cx.update_window_entity(&area, |area, window, cx| {
        let panel_id = PanelId::from(panel.entity_id());
        area.select_panel(panel_id, window, cx);
    });
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("render workbench with repo list tab");
    drive_view(cx, &panel);
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        assert_eq!(view.total(), 5);
        assert_eq!(view.snapshot().roots.len(), 1);
    });

    // 右键 beta → 第三项「从 Workspace 移除」。
    let beta_row = cx.read(|cx| panel.read(cx).repo_list_view().row_index_of(&fixture.beta));
    let beta_row = beta_row.expect("beta row");
    right_click_row(cx, window_handle, beta_row);
    // 确认菜单打开后执行键盘选择。
    press_menu(cx, window_handle, 3);
    wait_until_view(
        cx,
        &panel,
        "beta removed from workspace",
        Duration::from_secs(10),
        |panel| {
            let view = panel.repo_list_view();
            view.total() == 4 && view.entries().iter().all(|entry| entry.name != "beta")
        },
    );
    let store = WorkspaceStore::load(&fixture.state_dir).expect("load store");
    assert!(store.is_excluded(&fixture.beta));
    assert!(fixture.beta.is_dir());

    // 右键 gamma → 第一项「打开为全视图」→ Workbench 新增该仓库标签并激活。
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("render after remove");
    let gamma_row = cx
        .read(|cx| panel.read(cx).repo_list_view().row_index_of(&fixture.gamma))
        .expect("gamma row");
    right_click_row(cx, window_handle, gamma_row);
    press_menu(cx, window_handle, 1);
    cx.read(|cx| {
        let paths = workbench.read(cx).tab_paths();
        assert!(
            paths.iter().any(|path| path == &fixture.gamma),
            "打开为全视图应实际打开仓库标签：{paths:?}"
        );
        assert_eq!(paths.len(), 2);
        assert_eq!(workbench.read(cx).active_tab(), 1, "新打开标签应激活");
        let notice = panel
            .read(cx)
            .repo_list_view()
            .notice()
            .expect("open notice")
            .to_string();
        assert!(
            notice.contains("已在 workbench 打开标签"),
            "notice: {notice}"
        );
    });

    // 右键 alpha → 第二项「打开为分列」（#50）：真实加入分列视图并聚焦该列，
    // 不新增标签。
    // 先切回 dummy 标签（tab 0），让仓库列表面板重新渲染（右键目标行可见）。
    cx.update_window(window_handle, |_root, window, cx| {
        let ix = workbench.update(cx, |workbench, cx| {
            workbench.open_repo_tab(dummy.clone(), window, cx)
        });
        assert_eq!(ix, 0, "切回 dummy 标签");
        window.render_frame(cx);
    })
    .expect("switch back to dummy tab");
    cx.run_until_parked();
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("render before split");
    let alpha_row = cx
        .read(|cx| panel.read(cx).repo_list_view().row_index_of(&fixture.alpha))
        .expect("alpha row");
    right_click_row(cx, window_handle, alpha_row);
    press_menu(cx, window_handle, 2);
    cx.read(|cx| {
        let workbench = workbench.read(cx);
        assert!(workbench.columns_mode(), "打开为分列应切到分列视图模式");
        let columns = workbench.columns_view().read(cx);
        assert_eq!(columns.model().len(), 1, "alpha 加入分列视图为一列");
        assert!(
            columns.model().contains_path(&fixture.alpha),
            "分列仓库集合应包含 alpha"
        );
        assert_eq!(columns.focused_path(), Some(fixture.alpha.as_path()));
        assert_eq!(
            workbench.tab_paths().len(),
            2,
            "打开为分列不新增标签列表条目"
        );
        let notice = panel
            .read(cx)
            .repo_list_view()
            .notice()
            .expect("split notice")
            .to_string();
        assert!(notice.contains("已加入分列视图"), "split notice: {notice}");
    });
    // 分列刷新后原标签 / 面板流程仍可用：关闭列后回到标签模式。
    cx.update_window(window_handle, |_root, window, cx| {
        let columns = workbench.read(cx).columns_view().clone();
        columns.update(cx, |columns, cx| {
            assert!(columns.close_column(0, window, cx));
        });
        workbench.update(cx, |workbench, cx| {
            workbench.set_columns_mode(false, window, cx);
        });
    })
    .expect("close split column and return to tabs");
    cx.read(|cx| {
        assert!(!workbench.read(cx).columns_mode());
        assert_eq!(workbench.read(cx).columns_view().read(cx).model().len(), 0);
    });

    drop(panel);
    drop(workbench);
    drop(hub);
}

// ---------------------------------------------------------------------------
// 4) 1,050 仓库 fixture 虚拟滚动帧耗时（R3：只渲染可视行）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn repo_list_large_fixture_virtual_scroll_measures_frames(cx: &mut TestAppContext) {
    init_app(cx);
    const REPOS: usize = 1050;
    let temp = TempDir::new("large-fixture");
    let root = temp.join("ws");
    fs::create_dir_all(&root).expect("create large ws");
    for ix in 0..REPOS {
        let repo = root.join(format!("repo-{ix:04}"));
        fs::create_dir_all(repo.join(".git")).expect("create repo .git");
    }
    let state_dir = temp.join("state");
    let hub = WorkspaceHub::with_config(
        state_dir,
        WorkspaceHubConfig {
            scan_config: ScanConfig {
                concurrency: 8,
                ..ScanConfig::default()
            },
            watch_enabled: false,
            status_enabled: false,
            ..WorkspaceHubConfig::default()
        },
    );
    assert!(hub.add_root(&root).expect("add large root"));
    let ready_started = Instant::now();
    let snapshot = wait_hub_repos(&hub, REPOS, Duration::from_secs(60));
    let scan_ready_ms = ready_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(snapshot.repos.len(), REPOS);
    assert_eq!(snapshot.roots[0].phase, RootScanPhase::Ready);

    let mut window_handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        RepoListPanel::with_hub(Arc::clone(&hub), window, cx)
    });
    let window_handle = window_handle.expect("window handle");
    cx.update_window(window_handle, |_root, window, cx| {
        window.render_frame(cx);
    })
    .expect("initial large render");
    cx.read(|cx| {
        let view = panel.read(cx).repo_list_view();
        assert_eq!(view.total(), REPOS);
        assert_eq!(view.row_count(), REPOS);
        assert_eq!(view.rows().len(), REPOS);
    });

    // 过滤 / 分组投影耗时（1,050 行）。
    let entries = cx.read(|cx| panel.read(cx).repo_list_view().entries().to_vec());
    let filter_started = Instant::now();
    let filtered = ui_workbench::build_repo_projection(
        &entries,
        &ui_workbench::RepoListOptions {
            query: "repo-099".to_string(),
            group_by_dir: true,
            sort: ui_workbench::RepoSort::Status,
        },
    );
    let filter_ms = filter_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(filtered.matched_repos, 10, "repo-099x 共 10 条");
    assert_eq!(filtered.group_count, 1, "1,050 个仓库都在根目录分组下");

    // 等待虚拟列表完成布局（max_offset > 0）。
    let mut max_y = 0.0f32;
    let mut current = 0.0f32;
    for _ in 0..20 {
        let state = cx.read(|cx| {
            let view = panel.read(cx).repo_list_view();
            let handle = view.list().read(cx).scroll_handle().base_handle();
            (
                f32::from(handle.max_offset().y),
                -f32::from(handle.offset().y),
            )
        });
        max_y = state.0;
        current = state.1;
        if max_y > 0.0 {
            break;
        }
        cx.update_window(window_handle, |_root, window, cx| {
            window.render_frame(cx);
        })
        .expect("layout frame");
    }
    assert!(
        max_y > 10_000.0,
        "1,050 行虚拟列表应有大滚动范围，max_y={max_y}"
    );

    // 连续脚本化滚动：每帧移动 ~max_y/80，采样渲染帧耗时与单帧渲染行数。
    const STEPS: usize = 80;
    let step = (max_y / STEPS as f32).max(48.0);
    let mut frame_ms = Vec::new();
    let mut rendered_per_frame = Vec::new();
    let mut frames = 0usize;
    for _ in 0..(STEPS + 4) {
        let target = (current + step).min(max_y);
        if target <= current {
            break;
        }
        let before = cx.read(|cx| panel.read(cx).repo_list_view().rendered_rows());
        let handle = cx.read(|cx| {
            panel
                .read(cx)
                .repo_list_view()
                .list()
                .read(cx)
                .scroll_handle()
                .base_handle()
                .clone()
        });
        handle.set_offset(gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(-target)));
        let frame_started = Instant::now();
        cx.update_window(window_handle, |_root, window, cx| {
            window.render_frame(cx);
        })
        .expect("scroll frame");
        let elapsed_ms = frame_started.elapsed().as_secs_f64() * 1000.0;
        let after = cx.read(|cx| panel.read(cx).repo_list_view().rendered_rows());
        frame_ms.push(elapsed_ms);
        rendered_per_frame.push(after.saturating_sub(before));
        frames += 1;
        current = target;
    }
    assert!(frames >= 40, "应采到足够滚动帧，实际 {frames}");
    assert_eq!(current, max_y, "滚动应覆盖到底部");
    let mut sorted = frame_ms.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = sorted[sorted.len() / 2];
    let p99 = sorted[((sorted.len() as f64 - 1.0) * 0.99).round() as usize];
    let max_rows = rendered_per_frame.iter().copied().max().unwrap_or(0);
    let total_rows_rendered: u64 = rendered_per_frame.iter().sum();
    eprintln!(
        "REPOLISTBENCH repos={REPOS} rows={} scan_ready_ms={scan_ready_ms:.1} filter_ms={filter_ms:.2} \
         scroll_frames={frames} distance_px={max_y:.0} frame_p50_ms={p50:.2} frame_p99_ms={p99:.2} \
         max_rendered_rows_per_frame={max_rows} total_rendered_rows={total_rows_rendered}",
        REPOS
    );
    assert!(
        p99 < 100.0,
        "虚拟滚动 p99 帧耗时应 < 100ms，实测 {p99:.2}ms（p50 {p50:.2}ms）"
    );
    assert!(
        max_rows < 100,
        "虚拟列表单帧只应渲染可视行（<100），实测 {max_rows}（总行数 {REPOS}）"
    );
    // 所有 1,050 行均为真实扫描结果，可定位首尾行。
    assert_eq!(
        cx.read(|cx| panel.read(cx).repo_list_view().entries().len()),
        REPOS
    );

    drop(panel);
    drop(hub);
}
