use std::path::Path;

use conflict::{
    AutoMergeSide, ConflictError, ConflictHunk, DefaultStrategy, HunkChoice, MergeSegment,
    OperationKind, ThreeWayFile, analyze_three_way, apply_resolution, apply_resolved_file,
    default_choices, resolve_all_both, resolve_all_ours, resolve_all_theirs, resolve_file,
    side_labels, stage_resolved,
};

fn file(
    base: Option<&str>,
    ours: Option<&str>,
    theirs: Option<&str>,
) -> ThreeWayFile {
    ThreeWayFile::new(
        "f.txt",
        base.map(str::to_string),
        ours.map(str::to_string),
        theirs.map(str::to_string),
    )
}

fn assert_unchanged(
    segment: &MergeSegment,
    base: std::ops::Range<usize>,
    ours: std::ops::Range<usize>,
    theirs: std::ops::Range<usize>,
) {
    match segment {
        MergeSegment::Unchanged {
            base_range,
            ours_range,
            theirs_range,
        } => {
            assert_eq!(base_range, &base);
            assert_eq!(ours_range, &ours);
            assert_eq!(theirs_range, &theirs);
        }
        other => panic!("expected Unchanged, got {other:?}"),
    }
}

fn assert_auto(
    segment: &MergeSegment,
    expected_side: AutoMergeSide,
    base: std::ops::Range<usize>,
    ours: std::ops::Range<usize>,
    theirs: std::ops::Range<usize>,
) {
    match segment {
        MergeSegment::AutoMerged {
            side,
            base_range,
            ours_range,
            theirs_range,
        } => {
            assert_eq!(side, &expected_side);
            assert_eq!(base_range, &base);
            assert_eq!(ours_range, &ours);
            assert_eq!(theirs_range, &theirs);
        }
        other => panic!("expected AutoMerged, got {other:?}"),
    }
}

#[test]
fn analysis_distinguishes_conflicts_from_auto_merged_segments() {
    let base = "a\nb\nc\nd\ne\nf\ng\n";
    let ours = "a\nOURS-b\nc\nOURS-d\ne\nf\nSAME-g\n";
    let theirs = "a\nTHEIRS-b\nc\nd\nTHEIRS-e\nf\nSAME-g\n";
    let twf = file(Some(base), Some(ours), Some(theirs));

    let analysis = analyze_three_way(&twf);
    assert!(analysis.has_conflicts());
    assert_eq!(
        analysis.hunks,
        vec![ConflictHunk {
            id: 0,
            base_range: 1..2,
            ours_range: 1..2,
            theirs_range: 1..2,
        }]
    );

    // 片段顺序：a / 冲突 b / c / ours 自动合并 d / theirs 自动合并 e / f / 双侧一致 g。
    assert_eq!(analysis.segments.len(), 7);
    assert_unchanged(&analysis.segments[0], 0..1, 0..1, 0..1);
    assert!(matches!(analysis.segments[1], MergeSegment::Conflict(_)));
    assert_unchanged(&analysis.segments[2], 2..3, 2..3, 2..3);
    assert_auto(
        &analysis.segments[3],
        AutoMergeSide::Ours,
        3..4,
        3..4,
        3..4,
    );
    assert_auto(
        &analysis.segments[4],
        AutoMergeSide::Theirs,
        4..5,
        4..5,
        4..5,
    );
    assert_unchanged(&analysis.segments[5], 5..6, 5..6, 5..6);
    assert_auto(
        &analysis.segments[6],
        AutoMergeSide::Both,
        6..7,
        6..7,
        6..7,
    );
    let auto_sides: Vec<AutoMergeSide> = analysis
        .auto_merged_segments()
        .map(|segment| match segment {
            MergeSegment::AutoMerged { side, .. } => *side,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(
        auto_sides,
        vec![
            AutoMergeSide::Ours,
            AutoMergeSide::Theirs,
            AutoMergeSide::Both
        ]
    );

    let manual = resolve_file(&twf, &[HunkChoice::Manual("RESOLVED-b\n".into())]);
    assert!(manual.complete);
    assert!(!manual.deleted);
    assert_eq!(manual.path, "f.txt");
    assert_eq!(
        manual.content,
        "a\nRESOLVED-b\nc\nOURS-d\nTHEIRS-e\nf\nSAME-g\n"
    );

    let all_ours = resolve_all_ours(&twf);
    assert_eq!(
        all_ours.content,
        "a\nOURS-b\nc\nOURS-d\nTHEIRS-e\nf\nSAME-g\n"
    );
    let all_theirs = resolve_all_theirs(&twf);
    assert_eq!(
        all_theirs.content,
        "a\nTHEIRS-b\nc\nOURS-d\nTHEIRS-e\nf\nSAME-g\n"
    );
    let all_both = resolve_all_both(&twf);
    assert_eq!(
        all_both.content,
        "a\nOURS-b\nTHEIRS-b\nc\nOURS-d\nTHEIRS-e\nf\nSAME-g\n"
    );

    let choices = default_choices(&twf, DefaultStrategy::BothTheirsThenOurs);
    assert_eq!(choices, vec![HunkChoice::BothTheirsThenOurs]);
    let reversed = resolve_file(&twf, &choices);
    assert_eq!(
        reversed.content,
        "a\nTHEIRS-b\nOURS-b\nc\nOURS-d\nTHEIRS-e\nf\nSAME-g\n"
    );
    assert_eq!(DefaultStrategy::Ours.label(), "all-ours");
    assert_eq!(DefaultStrategy::BothOursThenTheirs.label(), "all-both-ours-then-theirs");
    assert_eq!(HunkChoice::Manual("x".into()).label(), "manual");
}

#[test]
fn resolve_file_keeps_markers_when_choices_are_missing_and_ignores_extras() {
    let twf = file(Some("a\nb\n"), Some("a\nO\n"), Some("a\nT\n"));

    let unresolved = resolve_file(&twf, &[]);
    assert!(!unresolved.complete);
    assert_eq!(unresolved.unresolved_hunks, vec![0]);
    assert!(!unresolved.deleted);
    assert_eq!(
        unresolved.content,
        "a\n<<<<<<< ours\nO\n=======\nT\n>>>>>>> theirs\n"
    );

    let extra = resolve_file(
        &twf,
        &[
            HunkChoice::Theirs,
            HunkChoice::Manual("ignored\n".into()),
        ],
    );
    assert!(extra.complete);
    assert_eq!(extra.content, "a\nT\n");
}

#[test]
fn add_add_conflict_uses_empty_base_range_and_supports_both_orders() {
    let twf = file(None, Some("ours\n"), Some("theirs\n"));
    let analysis = analyze_three_way(&twf);
    assert_eq!(
        analysis.hunks,
        vec![ConflictHunk {
            id: 0,
            base_range: 0..0,
            ours_range: 0..1,
            theirs_range: 0..1,
        }]
    );

    let ours = resolve_all_ours(&twf);
    assert_eq!(ours.content, "ours\n");
    assert!(!ours.deleted);
    assert!(ours.complete);

    let theirs = resolve_all_theirs(&twf);
    assert_eq!(theirs.content, "theirs\n");
    assert!(!theirs.deleted);

    let both = resolve_all_both(&twf);
    assert_eq!(both.content, "ours\ntheirs\n");
    assert!(!both.deleted);

    let reversed = resolve_file(&twf, &[HunkChoice::BothTheirsThenOurs]);
    assert_eq!(reversed.content, "theirs\nours\n");
}

#[test]
fn add_add_edge_cases_keep_presence_semantics() {
    // 两侧新增完全相同内容：自动合并，无冲突。
    let identical = file(None, Some("same\n"), Some("same\n"));
    let analysis = analyze_three_way(&identical);
    assert!(!analysis.has_conflicts());
    assert_eq!(analysis.segments.len(), 1);
    assert_auto(
        &analysis.segments[0],
        AutoMergeSide::Both,
        0..0,
        0..1,
        0..1,
    );
    let resolved = resolve_all_ours(&identical);
    assert_eq!(resolved.content, "same\n");
    assert!(!resolved.deleted);

    // 一侧新增空文件、另一侧新增非空内容：仍是 add/add 冲突（不能把空文件当成“未新增”）。
    let empty_vs_nonempty = file(None, Some(""), Some("theirs\n"));
    let analysis = analyze_three_way(&empty_vs_nonempty);
    assert_eq!(analysis.hunks.len(), 1);
    assert_eq!(analysis.hunks[0].base_range, 0..0);
    assert_eq!(analysis.hunks[0].ours_range, 0..0);
    assert_eq!(analysis.hunks[0].theirs_range, 0..1);
    let ours = resolve_all_ours(&empty_vs_nonempty);
    assert_eq!(ours.content, "");
    assert!(!ours.deleted, "choosing an added empty file keeps it present");
    let theirs = resolve_all_theirs(&empty_vs_nonempty);
    assert_eq!(theirs.content, "theirs\n");

    // 两侧都新增空文件：自动合并为存在的空文件，而不是删除。
    let both_empty = file(None, Some(""), Some(""));
    let resolved = resolve_all_ours(&both_empty);
    assert_eq!(resolved.content, "");
    assert!(resolved.complete);
    assert!(!resolved.deleted);

    // 只有一侧新增（base/另一侧都缺失）：直接取新增侧。
    let one_sided_add = file(None, None, Some("added\n"));
    let analysis = analyze_three_way(&one_sided_add);
    assert!(!analysis.has_conflicts());
    let resolved = resolve_all_ours(&one_sided_add);
    assert_eq!(resolved.content, "added\n");
    assert!(!resolved.deleted);
}

#[test]
fn delete_modify_conflict_and_clean_deletion_semantics() {
    let ours_kept = file(
        Some("line1\nline2\nline3\n"),
        Some("line1\nours\nline3\n"),
        None,
    );
    let analysis = analyze_three_way(&ours_kept);
    assert_eq!(
        analysis.hunks,
        vec![ConflictHunk {
            id: 0,
            base_range: 0..3,
            ours_range: 0..3,
            theirs_range: 0..0,
        }]
    );
    let keep = resolve_all_ours(&ours_kept);
    assert_eq!(keep.content, "line1\nours\nline3\n");
    assert!(!keep.deleted);
    let delete = resolve_all_theirs(&ours_kept);
    assert_eq!(delete.content, "");
    assert!(delete.deleted);
    assert!(delete.complete);
    let both = resolve_all_both(&ours_kept);
    assert_eq!(both.content, "line1\nours\nline3\n");
    assert!(!both.deleted);

    // 反向：ours 删除，theirs 修改。
    let theirs_kept = file(
        Some("line1\nline2\nline3\n"),
        None,
        Some("line1\ntheirs\nline3\n"),
    );
    let analysis = analyze_three_way(&theirs_kept);
    assert_eq!(
        analysis.hunks,
        vec![ConflictHunk {
            id: 0,
            base_range: 0..3,
            ours_range: 0..0,
            theirs_range: 0..3,
        }]
    );
    assert!(resolve_all_ours(&theirs_kept).deleted);
    let keep_theirs = resolve_all_theirs(&theirs_kept);
    assert_eq!(keep_theirs.content, "line1\ntheirs\nline3\n");
    assert!(!keep_theirs.deleted);

    // 删除侧删除、保留侧未改（内容等于 base）：干净删除，无冲突。
    let clean_delete = file(Some("same\n"), None, Some("same\n"));
    let analysis = analyze_three_way(&clean_delete);
    assert!(!analysis.has_conflicts());
    assert_eq!(analysis.segments.len(), 1);
    assert_auto(
        &analysis.segments[0],
        AutoMergeSide::Ours,
        0..1,
        0..0,
        0..1,
    );
    let resolved = resolve_all_ours(&clean_delete);
    assert!(resolved.deleted);
    assert_eq!(resolved.content, "");

    // base 为空文件的干净删除也必须被识别（行级 diff 看不到 0 行删除）。
    let empty_base_delete = file(Some(""), None, Some(""));
    let analysis = analyze_three_way(&empty_base_delete);
    assert!(!analysis.has_conflicts());
    assert!(resolve_all_ours(&empty_base_delete).deleted);

    // delete/delete：两侧都删除，自动解析为删除。
    let both_deleted = file(Some("x\n"), None, None);
    let analysis = analyze_three_way(&both_deleted);
    assert!(!analysis.has_conflicts());
    let resolved = resolve_all_ours(&both_deleted);
    assert!(resolved.deleted);
    assert_eq!(resolved.content, "");
}

#[test]
fn both_choices_join_blocks_with_newline_boundary() {
    let twf = file(Some("x\n"), Some("O"), Some("T"));
    let both = resolve_file(&twf, &[HunkChoice::BothOursThenTheirs]);
    assert_eq!(both.content, "O\nT");
    let reversed = resolve_file(&twf, &[HunkChoice::BothTheirsThenOurs]);
    assert_eq!(reversed.content, "T\nO");
}

#[test]
fn manual_choice_is_verbatim_and_marks_file_present() {
    let delete_modify = file(Some("v\n"), None, Some("theirs\n"));
    let manual_empty = resolve_file(&delete_modify, &[HunkChoice::Manual(String::new())]);
    assert!(manual_empty.complete);
    assert_eq!(manual_empty.content, "");
    assert!(
        !manual_empty.deleted,
        "explicit manual empty text resolves to empty file, not deletion"
    );

    let manual_text = resolve_file(
        &delete_modify,
        &[HunkChoice::Manual("hand written\n".into())],
    );
    assert_eq!(manual_text.content, "hand written\n");
    assert!(!manual_text.deleted);
}

#[test]
fn rebase_side_labels_are_explicit_and_distinct_from_merge() {
    let merge = side_labels(OperationKind::Merge);
    let rebase = side_labels(OperationKind::Rebase);
    let cherry_pick = side_labels(OperationKind::CherryPick);
    let revert = side_labels(OperationKind::Revert);

    assert_eq!(merge.base, "共同祖先(base)");
    assert_eq!(merge.ours, "当前(HEAD)");
    assert_eq!(merge.theirs, "传入(merge 源)");
    assert_eq!(rebase.ours, "当前(HEAD/upstream)");
    assert_eq!(rebase.theirs, "传入(rebase 源)");
    assert_eq!(cherry_pick.theirs, "传入(cherry-pick 提交)");
    assert_eq!(revert.theirs, "传入(revert 目标)");
    assert_ne!(rebase.ours, merge.ours);
    assert_ne!(rebase.theirs, merge.theirs);
    assert!(rebase.ours.contains("HEAD"));
    assert!(rebase.theirs.contains("rebase"));
}

#[test]
fn explicit_actions_reject_unsafe_paths_and_incomplete_resolution() {
    let dummy_repo = Path::new(".");
    for bad in ["", "../escape.txt", "/absolute.txt", "./local.txt", "a/../b.txt"] {
        let err = apply_resolution(dummy_repo, bad, "x").unwrap_err();
        assert!(
            matches!(err, ConflictError::InvalidPath { .. }),
            "apply_resolution({bad:?}) should reject path, got {err:?}"
        );
        let err = stage_resolved(dummy_repo, bad).unwrap_err();
        assert!(
            matches!(err, ConflictError::InvalidPath { .. }),
            "stage_resolved({bad:?}) should reject path, got {err:?}"
        );
    }

    let twf = file(Some("a\n"), Some("o\n"), Some("t\n"));
    let incomplete = resolve_file(&twf, &[]);
    let err = apply_resolved_file(dummy_repo, &incomplete).unwrap_err();
    assert!(
        matches!(err, ConflictError::UnresolvedHunks { ref hunk_ids, .. } if hunk_ids == &vec![0]),
        "unexpected error: {err:?}"
    );
}
