//! 提交 / Amend 面板集成测试（issue #96 验收）：
//! - 纯逻辑：提交门禁（禁用状态）+ 按仓库草稿存储 + CommitRequest 映射；
//! - 真实临时 git 仓库 + 真实 `GitCliWriteEngine`：通过面板逻辑完成
//!   commit / amend / allow-empty / 签名单次覆盖；
//! - `commit-msg` 钩子拒绝：草稿保留 + hook 输出展示 + HEAD 不变（绝不
//!   `--no-verify`）；`prepare-commit-msg` 改写后展示 git 实际写入的
//!   `final_message`；
//! - 失败（index.lock 冲突）保留草稿；成功后刷新暂存列表、Status 快照与
//!   Commit Graph；
//! - 多标签：Workbench 每个标签的 Dock 含 CommitPanel，切标签后经
//!   SessionRegistry 绑定到当前活动仓库并提交到正确仓库；
//! - 无仓库 / 无会话时禁用并提示。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, Entity, SharedString, TestAppContext,
    VisualContext as _, VisualTestContext,
};
use ui_workbench::commit_graph::{CommitGraphSession, SessionEntry, SessionRegistry};
use ui_workbench::panels::CommitPanel;
use ui_workbench::{
    CommitDraft, CommitDraftStore, CommitFailureKind, LayoutStore, SettingsGlobal, SettingsStore,
    WorkbenchView, stored_commit_draft, submit_gate,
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
            "bosk-commit-panel-it-{name}-{}-{}",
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
        git(&path, &["config", "commit.gpgsign", "false"]);
        git(&path, &["config", "tag.gpgsign", "false"]);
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

    fn head(&self) -> String {
        git_out(&self.path, &["rev-parse", "HEAD"])
    }

    fn head_subject(&self) -> String {
        git_out(&self.path, &["log", "-1", "--pretty=%s"])
    }

    fn head_message(&self) -> String {
        git_out(&self.path, &["log", "-1", "--pretty=%B"])
    }

    fn commit_count(&self) -> usize {
        git_out(&self.path, &["rev-list", "--count", "HEAD"])
            .parse()
            .expect("commit count")
    }

    fn install_hook(&self, name: &str, script: &str) {
        let dir = self.path.join(".git").join("hooks");
        std::fs::create_dir_all(&dir).expect("create hooks dir");
        let hook = dir.join(name);
        std::fs::write(&hook, script.replace("\r\n", "\n")).expect("write hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&hook)
                .expect("hook metadata")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook, perms).expect("chmod hook");
        }
    }

    fn remove_hook(&self, name: &str) {
        let _ = std::fs::remove_file(self.path.join(".git").join("hooks").join(name));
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
    String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string()
}

fn write(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir -p");
    }
    std::fs::write(path, content).expect("write file");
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

fn poll_panel(panel: &Entity<CommitPanel>, cx: &mut VisualTestContext) {
    cx.update_window_entity(panel, |panel, window, cx| {
        if let Some(view) = panel.commit_view_mut() {
            view.poll_status(cx);
            view.poll_job(window, cx);
        }
    });
}

fn wait_panel_status(panel: &Entity<CommitPanel>, cx: &mut VisualTestContext, what: &str) {
    let start = Instant::now();
    loop {
        poll_panel(panel, cx);
        let ready = cx.read(|cx| {
            panel
                .read(cx)
                .commit_view()
                .is_some_and(|view| view.entries().is_some())
        });
        if ready {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "等待超时：{what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_commit_done(panel: &Entity<CommitPanel>, cx: &mut VisualTestContext, what: &str) {
    let start = Instant::now();
    loop {
        poll_panel(panel, cx);
        let done = cx.read(|cx| {
            panel.read(cx).commit_view().is_some_and(|view| {
                !view.is_submitting()
                    && (view.last_outcome().is_some()
                        || view.failure_kind().is_some()
                        || view.error_message().is_some())
            })
        });
        if done {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "等待超时：{what}"
        );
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

fn focus_and_type(
    panel: &Entity<CommitPanel>,
    cx: &mut VisualTestContext,
    handle: AnyWindowHandle,
    text: &str,
) {
    let input = cx.read(|cx| {
        panel
            .read(cx)
            .commit_view()
            .expect("commit view")
            .message_input()
            .clone()
    });
    cx.update_window(handle, |_view, window, cx| {
        input.update(cx, |state, cx| state.focus(window, cx));
    })
    .expect("focus message input");
    cx.update_window(handle, |_view, window, cx| {
        window.input(text, cx);
    })
    .expect("type message");
    poll_panel(panel, cx);
}

fn set_message(panel: &Entity<CommitPanel>, cx: &mut VisualTestContext, text: &str) {
    cx.update_window_entity(panel, |panel, window, cx| {
        panel
            .commit_view_mut()
            .expect("commit view")
            .set_message(text, window, cx);
    });
}

// ---------------------------------------------------------------------------
// 纯逻辑：门禁 / 草稿存储 / CommitRequest 映射
// ---------------------------------------------------------------------------

#[test]
fn submit_gate_reports_disabled_states_and_request_mapping() {
    assert_eq!(
        submit_gate("   ", false, false, 1, false),
        Err("请填写提交信息")
    );
    assert_eq!(
        submit_gate("feat: x", false, false, 0, false),
        Err("暂存区为空：先暂存改动，或勾选 Amend / allow-empty")
    );
    assert_eq!(
        submit_gate("feat: x", false, false, 0, true),
        Err("正在提交中…")
    );
    assert_eq!(submit_gate("feat: x", false, false, 1, false), Ok(()));
    assert_eq!(submit_gate("feat: x", true, false, 0, false), Ok(()));
    assert_eq!(submit_gate("feat: x", false, true, 0, false), Ok(()));
    assert_eq!(
        submit_gate("feat: x", true, true, 2, true),
        Err("正在提交中…")
    );

    let draft = CommitDraft {
        message: "draft message".to_string(),
        amend: true,
        allow_empty: true,
        sign: Some(false),
    };
    let request = draft.request_with_message("actual message");
    assert_eq!(request.message, "actual message");
    assert!(request.amend);
    assert!(request.allow_empty);
    assert_eq!(request.sign, Some(false));
    assert_eq!(
        CommitDraft::default().request_with_message("m").sign,
        None,
        "默认签名遵循 git 配置（None）"
    );
    assert_eq!(
        CommitDraft {
            sign: Some(true),
            ..CommitDraft::default()
        }
        .request_with_message("m")
        .sign,
        Some(true)
    );
}

#[test]
fn draft_store_is_keyed_by_repo_path() {
    let repo_a = TestRepo::new("store-a");
    let repo_b = TestRepo::new("store-b");
    let mut store = CommitDraftStore::default();
    assert!(store.is_empty());
    assert_eq!(store.get(&repo_a.path), None);

    let draft_a = CommitDraft {
        message: "draft for a".to_string(),
        amend: true,
        allow_empty: false,
        sign: Some(true),
    };
    let draft_b = CommitDraft {
        message: "draft for b".to_string(),
        amend: false,
        allow_empty: true,
        sign: None,
    };
    store.set(&repo_a.path, draft_a.clone());
    store.set(&repo_b.path, draft_b.clone());
    assert_eq!(store.len(), 2);
    assert_eq!(store.get(&repo_a.path), Some(draft_a.clone()));
    assert_eq!(store.get(&repo_b.path), Some(draft_b));
    assert_eq!(store.remove(&repo_a.path), Some(draft_a));
    assert_eq!(store.get(&repo_a.path), None);
    assert_eq!(store.len(), 1);
    assert!(store.get(&repo_b.path).is_some());
}

// ---------------------------------------------------------------------------
// GPUI：提交成功 / 状态刷新 / Commit Graph 刷新
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn commit_panel_commit_success_shows_outcome_refreshes_status_and_graph(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("commit-ok");
    repo.commit_file("tracked.txt", "v1\n", "base");
    write(&repo.path, "tracked.txt", "v2\n");
    write(&repo.path, "staged.txt", "staged\n");
    git(&repo.path, &["add", "staged.txt"]);
    write(&repo.path, "untracked.txt", "u\n");

    let session = repo.session();
    session
        .ensure_stream_started()
        .expect("start commit stream");
    wait_until("initial graph", Duration::from_secs(10), || {
        let snap = session.session().commit_snapshot();
        snap.is_complete() && snap.rows().len() == 1
    });

    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");
    wait_panel_status(&panel, cx, "panel status loaded");

    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.repo_path(), repo.path.as_path());
        assert_eq!(view.staged_rows().len(), 1);
        assert_eq!(view.staged_rows()[0].path, "staged.txt");
        assert_eq!(view.staged_rows()[0].letter, "A");
        assert_eq!(view.counts().staged, 1);
        assert_eq!(view.counts().unstaged, 1);
        assert_eq!(view.counts().untracked, 1);
        assert!(!view.can_submit(cx), "空消息时提交按钮禁用");
    });
    for id in [
        "commit-status",
        "commit-refresh",
        "commit-staged-list",
        "commit-message",
        "commit-amend",
        "commit-allow-empty",
        "commit-sign-default",
        "commit-sign-yes",
        "commit-sign-no",
        "commit-submit",
        "commit-submit-hint",
    ] {
        assert_visible(cx, handle, id);
    }

    focus_and_type(
        &panel,
        cx,
        handle,
        "feat: panel commit\n\nbody line one\nbody line two",
    );
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(
            view.message_value(cx),
            "feat: panel commit\n\nbody line one\nbody line two"
        );
        assert_eq!(
            view.draft().message,
            "feat: panel commit\n\nbody line one\nbody line two"
        );
        assert!(view.can_submit(cx), "有消息 + 有暂存 → 可提交");
        assert_eq!(
            stored_commit_draft(cx, &repo.path).map(|d| d.message),
            Some("feat: panel commit\n\nbody line one\nbody line two".to_string())
        );
    });

    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "commit outcome");

    let outcome = cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.failure_kind(), None);
        assert_eq!(view.error_message(), None);
        view.last_outcome().cloned().expect("outcome")
    });
    assert_eq!(outcome.oid.len(), 40);
    assert_eq!(outcome.oid, repo.head());
    assert_eq!(
        outcome.final_message.trim_end(),
        "feat: panel commit\n\nbody line one\nbody line two"
    );
    assert_eq!(
        outcome.final_message.trim_end(),
        repo.head_message().trim_end(),
        "final_message 与 git 实际写入一致"
    );
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.message_value(cx), "", "成功后清空编辑框");
        assert_eq!(view.draft().message, "");
        assert_eq!(
            stored_commit_draft(cx, &repo.path).map(|d| d.message),
            Some(String::new())
        );
    });
    assert_eq!(repo.head(), outcome.oid);

    // 成功后暂存列表刷新为空、status 快照无 index 项。
    wait_until(
        "status refreshed after commit",
        Duration::from_secs(10),
        || {
            let snap = session.status_snapshot();
            !snap.loading
                && snap
                    .entries
                    .as_ref()
                    .is_some_and(|entries| entries.iter().all(|entry| entry.index.is_none()))
        },
    );
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert!(view.staged_rows().is_empty(), "提交后暂存列表清空");
        assert_eq!(view.counts().staged, 0);
    });

    // Commit Graph 流式重载：新提交出现在快照里。
    wait_until("commit graph reloaded", Duration::from_secs(10), || {
        let snap = session.session().commit_snapshot();
        snap.is_complete()
            && snap.rows().len() == 2
            && snap
                .rows()
                .iter()
                .any(|row| row.oid.to_string() == outcome.oid)
    });

    // 成功后渲染结果区（oid + final_message 可见）。
    assert_visible(cx, handle, "commit-result");
    assert_visible(cx, handle, "commit-result-oid");
    assert_visible(cx, handle, "commit-result-message");
    assert!(
        element_label(cx, handle, "commit-result-oid").contains(&outcome.oid),
        "结果区应显示 oid"
    );
    assert!(
        element_label(cx, handle, "commit-result-message").contains("body line one"),
        "结果区应显示 final_message"
    );
}

// ---------------------------------------------------------------------------
// GPUI：Amend / allow-empty / 禁用状态
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn commit_panel_amend_and_allow_empty_paths(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("amend");
    repo.commit_file("a.txt", "v1\n", "base subject");
    write(&repo.path, "a.txt", "v2\n");
    git(&repo.path, &["add", "a.txt"]);
    let session = repo.session();

    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");
    wait_panel_status(&panel, cx, "amend panel status");
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.staged_rows().len(), 1);
        assert!(!view.draft().amend);
    });

    set_message(&panel, cx, "feat: amended subject");
    poll_panel(&panel, cx);
    click(cx, handle, "commit-amend");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert!(view.draft().amend, "点击 Amend 勾选");
        assert_eq!(
            stored_commit_draft(cx, &repo.path).map(|d| d.amend),
            Some(true)
        );
        assert!(view.can_submit(cx), "Amend 路径可提交（无需 staged）");
    });
    // 再次点击取消勾选，再恢复（双态可切换）。
    click(cx, handle, "commit-amend");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        assert!(!panel.read(cx).commit_view().expect("view").draft().amend);
    });
    click(cx, handle, "commit-amend");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        assert!(panel.read(cx).commit_view().expect("view").draft().amend);
    });

    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "amend outcome");
    let outcome = cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.failure_kind(), None);
        view.last_outcome().cloned().expect("amend outcome")
    });
    assert_eq!(repo.commit_count(), 1, "amend 不增加提交数");
    assert_eq!(repo.head_subject(), "feat: amended subject");
    assert_eq!(repo.head(), outcome.oid);
    assert_eq!(outcome.final_message.trim_end(), "feat: amended subject");
    assert_eq!(
        repo.head_message().trim_end(),
        "feat: amended subject",
        "git 实际提交信息已改写"
    );
    wait_until("amend status refresh", Duration::from_secs(10), || {
        let snap = session.status_snapshot();
        !snap.loading
            && snap
                .entries
                .as_ref()
                .is_some_and(|entries| entries.iter().all(|entry| entry.index.is_none()))
    });
    poll_panel(&panel, cx);
    cx.read(|cx| {
        assert!(
            panel
                .read(cx)
                .commit_view()
                .expect("view")
                .staged_rows()
                .is_empty()
        );
    });

    // allow-empty 路径：干净仓库 + allow-empty 开关。
    set_message(&panel, cx, "chore: empty commit");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert!(!view.can_submit(cx), "clean repo 且未开 allow-empty → 禁用");
        assert!(
            view.disabled_reason(cx)
                .is_some_and(|reason| reason.contains("暂存区为空")),
            "禁用原因应提示暂存区为空"
        );
    });
    // 禁用状态下点击提交按钮不启动提交。
    let previous_oid = outcome.oid.clone();
    click(cx, handle, "commit-submit");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert!(!view.is_submitting());
        assert_eq!(
            view.last_outcome().map(|outcome| outcome.oid.clone()),
            Some(previous_oid)
        );
    });
    assert_eq!(repo.commit_count(), 1, "禁用状态下点击不产生提交");
    click(cx, handle, "commit-allow-empty");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert!(view.draft().allow_empty);
        assert!(view.can_submit(cx), "勾选 allow-empty 后可提交");
    });
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "allow-empty outcome");
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.failure_kind(), None);
        assert!(view.last_outcome().is_some());
    });
    assert_eq!(repo.commit_count(), 2, "空提交已创建");
    assert_eq!(repo.head_subject(), "chore: empty commit");
}

// ---------------------------------------------------------------------------
// GPUI：真实 commit-msg 钩子拒绝 → 草稿保留 + hook 输出展示
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn commit_panel_hook_reject_preserves_draft_and_shows_hook_output(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("hook-reject");
    repo.commit_file("a.txt", "v1\n", "base");
    write(&repo.path, "a.txt", "v2\n");
    git(&repo.path, &["add", "a.txt"]);
    repo.install_hook(
        "commit-msg",
        "#!/bin/sh\necho \"commit-msg: rejected by bosk test hook\" >&2\nexit 1\n",
    );
    let initial_head = repo.head();
    let session = repo.session();

    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");
    wait_panel_status(&panel, cx, "hook panel status");

    let draft_message = "feat: blocked by hook\n\nkeep this draft";
    focus_and_type(&panel, cx, handle, draft_message);
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "hook reject outcome");

    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.failure_kind(), Some(CommitFailureKind::HookRejected));
        assert_eq!(view.last_outcome(), None);
        assert!(
            view.error_message()
                .is_some_and(|msg| msg.contains("钩子") && msg.contains("草稿已保留")),
            "错误提示：{:?}",
            view.error_message()
        );
        assert!(
            view.hook_output()
                .is_some_and(|out| out.contains("commit-msg: rejected by bosk test hook")),
            "hook 输出：{:?}",
            view.hook_output()
        );
        assert_eq!(view.message_value(cx), draft_message, "编辑框草稿不清空");
        assert_eq!(view.draft().message, draft_message, "视图草稿保留");
        assert_eq!(
            stored_commit_draft(cx, &repo.path).map(|d| d.message),
            Some(draft_message.to_string()),
            "按仓库草稿存储保留"
        );
    });
    assert!(
        element_label(cx, handle, "commit-error").contains("草稿已保留"),
        "错误区应提示草稿已保留"
    );
    assert_eq!(repo.head(), initial_head, "钩子拒绝后 HEAD 不变");
    assert_eq!(repo.commit_count(), 1);
    assert_eq!(
        repo.head_subject(),
        "base",
        "绝不自动 --no-verify（否则提交会成功）"
    );

    // 渲染错误区 + 可滚动 hook 输出。
    assert_visible(cx, handle, "commit-error");
    assert_visible(cx, handle, "commit-hook-output");
    assert!(
        element_label(cx, handle, "commit-hook-output")
            .contains("commit-msg: rejected by bosk test hook"),
        "hook 输出应渲染在错误区"
    );

    // 修复钩子后无需重新输入：草稿仍在，直接再次提交成功。
    repo.remove_hook("commit-msg");
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "retry commit after hook fix");
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.failure_kind(), None);
        let outcome = view.last_outcome().expect("retry outcome");
        assert_eq!(
            outcome.final_message.trim_end(),
            draft_message,
            "保留的草稿用于重试"
        );
    });
    assert_eq!(repo.commit_count(), 2);
    assert_eq!(repo.head_subject(), "feat: blocked by hook");
}

// ---------------------------------------------------------------------------
// GPUI：其它失败（index.lock 冲突）保留草稿；prepare-commit-msg 改写展示
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn commit_panel_failed_preserves_draft_and_prepare_hook_rewrite_is_shown(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("failed-rewrite");
    repo.commit_file("a.txt", "v1\n", "base");
    write(&repo.path, "a.txt", "v2\n");
    git(&repo.path, &["add", "a.txt"]);
    repo.install_hook(
        "prepare-commit-msg",
        "#!/bin/sh\nprintf '\\n[prepared-by-hook]\\n' >> \"$1\"\n",
    );
    let session = repo.session();

    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");
    wait_panel_status(&panel, cx, "failed panel status");

    set_message(&panel, cx, "feat: rewritten by hook");
    poll_panel(&panel, cx);

    // 人为制造 index.lock：真实 git commit 失败（CommitError::Failed）。
    let lock_path = repo.path.join(".git").join("index.lock");
    std::fs::write(&lock_path, b"locked").expect("create index.lock");
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "index.lock failure");
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.failure_kind(), Some(CommitFailureKind::Failed));
        assert_eq!(view.last_outcome(), None);
        assert!(
            view.error_message()
                .is_some_and(|msg| msg.contains("提交失败") && msg.contains("草稿已保留")),
            "错误提示：{:?}",
            view.error_message()
        );
        assert_eq!(view.message_value(cx), "feat: rewritten by hook");
        assert_eq!(view.draft().message, "feat: rewritten by hook");
        assert_eq!(view.hook_output(), None);
    });
    assert_eq!(repo.commit_count(), 1, "失败提交未写入");
    let _ = std::fs::remove_file(&lock_path);

    // 清除锁后重试：成功并展示 prepare-commit-msg 改写后的 final_message。
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "retry after lock removed");
    let outcome = cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.failure_kind(), None);
        view.last_outcome().cloned().expect("outcome")
    });
    assert_eq!(
        outcome.final_message.trim_end(),
        repo.head_message(),
        "final_message 与 git 实际写入一致（含 prepare 钩子追加）"
    );
    assert!(outcome.final_message.contains("feat: rewritten by hook"));
    assert!(outcome.final_message.contains("[prepared-by-hook]"));
    assert_eq!(repo.commit_count(), 2);
    assert_eq!(repo.head_subject(), "feat: rewritten by hook");
    assert_visible(cx, handle, "commit-result-message");
    assert!(
        element_label(cx, handle, "commit-result-message").contains("[prepared-by-hook]"),
        "结果区应展示钩子改写后的最终信息"
    );
}

// ---------------------------------------------------------------------------
// GPUI：签名指示 / 单次覆盖（默认 → 失败；否 → --no-gpg-sign 成功）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn commit_panel_sign_override_controls_git_signing(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("sign-override");
    repo.commit_file("a.txt", "v1\n", "base");
    write(&repo.path, "a.txt", "v2\n");
    git(&repo.path, &["add", "a.txt"]);
    // 默认配置要求签名，但 gpg 程序不存在：不覆盖会失败，显式 --no-gpg-sign 成功。
    git(&repo.path, &["config", "commit.gpgsign", "true"]);
    git(
        &repo.path,
        &["config", "gpg.program", "/nonexistent/bosk-gpg-test"],
    );
    let session = repo.session();

    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");
    wait_panel_status(&panel, cx, "sign panel status");

    set_message(&panel, cx, "feat: signed path");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.draft().sign, None, "默认遵循 git 配置（None）");
    });

    // 默认档：git 签名失败 → 草稿保留 + 签名失败分类。
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "signing failure");
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(
            view.failure_kind(),
            Some(CommitFailureKind::SigningFailed),
            "签名失败应映射 SigningFailed：{:?}",
            view.error_message()
        );
        assert!(
            view.error_message()
                .is_some_and(|msg| msg.contains("签名失败") && msg.contains("草稿已保留")),
            "错误提示：{:?}",
            view.error_message()
        );
        assert_eq!(view.message_value(cx), "feat: signed path");
        assert_eq!(view.draft().sign, None);
    });
    assert_eq!(repo.commit_count(), 1, "签名失败不产生未签名提交");

    // 单次覆盖为「否」：--no-gpg-sign 成功。
    click(cx, handle, "commit-sign-no");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.draft().sign, Some(false));
    });
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "no-gpg-sign success");
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.failure_kind(), None);
        assert!(view.last_outcome().is_some());
    });
    assert_eq!(repo.commit_count(), 2);
    assert_eq!(repo.head_subject(), "feat: signed path");

    // 再切到「是」档：写回 Some(true)（不实际提交，避免依赖真实 GPG 密钥）。
    click(cx, handle, "commit-sign-yes");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        assert_eq!(
            panel.read(cx).commit_view().expect("view").draft().sign,
            Some(true)
        );
    });
    click(cx, handle, "commit-sign-default");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        assert_eq!(
            panel.read(cx).commit_view().expect("view").draft().sign,
            None
        );
    });
}

// ---------------------------------------------------------------------------
// GPUI：按仓库草稿保留（切换标签 / 面板重建不丢）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn commit_panel_drafts_survive_repo_switch_and_panel_recreation(cx: &mut TestAppContext) {
    init_app(cx);
    let repo_a = TestRepo::new("draft-a");
    repo_a.commit_file("a.txt", "a\n", "a1");
    let repo_b = TestRepo::new("draft-b");
    repo_b.commit_file("b.txt", "b\n", "b1");
    let session_a = repo_a.session();
    let session_b = repo_b.session();

    let mut handle_a = None;
    let (panel_a, cx) = cx.add_window_view(|window, cx| {
        handle_a = Some(window.window_handle());
        CommitPanel::with_session(window, cx, Arc::clone(&session_a))
    });
    let handle_a = handle_a.expect("window a");
    wait_panel_status(&panel_a, cx, "panel a status");
    focus_and_type(&panel_a, cx, handle_a, "draft for repo A");
    poll_panel(&panel_a, cx);
    click(cx, handle_a, "commit-amend");
    poll_panel(&panel_a, cx);
    click(cx, handle_a, "commit-sign-yes");
    poll_panel(&panel_a, cx);
    cx.read(|cx| {
        let view = panel_a.read(cx).commit_view().expect("view a");
        assert_eq!(view.draft().message, "draft for repo A");
        assert!(view.draft().amend);
        assert_eq!(view.draft().sign, Some(true));
    });

    // 仓库 B：自己的面板不带入 A 的草稿。
    let mut handle_b = None;
    let (panel_b, cx_b) = cx.add_window_view(|window, cx| {
        handle_b = Some(window.window_handle());
        CommitPanel::with_session(window, cx, Arc::clone(&session_b))
    });
    let handle_b = handle_b.expect("window b");
    wait_panel_status(&panel_b, cx_b, "panel b status");
    cx_b.read(|cx| {
        let view = panel_b.read(cx).commit_view().expect("view b");
        assert_eq!(view.repo_path(), repo_b.path.as_path());
        assert_eq!(view.message_value(cx), "");
        assert_eq!(view.draft(), &CommitDraft::default());
    });
    focus_and_type(&panel_b, cx_b, handle_b, "draft for repo B");
    poll_panel(&panel_b, cx_b);
    cx_b.read(|cx| {
        assert_eq!(
            stored_commit_draft(cx, &repo_a.path).map(|d| d.message),
            Some("draft for repo A".to_string())
        );
        assert_eq!(
            stored_commit_draft(cx, &repo_b.path).map(|d| d.message),
            Some("draft for repo B".to_string())
        );
    });

    // 重建仓库 A 面板（等同切标签 / 布局恢复后重建）：草稿与选项恢复。
    let (panel_a2, cx_a2) = cx_b.add_window_view(|window, cx| {
        CommitPanel::with_session(window, cx, Arc::clone(&session_a))
    });
    wait_panel_status(&panel_a2, cx_a2, "panel a2 status");
    cx_a2.read(|cx| {
        let view = panel_a2.read(cx).commit_view().expect("view a2");
        assert_eq!(view.message_value(cx), "draft for repo A");
        assert_eq!(view.draft().message, "draft for repo A");
        assert!(view.draft().amend);
        assert_eq!(view.draft().sign, Some(true));
    });
}

// ---------------------------------------------------------------------------
// GPUI：无仓库 / 无会话时禁用并提示；for_area 绑定注册表会话
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn commit_panel_without_repo_is_disabled_and_prompts(cx: &mut TestAppContext) {
    init_app(cx);
    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitPanel::new(cx)
    });
    let handle = handle.expect("window handle");
    cx.read(|cx| assert!(panel.read(cx).commit_view().is_none()));
    assert_visible(cx, handle, "commit-placeholder");
    assert!(
        element_label(cx, handle, "commit-placeholder").contains("未连接仓库"),
        "无仓库提示应显示未连接仓库"
    );
    cx.update_window(handle, |_view, window, _cx| {
        assert!(
            window
                .try_find(ElementId::Name(SharedString::from("commit-submit")))
                .is_none(),
            "无仓库时不提供提交按钮（禁用）"
        );
    })
    .expect("find submit");
}

#[gpui_kit::test]
fn commit_panel_for_area_binds_registered_tab_session(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("for-area");
    repo.commit_file("a.txt", "v1\n", "base");
    write(&repo.path, "a.txt", "v2\n");
    git(&repo.path, &["add", "a.txt"]);
    let session = repo.session();

    let area_id = cx.update(|cx| {
        let area_id = gpui_kit::AppContext::new(cx, |_cx| ()).entity_id();
        SessionRegistry::attach(
            cx,
            area_id,
            SessionEntry {
                session: Some(Arc::clone(&session)),
                error: None,
                diff: None,
            },
        );
        area_id
    });

    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitPanel::for_area(window, cx, Some(area_id))
    });
    let handle = handle.expect("window handle");
    wait_panel_status(&panel, cx, "for_area status");
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.repo_path(), repo.path.as_path());
    });
    set_message(&panel, cx, "feat: via for_area");
    poll_panel(&panel, cx);
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "for_area commit");
    assert_eq!(repo.head_subject(), "feat: via for_area");
}

// ---------------------------------------------------------------------------
// GPUI + Workbench：多标签各自含 CommitPanel，切标签后目标仓库正确
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn workbench_commit_panels_per_tab_and_switch_targets_active_repo(cx: &mut TestAppContext) {
    init_app(cx);
    let repo_a = TestRepo::new("tabs-a");
    repo_a.commit_file("a.txt", "a\n", "a1");
    write(&repo_a.path, "a-new.txt", "a staged\n");
    git(&repo_a.path, &["add", "a-new.txt"]);
    let repo_b = TestRepo::new("tabs-b");
    repo_b.commit_file("b.txt", "b\n", "b1");
    write(&repo_b.path, "b-new.txt", "b staged\n");
    git(&repo_b.path, &["add", "b-new.txt"]);

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(
                std::env::temp_dir().join(format!("bosk-commit-it-settings-{stamp}")),
                None,
            ),
        });
    });
    let (view, cx) = cx.add_window_view(|window, cx| {
        WorkbenchView::new(
            LayoutStore::new(std::env::temp_dir().join(format!("bosk-commit-it-layout-{stamp}"))),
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
    let initial_a = repo_a.head();
    let initial_b = repo_b.head();

    // 两个标签的默认布局 bottom 都含 CommitPanel。
    for ix in 0..2 {
        let dump = cx.update(|_window, cx| {
            let area = view.read(cx).tab_area(ix).expect("tab area").clone();
            area.read(cx).dump(cx)
        });
        let bottom = dump.bottom_dock.expect("bottom dock");
        let names: Vec<&str> = bottom
            .panel()
            .children
            .iter()
            .map(|child| child.panel_name.as_str())
            .collect();
        assert!(
            names.contains(&"CommitPanel"),
            "tab {ix} bottom dock 应含 CommitPanel：{names:?}"
        );
    }

    // 活动标签 = tab 0（repo A），注册表把 area 映射到对应仓库会话。
    let area_a_id = cx.update(|_window, cx| {
        let active = view
            .read(cx)
            .active_area()
            .expect("active area")
            .entity_id();
        let session = SessionRegistry::lookup(cx, active)
            .and_then(|entry| entry.session)
            .expect("session for active area");
        assert_eq!(session.repo_path(), repo_a.path.as_path());
        active
    });

    // 切到标签 2（Ctrl+2）→ 活动区域映射到 repo B。
    cx.simulate_keystrokes("ctrl-2");
    let (area_b_id, mapped_b) = cx.update(|_window, cx| {
        let active = view
            .read(cx)
            .active_area()
            .expect("active area")
            .entity_id();
        let mapped = SessionRegistry::lookup(cx, active)
            .and_then(|entry| entry.session)
            .expect("session for active area")
            .repo_path()
            .to_path_buf();
        (active, mapped)
    });
    assert_eq!(mapped_b, repo_b.path.as_path());
    assert_ne!(area_a_id, area_b_id);

    // 以切换后的活动区构建提交面板（与 Dock 重建同一 for_area 路径）：
    // 提交目标应是 repo B，repo A 不变。
    wait_until("both tab status loaded", Duration::from_secs(10), || {
        let a = session_a.status_snapshot();
        let b = session_b.status_snapshot();
        !a.loading && a.entries.is_some() && !b.loading && b.entries.is_some()
    });
    let mut handle = None;
    let (panel, cx2) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitPanel::for_area(window, cx, Some(area_b_id))
    });
    let handle = handle.expect("window handle");
    wait_panel_status(&panel, cx2, "tab B panel status");
    cx2.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.repo_path(), repo_b.path.as_path());
        assert_eq!(view.staged_rows().len(), 1);
        assert_eq!(view.staged_rows()[0].path, "b-new.txt");
    });
    set_message(&panel, cx2, "feat: commit from tab B");
    poll_panel(&panel, cx2);
    click(cx2, handle, "commit-submit");
    wait_commit_done(&panel, cx2, "tab B commit");
    cx2.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.failure_kind(), None);
        assert!(view.last_outcome().is_some());
    });
    assert_eq!(repo_b.head_subject(), "feat: commit from tab B");
    assert_ne!(repo_b.head(), initial_b);
    assert_eq!(repo_a.head(), initial_a, "repo A 不得被提交");
    assert_eq!(repo_a.commit_count(), 1);
    assert_eq!(repo_b.commit_count(), 2);
}
