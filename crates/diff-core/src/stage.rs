//! 行选区 → 最小 patch 构造 → `git apply --cached` 暂存引擎。
//!
//! 核心算法（docs/plan.md §6.3「行/Hunk 暂存引擎」）：
//!
//! 1. 输入：解析过的 [`FilePatch`] + 每个被选 hunk 内选中的行下标集合。
//! 2. 归约：只保留被选中的增/删行；未选中的**删除行转成上下文行**
//!    （内容仍在 index 里，保持 pre-image 连续可匹配）；未选中的**新增行
//!    整行剔除**（不进 index，也不参与对齐）；选区首尾各保留最多
//!    [`CONTEXT_LINES`] 行上下文用于锚定。中间的上下文行全部保留以维持
//!    行号对齐。
//! 3. 重新编号：头部的 `-a,b +c,d` 取「首个保留的旧侧/新侧行」在原始
//!    hunk 中的行号（count 为 0 时 git 的头本来就是边界语义，直接沿用）；
//!    行体按 unified diff 语义从头部起顺序推进计数。
//! 4. `\ No newline at end of file` 标记随所属行保留/剔除。
//! 5. 经 stdin 把 patch 喂给 `git apply --cached`（取消暂存加 `--reverse`），
//!    子进程参数数组传递，`core.autocrlf=false` 保证字节级精确。
//!
//! 归约后的 patch 的 pre-image（上下文+删除行序列）恒为原旧文件的**连续
//! 切片**，因此 `git apply --cached` 总能按行号命中；post-image 恰为
//! 「index 旧内容 + 被选变更」，即 `git diff --cached` 的变更行与选区逐字一致。

use std::collections::BTreeSet;
use std::path::Path;

use crate::gitcli::{git_text_with_stdin, GitError};
use crate::patch::{FilePatch, Hunk, LineKind};

/// 归约 hunk 时在选区首尾保留的上下文行数（与 git 默认一致）。
pub const CONTEXT_LINES: usize = 3;

/// 一个 hunk 内的选区：hunk 下标 + 选中的行下标集合。
#[derive(Debug, Clone, Default)]
pub struct HunkSelection {
    pub hunk_index: usize,
    pub line_indices: BTreeSet<usize>,
}

/// 一个文件 patch 上的选区。
#[derive(Debug, Clone, Default)]
pub struct FileSelection {
    pub hunks: Vec<HunkSelection>,
}

/// 暂存引擎错误。
#[derive(Debug)]
pub enum StageError {
    /// patch 构造失败。
    Build(String),
    /// git 子进程失败。
    Git(GitError),
    /// 选区无效（越界等）。
    BadSelection(String),
}

impl std::fmt::Display for StageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StageError::Build(m) => write!(f, "failed to build staging patch: {m}"),
            StageError::Git(e) => write!(f, "git apply --cached failed: {e}"),
            StageError::BadSelection(m) => write!(f, "invalid selection: {m}"),
        }
    }
}

impl std::error::Error for StageError {}

impl From<GitError> for StageError {
    fn from(e: GitError) -> Self {
        StageError::Git(e)
    }
}

/// 归约 hunk 的中间表示：保留哪一行、以什么类型保留。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Emitted {
    /// 上下文行（原上下文，或被丢弃的删除行转换而来）。
    Context,
    Addition,
    Deletion,
}

/// 把选区归约为「仅包含被选变更」的最小 unified patch。
/// 选区不含任何变更行时返回 `None`（无事可做）。
/// 布尔值表示是否需要 `git apply --unidiff-zero`（见 `reduce_hunk`）。
pub fn build_staging_patch(
    patch: &FilePatch,
    sel: &FileSelection,
) -> Result<Option<(Vec<u8>, bool)>, StageError> {
    if patch.is_binary {
        return Err(StageError::Build(
            "binary file patches cannot be staged line-wise".into(),
        ));
    }
    let mut out = Vec::new();
    let mut staged_any = false;
    let mut needs_unidiff_zero = false;
    let last_hunk_index = patch.hunks.len().saturating_sub(1);
    let file_last_old_lineno = patch
        .hunks
        .last()
        .and_then(|h| h.lines.iter().filter_map(|l| l.old_lineno).max());

    for hsel in &sel.hunks {
        let hunk = patch.hunks.get(hsel.hunk_index).ok_or_else(|| {
            StageError::BadSelection(format!("hunk {} out of range", hsel.hunk_index))
        })?;
        let is_last_hunk = hsel.hunk_index == last_hunk_index;
        if let Some((bytes, zero)) = reduce_hunk(hunk, &hsel.line_indices, is_last_hunk, file_last_old_lineno)? {
            if !staged_any {
                write_file_header(&mut out, patch);
                staged_any = true;
            }
            out.extend_from_slice(&bytes);
            needs_unidiff_zero |= zero;
        }
    }

    if staged_any {
        Ok(Some((out, needs_unidiff_zero)))
    } else {
        Ok(None)
    }
}

/// 对单个 hunk 执行归约并产出 patch 字节（`@@` 头 + 行）。
/// 无有效变更时返回 `None`。布尔值表示是否需要 `--unidiff-zero`
/// （片段没有尾随上下文且 pre-image 不在文件末尾时，git apply 的
/// match_end 规则会拒绝应用，此时只能放宽锚定）。
fn reduce_hunk(
    hunk: &Hunk,
    selected: &BTreeSet<usize>,
    is_last_hunk: bool,
    file_last_old_lineno: Option<u32>,
) -> Result<Option<(Vec<u8>, bool)>, StageError> {
    // 1. 校验选区并找到被选变更行的范围。
    for &i in selected.iter() {
        if i >= hunk.lines.len() {
            return Err(StageError::BadSelection(format!(
                "line index {i} out of range (hunk has {} lines)",
                hunk.lines.len()
            )));
        }
    }
    let mut changed_selected: Vec<usize> = selected
        .iter()
        .copied()
        .filter(|&i| hunk.lines[i].kind != LineKind::Context)
        .collect();
    if changed_selected.is_empty() {
        return Ok(None); // 只选了上下文行：无变更可暂存。
    }
    changed_selected.sort_unstable();
    let first = changed_selected[0];
    let last = *changed_selected.last().expect("non-empty checked above");

    // 2. 归约：决定每行的去留与保留类型。
    //
    // 关键不变量（pre-image 连续性）：从首个发出的旧侧行到最后一个发出的
    // 旧侧行之间，每个 Context/Deletion 行都必须发出（Context 或转 Context），
    // 否则 git apply 在 index 里找不到连续匹配块。因此：
    // - 选区前后的锚定上下文只沿**连续的 Context 行**收缩（遇到删除行即停，
    //   未选删除行转 Context 保留）；
    // - 选区内部：未选删除行转 Context；未选新增行剔除（不在 pre-image 里，
    //   不破坏连续性）。
    let mut lead_start = first;
    let mut kept = 0usize;
    while lead_start > 0
        && kept < CONTEXT_LINES
        && hunk.lines[lead_start - 1].kind == LineKind::Context
    {
        lead_start -= 1;
        kept += 1;
    }
    let mut trail_end = last;
    let mut kept = 0usize;
    while trail_end + 1 < hunk.lines.len()
        && kept < CONTEXT_LINES
        && hunk.lines[trail_end + 1].kind == LineKind::Context
    {
        trail_end += 1;
        kept += 1;
    }

    let mut emitted: Vec<(usize, Emitted)> = Vec::with_capacity(hunk.lines.len());
    for (i, line) in hunk.lines.iter().enumerate() {
        let action = if i < lead_start || i > trail_end {
            None
        } else {
            match line.kind {
                LineKind::Context => Some(Emitted::Context),
                LineKind::Addition => {
                    if selected.contains(&i) {
                        Some(Emitted::Addition)
                    } else {
                        None // 未选新增：整行剔除（不影响 pre-image）。
                    }
                }
                LineKind::Deletion => {
                    if selected.contains(&i) {
                        Some(Emitted::Deletion)
                    } else {
                        // 未选删除：转上下文（内容留在 index，保持连续性）。
                        Some(Emitted::Context)
                    }
                }
            }
        };
    if let Some(e) = action {
            emitted.push((i, e));
        }
    }

    // git apply（apply.c）的 match_end 规则：片段的尾随上下文行数为 0 时，
    // 要求 pre-image 一路匹配到文件 EOF。若发出的片段以 Addition/Deletion
    // 结尾（无尾随上下文）且 pre-image 末行不是文件末行，则补一行尾随
    // 上下文（Context 或未选删除行转的 Context）；hunk 已无行可补时，
    // 调用方需加 `--unidiff-zero` 放宽锚定。
    let mut needs_unidiff_zero = false;
    let trailing_ctx = emitted
        .iter()
        .rev()
        .take_while(|(_, e)| *e == Emitted::Context)
        .count();
    if trailing_ctx == 0 {
        let pre_end = emitted
            .iter()
            .rev()
            .find(|(_, e)| matches!(e, Emitted::Context | Emitted::Deletion))
            .map(|(i, _)| *i);
        let at_eof = match pre_end {
            Some(i) => {
                let line = &hunk.lines[i];
                line.no_newline
                    || (is_last_hunk && line.old_lineno.is_some() && line.old_lineno == file_last_old_lineno)
            }
            // 纯插入片段：pre-image 为空，match_end 对空匹配恒真。
            None => true,
        };
        if !at_eof {
            let mut extended = false;
            let mut probe = trail_end;
            while probe + 1 < hunk.lines.len() {
                probe += 1;
                match hunk.lines[probe].kind {
                    LineKind::Context | LineKind::Deletion => {
                        // Deletion 转为上下文：内容留在 index，pre-image 延续。
                        emitted.push((probe, Emitted::Context));
                        extended = true;
                    }
                    LineKind::Addition => continue,
                }
                break;
            }
            if !extended {
                needs_unidiff_zero = true;
            }
        }
    }

    // 3. 原始 hunk 的隐式行号（对齐重建的基准）。
    let mut pos_old = hunk.old_start;
    let mut pos_new = hunk.new_start;
    let mut implied: Vec<(u32, u32)> = Vec::with_capacity(hunk.lines.len());
    for line in &hunk.lines {
        implied.push((pos_old, pos_new));
        match line.kind {
            LineKind::Context => {
                pos_old += 1;
                pos_new += 1;
            }
            LineKind::Addition => pos_new += 1,
            LineKind::Deletion => pos_old += 1,
        }
    }

    // 4. 头部行号：首个旧侧/新侧行在原始 hunk 中的行号。
    // 边界情形（纯插入/纯删除发出，即一侧一行不剩）：若原 hunk 该侧
    // count 为 0（-U0 型头，本就是边界语义）直接沿用首行行号；否则该侧
    // 计数语义是「下一行号」，头部要退一位（插在 old_start 之后 / 删在
    // new_start 之前），与 git 的 -U0 输出规则一致。
    let old_start = emitted
        .iter()
        .find(|(_, e)| matches!(e, Emitted::Context | Emitted::Deletion))
        .map(|(i, _)| implied[*i].0)
        .unwrap_or_else(|| {
            if hunk.old_count == 0 {
                implied[first].0
            } else {
                implied[first].0 - 1
            }
        });
    let new_start = emitted
        .iter()
        .find(|(_, e)| matches!(e, Emitted::Context | Emitted::Addition))
        .map(|(i, _)| implied[*i].1)
        .unwrap_or_else(|| {
            if hunk.new_count == 0 {
                implied[first].1
            } else {
                implied[first].1 - 1
            }
        });

    let mut old_count = 0u32;
    let mut new_count = 0u32;
    for (_, e) in &emitted {
        match e {
            Emitted::Context => {
                old_count += 1;
                new_count += 1;
            }
            Emitted::Addition => new_count += 1,
            Emitted::Deletion => old_count += 1,
        }
    }

    // 5. 序列化。
    let mut out = Vec::new();
    out.extend_from_slice(
        format!(
            "@@ -{} +{} @@\n",
            range(old_start, old_count),
            range(new_start, new_count)
        )
        .as_bytes(),
    );
    let mut old_no = old_start;
    let mut new_no = new_start;
    for (orig_idx, e) in &emitted {
        let line = &hunk.lines[*orig_idx];
        let prefix = match e {
            // 上下文行（含转换来的删除行）同时推进两侧计数。
            Emitted::Context => {
                old_no += 1;
                new_no += 1;
                b' '
            }
            Emitted::Addition => {
                new_no += 1;
                b'+'
            }
            Emitted::Deletion => {
                old_no += 1;
                b'-'
            }
        };
        out.push(prefix);
        out.extend_from_slice(line.content.as_bytes());
        out.push(b'\n');
        if line.no_newline {
            out.extend_from_slice(NO_NEWLINE_MARKER.as_bytes());
            out.push(b'\n');
        }
    }
    debug_assert_eq!(old_no - old_start, old_count);
    debug_assert_eq!(new_no - new_start, new_count);
    Ok(Some((out, needs_unidiff_zero)))
}

const NO_NEWLINE_MARKER: &str = "\\ No newline at end of file";

/// unified 头计数格式：count == 1 时省略。
fn range(start: u32, count: u32) -> String {
    if count == 1 {
        start.to_string()
    } else {
        format!("{start},{count}")
    }
}

/// 写 `diff --git` / `---` / `+++` 头（必要时 C 风格引号；/dev/null 特判）。
fn write_file_header(out: &mut Vec<u8>, patch: &FilePatch) {
    // diff --git 行：两侧路径都带 a//b/ 前缀（新文件/删除时沿用存在的路径）。
    let old_for_header = patch
        .old_path
        .clone()
        .or_else(|| patch.new_path.clone())
        .unwrap_or_default();
    let new_for_header = patch
        .new_path
        .clone()
        .or_else(|| patch.old_path.clone())
        .unwrap_or_default();
    out.extend_from_slice(
        format!(
            "diff --git {} {}\n",
            quote_path(&old_for_header, b'a'),
            quote_path(&new_for_header, b'b')
        )
        .as_bytes(),
    );
    // 新文件必须带 `new file mode`：否则 git apply 会把 `--- /dev/null`
    // 当作来自 dev/null 的重命名而报错（实测 git 2.56）。
    if let Some(mode) = patch.new_file_mode {
        out.extend_from_slice(format!("new file mode {mode:o}\n").as_bytes());
    }
    match &patch.old_path {
        Some(p) => out.extend_from_slice(format!("--- {}\n", quote_path(p, b'a')).as_bytes()),
        None => out.extend_from_slice(b"--- /dev/null\n"),
    }
    match &patch.new_path {
        Some(p) => out.extend_from_slice(format!("+++ {}\n", quote_path(p, b'b')).as_bytes()),
        None => out.extend_from_slice(b"+++ /dev/null\n"),
    }
}

/// git 风格路径引号：含非 ASCII / 空格 / 特殊字符时用 C 风格引号（八进制转义），
/// 否则裸输出并加 `a/` 或 `b/` 前缀。
fn quote_path(path: &str, prefix: u8) -> String {
    let lead = format!("{}/", char::from(prefix));
    let needs_quote = path.bytes().any(|b| {
        !(0x20..0x80).contains(&b) || b == b'"' || b == b'\\' || b == b' ' || b == b'\t'
    });
    if !needs_quote {
        return format!("{lead}{path}");
    }
    let mut s = String::from("\"");
    s.push_str(&lead);
    for b in path.bytes() {
        match b {
            b'"' => s.push_str("\\\""),
            b'\\' => s.push_str("\\\\"),
            b'\t' => s.push_str("\\t"),
            0x20..=0x7E => s.push(b as char),
            _ => {
                let _ = write_octal(&mut s, b);
            }
        }
    }
    s.push('"');
    s
}

fn write_octal(s: &mut String, b: u8) -> std::fmt::Result {
    use std::fmt::Write as _;
    write!(s, "\\{b:03o}")
}

/// 选若干行 → 构造 patch → `git apply --cached`。
/// 选区不含变更行时是 no-op。
pub fn stage_selection(repo: &Path, patch: &FilePatch, sel: &FileSelection) -> Result<(), StageError> {
    match build_staging_patch(patch, sel)? {
        Some((bytes, needs_unidiff_zero)) => apply_patch(repo, &bytes, false, needs_unidiff_zero),
        None => Ok(()),
    }
}

/// 选若干行 → 构造 patch → `git apply --cached --reverse`（取消暂存）。
pub fn unstage_selection(
    repo: &Path,
    patch: &FilePatch,
    sel: &FileSelection,
) -> Result<(), StageError> {
    match build_staging_patch(patch, sel)? {
        Some((bytes, needs_unidiff_zero)) => apply_patch(repo, &bytes, true, needs_unidiff_zero),
        None => Ok(()),
    }
}

/// `git apply --cached`（reverse 时加 `--reverse`）。
/// patch 从 stdin 读入；参数数组传递，绝不拼 shell 字符串。
fn apply_patch(
    repo: &Path,
    patch_bytes: &[u8],
    reverse: bool,
    needs_unidiff_zero: bool,
) -> Result<(), StageError> {
    let mut args: Vec<&str> = vec![
        "-c",
        "core.autocrlf=false",
        "apply",
        "--cached",
        "--whitespace=nowarn",
    ];
    if reverse {
        args.push("--reverse");
    }
    if needs_unidiff_zero {
        args.push("--unidiff-zero");
    }
    args.push("-");
    git_text_with_stdin(repo, &args, patch_bytes)?;
    Ok(())
}

/// 从「新侧行号」构造选区的便捷函数：选中 patch 中所有 `new_lineno`
/// 落在 `range`（闭区间）内的行（上下文行 + 新增行）。
/// 供 UI 把「用户在 unified 视图选中了新文件第 x..y 行」翻译成选区。
pub fn selection_for_new_lines(
    patch: &FilePatch,
    range: std::ops::RangeInclusive<u32>,
) -> FileSelection {
    let mut hunks = Vec::new();
    for (hunk_index, hunk) in patch.hunks.iter().enumerate() {
        let mut line_indices = BTreeSet::new();
        for (i, line) in hunk.lines.iter().enumerate() {
            let in_range = match line.kind {
                LineKind::Context | LineKind::Addition => {
                    line.new_lineno.is_some_and(|n| range.contains(&n))
                }
                LineKind::Deletion => false,
            };
            if in_range {
                line_indices.insert(i);
            }
        }
        if !line_indices.is_empty() {
            hunks.push(HunkSelection {
                hunk_index,
                line_indices,
            });
        }
    }
    FileSelection { hunks }
}

/// 从「选中行集合」构造选区：每行以 `(old_lineno, new_lineno)` 标识
/// （上下文行两侧都有、新增行 old 为 None、删除行 new 为 None）。
/// 这是 UI 行选区（gpui-kit Diff 的行数据）到引擎选区的直接映射。
pub fn selection_for_line_marks(
    patch: &FilePatch,
    marks: &[(Option<u32>, Option<u32>)],
) -> FileSelection {
    let marks: std::collections::HashSet<(Option<u32>, Option<u32>)> =
        marks.iter().copied().collect();
    let mut hunks = Vec::new();
    for (hunk_index, hunk) in patch.hunks.iter().enumerate() {
        let mut line_indices = BTreeSet::new();
        for (i, line) in hunk.lines.iter().enumerate() {
            if marks.contains(&(line.old_lineno, line.new_lineno)) {
                line_indices.insert(i);
            }
        }
        if !line_indices.is_empty() {
            hunks.push(HunkSelection {
                hunk_index,
                line_indices,
            });
        }
    }
    FileSelection { hunks }
}

/// 便捷函数（供测试与 UI 校验用）：收集 patch 的全部变更行
/// （新增+删除）的 `(类型, 旧行号, 新行号, 内容)`。
pub fn changed_lines(patch: &FilePatch) -> Vec<(LineKind, Option<u32>, Option<u32>, &str)> {
    let mut v = Vec::new();
    for hunk in &patch.hunks {
        for l in &hunk.lines {
            if l.kind != LineKind::Context {
                v.push((l.kind, l.old_lineno, l.new_lineno, l.content.as_str()));
            }
        }
    }
    v
}
