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
    changed_lines, selection_for_line_marks, stage, stage_selection, unstage, unstage_selection,
    FileSelection, StageError, StageOutcome, StageRequest, StageSelection,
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

fn write_bytes(repo: &Path, rel: &str, content: &[u8]) {
    let path = repo.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, content).expect("write bytes");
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

/// 真实 git 子进程（带 stdin），用于 hash-object 等黄金断言。
fn run_git_stdin(repo: &Path, args: &[&str], input: &[u8]) -> String {
    use std::io::Write as _;
    use std::process::Stdio;

    let mut child = Command::new("git")
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input).expect("write git stdin");
    }
    let output = child.wait_with_output().expect("wait git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("git stdout utf8")
}

fn hash_blob(repo: &Path, content: &str) -> String {
    run_git_stdin(
        repo,
        &["hash-object", "-t", "blob", "--stdin"],
        content.as_bytes(),
    )
    .trim()
    .to_string()
}

fn ls_files(repo: &Path) -> String {
    run_git(repo, &["-c", "core.quotepath=false", "ls-files", "-s"])
}

fn expected_ls_files(repo: &Path, entries: &[(&str, u32, &str)]) -> String {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let mut out = String::new();
    for (path, mode, content) in sorted {
        let sha = hash_blob(repo, content);
        out.push_str(&format!("{mode:o} {sha} 0\t{path}\n"));
    }
    out
}

fn assert_ls_files(repo: &Path, entries: &[(&str, u32, &str)]) {
    assert_eq!(
        ls_files(repo),
        expected_ls_files(repo, entries),
        "git ls-files -s mismatch"
    );
}

/// 暂存区 diff（强制开启重命名检测；用于所有新增黄金断言）。
fn cached_diff_renames(repo: &Path) -> String {
    run_git(
        repo,
        &["-c", "core.autocrlf=false", "diff", "--cached", "-M"],
    )
}

/// 黄金比较用归一化：去掉 `index <hash>..<hash>`（哈希缩写/对象格式随
/// git 配置变化）与 hunk 头 `@@` 之后 git 自动附加的 section 文本（随 git
/// 版本变化）；保留所有路径、模式、变更行内容、行尾 CRLF、无尾换行标记与
/// `@@` 起止行号/计数。
fn normalize_cached_diff(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.split('\n') {
        if line.starts_with("index ") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("@@ ")
            && let Some(position) = rest.find(" @@")
        {
            lines.push(&line[..3 + position + 3]);
            continue;
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn cached_diff_normalized(repo: &Path) -> String {
    normalize_cached_diff(&cached_diff_renames(repo))
}

/// 新 API 的黄金 roundtrip：阶段前捕获状态 → stage → 精确比对
/// `git diff --cached` 与 `git ls-files -s` → unstage → 恢复原状态。
fn stage_request_roundtrip(
    repo: &Path,
    request: &StageRequest<'_>,
    expected_cached: &str,
    expected_index: &[(&str, u32, &str)],
) {
    let before_cached = cached_diff_renames(repo);
    let before_ls = ls_files(repo);

    let outcome = stage(repo, request).expect("stage request");
    assert!(
        matches!(outcome, StageOutcome::Applied { .. }),
        "expected Applied, got {outcome:?}"
    );
    assert_eq!(
        cached_diff_normalized(repo),
        expected_cached,
        "git diff --cached mismatch after stage"
    );
    assert_ls_files(repo, expected_index);

    let outcome = unstage(repo, request).expect("unstage request");
    assert!(
        matches!(outcome, StageOutcome::Applied { .. }),
        "expected Applied, got {outcome:?}"
    );
    assert_eq!(
        cached_diff_renames(repo),
        before_cached,
        "git diff --cached not restored after unstage"
    );
    assert_eq!(
        ls_files(repo),
        before_ls,
        "git ls-files -s not restored after unstage"
    );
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

// ---------- Phase 2 暂存引擎补齐：hunk / 行 / 文件级边界黄金用例 ----------

#[test]
fn stage_whole_hunks_selection_and_unstage() {
    let repo = init_repo();
    let rel = "multi.txt";
    let old: String = (1..=12).map(|i| format!("line {i}\n")).collect();
    let new: String = (1..=12)
        .map(|i| match i {
            2 => "LINE 2 CHANGED\n".to_string(),
            12 => "LINE 12 CHANGED\n".to_string(),
            _ => format!("line {i}\n"),
        })
        .collect();
    write_file(repo.path(), rel, &old);
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, &new);

    let diff = diff_unstaged(repo.path());
    let files = parse_patch(&diff).unwrap();
    let patch = &files[0];
    assert_eq!(patch.hunks.len(), 2, "expected two hunks:\n{diff}");

    let first_index = "line 1\nLINE 2 CHANGED\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9\nline 10\nline 11\nline 12\n";
    let first_cached = concat!(
        "diff --git a/multi.txt b/multi.txt\n",
        "--- a/multi.txt\n",
        "+++ b/multi.txt\n",
        "@@ -1,5 +1,5 @@\n",
        " line 1\n",
        "-line 2\n",
        "+LINE 2 CHANGED\n",
        " line 3\n",
        " line 4\n",
        " line 5\n",
    );
    stage_request_roundtrip(
        repo.path(),
        &StageRequest::hunks(patch, [0]),
        first_cached,
        &[(rel, 0o100644, first_index)],
    );

    let all_cached = concat!(
        "diff --git a/multi.txt b/multi.txt\n",
        "--- a/multi.txt\n",
        "+++ b/multi.txt\n",
        "@@ -1,5 +1,5 @@\n",
        " line 1\n",
        "-line 2\n",
        "+LINE 2 CHANGED\n",
        " line 3\n",
        " line 4\n",
        " line 5\n",
        "@@ -9,4 +9,4 @@\n",
        " line 9\n",
        " line 10\n",
        " line 11\n",
        "-line 12\n",
        "+LINE 12 CHANGED\n",
    );
    stage_request_roundtrip(
        repo.path(),
        &StageRequest::hunks(patch, [1, 0, 1]),
        all_cached,
        &[(rel, 0o100644, new.as_str())],
    );
}

#[test]
fn stage_lines_across_adjacent_hunks() {
    let repo = init_repo();
    let rel = "adjacent.txt";
    let old: String = (1..=14).map(|i| format!("row {i}\n")).collect();
    let mut new_lines = Vec::new();
    for i in 1..=14 {
        if i == 2 {
            new_lines.push("ROW 2".to_string());
        } else {
            new_lines.push(format!("row {i}"));
        }
        if i == 10 {
            new_lines.push("INSERTED AFTER 10".to_string());
        }
    }
    let new: String = new_lines.iter().map(|line| format!("{line}\n")).collect();
    write_file(repo.path(), rel, &old);
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, &new);

    let diff = diff_unstaged(repo.path());
    let files = parse_patch(&diff).unwrap();
    let patch = &files[0];
    assert_eq!(patch.hunks.len(), 2, "expected adjacent hunks:\n{diff}");

    // hunk 0 选中一次完整替换；hunk 1 只选中新增行（部分重叠）。
    let mut marks = Vec::new();
    for (hunk_index, hunk) in patch.hunks.iter().enumerate() {
        for line in &hunk.lines {
            let selected = match hunk_index {
                0 => line.kind != LineKind::Context,
                1 => {
                    line.kind == LineKind::Addition
                        && line.content == "INSERTED AFTER 10"
                }
                _ => false,
            };
            if selected {
                marks.push((line.old_lineno, line.new_lineno));
            }
        }
    }
    let selection = selection_for_line_marks(patch, &marks);

    let mut expected_lines = Vec::new();
    for i in 1..=14 {
        if i == 2 {
            expected_lines.push("ROW 2".to_string());
        } else {
            expected_lines.push(format!("row {i}"));
        }
        if i == 10 {
            expected_lines.push("INSERTED AFTER 10".to_string());
        }
    }
    let expected_index: String = expected_lines
        .iter()
        .map(|line| format!("{line}\n"))
        .collect();
    let expected_cached = concat!(
        "diff --git a/adjacent.txt b/adjacent.txt\n",
        "--- a/adjacent.txt\n",
        "+++ b/adjacent.txt\n",
        "@@ -1,5 +1,5 @@\n",
        " row 1\n",
        "-row 2\n",
        "+ROW 2\n",
        " row 3\n",
        " row 4\n",
        " row 5\n",
        "@@ -8,6 +8,7 @@\n",
        " row 8\n",
        " row 9\n",
        " row 10\n",
        "+INSERTED AFTER 10\n",
        " row 11\n",
        " row 12\n",
        " row 13\n",
    );
    stage_request_roundtrip(
        repo.path(),
        &StageRequest::lines(patch, selection),
        expected_cached,
        &[(rel, 0o100644, expected_index.as_str())],
    );
}

#[test]
fn stage_partial_replacement_only_addition_then_only_deletion() {
    let repo = init_repo();
    let rel = "replace.txt";
    write_file(repo.path(), rel, "alpha\nbeta\ngamma\n");
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, "alpha\nBETA\ngamma\n");

    let diff = diff_unstaged(repo.path());
    let files = parse_patch(&diff).unwrap();
    let patch = &files[0];
    let addition_marks: Vec<(Option<u32>, Option<u32>)> = patch.hunks[0]
        .lines
        .iter()
        .filter(|line| line.kind == LineKind::Addition && line.content == "BETA")
        .map(|line| (line.old_lineno, line.new_lineno))
        .collect();
    let deletion_marks: Vec<(Option<u32>, Option<u32>)> = patch.hunks[0]
        .lines
        .iter()
        .filter(|line| line.kind == LineKind::Deletion && line.content == "beta")
        .map(|line| (line.old_lineno, line.new_lineno))
        .collect();
    assert_eq!(addition_marks.len(), 1);
    assert_eq!(deletion_marks.len(), 1);

    // 只选新增行：旧行保留，新行插在其后。
    stage_request_roundtrip(
        repo.path(),
        &StageRequest::lines(patch, selection_for_line_marks(patch, &addition_marks)),
        concat!(
            "diff --git a/replace.txt b/replace.txt\n",
            "--- a/replace.txt\n",
            "+++ b/replace.txt\n",
            "@@ -1,3 +1,4 @@\n",
            " alpha\n",
            " beta\n",
            "+BETA\n",
            " gamma\n",
        ),
        &[(rel, 0o100644, "alpha\nbeta\nBETA\ngamma\n")],
    );

    // 只选删除行：旧行移除，新行不加入。
    stage_request_roundtrip(
        repo.path(),
        &StageRequest::lines(patch, selection_for_line_marks(patch, &deletion_marks)),
        concat!(
            "diff --git a/replace.txt b/replace.txt\n",
            "--- a/replace.txt\n",
            "+++ b/replace.txt\n",
            "@@ -1,3 +1,2 @@\n",
            " alpha\n",
            "-beta\n",
            " gamma\n",
        ),
        &[(rel, 0o100644, "alpha\ngamma\n")],
    );
}

#[test]
fn stage_no_newline_replace_delete_and_impossible_insert() {
    let repo = init_repo();
    let rel = "tiny.txt";
    write_file(repo.path(), rel, "head\nlast");
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, "head\nLAST");

    let diff = diff_unstaged(repo.path());
    let files = parse_patch(&diff).unwrap();
    let patch = &files[0];
    let changed_marks: Vec<(Option<u32>, Option<u32>)> = patch.hunks[0]
        .lines
        .iter()
        .filter(|line| line.kind != LineKind::Context)
        .map(|line| (line.old_lineno, line.new_lineno))
        .collect();
    assert_eq!(changed_marks.len(), 2);

    stage_request_roundtrip(
        repo.path(),
        &StageRequest::lines(patch, selection_for_line_marks(patch, &changed_marks)),
        concat!(
            "diff --git a/tiny.txt b/tiny.txt\n",
            "--- a/tiny.txt\n",
            "+++ b/tiny.txt\n",
            "@@ -1,2 +1,2 @@\n",
            " head\n",
            "-last\n",
            "\\ No newline at end of file\n",
            "+LAST\n",
            "\\ No newline at end of file\n",
        ),
        &[(rel, 0o100644, "head\nLAST")],
    );

    let deletion_marks: Vec<(Option<u32>, Option<u32>)> = patch.hunks[0]
        .lines
        .iter()
        .filter(|line| line.kind == LineKind::Deletion)
        .map(|line| (line.old_lineno, line.new_lineno))
        .collect();
    stage_request_roundtrip(
        repo.path(),
        &StageRequest::lines(patch, selection_for_line_marks(patch, &deletion_marks)),
        concat!(
            "diff --git a/tiny.txt b/tiny.txt\n",
            "--- a/tiny.txt\n",
            "+++ b/tiny.txt\n",
            "@@ -1,2 +1 @@\n",
            " head\n",
            "-last\n",
            "\\ No newline at end of file\n",
        ),
        &[(rel, 0o100644, "head\n")],
    );

    let addition_marks: Vec<(Option<u32>, Option<u32>)> = patch.hunks[0]
        .lines
        .iter()
        .filter(|line| line.kind == LineKind::Addition)
        .map(|line| (line.old_lineno, line.new_lineno))
        .collect();
    let before_ls = ls_files(repo.path());
    let before_cached = cached_diff_renames(repo.path());
    let err = stage(
        repo.path(),
        &StageRequest::lines(patch, selection_for_line_marks(patch, &addition_marks)),
    )
    .expect_err("inserting after a no-newline final line must be rejected");
    assert!(matches!(err, StageError::Build(_)), "unexpected error: {err:?}");
    assert_eq!(ls_files(repo.path()), before_ls);
    assert_eq!(cached_diff_renames(repo.path()), before_cached);
}

#[test]
fn stage_crlf_insert_preserves_line_endings() {
    let repo = init_repo();
    let rel = "crlf-insert.txt";
    write_file(repo.path(), rel, "a\r\nb\r\nc\r\nd\r\n");
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, "a\r\nb\r\nB2\r\nc\r\nd\r\n");

    let diff = diff_unstaged(repo.path());
    let files = parse_patch(&diff).unwrap();
    let patch = &files[0];
    let addition_marks: Vec<(Option<u32>, Option<u32>)> = patch.hunks[0]
        .lines
        .iter()
        .filter(|line| line.kind == LineKind::Addition && line.content == "B2\r")
        .map(|line| (line.old_lineno, line.new_lineno))
        .collect();
    assert_eq!(addition_marks.len(), 1);
    stage_request_roundtrip(
        repo.path(),
        &StageRequest::lines(patch, selection_for_line_marks(patch, &addition_marks)),
        concat!(
            "diff --git a/crlf-insert.txt b/crlf-insert.txt\n",
            "--- a/crlf-insert.txt\n",
            "+++ b/crlf-insert.txt\n",
            "@@ -1,4 +1,5 @@\n",
            " a\r\n",
            " b\r\n",
            "+B2\r\n",
            " c\r\n",
            " d\r\n",
        ),
        &[(rel, 0o100644, "a\r\nb\r\nB2\r\nc\r\nd\r\n")],
    );
}

#[test]
fn stage_empty_file_partial_and_to_empty_content() {
    // 空文件 → 非空：只选第 1、3 行，index 中只出现被选的两行。
    let repo = init_repo();
    let rel = "from-empty.txt";
    write_file(repo.path(), rel, "");
    commit_all(repo.path(), "baseline empty");
    write_file(repo.path(), rel, "first\nsecond\nthird\n");

    let diff = diff_unstaged(repo.path());
    let files = parse_patch(&diff).unwrap();
    let patch = &files[0];
    let marks: Vec<(Option<u32>, Option<u32>)> = patch.hunks[0]
        .lines
        .iter()
        .filter(|line| {
            line.kind == LineKind::Addition
                && (line.content == "first" || line.content == "third")
        })
        .map(|line| (line.old_lineno, line.new_lineno))
        .collect();
    assert_eq!(marks.len(), 2);
    stage_request_roundtrip(
        repo.path(),
        &StageRequest::lines(patch, selection_for_line_marks(patch, &marks)),
        concat!(
            "diff --git a/from-empty.txt b/from-empty.txt\n",
            "--- a/from-empty.txt\n",
            "+++ b/from-empty.txt\n",
            "@@ -0,0 +1,2 @@\n",
            "+first\n",
            "+third\n",
        ),
        &[(rel, 0o100644, "first\nthird\n")],
    );

    // 非空 → 空内容（文件仍存在）：暂存整个 hunk 后 index blob 为空。
    let repo2 = init_repo();
    let rel2 = "to-empty.txt";
    write_file(repo2.path(), rel2, "one\ntwo\n");
    commit_all(repo2.path(), "baseline non-empty");
    write_file(repo2.path(), rel2, "");
    let diff2 = diff_unstaged(repo2.path());
    let files2 = parse_patch(&diff2).unwrap();
    let patch2 = &files2[0];
    assert!(!patch2.is_deleted, "emptying a file must not delete its index entry");
    stage_request_roundtrip(
        repo2.path(),
        &StageRequest::whole_file(patch2),
        concat!(
            "diff --git a/to-empty.txt b/to-empty.txt\n",
            "--- a/to-empty.txt\n",
            "+++ b/to-empty.txt\n",
            "@@ -1,2 +0,0 @@\n",
            "-one\n",
            "-two\n",
        ),
        &[(rel2, 0o100644, "")],
    );
}

#[test]
fn stage_new_empty_file_whole_file_metadata() {
    let repo = init_repo();
    let anchor = "anchor.txt";
    write_file(repo.path(), anchor, "anchor\n");
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), "new-empty.txt", "");
    run_git(repo.path(), &["add", "new-empty.txt"]);

    let patch_text = cached_diff_renames(repo.path());
    let files = parse_patch(&patch_text).unwrap();
    assert_eq!(files.len(), 1);
    let patch = &files[0];
    assert!(patch.is_new_file && patch.hunks.is_empty());
    assert!(patch.is_metadata_only());
    let expected_cached = concat!(
        "diff --git a/new-empty.txt b/new-empty.txt\n",
        "new file mode 100644\n",
    );
    assert_eq!(normalize_cached_diff(&patch_text), expected_cached);

    let request = StageRequest::whole_file(patch);
    let outcome = unstage(repo.path(), &request).expect("unstage new empty file");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(anchor, 0o100644, "anchor\n")]);

    let outcome = stage(repo.path(), &request).expect("stage new empty file");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_normalized(repo.path()), expected_cached);
    assert_ls_files(
        repo.path(),
        &[
            ("new-empty.txt", 0o100644, ""),
            (anchor, 0o100644, "anchor\n"),
        ],
    );

    unstage(repo.path(), &request).expect("unstage new empty file again");
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(anchor, 0o100644, "anchor\n")]);
}

#[test]
fn stage_deleted_empty_file_whole_file_metadata() {
    let repo = init_repo();
    let anchor = "anchor.txt";
    let rel = "gone-empty.txt";
    write_file(repo.path(), anchor, "anchor\n");
    write_file(repo.path(), rel, "");
    commit_all(repo.path(), "baseline");
    std::fs::remove_file(repo.path().join(rel)).expect("remove empty file");

    let diff = diff_unstaged(repo.path());
    let files = parse_patch(&diff).unwrap();
    assert_eq!(files.len(), 1);
    let patch = &files[0];
    assert!(patch.is_deleted && patch.hunks.is_empty());
    assert!(patch.is_metadata_only());
    let expected_cached = concat!(
        "diff --git a/gone-empty.txt b/gone-empty.txt\n",
        "deleted file mode 100644\n",
    );
    assert_eq!(normalize_cached_diff(&diff), expected_cached);

    stage_request_roundtrip(
        repo.path(),
        &StageRequest::whole_file(patch),
        expected_cached,
        &[(anchor, 0o100644, "anchor\n")],
    );
}

#[test]
fn stage_new_file_whole_file_content_roundtrip() {
    let repo = init_repo();
    let anchor = "anchor.txt";
    let rel = "fresh.txt";
    let content = "第一行\n第二行\n";
    write_file(repo.path(), anchor, "anchor\n");
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, content);
    run_git(repo.path(), &["add", rel]);

    let patch_text = cached_diff_renames(repo.path());
    let files = parse_patch(&patch_text).unwrap();
    assert_eq!(files.len(), 1);
    let patch = &files[0];
    assert!(patch.is_new_file);
    assert_eq!(patch.new_file_mode, Some(0o100644));
    let expected_cached = concat!(
        "diff --git a/fresh.txt b/fresh.txt\n",
        "new file mode 100644\n",
        "--- /dev/null\n",
        "+++ b/fresh.txt\n",
        "@@ -0,0 +1,2 @@\n",
        "+第一行\n",
        "+第二行\n",
    );
    assert_eq!(normalize_cached_diff(&patch_text), expected_cached);

    let request = StageRequest::whole_file(patch);
    let outcome = unstage(repo.path(), &request).expect("unstage new file");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(anchor, 0o100644, "anchor\n")]);

    let outcome = stage(repo.path(), &request).expect("stage new file");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_normalized(repo.path()), expected_cached);
    assert_ls_files(
        repo.path(),
        &[
            (anchor, 0o100644, "anchor\n"),
            (rel, 0o100644, content),
        ],
    );

    unstage(repo.path(), &request).expect("unstage new file again");
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(anchor, 0o100644, "anchor\n")]);
}

#[test]
fn stage_deleted_file_whole_and_partial() {
    let repo = init_repo();
    let rel = "delete-me.txt";
    let original = "one\ntwo\nthree\nfour\nfive\n";
    write_file(repo.path(), rel, original);
    commit_all(repo.path(), "baseline");
    std::fs::remove_file(repo.path().join(rel)).expect("remove tracked file");

    let diff = diff_unstaged(repo.path());
    let files = parse_patch(&diff).unwrap();
    let patch = &files[0];
    assert!(patch.is_deleted);
    assert_eq!(patch.old_path.as_deref(), Some(rel));
    assert_eq!(patch.new_path, None);
    assert_eq!(patch.old_mode, Some(0o100644));

    // 整文件删除：index entry 移除。
    stage_request_roundtrip(
        repo.path(),
        &StageRequest::whole_file(patch),
        concat!(
            "diff --git a/delete-me.txt b/delete-me.txt\n",
            "deleted file mode 100644\n",
            "--- a/delete-me.txt\n",
            "+++ /dev/null\n",
            "@@ -1,5 +0,0 @@\n",
            "-one\n",
            "-two\n",
            "-three\n",
            "-four\n",
            "-five\n",
        ),
        &[],
    );

    // 只删两行：不误删整个 index entry，文件降级为普通修改。
    let marks: Vec<(Option<u32>, Option<u32>)> = patch.hunks[0]
        .lines
        .iter()
        .filter(|line| {
            line.kind == LineKind::Deletion
                && (line.content == "two" || line.content == "three")
        })
        .map(|line| (line.old_lineno, line.new_lineno))
        .collect();
    assert_eq!(marks.len(), 2);
    stage_request_roundtrip(
        repo.path(),
        &StageRequest::lines(patch, selection_for_line_marks(patch, &marks)),
        concat!(
            "diff --git a/delete-me.txt b/delete-me.txt\n",
            "--- a/delete-me.txt\n",
            "+++ b/delete-me.txt\n",
            "@@ -1,5 +1,3 @@\n",
            " one\n",
            "-two\n",
            "-three\n",
            " four\n",
            " five\n",
        ),
        &[(rel, 0o100644, "one\nfour\nfive\n")],
    );
}

#[test]
fn stage_rename_only_whole_file_roundtrip() {
    let repo = init_repo();
    let old_path = "old-name.txt";
    let new_path = "new-name.txt";
    let content = "alpha\nbeta\ngamma\ndelta\nepsilon\n";
    write_file(repo.path(), old_path, content);
    commit_all(repo.path(), "baseline");
    std::fs::rename(repo.path().join(old_path), repo.path().join(new_path))
        .expect("rename worktree file");
    // 先把 rename 放进 index，生成真实 git diff --cached 补丁；随后由引擎
    // 先反向取消暂存、再正向暂存，得到不含 intent-to-add 占位干扰的干净闭环。
    run_git(repo.path(), &["add", "-A"]);

    let patch_text = cached_diff_renames(repo.path());
    let files = parse_patch(&patch_text).unwrap();
    assert_eq!(files.len(), 1);
    let patch = &files[0];
    assert!(patch.is_rename);
    assert_eq!(patch.old_path.as_deref(), Some(old_path));
    assert_eq!(patch.new_path.as_deref(), Some(new_path));
    assert_eq!(patch.similarity, Some(100));
    assert!(patch.hunks.is_empty());
    let expected_cached = concat!(
        "diff --git a/old-name.txt b/new-name.txt\n",
        "similarity index 100%\n",
        "rename from old-name.txt\n",
        "rename to new-name.txt\n",
    );
    assert_eq!(normalize_cached_diff(&patch_text), expected_cached);
    assert_ls_files(repo.path(), &[(new_path, 0o100644, content)]);

    let request = StageRequest::whole_file(patch);
    let outcome = unstage(repo.path(), &request).expect("unstage rename");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(old_path, 0o100644, content)]);

    let outcome = stage(repo.path(), &request).expect("stage rename");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_normalized(repo.path()), expected_cached);
    assert_ls_files(repo.path(), &[(new_path, 0o100644, content)]);

    unstage(repo.path(), &request).expect("unstage rename again");
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(old_path, 0o100644, content)]);
}

#[test]
fn stage_rename_with_modification_partial_and_whole() {
    let repo = init_repo();
    let old_path = "old-mod.txt";
    let new_path = "new-mod.txt";
    let old: String = (1..=12).map(|i| format!("line {i}\n")).collect();
    let new: String = (1..=12)
        .map(|i| match i {
            6 => "LINE SIX CHANGED\n".to_string(),
            10 => "LINE TEN CHANGED\n".to_string(),
            _ => format!("line {i}\n"),
        })
        .collect();
    write_file(repo.path(), old_path, &old);
    commit_all(repo.path(), "baseline");
    std::fs::rename(repo.path().join(old_path), repo.path().join(new_path))
        .expect("rename worktree file");
    write_file(repo.path(), new_path, &new);
    run_git(repo.path(), &["add", "-A"]);

    let patch_text = cached_diff_renames(repo.path());
    let files = parse_patch(&patch_text).unwrap();
    assert_eq!(files.len(), 1);
    let patch = &files[0];
    assert!(patch.is_rename);
    assert_eq!(patch.old_path.as_deref(), Some(old_path));
    assert_eq!(patch.new_path.as_deref(), Some(new_path));
    assert!(!patch.hunks.is_empty());
    assert_ls_files(repo.path(), &[(new_path, 0o100644, new.as_str())]);

    // 从已暂存状态反向取消整个 rename+modify。
    let whole_request = StageRequest::whole_file(patch);
    let outcome = unstage(repo.path(), &whole_request).expect("unstage rename+modify");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(old_path, 0o100644, old.as_str())]);

    // 只选第一处替换（line 6），rename 元数据随内容一起落到新路径。
    let marks: Vec<(Option<u32>, Option<u32>)> = patch
        .hunks
        .iter()
        .flat_map(|hunk| hunk.lines.iter())
        .filter(|line| {
            line.kind != LineKind::Context
                && (line.content == "line 6" || line.content == "LINE SIX CHANGED")
        })
        .map(|line| (line.old_lineno, line.new_lineno))
        .collect();
    assert_eq!(marks.len(), 2);
    let partial_request =
        StageRequest::lines(patch, selection_for_line_marks(patch, &marks));
    let outcome = stage(repo.path(), &partial_request).expect("stage partial rename");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));

    let partial_index: String = (1..=12)
        .map(|i| {
            if i == 6 {
                "LINE SIX CHANGED\n".to_string()
            } else {
                format!("line {i}\n")
            }
        })
        .collect();
    assert_ls_files(repo.path(), &[(new_path, 0o100644, partial_index.as_str())]);
    let partial_cached_text = cached_diff_renames(repo.path());
    let partial_cached_files = parse_patch(&partial_cached_text).unwrap();
    assert_eq!(partial_cached_files.len(), 1);
    let partial_cached = &partial_cached_files[0];
    assert!(partial_cached.is_rename);
    assert_eq!(partial_cached.old_path.as_deref(), Some(old_path));
    assert_eq!(partial_cached.new_path.as_deref(), Some(new_path));
    let got_changed: Vec<(LineKind, &str)> = changed_lines(partial_cached)
        .into_iter()
        .map(|(kind, _, _, content)| (kind, content))
        .collect();
    assert_eq!(
        got_changed,
        vec![
            (LineKind::Deletion, "line 6"),
            (LineKind::Addition, "LINE SIX CHANGED"),
        ],
        "partial rename diff must contain only selected change:\n{partial_cached_text}"
    );
    assert_eq!(
        normalize_cached_diff(&partial_cached_text),
        concat!(
            "diff --git a/old-mod.txt b/new-mod.txt\n",
            "similarity index 82%\n",
            "rename from old-mod.txt\n",
            "rename to new-mod.txt\n",
            "--- a/old-mod.txt\n",
            "+++ b/new-mod.txt\n",
            "@@ -3,7 +3,7 @@\n",
            " line 3\n",
            " line 4\n",
            " line 5\n",
            "-line 6\n",
            "+LINE SIX CHANGED\n",
            " line 7\n",
            " line 8\n",
            " line 9\n",
        ),
        "partial rename cached diff mismatch:\n{partial_cached_text}"
    );
    assert!(
        partial_cached_text.contains("rename from old-mod.txt\nrename to new-mod.txt\n"),
        "cached diff must retain rename metadata:\n{partial_cached_text}"
    );

    // 取消部分暂存：恢复旧路径与基线内容。
    let outcome = unstage(repo.path(), &partial_request).expect("unstage partial rename");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(old_path, 0o100644, old.as_str())]);

    // 再正向暂存整个 rename+modify：与原始 git diff --cached 归一化结果一致。
    let outcome = stage(repo.path(), &whole_request).expect("stage whole rename+modify");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(
        cached_diff_normalized(repo.path()),
        normalize_cached_diff(&patch_text)
    );
    assert_ls_files(repo.path(), &[(new_path, 0o100644, new.as_str())]);
    unstage(repo.path(), &whole_request).expect("unstage whole rename+modify again");
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(old_path, 0o100644, old.as_str())]);
}

#[test]
fn stage_mode_change_only_whole_file_roundtrip() {
    let repo = init_repo();
    let rel = "script.sh";
    let content = "echo hi\n";
    write_file(repo.path(), rel, content);
    commit_all(repo.path(), "baseline");
    run_git(repo.path(), &["update-index", "--chmod=+x", rel]);

    let patch_text = cached_diff_renames(repo.path());
    let files = parse_patch(&patch_text).unwrap();
    assert_eq!(files.len(), 1);
    let patch = &files[0];
    assert!(patch.has_mode_change());
    assert_eq!(patch.old_mode, Some(0o100644));
    assert_eq!(patch.new_mode, Some(0o100755));
    assert!(patch.hunks.is_empty() && patch.is_metadata_only());
    let expected_cached = concat!(
        "diff --git a/script.sh b/script.sh\n",
        "old mode 100644\n",
        "new mode 100755\n",
    );
    assert_eq!(normalize_cached_diff(&patch_text), expected_cached);

    let request = StageRequest::whole_file(patch);
    let outcome = unstage(repo.path(), &request).expect("unstage mode change");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(rel, 0o100644, content)]);

    let outcome = stage(repo.path(), &request).expect("stage mode change");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_normalized(repo.path()), expected_cached);
    assert_ls_files(repo.path(), &[(rel, 0o100755, content)]);

    unstage(repo.path(), &request).expect("unstage mode change again");
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(rel, 0o100644, content)]);
}

#[test]
fn stage_mode_change_with_content_whole_file() {
    let repo = init_repo();
    let rel = "script.sh";
    write_file(repo.path(), rel, "a\nb\n");
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, "a\nB\n");
    run_git(repo.path(), &["add", rel]);
    run_git(repo.path(), &["update-index", "--chmod=+x", rel]);

    let patch_text = cached_diff_renames(repo.path());
    let files = parse_patch(&patch_text).unwrap();
    let patch = &files[0];
    assert!(patch.has_mode_change());
    let expected_cached = concat!(
        "diff --git a/script.sh b/script.sh\n",
        "old mode 100644\n",
        "new mode 100755\n",
        "--- a/script.sh\n",
        "+++ b/script.sh\n",
        "@@ -1,2 +1,2 @@\n",
        " a\n",
        "-b\n",
        "+B\n",
    );
    assert_eq!(normalize_cached_diff(&patch_text), expected_cached);

    let request = StageRequest::whole_file(patch);
    let outcome = unstage(repo.path(), &request).expect("unstage mode+content");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(rel, 0o100644, "a\nb\n")]);

    let outcome = stage(repo.path(), &request).expect("stage mode+content");
    assert!(matches!(outcome, StageOutcome::Applied { .. }));
    assert_eq!(cached_diff_normalized(repo.path()), expected_cached);
    assert_ls_files(repo.path(), &[(rel, 0o100755, "a\nB\n")]);

    unstage(repo.path(), &request).expect("unstage mode+content again");
    assert_eq!(cached_diff_renames(repo.path()), "");
    assert_ls_files(repo.path(), &[(rel, 0o100644, "a\nb\n")]);
}

#[test]
fn stage_binary_file_rejected_without_index_change() {
    let repo = init_repo();
    let rel = "bin.dat";
    write_bytes(repo.path(), rel, &[0, 1, 2, 3, 0, 255]);
    commit_all(repo.path(), "baseline binary");
    write_bytes(repo.path(), rel, &[0, 1, 4, 3, 0, 255]);

    let diff = diff_unstaged(repo.path());
    let files = parse_patch(&diff).unwrap();
    let patch = &files[0];
    assert!(patch.is_binary, "expected binary diff:\n{diff}");

    let before_ls = ls_files(repo.path());
    let before_cached = cached_diff_renames(repo.path());
    let request = StageRequest::whole_file(patch);
    let err = stage(repo.path(), &request).expect_err("binary file must be rejected");
    assert!(err.is_binary(), "unexpected error: {err:?}");
    assert!(matches!(err, StageError::Binary { ref path } if path == rel));
    assert_eq!(ls_files(repo.path()), before_ls);
    assert_eq!(cached_diff_renames(repo.path()), before_cached);

    let err = unstage(repo.path(), &request).expect_err("binary unstage must also be rejected");
    assert!(matches!(err, StageError::Binary { .. }));
    assert_eq!(ls_files(repo.path()), before_ls);
    assert_eq!(cached_diff_renames(repo.path()), before_cached);
}

#[test]
fn apply_rejection_and_bad_selection_preserve_index() {
    let repo = init_repo();
    let rel = "stale.txt";
    write_file(repo.path(), rel, "one\ntwo\nthree\n");
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, "ONE\ntwo\nthree\n");

    let unstaged = diff_unstaged(repo.path());
    let files = parse_patch(&unstaged).unwrap();
    let patch = &files[0];

    // 先把 index 推进到新内容：原 patch 的 pre-image（one）不再匹配 index。
    run_git(repo.path(), &["add", rel]);
    let cached_before = cached_diff_renames(repo.path());
    let ls_before = ls_files(repo.path());
    let index_path = repo.path().join(".git").join("index");
    let index_before = std::fs::read(&index_path).expect("read index before");

    let err = stage(repo.path(), &StageRequest::whole_file(patch))
        .expect_err("stale patch must be rejected by git apply --check --cached");
    assert!(
        matches!(err, StageError::ApplyRejected { .. }),
        "unexpected error: {err:?}"
    );
    assert!(err.is_apply_rejected());
    assert_eq!(ls_files(repo.path()), ls_before);
    assert_eq!(cached_diff_renames(repo.path()), cached_before);
    let index_after = std::fs::read(&index_path).expect("read index after");
    assert_eq!(
        index_after, index_before,
        "rejected apply must leave .git/index byte-identical"
    );

    // 无效 hunk 选区：在构建阶段拒绝，index 仍不变。
    let err = stage(
        repo.path(),
        &StageRequest::new(patch, StageSelection::Hunks(vec![99])),
    )
    .expect_err("out-of-range hunk must be rejected");
    assert!(matches!(err, StageError::BadSelection(_)), "unexpected error: {err:?}");
    assert_eq!(ls_files(repo.path()), ls_before);
    assert_eq!(cached_diff_renames(repo.path()), cached_before);
    assert_eq!(
        std::fs::read(&index_path).expect("read index after bad selection"),
        index_before
    );
}

#[test]
fn stage_partial_lines_with_unicode_space_path() {
    let repo = init_repo();
    run_git(repo.path(), &["config", "core.quotepath", "true"]);
    let rel = "目录 with space.txt";
    write_file(repo.path(), rel, "line 1\nline 2\nline 3\n");
    commit_all(repo.path(), "baseline");
    write_file(repo.path(), rel, "line 1\nLINE 2\nline 3\n");

    let diff = diff_unstaged(repo.path());
    let files = parse_patch(&diff).unwrap();
    assert_eq!(files.len(), 1);
    let patch = &files[0];
    assert_eq!(patch.old_path.as_deref(), Some(rel));
    assert_eq!(patch.new_path.as_deref(), Some(rel));

    let marks: Vec<(Option<u32>, Option<u32>)> = patch.hunks[0]
        .lines
        .iter()
        .filter(|line| line.kind != LineKind::Context)
        .map(|line| (line.old_lineno, line.new_lineno))
        .collect();
    assert_eq!(marks.len(), 2);
    stage_request_roundtrip(
        repo.path(),
        &StageRequest::lines(patch, selection_for_line_marks(patch, &marks)),
        concat!(
            "diff --git \"a/\\347\\233\\256\\345\\275\\225 with space.txt\" \"b/\\347\\233\\256\\345\\275\\225 with space.txt\"\n",
            "--- \"a/\\347\\233\\256\\345\\275\\225 with space.txt\"\t\n",
            "+++ \"b/\\347\\233\\256\\345\\275\\225 with space.txt\"\t\n",
            "@@ -1,3 +1,3 @@\n",
            " line 1\n",
            "-line 2\n",
            "+LINE 2\n",
            " line 3\n",
        ),
        &[(rel, 0o100644, "line 1\nLINE 2\nline 3\n")],
    );
}
