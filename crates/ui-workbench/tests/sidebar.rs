//! Sidebar 集成测试（issue #17 验收）：
//! - 真实 git 仓库：本地分支 / 远程分支（按 remote 分组）/ 标签分组，
//!   HEAD 标记，annotated tag 用 peeled commit；
//! - GPUI Kit 虚拟 Tree：展开/折叠、过滤搜索、可见行断言；
//! - Commit Graph 联动：叶子点击 / 右键菜单（键盘操作）→ 跳转选中对应行
//!   （含 annotated tag peeled commit 精确命中）；
//! - 多标签：切标签触发 refs 刷新（后台线程，真实仓库）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use git_engine::Oid;
use gpui_kit::component::v_flex;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Context, ElementId, IntoElement, ParentElement as _, Render, Styled as _,
    TestAppContext, Window, div,
};
use ui_workbench::commit_graph::{CommitGraphSession, SessionRegistry};
use ui_workbench::panels::{CommitListPanel, SidebarPanel};
use ui_workbench::sidebar::{
    LOCAL_GROUP_ID, REMOTES_GROUP_ID, TAGS_GROUP_ID, leaf_id, remote_group_id,
};
use ui_workbench::{
    LayoutStore, SettingsGlobal, SettingsStore, WorkbenchView, tab_action_bindings,
};

// ---------------------------------------------------------------------------
// 真实 git 仓库夹具（git CLI；drop 时删除目录）
// ---------------------------------------------------------------------------

struct TestRepo {
    path: PathBuf,
}

impl TestRepo {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-sidebar-it-{name}-{}-{}",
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
        git(&path, &["config", "core.autocrlf", "false"]);
        Self { path }
    }

    fn commit(&self, file: &str, content: &str, message: &str) -> Oid {
        std::fs::write(self.path.join(file), content).expect("write file");
        git(&self.path, &["add", "."]);
        git(&self.path, &["commit", "-m", message, "-q"]);
        self.head()
    }

    fn head(&self) -> Oid {
        Oid::from_hex(git_out(&self.path, &["rev-parse", "HEAD"]).trim())
            .expect("oid from rev-parse")
    }

    fn session(&self) -> Arc<CommitGraphSession> {
        Arc::new(CommitGraphSession::open(&self.path).expect("open repo"))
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
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).expect("utf8")
}

/// 真实时间轮询（后台 refs 加载是真实 OS 线程；GPUI 测试时钟不推进它们）。
fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < timeout, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        cx.bind_keys(tab_action_bindings());
        cx.bind_keys(ui_workbench::preferences_key_bindings());
    });
}

/// 等后台 refs 加载完成并把快照推进 SidebarView（测试手工驱动同一 poll 入口）。
fn load_sidebar_refs(
    cx: &mut TestAppContext,
    panel: &gpui_kit::Entity<SidebarPanel>,
    session: &Arc<CommitGraphSession>,
) {
    wait_until("sidebar refs loaded", Duration::from_secs(10), || {
        let snap = session.refs_snapshot();
        !snap.loading && snap.refs.is_some()
    });
    cx.update_entity(panel, |panel, cx| {
        panel
            .sidebar_view_mut()
            .expect("sidebar view")
            .poll_refs(cx);
    });
}

/// 带两个子面板（Commit Graph + Sidebar）的测试根视图。
struct SplitRoot {
    commit: gpui_kit::Entity<CommitListPanel>,
    sidebar: gpui_kit::Entity<SidebarPanel>,
}

impl Render for SplitRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(self.commit.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(self.sidebar.clone()),
            )
    }
}

// ---------------------------------------------------------------------------
// 分组 / 展开折叠 / 过滤 / 渲染
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn sidebar_groups_real_refs_expands_collapses_and_filters(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("groups");
    let base = repo.commit("a.txt", "base\n", "base commit");
    let tip = repo.commit("b.txt", "tip\n", "second commit");
    git(&repo.path, &["branch", "feature/x", &base.to_string()]);
    git(
        &repo.path,
        &["update-ref", "refs/remotes/origin/main", &tip.to_string()],
    );
    git(
        &repo.path,
        &["update-ref", "refs/remotes/upstream/dev", &base.to_string()],
    );
    git(&repo.path, &["tag", "v0.1.0", &base.to_string()]);
    git(&repo.path, &["tag", "-a", "-m", "annotated", "v1.0.0", &base.to_string()]);

    let session = repo.session();
    let mut window_handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        SidebarPanel::with_session(window, cx, Arc::clone(&session))
    });
    load_sidebar_refs(cx, &panel, &session);

    // 分组正确性 + HEAD + annotated tag peeled。
    cx.read(|cx| {
        let panel = panel.read(cx);
        let view = panel.sidebar_view().expect("sidebar view");
        let data = view.data().expect("refs loaded");
        assert_eq!(data.local_count, 2);
        assert_eq!(data.remote_count, 2);
        assert_eq!(data.tag_count, 2);
        assert_eq!(data.total(), 6);
        let main = data.local.iter().find(|l| l.name == "main").unwrap();
        assert!(main.is_head, "当前分支 main 必须标 HEAD");
        assert!(!main.annotated);
        let feature = data
            .local
            .iter()
            .find(|l| l.name == "feature/x")
            .unwrap();
        assert!(!feature.is_head);
        let remotes: Vec<&str> = data.remotes.iter().map(|g| g.remote.as_str()).collect();
        assert_eq!(remotes, vec!["origin", "upstream"]);
        let origin_main = &data.remotes[0].leaves[0];
        assert_eq!(origin_main.name, "origin/main");
        assert_eq!(origin_main.display, "main");
        let annotated = data.tags.iter().find(|t| t.name == "v1.0.0").unwrap();
        assert!(annotated.annotated, "annotated tag 应被识别");
        assert_ne!(annotated.target, base, "annotated tag target 是 tag 对象");
        assert_eq!(annotated.commit, base, "annotated tag 用 peeled commit");
        let light = data.tags.iter().find(|t| t.name == "v0.1.0").unwrap();
        assert!(!light.annotated);
        assert_eq!(light.commit, base);
        // 状态栏汇总。
        let status = view.status().to_string();
        assert!(status.contains("本地 2"), "status: {status}");
        assert!(status.contains("远程 2"), "status: {status}");
        assert!(status.contains("标签 2"), "status: {status}");

        // 默认展开：三个顶层分组展开，remote 子分组折叠。
        let rows = view.visible_entries(cx);
        assert_eq!(rows.len(), 9, "默认可见行：3 本地 + 3 远程组 + 3 标签");
        let ids: Vec<&str> = rows.iter().map(|(id, ..)| id.as_str()).collect();
        assert!(ids.contains(&LOCAL_GROUP_ID));
        assert!(ids.contains(&REMOTES_GROUP_ID));
        assert!(ids.contains(&TAGS_GROUP_ID));
        assert!(ids.contains(&"ref:local:main"));
        assert!(ids.contains(&"ref:local:feature/x"));
        assert!(!ids.contains(&"ref:remote:origin/main"), "remote 子分组默认折叠");
        assert!(ids.contains(&"ref:tag:v1.0.0"));
    });

    // 渲染一帧（GPUI Kit 虚拟 Tree + 输入框 + 状态栏均在树里，不 panic）。
    let window_handle = window_handle.expect("window handle");
    cx.update_window(window_handle, |_root, window, cx| window.render_frame(cx))
        .expect("render frame");
    // ListItem 带稳定 ElementId，可在测试帧里按 id 找到叶子行。
    cx.update_window(window_handle, |_root, window, cx| {
        let row = window.find(ElementId::Name(leaf_id(
            git_engine::RefKind::LocalBranch,
            "main",
        )));
        assert!(row.visible(), "main 行应可见");
        window.render_frame(cx);
    })
    .expect("find main row");

    // 展开 origin 子分组 → 出现 origin/main；折叠本地分组 → 隐藏本地叶子。
    let origin_group_id = remote_group_id("origin").to_string();
    cx.update_entity(&panel, |panel, cx| {
        let view = panel.sidebar_view_mut().unwrap();
        view.toggle_group(&origin_group_id, cx);
    });
    cx.read(|cx| {
        let panel = panel.read(cx);
        let view = panel.sidebar_view().unwrap();
        let rows = view.visible_entries(cx);
        assert_eq!(rows.len(), 10);
        let origin_row = rows
            .iter()
            .find(|(id, ..)| id == "ref:remote:origin/main")
            .expect("展开 origin 后可见 origin/main");
        assert_eq!(origin_row.2, 2, "远程分支叶子深度为 2");
        assert!(view.is_expanded(&origin_group_id));
    });
    cx.update_entity(&panel, |panel, cx| {
        let view = panel.sidebar_view_mut().unwrap();
        view.toggle_group(LOCAL_GROUP_ID, cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).sidebar_view().unwrap();
        let rows = view.visible_entries(cx);
        assert_eq!(rows.len(), 8);
        assert!(!rows.iter().any(|(id, ..)| id.starts_with("ref:local:")));
        assert!(!view.is_expanded(LOCAL_GROUP_ID));
    });

    // 过滤：大小写不敏感子串；只保留命中分组并自动展开。
    cx.update_entity(&panel, |panel, cx| {
        panel
            .sidebar_view_mut()
            .unwrap()
            .set_filter("FEATURE", cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).sidebar_view().unwrap();
        assert_eq!(view.query(), "FEATURE");
        assert_eq!(view.matched(), 1);
        let rows = view.visible_entries(cx);
        let ids: Vec<&str> = rows.iter().map(|(id, ..)| id.as_str()).collect();
        assert_eq!(ids, vec![LOCAL_GROUP_ID, "ref:local:feature/x"]);
        assert!(view.status().to_string().contains("过滤中"));
    });

    // 按 remote 名称过滤命中远程分支并展开 remote 根 + remote 子分组。
    cx.update_entity(&panel, |panel, cx| {
        panel
            .sidebar_view_mut()
            .unwrap()
            .set_filter("origin/main", cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).sidebar_view().unwrap();
        assert_eq!(view.matched(), 1);
        let rows = view.visible_entries(cx);
        let ids: Vec<&str> = rows.iter().map(|(id, ..)| id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                REMOTES_GROUP_ID,
                remote_group_id("origin").as_ref(),
                "ref:remote:origin/main",
            ]
        );
    });

    // 清空过滤恢复全部 refs；默认展开状态仍保留（本地分组仍折叠）。
    cx.update_entity(&panel, |panel, cx| {
        panel.sidebar_view_mut().unwrap().set_filter("", cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).sidebar_view().unwrap();
        assert_eq!(view.matched(), 6);
        let rows = view.visible_entries(cx);
        assert!(!rows.iter().any(|(id, ..)| id == "ref:local:main"));
    });

    // 手动刷新：会话 hub 进入 loading 并重新加载完成。
    let rev_before = session.refs_snapshot().revision;
    cx.update_entity(&panel, |panel, cx| {
        panel.sidebar_view_mut().unwrap().refresh_refs(cx);
    });
    wait_until("refs refreshed", Duration::from_secs(10), || {
        let snap = session.refs_snapshot();
        snap.revision > rev_before && !snap.loading && snap.refs.is_some()
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.sidebar_view_mut().unwrap().poll_refs(cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).sidebar_view().unwrap();
        assert_eq!(view.loaded_refs_count(), 6);
    });

    // 过滤输入框：聚焦后真实键入（GPUI 键盘事件 → InputEvent::Change → 过滤）。
    let input = cx.read(|cx| {
        panel
            .read(cx)
            .sidebar_view()
            .expect("sidebar view")
            .input()
            .clone()
    });
    cx.update_window(window_handle, |_root, window, cx| {
        input.update(cx, |state, cx| state.focus(window, cx));
    })
    .expect("focus filter input");
    cx.update_window(window_handle, |_root, window, cx| {
        window.input("v1.0", cx);
    })
    .expect("type filter query");
    cx.read(|cx| {
        let view = panel.read(cx).sidebar_view().unwrap();
        assert_eq!(view.query(), "v1.0");
        assert_eq!(view.matched(), 1, "只有 v1.0.0 命中");
    });
}

// ---------------------------------------------------------------------------
// Commit Graph 联动：叶子点击 / 右键菜单键盘操作 → 跳转选中
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn sidebar_jump_click_and_context_menu_select_commit_rows(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("jump");
    let base = repo.commit("a.txt", "base\n", "base commit");
    let tip = repo.commit("b.txt", "tip\n", "second commit");
    git(&repo.path, &["branch", "feature", &tip.to_string()]);
    git(&repo.path, &["tag", "-a", "-m", "annotated", "v1.0.0", &base.to_string()]);
    git(
        &repo.path,
        &["update-ref", "refs/remotes/origin/main", &tip.to_string()],
    );

    let session = repo.session();
    // 真实提交流（#18）加载 2 条 commit（tip=row0, base=row1）。
    session.ensure_stream_started().expect("start commit stream");
    wait_until("commit stream loaded", Duration::from_secs(10), || {
        let snap = session.session().commit_snapshot();
        snap.is_complete() && snap.rows().len() >= 2
    });

    let mut window_handle = None;
    let (root, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        let commit = cx.new(|cx| CommitListPanel::with_session(window, cx, Arc::clone(&session)));
        let sidebar = cx.new(|cx| SidebarPanel::with_session(window, cx, Arc::clone(&session)));
        SplitRoot { commit, sidebar }
    });
    let (commit_panel, sidebar_panel) = cx.read(|cx| {
        let root = root.read(cx);
        (root.commit.clone(), root.sidebar.clone())
    });
    // 提交图刷新（手工驱动 #18 同一刷新入口）。
    cx.update_entity(&commit_panel, |panel, cx| {
        panel.graph_view_mut().unwrap().refresh(cx);
    });
    load_sidebar_refs(cx, &sidebar_panel, &session);
    cx.read(|cx| {
        let view = sidebar_panel.read(cx).sidebar_view().unwrap();
        let data = view.data().unwrap();
        let tag = data.tags.iter().find(|leaf| leaf.name == "v1.0.0").unwrap();
        assert!(tag.annotated && tag.commit == base && tag.target != base);
    });

    let tip_row = cx.read(|cx| {
        let panel = commit_panel.read(cx);
        let view = panel.graph_view().unwrap();
        let shared = view.shared().lock().unwrap();
        *shared.graph().hash_to_row().get(&tip).expect("tip row")
    });
    let base_row = cx.read(|cx| {
        let panel = commit_panel.read(cx);
        let view = panel.graph_view().unwrap();
        let shared = view.shared().lock().unwrap();
        *shared.graph().hash_to_row().get(&base).expect("base row")
    });
    assert_ne!(tip_row, base_row);

    // 真实左键点击叶子行：feature → tip 行（回调经 ListItem::on_click →
    // jump_to_leaf → JumpHub → CommitGraphView::apply_pending_jump）。
    let window_handle = window_handle.expect("window handle");
    cx.update_window(window_handle, |_root, window, cx| window.render_frame(cx))
        .expect("render frame before click");
    let feature_row_id = ElementId::Name(leaf_id(
        git_engine::RefKind::LocalBranch,
        "feature",
    ));
    cx.update_window(window_handle, |_root, window, cx| {
        window.click(feature_row_id.clone(), cx);
    })
    .expect("click feature row");
    cx.update_entity(&commit_panel, |panel, cx| {
        assert!(
            panel.graph_view_mut().unwrap().apply_pending_jump(cx),
            "跳转请求应被消费"
        );
    });
    cx.read(|cx| {
        let panel = commit_panel.read(cx);
        let view = panel.graph_view().unwrap();
        let shared = view.shared().lock().unwrap();
        assert_eq!(shared.selected(), Some(tip_row), "feature 应跳到其 tip 提交");
        let notice = view.notice().expect("jump notice").to_string();
        assert!(notice.contains("侧栏跳转 feature"), "notice: {notice}");
    });

    // annotated tag：v1.0.0 指向 base；真实点击行跳转必须使用 peeled commit（base 行）。
    cx.update_window(window_handle, |_root, window, cx| window.render_frame(cx))
        .expect("render frame before tag click");
    let tag_row_id = ElementId::Name(leaf_id(git_engine::RefKind::Tag, "v1.0.0"));
    cx.update_window(window_handle, |_root, window, cx| {
        window.click(tag_row_id.clone(), cx);
    })
    .expect("click tag row");
    cx.update_entity(&commit_panel, |panel, cx| {
        assert!(panel.graph_view_mut().unwrap().apply_pending_jump(cx));
    });
    cx.read(|cx| {
        let panel = commit_panel.read(cx);
        let view = panel.graph_view().unwrap();
        let shared = view.shared().lock().unwrap();
        assert_eq!(
            shared.selected(),
            Some(base_row),
            "annotated tag 应跳到 peeled commit（base）行"
        );
        let notice = view.notice().expect("jump notice").to_string();
        assert!(notice.contains("v1.0.0"), "notice: {notice}");
    });

    // 右键 feature 行 → 菜单打开（异步 defer，需 run_until_parked + 渲染）→
    // 键盘 down enter 触发默认启用项「在 Commit Graph 跳转」。
    cx.update_window(window_handle, |_root, window, cx| window.render_frame(cx))
        .expect("render frame before menu jump");
    cx.update_window(window_handle, |_root, window, cx| {
        window.right_click(feature_row_id.clone(), cx);
    })
    .expect("right click feature row");
    cx.run_until_parked();
    cx.update_window(window_handle, |_root, window, cx| window.render_frame(cx))
        .expect("render menu frame");
    // 菜单键盘操作：down 选中第一项（跳转），enter 触发。
    cx.update_window(window_handle, |_root, window, cx| {
        window.press("down", cx);
        window.press("enter", cx);
    })
    .expect("menu keyboard confirm");
    cx.run_until_parked();
    cx.update_entity(&commit_panel, |panel, cx| {
        assert!(
            panel.graph_view_mut().unwrap().apply_pending_jump(cx),
            "右键菜单跳转应发布请求"
        );
    });
    cx.read(|cx| {
        let panel = commit_panel.read(cx);
        let view = panel.graph_view().unwrap();
        let shared = view.shared().lock().unwrap();
        assert_eq!(shared.selected(), Some(tip_row), "右键菜单跳转应回到 feature tip 行");
    });

    // 右键 feature 行 → down down enter（第二项「复制名称」）→ 剪贴板有名称。
    cx.update_window(window_handle, |_root, window, cx| window.render_frame(cx))
        .expect("render frame before copy menu");
    cx.update_window(window_handle, |_root, window, cx| {
        window.right_click(feature_row_id.clone(), cx);
    })
    .expect("right click feature row");
    cx.run_until_parked();
    cx.update_window(window_handle, |_root, window, cx| window.render_frame(cx))
        .expect("render copy menu frame");
    cx.update_window(window_handle, |_root, window, cx| {
        window.press("down", cx);
        window.press("down", cx);
        window.press("enter", cx);
    })
    .expect("menu keyboard copy");
    cx.run_until_parked();
    cx.read(|cx| {
        let item = cx.read_from_clipboard().expect("clipboard item");
        assert_eq!(item.text().as_deref(), Some("feature"));
    });
    cx.read(|cx| {
        let view = sidebar_panel.read(cx).sidebar_view().unwrap();
        let notice = view.notice().expect("copy notice").to_string();
        assert!(notice.contains("已复制名称：feature"), "notice: {notice}");
    });
}

// ---------------------------------------------------------------------------
// 多标签：每标签 Sidebar 跟随活动标签仓库，切标签刷新
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn sidebar_follows_active_tab_and_refreshes_on_switch(cx: &mut TestAppContext) {
    init_app(cx);
    let repo_a = TestRepo::new("tabs-a");
    repo_a.commit("a.txt", "a\n", "a1");
    git(&repo_a.path, &["branch", "feature-a", "HEAD"]);
    let repo_b = TestRepo::new("tabs-b");
    repo_b.commit("b.txt", "b\n", "b1");
    git(&repo_b.path, &["tag", "v-b", "HEAD"]);
    git(&repo_b.path, &["tag", "v-b2", "HEAD"]);

    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(std::env::temp_dir().join("bosk-sidebar-it-settings"), None),
        });
    });

    let (view, cx) = cx.add_window_view(|window, cx| {
        WorkbenchView::new(
            LayoutStore::new(std::env::temp_dir().join("bosk-sidebar-it-layout")),
            vec![repo_a.path.clone(), repo_b.path.clone()],
            None,
            window,
            cx,
        )
    });

    let session_a = cx
        .update(|_window, cx| view.read(cx).session_at(0).cloned())
        .expect("session a");
    let session_b = cx
        .update(|_window, cx| view.read(cx).session_at(1).cloned())
        .expect("session b");
    assert_eq!(session_a.repo_path(), repo_a.path.as_path());
    assert_eq!(session_b.repo_path(), repo_b.path.as_path());

    // 两个标签各自 Sidebar 构建即加载 refs（真实后台线程）。
    wait_until("tab a refs loaded", Duration::from_secs(10), || {
        let snap = session_a.refs_snapshot();
        !snap.loading && snap.refs.is_some()
    });
    wait_until("tab b refs loaded", Duration::from_secs(10), || {
        let snap = session_b.refs_snapshot();
        !snap.loading && snap.refs.is_some()
    });
    let refs_a = session_a.refs_snapshot().refs.expect("refs a");
    let names_a: Vec<&str> = refs_a.iter().map(|r| r.name.as_str()).collect();
    assert!(names_a.contains(&"main"));
    assert!(names_a.contains(&"feature-a"));
    let refs_b = session_b.refs_snapshot().refs.expect("refs b");
    let names_b: Vec<&str> = refs_b.iter().map(|r| r.name.as_str()).collect();
    assert!(names_b.contains(&"v-b"));
    assert!(names_b.contains(&"v-b2"));
    assert!(!names_a.contains(&"v-b"), "两标签 refs 不串仓");

    // 切到标签 2（Ctrl+2）→ activate_tab 触发 session_b refs 刷新。
    let rev_b_before = session_b.refs_snapshot().revision;
    cx.simulate_keystrokes("ctrl-2");
    wait_until("tab b refs refreshed on switch", Duration::from_secs(10), || {
        let snap = session_b.refs_snapshot();
        snap.revision > rev_b_before && !snap.loading && snap.refs.is_some()
    });
    let active_path = cx.read(|cx| {
        view.read(cx)
            .active_session()
            .map(|session| session.repo_path().to_path_buf())
    });
    assert_eq!(active_path, Some(repo_b.path.clone()));
    cx.update(|_window, cx| {
        assert_eq!(SessionRegistry::len(cx), 2, "每标签一个会话条目，无泄漏");
    });
}

// ---------------------------------------------------------------------------
// 无会话占位（注册表缺失 / 打开失败路径）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn sidebar_without_session_shows_placeholder(cx: &mut TestAppContext) {
    init_app(cx);
    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        SidebarPanel::for_area(window, cx, None)
    });
    cx.update_window(handle.expect("window handle"), |_panel, window, cx| {
        window.render_frame(cx)
    })
    .expect("render placeholder frame");
    cx.read(|cx| {
        assert!(panel.read(cx).sidebar_view().is_none());
    });
}

#[gpui_kit::test]
fn sidebar_panel_releases_session_when_window_closes(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("drop");
    repo.commit("a.txt", "a\n", "a1");
    let session = repo.session();
    let weak = Arc::downgrade(&session);
    let (panel, cx) = cx.add_window_view(|window, cx| {
        SidebarPanel::with_session(window, cx, Arc::clone(&session))
    });
    load_sidebar_refs(cx, &panel, &session);
    assert!(weak.upgrade().is_some());

    // 关闭窗口 → 面板/视图释放（泵任务弱引用退出）→ 测试持有的最后引用 drop 后会话释放。
    drop(panel);
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    drop(session);
    assert!(
        weak.upgrade().is_none(),
        "窗口关闭后 Sidebar 不得泄漏会话引用（泵任务/后台线程）"
    );
}
