//! 平凡冲突识别与「先解决平凡冲突」审核队列。
//!
//! 启发式（纯函数，基于 `conflict::ThreeWayFile` 的三方切片）：
//! - **仅空白差异**：ours 与 theirs 去除全部空白字符后完全相同（覆盖缩进、
//!   行尾空格、CRLF/LF、空行差异）→ 建议 `HunkChoice::Ours`；
//! - **import 排序差异**：两侧非空行全部是 import/use/require 类语句，且
//!   排序后集合一致但顺序不同 → 建议 `HunkChoice::Manual`（按字典序去重合并）。
//!
//! 其余冲突留给 AI 处理（[`split_trivial_conflicts`] 返回剩余 hunk）。

use std::fmt;
use std::ops::Range;

use conflict::{ConflictHunk, HunkChoice, ThreeWayFile};

/// 平凡冲突类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrivialKind {
    /// 仅空白 / 换行差异。
    WhitespaceOnly,
    /// import 排序差异。
    ImportOrder,
}

impl TrivialKind {
    /// 稳定短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::WhitespaceOnly => "whitespace-only",
            Self::ImportOrder => "import-order",
        }
    }
}

impl fmt::Display for TrivialKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// 一个被识别为平凡的冲突 hunk。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrivialConflict {
    /// 仓库相对路径。
    pub path: String,
    /// 冲突 hunk id。
    pub hunk_id: usize,
    /// 平凡类型。
    pub kind: TrivialKind,
    /// 建议选择（仍需用户逐 hunk 审核 / 接受）。
    pub suggested_choice: HunkChoice,
    /// 面向用户的一行摘要。
    pub summary: String,
}

/// 平凡冲突与剩余（需 AI / 人工）hunk 的切分结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrivialSplit {
    /// 平凡冲突队列项（按 hunk 顺序）。
    pub trivial: Vec<TrivialConflict>,
    /// 留给 AI / 人工处理的冲突 hunk（保持原顺序）。
    pub remaining_hunks: Vec<ConflictHunk>,
}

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

fn slice_range(text: Option<&str>, range: &Range<usize>) -> Option<String> {
    let text = text?;
    let lines = split_lines(text);
    let start = range.start.min(lines.len());
    let end = range.end.min(lines.len()).max(start);
    let mut out = String::new();
    for line in &lines[start..end] {
        out.push_str(line);
    }
    Some(out)
}

fn strip_whitespace(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

fn trimmed_non_empty_lines(block: &str) -> Vec<&str> {
    block
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

fn is_import_line(line: &str) -> bool {
    line.starts_with("use ")
        || line.starts_with("pub use ")
        || line.starts_with("import ")
        || (line.starts_with("from ") && line.contains(" import "))
        || line.starts_with("#include")
        || line.starts_with("using ")
        || line.starts_with("extern crate ")
        || line.starts_with("require(")
        || (line.starts_with("const ") && line.contains("require("))
        || line.starts_with("@import")
}

fn import_order_choice(ours: &str, theirs: &str) -> Option<HunkChoice> {
    let ours_lines = trimmed_non_empty_lines(ours);
    let theirs_lines = trimmed_non_empty_lines(theirs);
    if ours_lines.is_empty() || theirs_lines.is_empty() {
        return None;
    }
    if !ours_lines.iter().all(|line| is_import_line(line))
        || !theirs_lines.iter().all(|line| is_import_line(line))
    {
        return None;
    }
    let mut ours_sorted = ours_lines.clone();
    let mut theirs_sorted = theirs_lines.clone();
    ours_sorted.sort_unstable();
    theirs_sorted.sort_unstable();
    if ours_sorted != theirs_sorted {
        return None;
    }
    if ours_lines == theirs_lines {
        return None;
    }
    if ours_lines.len() <= 1 {
        return None;
    }
    let newline = if ours.contains("\r\n") || theirs.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut merged = String::new();
    let mut previous: Option<&str> = None;
    for line in ours_sorted {
        if previous == Some(line) {
            continue;
        }
        merged.push_str(line);
        merged.push_str(newline);
        previous = Some(line);
    }
    Some(HunkChoice::Manual(merged))
}

/// 判断单个冲突 hunk 是否平凡；平凡时返回建议（仅建议，不自动应用）。
pub fn classify_trivial(file: &ThreeWayFile, hunk: &ConflictHunk) -> Option<TrivialConflict> {
    let ours = slice_range(file.ours.as_deref(), &hunk.ours_range)?;
    let theirs = slice_range(file.theirs.as_deref(), &hunk.theirs_range)?;
    if ours == theirs {
        return None;
    }
    if strip_whitespace(&ours) == strip_whitespace(&theirs) {
        return Some(TrivialConflict {
            path: file.path.clone(),
            hunk_id: hunk.id,
            kind: TrivialKind::WhitespaceOnly,
            suggested_choice: HunkChoice::Ours,
            summary: "仅空白/换行差异，建议保留 ours".to_string(),
        });
    }
    if let Some(choice) = import_order_choice(&ours, &theirs) {
        return Some(TrivialConflict {
            path: file.path.clone(),
            hunk_id: hunk.id,
            kind: TrivialKind::ImportOrder,
            suggested_choice: choice,
            summary: "import 排序差异，建议按字典序合并".to_string(),
        });
    }
    None
}

/// 把冲突 hunk 切分为平凡队列与剩余 hunk（保持原顺序）。
pub fn split_trivial_conflicts(file: &ThreeWayFile, hunks: &[ConflictHunk]) -> TrivialSplit {
    let mut trivial = Vec::new();
    let mut remaining_hunks = Vec::new();
    for hunk in hunks {
        match classify_trivial(file, hunk) {
            Some(conflict) => trivial.push(conflict),
            None => remaining_hunks.push(hunk.clone()),
        }
    }
    TrivialSplit {
        trivial,
        remaining_hunks,
    }
}

/// 只返回平凡冲突列表。
pub fn collect_trivial_conflicts(
    file: &ThreeWayFile,
    hunks: &[ConflictHunk],
) -> Vec<TrivialConflict> {
    split_trivial_conflicts(file, hunks).trivial
}

/// 平凡冲突队列状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueState {
    /// 尚未开始。
    Idle,
    /// 审核进行中。
    Running,
    /// 已暂停（当前项保持可见）。
    Paused,
    /// 全部项已处理或用户跳过。
    Completed,
}

impl QueueState {
    /// 稳定短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Completed => "completed",
        }
    }
}

/// 队列单项状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueItemState {
    /// 尚未到达。
    Pending,
    /// 当前待审核项。
    Current,
    /// 用户跳过。
    Skipped,
    /// 用户接受/解决。
    Resolved,
}

/// 审核队列项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueItem {
    /// 平凡冲突。
    pub conflict: TrivialConflict,
    /// 当前状态。
    pub state: QueueItemState,
}

/// 队列非法状态转换。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueError {
    /// 当前状态下不允许执行该动作。
    InvalidTransition {
        /// 当前状态。
        state: QueueState,
        /// 被拒绝的动作名。
        action: &'static str,
    },
}

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTransition { state, action } => {
                write!(f, "队列当前状态 {} 不允许动作 {action}", state.label())
            }
        }
    }
}

impl std::error::Error for QueueError {}

/// 「先解决平凡冲突」逐 hunk 审核队列（可暂停 / 跳过）。
///
/// 状态机：
/// - `Idle --start--> Running`（空队列直接 `Completed`）；
/// - `Running <--resume/--pause--> Paused`（暂停时当前项保持可见）；
/// - 只有 `Running` 状态允许 `skip` / `accept`，处理完最后一项后进入 `Completed`；
/// - 其他转换返回 [`QueueError::InvalidTransition`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrivialQueue {
    items: Vec<QueueItem>,
    cursor: usize,
    state: QueueState,
}

impl TrivialQueue {
    /// 以平凡冲突列表构造队列（初始 `Idle`）。
    pub fn new(conflicts: Vec<TrivialConflict>) -> Self {
        let items = conflicts
            .into_iter()
            .map(|conflict| QueueItem {
                conflict,
                state: QueueItemState::Pending,
            })
            .collect();
        Self {
            items,
            cursor: 0,
            state: QueueState::Idle,
        }
    }

    /// 全部队列项。
    pub fn items(&self) -> &[QueueItem] {
        &self.items
    }

    /// 当前状态。
    pub fn state(&self) -> QueueState {
        self.state
    }

    /// 当前游标（已完成/跳过项数）。
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// 尚未处理的项数。
    pub fn remaining(&self) -> usize {
        match self.state {
            QueueState::Idle | QueueState::Running | QueueState::Paused => {
                self.items.len().saturating_sub(self.cursor)
            }
            QueueState::Completed => 0,
        }
    }

    /// 开始审核队列。
    pub fn start(&mut self) -> Result<(), QueueError> {
        if self.state != QueueState::Idle {
            return Err(QueueError::InvalidTransition {
                state: self.state,
                action: "start",
            });
        }
        if self.items.is_empty() {
            self.state = QueueState::Completed;
            return Ok(());
        }
        self.state = QueueState::Running;
        self.items[0].state = QueueItemState::Current;
        Ok(())
    }

    /// 当前待审核项（`Running` / `Paused` 时可用）。
    pub fn current(&self) -> Option<&TrivialConflict> {
        if matches!(self.state, QueueState::Running | QueueState::Paused) {
            self.items.get(self.cursor).map(|item| &item.conflict)
        } else {
            None
        }
    }

    /// 暂停（仅 `Running` 合法）。
    pub fn pause(&mut self) -> Result<(), QueueError> {
        if self.state != QueueState::Running {
            return Err(QueueError::InvalidTransition {
                state: self.state,
                action: "pause",
            });
        }
        self.state = QueueState::Paused;
        Ok(())
    }

    /// 恢复（仅 `Paused` 合法）。
    pub fn resume(&mut self) -> Result<(), QueueError> {
        if self.state != QueueState::Paused {
            return Err(QueueError::InvalidTransition {
                state: self.state,
                action: "resume",
            });
        }
        self.state = QueueState::Running;
        Ok(())
    }

    /// 跳过当前项（仅 `Running` 合法）；返回被跳过的冲突。
    pub fn skip(&mut self) -> Result<Option<TrivialConflict>, QueueError> {
        self.advance(QueueItemState::Skipped, "skip")
    }

    /// 接受/解决当前项（仅 `Running` 合法）；返回该项冲突供调用方应用建议。
    pub fn accept(&mut self) -> Result<Option<TrivialConflict>, QueueError> {
        self.advance(QueueItemState::Resolved, "accept")
    }

    fn advance(
        &mut self,
        final_state: QueueItemState,
        action: &'static str,
    ) -> Result<Option<TrivialConflict>, QueueError> {
        if self.state != QueueState::Running {
            return Err(QueueError::InvalidTransition {
                state: self.state,
                action,
            });
        }
        let Some(item) = self.items.get_mut(self.cursor) else {
            self.state = QueueState::Completed;
            return Ok(None);
        };
        item.state = final_state;
        let conflict = item.conflict.clone();
        self.cursor += 1;
        if self.cursor >= self.items.len() {
            self.state = QueueState::Completed;
        } else {
            self.items[self.cursor].state = QueueItemState::Current;
        }
        Ok(Some(conflict))
    }
}
