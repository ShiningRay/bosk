//! Status 面板暂存 / 取消暂存 UI 集成测试（issue #115 / #112 UI 部分）：
//! - 真实临时 git 仓库：单文件暂存 / 取消暂存覆盖 untracked、modified、
//!   deleted、rename（`git mv` 暂存 rename 取消暂存需同时恢复旧/新路径；
//!   再暂存旧路径删除 + 新路径新增应被 git 识别回 rename）；
//! - 工具栏「全部暂存」/「全部取消暂存」按钮：真实点击 → `stage_all` /
//!   `unstage_all` → `git status --porcelain` / `git diff --cached` 断言；
//! - 操作后 Status 列表刷新 + 同一会话的提交/Amend 面板暂存列表刷新；
//! - 显式操作：打开面板不自动暂存 / 取消暂存；
//! - 错误路径：`index.lock` 阻塞 → 任务在飞禁用、错误条清晰提示
//!   LockConflict 且可重试；删除锁后再次点击成功；面板不崩；
//! - 多标签 Workbench：跟随活动标签仓库，切标签后操作命中正确仓库。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, Entity, SharedString, TestAppContext,
    VisualContext as _, VisualTestContext,
};
use ui_workbench::commit_graph::{CommitGraphSession, SessionRegistry};
use ui_workbench::panels::{CommitPanel, StatusPanel};
use ui_workbench::{
    FlatRow, LayoutStore, SettingsGlobal, SettingsStore, StageFailureKind, StageOperation,
    StatusGroup, StatusView, WorkbenchView, row_stage_action,
};

// ---------------------------------------------------------------------------
// 真实 git 仓库夹具（系统 git CLI；drop 时删除目录）
// ---------------------------------------------------------------------------

struct TestRepo {
    path: PathBuf,
}

impl TestRepo {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-status-stage-it-{name}-{}-{}",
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

    fn commit_files(&self, files: &[(&str, &str)], message: &str) {
        for (rel, content) in files {
            write(&self.path, rel, content);
        }
        git(&self.path, &["add", "."]);
        git(&self.path, &["commit", "-m", message, "-q"]);
    }

    fn session(&self) -> Arc<CommitGraphSession> {
        Arc::new(CommitGraphSession::open(&self.path).expect("open repo"))
    }

    fn porcelain(&self) -> String {
        git_out(&self.path, &["status", "--porcelain"])
    }

    fn cached_names(&self) -> BTreeSet<String> {
        git_out(&self.path, &["diff", "--cached", "--name-only"])
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.trim().to_string())
            .collect()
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
        .replace("\r\n", "\n")
        .trim_end_matches('\n')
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

fn wait_status_loaded(session: &Arc<CommitGraphSession>, what: &str) {
    wait_until(what, Duration::from_secs(10), || {
        let snap = session.status_snapshot();
        !snap.loading && snap.entries.is_some()
    });
}

// ---------------------------------------------------------------------------
// GPUI 驱动辅助
// ---------------------------------------------------------------------------

fn add_status_window(
    base: &TestAppContext,
    session: Arc<CommitGraphSession>,
) -> (Entity<StatusPanel>, AnyWindowHandle, VisualTestContext) {
    let mut cx = base.clone();
    let mut handle = None;
    let (panel, _) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        StatusPanel::with_session(window, cx, session)
    });
    let handle = handle.expect("window handle");
    (panel, handle, VisualTestContext::from_window(handle, base))
}

fn add_status_window_for_area(
    base: &TestAppContext,
    area_id: gpui_kit::EntityId,
) -> (Entity<StatusPanel>, AnyWindowHandle, VisualTestContext) {
    let mut cx = base.clone();
    let mut handle = None;
    let (panel, _) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        StatusPanel::for_area(window, cx, Some(area_id))
    });
    let handle = handle.expect("window handle");
    (panel, handle, VisualTestContext::from_window(handle, base))
}

fn add_commit_window(
    base: &TestAppContext,
    session: Arc<CommitGraphSession>,
) -> (Entity<CommitPanel>, AnyWindowHandle, VisualTestContext) {
    let mut cx = base.clone();
    let mut handle = None;
    let (panel, _) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitPanel::with_session(window, cx, session)
    });
    let handle = handle.expect("window handle");
    (panel, handle, VisualTestContext::from_window(handle, base))
}

fn render_frame(vcx: &mut VisualTestContext, handle: AnyWindowHandle) {
    vcx.update_window(handle, |_view, window, cx| window.render_frame(cx))
        .expect("render frame");
}

fn click(vcx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) {
    render_frame(vcx, handle);
    vcx.update_window(handle, |_view, window, cx| {
        window.click(ElementId::Name(SharedString::from(id.to_string())), cx);
    })
    .unwrap_or_else(|_| panic!("click {id}"));
}

fn assert_visible(vcx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) {
    render_frame(vcx, handle);
    vcx.update_window(handle, |_view, window, _cx| {
        let snapshot = window.find(ElementId::Name(SharedString::from(id.to_string())));
        assert!(snapshot.visible(), "{id} 应可见");
    })
    .unwrap_or_else(|_| panic!("find {id}"));
}

fn element_label(vcx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) -> String {
    render_frame(vcx, handle);
    vcx.update_window(handle, |_view, window, _cx| {
        let snapshot = window.find(ElementId::Name(SharedString::from(id.to_string())));
        snapshot.label().unwrap_or_default().to_string()
    })
    .unwrap_or_else(|_| panic!("label of {id}"))
}

fn poll_status_panel(panel: &Entity<StatusPanel>, vcx: &mut VisualTestContext) {
    vcx.update_window_entity(panel, |panel, _window, cx| {
        if let Some(view) = panel.status_view_mut() {
            view.poll_action(cx);
            view.poll_status(cx);
        }
    });
}

fn poll_commit_panel(panel: &Entity<CommitPanel>, vcx: &mut VisualTestContext) {
    vcx.update_window_entity(panel, |panel, _window, cx| {
        if let Some(view) = panel.commit_view_mut() {
            view.poll_status(cx);
        }
    });
}

fn wait_panel(
    panel: &Entity<StatusPanel>,
    session: &Arc<CommitGraphSession>,
    vcx: &mut VisualTestContext,
    what: &str,
    pred: impl Fn(&StatusView) -> bool,
) {
    let start = Instant::now();
    loop {
        poll_status_panel(panel, vcx);
        let snapshot_loaded = {
            let snap = session.status_snapshot();
            !snap.loading && snap.entries.is_some()
        };
        let matched = vcx.read(|cx| panel.read(cx).status_view().is_some_and(&pred));
        if snapshot_loaded && matched {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "等待超时：{what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_action_done(
    panel: &Entity<StatusPanel>,
    session: &Arc<CommitGraphSession>,
    vcx: &mut VisualTestContext,
    what: &str,
) {
    wait_panel(panel, session, vcx, what, |view| {
        !view.is_staging()
            && (view.action_error().is_some()
                || view
                    .notice()
                    .is_some_and(|notice| notice.as_ref().starts_with("已")))
    });
}

/// 按分组 + 路径定位虚拟列表行，再拼出该行操作按钮的元素 id。
fn row_action_id(
    panel: &Entity<StatusPanel>,
    vcx: &mut VisualTestContext,
    group: StatusGroup,
    path: &str,
) -> String {
    poll_status_panel(panel, vcx);
    let rows = vcx.read(|cx| {
        panel
            .read(cx)
            .status_view()
            .expect("status view")
            .flat_rows()
    });
    let (ix, row) = rows
        .iter()
        .enumerate()
        .find_map(|(ix, flat)| match flat {
            FlatRow::Entry(entry) if entry.group == group && entry.path == path => {
                Some((ix, entry))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("未找到行 {path}（{group:?}）：{rows:?}"));
    let action = row_stage_action(row).expect("row action");
    format!("status-row-{ix}-{}", action.key())
}

fn click_row_action(
    panel: &Entity<StatusPanel>,
    session: &Arc<CommitGraphSession>,
    vcx: &mut VisualTestContext,
    handle: AnyWindowHandle,
    group: StatusGroup,
    path: &str,
    what: &str,
) {
    let id = row_action_id(panel, vcx, group, path);
    click(vcx, handle, &id);
    wait_action_done(panel, session, vcx, what);
}

// ---------------------------------------------------------------------------
// 单文件暂存 / 取消暂存：untracked / modified / deleted / rename
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn row_stage_unstage_covers_untracked_modified_deleted_and_rename(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("row-actions");
    repo.commit_files(
        &[
            ("mod.txt", "mod v1\n"),
            ("kill.txt", "kill me\n"),
            ("ren-old.txt", "rename content\n"),
        ],
        "base",
    );
    // 脏工作区：未暂存 M + 未暂存 D + 未跟踪 + 已暂存 rename。
    write(&repo.path, "mod.txt", "mod v2\n");
    std::fs::remove_file(repo.path.join("kill.txt")).expect("remove kill.txt");
    write(&repo.path, "untracked.txt", "u\n");
    git(&repo.path, &["mv", "ren-old.txt", "ren-new.txt"]);
    assert!(
        repo.porcelain()
            .lines()
            .any(|line| line == "R  ren-old.txt -> ren-new.txt"),
        "初始应有 staged rename：{}",
        repo.porcelain()
    );

    let session = repo.session();
    let base: TestAppContext = (*cx).clone();
    let (panel, handle, mut vcx_owned) = add_status_window(&base, Arc::clone(&session));
    let vcx = &mut vcx_owned;
    wait_status_loaded(&session, "row actions status loaded");
    wait_panel(&panel, &session, vcx, "initial rows", |view| {
        view.counts().staged == 1 && view.counts().unstaged == 2 && view.counts().untracked == 1
    });
    vcx.read(|cx| {
        let view = panel.read(cx).status_view().expect("status view");
        assert_eq!(view.counts().staged, 1);
        assert_eq!(view.counts().unstaged, 2);
        assert_eq!(view.counts().untracked, 1);
        assert!(
            view.flat_rows().iter().any(|row| matches!(
                row,
                FlatRow::Entry(entry)
                    if entry.path == "ren-new.txt"
                        && entry.display == "ren-old.txt → ren-new.txt"
            )),
            "rename 行展示 orig → path"
        );
    });
    // 显式操作：仅打开面板 / 加载 status 不得自动暂存或取消暂存。
    assert_eq!(
        repo.cached_names(),
        BTreeSet::from(["ren-new.txt".to_string()]),
        "打开面板不应自动改写索引"
    );

    // 1) 暂存 untracked（? → A）。
    click_row_action(
        &panel,
        &session,
        vcx,
        handle,
        StatusGroup::Untracked,
        "untracked.txt",
        "stage untracked",
    );
    wait_panel(&panel, &session, vcx, "untracked staged", |view| {
        view.counts().untracked == 0
            && view.counts().staged == 2
            && view.flat_rows().iter().any(|row| {
                matches!(
                    row,
                    FlatRow::Entry(entry)
                        if entry.path == "untracked.txt" && entry.letter == "A"
                )
            })
    });
    assert!(
        repo.porcelain()
            .lines()
            .any(|line| line == "A  untracked.txt"),
        "git 索引应新增 untracked.txt：{}",
        repo.porcelain()
    );
    assert!(repo.cached_names().contains("untracked.txt"));
    assert_eq!(
        std::fs::read_to_string(repo.path.join("untracked.txt")).expect("worktree file"),
        "u\n",
        "暂存不改变工作区内容"
    );

    // 2) 暂存未暂存修改（ M → M ）。
    click_row_action(
        &panel,
        &session,
        vcx,
        handle,
        StatusGroup::Unstaged,
        "mod.txt",
        "stage modified",
    );
    wait_panel(&panel, &session, vcx, "modified staged", |view| {
        view.counts().staged == 3
            && view.counts().unstaged == 1
            && view.flat_rows().iter().any(|row| {
                matches!(
                    row,
                    FlatRow::Entry(entry)
                        if entry.path == "mod.txt"
                            && entry.group == StatusGroup::Staged
                            && entry.letter == "M"
                )
            })
    });
    assert!(
        repo.porcelain().lines().any(|line| line == "M  mod.txt"),
        "git 索引应暂存 mod.txt 修改：{}",
        repo.porcelain()
    );
    assert!(repo.cached_names().contains("mod.txt"));
    let cached_diff = git_out(&repo.path, &["diff", "--cached", "--", "mod.txt"]);
    assert!(
        cached_diff.contains("diff --git a/mod.txt b/mod.txt")
            && cached_diff.contains("-mod v1")
            && cached_diff.contains("+mod v2"),
        "git diff --cached 应包含工作区修改内容：{cached_diff}"
    );

    // 3) 暂存未暂存删除（ D → D ）。
    click_row_action(
        &panel,
        &session,
        vcx,
        handle,
        StatusGroup::Unstaged,
        "kill.txt",
        "stage deleted",
    );
    wait_panel(&panel, &session, vcx, "deleted staged", |view| {
        view.counts().staged == 4
            && view.counts().unstaged == 0
            && view.flat_rows().iter().any(|row| {
                matches!(
                    row,
                    FlatRow::Entry(entry)
                        if entry.path == "kill.txt"
                            && entry.group == StatusGroup::Staged
                            && entry.letter == "D"
                )
            })
    });
    assert!(
        repo.porcelain().lines().any(|line| line == "D  kill.txt"),
        "git 索引应暂存 kill.txt 删除：{}",
        repo.porcelain()
    );

    // 4) 取消暂存修改（M  →  M）：工作区保留改动。
    click_row_action(
        &panel,
        &session,
        vcx,
        handle,
        StatusGroup::Staged,
        "mod.txt",
        "unstage modified",
    );
    wait_panel(&panel, &session, vcx, "modified unstaged", |view| {
        view.counts().staged == 3
            && view.counts().unstaged == 1
            && view.flat_rows().iter().any(|row| {
                matches!(
                    row,
                    FlatRow::Entry(entry)
                        if entry.path == "mod.txt"
                            && entry.group == StatusGroup::Unstaged
                            && entry.letter == "M"
                )
            })
    });
    assert!(
        repo.porcelain().lines().any(|line| line == " M mod.txt"),
        "取消暂存后 mod.txt 应回到未暂存修改：{}",
        repo.porcelain()
    );
    assert!(!repo.cached_names().contains("mod.txt"));
    assert_eq!(
        std::fs::read_to_string(repo.path.join("mod.txt")).expect("worktree mod"),
        "mod v2\n",
        "取消暂存不得改动工作区"
    );

    // 5) 取消暂存 rename（R  →  D + ??）：必须同时恢复旧路径索引与移除新路径。
    click_row_action(
        &panel,
        &session,
        vcx,
        handle,
        StatusGroup::Staged,
        "ren-new.txt",
        "unstage staged rename",
    );
    wait_panel(&panel, &session, vcx, "rename unstaged", |view| {
        view.counts().staged == 2
            && view.flat_rows().iter().any(|row| {
                matches!(
                    row,
                    FlatRow::Entry(entry)
                        if entry.path == "ren-old.txt"
                            && entry.group == StatusGroup::Unstaged
                            && entry.letter == "D"
                )
            })
            && view.flat_rows().iter().any(|row| {
                matches!(
                    row,
                    FlatRow::Entry(entry)
                        if entry.path == "ren-new.txt"
                            && entry.group == StatusGroup::Untracked
                            && entry.letter == "?"
                )
            })
    });
    let porcelain = repo.porcelain();
    assert!(
        porcelain.lines().any(|line| line.trim() == "D ren-old.txt")
            && porcelain
                .lines()
                .any(|line| line.trim() == "?? ren-new.txt"),
        "rename 取消暂存应恢复旧路径索引并保留的工作区新文件为未跟踪：{porcelain}"
    );
    assert!(
        !porcelain.contains("->"),
        "取消暂存后不应残留 staged rename：{porcelain}"
    );
    assert_eq!(
        git_out(&repo.path, &["ls-files", "--", "ren-new.txt"]),
        "",
        "新路径应从索引移除"
    );
    assert_eq!(
        git_out(&repo.path, &["ls-files", "--", "ren-old.txt"]),
        "ren-old.txt",
        "旧路径应恢复到索引（HEAD）"
    );

    // 6) 重新暂存 rename：先暂存旧路径删除，再暂存新路径新增 → git 识别回 rename。
    click_row_action(
        &panel,
        &session,
        vcx,
        handle,
        StatusGroup::Unstaged,
        "ren-old.txt",
        "re-stage rename old deletion",
    );
    wait_panel(&panel, &session, vcx, "old deletion staged", |view| {
        view.counts().staged == 3
            && view.counts().unstaged == 1
            && view.flat_rows().iter().any(|row| {
                matches!(
                    row,
                    FlatRow::Entry(entry)
                        if entry.path == "ren-old.txt"
                            && entry.group == StatusGroup::Staged
                            && entry.letter == "D"
                )
            })
    });
    click_row_action(
        &panel,
        &session,
        vcx,
        handle,
        StatusGroup::Untracked,
        "ren-new.txt",
        "re-stage rename new add",
    );
    wait_panel(&panel, &session, vcx, "rename staged again", |view| {
        view.flat_rows().iter().any(|row| {
            matches!(
                row,
                FlatRow::Entry(entry)
                    if entry.path == "ren-new.txt"
                        && entry.group == StatusGroup::Staged
                        && entry.letter == "R"
                        && entry.display == "ren-old.txt → ren-new.txt"
            )
        })
    });
    let porcelain = repo.porcelain();
    assert!(
        porcelain
            .lines()
            .any(|line| line == "R  ren-old.txt -> ren-new.txt"),
        "重新暂存后 git 应识别为 rename：{porcelain}"
    );
}

// ---------------------------------------------------------------------------
// 全部暂存 / 全部取消暂存 + 提交面板暂存列表刷新 + 显式操作
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn stage_all_and_unstage_all_refresh_status_and_commit_panel(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("all-ops");
    repo.commit_files(&[("a.txt", "a v1\n"), ("b.txt", "b v1\n")], "base");
    write(&repo.path, "a.txt", "a v2\n");
    std::fs::remove_file(repo.path.join("b.txt")).expect("remove b.txt");
    write(&repo.path, "c.txt", "c new\n");

    let session = repo.session();
    let base: TestAppContext = (*cx).clone();
    let (panel, handle, mut status_cx_owned) = add_status_window(&base, Arc::clone(&session));
    let vcx = &mut status_cx_owned;
    wait_status_loaded(&session, "stage-all status loaded");
    wait_panel(&panel, &session, vcx, "initial stage-all rows", |view| {
        view.counts().staged == 0 && view.counts().unstaged == 2 && view.counts().untracked == 1
    });

    // 同一会话的提交 / Amend 面板：初始暂存列表为空。
    let (commit_panel, _commit_handle, mut commit_cx_owned) =
        add_commit_window(&base, Arc::clone(&session));
    let commit_vcx = &mut commit_cx_owned;
    poll_commit_panel(&commit_panel, commit_vcx);
    commit_vcx.read(|cx| {
        let view = commit_panel.read(cx).commit_view().expect("commit view");
        assert!(view.staged_rows().is_empty(), "初始暂存列表为空");
        assert_eq!(view.counts().unstaged, 2);
        assert_eq!(view.counts().untracked, 1);
    });

    // 显式操作：初始「全部取消暂存」禁用（点击无效），打开面板不改索引。
    assert!(repo.cached_names().is_empty());
    assert_visible(vcx, handle, "status-stage-all");
    assert_visible(vcx, handle, "status-unstage-all");
    click(vcx, handle, "status-unstage-all");
    poll_status_panel(&panel, vcx);
    vcx.read(|cx| {
        let view = panel.read(cx).status_view().expect("status view");
        assert!(!view.is_staging(), "暂存区为空时「全部取消暂存」禁用");
        assert!(view.action_error().is_none());
    });
    assert!(repo.cached_names().is_empty());

    // 点击「全部暂存」→ stage_all → 三个文件全进索引。
    click(vcx, handle, "status-stage-all");
    wait_action_done(&panel, &session, vcx, "stage_all done");
    wait_panel(&panel, &session, vcx, "all staged rows", |view| {
        view.counts().staged == 3 && view.counts().unstaged == 0 && view.counts().untracked == 0
    });
    let porcelain = repo.porcelain();
    assert!(
        porcelain.lines().any(|line| line == "M  a.txt"),
        "{porcelain}"
    );
    assert!(
        porcelain.lines().any(|line| line == "D  b.txt"),
        "{porcelain}"
    );
    assert!(
        porcelain.lines().any(|line| line == "A  c.txt"),
        "{porcelain}"
    );
    assert_eq!(
        repo.cached_names(),
        BTreeSet::from([
            "a.txt".to_string(),
            "b.txt".to_string(),
            "c.txt".to_string()
        ])
    );
    poll_commit_panel(&commit_panel, commit_vcx);
    commit_vcx.read(|cx| {
        let view = commit_panel.read(cx).commit_view().expect("commit view");
        let staged: Vec<(String, &str)> = view
            .staged_rows()
            .iter()
            .map(|row| (row.path.clone(), row.letter))
            .collect();
        assert_eq!(staged.len(), 3, "提交面板暂存列表应同步刷新：{staged:?}");
        assert!(staged.contains(&("a.txt".to_string(), "M")));
        assert!(staged.contains(&("b.txt".to_string(), "D")));
        assert!(staged.contains(&("c.txt".to_string(), "A")));
    });
    vcx.read(|cx| {
        let view = panel.read(cx).status_view().expect("status view");
        assert_eq!(view.counts().staged, 3);
        assert!(view.notice().is_some_and(|n| n.contains("已全部暂存")));
    });

    // 点击「全部取消暂存」→ unstage_all → 索引清空，工作区改动保留。
    click(vcx, handle, "status-unstage-all");
    wait_action_done(&panel, &session, vcx, "unstage_all done");
    wait_panel(&panel, &session, vcx, "all unstaged rows", |view| {
        view.counts().staged == 0 && view.counts().unstaged == 2 && view.counts().untracked == 1
    });
    let porcelain = repo.porcelain();
    assert!(
        porcelain.lines().any(|line| line == " M a.txt"),
        "{porcelain}"
    );
    assert!(
        porcelain.lines().any(|line| line == " D b.txt"),
        "{porcelain}"
    );
    assert!(
        porcelain.lines().any(|line| line == "?? c.txt"),
        "{porcelain}"
    );
    assert!(repo.cached_names().is_empty(), "全部取消暂存后索引应为空");
    assert_eq!(
        std::fs::read_to_string(repo.path.join("a.txt")).expect("a worktree"),
        "a v2\n",
        "取消暂存保留工作区改动"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path.join("c.txt")).expect("c worktree"),
        "c new\n",
        "取消暂存保留未跟踪文件"
    );
    assert!(
        !repo.path.join("b.txt").exists(),
        "取消暂存不恢复删除的文件"
    );
    poll_commit_panel(&commit_panel, commit_vcx);
    commit_vcx.read(|cx| {
        let view = commit_panel.read(cx).commit_view().expect("commit view");
        assert!(
            view.staged_rows().is_empty(),
            "全部取消暂存后提交面板暂存列表应清空"
        );
        assert_eq!(view.counts().unstaged, 2);
        assert_eq!(view.counts().untracked, 1);
    });
}

// ---------------------------------------------------------------------------
// 错误路径：index.lock 阻塞 → 进行中禁用 / 错误提示 / 删除锁后可重试
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn index_lock_shows_clear_error_disables_actions_and_can_retry(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("lock");
    repo.commit_files(&[("a.txt", "a v1\n")], "base");
    write(&repo.path, "a.txt", "a v2\n");

    let session = repo.session();
    let base: TestAppContext = (*cx).clone();
    let (panel, handle, mut vcx_owned) = add_status_window(&base, Arc::clone(&session));
    let vcx = &mut vcx_owned;
    wait_status_loaded(&session, "lock status loaded");
    wait_panel(&panel, &session, vcx, "lock initial row", |view| {
        view.counts().unstaged == 1 && view.counts().staged == 0
    });

    // 人为持有 index.lock（模拟其它 git 进程写索引）。
    let lock_path = repo.path.join(".git").join("index.lock");
    std::fs::write(&lock_path, "locked by test\n").expect("write index.lock");

    let id = row_action_id(&panel, vcx, StatusGroup::Unstaged, "a.txt");
    click(vcx, handle, &id);
    // 任务发起后同帧即处于进行中：按钮禁用、暂存提示可见、重复请求被拒绝。
    let busy = vcx.read(|cx| {
        let view = panel.read(cx).status_view().expect("status view");
        assert!(view.is_staging(), "点击后应进入进行中状态");
        assert_eq!(view.staging_operation(), Some(StageOperation::StagePaths));
        assert!(view.status().to_string().contains("正在暂存"));
        true
    });
    assert!(busy);
    assert_visible(vcx, handle, "status-staging");
    assert!(
        element_label(vcx, handle, "status-staging").contains("正在暂存"),
        "进行中提示应可见"
    );
    let second = vcx.update_window_entity(&panel, |panel, _window, cx| {
        panel
            .status_view_mut()
            .expect("status view")
            .request_stage_all(cx)
    });
    assert!(!second, "进行中时新的暂存请求应被禁用/拒绝");

    // 锁存在：retry_on_lock 重试耗尽 → LockConflict 错误条，面板不崩、索引不变。
    wait_action_done(&panel, &session, vcx, "lock conflict error");
    vcx.read(|cx| {
        let view = panel.read(cx).status_view().expect("status view");
        assert!(!view.is_staging());
        assert_eq!(view.staging_operation(), None);
        assert_eq!(
            view.action_failure_kind(),
            Some(StageFailureKind::LockConflict)
        );
        let error = view.action_error().expect("action error");
        assert!(
            error.contains("index.lock"),
            "错误应说明 index.lock：{error}"
        );
        assert!(
            error.contains("LockConflict"),
            "错误应标明 LockConflict：{error}"
        );
        assert!(error.contains("可重试"), "错误应提示可重试：{error}");
        assert!(
            !view.status().to_string().contains("正在暂存"),
            "结束后不应残留进行中提示"
        );
    });
    assert!(repo.cached_names().is_empty(), "锁冲突不得改写索引");
    assert!(
        repo.porcelain().lines().any(|line| line == " M a.txt"),
        "工作区修改保持未暂存：{}",
        repo.porcelain()
    );
    assert_visible(vcx, handle, "status-action-error");
    let banner = element_label(vcx, handle, "status-action-error");
    assert!(
        banner.contains("index.lock"),
        "错误条应可见且含 index.lock：{banner}"
    );

    // 释放锁 → 再次显式点击同一行 → 成功且错误清空。
    std::fs::remove_file(&lock_path).expect("remove index.lock");
    let id = row_action_id(&panel, vcx, StatusGroup::Unstaged, "a.txt");
    click(vcx, handle, &id);
    wait_action_done(&panel, &session, vcx, "retry stage after lock removed");
    wait_panel(&panel, &session, vcx, "staged after retry", |view| {
        view.counts().staged == 1
            && view.counts().unstaged == 0
            && view.action_error().is_none()
            && view.action_failure_kind().is_none()
    });
    assert!(
        repo.porcelain().lines().any(|line| line == "M  a.txt"),
        "释放锁后重试成功：{}",
        repo.porcelain()
    );
    assert_eq!(repo.cached_names(), BTreeSet::from(["a.txt".to_string()]));
}

// ---------------------------------------------------------------------------
// unborn HEAD：暂存 / 取消暂存走 git-write 的 reset 回退路径
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn stage_and_unstage_single_file_on_unborn_head(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("unborn");
    write(&repo.path, "first.txt", "hello\n");

    let session = repo.session();
    let base: TestAppContext = (*cx).clone();
    let (panel, handle, mut vcx_owned) = add_status_window(&base, Arc::clone(&session));
    let vcx = &mut vcx_owned;
    wait_status_loaded(&session, "unborn status loaded");
    wait_panel(&panel, &session, vcx, "unborn untracked row", |view| {
        view.counts().untracked == 1 && view.counts().staged == 0
    });

    click_row_action(
        &panel,
        &session,
        vcx,
        handle,
        StatusGroup::Untracked,
        "first.txt",
        "stage on unborn",
    );
    wait_panel(&panel, &session, vcx, "unborn staged row", |view| {
        view.counts().staged == 1 && view.counts().untracked == 0
    });
    assert_eq!(repo.porcelain(), "A  first.txt");
    assert_eq!(
        git_out(&repo.path, &["diff", "--cached", "--name-only"]),
        "first.txt"
    );

    click_row_action(
        &panel,
        &session,
        vcx,
        handle,
        StatusGroup::Staged,
        "first.txt",
        "unstage on unborn",
    );
    wait_panel(&panel, &session, vcx, "unborn unstaged again", |view| {
        view.counts().staged == 0 && view.counts().untracked == 1
    });
    assert_eq!(repo.porcelain(), "?? first.txt");
    assert!(repo.cached_names().is_empty());
    assert_eq!(
        std::fs::read_to_string(repo.path.join("first.txt")).expect("worktree"),
        "hello\n",
        "unborn 取消暂存保留工作区文件"
    );
}

// ---------------------------------------------------------------------------
// 多标签：Workbench 每标签 StatusPanel 绑定自己的仓库，切标签后正确
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn workbench_stage_actions_follow_active_tab_repo(cx: &mut TestAppContext) {
    init_app(cx);
    let repo_a = TestRepo::new("tabs-a");
    repo_a.commit_files(&[("a.txt", "a v1\n")], "a base");
    write(&repo_a.path, "a.txt", "a v2\n");
    write(&repo_a.path, "a-new.txt", "a new\n");
    let repo_b = TestRepo::new("tabs-b");
    repo_b.commit_files(&[("b.txt", "b v1\n")], "b base");
    write(&repo_b.path, "b.txt", "b v2\n");
    write(&repo_b.path, "b-new.txt", "b new\n");

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(
                std::env::temp_dir().join(format!("bosk-stage-it-settings-{stamp}")),
                None,
            ),
        });
    });
    let base: TestAppContext = (*cx).clone();
    let mut wb_handle = None;
    let (view, _) = cx.add_window_view(|window, cx| {
        wb_handle = Some(window.window_handle());
        WorkbenchView::new(
            LayoutStore::new(std::env::temp_dir().join(format!("bosk-stage-it-layout-{stamp}"))),
            vec![repo_a.path.clone(), repo_b.path.clone()],
            None,
            window,
            cx,
        )
    });
    let wb_handle = wb_handle.expect("workbench handle");
    let mut wb_owned = VisualTestContext::from_window(wb_handle, &base);
    let vcx = &mut wb_owned;
    let session_a = vcx
        .update(|_window, cx| view.read(cx).session_at(0).cloned())
        .expect("session a");
    let session_b = vcx
        .update(|_window, cx| view.read(cx).session_at(1).cloned())
        .expect("session b");

    // 两个标签的默认底 dock 都含 StatusPanel。
    for ix in 0..2 {
        let dump = vcx.update(|_window, cx| {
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
            names.contains(&"StatusPanel"),
            "tab {ix} bottom dock 应含 StatusPanel：{names:?}"
        );
    }
    wait_status_loaded(&session_a, "tab a status loaded");
    wait_status_loaded(&session_b, "tab b status loaded");

    // 活动标签 = tab 0（repo A）。
    let area_a_id = vcx.update(|_window, cx| {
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
    let (panel_a, handle_a, mut panel_a_owned) = add_status_window_for_area(&base, area_a_id);
    let pa_cx = &mut panel_a_owned;
    wait_panel(&panel_a, &session_a, pa_cx, "tab a panel rows", |view| {
        view.flat_rows().iter().any(|row| {
            matches!(
                row,
                FlatRow::Entry(entry) if entry.path == "a-new.txt"
            )
        })
    });
    pa_cx.read(|cx| {
        let rows = panel_a
            .read(cx)
            .status_view()
            .expect("panel a view")
            .flat_rows();
        assert!(
            !rows.iter().any(|row| matches!(
                row,
                FlatRow::Entry(entry) if entry.path == "b-new.txt"
            )),
            "tab A 面板不应出现 repo B 的条目"
        );
    });
    click(pa_cx, handle_a, "status-stage-all");
    wait_action_done(&panel_a, &session_a, pa_cx, "tab A stage_all");
    wait_panel(&panel_a, &session_a, pa_cx, "tab A all staged", |view| {
        view.counts().staged == 2 && view.counts().unstaged == 0 && view.counts().untracked == 0
    });
    assert_eq!(
        repo_a.cached_names(),
        BTreeSet::from(["a-new.txt".to_string(), "a.txt".to_string()]),
        "tab A 的操作应只暂存 repo A"
    );
    assert!(
        repo_b.cached_names().is_empty(),
        "tab A 的操作不得影响 repo B 索引"
    );
    assert!(repo_b.porcelain().lines().any(|line| line == " M b.txt"));
    assert!(
        repo_b
            .porcelain()
            .lines()
            .any(|line| line == "?? b-new.txt")
    );

    // 切到标签 2（Ctrl+2）→ 活动区域映射到 repo B；新面板只操作 repo B。
    vcx.simulate_keystrokes("ctrl-2");
    let area_b_id = vcx.update(|_window, cx| {
        let active = view
            .read(cx)
            .active_area()
            .expect("active area")
            .entity_id();
        let session = SessionRegistry::lookup(cx, active)
            .and_then(|entry| entry.session)
            .expect("session for active area");
        assert_eq!(session.repo_path(), repo_b.path.as_path());
        active
    });
    assert_ne!(area_a_id, area_b_id);
    wait_status_loaded(&session_b, "tab b status loaded after switch");
    let (panel_b, handle_b, mut panel_b_owned) = add_status_window_for_area(&base, area_b_id);
    let pb_cx = &mut panel_b_owned;
    wait_panel(&panel_b, &session_b, pb_cx, "tab b panel rows", |view| {
        view.flat_rows().iter().any(|row| {
            matches!(
                row,
                FlatRow::Entry(entry) if entry.path == "b-new.txt"
            )
        })
    });
    pb_cx.read(|cx| {
        let rows = panel_b
            .read(cx)
            .status_view()
            .expect("panel b view")
            .flat_rows();
        assert!(
            !rows.iter().any(|row| matches!(
                row,
                FlatRow::Entry(entry) if entry.path == "a-new.txt"
            )),
            "tab B 面板不应出现 repo A 的条目"
        );
    });
    click_row_action(
        &panel_b,
        &session_b,
        pb_cx,
        handle_b,
        StatusGroup::Untracked,
        "b-new.txt",
        "tab B stage untracked",
    );
    wait_panel(&panel_b, &session_b, pb_cx, "tab B row staged", |view| {
        view.counts().staged == 1 && view.counts().untracked == 0
    });
    assert_eq!(
        repo_b.cached_names(),
        BTreeSet::from(["b-new.txt".to_string()]),
        "切标签后的行操作应命中 repo B"
    );
    assert_eq!(
        repo_a.cached_names(),
        BTreeSet::from(["a-new.txt".to_string(), "a.txt".to_string()]),
        "repo A 索引不应被 tab B 的操作改动"
    );
    assert!(
        repo_a
            .porcelain()
            .lines()
            .all(|line| !line.starts_with(' ')),
        "repo A 暂存状态保持不变：{}",
        repo_a.porcelain()
    );
    assert!(
        repo_b.porcelain().lines().any(|line| line == " M b.txt"),
        "repo B 其余修改保持不变：{}",
        repo_b.porcelain()
    );

    // tab B 全部取消暂存：只影响 repo B，repo A 仍保持已暂存。
    click(pb_cx, handle_b, "status-unstage-all");
    wait_action_done(&panel_b, &session_b, pb_cx, "tab B unstage_all");
    wait_panel(&panel_b, &session_b, pb_cx, "tab B unstaged", |view| {
        view.counts().staged == 0 && view.counts().unstaged == 1 && view.counts().untracked == 1
    });
    assert!(repo_b.cached_names().is_empty());
    assert_eq!(
        repo_a.cached_names(),
        BTreeSet::from(["a-new.txt".to_string(), "a.txt".to_string()]),
        "tab B 取消暂存不得影响 repo A 索引"
    );

    pa_cx.update(|window, _| window.remove_window());
    pb_cx.update(|window, _| window.remove_window());
    drop(panel_a);
    drop(panel_b);
    drop(view);
    vcx.update(|window, _| window.remove_window());
    vcx.run_until_parked();
    base.update(|cx| {
        assert!(SessionRegistry::is_empty(cx), "关闭后会话注册表应清空");
    });
}
