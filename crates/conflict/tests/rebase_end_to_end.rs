mod common;

use common::TestRepo;
use conflict::{
    ConflictHunk, HunkChoice, OperationKind, analyze_three_way, apply_resolution,
    abort_operation, continue_operation, detect_conflict_state, list_conflicts,
    read_three_way_file, resolve_all_ours, resolve_all_theirs, resolve_file, side_labels,
    stage_resolved, RebaseKind,
};

const BASE: &str = "header\nvalue = base\nfooter\n";
const MAIN: &str = "header\nvalue = main\nfooter\n";
const FEATURE: &str = "header\nvalue = feature\nfooter\n";

fn setup_rebase_conflict() -> (TestRepo, String, String) {
    setup_rebase_conflict_with(&[])
}

fn setup_rebase_conflict_with(extra_args: &[&str]) -> (TestRepo, String, String) {
    let repo = TestRepo::init();
    repo.write_file("story.txt", BASE);
    repo.commit_all("base");
    repo.git_ok(&["switch", "-c", "feature"]);
    repo.write_file("story.txt", FEATURE);
    let feature_head = repo.commit_all("feature change");
    repo.git_ok(&["switch", "main"]);
    repo.write_file("story.txt", MAIN);
    let main_head = repo.commit_all("main change");
    repo.git_ok(&["switch", "feature"]);
    assert_eq!(repo.head(), feature_head);

    let mut rebase_args = vec!["rebase"];
    rebase_args.extend_from_slice(extra_args);
    rebase_args.push("main");
    let output = repo.git_fail(&rebase_args);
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

#[test]
fn rebase_apply_backend_conflict_is_detected_and_aborted() {
    let (repo, _main_head, feature_head) = setup_rebase_conflict_with(&["--apply"]);
    let state = detect_conflict_state(repo.path()).unwrap().unwrap();
    assert_eq!(state.kind, OperationKind::Rebase);
    assert_eq!(state.rebase_kind, Some(RebaseKind::Apply));
    assert!(state.git_dir.join("rebase-apply").is_dir());
    assert_eq!(list_conflicts(repo.path()).unwrap().len(), 1);

    let aborted = abort_operation(repo.path(), OperationKind::Rebase).unwrap();
    assert_eq!(aborted.argv, vec!["rebase", "--abort"]);
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.branch(), "feature");
    assert_eq!(repo.head(), feature_head);
    assert_eq!(repo.status_porcelain(), "");
}

#[test]
fn rebase_semantics_ours_is_upstream_and_theirs_is_rebased_commit() {
    let (repo, _main_head, _feature_head) = setup_rebase_conflict();

    let state = detect_conflict_state(repo.path())
        .unwrap()
        .expect("rebase state should be detected");
    assert_eq!(state.kind, OperationKind::Rebase);
    assert!(state.rebase_kind.is_some());

    let entries = list_conflicts(repo.path()).unwrap();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.path, "story.txt");
    assert!(entry.base_oid.is_some());
    assert!(entry.ours_oid.is_some());
    assert!(entry.theirs_oid.is_some());

    let twf = read_three_way_file(repo.path(), "story.txt").unwrap();
    assert_eq!(twf.base.as_deref(), Some(BASE));
    // ⚠️ rebase 语义与直觉相反：
    // stage 2 ours = 当前 HEAD / upstream（main），stage 3 theirs = 被重放的 feature 提交。
    assert_eq!(twf.ours.as_deref(), Some(MAIN));
    assert_eq!(twf.theirs.as_deref(), Some(FEATURE));
    assert!(twf.ours.as_deref().unwrap().contains("value = main"));
    assert!(
        twf.theirs
            .as_deref()
            .unwrap()
            .contains("value = feature")
    );

    // UI 标签必须显式区分：ours 标“当前(HEAD/upstream)”，theirs 标“传入(rebase 源)”。
    let labels = side_labels(OperationKind::Rebase);
    assert_eq!(labels.ours, "当前(HEAD/upstream)");
    assert_eq!(labels.theirs, "传入(rebase 源)");
    assert_ne!(labels, side_labels(OperationKind::Merge));

    let analysis = analyze_three_way(&twf);
    assert_eq!(
        analysis.hunks,
        vec![ConflictHunk {
            id: 0,
            base_range: 1..2,
            ours_range: 1..2,
            theirs_range: 1..2,
        }]
    );
    // 选 Ours 保留当前 HEAD/upstream（main）的内容；选 Theirs 保留被重放提交（feature）的内容。
    assert_eq!(resolve_all_ours(&twf).content, MAIN);
    assert_eq!(resolve_all_theirs(&twf).content, FEATURE);
}

#[test]
fn rebase_conflict_end_to_end_continue_creates_linear_history() {
    let (repo, main_head, feature_head) = setup_rebase_conflict();
    let state = detect_conflict_state(repo.path()).unwrap().unwrap();
    assert_eq!(state.kind, OperationKind::Rebase);

    let twf = read_three_way_file(repo.path(), "story.txt").unwrap();
    let resolved = resolve_file(&twf, &[HunkChoice::Theirs]);
    assert!(resolved.complete);
    assert!(!resolved.deleted);
    assert_eq!(resolved.content, FEATURE);

    apply_resolution(repo.path(), "story.txt", &resolved.content).unwrap();
    assert_eq!(repo.read_file("story.txt"), FEATURE);

    // 不自动 stage：冲突仍未解决，U 状态保持。
    assert_eq!(repo.status_for("story.txt"), "UU story.txt\n");
    assert!(!repo.unmerged().trim().is_empty());
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Rebase)
    );

    let stage = stage_resolved(repo.path(), "story.txt").unwrap();
    assert_eq!(stage.argv, vec!["add", "--", "story.txt"]);
    assert!(repo.unmerged().trim().is_empty());
    assert_eq!(repo.status_for("story.txt"), "M  story.txt\n");
    // 不自动 continue：操作仍在进行，rebase 历史尚未生成。
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Rebase)
    );
    assert_eq!(repo.git_ok(&["rev-parse", "HEAD"]).trim(), main_head);

    let continued = continue_operation(repo.path(), OperationKind::Rebase).unwrap();
    assert_eq!(continued.argv, vec!["rebase", "--continue"]);
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.branch(), "feature");
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("story.txt"), FEATURE);
    assert_eq!(repo.git_ok(&["show", "HEAD:story.txt"]), FEATURE);
    assert_ne!(repo.head(), feature_head, "feature commit must be rewritten");

    // 重放后的历史线性：feature change 位于 main change 之上。
    let subjects = repo.git_ok(&["log", "--format=%s"]);
    let subjects: Vec<&str> = subjects.lines().collect();
    assert_eq!(&subjects[..2], &["feature change", "main change"]);
    let parents = repo.git_ok(&["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        2,
        "rebased commit must have exactly one parent: {parents:?}"
    );
    assert!(parents.split_whitespace().nth(1) == Some(main_head.as_str()));
}

#[test]
fn rebase_abort_restores_feature_branch_and_worktree() {
    let (repo, _main_head, feature_head) = setup_rebase_conflict();
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Rebase)
    );
    // 先做一次显式落盘但仍不 stage，再 abort：abort 仍应恢复原状。
    apply_resolution(repo.path(), "story.txt", "intermediate manual content\n").unwrap();
    assert_eq!(repo.status_for("story.txt"), "UU story.txt\n");

    let aborted = abort_operation(repo.path(), OperationKind::Rebase).unwrap();
    assert_eq!(aborted.argv, vec!["rebase", "--abort"]);
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert!(list_conflicts(repo.path()).unwrap().is_empty());
    assert_eq!(repo.branch(), "feature");
    assert_eq!(repo.head(), feature_head);
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("story.txt"), FEATURE);
}
