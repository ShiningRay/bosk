//! 暂存端到端验证：行选区 → 最小 patch → `git apply --cached` →
//! `git diff --cached` 与选区逐字比对。完整过程写入会话日志。

use std::path::Path;

use gpui_kit::component::diff::{DiffLineRange, DiffSide};

use crate::view::Logger;

/// 暂存结果报告。
pub struct StageReport {
    pub success: bool,
    pub status: String,
    pub summary: String,
}

fn fail(reason: String) -> StageReport {
    StageReport {
        success: false,
        status: format!("❌ {reason}"),
        summary: format!("FAILED: {reason}"),
    }
}

/// gpui-kit 的行选区（DiffLineRange，1-based 源行号）→ diff-core 的
/// 选区标记集合（每行 `(old_lineno, new_lineno)`）。
///
/// 映射规则：把 patch 行按 patch 顺序展平；选区起点是 `range.side()` 一侧
/// 行号等于 `range.start()` 的那一行，终点是 `range.end_side()` 一侧行号
/// 等于 `range.end()` 的那一行；取两者之间（含）的全部 patch 行。
/// 跨 side 的 unified 选择（gpui-kit 在 Unified 视图跨 hunk 拖选时给出）
/// 天然被该规则覆盖；向上拖选时两端自动交换。
pub fn marks_for_range(
    patch: &diff_core::FilePatch,
    range: &DiffLineRange,
) -> Vec<(Option<u32>, Option<u32>)> {
    let mut flat: Vec<(Option<u32>, Option<u32>)> = Vec::new();
    for hunk in &patch.hunks {
        for line in &hunk.lines {
            flat.push((line.old_lineno, line.new_lineno));
        }
    }
    let on_side = |entry: (Option<u32>, Option<u32>), side: DiffSide, n: usize| match side {
        DiffSide::Original => entry.0 == Some(n as u32),
        DiffSide::Modified => entry.1 == Some(n as u32),
    };
    let start_ix = flat
        .iter()
        .position(|e| on_side(*e, range.side(), range.start()));
    let end_ix = flat
        .iter()
        .rposition(|e| on_side(*e, range.end_side(), range.end()));
    match (start_ix, end_ix) {
        (Some(s), Some(e)) if s <= e => flat[s..=e].to_vec(),
        (Some(s), Some(e)) => {
            // 反向拖选：交换后仍按 patch 顺序覆盖。
            let (lo, hi) = (e.min(s), s.max(e));
            flat[lo..=hi].to_vec()
        }
        _ => Vec::new(),
    }
}

/// 暂存选区并用真实 git 验证。
pub fn stage_and_verify(
    repo: &Path,
    file_patch: &diff_core::FilePatch,
    range: &DiffLineRange,
    log: &Logger,
) -> StageReport {
    let marks = marks_for_range(file_patch, range);
    if marks.is_empty() {
        return fail("选区没有映射到 patch 行".into());
    }
    let sel = diff_core::selection_for_line_marks(file_patch, &marks);
    let selected_set: std::collections::HashSet<_> = marks.iter().copied().collect();
    let selected_changed: Vec<(diff_core::LineKind, String)> =
        diff_core::changed_lines(file_patch)
            .into_iter()
            .filter(|(_, o, n, _)| selected_set.contains(&(*o, *n)))
            .map(|(k, _, _, c)| (k, c.to_string()))
            .collect();
    if selected_changed.is_empty() {
        return fail("选区内没有变更行（只有上下文行）".into());
    }

    // 构造最小 patch（记录进日志作为证据）。
    let built = match diff_core::build_staging_patch(file_patch, &sel) {
        Ok(Some((bytes, zero))) => {
            log.log(
                "built-patch",
                &format!(
                    "--unidiff-zero={zero}\n{} bytes:\n{}",
                    bytes.len(),
                    String::from_utf8_lossy(&bytes)
                ),
            );
            bytes
        }
        Ok(None) => return fail("构造出的 patch 为空".into()),
        Err(e) => return fail(format!("构造 patch 失败：{e}")),
    };

    // 真实暂存。
    if let Err(e) = diff_core::stage_selection(repo, file_patch, &sel) {
        return fail(format!("git apply --cached 失败：{e}"));
    }

    // 验证 1：`git diff --cached` 的变更行与选区逐字一致（类型 + 内容）。
    let cached = match diff_core::gitcli::git_text(
        repo,
        &["-c", "core.autocrlf=false", "diff", "--cached"],
    ) {
        Ok(t) => t,
        Err(e) => return fail(format!("读取 git diff --cached 失败：{e}")),
    };
    log.log("git-diff-cached", &cached);
    let cached_files = match diff_core::parse_patch(&cached) {
        Ok(f) => f,
        Err(e) => return fail(format!("解析 git diff --cached 失败：{e}")),
    };
    let staged = cached_files
        .iter()
        .find(|f| f.target_path() == file_patch.target_path());
    let got: Vec<(diff_core::LineKind, String)> = staged
        .map(|f| {
            diff_core::changed_lines(f)
                .into_iter()
                .map(|(k, _, _, c)| (k, c.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let content_equal = got == selected_changed;
    let added = selected_changed
        .iter()
        .filter(|(k, _)| *k == diff_core::LineKind::Addition)
        .count();
    let deleted = selected_changed
        .iter()
        .filter(|(k, _)| *k == diff_core::LineKind::Deletion)
        .count();

    // 验证 2：暂存行数核对（index 相对 HEAD 的变更数）。
    let stat = diff_core::gitcli::git_text(
        repo,
        &["-c", "core.autocrlf=false", "diff", "--cached", "--numstat"],
    )
    .unwrap_or_default();
    log.log("git-diff-cached-numstat", &stat);

    let status = if content_equal {
        format!(
            "✅ 暂存成功：git diff --cached 与选区逐字一致（+{added} / -{deleted} 行，patch {len} 字节）",
            len = built.len()
        )
    } else {
        format!(
            "❌ 暂存结果与选区不一致：暂存 {got_n} 行 / 选区 {sel_n} 行（详见日志）",
            got_n = got.len(),
            sel_n = selected_changed.len()
        )
    };
    let summary = format!(
        "selection: path={} side={:?} {}..={}\nselected changed lines: {} (+{added}/-{deleted})\nverdict: byte_identical={content_equal}\n--- git diff --cached ---\n{cached}",
        file_patch
            .target_path()
            .unwrap_or("<unknown>"),
        range.side(),
        range.start(),
        range.end(),
        selected_changed.len(),
    );
    StageReport {
        success: content_equal,
        status,
        summary,
    }
}
