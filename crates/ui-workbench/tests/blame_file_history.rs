//! Blame 视图与文件历史视图集成测试（issue #117 / #35·#36 UI 部分）：
//! - 真实临时 git 仓库（多作者 / 多次修改 / rename）：Blame 行归属与
//!   tooltip 摘要、点击行跳转 commit（Commit Graph 选中 + Diff 选中）；
//! - 文件历史：follow rename 默认开（跨 rename 列出完整历史 + `old → new`
//!   标注）、follow=false 截止于 rename 且明确提示；点击条目联动 Diff；
//! - 入口：Diff 文件列表「Blame」/「历史」按钮、Status 文件行「历史」按钮、
//!   文件历史条目的「Blame」按钮；
//! - 快速切换文件取消旧任务（旧 token 已取消，旧结果不串目标）；
//! - 错误态与重试；
//! - 多标签：跟随活动标签仓库、切标签刷新；
//! - 12k 行大文件 Blame 虚拟滚动帧耗时（p50/p99）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use git_engine::Oid;
use gpui_kit::component::dock::PanelId;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, Entity, SharedString, TestAppContext,
    VisualTestContext,
};
use ui_workbench::blame_view::BlameLoadState;
use ui_workbench::commit_graph::{CommitGraphSession, SessionEntry, SessionRegistry};
use ui_workbench::diff_view::{DiffBridge, PatchView};
use ui_workbench::file_history_view::{FOLLOW_OFF_NOTICE, FileHistoryLoadState, file_status_label};
use ui_workbench::panels::{
    BlamePanel, BlamePanelRegistry, CommitListPanelRegistry, DiffPanelRegistry, FileHistoryPanel,
    FileHistoryPanelRegistry, StatusPanelRegistry,
};
use ui_workbench::{
    LayoutStore, SettingsGlobal, SettingsStore, WorkbenchView, blame_tooltip_text,
    register_workbench_panels,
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
            "bosk-blame-fh-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test repo dir");
        git(&path, &["init", "-b", "main"]);
        git(&path, &["config", "user.email", "default@bosk.local"]);
        git(&path, &["config", "user.name", "Default"]);
        git(&path, &["config", "core.autocrlf", "false"]);
        git(&path, &["config", "commit.gpgsign", "false"]);
        Self { path }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.path.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir -p");
        }
        std::fs::write(path, content).expect("write file");
    }

    fn git_ok(&self, args: &[&str]) {
        git(&self.path, args);
    }

    fn commit_at(&self, author: &str, email: &str, msg: &str, unix_time: i64) -> Oid {
        self.git_ok(&["add", "-A"]);
        let date = format!("@{unix_time} +0000");
        let out = Command::new("git")
            .args([
                "-c",
                &format!("user.name={author}"),
                "-c",
                &format!("user.email={email}"),
                "commit",
                "-m",
                msg,
                "-q",
            ])
            .current_dir(&self.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .expect("spawn git commit");
        assert!(
            out.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        self.head()
    }

    fn head(&self) -> Oid {
        Oid::from_hex(self.head_hex().trim()).expect("oid")
    }

    fn head_hex(&self) -> String {
        git_out(&self.path, &["rev-parse", "HEAD"])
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
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf8")
}

/// 多作者 + 修改 + 纯 rename + rename 后修改。
struct RenameFixture {
    repo: TestRepo,
    alice: Oid,
    bob: Oid,
    carol: Oid,
    dave: Oid,
}

fn rename_fixture(name: &str) -> RenameFixture {
    let repo = TestRepo::new(name);
    repo.write(
        "src/lib.rs",
        "line1_alice\nline2_alice\nline3_alice\nline4_alice\n",
    );
    let alice = repo.commit_at("Alice", "alice@example.com", "base commit", 1_700_000_000);
    repo.write(
        "src/lib.rs",
        "line1_alice\nline2_bob\nline3_alice\nline4_alice\n",
    );
    let bob = repo.commit_at("Bob", "bob@example.com", "bob change", 1_700_000_100);
    repo.git_ok(&["mv", "src/lib.rs", "src/renamed.rs"]);
    let carol = repo.commit_at(
        "Carol",
        "carol@example.com",
        "rename lib to renamed",
        1_700_000_200,
    );
    repo.write(
        "src/renamed.rs",
        "line1_alice\nline2_bob\nline3_alice\nline4_dave\n",
    );
    let dave = repo.commit_at("Dave", "dave@example.com", "dave change", 1_700_000_300);
    RenameFixture {
        repo,
        alice,
        bob,
        carol,
        dave,
    }
}

// ---------------------------------------------------------------------------
// GPUI 测试辅助
// ---------------------------------------------------------------------------

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        cx.bind_keys(ui_workbench::tab_action_bindings());
        cx.bind_keys(ui_workbench::preferences_key_bindings());
        register_workbench_panels(cx);
    });
}

fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let started = Instant::now();
    while !pred() {
        assert!(started.elapsed() < timeout, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn render_frame(cx: &mut VisualTestContext, handle: AnyWindowHandle) {
    cx.update_window(handle, |_view, window, cx| window.render_frame(cx))
        .expect("render frame");
}

fn click(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, cx| {
        window.click(ElementId::Name(SharedString::from(id.to_string())), cx);
    })
    .unwrap_or_else(|_| panic!("click {id}"));
}

fn assert_visible(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        let snapshot = window.find(ElementId::Name(SharedString::from(id.to_string())));
        assert!(snapshot.visible(), "{id} 应可见");
    })
    .unwrap_or_else(|_| panic!("find {id}"));
}

fn element_label(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) -> String {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        let snapshot = window.find(ElementId::Name(SharedString::from(id.to_string())));
        snapshot.label().unwrap_or_default().to_string()
    })
    .unwrap_or_else(|_| panic!("label of {id}"))
}

fn wait_blame(
    cx: &mut VisualTestContext,
    panel: &Entity<BlamePanel>,
    what: &str,
) -> Arc<blame::BlameResult> {
    let started = Instant::now();
    loop {
        cx.update_entity(panel, |panel, cx| {
            panel.poll_once(cx);
        });
        let ready = cx.read(|cx| {
            panel
                .read(cx)
                .blame_view()
                .and_then(|view| match view.state() {
                    BlameLoadState::Ready => view.result(),
                    _ => None,
                })
        });
        if let Some(result) = ready {
            return result;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "等待超时：{what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_blame_error(cx: &mut VisualTestContext, panel: &Entity<BlamePanel>, what: &str) -> String {
    let started = Instant::now();
    loop {
        cx.update_entity(panel, |panel, cx| {
            panel.poll_once(cx);
        });
        let error = cx.read(|cx| {
            panel
                .read(cx)
                .blame_view()
                .and_then(|view| match view.state() {
                    BlameLoadState::Error(message) => Some(message.clone()),
                    _ => None,
                })
        });
        if let Some(message) = error {
            return message;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "等待超时：{what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_history(
    cx: &mut VisualTestContext,
    panel: &Entity<FileHistoryPanel>,
    what: &str,
) -> Arc<Vec<file_history::FileCommit>> {
    let started = Instant::now();
    loop {
        cx.update_entity(panel, |panel, cx| {
            panel.poll_once(cx);
        });
        let ready = cx.read(|cx| {
            panel
                .read(cx)
                .file_history_view()
                .and_then(|view| match view.state() {
                    FileHistoryLoadState::Ready => Some(view.commits()),
                    _ => None,
                })
        });
        if let Some(commits) = ready {
            return commits;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "等待超时：{what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_history_error(
    cx: &mut VisualTestContext,
    panel: &Entity<FileHistoryPanel>,
    what: &str,
) -> String {
    let started = Instant::now();
    loop {
        cx.update_entity(panel, |panel, cx| {
            panel.poll_once(cx);
        });
        let error = cx.read(|cx| {
            panel
                .read(cx)
                .file_history_view()
                .and_then(|view| match view.state() {
                    FileHistoryLoadState::Error(message) => Some(message.clone()),
                    _ => None,
                })
        });
        if let Some(message) = error {
            return message;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "等待超时：{what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn workbench_settings(cx: &mut TestAppContext, tag: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("bosk-blame-fh-settings-{tag}-{stamp}"));
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(dir.clone(), None),
        });
    });
    dir
}

// ---------------------------------------------------------------------------
// 1) Blame：真实仓库行归属、tooltip 摘要、点击跳转
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn blame_real_repo_attributes_lines_tooltip_and_click_jump(cx: &mut TestAppContext) {
    init_app(cx);
    let fixture = rename_fixture("blame-lines");
    // 当前工作区路径（rename 后）上 blame：Dave 改的第 4 行归 Dave，第 2 行归 Bob。
    let session = fixture.repo.session();
    let bridge = Arc::new(DiffBridge::new(Arc::clone(&session)));
    let entry = SessionEntry {
        session: Some(Arc::clone(&session)),
        error: None,
        diff: Some(Arc::clone(&bridge)),
    };
    let mut handle_out = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        BlamePanel::with_entry(window, cx, entry)
    });
    let handle = handle_out.expect("window handle");

    cx.update_entity(&panel, |panel, cx| {
        panel.set_target("src/renamed.rs", None, cx);
    });
    let result = wait_blame(cx, &panel, "blame ready");
    assert_eq!(result.lines.len(), 4);
    assert_eq!(result.lines[0].author, "Alice");
    assert_eq!(result.lines[0].oid, fixture.alice.to_string());
    assert_eq!(result.lines[1].author, "Bob");
    assert_eq!(result.lines[1].oid, fixture.bob.to_string());
    assert_eq!(result.lines[1].summary, "bob change");
    assert_eq!(result.lines[1].content, "line2_bob");
    assert_eq!(result.lines[3].author, "Dave");
    assert_eq!(result.lines[3].oid, fixture.dave.to_string());
    // 作者时间来自 commit（UTC 展示）。
    assert!(blame_tooltip_text(&result.lines[1]).contains("2023-11-14 22:15"));

    // 行 tooltip 摘要：commit summary / 完整 oid / 作者时间。
    let tooltip = blame_tooltip_text(&result.lines[1]);
    assert!(tooltip.contains("bob change"), "{tooltip}");
    assert!(tooltip.contains(&fixture.bob.to_string()), "{tooltip}");
    assert!(tooltip.contains("Bob"), "{tooltip}");
    assert!(tooltip.contains("原始行 2 → 当前行 2"), "{tooltip}");

    // 真实点击第 2 行（row 1）：发布 Bob commit 到 Diff / 请求 Commit Graph 聚焦。
    let hub_before = bridge.hub().generation();
    let focus_before = session.focus_hub().generation();
    cx.update_entity(&panel, |panel, cx| {
        panel
            .blame_view_mut()
            .expect("view")
            .on_blame_row_clicked(1, cx);
    });
    wait_until(
        "blame row click publishes selection",
        Duration::from_secs(5),
        || bridge.hub().generation() > hub_before,
    );
    assert_eq!(
        session.focus_hub().generation(),
        focus_before + 1,
        "点击行应请求 Commit Graph 聚焦该 commit"
    );
    let mut seen = 0;
    let (selection, file) = bridge
        .hub()
        .take_if_newer_with_file(&mut seen)
        .expect("hub selection");
    assert_eq!(selection.oid, fixture.bob);
    assert_eq!(selection.base, Some(fixture.alice));
    assert_eq!(selection.subject, "bob change");
    assert_eq!(file, None, "Blame 跳转显示整 commit diff，不限定文件");

    // UI：行元素可见，aria_label 即 tooltip 摘要；选中行高亮状态已写入。
    assert_visible(cx, handle, "blame-row-1");
    let label = element_label(cx, handle, "blame-row-1");
    assert!(label.contains("bob change"), "{label}");
    assert!(label.contains(&fixture.bob.to_string()), "{label}");
    cx.read(|cx| {
        assert_eq!(
            panel.read(cx).blame_view().expect("view").selected_row(),
            Some(1)
        );
        assert_eq!(
            panel
                .read(cx)
                .blame_view()
                .expect("view")
                .status()
                .to_string(),
            format!(
                "blame 4 行 · 3 个提交 · {:.1}ms",
                panel
                    .read(cx)
                    .blame_view()
                    .expect("view")
                    .load_ms()
                    .unwrap()
            )
        );
    });
}

// ---------------------------------------------------------------------------
// 2) 文件历史：follow rename、follow=false 语义、点击条目联动 Diff
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn file_history_follow_rename_and_click_links_diff(cx: &mut TestAppContext) {
    init_app(cx);
    let fixture = rename_fixture("history-follow");
    let session = fixture.repo.session();
    let bridge = Arc::new(DiffBridge::new(Arc::clone(&session)));
    let entry = SessionEntry {
        session: Some(Arc::clone(&session)),
        error: None,
        diff: Some(Arc::clone(&bridge)),
    };
    let mut handle_out = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        FileHistoryPanel::with_entry(window, cx, entry)
    });
    let handle = handle_out.expect("window handle");

    cx.update_entity(&panel, |panel, cx| {
        panel.set_file("src/renamed.rs", cx);
    });
    let commits = wait_history(cx, &panel, "history follow ready");
    assert_eq!(
        commits.len(),
        4,
        "follow=true 应跨 rename 返回完整 4 条历史"
    );
    assert_eq!(commits[0].oid, fixture.dave.to_string());
    assert_eq!(commits[0].status, file_history::FileChangeStatus::Modified);
    assert_eq!(commits[0].author, "Dave");
    assert_eq!(commits[0].subject, "dave change");
    assert_eq!(commits[1].oid, fixture.carol.to_string());
    assert_eq!(commits[1].status, file_history::FileChangeStatus::Renamed);
    assert_eq!(commits[1].old_path.as_deref(), Some("src/lib.rs"));
    assert_eq!(commits[1].new_path.as_deref(), Some("src/renamed.rs"));
    assert_eq!(commits[2].oid, fixture.bob.to_string());
    assert_eq!(commits[2].status, file_history::FileChangeStatus::Modified);
    assert_eq!(commits[3].oid, fixture.alice.to_string());
    assert_eq!(commits[3].status, file_history::FileChangeStatus::Added);
    assert!(file_status_label(commits[1].status) == "Renamed");
    let view_info = cx.read(|cx| {
        let view = panel.read(cx).file_history_view().expect("view");
        (
            view.follow(),
            view.status().to_string(),
            view.commit_count(),
        )
    });
    assert!(view_info.0, "follow rename 默认开");
    assert!(
        view_info.1.contains("rename"),
        "状态应透出 rename：{}",
        view_info.1
    );
    assert_eq!(view_info.2, 4);

    // 行渲染：rename 行标注 old → new；短 oid / 作者 / subject 在 aria_label。
    let rename_label = element_label(cx, handle, "file-history-row-1");
    assert!(
        rename_label.contains("src/lib.rs → src/renamed.rs"),
        "rename 行应标注 old → new：{rename_label}"
    );
    assert!(rename_label.contains("Carol"), "{rename_label}");
    assert!(rename_label.contains("Renamed"), "{rename_label}");
    assert!(
        rename_label.contains(&fixture.carol.to_string()),
        "{rename_label}"
    );

    // 关闭 follow：历史截止于 rename；语义提示显式展示。
    click(cx, handle, "file-history-toggle-follow");
    let cutoff = wait_history(cx, &panel, "history follow off ready");
    assert_eq!(
        cutoff.len(),
        2,
        "follow=false 应截止于 rename（只余 Dave/Carol）"
    );
    assert_eq!(cutoff[0].oid, fixture.dave.to_string());
    assert_eq!(cutoff[1].oid, fixture.carol.to_string());
    assert!(
        !cutoff
            .iter()
            .any(|c| c.oid == fixture.bob.to_string() || c.oid == fixture.alice.to_string()),
        "follow=false 不应跨 rename 返回旧路径历史"
    );
    cx.read(|cx| {
        let view = panel.read(cx).file_history_view().expect("view");
        assert!(!view.follow());
        let status = view.status().to_string();
        assert!(status.contains(FOLLOW_OFF_NOTICE), "status: {status}");
    });
    assert_visible(cx, handle, "file-history-follow-notice");
    let follow_label = element_label(cx, handle, "file-history-follow-notice");
    assert!(
        follow_label.contains("历史截止于 rename（follow=false）"),
        "{follow_label}"
    );

    // 重新打开 follow（默认语义恢复）。
    click(cx, handle, "file-history-toggle-follow");
    let restored = wait_history(cx, &panel, "history follow on ready");
    assert_eq!(restored.len(), 4);

    // 点击 Bob 那条（row 2）：发布 commit + 文件到 Diff，首父为 Alice。
    let hub_before = bridge.hub().generation();
    click(cx, handle, "file-history-row-2");
    wait_until(
        "history click publishes selection",
        Duration::from_secs(5),
        || bridge.hub().generation() > hub_before,
    );
    let mut seen = 0;
    let (selection, file) = bridge
        .hub()
        .take_if_newer_with_file(&mut seen)
        .expect("selection");
    assert_eq!(selection.oid, fixture.bob);
    assert_eq!(selection.base, Some(fixture.alice));
    assert_eq!(selection.subject, "bob change");
    assert_eq!(file.as_deref(), Some("src/lib.rs"));
    cx.read(|cx| {
        assert_eq!(
            panel
                .read(cx)
                .file_history_view()
                .expect("view")
                .selected_row(),
            Some(2)
        );
    });

    // 现有 Diff 视图（独立实体）消费 hub 选择后加载 Bob 的 patch 并定位文件。
    let diff_view = cx.update(|_window, cx| {
        // 直接构造一个与面板共享 bridge 的 DiffPanelView 实体，验证「现有 Diff 视图」联动。
        cx.new(|cx| {
            ui_workbench::diff_view::DiffPanelView::new(
                Arc::clone(&session),
                Arc::clone(&bridge),
                _window,
                cx,
            )
        })
    });
    wait_until(
        "diff panel loads selected commit",
        Duration::from_secs(10),
        || {
            cx.update_entity(&diff_view, |view, cx| {
                view.poll_once(cx);
            });
            cx.read(|cx| {
                let view = diff_view.read(cx);
                view.current().map(|c| c.oid) == Some(fixture.bob)
                    && view.files().is_some()
                    && matches!(view.patch_state(), PatchView::FullReady { .. })
            })
        },
    );
    cx.read(|cx| {
        let view = diff_view.read(cx);
        assert_eq!(view.current().expect("current").oid, fixture.bob);
        assert_eq!(view.selected_file(), Some(0));
        let files = view.files().expect("files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/lib.rs");
    });

    // 文件历史行内「Blame」按钮的目标解析（rename 行的新路径 + 该 commit rev）。
    cx.read(|cx| {
        let target = panel
            .read(cx)
            .file_history_view()
            .expect("view")
            .blame_target_for_row(1)
            .expect("blame target");
        assert_eq!(target.0, "src/renamed.rs");
        assert_eq!(target.1, fixture.carol.to_string());
    });
}

// ---------------------------------------------------------------------------
// 3) 快速切换文件：取消旧任务 + 旧结果不串
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn blame_and_history_rapid_switch_cancels_old_task(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("cancel");
    let mut big = String::new();
    for i in 0..12_000 {
        big.push_str(&format!("big line {i}\n"));
    }
    repo.write("big.txt", &big);
    repo.write(
        "small.txt",
        "small B line 1\nsmall B line 2\nsmall B line 3\n",
    );
    let big_oid = repo.commit_at("Big Author", "big@example.com", "big file", 1_700_001_000);
    repo.write(
        "small.txt",
        "small B line 1\nsmall B line 2 changed\nsmall B line 3\n",
    );
    let small_oid = repo.commit_at(
        "Small Author",
        "small@example.com",
        "small change",
        1_700_001_100,
    );
    let session = repo.session();
    let bridge = Arc::new(DiffBridge::new(Arc::clone(&session)));
    let entry = SessionEntry {
        session: Some(Arc::clone(&session)),
        error: None,
        diff: Some(Arc::clone(&bridge)),
    };

    let (blame_panel, cx) =
        cx.add_window_view(|window, cx| BlamePanel::with_entry(window, cx, entry.clone()));
    cx.update_entity(&blame_panel, |panel, cx| {
        panel.set_target("big.txt", None, cx);
    });
    let token_a = cx
        .read(|cx| {
            blame_panel
                .read(cx)
                .blame_view()
                .and_then(|view| view.cancel_token())
        })
        .expect("token A");
    cx.update_entity(&blame_panel, |panel, cx| {
        panel.set_target("small.txt", None, cx);
    });
    assert!(token_a.is_cancelled(), "切换文件必须取消旧 CancelToken");
    cx.read(|cx| {
        let view = blame_panel.read(cx).blame_view().expect("view");
        assert!(view.cancelled_tasks() >= 1);
        assert_eq!(view.generation(), 2);
        assert_eq!(view.path(), Some("small.txt"));
    });
    let result = wait_blame(cx, &blame_panel, "small blame ready");
    assert_eq!(result.lines.len(), 3);
    assert_eq!(result.lines[1].oid, small_oid.to_string());
    assert_eq!(result.lines[1].content, "small B line 2 changed");
    // 等待足够长时间让旧大文件任务若未取消会完成，再确认结果未被旧结果覆盖。
    std::thread::sleep(Duration::from_millis(200));
    cx.update_entity(&blame_panel, |panel, cx| {
        panel.poll_once(cx);
    });
    cx.read(|cx| {
        let view = blame_panel.read(cx).blame_view().expect("view");
        assert_eq!(view.path(), Some("small.txt"));
        let result = view.result().expect("result");
        assert_eq!(result.lines.len(), 3, "旧 big.txt 结果不得覆盖 small.txt");
        assert_eq!(result.lines[0].content, "small B line 1");
    });

    // 文件历史同样：快速切换路径取消旧 token，最终只显示 B 的历史。
    let (history_panel, cx) =
        cx.add_window_view(|window, cx| FileHistoryPanel::with_entry(window, cx, entry));
    cx.update_entity(&history_panel, |panel, cx| {
        panel.set_file("big.txt", cx);
    });
    let old_token = cx
        .read(|cx| {
            history_panel
                .read(cx)
                .file_history_view()
                .and_then(|view| view.cancel_token())
        })
        .expect("history token");
    cx.update_entity(&history_panel, |panel, cx| {
        panel.set_file("small.txt", cx);
    });
    assert!(old_token.is_cancelled());
    let commits = wait_history(cx, &history_panel, "small history ready");
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0].oid, small_oid.to_string());
    assert_eq!(commits[1].oid, big_oid.to_string());
    std::thread::sleep(Duration::from_millis(100));
    cx.update_entity(&history_panel, |panel, cx| {
        panel.poll_once(cx);
    });
    cx.read(|cx| {
        let view = history_panel.read(cx).file_history_view().expect("view");
        assert_eq!(view.path(), Some("small.txt"));
        assert_eq!(view.commit_count(), 2);
    });
}

// ---------------------------------------------------------------------------
// 4) 错误态 + 重试
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn blame_and_history_error_states_and_retry(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("errors");
    repo.write("exists.txt", "one\ntwo\n");
    repo.commit_at("Alice", "alice@example.com", "base", 1_700_002_000);
    let session = repo.session();
    let bridge = Arc::new(DiffBridge::new(Arc::clone(&session)));
    let entry = SessionEntry {
        session: Some(Arc::clone(&session)),
        error: None,
        diff: Some(Arc::clone(&bridge)),
    };
    let mut handle_out = None;
    let (blame_panel, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        BlamePanel::with_entry(window, cx, entry.clone())
    });
    let handle = handle_out.expect("window handle");
    cx.update_entity(&blame_panel, |panel, cx| {
        panel.set_target("missing.txt", None, cx);
    });
    let blame_err = wait_blame_error(cx, &blame_panel, "blame missing error");
    assert!(
        blame_err.to_lowercase().contains("blame") || blame_err.to_lowercase().contains("path"),
        "错误消息应可诊断：{blame_err}"
    );
    assert_visible(cx, handle, "blame-error");
    let error_label = element_label(cx, handle, "blame-error");
    assert!(error_label.contains("Blame 加载失败"), "{error_label}");

    // 创建文件 + 提交后点「重试」→ 恢复 Ready。
    repo.write("missing.txt", "recovered line\n");
    repo.commit_at("Alice", "alice@example.com", "add missing", 1_700_002_100);
    click(cx, handle, "blame-retry");
    let recovered = wait_blame(cx, &blame_panel, "blame retry ready");
    assert_eq!(recovered.lines.len(), 1);
    assert_eq!(recovered.lines[0].content, "recovered line");

    // 文件历史错误态。
    let (history_panel, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        FileHistoryPanel::with_entry(window, cx, entry)
    });
    let handle = handle_out.expect("window handle");
    cx.update_entity(&history_panel, |panel, cx| {
        panel.set_file("no-such-history.txt", cx);
    });
    let history_err = wait_history_error(cx, &history_panel, "history missing error");
    assert!(!history_err.is_empty());
    assert_visible(cx, handle, "file-history-error");
    let label = element_label(cx, handle, "file-history-error");
    assert!(label.contains("文件历史加载失败"), "{label}");
}

// ---------------------------------------------------------------------------
// 5) 12k 行大文件 Blame 虚拟滚动帧耗时
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn blame_large_file_12k_virtual_scroll_frame_timing(cx: &mut TestAppContext) {
    init_app(cx);
    const LINES: usize = 12_000;
    const SCROLL_STEPS: usize = 40;
    let repo = TestRepo::new("large-blame");
    let mut content = String::with_capacity(LINES * 32);
    for i in 1..=LINES {
        content.push_str(&format!(
            "line {i:05} — blame virtual scroll fixture content\n"
        ));
    }
    repo.write("large.txt", &content);
    repo.commit_at(
        "Large Author",
        "large@example.com",
        "large 12k file",
        1_700_003_000,
    );
    let session = repo.session();
    let entry = SessionEntry {
        session: Some(Arc::clone(&session)),
        error: None,
        diff: None,
    };
    let mut handle_out = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        BlamePanel::with_entry(window, cx, entry)
    });
    let handle = handle_out.expect("window handle");
    let load_started = Instant::now();
    cx.update_entity(&panel, |panel, cx| {
        panel.set_target("large.txt", None, cx);
    });
    let result = wait_blame(cx, &panel, "12k blame ready");
    let load_ms = load_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(result.lines.len(), LINES);
    assert_eq!(
        result.lines[0].content.trim_end(),
        "line 00001 — blame virtual scroll fixture content"
    );
    assert_eq!(
        result.lines[LINES - 1].content.trim_end(),
        "line 12000 — blame virtual scroll fixture content"
    );

    // 布局虚拟列表并取可滚动范围。
    render_frame(cx, handle);
    let mut max_y = 0.0f32;
    for _ in 0..30 {
        let state = cx.read(|cx| {
            let handle = panel
                .read(cx)
                .blame_view()
                .expect("view")
                .list()
                .read(cx)
                .scroll_handle()
                .base_handle();
            (
                f32::from(handle.max_offset().y),
                -f32::from(handle.offset().y),
            )
        });
        max_y = state.0;
        if max_y > 0.0 {
            break;
        }
        render_frame(cx, handle);
    }
    assert!(max_y > 10_000.0, "12k 行列表应可滚动（max_y={max_y}）");

    let step = (max_y / SCROLL_STEPS as f32).max(4.0);
    let mut current = 0.0f32;
    let mut frames_ms = Vec::new();
    for _ in 0..(SCROLL_STEPS + 4) {
        let target = (current + step).min(max_y);
        if target <= current {
            break;
        }
        let handle_scroll = cx.read(|cx| {
            panel
                .read(cx)
                .blame_view()
                .expect("view")
                .list()
                .read(cx)
                .scroll_handle()
                .base_handle()
                .clone()
        });
        handle_scroll.set_offset(gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(-target)));
        let started = Instant::now();
        render_frame(cx, handle);
        frames_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        current = target;
    }
    assert!(
        frames_ms.len() >= 30,
        "应采到足够滚动帧：{}",
        frames_ms.len()
    );
    let mut sorted = frames_ms.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = sorted[sorted.len() / 2];
    let p99 = sorted[((sorted.len() as f64 - 1.0) * 0.99).round() as usize];
    let max_frame = sorted[sorted.len() - 1];
    eprintln!(
        "BLAMEBENCH lines={LINES} blame_load_ms={load_ms:.1} scroll_distance_px={max_y:.0} \
         scroll_frames={} frame_p50_ms={p50:.2} frame_p99_ms={p99:.2} frame_max_ms={max_frame:.2} \
         method=headless-gpui-test-renderer-render_frame",
        frames_ms.len()
    );
    // 虚拟化帧成本与总行数无关：p99 远低于 100ms 契约。
    assert!(
        p99 < 100.0,
        "12k 行 Blame 虚拟滚动 p99 帧耗时应 < 100ms，实测 {p99:.2}ms（p50 {p50:.2}ms）"
    );

    // 滚到底部后最后一行可渲染。
    let handle_scroll = cx.read(|cx| {
        panel
            .read(cx)
            .blame_view()
            .expect("view")
            .list()
            .read(cx)
            .scroll_handle()
            .base_handle()
            .clone()
    });
    handle_scroll.set_offset(gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(-max_y)));
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        let snapshot = window.find(ElementId::Name(SharedString::from(format!(
            "blame-row-{}",
            LINES - 1
        ))));
        assert!(snapshot.visible(), "滚到底部后最后一行应可见");
    })
    .expect("find last blame row");
}

// ---------------------------------------------------------------------------
// 6) Workbench：Diff 文件列表入口 → Blame → 点击行跳转 Commit Graph/Diff
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn workbench_diff_file_opens_blame_and_row_click_jumps_commit_graph(cx: &mut TestAppContext) {
    init_app(cx);
    let _settings = workbench_settings(cx, "blame-entry");
    let fixture = rename_fixture("wb-blame");
    // 用 rename 前路径的仓库更简单：把当前文件 src/renamed.rs 改成一次可 diff 的提交。
    // 这里直接用最后 HEAD（Dave）作为 Diff 文件列表。
    let layout_dir = std::env::temp_dir().join(format!(
        "bosk-blame-fh-layout-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut handle_out = None;
    let (view, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        WorkbenchView::new(
            LayoutStore::new(layout_dir),
            vec![fixture.repo.path.clone()],
            None,
            window,
            cx,
        )
    });
    let handle = handle_out.expect("window handle");
    let (area, area_id, session, bridge) = cx.update(|_window, cx| {
        let session = view.read(cx).active_session().expect("session").clone();
        let area = view.read(cx).tab_area(0).expect("area").clone();
        let area_id = area.entity_id();
        let bridge = SessionRegistry::lookup(cx, area_id)
            .and_then(|entry| entry.diff)
            .expect("bridge");
        (area, area_id, session, bridge)
    });

    // 让 Diff 面板收到 Dave 提交（首父 Carol）：文件列表 1 个文件。
    bridge
        .hub()
        .publish(fixture.dave, Some(fixture.carol), "dave change");
    let diff_panel = cx
        .update(|_window, cx| DiffPanelRegistry::entity(cx, area_id))
        .expect("diff panel");
    let diff_view = cx
        .update(|_window, cx| diff_panel.read(cx).diff_view().cloned())
        .expect("diff view");
    wait_until("diff files ready", Duration::from_secs(15), || {
        cx.update_entity(&diff_view, |view, cx| {
            view.poll_once(cx);
        });
        cx.read(|cx| diff_view.read(cx).files().is_some())
    });
    assert_visible(cx, handle, "diff-file-0-blame");
    assert_visible(cx, handle, "diff-file-0-history");

    // 真实点击 Diff 文件列表行的「Blame」按钮 → 动态创建 BlamePanel 并选中。
    click(cx, handle, "diff-file-0-blame");
    let blame_panel = cx
        .update(|_window, cx| BlamePanelRegistry::entity(cx, area_id))
        .expect("blame panel created");
    let result = wait_blame(cx, &blame_panel, "workbench blame ready");
    assert_eq!(result.lines.len(), 4);
    assert_eq!(result.lines[1].author, "Bob");
    assert_eq!(result.lines[3].author, "Dave");
    cx.read(|cx| {
        assert_eq!(
            blame_panel
                .read(cx)
                .blame_view()
                .expect("blame view")
                .path(),
            Some("src/renamed.rs")
        );
    });
    assert_visible(cx, handle, "blame-row-1");
    let label = element_label(cx, handle, "blame-row-1");
    assert!(label.contains("bob change"), "{label}");
    assert!(label.contains(&fixture.bob.to_string()), "{label}");
    assert!(label.contains("2023-11-14"), "{label}");

    // 点击 Blame 第 2 行（Bob）：Diff 选中 Bob commit（首父 Alice），
    // Commit Graph 聚焦/选中 Bob 行，底 dock 切到 Diff 标签。
    let hub_before = bridge.hub().generation();
    click(cx, handle, "blame-row-1");
    wait_until(
        "blame row click publishes bob",
        Duration::from_secs(5),
        || bridge.hub().generation() > hub_before,
    );
    let mut seen = 0;
    let (selection, file) = bridge
        .hub()
        .take_if_newer_with_file(&mut seen)
        .expect("selection from blame click");
    assert_eq!(selection.oid, fixture.bob);
    assert_eq!(selection.base, Some(fixture.alice));
    assert_eq!(file, None);

    // Diff 面板消费 hub 选择并加载 Bob 的 patch。
    wait_until("diff panel loads bob", Duration::from_secs(15), || {
        cx.update_entity(&diff_view, |view, cx| {
            view.poll_once(cx);
        });
        cx.read(|cx| {
            let view = diff_view.read(cx);
            view.current().map(|c| c.oid) == Some(fixture.bob)
                && matches!(view.patch_state(), PatchView::FullReady { .. })
        })
    });
    cx.read(|cx| {
        let view = diff_view.read(cx);
        let files = view.files().expect("files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/lib.rs");
    });

    // Commit Graph 选中/滚动到 Bob 行（行 0）：等待流式行加载后消费聚焦请求。
    let graph_panel = cx
        .update(|_window, cx| CommitListPanelRegistry::entity(cx, area_id))
        .expect("commit graph panel");
    wait_until("commit graph rows loaded", Duration::from_secs(15), || {
        cx.read(|cx| {
            graph_panel
                .read(cx)
                .graph_view()
                .map(|graph| {
                    let shared = graph.shared().lock().expect("shared");
                    shared.snapshot().rows().len() >= 4
                })
                .unwrap_or(false)
        })
    });
    cx.update(|_window, cx| {
        graph_panel.update(cx, |panel, cx| {
            if let Some(graph) = panel.graph_view_mut() {
                graph.apply_pending_focus(cx);
            }
        });
    });
    cx.read(|cx| {
        let graph = graph_panel.read(cx).graph_view().expect("graph view");
        let shared = graph.shared().lock().expect("shared");
        let rows = shared.snapshot().rows();
        let bob_row = rows
            .iter()
            .position(|row| row.oid == fixture.bob)
            .expect("bob row in commit graph");
        assert_eq!(bob_row, 2, "Bob 是倒数第二个提交（Dave 之后）");
        assert_eq!(
            shared.selected(),
            Some(bob_row),
            "Commit Graph 应选中 Blame 跳转的 Bob 行"
        );
    });
    // 底 dock 切到 Diff 标签（DiffPanel 在默认底 dock index 0）。
    let bottom = cx.read(|cx| area.read(cx).dump(cx).bottom_dock.expect("bottom dock"));
    assert_eq!(bottom.panel().info.active_index(), Some(0));
    assert_eq!(session.repo_path(), fixture.repo.path.as_path());
}

// ---------------------------------------------------------------------------
// 7) Workbench：Status 行入口 → 文件历史（follow/rename/Blame 按钮）→ Diff
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn workbench_status_row_opens_file_history_and_links_diff(cx: &mut TestAppContext) {
    init_app(cx);
    let _settings = workbench_settings(cx, "history-entry");
    let fixture = rename_fixture("wb-history");
    // 让工作区出现一个未暂存修改（Status 列表出现 src/renamed.rs 行）。
    fixture.repo.write(
        "src/renamed.rs",
        "line1_alice\nline2_bob\nline3_alice\nline4_dave\nuncommitted\n",
    );
    let layout_dir = std::env::temp_dir().join(format!(
        "bosk-blame-fh-layout-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut handle_out = None;
    let (view, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        WorkbenchView::new(
            LayoutStore::new(layout_dir),
            vec![fixture.repo.path.clone()],
            None,
            window,
            cx,
        )
    });
    let handle = handle_out.expect("window handle");
    let (area, area_id, session) = cx.update(|_window, cx| {
        let session = view.read(cx).active_session().expect("session").clone();
        let area = view.read(cx).tab_area(0).expect("area").clone();
        let area_id = area.entity_id();
        (area, area_id, session)
    });
    wait_until("status loaded", Duration::from_secs(15), || {
        let snap = session.status_snapshot();
        !snap.loading && snap.entries.is_some()
    });
    let status_panel = cx
        .update(|_window, cx| StatusPanelRegistry::entity(cx, area_id))
        .expect("status panel");
    cx.update(|window, cx| {
        status_panel.update(cx, |panel, cx| {
            if let Some(v) = panel.status_view_mut() {
                v.poll_status(cx);
            }
        });
        area.update(cx, |area, cx| {
            area.select_panel(PanelId::from(status_panel.entity_id()), window, cx);
        });
    });
    let flat_index = cx.read(|cx| {
        let view = status_panel.read(cx).status_view().expect("status view");
        view.flat_rows()
            .iter()
            .position(|row| {
                matches!(
                    row,
                    ui_workbench::FlatRow::Entry(entry) if entry.path == "src/renamed.rs"
                )
            })
            .expect("status entry row")
    });
    let history_chip = format!("status-row-{flat_index}-history");
    assert_visible(cx, handle, &history_chip);
    click(cx, handle, &history_chip);
    let history_panel = cx
        .update(|_window, cx| FileHistoryPanelRegistry::entity(cx, area_id))
        .expect("history panel created from status row");
    let commits = wait_history(cx, &history_panel, "history ready");
    assert_eq!(commits.len(), 4);
    assert_eq!(commits[1].status, file_history::FileChangeStatus::Renamed);
    assert_eq!(commits[1].old_path.as_deref(), Some("src/lib.rs"));
    assert_eq!(commits[1].new_path.as_deref(), Some("src/renamed.rs"));
    cx.read(|cx| {
        let v = history_panel
            .read(cx)
            .file_history_view()
            .expect("history view");
        assert!(v.follow());
        assert_eq!(v.path(), Some("src/renamed.rs"));
        assert!(v.status().to_string().contains("rename"));
    });

    // 行内「Blame」按钮：以 Carol rename commit 为 rev 打开 Blame（新路径）。
    assert_visible(cx, handle, "file-history-row-1-blame");
    click(cx, handle, "file-history-row-1-blame");
    let blame_panel = cx
        .update(|_window, cx| BlamePanelRegistry::entity(cx, area_id))
        .expect("blame panel created from history row");
    let blame_result = wait_blame(cx, &blame_panel, "history-row blame ready");
    assert_eq!(blame_result.lines.len(), 4);
    // 在 Carol（纯 rename）时点 blame：第 4 行应归 Alice（Dave 的修改尚未发生）。
    assert_eq!(blame_result.lines[3].author, "Alice");
    cx.read(|cx| {
        let v = blame_panel.read(cx).blame_view().expect("blame view");
        assert_eq!(v.path(), Some("src/renamed.rs"));
        assert_eq!(v.rev(), Some(fixture.carol.to_string().as_str()));
    });

    // 上一步「Blame」把底 dock 切到 Blame 标签；切回文件历史再验证 follow
    // 开关的语义提示与 Diff 联动。
    cx.update(|window, cx| {
        area.update(cx, |area, cx| {
            area.select_panel(PanelId::from(history_panel.entity_id()), window, cx);
        });
    });
    click(cx, handle, "file-history-toggle-follow");
    let cutoff = wait_history(cx, &history_panel, "history follow off");
    assert_eq!(cutoff.len(), 2);
    assert_visible(cx, handle, "file-history-follow-notice");
    click(cx, handle, "file-history-toggle-follow");
    let restored = wait_history(cx, &history_panel, "history follow on");
    assert_eq!(restored.len(), 4);

    let bridge = cx
        .update(|_window, cx| SessionRegistry::lookup(cx, area_id).and_then(|entry| entry.diff))
        .expect("bridge");
    let hub_before = bridge.hub().generation();
    click(cx, handle, "file-history-row-2"); // Bob commit
    wait_until(
        "history row click publishes",
        Duration::from_secs(5),
        || bridge.hub().generation() > hub_before,
    );
    let mut seen = 0;
    let (selection, file) = bridge
        .hub()
        .take_if_newer_with_file(&mut seen)
        .expect("selection");
    assert_eq!(selection.oid, fixture.bob);
    assert_eq!(selection.base, Some(fixture.alice));
    assert_eq!(file.as_deref(), Some("src/lib.rs"));
    let diff_panel = cx
        .update(|_window, cx| DiffPanelRegistry::entity(cx, area_id))
        .expect("diff panel");
    let diff_view = cx
        .update(|_window, cx| diff_panel.read(cx).diff_view().cloned())
        .expect("diff view");
    wait_until(
        "diff displays bob commit for file",
        Duration::from_secs(15),
        || {
            cx.update_entity(&diff_view, |view, cx| {
                view.poll_once(cx);
            });
            cx.read(|cx| {
                let view = diff_view.read(cx);
                view.current().map(|c| c.oid) == Some(fixture.bob)
                    && matches!(view.patch_state(), PatchView::FullReady { .. })
            })
        },
    );
    cx.read(|cx| {
        let view = diff_view.read(cx);
        assert_eq!(view.selected_file(), Some(0));
        let files = view.files().expect("files");
        assert_eq!(files[0].path, "src/lib.rs");
    });
}

// ---------------------------------------------------------------------------
// 8) 多标签：跟随活动标签仓库 + 切标签刷新
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn workbench_multi_tab_blame_follows_active_repo_and_refreshes_on_switch(cx: &mut TestAppContext) {
    init_app(cx);
    let _settings = workbench_settings(cx, "multi-tab");
    let repo_a = TestRepo::new("tab-a");
    repo_a.write("a.txt", "A line 1\nA line 2\n");
    repo_a.commit_at("Author A", "a@example.com", "repo a base", 1_700_004_000);
    let repo_b = TestRepo::new("tab-b");
    repo_b.write("b.txt", "B line 1\nB line 2\nB line 3\n");
    repo_b.commit_at("Author B", "b@example.com", "repo b base", 1_700_004_100);
    let layout_dir = std::env::temp_dir().join(format!(
        "bosk-blame-fh-layout-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut handle_out = None;
    let (view, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        WorkbenchView::new(
            LayoutStore::new(layout_dir),
            vec![repo_a.path.clone(), repo_b.path.clone()],
            None,
            window,
            cx,
        )
    });
    let _handle = handle_out.expect("window handle");
    let (area_a, area_b) = cx.update(|_window, cx| {
        (
            view.read(cx).tab_area(0).expect("tab a").clone(),
            view.read(cx).tab_area(1).expect("tab b").clone(),
        )
    });
    let area_a_id = cx.read(|_cx| area_a.entity_id());
    let area_b_id = cx.read(|_cx| area_b.entity_id());

    // Tab A 打开 A 文件 Blame。
    cx.update(|window, cx| {
        assert!(ui_workbench::open_blame_panel_for_area(
            area_a.downgrade(),
            "a.txt",
            None,
            window,
            cx
        ));
    });
    let blame_a = cx
        .update(|_window, cx| BlamePanelRegistry::entity(cx, area_a_id))
        .expect("blame a");
    let result_a = wait_blame(cx, &blame_a, "tab a blame ready");
    assert_eq!(result_a.lines.len(), 2);
    assert_eq!(result_a.lines[0].author, "Author A");
    assert_eq!(result_a.lines[0].content, "A line 1");
    cx.read(|cx| {
        assert_eq!(
            blame_a
                .read(cx)
                .blame_view()
                .expect("blame a")
                .session()
                .repo_path(),
            repo_a.path.as_path()
        );
    });
    cx.update(|window, cx| {
        assert!(ui_workbench::open_file_history_panel_for_area(
            area_a.downgrade(),
            "a.txt",
            window,
            cx
        ));
    });
    let history_a = cx
        .update(|_window, cx| FileHistoryPanelRegistry::entity(cx, area_a_id))
        .expect("history a");
    let history_a_commits = wait_history(cx, &history_a, "tab a history ready");
    assert_eq!(history_a_commits.len(), 1);
    assert_eq!(history_a_commits[0].author, "Author A");

    // 切到 tab B（Ctrl+2）；在 B 上打开 blame + 文件历史，跟随 B 仓库。
    cx.simulate_keystrokes("ctrl-2");
    cx.update(|window, cx| {
        assert!(ui_workbench::open_blame_panel_for_area(
            area_b.downgrade(),
            "b.txt",
            None,
            window,
            cx
        ));
    });
    let blame_b = cx
        .update(|_window, cx| BlamePanelRegistry::entity(cx, area_b_id))
        .expect("blame b");
    let result_b = wait_blame(cx, &blame_b, "tab b blame ready");
    assert_eq!(result_b.lines.len(), 3);
    assert_eq!(result_b.lines[0].author, "Author B");
    assert_eq!(result_b.lines[0].content, "B line 1");
    cx.read(|cx| {
        assert_eq!(
            blame_b
                .read(cx)
                .blame_view()
                .expect("blame b")
                .session()
                .repo_path(),
            repo_b.path.as_path()
        );
    });
    cx.update(|window, cx| {
        assert!(ui_workbench::open_file_history_panel_for_area(
            area_b.downgrade(),
            "b.txt",
            window,
            cx
        ));
    });
    let history_b = cx
        .update(|_window, cx| FileHistoryPanelRegistry::entity(cx, area_b_id))
        .expect("history b");
    let history_b_commits = wait_history(cx, &history_b, "tab b history ready");
    assert_eq!(history_b_commits.len(), 1);
    assert_eq!(history_b_commits[0].author, "Author B");

    // 离开 tab A 期间修改 A 工作区文件 → 切回 tab A 时 Blame 面板自动刷新。
    repo_a.write("a.txt", "A line 1\nA line 2\nA added while away\n");
    cx.simulate_keystrokes("ctrl-1");
    let refreshed = wait_blame(cx, &blame_a, "tab a blame refreshed on switch");
    assert_eq!(refreshed.lines.len(), 3, "切标签应刷新工作区 blame");
    assert_eq!(refreshed.lines[2].content, "A added while away");
    assert!(ui_workbench::is_zero_oid(&refreshed.lines[2].oid));
    cx.read(|cx| {
        assert_eq!(
            blame_a.read(cx).blame_view().expect("blame a").path(),
            Some("a.txt"),
            "tab A 的 Blame 面板保持 A 仓库目标"
        );
        assert_eq!(
            history_a
                .read(cx)
                .file_history_view()
                .expect("history a")
                .path(),
            Some("a.txt"),
            "tab A 的文件历史面板保持 A 仓库目标"
        );
    });
    // 切回 tab B：B 面板仍是 B 仓库目标（每标签面板隔离）。
    cx.simulate_keystrokes("ctrl-2");
    let result_b_again = wait_blame(cx, &blame_b, "tab b blame after switch back");
    assert_eq!(result_b_again.lines.len(), 3);
    assert_eq!(result_b_again.lines[0].content, "B line 1");
    cx.read(|cx| {
        let view = blame_b.read(cx).blame_view().expect("blame b");
        assert_eq!(view.path(), Some("b.txt"));
        assert_eq!(view.session().repo_path(), repo_b.path.as_path());
    });
}
