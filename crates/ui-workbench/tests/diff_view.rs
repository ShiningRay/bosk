//! Diff 视图整合测试（issue #19 验收）：
//! - [`ui_workbench::run_git_bounded`]：正常输出 / 预取消 / 超时 kill /
//!   有界截断（真实 git 子进程）；
//! - numstat -z 解析（真实 rename 提交）；
//! - [`ui_workbench::DiffBridge`]：文件列表 / 全 commit patch / 缓存命中 /
//!   快速切换取消旧任务（epoch 令牌）；
//! - GPUI 面板：hub 选中 → 文件列表 + Diff 就绪（`DiffPanel::with_entry`）。
//!
//! 真实 git 仓库夹具需要 PATH 中的 `git`（与 commit_graph 测试同一约束）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use git_engine::Oid;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use task_scheduler::CancelToken;
use ui_workbench::commit_graph::{CommitGraphSession, SessionEntry};
use ui_workbench::diff_view::{DiffBridge, PatchContent, PatchView};
use ui_workbench::panels::DiffPanel;
use ui_workbench::{LayoutStore, SettingsGlobal, SettingsStore, WorkbenchView};
use viewmodels::DiffState as VmDiffState;

// ---------------------------------------------------------------------------
// 真实 git 仓库夹具（git CLI；drop 时删除目录）
// ---------------------------------------------------------------------------

struct TestRepo {
    path: PathBuf,
}

impl TestRepo {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-diff-it-{name}-{}-{}",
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

    /// 基础提交：src/lib.rs（3 行）+ readme.md。
    fn commit_base(&self) -> Oid {
        std::fs::create_dir_all(self.path.join("src")).expect("mkdir src");
        std::fs::write(self.path.join("src/lib.rs"), "line1\nline2\nline3\n").expect("write");
        std::fs::write(self.path.join("readme.md"), "# demo\n").expect("write");
        git(&self.path, &["add", "."]);
        git(&self.path, &["commit", "-m", "base commit", "-q"]);
        self.head()
    }

    /// 普通 commit：改 1 行 + 新增 2 行 + 新文件（diff ≤ 2000 行）。
    fn commit_small(&self) -> Oid {
        std::fs::write(
            self.path.join("src/lib.rs"),
            "line1\nCHANGED\nline3\nline4\n",
        )
        .expect("write");
        std::fs::write(self.path.join("src/new.rs"), "fn a() {}\nfn b() {}\n").expect("write");
        git(&self.path, &["add", "."]);
        git(&self.path, &["commit", "-m", "small commit", "-q"]);
        self.head()
    }

    /// rename 提交（无内容变化）。
    fn commit_rename(&self) -> Oid {
        git(&self.path, &["mv", "readme.md", "README.md"]);
        git(&self.path, &["commit", "-m", "rename commit", "-q"]);
        self.head()
    }

    fn head(&self) -> Oid {
        let out = git_out(&self.path, &["rev-parse", "HEAD"]);
        Oid::from_hex(out.trim()).expect("oid from rev-parse")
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

/// 真实时间轮询（后台任务是真实 OS 线程；GPUI 测试时钟不推进它们）。
fn wait_until<T>(what: &str, timeout: Duration, mut read: impl FnMut() -> Option<T>) -> T {
    let start = std::time::Instant::now();
    loop {
        if let Some(v) = read() {
            return v;
        }
        assert!(start.elapsed() < timeout, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------------
// run_git_bounded
// ---------------------------------------------------------------------------

#[test]
fn git_runner_runs_and_returns_stdout() {
    let repo = TestRepo::new("runner-ok");
    repo.commit_base();
    let token = CancelToken::new();
    let (out, truncated) = ui_workbench::run_git_bounded(
        &repo.path,
        &["rev-parse", "HEAD"],
        &token,
        Duration::from_secs(10),
        u64::MAX,
    )
    .expect("run git");
    assert!(!truncated);
    let hex = String::from_utf8(out).expect("utf8");
    assert_eq!(hex.trim().len(), 40, "rev-parse 输出完整 40 位 hex");
    assert!(hex.trim().chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn git_runner_cancelled_before_spawn_never_spawns() {
    let repo = TestRepo::new("runner-cancel");
    let token = CancelToken::new();
    token.cancel();
    let err = ui_workbench::run_git_bounded(
        &repo.path,
        &["rev-parse", "HEAD"],
        &token,
        Duration::from_secs(10),
        u64::MAX,
    )
    .expect_err("预取消必须直接返回 Cancelled");
    assert!(
        err.to_string().contains("取消"),
        "错误应表达取消语义：{err}"
    );
}

#[test]
fn git_runner_timeout_kills_process_tree() {
    let repo = TestRepo::new("runner-timeout");
    let token = CancelToken::new();
    // 1ns 预算：spawn 后首轮观察即超时 kill（进程不可能在 1ns 内退出）。
    let err = ui_workbench::run_git_bounded(
        &repo.path,
        &["rev-parse", "HEAD"],
        &token,
        Duration::from_nanos(1),
        u64::MAX,
    )
    .expect_err("1ns 预算必然超时");
    assert!(
        err.to_string().contains("超时"),
        "错误应表达超时语义：{err}"
    );
}

#[test]
fn git_runner_bounds_stdout_and_reports_truncation() {
    let repo = TestRepo::new("runner-bound");
    repo.commit_base();
    let token = CancelToken::new();
    // numstat 输出远大于 4 字节 → 有界读满即截断。
    let (out, truncated) = ui_workbench::run_git_bounded(
        &repo.path,
        &[
            "-c",
            "core.autocrlf=false",
            "diff-tree",
            "-r",
            "--numstat",
            "-M",
            "-z",
            "--no-commit-id",
            "--root",
            &repo.head().to_string(),
        ],
        &token,
        Duration::from_secs(10),
        4,
    )
    .expect("bounded run");
    assert!(truncated, "读满上限必须报告截断");
    assert_eq!(out.len(), 4, "截断输出不得超过 max_bytes");
}

// ---------------------------------------------------------------------------
// numstat -z（真实 rename 提交）
// ---------------------------------------------------------------------------

#[test]
fn numstat_pipeline_parses_real_rename_and_counts() {
    let repo = TestRepo::new("numstat-real");
    let base = repo.commit_base();
    let small = repo.commit_small();
    let renamed = repo.commit_rename();
    let token = CancelToken::new();

    // 普通 commit：1 改 + 1 删 + 2 增（src/lib.rs）+ 新文件（src/new.rs 2 行）。
    let (out, truncated) = ui_workbench::run_git_bounded(
        &repo.path,
        &[
            "-c",
            "core.autocrlf=false",
            "diff-tree",
            "-r",
            "--numstat",
            "-M",
            "-z",
            "--no-commit-id",
            &base.to_string(),
            &small.to_string(),
        ],
        &token,
        Duration::from_secs(10),
        u64::MAX,
    )
    .expect("numstat run");
    assert!(!truncated);
    let files = ui_workbench::parse_numstat_z(&out).expect("parse");
    assert_eq!(files.len(), 2, "两个变更文件：{files:?}");
    let lib = files
        .iter()
        .find(|f| f.path == "src/lib.rs")
        .expect("lib.rs");
    assert_eq!((lib.added, lib.deleted), (Some(2), Some(1)));
    let new = files
        .iter()
        .find(|f| f.path == "src/new.rs")
        .expect("new.rs");
    assert_eq!((new.added, new.deleted), (Some(2), Some(0)));

    // rename 提交：old→new 路径成对出现，行数 0/0。
    let (out, _) = ui_workbench::run_git_bounded(
        &repo.path,
        &[
            "-c",
            "core.autocrlf=false",
            "diff-tree",
            "-r",
            "--numstat",
            "-M",
            "-z",
            "--no-commit-id",
            &small.to_string(),
            &renamed.to_string(),
        ],
        &token,
        Duration::from_secs(10),
        u64::MAX,
    )
    .expect("numstat rename run");
    let files = ui_workbench::parse_numstat_z(&out).expect("parse rename");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "README.md");
    assert_eq!(files[0].old_path.as_deref(), Some("readme.md"));
    assert_eq!((files[0].added, files[0].deleted), (Some(0), Some(0)));
}

// ---------------------------------------------------------------------------
// DiffBridge：文件列表 / patch / 缓存 / 取消
// ---------------------------------------------------------------------------

#[test]
fn bridge_file_list_loads_and_then_hits_cache() {
    let repo = TestRepo::new("bridge-list");
    let base = repo.commit_base();
    let small = repo.commit_small();
    let session = repo.session();
    let bridge = DiffBridge::new(Arc::clone(&session));

    // 首次：后台任务 → Ready。
    let _handle = bridge
        .request_file_list(small, Some(base))
        .expect("首次应有后台任务");
    let epoch = bridge.list_model().current_epoch();
    let payload = wait_until("file list ready", Duration::from_secs(10), || match bridge
        .list_model()
        .snapshot()
    {
        VmDiffState::Ready(snap) if snap.epoch() == epoch => Some(snap),
        _ => None,
    });
    assert_eq!(*payload.target(), viewmodels::DiffTarget::Commit(small));
    assert!(!payload.payload().from_cache);
    assert_eq!(payload.payload().files.len(), 2);
    assert!(payload.payload().load_ms > 0.0, "子进程耗时应被记录");

    // 二次：缓存命中 → 同步投递（无后台任务）。
    let second = bridge.request_file_list(small, Some(base));
    assert!(second.is_none(), "缓存命中不得再派任务");
    match bridge.list_model().snapshot() {
        VmDiffState::Ready(snap) => assert!(snap.payload().from_cache, "第二次应为缓存命中"),
        other => panic!("expected ready, got {other:?}"),
    }
    assert_eq!(bridge.cache_len(), 1, "仅文件列表一条缓存");
}

#[test]
fn bridge_commit_patch_loads_parses_and_hits_cache() {
    let repo = TestRepo::new("bridge-patch");
    let base = repo.commit_base();
    let small = repo.commit_small();
    let session = repo.session();
    let bridge = DiffBridge::new(Arc::clone(&session));

    let _handle = bridge
        .request_commit_patch(small, Some(base))
        .expect("首次应有后台任务");
    let epoch = bridge.patch_model().current_epoch();
    let payload = wait_until("patch ready", Duration::from_secs(10), || {
        match bridge.patch_model().snapshot() {
            VmDiffState::Ready(snap) if snap.epoch() == epoch => Some(snap),
            _ => None,
        }
    });
    let PatchContent::FullCommit {
        files,
        meta,
        plain_lines,
        ..
    } = &payload.payload().content
    else {
        panic!("expected FullCommit");
    };
    assert_eq!(files.len(), 2, "src/lib.rs + src/new.rs");
    assert_eq!(meta.len(), 2);
    assert!(!plain_lines, "普通行长度不得触发纯行降级");
    let lib = meta.iter().find(|m| m.path == "src/lib.rs").expect("meta");
    assert_eq!((lib.added, lib.deleted), (2, 1));
    assert!(payload.payload().parse_ms > 0.0);

    // 缓存命中：同步投递。
    assert!(bridge.request_commit_patch(small, Some(base)).is_none());
    match bridge.patch_model().snapshot() {
        VmDiffState::Ready(snap) => assert!(snap.payload().from_cache),
        _ => panic!("expected ready after cache hit"),
    }
    assert_eq!(bridge.cache_len(), 1);
}

#[test]
fn bridge_root_commit_diffs_against_empty_tree() {
    let repo = TestRepo::new("bridge-root");
    let root = repo.commit_base();
    let session = repo.session();
    let bridge = DiffBridge::new(Arc::clone(&session));

    // base=None（根提交）→ diff-tree --root。
    let _handle = bridge.request_commit_patch(root, None).expect("后台任务");
    let epoch = bridge.patch_model().current_epoch();
    let payload = wait_until("root patch ready", Duration::from_secs(10), || match bridge
        .patch_model()
        .snapshot()
    {
        VmDiffState::Ready(snap) if snap.epoch() == epoch => Some(snap),
        _ => None,
    });
    let PatchContent::FullCommit { files, .. } = &payload.payload().content else {
        panic!("expected FullCommit");
    };
    assert_eq!(files.len(), 2, "根提交 diff 应含全部初始文件");
}

#[test]
fn bridge_rapid_switch_cancels_stale_epoch() {
    let repo = TestRepo::new("bridge-switch");
    let base = repo.commit_base();
    let small = repo.commit_small();
    let session = repo.session();
    let bridge = DiffBridge::new(Arc::clone(&session));

    let first = bridge.request_file_list(small, Some(base)).expect("task 1");
    let epoch_before_switch = bridge.list_model().current_epoch();
    // 立即切换目标：新请求使旧 epoch 失效；旧任务句柄仍被持有 → 取消来自
    // epoch 令牌（load 在下一个 2ms 观察点退出，结果因 is_current 不投递）。
    let latest = root_oid_of(&repo);
    let _second = bridge.request_file_list(latest, Some(base));
    assert!(
        !bridge.list_model().slot().is_current(epoch_before_switch),
        "切换后旧 epoch 必须失效"
    );
    // 旧任务尽早退出（Cancelled，或算完但 applied=false）。
    let outcome = first.join();
    assert!(
        matches!(
            outcome,
            task_scheduler::Outcome::Cancelled | task_scheduler::Outcome::Completed(_)
        ),
        "旧任务应被取消或其结果不投递，实际 {outcome:?}"
    );
    // 最新目标最终就绪且不被旧结果覆盖。
    wait_until("second target ready", Duration::from_secs(10), || {
        matches!(bridge.list_model().snapshot(), VmDiffState::Ready(_)).then_some(())
    });
    match bridge.list_model().snapshot() {
        VmDiffState::Ready(snap) => {
            assert_eq!(*snap.target(), viewmodels::DiffTarget::Commit(latest));
        }
        other => panic!("expected ready for latest target, got {other:?}"),
    }
}

fn root_oid_of(repo: &TestRepo) -> Oid {
    let out = git_out(&repo.path, &["rev-parse", "HEAD~1"]);
    Oid::from_hex(out.trim()).expect("oid")
}

// ---------------------------------------------------------------------------
// GPUI 面板：hub 选中 → 文件列表 + Diff 就绪
// ---------------------------------------------------------------------------

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        cx.bind_keys(ui_workbench::tab_action_bindings());
        cx.bind_keys(ui_workbench::preferences_key_bindings());
    });
}

#[gpui_kit::test]
fn diff_panel_shows_files_and_patch_for_hub_selection(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("panel-e2e");
    let base = repo.commit_base();
    let small = repo.commit_small();
    let session = repo.session();
    let bridge = Arc::new(DiffBridge::new(Arc::clone(&session)));
    let entry = SessionEntry {
        session: Some(Arc::clone(&session)),
        error: None,
        diff: Some(Arc::clone(&bridge)),
    };

    let (panel, cx) = cx.add_window_view(|window, cx| DiffPanel::with_entry(window, cx, entry));
    let view = cx
        .read(|cx| panel.read(cx).diff_view().cloned())
        .expect("diff view attached");

    // 未选中：Idle。
    cx.read(|cx| {
        let view = view.read(cx);
        assert!(view.current().is_none());
        assert!(matches!(view.patch_state(), PatchView::Idle));
    });

    // hub 发布选中（模拟 Commit Graph 点击）→ poll（泵入口：取 hub 派请求）
    // → 等 payload 就绪（真实线程）→ 再 poll 应用。真实窗口里这些由 10ms 泵
    // 自动完成；测试里手工驱动同一入口。
    // （模型读取是纯 Mutex 操作，不需要 cx。）
    bridge.hub().publish(small, Some(base), "small commit");
    cx.update_entity(&view, |view, cx| view.poll_once(cx));
    wait_until("list+patch payload ready", Duration::from_secs(10), || {
        (matches!(bridge.list_model().snapshot(), VmDiffState::Ready(_))
            && matches!(bridge.patch_model().snapshot(), VmDiffState::Ready(_)))
        .then_some(())
    });
    cx.update_entity(&view, |view, cx| view.poll_once(cx));

    cx.read(|cx| {
        let view = view.read(cx);
        let files = view.files().expect("files ready");
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f.path == "src/lib.rs"));
        match view.patch_state() {
            PatchView::FullReady { plain_lines } => assert!(!plain_lines),
            other => panic!("expected FullReady, got {other:?}"),
        }
        assert!(!view.status().is_empty());
    });

    // Split/Unified 切换。
    cx.update_entity(&view, |view, cx| {
        view.toggle_mode(cx);
    });
    cx.read(|cx| {
        let view = view.read(cx);
        assert!(
            view.status().contains("视图"),
            "切换状态应透出：{}",
            view.status()
        );
    });

    // 渲染一帧不 panic（Diff 组件 + 文件列表都在树里）。
    let window_handle = cx.update(|window, _cx| window.window_handle());
    cx.update_window(window_handle, |_panel, window, cx| window.render_frame(cx))
        .expect("render frame");
}

#[gpui_kit::test]
fn workbench_tab_wires_session_registry_with_diff_bridge(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("workbench-bridge");
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(std::env::temp_dir().join("bosk-diff-it-settings"), None),
        });
    });
    let (view, cx) = cx.add_window_view(|window, cx| {
        WorkbenchView::new(
            LayoutStore::new(std::env::temp_dir().join("bosk-diff-it-layout")),
            vec![repo.path.clone()],
            None,
            window,
            cx,
        )
    });
    // 会话已随标签进注册表（每仓库标签一份）；基于它构造的 Diff 桥可直接
    // 服务该仓库（面板装配路径的另一覆盖见上一个 GPUI 测试）。
    let session = cx
        .update(|_window, cx| view.read(cx).active_session().cloned())
        .expect("active session");
    assert_eq!(session.repo_path(), repo.path.as_path());
    let bridge = DiffBridge::new(Arc::clone(&session));
    assert_eq!(bridge.repo_path(), repo.path.as_path());
}

#[gpui_kit::test]
fn diff_panel_without_session_shows_placeholder(cx: &mut TestAppContext) {
    init_app(cx);
    let (panel, _cx) = cx.add_window_view(|window, cx| {
        DiffPanel::with_entry(
            window,
            cx,
            SessionEntry {
                session: None,
                error: Some("boom".to_string()),
                diff: None,
            },
        )
    });
    cx.read(|cx| {
        assert!(panel.read(cx).diff_view().is_none());
    });
}
