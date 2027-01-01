//! 行/Hunk 暂存引擎：选区 → 最小 patch → `git apply --cached`。
//!
//! 写操作 100% 通过系统 `git apply --cached`（取消暂存用 `--reverse --cached`）
//! 落盘；子进程参数始终为 argv 数组，绝不拼接 shell 字符串，patch 经 stdin 喂入。
//! apply 前先执行 `git apply --check --cached`，被拒绝时 index 保持不变。
//!
//! 核心算法（docs/plan.md §6.3「行/Hunk 暂存引擎」）：
//!
//! 1. 输入：解析过的 [`FilePatch`] 与选区。选区模型统一为 [`StageSelection`]：
//!    - [`StageSelection::WholeFile`]：整个文件（含 rename/mode/新文件/删除文件
//!      等文件级元数据，以及全部 hunk）；
//!    - [`StageSelection::Hunks`]：按 hunk 下标选择整个 hunk（可多选，顺序无关，
//!      重复自动去重）；构造只含这些 hunk 的 patch；
//!    - [`StageSelection::Lines`]：在 hunk 内任意选择增/删行（现有
//!      [`FileSelection`] / [`HunkSelection`] 行选区模型）。
//! 2. 行级归约：只保留被选中的增/删行；未选中的**删除行转成上下文行**
//!    （内容仍在 index 里，保持 pre-image 连续可匹配）；未选中的**新增行
//!    整行剔除**（不进 index，也不参与对齐）；选区首尾各保留最多
//!    [`CONTEXT_LINES`] 行上下文用于锚定；中间的上下文行全部保留以维持
//!    行号对齐。
//! 3. 重新编号：按 pre-image 旧行号与「此前已选变更的净行数」重算 `@@` 头；
//!    hunk 内部首行、多 hunk 累积位移、纯插入/纯删除的 0 计数边界均按
//!    unified diff 语义重建。`\ No newline at end of file` 标记随所属行保留。
//! 4. 文件级语义：新文件（含空文件）/删除文件（含空文件）/rename/文件模式
//!    变化按 git 头格式重建；删除文件只选了部分行时降级为普通修改 patch，
//!    不误删 index entry；rename 的部分行暂存保留 rename 元数据。
//! 5. 二进制文件不进入文本 patch 构造，明确返回 [`StageError::Binary`]，
//!    index 不受影响。
//!
//! 兼容入口：[`build_staging_patch`]、[`stage_selection`]、[`unstage_selection`]
//! 保持原有签名与行为；新代码建议使用 [`StageRequest`] + [`PatchBuilder`] +
//! [`stage`] / [`unstage`]。

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::gitcli::{GitError, git_text_with_stdin};
use crate::patch::{FilePatch, Hunk, LineKind, PatchLine};

/// 归约 hunk 时在选区首尾保留的上下文行数（与 git 默认一致）。
pub const CONTEXT_LINES: usize = 3;

/// 一个 hunk 内的行选区：hunk 下标 + 选中的行下标集合。
///
/// 行下标是 [`Hunk::lines`] 的下标；选中上下文行不产生变更（只有选中
/// `Addition` / `Deletion` 行才会被暂存）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HunkSelection {
    pub hunk_index: usize,
    pub line_indices: BTreeSet<usize>,
}

/// 一个文件 patch 上的行选区。[`FileSelection::hunks`] 中同一 hunk 的多个
/// 条目会合并，hunk 顺序不敏感。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileSelection {
    pub hunks: Vec<HunkSelection>,
}

/// 统一选区模型：整文件 / 整 hunk 集合 / hunk 内行集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageSelection {
    /// 整个文件 diff：全部 hunk + 文件级元数据（new file/deleted file/
    /// rename/old mode/new mode）。元数据-only 的文件（rename-only、mode-only、
    /// 空的新文件/删除文件）也必须用此选项暂存/取消暂存。
    WholeFile,
    /// 按 hunk 下标选择整个 hunk（可多选，顺序无关，重复去重）。
    /// 保留 hunk 的完整上下文；rename 元数据会随内容一起保留；mode 变化
    /// 属于文件级元数据，仅在 [`StageSelection::WholeFile`] 中暂存。
    Hunks(Vec<usize>),
    /// 在 hunk 内选择任意行子集（沿用现有 [`FileSelection`] 模型）。
    Lines(FileSelection),
}

impl StageSelection {
    /// 构造按 hunk 下标选择的选区。
    pub fn hunks(indices: impl IntoIterator<Item = usize>) -> Self {
        Self::Hunks(indices.into_iter().collect())
    }

    /// 构造行级选区。
    pub fn lines(selection: FileSelection) -> Self {
        Self::Lines(selection)
    }
}

/// 一次暂存/取消暂存请求：目标文件 patch + 选区。
#[derive(Debug, Clone)]
pub struct StageRequest<'a> {
    pub file: &'a FilePatch,
    pub selection: StageSelection,
}

impl<'a> StageRequest<'a> {
    pub fn new(file: &'a FilePatch, selection: StageSelection) -> Self {
        Self { file, selection }
    }

    pub fn whole_file(file: &'a FilePatch) -> Self {
        Self::new(file, StageSelection::WholeFile)
    }

    pub fn hunks(file: &'a FilePatch, indices: impl IntoIterator<Item = usize>) -> Self {
        Self::new(file, StageSelection::hunks(indices))
    }

    pub fn lines(file: &'a FilePatch, selection: FileSelection) -> Self {
        Self::new(file, StageSelection::lines(selection))
    }

    /// 暂存本请求。
    pub fn stage(&self, repo: &Path) -> Result<StageOutcome, StageError> {
        stage(repo, self)
    }

    /// 取消暂存本请求（反向应用）。
    pub fn unstage(&self, repo: &Path) -> Result<StageOutcome, StageError> {
        unstage(repo, self)
    }
}

/// 构造出的暂存 patch（stdin 字节 + 是否需要 `--unidiff-zero`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltPatch {
    pub bytes: Vec<u8>,
    pub needs_unidiff_zero: bool,
}

/// 操作方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageDirection {
    Stage,
    Unstage,
}

/// 暂存/取消暂存执行结果。空选区或只有上下文行时是 [`StageOutcome::NoOp`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageOutcome {
    NoOp,
    Applied {
        direction: StageDirection,
        patch_bytes: usize,
    },
}

/// 暂存引擎错误（明确分类）。
#[derive(Debug)]
pub enum StageError {
    /// patch 构造失败（如无尾换行规则下无法构造合法的部分选区、行号溢出）。
    Build(String),
    /// 选区无效（hunk/行下标越界等）。
    BadSelection(String),
    /// 二进制文件：文本 patch 无法安全表达，明确拒绝且不触碰 index。
    Binary { path: String },
    /// `git apply --check --cached` 或 `git apply --cached` 拒绝 patch；
    /// preflight 在真正 apply 之前失败，index 不会改变。
    ApplyRejected { command: String, stderr: String },
    /// git 子进程本身出错（spawn 失败、非法 UTF-8 等）。
    Git(GitError),
}

impl StageError {
    /// 是否为二进制文件拒绝。
    pub fn is_binary(&self) -> bool {
        matches!(self, StageError::Binary { .. })
    }

    /// 是否为 git apply 检查/应用拒绝（而非子进程启动错误）。
    pub fn is_apply_rejected(&self) -> bool {
        matches!(self, StageError::ApplyRejected { .. })
    }
}

impl std::fmt::Display for StageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StageError::Build(m) => write!(f, "failed to build staging patch: {m}"),
            StageError::BadSelection(m) => write!(f, "invalid selection: {m}"),
            StageError::Binary { path } => {
                write!(f, "binary file {path:?} cannot be staged via text patch")
            }
            StageError::ApplyRejected { command, stderr } => {
                write!(f, "git apply rejected patch ({command}): {}", stderr.trim())
            }
            StageError::Git(e) => write!(f, "git subprocess failed: {e}"),
        }
    }
}

impl std::error::Error for StageError {}

impl From<GitError> for StageError {
    fn from(e: GitError) -> Self {
        StageError::Git(e)
    }
}

/// 从 [`FilePatch`] 构造暂存/取消暂存 patch 的 builder。
///
/// 纯构造，不触碰仓库；同一 builder 可对同一 patch 多次构造不同选区的 patch。
#[derive(Debug, Clone, Copy)]
pub struct PatchBuilder<'a> {
    file: &'a FilePatch,
}

impl<'a> PatchBuilder<'a> {
    pub fn new(file: &'a FilePatch) -> Self {
        Self { file }
    }

    pub fn file(&self) -> &'a FilePatch {
        self.file
    }

    /// 按统一选区构造 patch。无事可做时返回 `Ok(None)`。
    pub fn build(&self, selection: &StageSelection) -> Result<Option<BuiltPatch>, StageError> {
        match selection {
            StageSelection::WholeFile => self.build_whole_file(),
            StageSelection::Hunks(indices) => self.build_hunks(indices),
            StageSelection::Lines(selection) => self.build_lines(selection),
        }
    }

    /// 整文件 patch：全部 hunk + 文件级元数据（rename/mode/新文件/删除文件）。
    pub fn build_whole_file(&self) -> Result<Option<BuiltPatch>, StageError> {
        self.ensure_text()?;
        if has_dirty_submodule_hunk(self.file) {
            return Ok(None);
        }
        let has_content = self.file.hunks.iter().any(hunk_has_changes);
        let has_metadata = self.file.is_new_file
            || self.file.is_deleted
            || self.file.is_rename
            || self.file.has_mode_change();
        if !has_content && !has_metadata {
            return Ok(None);
        }

        let spec = HeaderSpec::new(self.file, self.file.is_deleted, true, has_content);
        let mut out = Vec::new();
        write_file_header(&mut out, &spec);

        let mut cum_delta = 0i64;
        if has_content {
            for hunk in &self.file.hunks {
                if !hunk_has_changes(hunk) {
                    continue;
                }
                let emitted: Vec<(usize, Emitted)> = hunk
                    .lines
                    .iter()
                    .enumerate()
                    .map(|(i, line)| (i, Emitted::from_line_kind(line.kind)))
                    .collect();
                cum_delta = serialize_hunk(&mut out, hunk, &emitted, cum_delta)?;
            }
        }
        Ok(Some(BuiltPatch {
            bytes: out,
            needs_unidiff_zero: false,
        }))
    }

    /// 整 hunk 选区 patch：只包含给定 hunk（整段原始行），按原顺序输出。
    pub fn build_hunks(&self, hunk_indices: &[usize]) -> Result<Option<BuiltPatch>, StageError> {
        self.ensure_text()?;
        if has_dirty_submodule_hunk(self.file) {
            return Ok(None);
        }
        for &index in hunk_indices {
            if index >= self.file.hunks.len() {
                return Err(StageError::BadSelection(format!(
                    "hunk {index} out of range (file patch has {} hunks)",
                    self.file.hunks.len()
                )));
            }
        }
        let mut indices = hunk_indices.to_vec();
        indices.sort_unstable();
        indices.dedup();
        let chosen: Vec<usize> = indices
            .into_iter()
            .filter(|&index| hunk_has_changes(&self.file.hunks[index]))
            .collect();
        if chosen.is_empty() {
            return Ok(None);
        }

        let all_hunks_selected = self.file.is_deleted
            && chosen.len() == self.file.hunks.len()
            && chosen
                .iter()
                .enumerate()
                .all(|(position, &index)| position == index);
        let spec = HeaderSpec::new(self.file, all_hunks_selected, false, true);
        let mut out = Vec::new();
        write_file_header(&mut out, &spec);

        let mut cum_delta = 0i64;
        for index in chosen {
            let hunk = &self.file.hunks[index];
            let emitted: Vec<(usize, Emitted)> = hunk
                .lines
                .iter()
                .enumerate()
                .map(|(i, line)| (i, Emitted::from_line_kind(line.kind)))
                .collect();
            cum_delta = serialize_hunk(&mut out, hunk, &emitted, cum_delta)?;
        }
        Ok(Some(BuiltPatch {
            bytes: out,
            needs_unidiff_zero: false,
        }))
    }

    /// 行级选区 patch（兼容原 [`build_staging_patch`] 语义）。
    pub fn build_lines(&self, selection: &FileSelection) -> Result<Option<BuiltPatch>, StageError> {
        self.ensure_text()?;
        if has_dirty_submodule_hunk(self.file) {
            return Ok(None);
        }
        let mut normalized: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        for hunk_selection in &selection.hunks {
            let hunk = self.file.hunks.get(hunk_selection.hunk_index).ok_or_else(|| {
                StageError::BadSelection(format!(
                    "hunk {} out of range (file patch has {} hunks)",
                    hunk_selection.hunk_index,
                    self.file.hunks.len()
                ))
            })?;
            for &line_index in &hunk_selection.line_indices {
                if line_index >= hunk.lines.len() {
                    return Err(StageError::BadSelection(format!(
                        "line index {line_index} out of range (hunk {} has {} lines)",
                        hunk_selection.hunk_index,
                        hunk.lines.len()
                    )));
                }
            }
            normalized
                .entry(hunk_selection.hunk_index)
                .or_default()
                .extend(hunk_selection.line_indices.iter().copied());
        }

        let selected_hunks: Vec<(usize, BTreeSet<usize>)> = normalized
            .into_iter()
            .filter(|(index, selected)| {
                self.file.hunks[*index]
                    .lines
                    .iter()
                    .enumerate()
                    .any(|(i, line)| line.kind != LineKind::Context && selected.contains(&i))
            })
            .collect();
        if selected_hunks.is_empty() {
            return Ok(None);
        }

        let full_delete = self.file.is_deleted
            && !self.file.hunks.is_empty()
            && selection_covers_all_changes(self.file, &selected_hunks);
        let spec = HeaderSpec::new(self.file, full_delete, false, true);
        let mut out = Vec::new();
        write_file_header(&mut out, &spec);

        let last_hunk_index = self.file.hunks.len().saturating_sub(1);
        let file_last_old_lineno = self
            .file
            .hunks
            .last()
            .and_then(|hunk| hunk.lines.iter().filter_map(|line| line.old_lineno).max());
        let mut cum_delta = 0i64;
        let mut needs_unidiff_zero = false;
        let mut emitted_any = false;

        for (hunk_index, selected) in selected_hunks {
            let hunk = &self.file.hunks[hunk_index];
            let is_last_hunk = hunk_index == last_hunk_index;
            let Some(reduced) =
                reduce_hunk(hunk, &selected, is_last_hunk, file_last_old_lineno)?
            else {
                continue;
            };
            cum_delta = serialize_hunk(&mut out, hunk, &reduced.emitted, cum_delta)?;
            emitted_any = true;
            needs_unidiff_zero |= reduced.needs_unidiff_zero;
        }
        if !emitted_any {
            return Ok(None);
        }
        Ok(Some(BuiltPatch {
            bytes: out,
            needs_unidiff_zero,
        }))
    }

    fn ensure_text(&self) -> Result<(), StageError> {
        if self.file.is_binary {
            return Err(StageError::Binary {
                path: self
                    .file
                    .target_path()
                    .unwrap_or("<unknown>")
                    .to_string(),
            });
        }
        Ok(())
    }
}

fn selection_covers_all_changes(
    file: &FilePatch,
    selected_hunks: &[(usize, BTreeSet<usize>)],
) -> bool {
    file.hunks.iter().enumerate().all(|(hunk_index, hunk)| {
        let Some((_, selected)) = selected_hunks
            .iter()
            .find(|(index, _)| *index == hunk_index)
        else {
            return hunk.lines.iter().all(|line| line.kind == LineKind::Context);
        };
        hunk.lines
            .iter()
            .enumerate()
            .all(|(line_index, line)| {
                line.kind == LineKind::Context || selected.contains(&line_index)
            })
    })
}

fn hunk_has_changes(hunk: &Hunk) -> bool {
    hunk.lines.iter().any(|line| line.kind != LineKind::Context)
}

/// A dirty submodule only appears in `git diff` as a synthetic
/// `Subproject commit <sha>-dirty` pseudo-line. Native git cannot stage that
/// working-tree dirtiness as a gitlink (there is no commit object to point
/// at), so every staging request is a no-op and must leave the index intact.
fn has_dirty_submodule_hunk(file: &FilePatch) -> bool {
    file.hunks.iter().flat_map(|hunk| &hunk.lines).any(|line| {
        line.kind == LineKind::Addition
            && line.content.starts_with("Subproject commit ")
            && line.content.ends_with("-dirty")
    })
}

/// 归约 hunk 的中间表示：保留哪一行、以什么类型保留。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Emitted {
    /// 上下文行（原上下文，或被丢弃的删除行转换而来）。
    Context,
    Addition,
    Deletion,
}

impl Emitted {
    fn from_line_kind(kind: LineKind) -> Self {
        match kind {
            LineKind::Context => Emitted::Context,
            LineKind::Addition => Emitted::Addition,
            LineKind::Deletion => Emitted::Deletion,
        }
    }
}

struct ReducedHunk {
    emitted: Vec<(usize, Emitted)>,
    needs_unidiff_zero: bool,
}

/// 对单个 hunk 执行行级归约；无选中变更时返回 `None`。
fn reduce_hunk(
    hunk: &Hunk,
    selected: &BTreeSet<usize>,
    is_last_hunk: bool,
    file_last_old_lineno: Option<u32>,
) -> Result<Option<ReducedHunk>, StageError> {
    for &index in selected {
        if index >= hunk.lines.len() {
            return Err(StageError::BadSelection(format!(
                "line index {index} out of range (hunk has {} lines)",
                hunk.lines.len()
            )));
        }
    }
    let mut changed_selected: Vec<usize> = selected
        .iter()
        .copied()
        .filter(|&index| hunk.lines[index].kind != LineKind::Context)
        .collect();
    if changed_selected.is_empty() {
        return Ok(None);
    }
    changed_selected.sort_unstable();
    let first = changed_selected[0];
    let last = *changed_selected.last().expect("non-empty checked above");

    // 选区首尾各保留最多 CONTEXT_LINES 行连续上下文。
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

    let mut emitted: Vec<(usize, Emitted)> = Vec::with_capacity(trail_end - lead_start + 1);
    for (index, line) in hunk.lines.iter().enumerate() {
        if index < lead_start || index > trail_end {
            continue;
        }
        match line.kind {
            LineKind::Context => emitted.push((index, Emitted::Context)),
            LineKind::Addition => {
                if selected.contains(&index) {
                    emitted.push((index, Emitted::Addition));
                }
            }
            LineKind::Deletion => {
                if selected.contains(&index) {
                    emitted.push((index, Emitted::Deletion));
                } else {
                    // 未选删除转上下文：内容仍在 index，保持 pre-image 连续。
                    emitted.push((index, Emitted::Context));
                }
            }
        }
    }

    // git apply 的 match_end 规则：片段的尾随上下文为 0 时要求 pre-image
    // 匹配到文件 EOF。若选区结尾不是 EOF 且后面还有可发出的旧侧行，补一行
    // 尾随上下文；否则标记需要 `--unidiff-zero` 放宽锚定。
    let mut needs_unidiff_zero = false;
    let trailing_context = emitted
        .iter()
        .rev()
        .take_while(|(_, emitted)| *emitted == Emitted::Context)
        .count();
    if trailing_context == 0 {
        let old_before = hunk_old_before(hunk);
        let pre_end = emitted
            .iter()
            .rev()
            .find(|(_, emitted)| matches!(emitted, Emitted::Context | Emitted::Deletion))
            .copied();
        let at_eof = match pre_end {
            Some((index, _)) => {
                let line = &hunk.lines[index];
                line.no_newline
                    || (is_last_hunk
                        && line.old_lineno.is_some()
                        && line.old_lineno == file_last_old_lineno)
            }
            None => match emitted.first() {
                Some(&(index, _)) => match file_last_old_lineno {
                    Some(last_old) => old_before[index] >= last_old,
                    None => true,
                },
                None => true,
            },
        };
        if !at_eof {
            let mut extended = false;
            let mut probe = trail_end;
            while probe + 1 < hunk.lines.len() {
                probe += 1;
                match hunk.lines[probe].kind {
                    LineKind::Context | LineKind::Deletion => {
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

    Ok(Some(ReducedHunk {
        emitted,
        needs_unidiff_zero,
    }))
}

/// hunk 中每一行之前的旧侧行数（0-based，即插入点/旧行号 - 1）。
fn hunk_old_before(hunk: &Hunk) -> Vec<u32> {
    let mut before = Vec::with_capacity(hunk.lines.len());
    let mut next = if hunk.old_count == 0 {
        hunk.old_start
    } else {
        hunk.old_start.saturating_sub(1)
    };
    for line in &hunk.lines {
        before.push(next);
        if line.kind != LineKind::Addition {
            next = next.saturating_add(1);
        }
    }
    before
}

/// 序列化一个 hunk：按已发出的行重算 `@@` 头并输出正文。
/// 返回计入本 hunk 后的累计净行数（新增 - 删除），供后续 hunk 计算新侧行号。
fn serialize_hunk(
    out: &mut Vec<u8>,
    hunk: &Hunk,
    emitted: &[(usize, Emitted)],
    cumulative_delta: i64,
) -> Result<i64, StageError> {
    if emitted.is_empty() {
        return Ok(cumulative_delta);
    }

    // 无尾换行行（上下文或新增）之后不能再跟任何发出行；否则 patch 非法。
    for (position, &(line_index, kind)) in emitted.iter().enumerate() {
        if kind != Emitted::Deletion
            && hunk.lines[line_index].no_newline
            && position + 1 < emitted.len()
        {
            return Err(StageError::Build(
                "cannot stage a partial selection across a line without trailing newline; \
                 select the deletion/replacement together"
                    .into(),
            ));
        }
    }
    // 在无尾换行的旧末行之后插入新增行时，若该旧行既未作为删除发出，
    // 也未被选中删除（仍是 index 里的无换行末行），行式 patch 无法安全
    // 表达该换行边界（git apply 会把新增内容拼到末行）。
    for &(line_index, kind) in emitted {
        if kind != Emitted::Addition {
            continue;
        }
        let previous_old = hunk.lines[..line_index]
            .iter()
            .enumerate()
            .rev()
            .find(|(_, line)| line.kind != LineKind::Addition);
        if let Some((previous_index, previous_line)) = previous_old {
            let removed = emitted
                .iter()
                .any(|&(index, emitted_kind)| {
                    index == previous_index && emitted_kind == Emitted::Deletion
                });
            if previous_line.no_newline && !removed {
                return Err(StageError::Build(
                    "cannot insert a line after a line without trailing newline; \
                     select the deletion/replacement together"
                        .into(),
                ));
            }
        }
    }

    let old_before = hunk_old_before(hunk);
    let mut old_count = 0u32;
    let mut new_count = 0u32;
    let mut old_start: Option<u32> = None;
    let mut new_start: Option<u32> = None;
    let mut local_additions_before = 0i64;
    let mut local_deletions_before = 0i64;
    let mut delta = 0i64;

    for &(line_index, kind) in emitted {
        let before = old_before[line_index];
        match kind {
            Emitted::Context => {
                old_count += 1;
                new_count += 1;
                if old_start.is_none() {
                    old_start = Some(before.saturating_add(1));
                }
                if new_start.is_none() {
                    let line_number = i64::from(before) + 1 + cumulative_delta
                        + local_additions_before
                        - local_deletions_before;
                    new_start = Some(to_u32_line(line_number, "new-side start")?);
                }
            }
            Emitted::Deletion => {
                old_count += 1;
                if old_start.is_none() {
                    old_start = Some(before.saturating_add(1));
                }
                local_deletions_before += 1;
                delta -= 1;
            }
            Emitted::Addition => {
                new_count += 1;
                if new_start.is_none() {
                    let line_number = i64::from(before) + 1 + cumulative_delta
                        + local_additions_before
                        - local_deletions_before;
                    new_start = Some(to_u32_line(line_number, "new-side start")?);
                }
                local_additions_before += 1;
                delta += 1;
            }
        }
    }

    // 无旧侧行（纯插入）：旧范围空，old_start 为插入点之前的旧行数。
    let old_start = match old_start {
        Some(value) => value,
        None => old_before[emitted[0].0],
    };
    // 无新侧行（纯删除）：新范围空，new_start 为删除点之前保留下来的新行数。
    let new_start = match new_start {
        Some(value) => value,
        None => {
            let line_number = i64::from(old_before[emitted[0].0]) + cumulative_delta;
            to_u32_line(line_number, "new-side start")?
        }
    };

    out.extend_from_slice(
        format!(
            "@@ -{} +{} @@\n",
            range(old_start, old_count),
            range(new_start, new_count)
        )
        .as_bytes(),
    );

    for &(line_index, kind) in emitted {
        let line = &hunk.lines[line_index];
        let prefix = match kind {
            Emitted::Context => b' ',
            Emitted::Addition => b'+',
            Emitted::Deletion => b'-',
        };
        out.push(prefix);
        out.extend_from_slice(line.content.as_bytes());
        out.push(b'\n');
        if line.no_newline {
            out.extend_from_slice(NO_NEWLINE_MARKER.as_bytes());
            out.push(b'\n');
        }
    }
    Ok(cumulative_delta + delta)
}

fn to_u32_line(value: i64, what: &str) -> Result<u32, StageError> {
    u32::try_from(value)
        .map_err(|_| StageError::Build(format!("invalid {what}: {value} is not a valid line number")))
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

/// 重建文件头的元数据描述。
struct HeaderSpec {
    git_old_path: String,
    git_new_path: String,
    old_side_path: Option<String>,
    new_side_path: Option<String>,
    is_new_file: bool,
    full_delete: bool,
    is_rename: bool,
    include_mode_change: bool,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    new_file_mode: Option<u32>,
    similarity: Option<u32>,
    has_hunks: bool,
    is_gitlink: bool,
}

impl HeaderSpec {
    fn new(
        file: &FilePatch,
        full_delete: bool,
        include_mode_change: bool,
        has_hunks: bool,
    ) -> Self {
        let source = file
            .old_path
            .clone()
            .or_else(|| file.new_path.clone())
            .unwrap_or_default();
        let target = file
            .new_path
            .clone()
            .or_else(|| file.old_path.clone())
            .unwrap_or_default();
        let git_old_path = if file.is_new_file {
            target.clone()
        } else {
            source.clone()
        };
        let git_new_path = if full_delete {
            source.clone()
        } else {
            target.clone()
        };
        let old_side_path = if file.is_new_file {
            None
        } else {
            Some(source.clone())
        };
        let new_side_path = if full_delete {
            None
        } else {
            Some(target.clone())
        };
        let is_rename = file.is_rename
            && !file.is_new_file
            && !full_delete
            && source != target;
        let is_gitlink = file.old_mode == Some(0o160000)
            || file.new_mode == Some(0o160000)
            || file.new_file_mode == Some(0o160000);
        Self {
            git_old_path,
            git_new_path,
            old_side_path,
            new_side_path,
            is_new_file: file.is_new_file,
            full_delete,
            is_rename,
            include_mode_change,
            old_mode: file.old_mode,
            new_mode: file.new_mode,
            new_file_mode: file.new_file_mode,
            similarity: file.similarity,
            has_hunks,
            is_gitlink,
        }
    }
}

/// 写 `diff --git` / 元数据 / `---` / `+++` 头。
fn write_file_header(out: &mut Vec<u8>, spec: &HeaderSpec) {
    out.extend_from_slice(
        format!(
            "diff --git {} {}\n",
            quote_path(&spec.git_old_path, Some(b'a')),
            quote_path(&spec.git_new_path, Some(b'b'))
        )
        .as_bytes(),
    );

    // `git apply --cached` needs the mode in an `index` line to update a
    // gitlink (mode 160000); without it git silently leaves the index entry
    // unchanged. The abbreviated object ids are informational here: git apply
    // matches the pre-image hunk text and writes the post-image hunk text.
    if spec.is_gitlink && !spec.is_new_file && !spec.full_delete && !spec.is_rename {
        out.extend_from_slice(b"index 0000000..0000000 160000\n");
    }

    if spec.is_new_file {
        let mode = spec
            .new_file_mode
            .or(spec.new_mode)
            .unwrap_or(0o100644);
        out.extend_from_slice(format!("new file mode {mode:o}\n").as_bytes());
    } else if spec.full_delete {
        let mode = spec.old_mode.unwrap_or(0o100644);
        out.extend_from_slice(format!("deleted file mode {mode:o}\n").as_bytes());
    } else if spec.include_mode_change
        && let (Some(old), Some(new)) = (spec.old_mode, spec.new_mode)
        && old != new
    {
        out.extend_from_slice(format!("old mode {old:o}\n").as_bytes());
        out.extend_from_slice(format!("new mode {new:o}\n").as_bytes());
    }

    if spec.is_rename {
        if let Some(similarity) = spec.similarity {
            out.extend_from_slice(format!("similarity index {similarity}%\n").as_bytes());
        }
        let old = spec.old_side_path.as_deref().unwrap_or_default();
        let new = spec.new_side_path.as_deref().unwrap_or_default();
        out.extend_from_slice(
            format!("rename from {}\n", quote_path(old, None)).as_bytes(),
        );
        out.extend_from_slice(
            format!("rename to {}\n", quote_path(new, None)).as_bytes(),
        );
    }

    if spec.has_hunks {
        match &spec.old_side_path {
            Some(path) => out.extend_from_slice(
                format!("--- {}\n", quote_path(path, Some(b'a'))).as_bytes(),
            ),
            None => out.extend_from_slice(b"--- /dev/null\n"),
        }
        match &spec.new_side_path {
            Some(path) => out.extend_from_slice(
                format!("+++ {}\n", quote_path(path, Some(b'b'))).as_bytes(),
            ),
            None => out.extend_from_slice(b"+++ /dev/null\n"),
        }
    }
}

/// git 风格路径引号：含非 ASCII / 空白 / 特殊字符时用 C 风格引号（八进制转义）；
/// `prefix` 为 `Some(b'a')` / `Some(b'b')` 时在引号内/外都带 `a/` / `b/` 前缀。
fn quote_path(path: &str, prefix: Option<u8>) -> String {
    let lead = prefix
        .map(|byte| format!("{}/", char::from(byte)))
        .unwrap_or_default();
    let needs_quote = path.bytes().any(|byte| {
        !(0x20..0x80).contains(&byte)
            || byte == b'"'
            || byte == b'\\'
            || byte == b' '
            || byte == b'\t'
    });
    if !needs_quote {
        return format!("{lead}{path}");
    }
    let mut quoted = String::from("\"");
    quoted.push_str(&lead);
    for byte in path.bytes() {
        match byte {
            b'"' => quoted.push_str("\\\""),
            b'\\' => quoted.push_str("\\\\"),
            b'\t' => quoted.push_str("\\t"),
            0x20..=0x7E => quoted.push(byte as char),
            _ => {
                let _ = write_octal(&mut quoted, byte);
            }
        }
    }
    quoted.push('"');
    quoted
}

fn write_octal(s: &mut String, byte: u8) -> std::fmt::Result {
    use std::fmt::Write as _;
    write!(s, "\\{byte:03o}")
}

/// 构造行级选区 patch（兼容入口）。
///
/// 返回 `Ok(None)` 表示选区不含任何可暂存变更（空选区/只选上下文行）。
/// 元组第二项表示是否需要给 `git apply` 传 `--unidiff-zero`。
/// 需要 hunk 级、整文件级、rename/mode/二进制分类时请使用 [`PatchBuilder`]。
pub fn build_staging_patch(
    patch: &FilePatch,
    sel: &FileSelection,
) -> Result<Option<(Vec<u8>, bool)>, StageError> {
    Ok(PatchBuilder::new(patch)
        .build_lines(sel)?
        .map(|built| (built.bytes, built.needs_unidiff_zero)))
}

/// 暂存请求（统一入口，自动处理 hunk/行/整文件与元数据）。
pub fn stage(repo: &Path, request: &StageRequest<'_>) -> Result<StageOutcome, StageError> {
    apply_request(repo, request, StageDirection::Stage)
}

/// 取消暂存请求（`git apply --reverse --cached`）；选区语义与 [`stage`] 相同。
pub fn unstage(repo: &Path, request: &StageRequest<'_>) -> Result<StageOutcome, StageError> {
    apply_request(repo, request, StageDirection::Unstage)
}

/// 按方向执行请求；空选区为 [`StageOutcome::NoOp`]。
pub fn apply_request(
    repo: &Path,
    request: &StageRequest<'_>,
    direction: StageDirection,
) -> Result<StageOutcome, StageError> {
    let built = PatchBuilder::new(request.file).build(&request.selection)?;
    let Some(built) = built else {
        return Ok(StageOutcome::NoOp);
    };
    apply_patch(
        repo,
        &built.bytes,
        direction == StageDirection::Unstage,
        built.needs_unidiff_zero,
    )?;
    Ok(StageOutcome::Applied {
        direction,
        patch_bytes: built.bytes.len(),
    })
}

/// 兼容入口：选若干行 → 构造 patch → `git apply --cached`。
/// 选区不含变更行时是 no-op。
pub fn stage_selection(
    repo: &Path,
    patch: &FilePatch,
    sel: &FileSelection,
) -> Result<(), StageError> {
    apply_lines(repo, patch, sel, false)
}

/// 兼容入口：选若干行 → 构造 patch → `git apply --cached --reverse`。
/// 选区不含变更行时是 no-op。
pub fn unstage_selection(
    repo: &Path,
    patch: &FilePatch,
    sel: &FileSelection,
) -> Result<(), StageError> {
    apply_lines(repo, patch, sel, true)
}

fn apply_lines(
    repo: &Path,
    patch: &FilePatch,
    sel: &FileSelection,
    reverse: bool,
) -> Result<(), StageError> {
    if let Some(built) = PatchBuilder::new(patch).build_lines(sel)? {
        apply_patch(repo, &built.bytes, reverse, built.needs_unidiff_zero)?;
    }
    Ok(())
}

/// `git apply --check --cached` 预检 + `git apply --cached`（reverse 时加
/// `--reverse`）。patch 从 stdin 读入；参数数组传递，绝不拼 shell 字符串。
/// 预检失败返回 [`StageError::ApplyRejected`] 且 index 不被修改。
fn apply_patch(
    repo: &Path,
    patch_bytes: &[u8],
    reverse: bool,
    needs_unidiff_zero: bool,
) -> Result<(), StageError> {
    let mut check_args = vec![
        "-c",
        "core.autocrlf=false",
        "apply",
        "--check",
        "--cached",
        "--whitespace=nowarn",
    ];
    let mut apply_args = vec![
        "-c",
        "core.autocrlf=false",
        "apply",
        "--cached",
        "--whitespace=nowarn",
    ];
    if reverse {
        check_args.push("--reverse");
        apply_args.push("--reverse");
    }
    if needs_unidiff_zero {
        check_args.push("--unidiff-zero");
        apply_args.push("--unidiff-zero");
    }
    check_args.push("-");
    apply_args.push("-");

    match git_text_with_stdin(repo, &check_args, patch_bytes) {
        Ok(_) => {}
        Err(GitError::Failed { args, stderr }) => {
            return Err(StageError::ApplyRejected {
                command: args,
                stderr,
            });
        }
        Err(err) => return Err(StageError::Git(err)),
    }
    match git_text_with_stdin(repo, &apply_args, patch_bytes) {
        Ok(_) => Ok(()),
        Err(GitError::Failed { args, stderr }) => Err(StageError::ApplyRejected {
            command: args,
            stderr,
        }),
        Err(err) => Err(StageError::Git(err)),
    }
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
    let mut lines = Vec::new();
    for hunk in &patch.hunks {
        for line in &hunk.lines {
            if line.kind != LineKind::Context {
                lines.push((line.kind, line.old_lineno, line.new_lineno, line.content.as_str()));
            }
        }
    }
    lines
}

/// 供 UI 预检查：该行是否可被行级暂存（非上下文）。
pub fn line_is_changed(line: &PatchLine) -> bool {
    line.kind != LineKind::Context
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_path_handles_spaces_and_unicode() {
        assert_eq!(quote_path("src/lib.rs", Some(b'a')), "a/src/lib.rs");
        assert_eq!(quote_path("a b.txt", Some(b'a')), "\"a/a b.txt\"");
        assert_eq!(
            quote_path("文.txt", Some(b'b')),
            "\"b/\\346\\226\\207.txt\""
        );
        assert_eq!(quote_path("plain.txt", None), "plain.txt");
    }

    #[test]
    fn stage_selection_hunks_helper_collects_indices() {
        let selection = StageSelection::hunks(vec![2, 0, 2]);
        assert_eq!(selection, StageSelection::Hunks(vec![2, 0, 2]));
    }
}
