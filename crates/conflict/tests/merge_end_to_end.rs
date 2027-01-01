mod common;

use common::TestRepo;
use conflict::{
    AutoMergeSide, ConflictHunk, HunkChoice, MergeSegment, OperationKind, ThreeWayFile,
    abort_operation, analyze_three_way, apply_resolution, continue_operation,
    detect_conflict_state, list_conflicts, read_three_way_file, resolve_all_theirs, resolve_file,
    side_labels, stage_resolved,
};

const BASE: &str = "line01\nline02\nline03\nline04\nline05\nline06\nline07\nline08\nline09\nline10\nline11\nline12\n";
const MAIN: &str = "line01\nmain 02\nline03\nline04\nline05\nline06\nline07\nmain 08\nline09\nline10\nline11\nmain 12\n";
const FEATURE: &str = "line01\nfeature 02\nline03\nline04\nline05\nline06\nline07\nfeature 08\nline09\nline10\nline11\nline12\n";

fn setup_merge_conflict() -> (TestRepo, String) {
    let repo = TestRepo::init();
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

#[test]
fn merge_conflict_end_to_end_per_hunk_choices_and_continue() {
    let (repo, main_head) = setup_merge_conflict();

    let state = detect_conflict_state(repo.path())
        .unwrap()
        .expect("merge state should be detected");
    assert_eq!(state.kind, OperationKind::Merge);
    assert_eq!(state.rebase_kind, None);
    assert!(state.git_dir.is_dir());

    let entries = list_conflicts(repo.path()).unwrap();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.path, "shared.txt");
    assert!(entry.base_oid.is_some());
    assert!(entry.ours_oid.is_some());
    assert!(entry.theirs_oid.is_some());
    assert_ne!(entry.ours_oid, entry.theirs_oid);

    let twf = read_three_way_file(repo.path(), "shared.txt").unwrap();
    assert_eq!(twf.path, "shared.txt");
    assert_eq!(twf.base.as_deref(), Some(BASE));
    assert_eq!(twf.ours.as_deref(), Some(MAIN));
    assert_eq!(twf.theirs.as_deref(), Some(FEATURE));

    // merge 语义下 ours = 当前 HEAD(main)，theirs = 传入(feature)。
    let labels = side_labels(state.kind);
    assert_eq!(labels.ours, "当前(HEAD)");
    assert_eq!(labels.theirs, "传入(merge 源)");

    let analysis = analyze_three_way(&twf);
    assert_eq!(
        analysis.hunks,
        vec![
            ConflictHunk {
                id: 0,
                base_range: 1..2,
                ours_range: 1..2,
                theirs_range: 1..2,
            },
            ConflictHunk {
                id: 1,
                base_range: 7..8,
                ours_range: 7..8,
                theirs_range: 7..8,
            },
        ]
    );
    // 第 12 行只有 main 修改：自动合并区段（Ours），resolve_file 会自动保留。
    assert!(analysis.segments.iter().any(|segment| matches!(
        segment,
        MergeSegment::AutoMerged {
            side: AutoMergeSide::Ours,
            base_range,
            ..
        } if *base_range == (11..12)
    )));

    // 全取 theirs 只影响两个冲突 hunk，main 的单侧修改 line12 仍自动保留。
    let all_theirs = resolve_all_theirs(&twf);
    assert_eq!(
        all_theirs.content,
        "line01\nfeature 02\nline03\nline04\nline05\nline06\nline07\nfeature 08\nline09\nline10\nline11\nmain 12\n"
    );

    let choices = vec![HunkChoice::Ours, HunkChoice::Manual("manual 08\n".into())];
    let resolved = resolve_file(&twf, &choices);
    assert!(resolved.complete);
    assert!(!resolved.deleted);
    assert!(resolved.unresolved_hunks.is_empty());
    let expected = "line01\nmain 02\nline03\nline04\nline05\nline06\nline07\nmanual 08\nline09\nline10\nline11\nmain 12\n";
    assert_eq!(resolved.content, expected);

    apply_resolution(repo.path(), "shared.txt", &resolved.content).unwrap();
    assert_eq!(repo.read_file("shared.txt"), expected);

    // 关键安全断言：apply_resolution 不 stage，冲突状态仍为 UU。
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert!(!repo.unmerged().trim().is_empty());
    assert_eq!(repo.head(), main_head);
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    let stage = stage_resolved(repo.path(), "shared.txt").unwrap();
    assert_eq!(stage.argv, vec!["add", "--", "shared.txt"]);
    assert!(repo.unmerged().trim().is_empty());
    assert_eq!(repo.status_for("shared.txt"), "M  shared.txt\n");
    assert_eq!(repo.git_ok(&["show", ":shared.txt"]), expected);
    // 显式 stage 之后、显式 continue 之前：操作仍在进行、HEAD 仍为 main。
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );
    assert_eq!(repo.head(), main_head);

    let continued = continue_operation(repo.path(), OperationKind::Merge).unwrap();
    assert_eq!(continued.argv, vec!["merge", "--continue"]);
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("shared.txt"), expected);
    assert_eq!(repo.git_ok(&["show", "HEAD:shared.txt"]), expected);
    let parents = repo.git_ok(&["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "merge commit must have two parents: {parents:?}"
    );
    assert_eq!(
        repo.git_ok(&["show", "HEAD:shared.txt"]),
        expected,
        "committed content must match resolved worktree content"
    );
}

#[test]
fn merge_abort_restores_pre_merge_state() {
    let (repo, main_head) = setup_merge_conflict();
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");

    let aborted = abort_operation(repo.path(), OperationKind::Merge).unwrap();
    assert_eq!(aborted.argv, vec!["merge", "--abort"]);
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert!(list_conflicts(repo.path()).unwrap().is_empty());
    assert_eq!(repo.head(), main_head);
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("shared.txt"), MAIN);
}

#[test]
fn merge_abort_works_after_partial_manual_resolution() {
    let (repo, _main_head) = setup_merge_conflict();
    apply_resolution(repo.path(), "shared.txt", "partial manual edit\n").unwrap();
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    abort_operation(repo.path(), OperationKind::Merge).unwrap();
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.read_file("shared.txt"), MAIN);
    assert_eq!(repo.status_porcelain(), "");
}

#[test]
fn three_way_content_comes_from_index_stages_not_worktree_markers() {
    let (repo, _main_head) = setup_merge_conflict();
    // 工作区被手动改成任意内容，也不影响从 index stage blob 读取三方上下文。
    repo.write_file("shared.txt", "<<<<<<< corrupted worktree copy\n");
    let twf: ThreeWayFile = read_three_way_file(repo.path(), "shared.txt").unwrap();
    assert_eq!(twf.base.as_deref(), Some(BASE));
    assert_eq!(twf.ours.as_deref(), Some(MAIN));
    assert_eq!(twf.theirs.as_deref(), Some(FEATURE));
}
