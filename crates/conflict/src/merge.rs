//! 三方冲突分析、逐 hunk 选择与纯函数式结果组装。
//!
//! 行级 diff 复用 `diff-core`（imara-diff histogram + indent heuristic）；
//! 三路合并按 base 坐标同步 ours/theirs 两侧的变更区段：
//! - 只有一侧修改（或两侧改得完全一致）→ 自动合并区段 [`MergeSegment::AutoMerged`]；
//! - 两侧重叠且结果不同 → 纯冲突区段 [`ConflictHunk`]；
//! - 其余未变片段 → [`MergeSegment::Unchanged`]。
//!
//! 缺失 stage（add/add、delete/modify、delete/delete 等）按文件级存在性单独处理：
//! 整文件形成一个冲突 hunk（或自动合并的删除/新增），不会误用空文件冒充缺失。

use std::fmt;
use std::ops::Range;

use diff_core::line_hunks;

/// 文本类型别名（UTF-8 文件内容）。
pub type Text = String;

/// 半开行区间 `[start, end)`，行下标基于保留换行符切分的行序列。
pub type LineRange = Range<usize>;

/// 冲突文件的三方内容；缺失 stage 用 `None`。
///
/// `ours` / `theirs` 语义严格对应 git index stage 2 / stage 3：
/// - merge / cherry-pick / revert：ours = 当前 HEAD，theirs = 传入提交；
/// - **rebase：ours = 当前 HEAD / upstream，theirs = 被重放的提交来源（直觉相反）**。
///
/// UI 展示标签请用 [`crate::side_labels`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreeWayFile {
    /// 仓库相对路径。
    pub path: String,
    /// stage 1：base；`None` 表示 base 中无此文件（典型：add/add）。
    pub base: Option<Text>,
    /// stage 2：ours；`None` 表示当前侧删除/无此文件。
    pub ours: Option<Text>,
    /// stage 3：theirs；`None` 表示传入侧删除/无此文件。
    pub theirs: Option<Text>,
}

impl ThreeWayFile {
    /// 便捷构造。
    pub fn new(
        path: impl Into<String>,
        base: Option<Text>,
        ours: Option<Text>,
        theirs: Option<Text>,
    ) -> Self {
        Self {
            path: path.into(),
            base,
            ours,
            theirs,
        }
    }
}

/// 稳定冲突区段：`id` 按文件内顺序从 0 递增，区间为各自文本的半开行区间。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictHunk {
    /// 稳定 hunk id（按文件顺序 0、1、2…，与 `Choice` 数组位置一致）。
    pub id: usize,
    /// base 文本行区间；add/add 时为 `0..0`。
    pub base_range: LineRange,
    /// ours 文本行区间；ours 缺失/删除侧为空区间。
    pub ours_range: LineRange,
    /// theirs 文本行区间；theirs 缺失/删除侧为空区间。
    pub theirs_range: LineRange,
}

/// 自动合并区段的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AutoMergeSide {
    /// 只有 ours 改了该区段。
    Ours,
    /// 只有 theirs 改了该区段。
    Theirs,
    /// 两侧都改了且结果完全一致（自动合并）。
    Both,
}

impl AutoMergeSide {
    /// 稳定短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Ours => "ours",
            Self::Theirs => "theirs",
            Self::Both => "both-identical",
        }
    }
}

/// 文件按三路分析后的顺序片段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeSegment {
    /// 三方一致、未变更的片段。
    Unchanged {
        /// base 行区间。
        base_range: LineRange,
        /// ours 行区间。
        ours_range: LineRange,
        /// theirs 行区间。
        theirs_range: LineRange,
    },
    /// 可自动合并的变更片段（单侧修改或双侧一致修改）。
    AutoMerged {
        /// 自动合并来源。
        side: AutoMergeSide,
        /// base 行区间。
        base_range: LineRange,
        /// ours 行区间。
        ours_range: LineRange,
        /// theirs 行区间。
        theirs_range: LineRange,
    },
    /// 必须由用户（或策略）选择的纯冲突区段。
    Conflict(ConflictHunk),
}

impl MergeSegment {
    /// 是否为需要决策的冲突片段。
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict(_))
    }

    /// 是否为自动合并片段。
    pub fn is_auto_merged(&self) -> bool {
        matches!(self, Self::AutoMerged { .. })
    }
}

/// 三方分析结果：完整片段序列 + 冲突 hunk 列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictAnalysis {
    /// 按文件顺序排列的全部片段（含 unchanged / auto-merged / conflict）。
    pub segments: Vec<MergeSegment>,
    /// 只含纯冲突 hunk（id 顺序即 `choices` 顺序）。
    pub hunks: Vec<ConflictHunk>,
}

impl ConflictAnalysis {
    /// 是否有需要人工选择的冲突区段。
    pub fn has_conflicts(&self) -> bool {
        !self.hunks.is_empty()
    }

    /// 纯冲突 hunk 列表。
    pub fn conflict_hunks(&self) -> &[ConflictHunk] {
        &self.hunks
    }

    /// 可自动合并片段迭代器。
    pub fn auto_merged_segments(&self) -> impl Iterator<Item = &MergeSegment> {
        self.segments
            .iter()
            .filter(|segment| segment.is_auto_merged())
    }
}

/// 单个冲突 hunk 的解决选择。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkChoice {
    /// 采用 ours 区段。
    Ours,
    /// 采用 theirs 区段。
    Theirs,
    /// 先 ours 后 theirs（两段拼接）。
    BothOursThenTheirs,
    /// 先 theirs 后 ours（两段拼接）。
    BothTheirsThenOurs,
    /// 手改文本（原样插入该 hunk 位置）。
    Manual(String),
}

impl HunkChoice {
    /// 稳定短标签。
    pub fn label(&self) -> &'static str {
        match self {
            Self::Ours => "ours",
            Self::Theirs => "theirs",
            Self::BothOursThenTheirs => "both-ours-then-theirs",
            Self::BothTheirsThenOurs => "both-theirs-then-ours",
            Self::Manual(_) => "manual",
        }
    }
}

/// 默认（全文件一键）策略：对全部冲突 hunk 应用同一选择。
///
/// 注意：自动合并区段始终按三路合并结果保留，不会被“全取某侧”丢弃
/// （这是三方 hunk 解决器的语义，不是 `git checkout --ours -- file` 的整文件覆盖）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DefaultStrategy {
    /// 所有冲突 hunk 取 ours。
    Ours,
    /// 所有冲突 hunk 取 theirs。
    Theirs,
    /// 所有冲突 hunk 按“先 ours 后 theirs”拼接。
    BothOursThenTheirs,
    /// 所有冲突 hunk 按“先 theirs 后 ours”拼接。
    BothTheirsThenOurs,
}

impl DefaultStrategy {
    /// 对应单 hunk 选择。
    pub fn choice(self) -> HunkChoice {
        match self {
            Self::Ours => HunkChoice::Ours,
            Self::Theirs => HunkChoice::Theirs,
            Self::BothOursThenTheirs => HunkChoice::BothOursThenTheirs,
            Self::BothTheirsThenOurs => HunkChoice::BothTheirsThenOurs,
        }
    }

    /// 稳定短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Ours => "all-ours",
            Self::Theirs => "all-theirs",
            Self::BothOursThenTheirs => "all-both-ours-then-theirs",
            Self::BothTheirsThenOurs => "all-both-theirs-then-ours",
        }
    }
}

/// 组装后的文件解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFile {
    /// 仓库相对路径。
    pub path: String,
    /// 最终文件内容（`deleted == true` 时为空串）。
    pub content: String,
    /// 最终语义是否为“删除文件”（例如 delete/modify 选择删除侧）。
    pub deleted: bool,
    /// 是否所有冲突 hunk 都有选择；`false` 时 `content` 内含标准冲突标记。
    pub complete: bool,
    /// 未提供选择的冲突 hunk id。
    pub unresolved_hunks: Vec<usize>,
}

impl ResolvedFile {
    /// 是否已完整解决（无遗留冲突标记）。
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// 是否解析为删除文件。
    pub fn is_deleted(&self) -> bool {
        self.deleted
    }
}

/// 切分行并保留每行结尾的换行符（`\n` 或 `\r\n`），与 imara-diff `&str` tokenizer 一致。
fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (idx, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            lines.push(&text[start..=idx]);
            start = idx + 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

#[derive(Debug, Clone)]
struct SideEdit {
    base: LineRange,
    side: LineRange,
}

fn side_edits(base: &str, side: &str) -> Vec<SideEdit> {
    line_hunks(base, side)
        .into_iter()
        .map(|hunk| SideEdit {
            base: hunk.before.start as usize..hunk.before.end as usize,
            side: hunk.after.start as usize..hunk.after.end as usize,
        })
        .collect()
}

/// 计算三方冲突区段与未变/自动合并片段（纯函数）。
pub fn analyze_three_way(file: &ThreeWayFile) -> ConflictAnalysis {
    let base_text = file.base.as_deref().unwrap_or("");
    let ours_text = file.ours.as_deref().unwrap_or("");
    let theirs_text = file.theirs.as_deref().unwrap_or("");

    let base_lines = split_lines(base_text);
    let ours_lines = split_lines(ours_text);
    let theirs_lines = split_lines(theirs_text);

    let base_present = file.base.is_some();
    let ours_present = file.ours.is_some();
    let theirs_present = file.theirs.is_some();

    let mut segments = Vec::new();
    let mut hunks = Vec::new();

    // 文件级存在性场景（缺失 stage）单独处理；只有三方都存在时走行级 sweep。
    match (base_present, ours_present, theirs_present) {
        (false, false, false) => {
            segments.push(MergeSegment::AutoMerged {
                side: AutoMergeSide::Both,
                base_range: 0..0,
                ours_range: 0..0,
                theirs_range: 0..0,
            });
            return ConflictAnalysis { segments, hunks };
        }
        (false, true, false) => {
            segments.push(MergeSegment::AutoMerged {
                side: AutoMergeSide::Ours,
                base_range: 0..0,
                ours_range: 0..ours_lines.len(),
                theirs_range: 0..0,
            });
            return ConflictAnalysis { segments, hunks };
        }
        (false, false, true) => {
            segments.push(MergeSegment::AutoMerged {
                side: AutoMergeSide::Theirs,
                base_range: 0..0,
                ours_range: 0..0,
                theirs_range: 0..theirs_lines.len(),
            });
            return ConflictAnalysis { segments, hunks };
        }
        (false, true, true) => {
            if ours_text == theirs_text {
                segments.push(MergeSegment::AutoMerged {
                    side: AutoMergeSide::Both,
                    base_range: 0..0,
                    ours_range: 0..ours_lines.len(),
                    theirs_range: 0..theirs_lines.len(),
                });
            } else {
                let hunk = ConflictHunk {
                    id: 0,
                    base_range: 0..0,
                    ours_range: 0..ours_lines.len(),
                    theirs_range: 0..theirs_lines.len(),
                };
                segments.push(MergeSegment::Conflict(hunk.clone()));
                hunks.push(hunk);
            }
            return ConflictAnalysis { segments, hunks };
        }
        (true, false, false) => {
            segments.push(MergeSegment::AutoMerged {
                side: AutoMergeSide::Both,
                base_range: 0..base_lines.len(),
                ours_range: 0..0,
                theirs_range: 0..0,
            });
            return ConflictAnalysis { segments, hunks };
        }
        (true, false, true) => {
            // ours 删除，theirs 保留（可能修改）。
            if theirs_text == base_text {
                segments.push(MergeSegment::AutoMerged {
                    side: AutoMergeSide::Ours,
                    base_range: 0..base_lines.len(),
                    ours_range: 0..0,
                    theirs_range: 0..theirs_lines.len(),
                });
            } else {
                let hunk = ConflictHunk {
                    id: 0,
                    base_range: 0..base_lines.len(),
                    ours_range: 0..0,
                    theirs_range: 0..theirs_lines.len(),
                };
                segments.push(MergeSegment::Conflict(hunk.clone()));
                hunks.push(hunk);
            }
            return ConflictAnalysis { segments, hunks };
        }
        (true, true, false) => {
            // theirs 删除，ours 保留（可能修改）。
            if ours_text == base_text {
                segments.push(MergeSegment::AutoMerged {
                    side: AutoMergeSide::Theirs,
                    base_range: 0..base_lines.len(),
                    ours_range: 0..ours_lines.len(),
                    theirs_range: 0..0,
                });
            } else {
                let hunk = ConflictHunk {
                    id: 0,
                    base_range: 0..base_lines.len(),
                    ours_range: 0..ours_lines.len(),
                    theirs_range: 0..0,
                };
                segments.push(MergeSegment::Conflict(hunk.clone()));
                hunks.push(hunk);
            }
            return ConflictAnalysis { segments, hunks };
        }
        (true, true, true) => {}
    }

    // 三方均存在：按 base 坐标同步两侧编辑。
    let ours_edits = side_edits(base_text, ours_text);
    let theirs_edits = side_edits(base_text, theirs_text);

    let mut base_pos = 0usize;
    let mut ours_pos = 0usize;
    let mut theirs_pos = 0usize;
    let mut oi = 0usize;
    let mut ti = 0usize;

    while base_pos < base_lines.len() || oi < ours_edits.len() || ti < theirs_edits.len() {
        let next_o = ours_edits
            .get(oi)
            .map_or(base_lines.len(), |edit| edit.base.start);
        let next_t = theirs_edits
            .get(ti)
            .map_or(base_lines.len(), |edit| edit.base.start);
        let next_start = next_o.min(next_t).min(base_lines.len());

        if next_start > base_pos {
            let len = next_start - base_pos;
            segments.push(MergeSegment::Unchanged {
                base_range: base_pos..next_start,
                ours_range: ours_pos..ours_pos + len,
                theirs_range: theirs_pos..theirs_pos + len,
            });
            base_pos = next_start;
            ours_pos += len;
            theirs_pos += len;
            continue;
        }

        let cluster_start = base_pos;
        let mut cluster_end = base_pos;
        let mut o_included: Vec<SideEdit> = Vec::new();
        let mut t_included: Vec<SideEdit> = Vec::new();

        if oi < ours_edits.len() && ours_edits[oi].base.start == base_pos {
            let edit = ours_edits[oi].clone();
            cluster_end = cluster_end.max(edit.base.end);
            o_included.push(edit);
            oi += 1;
        }
        if ti < theirs_edits.len() && theirs_edits[ti].base.start == base_pos {
            let edit = theirs_edits[ti].clone();
            cluster_end = cluster_end.max(edit.base.end);
            t_included.push(edit);
            ti += 1;
        }

        loop {
            let mut grew = false;
            if oi < ours_edits.len() && ours_edits[oi].base.start < cluster_end {
                let edit = ours_edits[oi].clone();
                cluster_end = cluster_end.max(edit.base.end);
                o_included.push(edit);
                oi += 1;
                grew = true;
            }
            if ti < theirs_edits.len() && theirs_edits[ti].base.start < cluster_end {
                let edit = theirs_edits[ti].clone();
                cluster_end = cluster_end.max(edit.base.end);
                t_included.push(edit);
                ti += 1;
                grew = true;
            }
            if !grew {
                break;
            }
        }

        let (ours_output, ours_range) = build_cluster(
            &base_lines,
            &ours_lines,
            &o_included,
            cluster_start,
            cluster_end,
            ours_pos,
        );
        let (theirs_output, theirs_range) = build_cluster(
            &base_lines,
            &theirs_lines,
            &t_included,
            cluster_start,
            cluster_end,
            theirs_pos,
        );

        let ours_changed = !o_included.is_empty();
        let theirs_changed = !t_included.is_empty();

        if !ours_changed || !theirs_changed || ours_output == theirs_output {
            let side = match (ours_changed, theirs_changed) {
                (true, true) => AutoMergeSide::Both,
                (true, false) => AutoMergeSide::Ours,
                (false, true) => AutoMergeSide::Theirs,
                (false, false) => AutoMergeSide::Both,
            };
            segments.push(MergeSegment::AutoMerged {
                side,
                base_range: cluster_start..cluster_end,
                ours_range: ours_range.clone(),
                theirs_range: theirs_range.clone(),
            });
        } else {
            let hunk = ConflictHunk {
                id: hunks.len(),
                base_range: cluster_start..cluster_end,
                ours_range: ours_range.clone(),
                theirs_range: theirs_range.clone(),
            };
            segments.push(MergeSegment::Conflict(hunk.clone()));
            hunks.push(hunk);
        }

        base_pos = cluster_end;
        ours_pos = ours_range.end;
        theirs_pos = theirs_range.end;
    }

    debug_assert_eq!(base_pos, base_lines.len());
    debug_assert_eq!(ours_pos, ours_lines.len());
    debug_assert_eq!(theirs_pos, theirs_lines.len());

    ConflictAnalysis { segments, hunks }
}

fn build_cluster(
    base_lines: &[&str],
    side_lines: &[&str],
    edits: &[SideEdit],
    cluster_start: usize,
    cluster_end: usize,
    side_pos_start: usize,
) -> (String, LineRange) {
    let mut output = String::new();
    let mut line_count = 0usize;
    let mut cursor = cluster_start;
    for edit in edits {
        for line in &base_lines[cursor..edit.base.start] {
            output.push_str(line);
            line_count += 1;
        }
        for line in &side_lines[edit.side.clone()] {
            output.push_str(line);
            line_count += 1;
        }
        cursor = edit.base.end;
    }
    for line in &base_lines[cursor..cluster_end] {
        output.push_str(line);
        line_count += 1;
    }
    let range = side_pos_start..side_pos_start + line_count;
    (output, range)
}

fn push_lines(output: &mut String, lines: &[&str], range: &LineRange) {
    if let Some(slice) = lines.get(range.clone()) {
        for line in slice {
            output.push_str(line);
        }
    }
}

fn slice_lines(lines: &[&str], range: &LineRange) -> String {
    let mut text = String::new();
    push_lines(&mut text, lines, range);
    text
}

fn join_blocks(first: &str, second: &str) -> String {
    if first.is_empty() {
        return second.to_string();
    }
    if second.is_empty() {
        return first.to_string();
    }
    let mut joined = String::with_capacity(first.len() + second.len() + 1);
    joined.push_str(first);
    if !first.ends_with('\n') {
        joined.push('\n');
    }
    joined.push_str(second);
    joined
}

fn push_block_with_newline(output: &mut String, block: &str) {
    if block.is_empty() {
        return;
    }
    output.push_str(block);
    if !block.ends_with('\n') {
        output.push('\n');
    }
}

fn push_conflict_markers(output: &mut String, ours: &str, theirs: &str) {
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output.push_str("<<<<<<< ours\n");
    push_block_with_newline(output, ours);
    output.push_str("=======\n");
    push_block_with_newline(output, theirs);
    output.push_str(">>>>>>> theirs\n");
}

/// 对全部冲突 hunk 生成同一 [`DefaultStrategy`] 的选择数组。
pub fn default_choices(file: &ThreeWayFile, strategy: DefaultStrategy) -> Vec<HunkChoice> {
    let analysis = analyze_three_way(file);
    vec![strategy.choice(); analysis.hunks.len()]
}

/// 纯函数：按 `choices`（与 `analysis.hunks` 一一对应）组装最终文件。
///
/// - 自动合并/未变区段自动保留；
/// - 缺少选择（`choices.len()` 小于冲突 hunk 数）的 hunk 保留标准冲突标记，
///   并在返回的 [`ResolvedFile`] 里标记 `complete = false` + `unresolved_hunks`；
/// - 多出的 choices 被忽略；
/// - 所有侧缺失（delete/delete 或选择删除侧）时 `deleted = true`、`content` 为空。
pub fn resolve_file(file: &ThreeWayFile, choices: &[HunkChoice]) -> ResolvedFile {
    let analysis = analyze_three_way(file);
    resolve_with_analysis(file, &analysis, choices)
}

/// 按默认策略解决全部冲突 hunk 并返回组装结果。
pub fn resolve_file_with_strategy(file: &ThreeWayFile, strategy: DefaultStrategy) -> ResolvedFile {
    let choices = default_choices(file, strategy);
    resolve_file(file, &choices)
}

/// 默认策略便捷入口：全部冲突 hunk 取 ours。
pub fn resolve_all_ours(file: &ThreeWayFile) -> ResolvedFile {
    resolve_file_with_strategy(file, DefaultStrategy::Ours)
}

/// 默认策略便捷入口：全部冲突 hunk 取 theirs。
pub fn resolve_all_theirs(file: &ThreeWayFile) -> ResolvedFile {
    resolve_file_with_strategy(file, DefaultStrategy::Theirs)
}

/// 默认策略便捷入口：全部冲突 hunk 按“先 ours 后 theirs”拼接。
pub fn resolve_all_both(file: &ThreeWayFile) -> ResolvedFile {
    resolve_file_with_strategy(file, DefaultStrategy::BothOursThenTheirs)
}

fn resolve_with_analysis(
    file: &ThreeWayFile,
    analysis: &ConflictAnalysis,
    choices: &[HunkChoice],
) -> ResolvedFile {
    let base_lines = split_lines(file.base.as_deref().unwrap_or(""));
    let ours_lines = split_lines(file.ours.as_deref().unwrap_or(""));
    let theirs_lines = split_lines(file.theirs.as_deref().unwrap_or(""));

    let mut content = String::new();
    let mut has_present_source = false;
    let mut complete = true;
    let mut unresolved_hunks = Vec::new();
    let mut conflict_index = 0usize;

    for segment in &analysis.segments {
        match segment {
            MergeSegment::Unchanged { base_range, .. } => {
                push_lines(&mut content, &base_lines, base_range);
                has_present_source = true;
            }
            MergeSegment::AutoMerged {
                side,
                ours_range,
                theirs_range,
                ..
            } => match side {
                AutoMergeSide::Ours => {
                    push_lines(&mut content, &ours_lines, ours_range);
                    has_present_source |= file.ours.is_some();
                }
                AutoMergeSide::Theirs => {
                    push_lines(&mut content, &theirs_lines, theirs_range);
                    has_present_source |= file.theirs.is_some();
                }
                AutoMergeSide::Both => {
                    push_lines(&mut content, &ours_lines, ours_range);
                    has_present_source |= file.ours.is_some() || file.theirs.is_some();
                }
            },
            MergeSegment::Conflict(hunk) => {
                let choice = choices.get(conflict_index);
                conflict_index += 1;
                match choice {
                    Some(HunkChoice::Ours) => {
                        push_lines(&mut content, &ours_lines, &hunk.ours_range);
                        has_present_source |= file.ours.is_some();
                    }
                    Some(HunkChoice::Theirs) => {
                        push_lines(&mut content, &theirs_lines, &hunk.theirs_range);
                        has_present_source |= file.theirs.is_some();
                    }
                    Some(HunkChoice::BothOursThenTheirs) => {
                        let ours = slice_lines(&ours_lines, &hunk.ours_range);
                        let theirs = slice_lines(&theirs_lines, &hunk.theirs_range);
                        content.push_str(&join_blocks(&ours, &theirs));
                        has_present_source |= file.ours.is_some() || file.theirs.is_some();
                    }
                    Some(HunkChoice::BothTheirsThenOurs) => {
                        let ours = slice_lines(&ours_lines, &hunk.ours_range);
                        let theirs = slice_lines(&theirs_lines, &hunk.theirs_range);
                        content.push_str(&join_blocks(&theirs, &ours));
                        has_present_source |= file.ours.is_some() || file.theirs.is_some();
                    }
                    Some(HunkChoice::Manual(text)) => {
                        content.push_str(text);
                        has_present_source = true;
                    }
                    None => {
                        let ours = slice_lines(&ours_lines, &hunk.ours_range);
                        let theirs = slice_lines(&theirs_lines, &hunk.theirs_range);
                        push_conflict_markers(&mut content, &ours, &theirs);
                        has_present_source = true;
                        complete = false;
                        unresolved_hunks.push(hunk.id);
                    }
                }
            }
        }
    }

    if analysis.segments.is_empty() {
        has_present_source |= file.ours.is_some() || file.theirs.is_some();
    }

    let deleted = !has_present_source;
    if deleted {
        content.clear();
    }

    ResolvedFile {
        path: file.path.clone(),
        content,
        deleted,
        complete,
        unresolved_hunks,
    }
}

impl fmt::Display for AutoMergeSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}
