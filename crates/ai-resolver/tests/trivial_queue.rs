mod common;

use ai_resolver::{
    QueueError, QueueItemState, QueueState, TrivialConflict, TrivialKind, TrivialQueue,
    classify_trivial, collect_trivial_conflicts, split_trivial_conflicts,
};
use conflict::{ConflictHunk, HunkChoice, ThreeWayFile, analyze_three_way};

fn analyze_conflict(
    path: &str,
    base: &str,
    ours: &str,
    theirs: &str,
) -> (ThreeWayFile, Vec<ConflictHunk>) {
    let file = ThreeWayFile::new(
        path,
        Some(base.to_string()),
        Some(ours.to_string()),
        Some(theirs.to_string()),
    );
    let analysis = analyze_three_way(&file);
    (file, analysis.hunks)
}

fn fake_trivial(hunk_id: usize) -> TrivialConflict {
    TrivialConflict {
        path: "src/a.rs".to_string(),
        hunk_id,
        kind: TrivialKind::WhitespaceOnly,
        suggested_choice: HunkChoice::Ours,
        summary: format!("hunk {hunk_id}"),
    }
}

#[test]
fn whitespace_only_differences_are_trivial() {
    let (file, hunks) = analyze_conflict("src/fmt.rs", "old\n", "let x = 1;\n", "let x =  1;  \n");
    assert_eq!(hunks.len(), 1);
    let trivial = classify_trivial(&file, &hunks[0]).expect("whitespace-only conflict");
    assert_eq!(trivial.path, "src/fmt.rs");
    assert_eq!(trivial.hunk_id, 0);
    assert_eq!(trivial.kind, TrivialKind::WhitespaceOnly);
    assert_eq!(trivial.kind.label(), "whitespace-only");
    assert_eq!(trivial.suggested_choice, HunkChoice::Ours);
    assert!(!trivial.summary.is_empty());
    let split = split_trivial_conflicts(&file, &hunks);
    assert_eq!(split.trivial, vec![trivial]);
    assert!(split.remaining_hunks.is_empty());

    // CRLF vs LF 也属于仅空白/换行差异。
    let (file, hunks) =
        analyze_conflict("src/eol.rs", "old\n", "alpha\r\nbeta\r\n", "alpha\nbeta\n");
    assert_eq!(hunks.len(), 1);
    let trivial = classify_trivial(&file, &hunks[0]).expect("line-ending conflict");
    assert_eq!(trivial.kind, TrivialKind::WhitespaceOnly);
    assert_eq!(trivial.suggested_choice, HunkChoice::Ours);

    // 空行差异。
    let (file, hunks) = analyze_conflict("src/blank.rs", "old\n", "a\n\nb\n", "a\nb\n");
    assert_eq!(hunks.len(), 1);
    let trivial = classify_trivial(&file, &hunks[0]).expect("blank-line conflict");
    assert_eq!(trivial.kind, TrivialKind::WhitespaceOnly);
}

#[test]
fn import_order_differences_get_sorted_manual_suggestion() {
    let (file, hunks) = analyze_conflict(
        "src/imports.rs",
        "placeholder one\nplaceholder two\n",
        "use a;\nuse b;\nuse c;\n",
        "use c;\nuse b;\nuse a;\n",
    );
    let trivial = collect_trivial_conflicts(&file, &hunks);
    assert_eq!(trivial.len(), hunks.len());
    assert_eq!(trivial.len(), 1);
    assert_eq!(trivial[0].kind, TrivialKind::ImportOrder);
    assert_eq!(trivial[0].kind.label(), "import-order");
    assert_eq!(trivial[0].hunk_id, 0);
    assert_eq!(
        trivial[0].suggested_choice,
        HunkChoice::Manual("use a;\nuse b;\nuse c;\n".to_string())
    );

    // Python 导入同样识别。
    let (file, hunks) = analyze_conflict(
        "scripts/app.py",
        "placeholder one\nplaceholder two\n",
        "import json\nimport os\nimport sys\n",
        "import sys\nimport os\nimport json\n",
    );
    let trivial = collect_trivial_conflicts(&file, &hunks);
    assert_eq!(trivial.len(), 1);
    assert_eq!(trivial[0].kind, TrivialKind::ImportOrder);
    assert_eq!(
        trivial[0].suggested_choice,
        HunkChoice::Manual("import json\nimport os\nimport sys\n".to_string())
    );

    // import 集合不同（新增不同导出）不是平凡冲突。
    let (file, hunks) = analyze_conflict(
        "src/imports.rs",
        "use b;\n",
        "use a;\nuse b;\n",
        "use c;\nuse b;\n",
    );
    assert!(collect_trivial_conflicts(&file, &hunks).is_empty());
}

#[test]
fn real_code_conflicts_are_not_trivial() {
    let (file, hunks) =
        analyze_conflict("src/logic.rs", "value = 0\n", "value = 1\n", "value = 2\n");
    assert_eq!(hunks.len(), 1);
    assert!(classify_trivial(&file, &hunks[0]).is_none());
    assert!(collect_trivial_conflicts(&file, &hunks).is_empty());
    let split = split_trivial_conflicts(&file, &hunks);
    assert!(split.trivial.is_empty());
    assert_eq!(split.remaining_hunks, hunks);

    // import + 代码混合：不是 import 排序差异。
    let (file, hunks) = analyze_conflict(
        "src/mixed.rs",
        "old\n",
        "use a;\nlet x = 1;\n",
        "use b;\nlet y = 2;\n",
    );
    assert!(!hunks.is_empty());
    assert!(collect_trivial_conflicts(&file, &hunks).is_empty());
}

#[test]
fn split_trivial_conflicts_separates_queue_and_remaining_hunks() {
    let mut base_lines: Vec<String> = (0..20).map(|i| format!("let v{i} = {i};\n")).collect();
    base_lines[2] = "let a = 0;\n".to_string();
    base_lines[15] = "let b = 0;\n".to_string();
    let base: String = base_lines.concat();

    let mut ours_lines: Vec<String> = base_lines.clone();
    ours_lines[2] = "let a = 1;\n".to_string();
    ours_lines[15] = "let b = 1;\n".to_string();
    let ours: String = ours_lines.concat();

    let mut theirs_lines: Vec<String> = base_lines.clone();
    theirs_lines[2] = "let a  =  1;  \n".to_string();
    theirs_lines[15] = "let b = 2;\n".to_string();
    let theirs: String = theirs_lines.concat();

    let (file, hunks) = analyze_conflict("src/mixed.rs", &base, &ours, &theirs);
    assert_eq!(hunks.len(), 2);
    let split = split_trivial_conflicts(&file, &hunks);
    assert_eq!(split.trivial.len(), 1);
    assert_eq!(split.trivial[0].hunk_id, 0);
    assert_eq!(split.trivial[0].kind, TrivialKind::WhitespaceOnly);
    assert_eq!(split.remaining_hunks.len(), 1);
    assert_eq!(split.remaining_hunks[0].id, 1);
    assert_eq!(
        collect_trivial_conflicts(&file, &hunks),
        split.trivial,
        "collect == split().trivial"
    );
}

#[test]
fn trivial_queue_pause_resume_skip_accept_state_machine() {
    let mut queue = TrivialQueue::new(vec![fake_trivial(0), fake_trivial(1), fake_trivial(2)]);
    assert_eq!(queue.state(), QueueState::Idle);
    assert_eq!(queue.cursor(), 0);
    assert_eq!(queue.remaining(), 3);
    assert!(queue.current().is_none());
    assert!(
        queue
            .items()
            .iter()
            .all(|item| item.state == QueueItemState::Pending)
    );

    // Idle 下仅 start 合法。
    assert_eq!(
        queue.pause().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Idle,
            action: "pause",
        }
    );
    assert_eq!(
        queue.resume().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Idle,
            action: "resume",
        }
    );
    assert_eq!(
        queue.skip().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Idle,
            action: "skip",
        }
    );
    assert_eq!(
        queue.accept().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Idle,
            action: "accept",
        }
    );

    queue.start().unwrap();
    assert_eq!(queue.state(), QueueState::Running);
    assert_eq!(queue.current().map(|c| c.hunk_id), Some(0));
    assert_eq!(queue.items()[0].state, QueueItemState::Current);
    assert_eq!(queue.items()[1].state, QueueItemState::Pending);
    assert_eq!(queue.remaining(), 3);
    assert_eq!(
        queue.start().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Running,
            action: "start",
        }
    );

    // 暂停：当前项保持可见；暂停时 skip / accept 被拒绝。
    queue.pause().unwrap();
    assert_eq!(queue.state(), QueueState::Paused);
    assert_eq!(queue.current().map(|c| c.hunk_id), Some(0));
    assert_eq!(
        queue.pause().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Paused,
            action: "pause",
        }
    );
    assert_eq!(
        queue.skip().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Paused,
            action: "skip",
        }
    );
    assert_eq!(
        queue.accept().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Paused,
            action: "accept",
        }
    );
    assert_eq!(queue.state(), QueueState::Paused);
    assert_eq!(queue.cursor(), 0);
    assert_eq!(queue.items()[0].state, QueueItemState::Current);

    queue.resume().unwrap();
    assert_eq!(queue.state(), QueueState::Running);
    assert_eq!(
        queue.resume().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Running,
            action: "resume",
        }
    );

    // 跳过第 0 项。
    let skipped = queue.skip().unwrap().expect("skipped item");
    assert_eq!(skipped.hunk_id, 0);
    assert_eq!(queue.items()[0].state, QueueItemState::Skipped);
    assert_eq!(queue.cursor(), 1);
    assert_eq!(queue.current().map(|c| c.hunk_id), Some(1));
    assert_eq!(queue.items()[1].state, QueueItemState::Current);
    assert_eq!(queue.remaining(), 2);

    // 中途再次暂停/恢复。
    queue.pause().unwrap();
    assert_eq!(queue.state(), QueueState::Paused);
    assert_eq!(queue.current().map(|c| c.hunk_id), Some(1));
    queue.resume().unwrap();

    // 接受第 1 项。
    let accepted = queue.accept().unwrap().expect("accepted item");
    assert_eq!(accepted.hunk_id, 1);
    assert_eq!(queue.items()[1].state, QueueItemState::Resolved);
    assert_eq!(queue.cursor(), 2);
    assert_eq!(queue.current().map(|c| c.hunk_id), Some(2));
    assert_eq!(queue.items()[2].state, QueueItemState::Current);
    assert_eq!(queue.remaining(), 1);

    // 跳过最后一项 → Completed。
    let last = queue.skip().unwrap().expect("last item");
    assert_eq!(last.hunk_id, 2);
    assert_eq!(queue.state(), QueueState::Completed);
    assert_eq!(queue.cursor(), 3);
    assert!(queue.current().is_none());
    assert_eq!(queue.remaining(), 0);
    assert_eq!(queue.items()[2].state, QueueItemState::Skipped);

    // 完成后所有动作均被拒绝。
    assert_eq!(
        queue.skip().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Completed,
            action: "skip",
        }
    );
    assert_eq!(
        queue.accept().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Completed,
            action: "accept",
        }
    );
    assert_eq!(
        queue.pause().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Completed,
            action: "pause",
        }
    );
    assert_eq!(
        queue.resume().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Completed,
            action: "resume",
        }
    );
    assert_eq!(
        queue.start().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Completed,
            action: "start",
        }
    );
    assert_eq!(queue.items().len(), 3);
    assert_eq!(queue.items()[0].conflict.hunk_id, 0);
}

#[test]
fn empty_trivial_queue_completes_on_start() {
    let mut queue = TrivialQueue::new(Vec::new());
    assert_eq!(queue.state(), QueueState::Idle);
    assert_eq!(queue.remaining(), 0);
    assert!(queue.current().is_none());
    queue.start().unwrap();
    assert_eq!(queue.state(), QueueState::Completed);
    assert_eq!(queue.cursor(), 0);
    assert_eq!(queue.remaining(), 0);
    assert!(queue.current().is_none());
    assert!(queue.items().is_empty());
    assert_eq!(
        queue.pause().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Completed,
            action: "pause",
        }
    );
    assert_eq!(
        queue.skip().unwrap_err(),
        QueueError::InvalidTransition {
            state: QueueState::Completed,
            action: "skip",
        }
    );
}
