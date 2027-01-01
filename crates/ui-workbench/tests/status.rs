//! Status 面板集成测试（issue #20 验收）：
//! - 真实 git 仓库：staged / unstaged / untracked / rename / unmerged 场景，
//!   `GitEngine::status()`（默认 Gix）与 `status_with(GitCli)` 输出与
//!   `git status --porcelain=v2 -z` 字段集合逐条一致（含 rename orig_path）；
//! - 分组逻辑：已暂存 / 未暂存 / 未跟踪 / 冲突 + 字母 + rename 展示；
//! - GPUI 面板：后台加载 → 虚拟列表渲染 → 手动刷新按钮（真实点击）；
//! - watcher 刷新链路：改文件 → 800ms 防抖批次 → 后台重扫 → 列表更新；
//! - 多标签：仅活动标签监听；切标签停旧启新并刷新；关闭窗口停止监听。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use git_engine::{
    GitEngine as _, StatusImpl, StatusKind, StatusState, compare_status_sets, open,
    parse_porcelain_v2,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, SharedString, TestAppContext};
use ui_workbench::commit_graph::{CommitGraphSession, SessionRegistry};
use ui_workbench::panels::StatusPanel;
use ui_workbench::{
    FlatRow, LayoutStore, SettingsGlobal, SettingsStore, StatusGroup, StatusViewData, WorkbenchView,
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
            "bosk-status-it-{name}-{}-{}",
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

    fn commit_file(&self, file: &str, content: &str, message: &str) {
        write(&self.path, file, content);
        git(&self.path, &["add", "."]);
        git(&self.path, &["commit", "-m", message, "-q"]);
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

fn git_any(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git")
        .status
        .success()
}

fn write(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir -p");
    }
    std::fs::write(path, content).expect("write file");
}

/// 直接跑系统 `git status --porcelain=v2 -z` 并用 git-engine 的解析器作为
/// 字段对照基准。
fn git_porcelain_v2_reference(dir: &Path) -> Vec<git_engine::StatusEntry> {
    let out = Command::new("git")
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=normal",
        ])
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git status");
    assert!(
        out.status.success(),
        "git status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    parse_porcelain_v2(&out.stdout).expect("parse porcelain v2")
}

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        cx.bind_keys(ui_workbench::tab_action_bindings());
        cx.bind_keys(ui_workbench::preferences_key_bindings());
    });
}

fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < timeout, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_status_loaded(session: &Arc<CommitGraphSession>, what: &str) {
    wait_until(what, Duration::from_secs(10), || {
        let snap = session.status_snapshot();
        !snap.loading && snap.entries.is_some()
    });
}

/// 基础脏区场景：staged M/A/D/R + unstaged M/D + untracked（空格 / 折叠目录）。
fn scenario_dirty(repo: &TestRepo) {
    let dir = &repo.path;
    for (rel, content) in [
        ("base.txt", "base\n"),
        ("mod.txt", "mod v1\n"),
        ("kill.txt", "kill me\n"),
        ("ren-old.txt", "renamed content\n"),
        ("sub/deep.txt", "deep\n"),
    ] {
        write(dir, rel, content);
    }
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "init", "-q"]);

    write(dir, "base.txt", "base edited\n");
    git(dir, &["add", "base.txt"]); // staged M
    write(dir, "mod.txt", "mod v2\n"); // unstaged M
    git(dir, &["rm", "-q", "kill.txt"]); // staged D
    git(dir, &["mv", "ren-old.txt", "ren-new.txt"]); // staged R
    write(dir, "staged-new.txt", "new\n");
    git(dir, &["add", "staged-new.txt"]); // staged A
    std::fs::remove_file(dir.join("sub/deep.txt")).expect("rm worktree file"); // unstaged D
    write(dir, "untracked file.txt", "u\n");
    write(dir, "newdir/inside.txt", "nested\n"); // 折叠目录 `newdir/`
}

// ---------------------------------------------------------------------------
// 与 git status --porcelain=v2 字段一致（含 rename）
// ---------------------------------------------------------------------------

#[test]
fn status_entries_match_porcelain_v2_and_grouping() {
    let repo = TestRepo::new("parity");
    scenario_dirty(&repo);
    let reference = git_porcelain_v2_reference(&repo.path);
    assert!(
        reference.iter().any(|e| e.path == "ren-new.txt"),
        "参考输出应包含 rename"
    );

    let engine = open(&repo.path).expect("open engine");
    for (label, backend) in [("gix", StatusImpl::Gix), ("git-cli", StatusImpl::GitCli)] {
        let entries = engine
            .status_with(backend)
            .unwrap_or_else(|err| panic!("{label} status: {err}"));
        let diff = compare_status_sets(&entries, &reference);
        assert!(
            diff.is_empty(),
            "{label} 与 porcelain v2 字段不一致：only_engine={:?} only_reference={:?}",
            diff.only_in_a,
            diff.only_in_b
        );
        assert_eq!(
            diff.identical,
            reference.len(),
            "{label}: 一致条目数应等于参考条目数"
        );
        assert_eq!(entries.len(), reference.len(), "{label}: 条目数");

        // 关键字段显式断言（含 rename orig_path）。
        let renamed = entries
            .iter()
            .find(|e| e.path == "ren-new.txt")
            .unwrap_or_else(|| panic!("{label}: missing rename entry"));
        assert_eq!(renamed.kind, StatusKind::Renamed);
        assert_eq!(renamed.index, Some(StatusState::Renamed));
        assert_eq!(renamed.worktree, None);
        assert_eq!(renamed.orig_path.as_deref(), Some("ren-old.txt"));

        let staged_mod = entries.iter().find(|e| e.path == "base.txt").unwrap();
        assert_eq!(staged_mod.index, Some(StatusState::Modified));
        assert_eq!(staged_mod.worktree, None);

        let staged_add = entries.iter().find(|e| e.path == "staged-new.txt").unwrap();
        assert_eq!(staged_add.index, Some(StatusState::Added));
        assert_eq!(staged_add.kind, StatusKind::Added);

        let staged_del = entries.iter().find(|e| e.path == "kill.txt").unwrap();
        assert_eq!(staged_del.index, Some(StatusState::Deleted));

        let unstaged_mod = entries.iter().find(|e| e.path == "mod.txt").unwrap();
        assert_eq!(unstaged_mod.index, None);
        assert_eq!(unstaged_mod.worktree, Some(StatusState::Modified));

        let unstaged_del = entries.iter().find(|e| e.path == "sub/deep.txt").unwrap();
        assert_eq!(unstaged_del.worktree, Some(StatusState::Deleted));

        let untracked = entries
            .iter()
            .find(|e| e.path == "untracked file.txt")
            .expect("untracked with space");
        assert_eq!(untracked.kind, StatusKind::Untracked);
        assert_eq!(untracked.index, None);
        assert_eq!(untracked.worktree, None);
        assert!(entries.iter().any(|e| e.path == "newdir/"));

        // 分组投影与原始字段一致。
        let data = StatusViewData::from_entries(&entries);
        let counts = data.counts();
        assert_eq!(counts.staged, 4, "{label}: staged = M/A/D/R");
        assert_eq!(counts.unstaged, 2, "{label}: unstaged = M/D");
        assert_eq!(counts.untracked, 2, "{label}: untracked file + folded dir");
        assert_eq!(counts.unmerged, 0);
        assert_eq!(counts.total_entries, reference.len());
        assert!(
            data.staged
                .iter()
                .any(|r| r.path == "base.txt" && r.letter == "M")
        );
        assert!(
            data.staged
                .iter()
                .any(|r| r.path == "staged-new.txt" && r.letter == "A")
        );
        assert!(
            data.staged
                .iter()
                .any(|r| r.path == "kill.txt" && r.letter == "D")
        );
        let rename_row = data
            .staged
            .iter()
            .find(|r| r.path == "ren-new.txt")
            .expect("rename row");
        assert_eq!(rename_row.letter, "R");
        assert_eq!(rename_row.display, "ren-old.txt → ren-new.txt");
        assert!(
            data.unstaged
                .iter()
                .any(|r| r.path == "mod.txt" && r.letter == "M")
        );
        assert!(
            data.unstaged
                .iter()
                .any(|r| r.path == "sub/deep.txt" && r.letter == "D")
        );
        assert!(
            data.untracked
                .iter()
                .any(|r| r.path == "untracked file.txt" && r.letter == "?")
        );
        assert!(
            data.untracked
                .iter()
                .any(|r| r.path == "newdir/" && r.letter == "?")
        );
        let flat = data.flatten();
        assert!(matches!(
            flat.first(),
            Some(FlatRow::Header {
                group: StatusGroup::Staged,
                count: 4
            })
        ));
    }
}

#[test]
fn unmerged_conflict_grouped_and_matches_porcelain_v2() {
    let repo = TestRepo::new("conflict");
    let dir = &repo.path;
    repo.commit_file("c.txt", "base line\n", "base");
    git(dir, &["checkout", "-q", "-b", "side"]);
    write(dir, "c.txt", "side line\n");
    git(dir, &["commit", "-a", "-m", "side", "-q"]);
    git(dir, &["checkout", "-q", "main"]);
    write(dir, "c.txt", "main line\n");
    git(dir, &["commit", "-a", "-m", "main", "-q"]);
    assert!(!git_any(dir, &["merge", "side"]), "merge 应冲突");

    let reference = git_porcelain_v2_reference(dir);
    assert_eq!(reference.len(), 1);
    let engine = open(dir).expect("open engine");
    for backend in [StatusImpl::Gix, StatusImpl::GitCli] {
        let entries = engine.status_with(backend).expect("status");
        let diff = compare_status_sets(&entries, &reference);
        assert!(
            diff.is_empty(),
            "conflict parity {backend:?}: only_engine={:?} only_ref={:?}",
            diff.only_in_a,
            diff.only_in_b
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, StatusKind::Unmerged);
        let data = StatusViewData::from_entries(&entries);
        assert_eq!(data.unmerged.len(), 1);
        assert_eq!(data.staged.len(), 0);
        assert_eq!(data.unstaged.len(), 0);
        let row = &data.unmerged[0];
        assert_eq!(row.path, "c.txt");
        assert_eq!(row.letter, "U");
        assert!(row.conflicted);
        assert!(!row.is_rename());
        let flat = data.flatten();
        assert!(matches!(
            flat.first(),
            Some(FlatRow::Header {
                group: StatusGroup::Unmerged,
                count: 1
            })
        ));
    }
}

// ---------------------------------------------------------------------------
// GPUI 面板：加载 / 虚拟列表渲染 / 手动刷新按钮
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn status_panel_loads_groups_renders_and_refresh_button_works(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("panel");
    scenario_dirty(&repo);
    let session = repo.session();
    let mut window_handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        StatusPanel::with_session(window, cx, Arc::clone(&session))
    });
    wait_status_loaded(&session, "panel status loaded");
    cx.update_entity(&panel, |panel, cx| {
        panel
            .status_view_mut()
            .expect("status view")
            .poll_status(cx);
    });

    cx.read(|cx| {
        let view = panel.read(cx).status_view().expect("status view");
        let counts = view.counts();
        assert_eq!(counts.staged, 4);
        assert_eq!(counts.unstaged, 2);
        assert_eq!(counts.untracked, 2);
        assert_eq!(counts.unmerged, 0);
        assert_eq!(counts.total_entries, 8);
        assert_eq!(view.backend(), StatusImpl::Gix, "默认后端 Gix");
        assert!(
            !view.is_watching(),
            "面板自身不启动 watcher（由活动标签控制）"
        );
        let status = view.status().to_string();
        assert!(status.contains("已暂存 4"), "status: {status}");
        assert!(status.contains("未暂存 2"), "status: {status}");
        assert!(status.contains("未跟踪 2"), "status: {status}");
        assert!(status.contains("gix"), "status: {status}");
        let rows = view.flat_rows();
        assert_eq!(rows.len(), 3 + 4 + 2 + 2, "3 个非空分组头 + 8 行");
        assert!(rows.iter().any(|row| matches!(
            row,
            FlatRow::Entry(entry)
                if entry.path == "ren-new.txt"
                    && entry.letter == "R"
                    && entry.display == "ren-old.txt → ren-new.txt"
        )));
        assert!(rows.iter().any(|row| matches!(
            row,
            FlatRow::Entry(entry) if entry.path == "mod.txt" && entry.letter == "M"
        )));
        assert!(rows.iter().any(|row| matches!(
            row,
            FlatRow::Entry(entry) if entry.path == "untracked file.txt" && entry.letter == "?"
        )));
    });

    // 渲染一帧：工具栏 + 虚拟 List 均在树里，不 panic；刷新按钮可定位。
    let handle = window_handle.expect("window handle");
    cx.update_window(handle, |_panel, window, cx| window.render_frame(cx))
        .expect("render frame");
    cx.update_window(handle, |_panel, window, _cx| {
        let button = window.find(ElementId::Name(SharedString::from("status-refresh")));
        assert!(button.visible(), "刷新按钮应可见");
    })
    .expect("find refresh button");

    // 新增文件 → 点击真实刷新按钮 → 后台重扫 → 轮询更新列表。
    write(&repo.path, "manual-refresh.txt", "manual\n");
    let before = session.status_snapshot().revision;
    cx.update_window(handle, |_panel, window, cx| {
        window.click(ElementId::Name(SharedString::from("status-refresh")), cx);
    })
    .expect("click refresh button");
    wait_until("manual status refresh", Duration::from_secs(10), || {
        let snap = session.status_snapshot();
        snap.revision > before
            && !snap.loading
            && snap
                .entries
                .as_ref()
                .is_some_and(|entries| entries.iter().any(|e| e.path == "manual-refresh.txt"))
    });
    cx.update_entity(&panel, |panel, cx| {
        panel
            .status_view_mut()
            .expect("status view")
            .poll_status(cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).status_view().expect("status view");
        assert_eq!(view.counts().untracked, 3);
        assert!(view.flat_rows().iter().any(|row| matches!(
            row,
            FlatRow::Entry(entry) if entry.path == "manual-refresh.txt" && entry.letter == "?"
        )));
        let status = view.status().to_string();
        assert!(status.contains("已暂存"), "status: {status}");
    });

    // 后端切换 API（可配 StatusImpl 留后续）：切到 GitCli 后重扫且字段一致。
    let rev = session.status_snapshot().revision;
    cx.update_entity(&panel, |panel, cx| {
        assert!(
            panel
                .status_view_mut()
                .expect("status view")
                .set_status_impl(StatusImpl::GitCli, cx)
        );
    });
    wait_until("git-cli backend refresh", Duration::from_secs(10), || {
        let snap = session.status_snapshot();
        snap.revision > rev && !snap.loading && snap.entries.is_some()
    });
    cx.update_entity(&panel, |panel, cx| {
        panel
            .status_view_mut()
            .expect("status view")
            .poll_status(cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).status_view().expect("status view");
        assert_eq!(view.backend(), StatusImpl::GitCli);
        assert_eq!(view.counts().staged, 4);
        assert_eq!(view.counts().unstaged, 2);
        assert_eq!(view.counts().untracked, 3);
        let status = view.status().to_string();
        assert!(status.contains("git-cli"), "status: {status}");
    });
}

// ---------------------------------------------------------------------------
// watcher 刷新链路：改文件 → 防抖批次 → 后台重扫 → 列表更新
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn watcher_batch_refreshes_status_list(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("watch");
    repo.commit_file("tracked.txt", "v1\n", "base");
    let session = repo.session();
    let mut window_handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        StatusPanel::with_session(window, cx, Arc::clone(&session))
    });
    wait_status_loaded(&session, "initial status loaded");
    cx.update_entity(&panel, |panel, cx| {
        panel
            .status_view_mut()
            .expect("status view")
            .poll_status(cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).status_view().expect("status view");
        assert_eq!(view.counts().total_entries, 0, "初始工作区干净");
        assert!(view.flat_rows().is_empty());
    });

    assert!(session.start_status_watch(), "watcher 首次启动返回 true");
    assert!(session.is_status_watching());
    assert!(!session.start_status_watch(), "重复启动幂等返回 false");

    // 1) 新建未跟踪文件 → watcher 800ms 防抖批次 → 后台重扫。
    write(&repo.path, "watch-new.txt", "hello\n");
    let t0 = Instant::now();
    wait_until(
        "watcher batch -> untracked status",
        Duration::from_secs(10),
        || {
            let snap = session.status_snapshot();
            !snap.loading
                && snap
                    .entries
                    .as_ref()
                    .is_some_and(|entries| entries.iter().any(|e| e.path == "watch-new.txt"))
        },
    );
    let first_ms = t0.elapsed().as_secs_f64() * 1000.0;
    cx.update_entity(&panel, |panel, cx| {
        panel
            .status_view_mut()
            .expect("status view")
            .poll_status(cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).status_view().expect("status view");
        assert_eq!(view.counts().untracked, 1);
        assert!(view.flat_rows().iter().any(|row| matches!(
            row,
            FlatRow::Entry(entry) if entry.path == "watch-new.txt" && entry.letter == "?"
        )));
        assert!(view.status().to_string().contains("监听中"));
    });

    // 2) 修改已跟踪文件 → 第二批 → 未暂存 M 行。
    let revision_before = session.status_snapshot().revision;
    write(&repo.path, "tracked.txt", "v2\n");
    let t1 = Instant::now();
    wait_until(
        "watcher batch -> unstaged modified",
        Duration::from_secs(10),
        || {
            let snap = session.status_snapshot();
            !snap.loading
                && snap.revision > revision_before
                && snap.entries.as_ref().is_some_and(|entries| {
                    entries.iter().any(|e| {
                        e.path == "tracked.txt" && e.worktree == Some(StatusState::Modified)
                    })
                })
        },
    );
    let second_ms = t1.elapsed().as_secs_f64() * 1000.0;
    cx.update_entity(&panel, |panel, cx| {
        panel
            .status_view_mut()
            .expect("status view")
            .poll_status(cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).status_view().expect("status view");
        assert_eq!(view.counts().unstaged, 1);
        assert_eq!(view.counts().untracked, 1);
        assert!(view.flat_rows().iter().any(|row| matches!(
            row,
            FlatRow::Entry(entry)
                if entry.path == "tracked.txt"
                    && entry.letter == "M"
                    && entry.group == StatusGroup::Unstaged
        )));
    });
    eprintln!(
        "WATCHER_REFRESH_TEST untracked_latency_ms={first_ms:.1} modified_latency_ms={second_ms:.1} entries={}",
        session
            .status_snapshot()
            .entries
            .map(|e| e.len())
            .unwrap_or(0)
    );

    // 3) 停止监听后，再改文件不应触发刷新（无后台批次）。
    session.stop_status_watch();
    assert!(!session.is_status_watching());
    assert!(session.start_status_watch(), "停止后可重新启动");
    session.stop_status_watch();
    let frozen_rev = session.status_snapshot().revision;
    write(&repo.path, "after-stop.txt", "no refresh\n");
    std::thread::sleep(Duration::from_millis(1400));
    assert_eq!(
        session.status_snapshot().revision,
        frozen_rev,
        "停止 watcher 后文件变更不得触发 status 刷新"
    );
    eprintln!("WATCHER_REFRESH_TEST stopped_ok frozen_revision={frozen_rev}");
    let _ = window_handle;
}

// ---------------------------------------------------------------------------
// 多标签：活动标签监听 / 切标签停旧启新并刷新 / 关闭停止 watcher
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn status_watcher_follows_active_tab_and_stops_on_switch_and_close(cx: &mut TestAppContext) {
    init_app(cx);
    let repo_a = TestRepo::new("tabs-a");
    repo_a.commit_file("a.txt", "a\n", "a1");
    write(&repo_a.path, "dirty-a.txt", "dirty a\n");
    let repo_b = TestRepo::new("tabs-b");
    repo_b.commit_file("b.txt", "b\n", "b1");
    write(&repo_b.path, "dirty-b.txt", "dirty b\n");

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(
                std::env::temp_dir().join(format!("bosk-status-it-settings-{stamp}")),
                None,
            ),
        });
    });

    let (view, cx) = cx.add_window_view(|window, cx| {
        WorkbenchView::new(
            LayoutStore::new(std::env::temp_dir().join(format!("bosk-status-it-layout-{stamp}"))),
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

    // 两个标签面板构建时均加载首份 status（与 Sidebar refs 一致）。
    wait_status_loaded(&session_a, "tab a status loaded");
    wait_status_loaded(&session_b, "tab b status loaded");
    // 仅活动标签（tab 0）启动 watcher。
    assert!(session_a.is_status_watching(), "活动标签应监听工作区");
    assert!(!session_b.is_status_watching(), "非活动标签不应监听");

    // 切到标签 2（Ctrl+2）：旧标签停 watcher，新标签刷新并启动 watcher。
    let rev_b_before = session_b.status_snapshot().revision;
    cx.simulate_keystrokes("ctrl-2");
    wait_until(
        "tab b status refreshed on switch",
        Duration::from_secs(10),
        || {
            let snap = session_b.status_snapshot();
            snap.revision > rev_b_before && !snap.loading && snap.entries.is_some()
        },
    );
    assert!(
        !session_a.is_status_watching(),
        "切走标签的 watcher 必须停止"
    );
    assert!(
        session_b.is_status_watching(),
        "切到的活动标签应启动 watcher"
    );

    // 活动标签 b 的 watcher 链路生效：新增文件 → 列表快照更新。
    write(&repo_b.path, "watch-b.txt", "watched b\n");
    wait_until("tab b watcher refresh", Duration::from_secs(10), || {
        let snap = session_b.status_snapshot();
        !snap.loading
            && snap
                .entries
                .as_ref()
                .is_some_and(|entries| entries.iter().any(|e| e.path == "watch-b.txt"))
    });

    // 非活动标签 a 已停监听：改文件不应触发刷新。
    let rev_a_frozen = session_a.status_snapshot().revision;
    write(&repo_a.path, "inactive-a.txt", "inactive\n");
    std::thread::sleep(Duration::from_millis(1400));
    assert_eq!(
        session_a.status_snapshot().revision,
        rev_a_frozen,
        "非活动标签的 watcher 已停止，不得后台刷新"
    );

    // 切回标签 1（Ctrl+1）：a 刷新并重新监听（应看到停监听期间的修改），
    // b 的 watcher 停止。
    cx.simulate_keystrokes("ctrl-1");
    wait_until(
        "tab a refreshed on switch back",
        Duration::from_secs(10),
        || {
            let snap = session_a.status_snapshot();
            snap.revision > rev_a_frozen
                && !snap.loading
                && snap
                    .entries
                    .as_ref()
                    .is_some_and(|entries| entries.iter().any(|e| e.path == "inactive-a.txt"))
        },
    );
    assert!(session_a.is_status_watching(), "切回活动标签应重新监听");
    assert!(
        !session_b.is_status_watching(),
        "被切走的标签 watcher 必须停止"
    );

    // 关闭窗口：on_release 停止全部 watcher + detach 会话注册表。
    drop(view);
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert!(
        !session_a.is_status_watching(),
        "窗口关闭后 watcher a 必须停止"
    );
    assert!(
        !session_b.is_status_watching(),
        "窗口关闭后 watcher b 必须停止"
    );
    let base_cx = cx.cx.clone();
    base_cx.update(|cx| {
        assert!(SessionRegistry::is_empty(cx), "关闭后会话注册表应清空");
    });
}
