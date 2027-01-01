//! 暂存引擎黄金测试：**真实 git 仓库实跑**（不 mock）。
//!
//! 每个用例的流程：
//! 1. `git init` 临时仓库（`core.autocrlf=false`）→ 提交基线（旧内容）→
//!    写入新内容 → `git diff` 得到真实 patch；
//! 2. 解析 patch，用「行标记」（上下文/新增/删除行的 `(old,new)` 行号）
//!    构造选区，覆盖部分行重叠、多 hunk、上下文行处理；
//! 3. 引擎构造最小 patch → stdin 喂 `git apply --cached`；
//! 4. 黄金断言：
//!    - `git diff --cached` 的变更行与选区**逐字一致**（内容、顺序、
//!      CRLF、无尾换行标记全部保留）；
//!    - 删除行在暂存 diff 中的旧行号与原 patch 相同；新增行的新行号
//!      与其在暂存后 index 内容中的位置一致；
//!    - `git show :<file>`（index blob）与手写期望内容逐字节一致；
//!    - `--reverse --cached` 取消暂存后 index 与暂存前完全一致。

use std::path::Path;
use std::process::Command;

use diff_core::patch::{parse_patch, FilePatch};
use diff_core::stage::{
    changed_lines, selection_for_line_marks, stage_selection, unstage_selection, FileSelection,
};
use diff_core::LineKind;

// ---------- 测试工具（真实 git CLI） ----------

fn run_git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf8")
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    run_git(dir.path(), &["init", "-q", "-b", "main"]);
    run_git(dir.path(), &["config", "user.email", "bosk-test@example.com"]);
    run_git(dir.path(), &["config", "user.name", "Bosk Test"]);
    // 与暂存引擎一致：测试仓库内强制关闭 autocrlf，字节级精确。
    run_git(dir.path(), &["config", "core.autocrlf", "false"]);
    dir
}

fn write_file(repo: &Path, rel: &str, content: &str) {
    let path = repo.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, content).expect("write");
}

fn commit_all(repo: &Path, msg: &str) {
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-q", "-m", msg]);
}

/// 当前（未暂存）diff。
fn diff_unstaged(repo: &Path) -> String {
    run_git(repo, &["-c", "core.autocrlf=false", "diff"])
}

/// 暂存区 diff。
fn diff_cached(repo: &Path) -> String {
    run_git(repo, &["-c", "core.autocrlf=false", "diff", "--cached"])
}

/// index blob 原始内容。
fn show_index_blob(repo: &Path, rel: &str) -> String {
    run_git(repo, &["show", &format!(":{rel}")])
}

/// index blob 的宽松读取：intent-to-add 占位条目上 `git show :path` 会报
/// "exists on disk, but not in the index"，此时按空 blob（占位语义）返回 ""。
fn show_index_blob_lenient(repo: &Path, rel: &str) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["show", &format!(":{rel}")])
        .output()
        .expect("spawn git");
    if out.status.success() {
        String::from_utf8(out.stdout).expect("utf8")
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("not in the index"),
            "unexpected git show failure: {stderr}"
        );
        String::new()
    }
}

fn split_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

/// 黄金断言主体（见模块文档）。
fn assert_staged_matches_selection(
    repo: &Path,
    rel: &str,
    selected: &[(Option<u32>, Option<u32>)],
    unstaged_patch: &str,
    expected_index: &str,
) {
    assert_staged_impl(repo, rel, selected, unstaged_patch, expected_index, true);
}

/// `expect_cached_restore == false` 时跳过「取消暂存后 cached diff 与暂存前
/// 一致」断言（intent-to-add 场景：reverse 之后 index 里的 ita 空占位变成
/// 普通空 blob 条目，`git diff --cached` 的呈现不同，但 blob 内容一致）。
fn assert_staged_impl(
    repo: &Path,
    rel: &str,
    selected: &[(Option<u32>, Option<u32>)],
    unstaged_patch: &str,
    expected_index: &str,
    expect_cached_restore: bool,
) {
    let files = parse_patch(unstaged_patch).expect("parse unstaged diff");
    let patch: &FilePatch = files
        .iter()
        .find(|f| f.target_path() == Some(rel))
        .unwrap_or_else(|| panic!("{rel} not in unstaged diff"));

    let pre_stage_index = show_index_blob_lenient(repo, rel);
    let cached_before = diff_cached(repo);

    // 选区标记 → 引擎选区 → 暂存。
    let sel: FileSelection = selection_for_line_marks(patch, selected);
    stage_selection(repo, patch, &sel).expect("stage_selection");

    // 黄金断言 1：git diff --cached 的变更行与选区逐字一致（类型+内容）。
    let cached = diff_cached(repo);
    let cached_files = parse_patch(&cached).expect("parse cached diff");
    let cached_patch = cached_files
        .iter()
        .find(|f| f.target_path() == Some(rel))
        .unwrap_or_else(|| panic!("{rel} not in cached diff after staging:\n{cached}"));
    let got_rows = changed_lines(cached_patch);
    let got: Vec<(LineKind, &str)> = got_rows
        .iter()
        .map(|(k, _, _, c)| (*k, *c))
        .collect();

    let selected_set: std::collections::HashSet<_> = selected.iter().copied().collect();
    let expected_all = changed_lines(patch);
    let expected: Vec<(LineKind, &str)> = expected_all
        .iter()
        .filter(|(_, old, new, _)| selected_set.contains(&(*old, *new)))
        .map(|(k, _, _, c)| (*k, *c))
        .collect();
    assert_eq!(
        got, expected,
        "git diff --cached changed lines must match the selection byte-for-byte"
    );

    // 黄金断言 2：行号语义。
    // 删除行：暂存 diff 的旧行号 == 原 patch 的旧行号（index 起点同 HEAD）。
    // 新增行：暂存 diff 的新行号 == 内容在 index 中的实际位置。
    let index_lines = split_lines(expected_index);
    let mut cursor = 0usize;
    for (row, (kind, old, new, content)) in got_rows.iter().enumerate() {
        let exp = expected_all
            .iter()
            .filter(|(_, eo, en, _)| selected_set.contains(&(*eo, *en)))
            .nth(row)
            .expect("same length checked above");
        match kind {
            LineKind::Deletion => {
                assert_eq!(*old, exp.1, "deletion old line number must match");
            }
            LineKind::Addition => {
                let pos = index_lines[cursor..]
                    .iter()
                    .position(|&l| l == *content)
                    .unwrap_or_else(|| panic!("staged content {content:?} not found in index"))
                    + cursor;
                assert_eq!(
                    *new,
                    Some(u32::try_from(pos + 1).expect("line count fits u32")),
                    "addition new line number must equal its index position"
                );
                cursor = pos + 1;
            }
            LineKind::Context => unreachable!("changed_lines never yields Context"),
        }
    }

    // 黄金断言 3：index blob 与手写期望逐字节一致。
    assert_eq!(
        show_index_blob(repo, rel),
        expected_index,
        "index blob must equal expected staged content"
    );

    // 黄金断言 4：取消暂存（--reverse --cached）后恢复。
    unstage_selection(repo, patch, &sel).expect("unstage_selection");
    assert_eq!(
        show_index_blob_lenient(repo, rel),
        pre_stage_index,
        "index blob restored after unstage"
    );
    if expect_cached_restore {
        assert_eq!(
            diff_cached(repo),
            cached_before,
            "cached diff restored after unstage"
        );
    }
}

// ---------- 用例 ----------

#[test]
fn stage_plain_additions_with_chinese_comments() {
    let repo = init_repo();
    let rel = "src/lib.rs";
    let old = "// 中文注释：基线模块\nfn main() {\n    println!(\"v1\");\n}\n\n// 结束\n";
    let new = "// 中文注释：基线模块\nfn main() {\n    println!(\"v2\");\n    // 新增注释：打印两遍\n    println!(\"v2 again\");\n}\n\n// 结束\n";
    write_file(repo.path(), rel, old);
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, new);
    let diff = diff_unstaged(repo.path());

    // 选中新文件第 4、5 行（新增注释 + println v2 again），
    // 不选第 3 行的 println 改动 → 部分行重叠场景。
    let selected = vec![(None, Some(4)), (None, Some(5))];
    let expected_index = "// 中文注释：基线模块\nfn main() {\n    println!(\"v1\");\n    // 新增注释：打印两遍\n    println!(\"v2 again\");\n}\n\n// 结束\n";
    assert_staged_matches_selection(repo.path(), rel, &selected, &diff, expected_index);
}

#[test]
fn stage_deletion_selection() {
    let repo = init_repo();
    let rel = "app.txt";
    let old = "alpha\nbeta\ngamma\ndelta\nepsilon\n";
    let new = "alpha\nGAMMA\ndelta\nepsilon\n"; // 删除 beta、gamma，新增 GAMMA
    write_file(repo.path(), rel, old);
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, new);
    let diff = diff_unstaged(repo.path());

    // 只选「-beta」及其前面的上下文；-gamma 未选 → 转上下文留在 index，
    // +GAMMA 未选 → 剔除。index 结果：beta 被删、gamma 保留旧值。
    let files = parse_patch(&diff).unwrap();
    let hunk0 = &files[0].hunks[0];
    let del_beta = hunk0
        .lines
        .iter()
        .position(|l| l.kind == LineKind::Deletion && l.content == "beta")
        .expect("beta deletion in hunk 0");
    let selected: Vec<(Option<u32>, Option<u32>)> = hunk0.lines[..=del_beta]
        .iter()
        .map(|l| (l.old_lineno, l.new_lineno))
        .collect();
    let expected_index = "alpha\ngamma\ndelta\nepsilon\n";
    assert_staged_matches_selection(repo.path(), rel, &selected, &diff, expected_index);
}

#[test]
fn stage_partial_hunk_with_dropped_deletion_between_changes() {
    // 对齐难题：同一 hunk 内「-e -f +E2 +F2」，只选 +F2：
    // -e/-f 转上下文保持 pre-image 连续，+E2 剔除。
    let repo = init_repo();
    let rel = "code.rs";
    let old = "fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\nfn e() {}\nfn f() {}\nfn g() {}\nfn h() {}\n";
    let new = "fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\nfn E2() {}\nfn F2() {}\nfn g() {}\nfn h() {}\n";
    write_file(repo.path(), rel, old);
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, new);
    let diff = diff_unstaged(repo.path());

    let files = parse_patch(&diff).unwrap();
    let hunk0 = &files[0].hunks[0];
    let f2_add: Vec<(Option<u32>, Option<u32>)> = hunk0
        .lines
        .iter()
        .filter(|l| l.kind == LineKind::Addition && l.content == "fn F2() {}")
        .map(|l| (l.old_lineno, l.new_lineno))
        .collect();
    assert_eq!(f2_add.len(), 1, "one F2 addition");
    let selected = vec![f2_add[0]];
    // 未选 -e/-f → 两行留在 index；+E2 未选 → 剔除；F2 插在 f 之后。
    let expected_index =
        "fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\nfn e() {}\nfn f() {}\nfn F2() {}\nfn g() {}\nfn h() {}\n";
    assert_staged_matches_selection(repo.path(), rel, &selected, &diff, expected_index);
}

#[test]
fn stage_multiple_hunks_partial() {
    let repo = init_repo();
    let rel = "multi.txt";
    let old = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n";
    let new = "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nNINE\n";
    write_file(repo.path(), rel, old);
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, new);
    let diff = diff_unstaged(repo.path());

    let files = parse_patch(&diff).unwrap();
    assert!(files[0].hunks.len() >= 2, "expect multiple hunks");
    // 只选第一个 hunk 的 one→ONE 改动（-one +ONE 都选）。
    let h0 = &files[0].hunks[0];
    let selected: Vec<(Option<u32>, Option<u32>)> = h0
        .lines
        .iter()
        .filter(|l| l.kind != LineKind::Context)
        .map(|l| (l.old_lineno, l.new_lineno))
        .collect();
    let expected_index = "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n";
    assert_staged_matches_selection(repo.path(), rel, &selected, &diff, expected_index);
}

#[test]
fn stage_crlf_file_partial() {
    let repo = init_repo();
    let rel = "crlf.txt";
    let old = "line1\r\nline2\r\nline3\r\n";
    let new = "line1\r\nLINE2-CRLF\r\nline3\r\n";
    write_file(repo.path(), rel, old);
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, new);
    let diff = diff_unstaged(repo.path());

    let files = parse_patch(&diff).unwrap();
    let marks: Vec<(Option<u32>, Option<u32>)> = files[0].hunks[0]
        .lines
        .iter()
        .filter(|l| l.kind != LineKind::Context)
        .map(|l| (l.old_lineno, l.new_lineno))
        .collect();
    assert_eq!(marks.len(), 2);
    let expected_index = "line1\r\nLINE2-CRLF\r\nline3\r\n";
    assert_staged_matches_selection(repo.path(), rel, &marks, &diff, expected_index);
}

#[test]
fn stage_no_trailing_newline_selection() {
    // 旧文件以无尾换行的 last 结尾；新增 tail-new 行并保持无尾换行。
    let repo = init_repo();
    let rel = "tail.txt";
    let old = "head\nmid\nlast";
    let new = "head\nmid\ntail-new\nlast";
    write_file(repo.path(), rel, old);
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, new);
    let diff = diff_unstaged(repo.path());

    let files = parse_patch(&diff).unwrap();
    let h0 = &files[0].hunks[0];
    // 只选 +tail-new；无尾换行的 last 是上下文（携带 \ No newline 标记）。
    let selected: Vec<(Option<u32>, Option<u32>)> = h0
        .lines
        .iter()
        .filter(|l| l.kind == LineKind::Addition && l.content == "tail-new")
        .map(|l| (l.old_lineno, l.new_lineno))
        .collect();
    assert_eq!(selected.len(), 1);
    let expected_index = "head\nmid\ntail-new\nlast";
    assert_staged_matches_selection(repo.path(), rel, &selected, &diff, expected_index);
}

#[test]
fn stage_long_line_selection() {
    let repo = init_repo();
    let rel = "long.txt";
    let long_old = format!("short\n{}\nend\n", "x".repeat(20_000));
    let long_new = format!("short\n{}\nend\n", "y".repeat(20_000));
    write_file(repo.path(), rel, &long_old);
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, &long_new);
    let diff = diff_unstaged(repo.path());

    let files = parse_patch(&diff).unwrap();
    let marks: Vec<(Option<u32>, Option<u32>)> = files[0].hunks[0]
        .lines
        .iter()
        .filter(|l| l.kind != LineKind::Context)
        .map(|l| (l.old_lineno, l.new_lineno))
        .collect();
    assert_eq!(marks.len(), 2, "one deletion + one addition");
    let expected_index = format!("short\n{}\nend\n", "y".repeat(20_000));
    assert_staged_matches_selection(repo.path(), rel, &marks, &diff, &expected_index);
}

#[test]
fn stage_untracked_new_file_via_intent_to_add() {
    // 新文件以 `git add -N`（intent-to-add）出现在 git diff 中，
    // `git apply --cached` 应能为其创建 blob；只暂存第一行。
    let repo = init_repo();
    let rel = "fresh.txt";
    write_file(repo.path(), rel, "第一行\n第二行\n");
    run_git(repo.path(), &["add", "-N", rel]);
    let diff = diff_unstaged(repo.path());

    let files = parse_patch(&diff).unwrap();
    assert!(files[0].is_new_file);
    let selected = vec![(None, Some(1))];
    let expected_index = "第一行\n";
    // ita 场景不强制比对取消暂存后的 cached diff 文本（见 assert_staged_impl 注释），
    // 但 index blob 恢复断言仍然生效（恢复为空占位 blob）。
    assert_staged_impl(repo.path(), rel, &selected, &diff, expected_index, false);
}

#[test]
fn stage_selection_across_two_files_is_isolated() {
    // 两个文件各改一行；分别暂存，互不影响。
    let repo = init_repo();
    let a = "a.txt";
    let b = "b.txt";
    write_file(repo.path(), a, "a1\na2\na3\n");
    write_file(repo.path(), b, "b1\nb2\nb3\n");
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), a, "A1\na2\na3\n");
    write_file(repo.path(), b, "b1\nB2\nb3\n");
    let diff = diff_unstaged(repo.path());

    let files = parse_patch(&diff).unwrap();
    assert_eq!(files.len(), 2);
    let patch_a = files.iter().find(|f| f.target_path() == Some(a)).unwrap();
    let patch_b = files.iter().find(|f| f.target_path() == Some(b)).unwrap();

    let marks_of = |p: &FilePatch| -> Vec<(Option<u32>, Option<u32>)> {
        p.hunks[0]
            .lines
            .iter()
            .filter(|l| l.kind != LineKind::Context)
            .map(|l| (l.old_lineno, l.new_lineno))
            .collect()
    };

    stage_selection(repo.path(), patch_a, &selection_for_line_marks(patch_a, &marks_of(patch_a)))
        .expect("stage a");
    let cached = parse_patch(&diff_cached(repo.path())).unwrap();
    assert_eq!(cached.len(), 1, "only a.txt staged");
    assert_eq!(show_index_blob(repo.path(), a), "A1\na2\na3\n");
    assert_eq!(show_index_blob(repo.path(), b), "b1\nb2\nb3\n");

    stage_selection(repo.path(), patch_b, &selection_for_line_marks(patch_b, &marks_of(patch_b)))
        .expect("stage b");
    assert_eq!(show_index_blob(repo.path(), b), "b1\nB2\nb3\n");
}

#[test]
fn empty_selection_is_noop() {
    let repo = init_repo();
    let rel = "noop.txt";
    write_file(repo.path(), rel, "keep\nchange-me\n");
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, "keep\nCHANGED\n");
    let diff = diff_unstaged(repo.path());
    let files = parse_patch(&diff).unwrap();
    // 只标上下文行（无任何变更行）→ no-op。
    let ctx: Vec<(Option<u32>, Option<u32>)> = files[0].hunks[0]
        .lines
        .iter()
        .filter(|l| l.kind == LineKind::Context)
        .map(|l| (l.old_lineno, l.new_lineno))
        .collect();
    let sel = selection_for_line_marks(&files[0], &ctx);
    stage_selection(repo.path(), &files[0], &sel).expect("no-op stage");
    assert_eq!(diff_cached(repo.path()).trim(), "", "nothing staged");
}
