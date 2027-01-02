//! 冲突解决面板集成测试（issue #94 验收）：
//! - 纯逻辑：`build_diff3_text` → GPUI Kit `DiffFile::parse_conflicts` /
//!   `DiffConflict`（rebase 语义标签 current=当前(HEAD/upstream) /
//!   incoming=传入(rebase 源) / base=共同祖先(base)，不混淆）；
//! - 真实临时 git 仓库 merge 冲突：文件列表（path + stage 1/2/3 存在性）、
//!   状态标签、逐 hunk 选择（Ours / Theirs / Both / Manual）、未选择错误、
//!   Continue 未解决错误、仅写工作区不 stage、显式「标记已解决」（stage）
//!   后仍不自动 continue、显式 Continue 完成合并、内容正确；
//! - 真实 rebase 冲突：`side_labels` 标注不混淆，`DiffConflict` 内置
//!   Accept incoming 事件回写 `HunkChoice`，逐 hunk → stage → Continue
//!   生成线性历史；
//! - Abort：全部冲突文件暂存后仍始终可见，点击中止并恢复原状；
//! - Quick Sync 联动：`batch-engine` 持久化的 Conflict / PopConflict 状态
//!   在面板横幅透出；
//! - 多标签 Workbench：横幅跟随活动标签（有冲突显示、切换干净仓库隐藏、
//!   切回恢复），点击横幅打开该标签的冲突面板；无仓库时占位提示。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::{Duration, Instant};

use conflict::{
    HunkChoice, OperationKind, RebaseKind, ThreeWayFile, analyze_three_way, detect_conflict_state,
    list_conflicts, side_labels,
};
use gpui_kit::component::diff::{DiffFile, DiffFileStatus};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, Entity, SharedString, TestAppContext,
    VisualContext as _, VisualTestContext,
};
use ui_workbench::commit_graph::CommitGraphSession;
use ui_workbench::conflict_panel::ConflictView;
use ui_workbench::panels::ConflictPanel;
use ui_workbench::{
    ConflictPanelRegistry, LayoutStore, SettingsGlobal, SettingsStore, WorkbenchView,
    build_diff3_text, choice_label, register_workbench_panels,
};

// ---------------------------------------------------------------------------
// 真实 git 仓库夹具（git CLI；drop 时删除目录）
// ---------------------------------------------------------------------------

const BASE: &str = "line01\nline02\nline03\nline04\nline05\nline06\nline07\nline08\nline09\nline10\nline11\nline12\n";
const MAIN: &str = "line01\nmain 02\nline03\nline04\nline05\nline06\nline07\nmain 08\nline09\nline10\nline11\nmain 12\n";
const FEATURE: &str = "line01\nfeature 02\nline03\nline04\nline05\nline06\nline07\nfeature 08\nline09\nline10\nline11\nline12\n";

const STORY_BASE: &str = "header\nvalue = base\nfooter\n";
const STORY_MAIN: &str = "header\nvalue = main\nfooter\n";
const STORY_FEATURE: &str = "header\nvalue = feature\nfooter\n";

struct TestRepo {
    path: PathBuf,
}

impl TestRepo {
    fn init(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-conflict-panel-it-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test repo dir");
        let repo = Self { path };
        repo.git_ok(&["init", "-b", "main"]);
        repo.git_ok(&["config", "user.email", "test@bosk.local"]);
        repo.git_ok(&["config", "user.name", "Bosk Conflict Test"]);
        repo.git_ok(&["config", "core.autocrlf", "false"]);
        repo.git_ok(&["config", "core.eol", "lf"]);
        repo.git_ok(&["config", "commit.gpgsign", "false"]);
        repo.git_ok(&["config", "tag.gpgsign", "false"]);
        repo.git_ok(&["config", "merge.conflictStyle", "merge"]);
        repo
    }

    fn run_git(&self, args: &[&str]) -> Output {
        Command::new("git")
            .args(args)
            .current_dir(&self.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            .env("GIT_SEQUENCE_EDITOR", "true")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("spawn git")
    }

    /// 执行 git 并返回 stdout（CRLF 归一化为 LF，保留末尾换行）。
    fn git_ok(&self, args: &[&str]) -> String {
        let out = self.run_git(args);
        assert!(
            out.status.success(),
            "git {args:?} failed (status {:?})\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .replace("\r\n", "\n")
            .to_string()
    }

    fn git_fail(&self, args: &[&str]) -> Output {
        let out = self.run_git(args);
        assert!(
            !out.status.success(),
            "git {args:?} unexpectedly succeeded\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn write_file(&self, rel: &str, content: &str) {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("mkdir -p");
        }
        std::fs::write(target, content).expect("write file");
    }

    fn read_file(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path.join(rel)).expect("read file")
    }

    fn commit_all(&self, message: &str) -> String {
        self.git_ok(&["add", "-A"]);
        self.git_ok(&["commit", "-m", message]);
        self.head()
    }

    fn head(&self) -> String {
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_string()
    }

    fn branch(&self) -> String {
        self.git_ok(&["branch", "--show-current"])
            .trim()
            .to_string()
    }

    fn status_porcelain(&self) -> String {
        self.git_ok(&["status", "--porcelain"])
    }

    fn status_for(&self, path: &str) -> String {
        self.git_ok(&["status", "--porcelain", "--", path])
    }

    fn unmerged(&self) -> String {
        self.git_ok(&["ls-files", "-u"])
    }

    fn session(&self) -> Arc<CommitGraphSession> {
        Arc::new(CommitGraphSession::open(&self.path).expect("open repo"))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// merge 冲突夹具（与 crates/conflict 测试一致）：main/feature 同时修改
/// shared.txt 的第 2、8 行（两个冲突 hunk），main 单独改第 12 行（自动合并）。
fn setup_merge_conflict(name: &str) -> (TestRepo, String) {
    let repo = TestRepo::init(name);
    repo.write_file("shared.txt", BASE);
    repo.commit_all("base");
    repo.git_ok(&["switch", "-c", "feature"]);
    repo.write_file("shared.txt", FEATURE);
    repo.commit_all("feature changes");
    repo.git_ok(&["switch", "main"]);
    repo.write_file("shared.txt", MAIN);
    repo.commit_all("main changes");
    let main_head = repo.head();
    let output = repo.git_fail(&["merge", "feature"]);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("CONFLICT"),
        "expected merge conflict, got:\n{combined}"
    );
    (repo, main_head)
}

/// rebase 冲突夹具：feature 的提交修改 story.txt，main 也修改同一行；
/// 在 feature 上 `git rebase main` 停在 rebase-merge 冲突状态。
fn setup_rebase_conflict(name: &str) -> (TestRepo, String, String) {
    let repo = TestRepo::init(name);
    repo.write_file("story.txt", STORY_BASE);
    repo.commit_all("base");
    repo.git_ok(&["switch", "-c", "feature"]);
    repo.write_file("story.txt", STORY_FEATURE);
    let feature_head = repo.commit_all("feature change");
    repo.git_ok(&["switch", "main"]);
    repo.write_file("story.txt", STORY_MAIN);
    let main_head = repo.commit_all("main change");
    repo.git_ok(&["switch", "feature"]);
    assert_eq!(repo.head(), feature_head);
    let output = repo.git_fail(&["rebase", "main"]);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("CONFLICT") || combined.contains("could not apply"),
        "expected rebase conflict, got:\n{combined}"
    );
    (repo, main_head, feature_head)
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

fn poll_panel(panel: &Entity<ConflictPanel>, cx: &mut VisualTestContext) {
    cx.update_window_entity(panel, |panel, window, cx| {
        if let Some(view) = panel.conflict_view_mut() {
            view.poll_background(window, cx);
        }
    });
}

fn wait_view(
    panel: &Entity<ConflictPanel>,
    cx: &mut VisualTestContext,
    what: &str,
    mut pred: impl FnMut(&ConflictView) -> bool,
) {
    let start = Instant::now();
    loop {
        poll_panel(panel, cx);
        let ready = cx.read(|cx| panel.read(cx).conflict_view().is_some_and(&mut pred));
        if ready {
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

// ---------------------------------------------------------------------------
// 纯逻辑：DiffConflict 三方展示（rebase 标签）
// ---------------------------------------------------------------------------

#[test]
fn diff3_document_uses_rebase_side_labels_in_gpui_kit_diff_conflict() {
    let file = ThreeWayFile::new(
        "story.txt",
        Some(STORY_BASE.to_string()),
        Some("header\nvalue = upstream\nfooter\n".to_string()),
        Some("header\nvalue = replay\nfooter\n".to_string()),
    );
    let labels = side_labels(OperationKind::Rebase);
    assert_eq!(labels.ours, "当前(HEAD/upstream)");
    assert_eq!(labels.theirs, "传入(rebase 源)");

    let text = build_diff3_text(&file, labels);
    assert!(text.contains("<<<<<<< 当前(HEAD/upstream)"), "{text}");
    assert!(text.contains("||||||| 共同祖先(base)"), "{text}");
    assert!(text.contains(">>>>>>> 传入(rebase 源)"), "{text}");

    let diff = DiffFile::parse_conflicts("story.txt", &text).expect("parse diff3 document");
    assert_eq!(diff.status(), DiffFileStatus::Conflicted);
    let conflicts = diff.conflicts();
    assert_eq!(conflicts.len(), 1);
    let conflict = &conflicts[0];
    assert_eq!(conflict.current_label().as_str(), labels.ours);
    assert_eq!(
        conflict.base_label().map(|label| label.as_str()),
        Some(labels.base)
    );
    assert_eq!(conflict.incoming_label().as_str(), labels.theirs);
    // DiffConflict 行号是含标记行的工作文件 1-based 行号：标记占 1 行，
    // ours/base/incoming 内容各占 1 行 → current 3..4 / base 5..6 / incoming 7..8。
    assert_eq!(conflict.lines(), 2..9);
    assert_eq!(conflict.current_lines(), 3..4);
    assert_eq!(conflict.base_lines(), Some(5..6));
    assert_eq!(conflict.incoming_lines(), 7..8);

    // merge 标签不同，绝不混入 rebase 展示文档。
    let merge_labels = side_labels(OperationKind::Merge);
    assert_ne!(labels.ours, merge_labels.ours);
    assert_ne!(labels.theirs, merge_labels.theirs);
    assert!(!text.contains(merge_labels.ours));
    assert!(!text.contains(merge_labels.theirs));

    // 选择标签同样带语义标签。
    assert!(choice_label(&HunkChoice::Ours, labels).contains("HEAD/upstream"));
    assert!(choice_label(&HunkChoice::Theirs, labels).contains("rebase 源"));
    assert!(choice_label(&HunkChoice::BothOursThenTheirs, labels).contains("HEAD/upstream"));
    assert!(choice_label(&HunkChoice::Manual("x".into()), labels).contains("手动编辑"));

    // add/add（无 base）不输出 |||||||，DiffConflict::base_label 为 None。
    let add_add = ThreeWayFile::new(
        "new.txt",
        None,
        Some("ours\n".to_string()),
        Some("theirs\n".to_string()),
    );
    let add_text = build_diff3_text(&add_add, labels);
    assert!(!add_text.contains("|||||||"), "{add_text}");
    let add_diff = DiffFile::parse_conflicts("new.txt", &add_text).expect("parse add/add");
    let add_conflict = &add_diff.conflicts()[0];
    assert_eq!(add_conflict.base_label(), None);
    assert_eq!(add_conflict.base_lines(), None);
    assert_eq!(add_conflict.current_label().as_str(), labels.ours);
    assert_eq!(add_conflict.incoming_label().as_str(), labels.theirs);

    // 多 hunk 展示文档：每个冲突 hunk 对应一个 DiffConflict。
    let multi = ThreeWayFile::new(
        "multi.txt",
        Some(BASE.to_string()),
        Some(MAIN.to_string()),
        Some(FEATURE.to_string()),
    );
    let analysis = analyze_three_way(&multi);
    assert_eq!(analysis.hunks.len(), 2);
    let multi_text = build_diff3_text(&multi, merge_labels);
    let multi_diff =
        DiffFile::parse_conflicts("multi.txt", &multi_text).expect("parse multi-hunk document");
    assert_eq!(multi_diff.conflicts().len(), 2);
    assert!(
        multi_text.contains("main 12"),
        "自动合并的 main 单侧修改应保留在展示文档中"
    );
}

// ---------------------------------------------------------------------------
// GPUI：真实 merge 冲突全流程（逐 hunk → apply → stage → Continue）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn merge_conflict_panel_per_hunk_choices_apply_stage_continue(cx: &mut TestAppContext) {
    init_app(cx);
    let (repo, main_head) = setup_merge_conflict("merge-e2e");
    let session = repo.session();
    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        ConflictPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");

    wait_view(&panel, cx, "merge snapshot loaded", |view| {
        view.operation_kind() == Some(OperationKind::Merge)
            && view.entries().len() == 1
            && view.selected_path() == Some("shared.txt")
            && view.hunk_count() == 2
    });

    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(view.labels(), side_labels(OperationKind::Merge));
        let entry = &view.entries()[0];
        assert_eq!(entry.path, "shared.txt");
        assert!(entry.base_oid.is_some());
        assert!(entry.ours_oid.is_some());
        assert!(entry.theirs_oid.is_some());
        assert!(
            view.status_text().contains("merge"),
            "{}",
            view.status_text()
        );
        assert_eq!(view.kind_badge_text(), "merge");
        assert!(view.labels().ours.contains("HEAD"));
        assert!(view.labels().theirs.contains("merge 源"));
        let diff_conflicts = view.diff_conflicts(cx);
        assert_eq!(
            diff_conflicts.len(),
            2,
            "GPUI Kit DiffConflict 应解析出 2 个冲突"
        );
        assert_eq!(diff_conflicts[0].current_label, view.labels().ours);
        assert_eq!(
            diff_conflicts[0].base_label.as_deref(),
            Some(view.labels().base)
        );
        assert_eq!(diff_conflicts[0].incoming_label, view.labels().theirs);
        // 第 1 个冲突的 diff3 标记块把后续行号整体下移，DiffConflict 使用
        // 工作文件（含标记行）1-based 行号。
        assert_eq!(diff_conflicts[0].current_lines, 3..4);
        assert_eq!(diff_conflicts[0].base_lines, Some(5..6));
        assert_eq!(diff_conflicts[0].incoming_lines, 7..8);
        assert_eq!(diff_conflicts[1].lines, 14..21);
        assert_eq!(diff_conflicts[1].current_lines, 15..16);
        assert_eq!(diff_conflicts[1].base_lines, Some(17..18));
        assert_eq!(diff_conflicts[1].incoming_lines, 19..20);
        assert!(
            view.resolved_preview().is_none(),
            "未选择任何 hunk 时无组装结果"
        );
        assert!(view.hunk_choices().iter().all(|choice| choice.is_none()));
    });

    // 冲突文件列表（path + stage 1/2/3 存在性）与状态标签。
    assert_visible(cx, handle, "conflict-file-row-0");
    let row_label = element_label(cx, handle, "conflict-file-row-0");
    assert!(row_label.contains("shared.txt"), "{row_label}");
    assert!(row_label.contains("stage1(base)=yes"), "{row_label}");
    assert!(row_label.contains("stage2(ours)=yes"), "{row_label}");
    assert!(row_label.contains("stage3(theirs)=yes"), "{row_label}");
    assert_visible(cx, handle, "conflict-kind-badge");
    assert!(element_label(cx, handle, "conflict-kind-badge").contains("merge"));
    assert_visible(cx, handle, "conflict-side-labels");
    assert_visible(cx, handle, "conflict-diff-view");
    assert_visible(cx, handle, "conflict-continue");
    assert_visible(cx, handle, "conflict-abort");
    for id in [
        "conflict-hunk-0-ours",
        "conflict-hunk-0-theirs",
        "conflict-hunk-0-both",
        "conflict-hunk-0-both-rev",
        "conflict-hunk-0-manual",
        "conflict-hunk-1-ours",
        "conflict-hunk-1-theirs",
        "conflict-hunk-1-both",
        "conflict-hunk-1-both-rev",
        "conflict-hunk-1-manual",
        "conflict-apply",
        "conflict-stage",
    ] {
        assert_visible(cx, handle, id);
    }
    assert!(element_label(cx, handle, "conflict-hunk-0-ours").contains("HEAD"));
    assert!(element_label(cx, handle, "conflict-hunk-0-theirs").contains("merge 源"));

    // 逐 hunk 选择：hunk0 = Theirs，hunk1 = Both（ours → theirs）。
    click(cx, handle, "conflict-hunk-0-theirs");
    click(cx, handle, "conflict-hunk-1-both");
    poll_panel(&panel, cx);
    let expected = "line01\nfeature 02\nline03\nline04\nline05\nline06\nline07\nmain 08\nfeature 08\nline09\nline10\nline11\nmain 12\n";
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(view.hunk_choices()[0], Some(HunkChoice::Theirs));
        assert_eq!(view.hunk_choices()[1], Some(HunkChoice::BothOursThenTheirs));
        assert_eq!(view.resolved_preview().expect("resolved").content, expected);
        assert_eq!(view.diff_resolution(0, cx), Some("incoming"));
        assert_eq!(view.diff_resolution(1, cx), Some("both"));
    });
    assert_visible(cx, handle, "conflict-preview");
    assert!(element_label(cx, handle, "conflict-preview").contains("feature 02"));

    // 安全断言：逐 hunk 选择绝不自动写文件 / add / continue。
    assert!(!repo.unmerged().trim().is_empty());
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );
    assert!(
        repo.read_file("shared.txt").contains("<<<<<<<"),
        "选择阶段工作区文件应保持冲突标记"
    );
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(view.entries().len(), 1, "选择阶段不改变 index");
        assert_eq!(view.hunk_choices()[0], Some(HunkChoice::Theirs));
    });

    // 「写入工作区（不暂存）」：磁盘内容更新，仍为 UU（不自动 add）。
    click(cx, handle, "conflict-apply");
    wait_view(&panel, cx, "apply only done", |view| {
        !view.is_acting()
            && view
                .notice()
                .is_some_and(|notice| notice.contains("已写入工作区（未暂存）"))
    });
    assert_eq!(repo.read_file("shared.txt"), expected);
    assert_eq!(
        repo.status_for("shared.txt"),
        "UU shared.txt\n",
        "写入工作区绝不自动 git add"
    );
    assert!(!repo.unmerged().trim().is_empty());
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(view.entries().len(), 1, "未 stage 前冲突列表仍保留");
        assert_eq!(view.hunk_choices()[0], Some(HunkChoice::Theirs));
        assert_eq!(view.hunk_choices()[1], Some(HunkChoice::BothOursThenTheirs));
    });

    // 「标记已解决（git add）」：显式 stage，但绝不自动 continue。
    click(cx, handle, "conflict-stage");
    wait_view(&panel, cx, "stage done and refreshed", |view| {
        !view.is_acting()
            && view.entries().is_empty()
            && view
                .notice()
                .is_some_and(|notice| notice.contains("显式暂存"))
    });
    assert!(repo.unmerged().trim().is_empty(), "已显式 git add");
    assert_eq!(repo.status_for("shared.txt"), "M  shared.txt\n");
    assert_eq!(repo.read_file("shared.txt"), expected);
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge),
        "stage 后绝不自动 continue"
    );
    assert_eq!(repo.head(), main_head, "尚未生成 merge commit");
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(view.operation_kind(), Some(OperationKind::Merge));
        assert!(view.entries().is_empty());
        assert!(view.selected_path().is_none());
        assert!(view.status_text().contains("所有冲突文件已暂存"));
    });
    assert_visible(cx, handle, "conflict-empty");
    assert!(element_label(cx, handle, "conflict-empty").contains("Continue"));
    assert_visible(cx, handle, "conflict-abort");
    assert_visible(cx, handle, "conflict-continue");

    // 显式 Continue → merge 完成、冲突状态清除。
    click(cx, handle, "conflict-continue");
    wait_view(&panel, cx, "merge continue done", |view| {
        !view.is_acting()
            && view.operation_kind().is_none()
            && view.entries().is_empty()
            && view
                .notice()
                .is_some_and(|notice| notice.contains("已完成"))
    });
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    let parents = repo.git_ok(&["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "merge commit 应有 2 个父提交：{parents}"
    );
    assert!(parents.split_whitespace().nth(1) == Some(main_head.as_str()));
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("shared.txt"), expected);
    assert_eq!(repo.git_ok(&["show", "HEAD:shared.txt"]), expected);
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert!(view.status_text().contains("当前仓库没有冲突"));
        assert!(view.banner().is_none());
        // 操作结束后不再有 merge 标记，标签回退为无操作标记的中性文案。
        assert_eq!(view.operation_kind(), None);
        assert_eq!(view.labels().ours, "当前(HEAD)");
        assert_eq!(view.labels().theirs, "传入(冲突源)");
    });
    assert_visible(cx, handle, "conflict-abort");
    assert_visible(cx, handle, "conflict-continue");
    assert_visible(cx, handle, "conflict-empty");
    assert!(element_label(cx, handle, "conflict-empty").contains("当前仓库没有冲突"));
}

// ---------------------------------------------------------------------------
// GPUI：错误路径 + 手动编辑 hunk
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn merge_conflict_error_paths_and_manual_hunk(cx: &mut TestAppContext) {
    init_app(cx);
    let (repo, _main_head) = setup_merge_conflict("merge-manual");
    let session = repo.session();
    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        ConflictPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");
    wait_view(&panel, cx, "manual fixture loaded", |view| {
        view.operation_kind() == Some(OperationKind::Merge)
            && view.hunk_count() == 2
            && view.selected_path() == Some("shared.txt")
    });

    // 错误路径 1：未选择就点「标记已解决」→ 明确错误，不写文件、不 add。
    click(cx, handle, "conflict-stage");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert!(!view.is_acting());
        assert_eq!(view.notice(), None);
        let error = view.error_message().expect("error message");
        assert!(error.contains("仍有 2 个 hunk 未选择"), "{error}");
        assert!(
            error.contains("未写文件") && error.contains("git add"),
            "{error}"
        );
        assert_eq!(view.entries().len(), 1);
    });
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert!(!repo.unmerged().trim().is_empty());
    assert!(
        repo.read_file("shared.txt").contains("<<<<<<<"),
        "错误路径不得写入文件"
    );
    assert_visible(cx, handle, "conflict-error");
    assert!(element_label(cx, handle, "conflict-error").contains("仍有 2 个 hunk 未选择"));

    // 错误路径 2：冲突未解决直接点 Continue → git 拒绝 + 错误展示。
    click(cx, handle, "conflict-continue");
    wait_view(&panel, cx, "continue error surfaced", |view| {
        !view.is_acting()
            && view
                .error_message()
                .is_some_and(|error| error.contains("Continue失败"))
    });
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(view.operation_kind(), Some(OperationKind::Merge));
        assert!(view.error_message().unwrap().contains("Continue失败"));
        assert_eq!(view.entries().len(), 1);
    });
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    // 手动编辑 hunk0：点击「手动编辑」→ 编辑框出现；真实输入回写 HunkChoice。
    click(cx, handle, "conflict-hunk-0-manual");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(view.manual_hunk(), Some(0));
        match &view.hunk_choices()[0] {
            Some(HunkChoice::Manual(text)) => assert_eq!(text, "main 02\n", "默认预填 ours 文本"),
            other => panic!("expected Manual, got {other:?}"),
        }
        assert!(view.error_message().is_none(), "新的选择应清除旧错误");
        assert!(
            view.resolved_preview().is_none(),
            "hunk1 未选择 → 无组装结果"
        );
    });
    assert_visible(cx, handle, "conflict-manual-input");
    let manual_input = cx.read(|cx| {
        panel
            .read(cx)
            .conflict_view()
            .expect("view")
            .manual_input()
            .clone()
    });
    cx.update_window(handle, |_view, window, cx| {
        manual_input.update(cx, |state, cx| state.focus(window, cx));
    })
    .expect("focus manual input");
    cx.update_window(handle, |_view, window, cx| {
        window.input("typed-manual", cx);
    })
    .expect("type manual");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        match &view.hunk_choices()[0] {
            Some(HunkChoice::Manual(text)) => {
                assert!(text.contains("typed-manual"), "手改输入应回写：{text:?}")
            }
            other => panic!("expected Manual after typing, got {other:?}"),
        }
    });

    // 精确设置手改内容，并选择 hunk1 = Ours。
    cx.update_window_entity(&panel, |panel, window, cx| {
        panel
            .conflict_view_mut()
            .expect("view")
            .set_manual_text("manual 02\n", window, cx);
    });
    click(cx, handle, "conflict-hunk-1-ours");
    poll_panel(&panel, cx);
    let expected = "line01\nmanual 02\nline03\nline04\nline05\nline06\nline07\nmain 08\nline09\nline10\nline11\nmain 12\n";
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(
            view.hunk_choices()[0],
            Some(HunkChoice::Manual("manual 02\n".to_string()))
        );
        assert_eq!(view.hunk_choices()[1], Some(HunkChoice::Ours));
        assert_eq!(view.resolved_preview().expect("resolved").content, expected);
        assert_eq!(view.diff_resolution(1, cx), Some("current"));
    });
    assert_visible(cx, handle, "conflict-preview");
    assert!(element_label(cx, handle, "conflict-preview").contains("manual 02"));

    // 标记已解决 + Continue。
    click(cx, handle, "conflict-stage");
    wait_view(&panel, cx, "manual stage done", |view| {
        !view.is_acting() && view.entries().is_empty()
    });
    assert_eq!(repo.read_file("shared.txt"), expected);
    assert_eq!(repo.status_for("shared.txt"), "M  shared.txt\n");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );
    click(cx, handle, "conflict-continue");
    wait_view(&panel, cx, "manual continue done", |view| {
        !view.is_acting() && view.operation_kind().is_none() && view.entries().is_empty()
    });
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.git_ok(&["show", "HEAD:shared.txt"]), expected);
}

// ---------------------------------------------------------------------------
// GPUI：真实 rebase 冲突（语义标签 + DiffConflict 事件同步 + Continue）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn rebase_conflict_panel_side_labels_diff_conflict_and_continue(cx: &mut TestAppContext) {
    init_app(cx);
    let (repo, main_head, feature_head) = setup_rebase_conflict("rebase-e2e");
    let session = repo.session();
    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        ConflictPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");
    wait_view(&panel, cx, "rebase snapshot loaded", |view| {
        view.operation_kind() == Some(OperationKind::Rebase)
            && view.entries().len() == 1
            && view.selected_path() == Some("story.txt")
            && view.hunk_count() == 1
    });

    let labels = side_labels(OperationKind::Rebase);
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(view.labels(), labels);
        let state = view.operation_state().expect("operation state");
        assert_eq!(state.kind, OperationKind::Rebase);
        assert!(matches!(
            state.rebase_kind,
            Some(RebaseKind::Merge | RebaseKind::Apply)
        ));
        assert!(
            view.status_text().contains("rebase"),
            "{}",
            view.status_text()
        );
        assert!(
            view.kind_badge_text().contains("rebase"),
            "{}",
            view.kind_badge_text()
        );
        let diff_conflicts = view.diff_conflicts(cx);
        assert_eq!(diff_conflicts.len(), 1);
        assert_eq!(diff_conflicts[0].current_label, "当前(HEAD/upstream)");
        assert_eq!(
            diff_conflicts[0].base_label.as_deref(),
            Some("共同祖先(base)")
        );
        assert_eq!(diff_conflicts[0].incoming_label, "传入(rebase 源)");
        assert_eq!(diff_conflicts[0].lines, 2..9);
        assert_eq!(diff_conflicts[0].current_lines, 3..4);
        assert_eq!(diff_conflicts[0].base_lines, Some(5..6));
        assert_eq!(diff_conflicts[0].incoming_lines, 7..8);
        assert_ne!(view.labels().ours, side_labels(OperationKind::Merge).ours);
    });

    assert_visible(cx, handle, "conflict-side-labels");
    let side_label = element_label(cx, handle, "conflict-side-labels");
    assert!(side_label.contains("当前(HEAD/upstream)"), "{side_label}");
    assert!(side_label.contains("传入(rebase 源)"), "{side_label}");
    let ours_btn = element_label(cx, handle, "conflict-hunk-0-ours");
    let theirs_btn = element_label(cx, handle, "conflict-hunk-0-theirs");
    assert!(ours_btn.contains("HEAD/upstream"), "{ours_btn}");
    assert!(theirs_btn.contains("rebase 源"), "{theirs_btn}");
    assert!(!ours_btn.contains("rebase 源"));
    assert!(!theirs_btn.contains("HEAD/upstream"));

    // GPUI Kit DiffConflict 内置冲突标题按钮（Accept incoming）→
    // DiffEvent::ConflictResolved → 回写 HunkChoice::Theirs（传入 rebase 源）。
    render_frame(cx, handle);
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, cx| {
        window.click(("accept-incoming", 0usize), cx);
    })
    .expect("click DiffConflict accept-incoming");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(
            view.hunk_choices()[0],
            Some(HunkChoice::Theirs),
            "DiffConflict 内置按钮事件应回写 HunkChoice"
        );
        assert!(
            view.notice().is_some_and(
                |notice| notice.contains("Diff 冲突标题同步") && notice.contains("rebase 源")
            ),
            "notice: {:?}",
            view.notice()
        );
        assert_eq!(
            view.resolved_preview().expect("resolved").content,
            STORY_FEATURE
        );
        assert_eq!(view.diff_resolution(0, cx), Some("incoming"));
    });

    // 本面板按钮（取「传入(rebase 源)」）同样保持语义不混淆。
    click(cx, handle, "conflict-hunk-0-ours");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(view.hunk_choices()[0], Some(HunkChoice::Ours));
        assert_eq!(
            view.resolved_preview().expect("resolved").content,
            STORY_MAIN
        );
        assert!(
            view.notice().is_some_and(
                |notice| notice.contains("Hunk #0 已选择") && notice.contains("HEAD/upstream")
            ),
            "notice: {:?}",
            view.notice()
        );
    });
    click(cx, handle, "conflict-hunk-0-theirs");
    poll_panel(&panel, cx);
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        assert_eq!(view.hunk_choices()[0], Some(HunkChoice::Theirs));
        assert_eq!(
            view.resolved_preview().expect("resolved").content,
            STORY_FEATURE
        );
        assert!(
            view.notice()
                .is_some_and(|notice| notice.contains("rebase 源")),
            "notice: {:?}",
            view.notice()
        );
    });

    // 仍未自动 stage / continue。
    assert_eq!(repo.status_for("story.txt"), "UU story.txt\n");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Rebase)
    );
    assert!(repo.read_file("story.txt").contains("<<<<<<<"));
    assert_eq!(repo.head(), main_head);

    // 标记已解决（显式 stage）：仍不自动 continue。
    click(cx, handle, "conflict-stage");
    wait_view(&panel, cx, "rebase stage done", |view| {
        !view.is_acting() && view.entries().is_empty()
    });
    assert_eq!(repo.status_for("story.txt"), "M  story.txt\n");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Rebase),
        "stage 后绝不自动 continue"
    );
    assert_eq!(repo.head(), main_head);
    assert_visible(cx, handle, "conflict-abort");
    assert_visible(cx, handle, "conflict-continue");

    // 显式 Continue → 线性历史生成、冲突状态清除。
    click(cx, handle, "conflict-continue");
    wait_view(&panel, cx, "rebase continue done", |view| {
        !view.is_acting()
            && view.operation_kind().is_none()
            && view.entries().is_empty()
            && view
                .notice()
                .is_some_and(|notice| notice.contains("已完成"))
    });
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.branch(), "feature");
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("story.txt"), STORY_FEATURE);
    assert_eq!(repo.git_ok(&["show", "HEAD:story.txt"]), STORY_FEATURE);
    assert_ne!(repo.head(), feature_head, "feature 提交被重放改写");
    let parents = repo.git_ok(&["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(parents.split_whitespace().count(), 2);
    assert!(parents.split_whitespace().nth(1) == Some(main_head.as_str()));
    let subjects = repo.git_ok(&["log", "--format=%s"]);
    let subjects: Vec<&str> = subjects.lines().collect();
    assert_eq!(&subjects[..2], &["feature change", "main change"]);
}

// ---------------------------------------------------------------------------
// GPUI：Abort 路径（全部暂存后仍始终可见）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn rebase_conflict_abort_is_always_visible_and_restores_repo(cx: &mut TestAppContext) {
    init_app(cx);
    let (repo, _main_head, feature_head) = setup_rebase_conflict("rebase-abort");
    let session = repo.session();
    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        ConflictPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");
    wait_view(&panel, cx, "abort fixture loaded", |view| {
        view.operation_kind() == Some(OperationKind::Rebase)
            && view.entries().len() == 1
            && view.hunk_count() == 1
    });
    assert_visible(cx, handle, "conflict-abort");

    // 逐 hunk 选择 + 显式 stage，制造「冲突文件为空但操作仍在」的状态。
    click(cx, handle, "conflict-hunk-0-theirs");
    click(cx, handle, "conflict-stage");
    wait_view(&panel, cx, "stage before abort", |view| {
        !view.is_acting() && view.entries().is_empty()
    });
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Rebase)
    );
    assert_eq!(repo.status_for("story.txt"), "M  story.txt\n");

    // 冲突文件列表为空时 Abort 仍始终可见且可点击。
    assert_visible(cx, handle, "conflict-abort");
    assert_visible(cx, handle, "conflict-continue");
    assert_visible(cx, handle, "conflict-empty");
    assert!(element_label(cx, handle, "conflict-empty").contains("Abort"));

    click(cx, handle, "conflict-abort");
    wait_view(&panel, cx, "abort done", |view| {
        !view.is_acting()
            && view.operation_kind().is_none()
            && view.entries().is_empty()
            && view
                .notice()
                .is_some_and(|notice| notice.contains("已中止 rebase"))
    });
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert!(list_conflicts(repo.path()).unwrap().is_empty());
    assert_eq!(repo.branch(), "feature");
    assert_eq!(repo.head(), feature_head);
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("story.txt"), STORY_FEATURE);
    // Abort 完成后仍可见（禁用态占位，不消失）。
    assert_visible(cx, handle, "conflict-abort");
    assert_visible(cx, handle, "conflict-continue");
}

// ---------------------------------------------------------------------------
// GPUI：Quick Sync / batch-engine Conflict 状态联动
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn quick_sync_conflict_state_is_surfaced_from_batch_engine(cx: &mut TestAppContext) {
    init_app(cx);
    let (repo, _main_head, _feature_head) = setup_rebase_conflict("quick-sync");
    let state_file = repo.path.join(".git").join("bosk-sync-state");
    let sync_conflict = "version=1\nstate=conflict\nrebase=rebase-merge\nstash_oid=deadbeefdeadbeefdeadbeefdeadbeefdeadbeef\nstash_message=autobak:1700000000000\n";
    std::fs::write(&state_file, sync_conflict).expect("write sync state");
    // 真实读取 batch-engine 持久化状态（非 mock）。
    match batch_engine::sync_state(&repo.path) {
        batch_engine::SyncState::Conflict { stash, .. } => {
            assert!(stash.is_some());
        }
        other => panic!("expected Quick Sync Conflict state, got {other:?}"),
    }

    let session = repo.session();
    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        ConflictPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");
    wait_view(&panel, cx, "quick sync conflict loaded", |view| {
        view.operation_kind() == Some(OperationKind::Rebase) && view.quick_sync_label().is_some()
    });
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        let label = view.quick_sync_label().expect("quick sync label");
        assert!(label.contains("Quick Sync 冲突"), "{label}");
        assert!(label.contains("rebase-merge"), "{label}");
        assert!(label.contains("autobak:1700000000000"), "{label}");
        assert!(view.status_text().contains("Quick Sync 状态关联"));
        assert!(view.banner().is_some_and(|banner| banner.quick_sync));
    });
    assert_visible(cx, handle, "conflict-quick-sync");
    let label = element_label(cx, handle, "conflict-quick-sync");
    assert!(label.contains("Quick Sync"), "{label}");
    assert!(label.contains("autobak:1700000000000"), "{label}");

    // stash pop 冲突（PopConflict）同样透出，且刷新后更新。
    std::fs::write(
        &state_file,
        "version=1\nstate=pop_conflict\nstash_oid=feedfacefeedfacefeedfacefeedfacefeedface\nstash_message=autobak:1700000000001\n",
    )
    .expect("write pop conflict state");
    cx.update_window_entity(&panel, |panel, _window, cx| {
        panel.conflict_view_mut().expect("view").refresh_now(cx);
    });
    wait_view(&panel, cx, "pop conflict label refreshed", |view| {
        view.quick_sync_label()
            .is_some_and(|label| label.contains("stash pop 冲突"))
    });
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().expect("view");
        let label = view.quick_sync_label().expect("pop conflict label");
        assert!(label.contains("autobak:1700000000001"), "{label}");
    });
}

// ---------------------------------------------------------------------------
// GPUI + Workbench：多标签横幅跟随活动仓库 + 打开冲突面板
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn workbench_conflict_banner_tracks_active_tab_and_opens_panel(cx: &mut TestAppContext) {
    init_app(cx);
    let (repo_a, _main_head) = setup_merge_conflict("tab-conflict");
    let repo_b = TestRepo::init("tab-clean");
    repo_b.write_file("clean.txt", "clean\n");
    repo_b.commit_all("clean base");

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(
                std::env::temp_dir().join(format!("bosk-conflict-it-settings-{stamp}")),
                None,
            ),
        });
    });
    let mut handle_out = None;
    let (view, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        WorkbenchView::new(
            LayoutStore::new(std::env::temp_dir().join(format!("bosk-conflict-it-layout-{stamp}"))),
            vec![repo_a.path.clone(), repo_b.path.clone()],
            None,
            window,
            cx,
        )
    });
    let handle = handle_out.expect("window handle");

    // 两个标签的默认布局 bottom dock 都含 ConflictPanel。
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
            names.contains(&"ConflictPanel"),
            "tab {ix} bottom dock 应含 ConflictPanel：{names:?}"
        );
    }

    let panel_a = cx.update(|_window, cx| {
        let area_id = view.read(cx).tab_area(0).expect("tab a area").entity_id();
        ConflictPanelRegistry::entity(cx, area_id).expect("tab A conflict panel")
    });
    let panel_b = cx.update(|_window, cx| {
        let area_id = view.read(cx).tab_area(1).expect("tab b area").entity_id();
        ConflictPanelRegistry::entity(cx, area_id).expect("tab B conflict panel")
    });
    wait_view(&panel_a, cx, "tab A conflict loaded", |view| {
        view.operation_kind() == Some(OperationKind::Merge)
            && view.entries().len() == 1
            && view.selected_path() == Some("shared.txt")
    });
    wait_view(&panel_b, cx, "tab B clean repo loaded", |view| {
        !view.is_refreshing() && view.operation_kind().is_none() && view.entries().is_empty()
    });

    // 活动标签 = tab 0（有冲突）→ 横幅出现。
    cx.update(|_window, cx| {
        view.update(cx, |view, cx| {
            view.poll_background(cx);
        });
    });
    let banner = cx
        .update(|_window, cx| view.read(cx).conflict_banner().cloned())
        .expect("banner for conflicted active tab");
    assert_eq!(banner.operation, Some(OperationKind::Merge));
    assert_eq!(banner.conflict_count, 1);
    assert!(
        banner.summary().contains("冲突进行中：merge"),
        "{}",
        banner.summary()
    );
    assert!(
        banner.summary().contains("1 个冲突文件"),
        "{}",
        banner.summary()
    );
    assert_visible(cx, handle, "workbench-conflict-banner");
    assert!(element_label(cx, handle, "workbench-conflict-banner").contains("merge"));

    // 点击横幅「打开冲突面板」→ 选中该标签底 dock 的 ConflictPanel 签（index 3）。
    click(cx, handle, "workbench-open-conflict-panel");
    let bottom = cx.update(|_window, cx| {
        let area = view.read(cx).tab_area(0).expect("tab a area").clone();
        area.read(cx).dump(cx).bottom_dock.expect("bottom dock")
    });
    assert_eq!(
        bottom.panel().info.active_index(),
        Some(3),
        "点击横幅后应选中 ConflictPanel 签"
    );

    // 切到干净仓库标签（Ctrl+2）→ 横幅消失、冲突面板显示无冲突提示。
    cx.simulate_keystrokes("ctrl-2");
    cx.update(|_window, cx| {
        view.update(cx, |view, cx| {
            view.poll_background(cx);
        });
    });
    assert!(
        cx.update(|_window, cx| view.read(cx).conflict_banner().is_none()),
        "干净仓库标签不应显示冲突横幅"
    );
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        assert!(
            window
                .try_find(ElementId::Name(SharedString::from(
                    "workbench-conflict-banner"
                )))
                .is_none(),
            "横幅应隐藏"
        );
    })
    .expect("find hidden banner");
    cx.read(|cx| {
        let view = panel_b.read(cx).conflict_view().expect("view b");
        assert_eq!(view.operation_kind(), None);
        assert!(view.entries().is_empty());
        assert!(view.status_text().contains("当前仓库没有冲突"));
        assert!(view.banner().is_none());
    });
    // 原冲突标签的面板仍独立持有其冲突状态。
    cx.read(|cx| {
        let view = panel_a.read(cx).conflict_view().expect("view a");
        assert_eq!(view.operation_kind(), Some(OperationKind::Merge));
        assert_eq!(view.entries().len(), 1);
    });

    // 切回冲突仓库标签（Ctrl+1）→ 横幅恢复。
    cx.simulate_keystrokes("ctrl-1");
    cx.update(|_window, cx| {
        view.update(cx, |view, cx| {
            view.poll_background(cx);
        });
    });
    let banner = cx
        .update(|_window, cx| view.read(cx).conflict_banner().cloned())
        .expect("banner returns on conflict tab");
    assert_eq!(banner.operation, Some(OperationKind::Merge));
    assert_eq!(banner.conflict_count, 1);
    assert_visible(cx, handle, "workbench-conflict-banner");
}

// ---------------------------------------------------------------------------
// GPUI：无仓库占位
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn conflict_panel_without_repo_prompts_and_hides_actions(cx: &mut TestAppContext) {
    init_app(cx);
    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        ConflictPanel::new(cx)
    });
    let handle = handle.expect("window handle");
    cx.read(|cx| assert!(panel.read(cx).conflict_view().is_none()));
    assert_visible(cx, handle, "conflict-placeholder");
    assert!(element_label(cx, handle, "conflict-placeholder").contains("未连接仓库"));
    cx.update_window(handle, |_view, window, _cx| {
        for id in [
            "conflict-continue",
            "conflict-abort",
            "conflict-stage",
            "conflict-apply",
        ] {
            assert!(
                window
                    .try_find(ElementId::Name(SharedString::from(id)))
                    .is_none(),
                "无仓库时不提供 {id}"
            );
        }
    })
    .expect("find actions");
}
