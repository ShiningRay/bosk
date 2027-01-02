//! 冲突解决面板（issue #94 / docs/plan.md §7 Phase 2 / §10.6 手动部分）。
//!
//! # 展示层：GPUI Kit `DiffConflict`
//!
//! GPUI Kit 1.2.0 的 `DiffConflict`（`gpui_kit::component::diff::DiffConflict`）
//! 是**工作区冲突标记文件**的解析结果：`DiffFile::parse_conflicts(path, text)`
//! 解析 `<<<<<<<` / `|||||||` / `=======` / `>>>>>>>`（含 diff3 base 段）并把
//! 每个冲突的 current/base/incoming 行区间与标签以 `DiffConflict` 暴露；
//! `DiffState::resolve_conflict` 驱动组件内置的冲突标题与 Accept 按钮。
//!
//! 本面板的权威数据来自 `conflict` crate（index stage 1/2/3 的三方内容 +
//! `analyze_three_way` 的稳定 hunk 模型），而不是工作区的冲突标记文件：
//! 因此展示层用 [`build_diff3_text`] 把 `ThreeWayFile` + hunk 段序列渲染成
//! 一份 **diff3 冲突标记文档**（ours/base/theirs 标签来自 `side_labels`），
//! 再交给 `DiffFile::parse_conflicts` 解析为 `DiffFile` / `DiffConflict` 并
//! 交给 [`AppDiff`]（GPUI Kit `Diff` 组件壳）渲染。这样：
//! - 三方可视化（base / ours / theirs）与标签完全由 GPUI Kit `DiffConflict`
//!   承载，rebase 下显示「当前(HEAD/upstream)」/「传入(rebase 源)」；
//! - 逐 hunk 选择以 `conflict::HunkChoice` 为唯一事实来源；
//! - 组件内置 Accept current/incoming/both 按钮的 `DiffEvent::ConflictResolved`
//!   会回写到 `HunkChoice`（Ours / Theirs / BothOursThenTheirs）；本面板的
//!   选择按钮也会 `DiffState::resolve_conflict` 同步组件内部状态；
//! - 最终文件组装**只**用 `conflict::resolve_file`（`HunkChoice::Manual`
//!   的任意手改文本在 `DiffConflictResolution` 中没有对应枚举，故 Manual
//!   时组件内保持未解决标记，由下方「组装结果」预览与落盘呈现）。
//!
//! # 显式操作（红线）
//!
//! - 选择 hunk / 手动编辑只更新内存状态，**不写文件、不 stage、不 continue**；
//! - 「写入工作区（不暂存）」→ `apply_resolved_file`（只写工作区/删除文件）；
//! - 「标记已解决（git add）」→ 同一按钮点击内 `apply_resolved_file` +
//!   显式 `stage_resolved`（`git add -- path`）；
//! - 「Continue」→ 显式 `continue_operation`；「Abort」→ 显式
//!   `abort_operation`；两者在面板工具栏**始终可见**（无进行中操作时禁用）；
//! - 任何路径都**不会自动 add / 自动 continue**。
//!
//! # 与 batch-engine Quick Sync 的联动
//!
//! 后台刷新线程顺带读取 `batch_engine::sync_state(repo)`（纯文件读，无 git
//! 子进程）：若持久化状态为 `SyncState::Conflict` / `SyncState::PopConflict`，
//! 面板顶部横幅展示「Quick Sync 冲突：rebase 停在 …，stash 保留中」。
//! 说明：Quick Sync 的 `continue_sync` 还包含 rebase 之后的 push/stash pop
//! 收尾；当前冲突面板的 Continue 按钮按要求只调用 `conflict` 的
//! `continue_operation`，Quick Sync 收尾接线（在完成 Continue 后调用
//! `batch_engine::continue_sync`）留待 Quick Sync UI 握手位置落地后的后续
//! issue（不改动 batch-engine / sync-scheduler）。
//!
//! # 数据流（0 主线程 IO）
//!
//! - 仓库状态检测（`detect_conflict_state` + `list_conflicts` + Quick Sync
//!   状态读）在后台线程执行，主线程泵轮询结果并限频自动刷新；
//! - 三方内容读取（`read_three_way_file_from_entry`，≤512 KiB 保护）在选中
//!   文件时同步加载（单文件小 blob，失败转错误提示）；
//! - apply / stage / continue / abort 在后台线程执行，结果回主线程展示。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ai_resolver::{QueueState, classify_trivial};
use conflict::{
    AutoMergeSide, ConflictEntry, ConflictState, DEFAULT_MAX_BLOB_BYTES, HunkChoice, MergeSegment,
    OperationKind, ResolvedFile, SideLabels, ThreeWayFile, abort_operation, analyze_three_way,
    apply_resolved_file, continue_operation, detect_conflict_state, list_conflicts,
    read_three_way_file_from_entry, resolve_file, side_labels, stage_resolved,
};
use gpui_kit::component::diff::{DiffConflictResolution, DiffEvent, DiffFile, DiffFileStatus};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::list::{List, ListState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, TestSupportExt as _, WeakEntity, Window, div, px, rgb,
};

use crate::ai_conflict::{
    AiPanelController, AiRequestScope, AiReviewDecision, queue_item_state_label,
    suggestion_summary_text,
};
use crate::ai_settings::ai_runtime_state;
use crate::commit_graph::CommitGraphSession;
use crate::diff_view::AppDiff;
use crate::panels::ConflictPanel;
use crate::virtual_list::{RowProvider, VirtualListDelegate, virtual_list_state};

/// 冲突文件列表行高（逻辑像素；虚拟 List 固定行高）。
pub const CONFLICT_FILE_ROW_HEIGHT: f32 = 24.0;
/// 冲突操作/刷新在飞时的泵轮询间隔。
const CONFLICT_POLL_BUSY: Duration = Duration::from_millis(20);
/// 空闲时的泵轮询间隔。
const CONFLICT_POLL_IDLE: Duration = Duration::from_millis(80);
/// 自动刷新间隔（外部 git 操作 / 其他面板改变仓库状态时跟随）。
const CONFLICT_AUTO_REFRESH: Duration = Duration::from_millis(400);
/// 组装结果预览最大展示字符数（避免超大文件撑爆单次视图构建）。
const PREVIEW_MAX_CHARS: usize = 4000;

/// 没有进行中操作标记时的三方标签（典型：Quick Sync stash pop 冲突，
/// git 不写 MERGE_HEAD/rebase-* 标记）。
const FALLBACK_LABELS: SideLabels = SideLabels {
    base: "共同祖先(base)",
    ours: "当前(HEAD)",
    theirs: "传入(冲突源)",
};

// ---------------------------------------------------------------------------
// 纯数据模型
// ---------------------------------------------------------------------------

/// 冲突面板一次刷新得到的仓库快照。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConflictSnapshot {
    /// 进行中的 git 操作（merge / rebase / cherry-pick / revert）；无标记时为 None。
    pub operation: Option<ConflictState>,
    /// 未合并条目（`git ls-files -u -z`：path + stage 1/2/3 是否存在）。
    pub entries: Vec<ConflictEntry>,
    /// Quick Sync 持久化冲突状态的可读摘要（batch-engine）。
    pub quick_sync_label: Option<String>,
}

impl ConflictSnapshot {
    /// 是否存在需要展示的冲突/进行中操作。
    pub fn has_conflict(&self) -> bool {
        self.operation.is_some() || !self.entries.is_empty()
    }
}

/// 单个冲突 hunk 的用户动作（映射到 `conflict::HunkChoice`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HunkAction {
    /// 采用 ours（rebase 下为当前 HEAD / upstream）。
    Ours,
    /// 采用 theirs（rebase 下为被重放的提交来源）。
    Theirs,
    /// 先 ours 后 theirs 拼接。
    BothOursThenTheirs,
    /// 先 theirs 后 ours 拼接。
    BothTheirsThenOurs,
    /// 手改文本（由手动编辑框输入）。
    Manual,
}

impl HunkAction {
    /// 稳定短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Ours => "ours",
            Self::Theirs => "theirs",
            Self::BothOursThenTheirs => "both-ours-then-theirs",
            Self::BothTheirsThenOurs => "both-theirs-then-ours",
            Self::Manual => "manual",
        }
    }
}

/// 后台动作类别（结果展示/测试断言用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictActionKind {
    /// 仅写工作区（不 stage）。
    Apply,
    /// 写工作区 + 显式 `git add`。
    Stage,
    /// 显式 `continue_operation`。
    Continue,
    /// 显式 `abort_operation`。
    Abort,
}

impl ConflictActionKind {
    /// 中文动作名（通知/错误前缀）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Apply => "写入工作区",
            Self::Stage => "标记已解决（git add）",
            Self::Continue => "Continue",
            Self::Abort => "Abort",
        }
    }
}

/// 冲突面板给 Workbench 顶部横幅用的摘要（活动仓库有冲突时为 Some）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictBanner {
    /// 进行中的操作类型（无标记的 stash pop 冲突为 None）。
    pub operation: Option<OperationKind>,
    /// 未合并条目数。
    pub conflict_count: usize,
    /// 关联的 Quick Sync 冲突状态是否存在。
    pub quick_sync: bool,
}

impl ConflictBanner {
    /// 横幅文案。
    pub fn summary(&self) -> String {
        let count = if self.conflict_count == 0 {
            "冲突文件已全部暂存".to_string()
        } else {
            format!("{} 个冲突文件", self.conflict_count)
        };
        match self.operation {
            Some(kind) => format!(
                "冲突进行中：{} · {} — 打开冲突面板处理（Abort 始终可用）",
                kind.label(),
                count
            ),
            None => format!(
                "检测到未合并冲突（无 merge/rebase 操作标记，可能来自 stash pop）· {} — 打开冲突面板处理",
                count
            ),
        }
    }
}

/// `DiffConflict` 的可比较快照（测试断言标签 / 行区间用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffConflictInfo {
    /// 工作文件行区间（1-based，含标记行）。
    pub lines: std::ops::Range<usize>,
    /// current（ours）源行区间。
    pub current_lines: std::ops::Range<usize>,
    /// base 源行区间（diff3）；两方冲突为 None。
    pub base_lines: Option<std::ops::Range<usize>>,
    /// incoming（theirs）源行区间。
    pub incoming_lines: std::ops::Range<usize>,
    /// 当前侧标签（DiffConflict::current_label）。
    pub current_label: String,
    /// base 标签（DiffConflict::base_label）。
    pub base_label: Option<String>,
    /// 传入侧标签（DiffConflict::incoming_label）。
    pub incoming_label: String,
}

/// `--conflict-demo` 真机演示/截图模式：默认布局展开底 dock 并选中冲突面板。
pub struct ConflictDemoRun {
    /// 预留的驻留时长（毫秒；外部截图/脚本可用）。
    pub hold_ms: u64,
}

impl gpui_kit::Global for ConflictDemoRun {}

// ---------------------------------------------------------------------------
// 纯函数：diff3 展示文档 / 默认手改文本 / 标签
// ---------------------------------------------------------------------------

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

fn push_lines(output: &mut String, lines: &[&str], range: &std::ops::Range<usize>) {
    if let Some(slice) = lines.get(range.clone()) {
        for line in slice {
            output.push_str(line);
        }
    }
}

fn ensure_line_start(output: &mut String) {
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
}

/// 取某个 hunk 在单侧的文本（用于默认手改文本 / 测试期望）。
pub fn hunk_side_text(
    three_way: &ThreeWayFile,
    hunk: &conflict::ConflictHunk,
    side: &str,
) -> String {
    let text = match side {
        "base" => three_way.base.as_deref().unwrap_or(""),
        "theirs" => three_way.theirs.as_deref().unwrap_or(""),
        _ => three_way.ours.as_deref().unwrap_or(""),
    };
    let lines = split_lines(text);
    let range = match side {
        "base" => &hunk.base_range,
        "theirs" => &hunk.theirs_range,
        _ => &hunk.ours_range,
    };
    let mut out = String::new();
    push_lines(&mut out, &lines, range);
    out
}

fn default_manual_text(three_way: &ThreeWayFile, hunk: &conflict::ConflictHunk) -> String {
    hunk_side_text(three_way, hunk, "ours")
}

/// 把 index 三方内容 + hunk 分析渲染成一份 diff3 冲突标记文档，供 GPUI Kit
/// `DiffFile::parse_conflicts` 解析为 `DiffConflict` 展示层。
///
/// 标签来自 [`conflict::side_labels`]（rebase 下明确区分
/// 「当前(HEAD/upstream)」与「传入(rebase 源)」）；`file.base` 缺失（add/add）
/// 时省略 `|||||||` base 段。
pub fn build_diff3_text(file: &ThreeWayFile, labels: SideLabels) -> String {
    let analysis = analyze_three_way(file);
    let base_lines = split_lines(file.base.as_deref().unwrap_or(""));
    let ours_lines = split_lines(file.ours.as_deref().unwrap_or(""));
    let theirs_lines = split_lines(file.theirs.as_deref().unwrap_or(""));
    let mut out = String::new();
    for segment in &analysis.segments {
        match segment {
            MergeSegment::Unchanged { base_range, .. } => {
                push_lines(&mut out, &base_lines, base_range);
            }
            MergeSegment::AutoMerged {
                side,
                ours_range,
                theirs_range,
                ..
            } => match side {
                AutoMergeSide::Ours => push_lines(&mut out, &ours_lines, ours_range),
                AutoMergeSide::Theirs => push_lines(&mut out, &theirs_lines, theirs_range),
                AutoMergeSide::Both => push_lines(&mut out, &ours_lines, ours_range),
            },
            MergeSegment::Conflict(hunk) => {
                ensure_line_start(&mut out);
                out.push_str("<<<<<<< ");
                out.push_str(labels.ours);
                out.push('\n');
                push_lines(&mut out, &ours_lines, &hunk.ours_range);
                if file.base.is_some() {
                    ensure_line_start(&mut out);
                    out.push_str("||||||| ");
                    out.push_str(labels.base);
                    out.push('\n');
                    push_lines(&mut out, &base_lines, &hunk.base_range);
                }
                ensure_line_start(&mut out);
                out.push_str("=======\n");
                push_lines(&mut out, &theirs_lines, &hunk.theirs_range);
                ensure_line_start(&mut out);
                out.push_str(">>>>>>> ");
                out.push_str(labels.theirs);
                out.push('\n');
            }
        }
    }
    out
}

/// hunk 选择的人类可读标签（含 rebase 语义标签）。
pub fn choice_label(choice: &HunkChoice, labels: SideLabels) -> String {
    match choice {
        HunkChoice::Ours => format!("取 {}", labels.ours),
        HunkChoice::Theirs => format!("取 {}", labels.theirs),
        HunkChoice::BothOursThenTheirs => {
            format!("两者都保留（{} → {}）", labels.ours, labels.theirs)
        }
        HunkChoice::BothTheirsThenOurs => {
            format!("两者都保留（{} → {}）", labels.theirs, labels.ours)
        }
        HunkChoice::Manual(text) => format!("手动编辑（{} 字符）", text.chars().count()),
    }
}

fn truncate_preview(text: &str) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(PREVIEW_MAX_CHARS).collect();
    if chars.next().is_some() {
        format!(
            "{collected}\n…（预览已截断，共 {} 字符）",
            text.chars().count()
        )
    } else {
        collected
    }
}

// ---------------------------------------------------------------------------
// 后台任务：刷新 / 动作
// ---------------------------------------------------------------------------

fn quick_sync_label(repo: &Path) -> Option<String> {
    match batch_engine::sync_state(repo) {
        batch_engine::SyncState::Conflict { stash, rebase } => Some(match stash {
            Some(stash) => format!(
                "Quick Sync 冲突：rebase 停在 {}，stash 保留中（{}）",
                rebase.code(),
                stash.message
            ),
            None => format!("Quick Sync 冲突：rebase 停在 {}（无 stash）", rebase.code()),
        }),
        batch_engine::SyncState::PopConflict { stash } => Some(format!(
            "Quick Sync stash pop 冲突：stash 保留中（{}）",
            stash.message
        )),
        _ => None,
    }
}

fn run_refresh(repo: &Path) -> Result<ConflictSnapshot, String> {
    let operation =
        detect_conflict_state(repo).map_err(|err| format!("检测冲突状态失败：{err}"))?;
    let entries = list_conflicts(repo).map_err(|err| format!("列出冲突文件失败：{err}"))?;
    let quick_sync = quick_sync_label(repo);
    Ok(ConflictSnapshot {
        operation,
        entries,
        quick_sync_label: quick_sync,
    })
}

enum ActionRequest {
    ApplyOnly { resolved: ResolvedFile },
    ApplyAndStage { resolved: ResolvedFile },
    Continue { kind: OperationKind },
    Abort { kind: OperationKind },
}

struct ActionOutcome {
    kind: ConflictActionKind,
    path: Option<String>,
    result: Result<String, String>,
}

fn run_action(repo: &Path, request: &ActionRequest) -> Result<String, String> {
    match request {
        ActionRequest::ApplyOnly { resolved } => {
            apply_resolved_file(repo, resolved).map_err(|err| err.to_string())?;
            Ok(format!(
                "已写入工作区（未暂存）：{}；git index 仍为冲突状态，需显式点击「标记已解决（git add）」才暂存",
                resolved.path
            ))
        }
        ActionRequest::ApplyAndStage { resolved } => {
            apply_resolved_file(repo, resolved).map_err(|err| err.to_string())?;
            let outcome = stage_resolved(repo, &resolved.path).map_err(|err| err.to_string())?;
            Ok(format!(
                "已写入工作区并显式暂存（git {}）：{}；未自动 continue——请显式点击 Continue 或 Abort",
                outcome.command_line(),
                resolved.path
            ))
        }
        ActionRequest::Continue { kind } => {
            let outcome = continue_operation(repo, *kind).map_err(|err| err.to_string())?;
            Ok(format!(
                "{} 已完成（git {}）；冲突状态已清除",
                kind.label(),
                outcome.command_line()
            ))
        }
        ActionRequest::Abort { kind } => {
            let outcome = abort_operation(repo, *kind).map_err(|err| err.to_string())?;
            Ok(format!(
                "已中止 {}（git {}）；仓库已恢复",
                kind.label(),
                outcome.command_line()
            ))
        }
    }
}

#[derive(Default)]
struct RefreshJobSlot {
    in_flight: bool,
    result: Option<RefreshResult>,
}

struct RefreshResult {
    started_action_seq: u64,
    result: Result<ConflictSnapshot, String>,
}

#[derive(Default)]
struct ActionJobSlot {
    in_flight: bool,
    result: Option<ActionOutcome>,
}

// ---------------------------------------------------------------------------
// 虚拟冲突文件列表（§8 R3：超过 100 行必须虚拟化）
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ConflictFileShared {
    entries: Arc<Vec<ConflictEntry>>,
    selected: Option<usize>,
}

struct ConflictFileRows {
    shared: Arc<Mutex<ConflictFileShared>>,
    panel: WeakEntity<ConflictPanel>,
}

impl RowProvider for ConflictFileRows {
    fn rows(&self, _cx: &App) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .len()
    }

    fn selected_row(&self) -> Option<usize> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .selected
    }

    fn on_selected(&mut self, row: Option<usize>) {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .selected = row;
    }

    fn on_selected_ctx(
        &mut self,
        row: Option<usize>,
        window: &mut Window,
        cx: &mut Context<ListState<VirtualListDelegate<Self>>>,
    ) {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .selected = row;
        self.panel
            .update(cx, |panel, cx| {
                if let Some(view) = panel.conflict_view_mut() {
                    view.select_file(row, window, cx);
                }
            })
            .ok();
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let (entry, selected) = {
            let shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                shared.entries.get(row).cloned(),
                shared.selected == Some(row),
            )
        };
        let Some(entry) = entry else {
            return div()
                .h(px(CONFLICT_FILE_ROW_HEIGHT))
                .w_full()
                .into_any_element();
        };
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let present: Hsla = rgb(0x2fbf71).into();
        let stage_text = format!(
            "{} · stage1(base)={} · stage2(ours)={} · stage3(theirs)={}",
            entry.path,
            yes_no(entry.base_oid.is_some()),
            yes_no(entry.ours_oid.is_some()),
            yes_no(entry.theirs_oid.is_some()),
        );
        let panel = self.panel.clone();
        h_flex()
            .id(ElementId::Name(SharedString::from(format!(
                "conflict-file-row-{row}"
            ))))
            .test_support()
            .aria_label(stage_text)
            .h(px(CONFLICT_FILE_ROW_HEIGHT))
            .w_full()
            .items_center()
            .gap_1()
            .px_2()
            .text_size(px(11.0))
            .when(selected, |el| el.bg(rgb(0x24304a)))
            .hover(|el| el.bg(rgb(0x1f2937)))
            .on_click(move |_event, window, cx| {
                panel
                    .update(cx, |panel, cx| {
                        if let Some(view) = panel.conflict_view_mut() {
                            view.select_file(Some(row), window, cx);
                        }
                    })
                    .ok();
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(foreground)
                    .child(SharedString::from(entry.path.clone())),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(if entry.base_oid.is_some() {
                        present
                    } else {
                        muted
                    })
                    .child("1"),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(if entry.ours_oid.is_some() {
                        present
                    } else {
                        muted
                    })
                    .child("2"),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(if entry.theirs_oid.is_some() {
                        present
                    } else {
                        muted
                    })
                    .child("3"),
            )
            .into_any_element()
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

// ---------------------------------------------------------------------------
// 当前选中文件的三方加载结果
// ---------------------------------------------------------------------------

struct LoadedConflict {
    entry: ConflictEntry,
    three_way: ThreeWayFile,
    hunks: Vec<conflict::ConflictHunk>,
    labels: SideLabels,
    choices: Vec<Option<HunkChoice>>,
    resolved: Option<ResolvedFile>,
    diff_text: String,
    diff_parse_error: Option<String>,
}

// ---------------------------------------------------------------------------
// ConflictView：面板内容
// ---------------------------------------------------------------------------

/// `ConflictPanel` 的真实内容（issue #94）。
pub struct ConflictView {
    session: Arc<CommitGraphSession>,
    repo_path: PathBuf,
    snapshot: ConflictSnapshot,
    labels: SideLabels,
    selected: Option<usize>,
    loaded: Option<LoadedConflict>,
    app_diff: AppDiff,
    _diff_subscription: Subscription,
    _diff_observe: Subscription,
    manual_input: Entity<TextareaState>,
    _manual_subscription: Subscription,
    manual_hunk: Option<usize>,
    file_shared: Arc<Mutex<ConflictFileShared>>,
    file_list: Entity<ListState<VirtualListDelegate<ConflictFileRows>>>,
    refresh_job: Arc<Mutex<RefreshJobSlot>>,
    action_job: Arc<Mutex<ActionJobSlot>>,
    refreshing: bool,
    refresh_requested: bool,
    acting: bool,
    action_seq: u64,
    last_refresh_started: Instant,
    notice: Option<SharedString>,
    error_message: Option<String>,
    last_action: Option<ConflictActionKind>,
    ai: AiPanelController,
}

impl ConflictView {
    /// 构建冲突面板视图（由 `ConflictPanel::with_entry` 调用）。
    pub(crate) fn new(
        session: Arc<CommitGraphSession>,
        window: &mut Window,
        cx: &mut Context<ConflictPanel>,
    ) -> Self {
        let repo_path = session.repo_path().to_path_buf();
        let app_diff = AppDiff::new(window, cx);
        let diff_subscription = cx.subscribe_in(
            app_diff.entity(),
            window,
            |this, _state, event: &DiffEvent, _window, cx| {
                if let Some(view) = this.conflict_view_mut() {
                    view.on_diff_event(event, cx);
                }
            },
        );
        let diff_observe =
            cx.observe_in(app_diff.entity(), window, |_this, _entity, window, cx| {
                window.refresh();
                cx.notify();
            });
        let manual_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("手动编辑该 hunk 的替换文本（原样插入该 hunk 位置）")
        });
        let manual_subscription = cx.subscribe_in(
            &manual_input,
            window,
            |this, state, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = state.read(cx).value().to_string();
                    if let Some(view) = this.conflict_view_mut() {
                        view.on_manual_input_changed(text, cx);
                    }
                }
            },
        );
        let file_shared: Arc<Mutex<ConflictFileShared>> =
            Arc::new(Mutex::new(ConflictFileShared::default()));
        let file_list = virtual_list_state(
            ConflictFileRows {
                shared: Arc::clone(&file_shared),
                panel: cx.weak_entity(),
            },
            window,
            cx,
        );
        let ai = AiPanelController::new(ai_runtime_state(cx), cx);
        let mut view = Self {
            session,
            repo_path,
            snapshot: ConflictSnapshot::default(),
            labels: FALLBACK_LABELS,
            selected: None,
            loaded: None,
            app_diff,
            _diff_subscription: diff_subscription,
            _diff_observe: diff_observe,
            manual_input,
            _manual_subscription: manual_subscription,
            manual_hunk: None,
            file_shared,
            file_list,
            refresh_job: Arc::new(Mutex::new(RefreshJobSlot::default())),
            action_job: Arc::new(Mutex::new(ActionJobSlot::default())),
            refreshing: false,
            refresh_requested: false,
            acting: false,
            action_seq: 0,
            last_refresh_started: Instant::now(),
            notice: None,
            error_message: None,
            last_action: None,
            ai,
        };
        view.spawn_refresh(cx);
        spawn_conflict_pump(window, cx);
        view
    }

    /// 绑定的会话。
    pub fn session(&self) -> &Arc<CommitGraphSession> {
        &self.session
    }

    /// 面板绑定的仓库路径。
    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    /// 当前冲突快照（操作状态 + 冲突条目 + Quick Sync 摘要）。
    pub fn snapshot(&self) -> &ConflictSnapshot {
        &self.snapshot
    }

    /// 进行中的操作状态（含 rebase 后端类型）；无操作标记时为 None。
    pub fn operation_state(&self) -> Option<&ConflictState> {
        self.snapshot.operation.as_ref()
    }

    /// 进行中的操作类型。
    pub fn operation_kind(&self) -> Option<OperationKind> {
        self.snapshot.operation.as_ref().map(|state| state.kind)
    }

    /// 未合并冲突文件条目列表。
    pub fn entries(&self) -> &[ConflictEntry] {
        &self.snapshot.entries
    }

    /// 当前选中的文件下标。
    pub fn selected_index(&self) -> Option<usize> {
        self.selected
    }

    /// 当前选中的文件路径。
    pub fn selected_path(&self) -> Option<&str> {
        self.loaded
            .as_ref()
            .map(|loaded| loaded.entry.path.as_str())
    }

    /// 当前生效的三方标签（rebase 下来自 `conflict::side_labels`）。
    pub fn labels(&self) -> SideLabels {
        self.labels
    }

    /// Quick Sync 冲突状态摘要（来自 batch-engine 持久化状态）。
    pub fn quick_sync_label(&self) -> Option<&str> {
        self.snapshot.quick_sync_label.as_deref()
    }

    /// 当前选中文件的冲突 hunk 数。
    pub fn hunk_count(&self) -> usize {
        self.loaded.as_ref().map_or(0, |loaded| loaded.hunks.len())
    }

    /// 当前逐 hunk 选择（与 `conflict_hunks` 一一对应）。
    pub fn hunk_choices(&self) -> &[Option<HunkChoice>] {
        self.loaded
            .as_ref()
            .map_or(&[], |loaded| loaded.choices.as_slice())
    }

    /// 当前选中文件的 hunk 列表。
    pub fn conflict_hunks(&self) -> &[conflict::ConflictHunk] {
        self.loaded
            .as_ref()
            .map_or(&[], |loaded| loaded.hunks.as_slice())
    }

    /// `resolve_file` 组装结果（所有 hunk 已选择时为 Some）。
    pub fn resolved_preview(&self) -> Option<&ResolvedFile> {
        self.loaded
            .as_ref()
            .and_then(|loaded| loaded.resolved.as_ref())
    }

    /// 传给 GPUI Kit `DiffFile::parse_conflicts` 的 diff3 展示文档。
    pub fn diff_text(&self) -> Option<&str> {
        self.loaded.as_ref().map(|loaded| loaded.diff_text.as_str())
    }

    /// 当前处于手动编辑模式的 hunk id（None = 未打开手改编辑框）。
    pub fn manual_hunk(&self) -> Option<usize> {
        self.manual_hunk
    }

    /// 手改文本输入框（GPUI 测试聚焦/输入用）。
    pub fn manual_input(&self) -> &Entity<TextareaState> {
        &self.manual_input
    }

    /// GPUI Kit `DiffConflict` 标签 / 区间快照（验证 DiffConflict 被真实使用）。
    pub fn diff_conflicts(&self, cx: &App) -> Vec<DiffConflictInfo> {
        let state = self.app_diff.entity().read(cx);
        let Some(file) = state.files().first() else {
            return Vec::new();
        };
        if file.status() != DiffFileStatus::Conflicted {
            return Vec::new();
        }
        file.conflicts()
            .iter()
            .map(|conflict| DiffConflictInfo {
                lines: conflict.lines(),
                current_lines: conflict.current_lines(),
                base_lines: conflict.base_lines(),
                incoming_lines: conflict.incoming_lines(),
                current_label: conflict.current_label().to_string(),
                base_label: conflict.base_label().map(|label| label.to_string()),
                incoming_label: conflict.incoming_label().to_string(),
            })
            .collect()
    }

    /// `DiffState` 组件内部对某 hunk 的解析状态（同步验证用）。
    pub fn diff_resolution(&self, hunk_ix: usize, cx: &App) -> Option<&'static str> {
        let path = self.selected_path()?;
        let state = self.app_diff.entity().read(cx);
        match state.conflict_resolution(path, hunk_ix)? {
            DiffConflictResolution::Current => Some("current"),
            DiffConflictResolution::Incoming => Some("incoming"),
            DiffConflictResolution::Both => Some("both"),
            _ => Some("other"),
        }
    }

    /// 状态栏文案（操作类型 + 冲突文件数 + 完成/中止提示）。
    pub fn status_text(&self) -> String {
        match self.snapshot.operation.as_ref() {
            Some(state) => {
                let rebase = state
                    .rebase_kind
                    .map(|kind| format!("（{}）", kind.label()))
                    .unwrap_or_default();
                let mut text = format!(
                    "冲突进行中：{}{} · 冲突文件 {} 个",
                    state.kind.label(),
                    rebase,
                    self.snapshot.entries.len()
                );
                if self.snapshot.entries.is_empty() {
                    text.push_str(" · 所有冲突文件已暂存，请显式点击 Continue 或 Abort");
                }
                if self.snapshot.quick_sync_label.is_some() {
                    text.push_str(" · Quick Sync 状态关联");
                }
                text
            }
            None if !self.snapshot.entries.is_empty() => format!(
                "未检测到进行中的 merge/rebase（可能来自 stash pop）· 冲突文件 {} 个",
                self.snapshot.entries.len()
            ),
            None => "当前仓库没有冲突（支持 merge / rebase / cherry-pick / revert）".to_string(),
        }
    }

    /// 工具栏状态徽标文案（merge / rebase / cherry-pick / revert / 无）。
    pub fn kind_badge_text(&self) -> String {
        match self.snapshot.operation.as_ref() {
            Some(state) => match state.rebase_kind {
                Some(kind) => format!("{} · {}", state.kind.label(), kind.label()),
                None => state.kind.label().to_string(),
            },
            None => "无进行中操作".to_string(),
        }
    }

    /// 最近一次通知（成功/进行中提示）。
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// 最近一次错误提示。
    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    /// 最近一次后台动作类别。
    pub fn last_action(&self) -> Option<ConflictActionKind> {
        self.last_action
    }

    /// 是否有后台动作在飞。
    pub fn is_acting(&self) -> bool {
        self.acting
    }

    /// 是否有后台刷新在飞。
    pub fn is_refreshing(&self) -> bool {
        self.refreshing
    }

    /// 活动仓库冲突横幅摘要（Workbench 顶部横幅用）。
    pub fn banner(&self) -> Option<ConflictBanner> {
        if !self.snapshot.has_conflict() {
            return None;
        }
        Some(ConflictBanner {
            operation: self.snapshot.operation.as_ref().map(|state| state.kind),
            conflict_count: self.snapshot.entries.len(),
            quick_sync: self.snapshot.quick_sync_label.is_some(),
        })
    }

    fn effective_labels(&self) -> SideLabels {
        match self.snapshot.operation.as_ref().map(|state| state.kind) {
            Some(kind) => side_labels(kind),
            None => FALLBACK_LABELS,
        }
    }

    /// 手动触发一次后台刷新（若已有刷新在飞则排队一次）。
    pub fn refresh_now(&mut self, cx: &mut Context<ConflictPanel>) {
        self.spawn_refresh(cx);
    }

    fn spawn_refresh(&mut self, cx: &mut Context<ConflictPanel>) {
        if self.refreshing {
            self.refresh_requested = true;
            return;
        }
        self.refreshing = true;
        self.refresh_requested = false;
        self.last_refresh_started = Instant::now();
        let seq = self.action_seq;
        {
            let mut slot = self
                .refresh_job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.in_flight = true;
            slot.result = None;
        }
        let repo = self.repo_path.clone();
        let job = Arc::clone(&self.refresh_job);
        let spawned = std::thread::Builder::new()
            .name("bosk-conflict-refresh".into())
            .spawn(move || {
                let result = run_refresh(&repo);
                let mut slot = job.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                slot.result = Some(RefreshResult {
                    started_action_seq: seq,
                    result,
                });
            });
        if let Err(error) = spawned {
            self.refreshing = false;
            self.error_message = Some(format!("无法启动冲突刷新线程：{error}"));
            let mut slot = self
                .refresh_job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.in_flight = false;
            slot.result = None;
        }
        cx.notify();
    }

    /// 取回后台刷新结果并应用到视图；有结果返回 true（测试与泵共用）。
    pub fn poll_refresh(&mut self, window: &mut Window, cx: &mut Context<ConflictPanel>) -> bool {
        let (result, in_flight) = {
            let mut slot = self
                .refresh_job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let result = slot.result.take();
            if result.is_some() {
                slot.in_flight = false;
            }
            (result, slot.in_flight)
        };
        self.refreshing = in_flight;
        let Some(RefreshResult {
            started_action_seq,
            result,
        }) = result
        else {
            return false;
        };
        let stale = started_action_seq < self.action_seq;
        if !stale {
            self.apply_refresh(result, window, cx);
        }
        if (self.refresh_requested || stale) && !self.refreshing {
            self.refresh_requested = false;
            self.spawn_refresh(cx);
        }
        !stale
    }

    fn apply_refresh(
        &mut self,
        result: Result<ConflictSnapshot, String>,
        window: &mut Window,
        cx: &mut Context<ConflictPanel>,
    ) {
        let snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.error_message = Some(error);
                self.snapshot = ConflictSnapshot::default();
                self.labels = FALLBACK_LABELS;
                self.selected = None;
                self.clear_loaded(cx);
                self.sync_file_list(cx);
                cx.notify();
                return;
            }
        };
        let prev_path = self.loaded.as_ref().map(|loaded| loaded.entry.path.clone());
        let prev_kind = self.snapshot.operation.as_ref().map(|state| state.kind);
        let new_kind = snapshot.operation.as_ref().map(|state| state.kind);
        let kind_changed = prev_kind != new_kind;
        self.snapshot = snapshot;
        self.labels = self.effective_labels();
        if let Some(path) = prev_path {
            if let Some(ix) = self
                .snapshot
                .entries
                .iter()
                .position(|entry| entry.path == path)
            {
                let entry_changed = self
                    .loaded
                    .as_ref()
                    .is_some_and(|loaded| loaded.entry != self.snapshot.entries[ix]);
                self.selected = Some(ix);
                if entry_changed || kind_changed {
                    self.load_selected(window, cx);
                }
            } else if self.snapshot.entries.is_empty() {
                self.selected = None;
                self.clear_loaded(cx);
            } else {
                self.selected = Some(0);
                self.load_selected(window, cx);
            }
        } else if !self.snapshot.entries.is_empty() {
            self.selected = Some(0);
            self.load_selected(window, cx);
        } else {
            self.selected = None;
            self.clear_loaded(cx);
        }
        if !self.snapshot.has_conflict() {
            self.selected = None;
            self.clear_loaded(cx);
        }
        self.sync_file_list(cx);
        cx.notify();
    }

    fn sync_file_list(&mut self, cx: &mut Context<ConflictPanel>) {
        {
            let mut shared = self
                .file_shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            shared.entries = Arc::new(self.snapshot.entries.clone());
            shared.selected = self.selected;
        }
        self.file_list.update(cx, |_, cx| cx.notify());
    }

    fn clear_loaded(&mut self, cx: &mut Context<ConflictPanel>) {
        self.loaded = None;
        self.manual_hunk = None;
        self.app_diff.clear(cx);
        self.ai.clear_file_state();
    }

    fn on_diff_event(&mut self, event: &DiffEvent, cx: &mut Context<ConflictPanel>) {
        if let DiffEvent::ConflictResolved(_path, ix) = event {
            let Some(loaded) = self.loaded.as_ref() else {
                return;
            };
            let path = loaded.entry.path.clone();
            let ix = *ix;
            if ix >= loaded.choices.len() {
                return;
            }
            let resolution = self
                .app_diff
                .entity()
                .read(cx)
                .conflict_resolution(&path, ix);
            let choice = match resolution {
                Some(DiffConflictResolution::Current) => Some(HunkChoice::Ours),
                Some(DiffConflictResolution::Incoming) => Some(HunkChoice::Theirs),
                Some(DiffConflictResolution::Both) => Some(HunkChoice::BothOursThenTheirs),
                _ => None,
            };
            let labels = self.labels;
            if let Some(loaded) = self.loaded.as_mut() {
                loaded.choices[ix] = choice.clone();
                self.recompute_preview();
                if let Some(choice) = choice {
                    self.notice = Some(SharedString::from(format!(
                        "已从 Diff 冲突标题同步 Hunk #{ix}：{}",
                        choice_label(&choice, labels)
                    )));
                }
            }
            cx.notify();
        }
    }

    fn on_manual_input_changed(&mut self, text: String, cx: &mut Context<ConflictPanel>) {
        let Some(hunk_id) = self.manual_hunk else {
            return;
        };
        if let Some(loaded) = self.loaded.as_mut()
            && hunk_id < loaded.choices.len()
        {
            loaded.choices[hunk_id] = Some(HunkChoice::Manual(text));
            self.recompute_preview();
            self.ai.note_choice_overridden(hunk_id);
            cx.notify();
        }
    }

    fn recompute_preview(&mut self) {
        let Some(loaded) = self.loaded.as_mut() else {
            return;
        };
        if loaded.choices.iter().all(|choice| choice.is_some()) {
            let choices: Vec<HunkChoice> = loaded
                .choices
                .iter()
                .filter_map(|choice| choice.clone())
                .collect();
            loaded.resolved = Some(resolve_file(&loaded.three_way, &choices));
        } else {
            loaded.resolved = None;
        }
    }

    /// 选中文件列表中的某一行（None = 清空选择）；测试与列表点击共用。
    pub fn select_file(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<ConflictPanel>,
    ) {
        let valid = index.filter(|ix| *ix < self.snapshot.entries.len());
        self.selected = valid;
        {
            let mut shared = self
                .file_shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            shared.selected = valid;
        }
        self.load_selected(window, cx);
        cx.notify();
    }

    fn load_selected(&mut self, window: &mut Window, cx: &mut Context<ConflictPanel>) {
        let Some(ix) = self.selected else {
            self.clear_loaded(cx);
            cx.notify();
            return;
        };
        let Some(entry) = self.snapshot.entries.get(ix).cloned() else {
            self.clear_loaded(cx);
            cx.notify();
            return;
        };
        match read_three_way_file_from_entry(&self.repo_path, &entry, DEFAULT_MAX_BLOB_BYTES) {
            Ok(three_way) => {
                self.ai.clear_file_state();
                let analysis = analyze_three_way(&three_way);
                let labels = self.effective_labels();
                let diff_text = build_diff3_text(&three_way, labels);
                let (diff_file, diff_parse_error) =
                    match DiffFile::parse_conflicts(entry.path.clone(), &diff_text) {
                        Ok(file) => (file, None),
                        Err(error) => (
                            DiffFile::unchanged(entry.path.clone(), &diff_text),
                            Some(error.to_string()),
                        ),
                    };
                self.app_diff.set_files(vec![diff_file], false, cx);
                self.manual_hunk = None;
                self.manual_input.update(cx, |state, cx| {
                    state.set_value(SharedString::default(), window, cx);
                });
                let hunk_count = analysis.hunks.len();
                self.loaded = Some(LoadedConflict {
                    entry,
                    three_way,
                    hunks: analysis.hunks,
                    labels,
                    choices: vec![None; hunk_count],
                    resolved: None,
                    diff_text,
                    diff_parse_error,
                });
                self.recompute_preview();
            }
            Err(error) => {
                self.loaded = None;
                self.manual_hunk = None;
                self.app_diff.clear(cx);
                self.ai.clear_file_state();
                self.error_message = Some(format!("读取三方内容失败：{error}"));
            }
        }
        cx.notify();
    }

    /// 把 `HunkChoice` 写入内存选择并同步组装预览与 `DiffState`（**绝不写文件、
    /// 不 stage、不 continue**）。手动编辑框开关由调用方控制。
    fn apply_hunk_choice_core(
        &mut self,
        hunk_id: usize,
        choice: HunkChoice,
        cx: &mut Context<ConflictPanel>,
    ) {
        let path = match self.loaded.as_ref() {
            Some(loaded) if hunk_id < loaded.hunks.len() && hunk_id < loaded.choices.len() => {
                loaded.entry.path.clone()
            }
            _ => return,
        };
        if let Some(loaded) = self.loaded.as_mut()
            && let Some(slot) = loaded.choices.get_mut(hunk_id)
        {
            *slot = Some(choice.clone());
        }
        self.recompute_preview();
        let resolution = match &choice {
            HunkChoice::Ours => Some(DiffConflictResolution::Current),
            HunkChoice::Theirs => Some(DiffConflictResolution::Incoming),
            HunkChoice::BothOursThenTheirs | HunkChoice::BothTheirsThenOurs => {
                Some(DiffConflictResolution::Both)
            }
            HunkChoice::Manual(_) => None,
        };
        self.app_diff.entity().update(cx, |state, cx| {
            state.resolve_conflict(&path, hunk_id, resolution, cx);
        });
        self.error_message = None;
    }

    /// 为指定 hunk 选择解决方式（`HunkAction::Manual` 进入手动编辑模式）。
    pub fn choose_hunk(
        &mut self,
        hunk_id: usize,
        action: HunkAction,
        window: &mut Window,
        cx: &mut Context<ConflictPanel>,
    ) {
        let labels = self
            .loaded
            .as_ref()
            .map_or(self.labels, |loaded| loaded.labels);
        let Some(loaded) = self.loaded.as_ref() else {
            return;
        };
        if hunk_id >= loaded.hunks.len() {
            return;
        }
        let manual_default = if matches!(action, HunkAction::Manual) {
            match loaded.choices.get(hunk_id) {
                Some(Some(HunkChoice::Manual(text))) => text.clone(),
                _ => default_manual_text(&loaded.three_way, &loaded.hunks[hunk_id]),
            }
        } else {
            String::new()
        };
        let choice = match action {
            HunkAction::Ours => HunkChoice::Ours,
            HunkAction::Theirs => HunkChoice::Theirs,
            HunkAction::BothOursThenTheirs => HunkChoice::BothOursThenTheirs,
            HunkAction::BothTheirsThenOurs => HunkChoice::BothTheirsThenOurs,
            HunkAction::Manual => HunkChoice::Manual(manual_default.clone()),
        };
        self.apply_hunk_choice_core(hunk_id, choice.clone(), cx);
        self.ai.note_choice_overridden(hunk_id);
        if matches!(action, HunkAction::Manual) {
            self.manual_hunk = Some(hunk_id);
            self.manual_input.update(cx, |state, cx| {
                state.set_value(SharedString::from(manual_default), window, cx);
            });
        } else if self.manual_hunk == Some(hunk_id) {
            self.manual_hunk = None;
        }
        self.notice = Some(SharedString::from(format!(
            "Hunk #{hunk_id} 已选择：{}",
            choice_label(&choice, labels)
        )));
        cx.notify();
    }

    /// 程序化设置当前手动编辑 hunk 的文本（测试 / 恢复路径）。
    pub fn set_manual_text(
        &mut self,
        text: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<ConflictPanel>,
    ) {
        let Some(hunk_id) = self.manual_hunk else {
            return;
        };
        let text = text.into();
        if let Some(loaded) = self.loaded.as_mut()
            && hunk_id < loaded.choices.len()
        {
            loaded.choices[hunk_id] = Some(HunkChoice::Manual(text.clone()));
        }
        self.recompute_preview();
        self.manual_input.update(cx, |state, cx| {
            state.set_value(SharedString::from(text), window, cx);
        });
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // AI 冲突合并（issue #133）：建议、同意、Accept / Reject / 手改、平凡队列
    // -----------------------------------------------------------------------

    /// AI 面板状态控制器（测试读取建议 / 审核状态 / 同意框 / 回退 / 平凡队列）。
    pub fn ai(&self) -> &AiPanelController {
        &self.ai
    }

    /// 当前是否显示 AI 解决按钮（provider 未配置/不可用时为 false）。
    pub fn ai_buttons_visible(&self) -> bool {
        self.ai.is_available()
    }

    /// 为当前选中文件的指定 hunk 请求 AI 建议（仅建议，不写文件不 add）。
    pub fn request_ai_hunk(&mut self, hunk_id: usize, cx: &mut Context<ConflictPanel>) -> bool {
        self.ai.refresh_status(cx);
        if !self.ai.is_available() {
            return false;
        }
        let Some((three_way, file_path, target)) = self.loaded.as_ref().and_then(|loaded| {
            let target: Vec<_> = loaded
                .hunks
                .iter()
                .filter(|hunk| hunk.id == hunk_id)
                .cloned()
                .collect();
            if target.is_empty() {
                None
            } else {
                Some((loaded.three_way.clone(), loaded.entry.path.clone(), target))
            }
        }) else {
            return false;
        };
        let repo_key = self.repo_path.to_string_lossy().into_owned();
        let ok = self.ai.request_hunks(
            &repo_key,
            &file_path,
            &three_way,
            target,
            AiRequestScope::Hunk(hunk_id),
            cx,
        );
        if ok && self.ai.consent_prompt().is_some() {
            self.notice = Some(SharedString::from(
                "首次使用 AI 冲突合并需明确同意：确认发送范围后才发送请求",
            ));
        }
        cx.notify();
        ok
    }

    /// 为当前选中文件的全部冲突 hunk 请求 AI 建议。
    pub fn request_ai_all(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        self.request_ai_for_hunk_set(false, cx)
    }

    /// 平凡队列完成后，将剩余（未被队列处理/接受的非平凡）hunk 交 AI 建议。
    pub fn request_ai_remaining_after_trivial(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        self.request_ai_for_hunk_set(true, cx)
    }

    fn request_ai_for_hunk_set(
        &mut self,
        remaining_only: bool,
        cx: &mut Context<ConflictPanel>,
    ) -> bool {
        self.ai.refresh_status(cx);
        if !self.ai.is_available() {
            return false;
        }
        let Some(loaded) = self.loaded.as_ref() else {
            return false;
        };
        let three_way = loaded.three_way.clone();
        let all_hunks = loaded.hunks.clone();
        let file_path = loaded.entry.path.clone();
        let ids: Vec<usize> = if remaining_only {
            self.ai.non_trivial_hunks(&all_hunks)
        } else {
            all_hunks.iter().map(|hunk| hunk.id).collect()
        };
        let target: Vec<_> = all_hunks
            .into_iter()
            .filter(|hunk| ids.contains(&hunk.id))
            .collect();
        let repo_key = self.repo_path.to_string_lossy().into_owned();
        let ok = self.ai.request_hunks(
            &repo_key,
            &file_path,
            &three_way,
            target,
            AiRequestScope::Hunks(ids),
            cx,
        );
        if ok && self.ai.consent_prompt().is_some() {
            self.notice = Some(SharedString::from(
                "首次使用 AI 冲突合并需明确同意：确认发送范围后才发送请求",
            ));
        }
        cx.notify();
        ok
    }

    /// 同意对话框「同意」：调用 `ConsentStore` 记录后发送请求。
    pub fn accept_ai_consent(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        let repo_key = self.repo_path.to_string_lossy().into_owned();
        let three_way = self.loaded.as_ref().map(|loaded| loaded.three_way.clone());
        let ok = self.ai.accept_consent(&repo_key, three_way, cx);
        if ok {
            self.notice = Some(SharedString::from(
                "已记录本仓库对该 provider 的冲突合并同意，正在请求 AI 建议…",
            ));
        }
        cx.notify();
        ok
    }

    /// 同意对话框「取消 / 不同意」：不记录同意，不发任何请求。
    pub fn cancel_ai_consent(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        let ok = self.ai.cancel_consent();
        if ok {
            self.notice = Some(SharedString::from(
                "已取消 AI 请求：未同意，不会向 provider 发送任何内容",
            ));
        }
        cx.notify();
        ok
    }

    /// Accept 某 hunk 的 AI 建议：映射 `SuggestedResolution` → `HunkChoice` 填入内存选择。
    /// **不写文件、不 stage、不 continue**；仍需用户点击「写入工作区」/「标记已解决」与 Continue。
    pub fn accept_ai_suggestion(
        &mut self,
        hunk_id: usize,
        cx: &mut Context<ConflictPanel>,
    ) -> bool {
        let Some(choice) = self.ai.mark_accepted(hunk_id) else {
            return false;
        };
        let labels = self
            .loaded
            .as_ref()
            .map_or(self.labels, |loaded| loaded.labels);
        self.apply_hunk_choice_core(hunk_id, choice.clone(), cx);
        self.notice = Some(SharedString::from(format!(
            "已 Accept AI 建议 Hunk #{hunk_id}（{}）——仅填入选择，未写文件未 git add；需显式点击写入/标记已解决",
            choice_label(&choice, labels)
        )));
        cx.notify();
        true
    }

    /// Reject 某 hunk 的 AI 建议：保持原选择与原工作区不变。
    pub fn reject_ai_suggestion(
        &mut self,
        hunk_id: usize,
        cx: &mut Context<ConflictPanel>,
    ) -> bool {
        let ok = self.ai.mark_rejected(hunk_id);
        if ok {
            self.notice = Some(SharedString::from(format!(
                "已 Reject Hunk #{hunk_id} 的 AI 建议（保持原选择不变，未写文件）"
            )));
        }
        cx.notify();
        ok
    }

    /// 对某 hunk 的 AI 建议改走手改路径：打开手动编辑框（若建议为 Manual 则用其文本打底）。
    pub fn edit_ai_suggestion(
        &mut self,
        hunk_id: usize,
        window: &mut Window,
        cx: &mut Context<ConflictPanel>,
    ) -> bool {
        let Some(prefill) = self.ai.mark_manual_edit(hunk_id) else {
            return false;
        };
        let Some(default_text) = self.loaded.as_ref().and_then(|loaded| {
            loaded
                .hunks
                .iter()
                .find(|hunk| hunk.id == hunk_id)
                .map(|hunk| default_manual_text(&loaded.three_way, hunk))
        }) else {
            return false;
        };
        let manual_text = prefill.unwrap_or(default_text);
        self.apply_hunk_choice_core(hunk_id, HunkChoice::Manual(manual_text.clone()), cx);
        self.manual_hunk = Some(hunk_id);
        self.manual_input.update(cx, |state, cx| {
            state.set_value(SharedString::from(manual_text), window, cx);
        });
        self.notice = Some(SharedString::from(format!(
            "Hunk #{hunk_id} 已进入手改（AI 建议仅作参考；编辑文本后仍需显式写入/暂存）"
        )));
        cx.notify();
        true
    }

    /// 启动当前文件的「先解决平凡冲突」队列（纯本地启发式，无需 provider，绝不自动应用）。
    pub fn start_trivial_queue(&mut self, cx: &mut Context<ConflictPanel>) -> usize {
        let Some((three_way, hunks)) = self
            .loaded
            .as_ref()
            .map(|loaded| (loaded.three_way.clone(), loaded.hunks.clone()))
        else {
            return 0;
        };
        let count = self.ai.start_trivial_queue(&three_way, &hunks);
        if count == 0 {
            self.notice = Some(SharedString::from(
                "当前文件未识别到平凡冲突（仅空白差异 / import 排序差异）",
            ));
        } else {
            self.notice = Some(SharedString::from(format!(
                "已分拣出 {count} 个平凡冲突，开始逐项审核（不自动写文件、不自动 add）"
            )));
        }
        cx.notify();
        count
    }

    /// 平凡队列当前项「应用建议（仅选择）」：只填 `HunkChoice`，不写盘不 stage。
    pub fn trivial_accept_current(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        match self.ai.trivial_accept() {
            Ok(Some((hunk_id, choice))) => {
                self.apply_hunk_choice_core(hunk_id, choice, cx);
                let completed = self
                    .ai
                    .trivial_queue()
                    .is_some_and(|queue| queue.state() == QueueState::Completed);
                self.notice = Some(SharedString::from(if completed {
                    format!(
                        "平凡冲突 Hunk #{hunk_id} 已填入选择（未写文件未 add）；队列已完成，请显式写入/标记已解决"
                    )
                } else {
                    format!(
                        "平凡冲突 Hunk #{hunk_id} 已填入选择（仅内存，未写文件未 add）；继续审核下一项"
                    )
                }));
                cx.notify();
                true
            }
            Ok(None) => false,
            Err(err) => {
                self.error_message = Some(err);
                cx.notify();
                false
            }
        }
    }

    /// 平凡队列当前项「跳过」：保持该 hunk 原选择不变并推进游标。
    pub fn trivial_skip_current(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        match self.ai.trivial_skip() {
            Ok(Some(hunk_id)) => {
                self.notice = Some(SharedString::from(format!(
                    "已跳过平凡冲突 Hunk #{hunk_id}（保持原选择与冲突标记不变）"
                )));
                cx.notify();
                true
            }
            Ok(None) => false,
            Err(err) => {
                self.error_message = Some(err);
                cx.notify();
                false
            }
        }
    }

    pub fn trivial_pause_queue(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        match self.ai.trivial_pause() {
            Ok(()) => {
                self.notice = Some(SharedString::from(
                    "平凡冲突队列已暂停（当前项保留，可点击「继续」恢复）",
                ));
                cx.notify();
                true
            }
            Err(err) => {
                self.error_message = Some(err);
                cx.notify();
                false
            }
        }
    }

    pub fn trivial_resume_queue(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        match self.ai.trivial_resume() {
            Ok(()) => {
                self.notice = Some(SharedString::from("已继续平凡冲突审核队列"));
                cx.notify();
                true
            }
            Err(err) => {
                self.error_message = Some(err);
                cx.notify();
                false
            }
        }
    }

    pub fn close_trivial_queue(&mut self, cx: &mut Context<ConflictPanel>) {
        self.ai.close_trivial_queue();
        cx.notify();
    }

    /// 切换 Diff 展示模式（Split / Unified）。
    pub fn toggle_mode(&mut self, cx: &mut Context<ConflictPanel>) {
        let mode = self.app_diff.toggle_mode(cx);
        self.notice = Some(SharedString::from(format!("已切换到 {mode:?} 视图")));
        cx.notify();
    }

    fn spawn_action(
        &mut self,
        request: ActionRequest,
        kind: ConflictActionKind,
        path: Option<String>,
        cx: &mut Context<ConflictPanel>,
    ) -> bool {
        if self.acting {
            return false;
        }
        self.action_seq = self.action_seq.wrapping_add(1);
        self.acting = true;
        self.error_message = None;
        self.notice = Some(SharedString::from(format!("正在{}…", kind.label())));
        {
            let mut slot = self
                .action_job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.in_flight = true;
            slot.result = None;
        }
        let repo = self.repo_path.clone();
        let job = Arc::clone(&self.action_job);
        let spawned = std::thread::Builder::new()
            .name("bosk-conflict-action".into())
            .spawn(move || {
                let result = run_action(&repo, &request);
                let mut slot = job.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                slot.result = Some(ActionOutcome { kind, path, result });
            });
        if let Err(error) = spawned {
            self.acting = false;
            self.error_message = Some(format!("无法启动冲突操作线程：{error}"));
            self.notice = None;
            let mut slot = self
                .action_job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.in_flight = false;
            slot.result = None;
            cx.notify();
            return false;
        }
        cx.notify();
        true
    }

    fn complete_resolved(
        &mut self,
        action: &str,
        cx: &mut Context<ConflictPanel>,
    ) -> Option<ResolvedFile> {
        let Some(loaded) = self.loaded.as_ref() else {
            self.error_message = Some(format!("当前没有选中的冲突文件，无法{action}"));
            self.notice = None;
            cx.notify();
            return None;
        };
        if !loaded.entry.path.is_empty() {
            let path = loaded.entry.path.clone();
            if !self.snapshot.entries.iter().any(|entry| entry.path == path) {
                self.error_message = Some(format!(
                    "路径 {path} 已不在冲突列表中（可能已被暂存/刷新），无法{action}；请刷新"
                ));
                self.notice = None;
                cx.notify();
                return None;
            }
        }
        let Some(resolved) = loaded.resolved.clone() else {
            let missing = loaded
                .choices
                .iter()
                .filter(|choice| choice.is_none())
                .count();
            self.error_message = Some(format!(
                "仍有 {missing} 个 hunk 未选择，无法{action}（未写文件，未执行 git add）"
            ));
            self.notice = None;
            cx.notify();
            return None;
        };
        if !resolved.complete {
            self.error_message = Some(format!(
                "解析结果仍有未处理冲突 hunk {:?}，无法{action}",
                resolved.unresolved_hunks
            ));
            self.notice = None;
            cx.notify();
            return None;
        }
        Some(resolved)
    }

    /// 「写入工作区（不暂存）」：`apply_resolved_file`，绝不 stage。
    pub fn apply_only(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        if self.acting {
            return false;
        }
        let Some(resolved) = self.complete_resolved("写入工作区", cx) else {
            return false;
        };
        let path = resolved.path.clone();
        self.spawn_action(
            ActionRequest::ApplyOnly { resolved },
            ConflictActionKind::Apply,
            Some(path),
            cx,
        )
    }

    /// 「标记已解决（git add）」：用户点击后写工作区 + 显式 `stage_resolved`。
    pub fn mark_resolved(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        if self.acting {
            return false;
        }
        let Some(resolved) = self.complete_resolved("标记已解决", cx) else {
            return false;
        };
        let path = resolved.path.clone();
        self.spawn_action(
            ActionRequest::ApplyAndStage { resolved },
            ConflictActionKind::Stage,
            Some(path),
            cx,
        )
    }

    /// 「Continue」：显式 `continue_operation`（绝不自动调用）。
    pub fn continue_op(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        if self.acting {
            return false;
        }
        let Some(state) = self.snapshot.operation.clone() else {
            self.error_message = Some("当前没有进行中的操作，无法 Continue".to_string());
            self.notice = None;
            cx.notify();
            return false;
        };
        self.spawn_action(
            ActionRequest::Continue { kind: state.kind },
            ConflictActionKind::Continue,
            None,
            cx,
        )
    }

    /// 「Abort」：显式 `abort_operation`（按钮始终可见，绝不自动调用）。
    pub fn abort_op(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        if self.acting {
            return false;
        }
        let Some(state) = self.snapshot.operation.clone() else {
            self.error_message = Some("当前没有进行中的操作，无法 Abort".to_string());
            self.notice = None;
            cx.notify();
            return false;
        };
        self.spawn_action(
            ActionRequest::Abort { kind: state.kind },
            ConflictActionKind::Abort,
            None,
            cx,
        )
    }

    /// 取回后台动作结果并更新 UI；有结果返回 true。
    pub fn poll_action(&mut self, cx: &mut Context<ConflictPanel>) -> bool {
        let (result, in_flight) = {
            let mut slot = self
                .action_job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let result = slot.result.take();
            if result.is_some() {
                slot.in_flight = false;
            }
            (result, slot.in_flight)
        };
        self.acting = in_flight;
        let Some(outcome) = result else {
            return false;
        };
        self.acting = false;
        self.action_seq = self.action_seq.wrapping_add(1);
        self.last_action = Some(outcome.kind);
        let _ = outcome.path;
        match &outcome.result {
            Ok(message) => {
                self.notice = Some(SharedString::from(message.clone()));
                self.error_message = None;
                self.session.refresh_status();
                if matches!(
                    outcome.kind,
                    ConflictActionKind::Continue | ConflictActionKind::Abort
                ) {
                    self.session.refresh_refs();
                    let _ = self.session.reload_commits();
                }
            }
            Err(error) => {
                self.notice = None;
                self.error_message = Some(format!("{}失败：{error}", outcome.kind.label()));
            }
        }
        self.spawn_refresh(cx);
        cx.notify();
        true
    }

    /// 泵/测试共用入口：取回刷新与动作结果，并按间隔触发自动刷新。
    pub fn poll_background(
        &mut self,
        window: &mut Window,
        cx: &mut Context<ConflictPanel>,
    ) -> bool {
        let mut changed = false;
        self.ai.refresh_status(cx);
        changed |= self.poll_refresh(window, cx);
        changed |= self.poll_action(cx);
        let current_path = self.selected_path().map(str::to_string);
        let hunk_ids: Vec<usize> = self.conflict_hunks().iter().map(|hunk| hunk.id).collect();
        changed |= self.ai.poll(current_path.as_deref(), &hunk_ids);
        if !self.refreshing
            && !self.acting
            && self.last_refresh_started.elapsed() >= CONFLICT_AUTO_REFRESH
        {
            self.spawn_refresh(cx);
        }
        self.tick_ai_demo(cx);
        changed
    }

    /// `--ai-conflict-demo` 截图脚本推进（生产未设置 `AiConflictDemoRun` Global，直接返回）。
    fn tick_ai_demo(&mut self, cx: &mut Context<ConflictPanel>) {
        if !cx.has_global::<crate::ai_conflict::AiConflictDemoRun>() {
            return;
        }
        let (scene, stage) = {
            let demo = cx.global::<crate::ai_conflict::AiConflictDemoRun>();
            (demo.scene.clone(), demo.stage)
        };
        match (scene.as_str(), stage) {
            ("consent", 0) => {
                if self.loaded.is_some() && self.ai.is_available() && self.request_ai_all(cx) {
                    cx.global_mut::<crate::ai_conflict::AiConflictDemoRun>()
                        .stage = 1;
                }
            }
            ("suggestions", 0) => {
                if self.loaded.is_some() && self.ai.is_available() {
                    let repo_key = self.repo_path.to_string_lossy().into_owned();
                    let provider_id = self.ai.status().provider_id.clone();
                    if crate::ai_settings::grant_conflict_ai_consent(&repo_key, &provider_id, cx)
                        .is_ok()
                        && self.request_ai_all(cx)
                    {
                        cx.global_mut::<crate::ai_conflict::AiConflictDemoRun>()
                            .stage = 1;
                    }
                }
            }
            ("suggestions", 1) => {
                if !self.ai.is_loading()
                    && let Some(first_id) = self
                        .ai
                        .suggestions()
                        .first()
                        .map(|review| review.suggestion.hunk_id)
                {
                    self.accept_ai_suggestion(first_id, cx);
                    cx.global_mut::<crate::ai_conflict::AiConflictDemoRun>()
                        .stage = 2;
                }
            }
            ("trivial", 0) => {
                if self.loaded.is_some() && self.start_trivial_queue(cx) > 0 {
                    cx.global_mut::<crate::ai_conflict::AiConflictDemoRun>()
                        .stage = 1;
                }
            }
            _ => {}
        }
    }

    fn empty_hint(&self) -> String {
        match self.snapshot.operation.as_ref() {
            Some(state) if self.snapshot.entries.is_empty() => format!(
                "所有冲突文件均已暂存（无未合并条目）。点击 Continue 完成 {}，或 Abort 中止。",
                state.kind.label()
            ),
            _ => "当前仓库没有冲突（支持 merge / rebase / cherry-pick / revert 与 stash pop 冲突）"
                .to_string(),
        }
    }

    fn no_file_hint(&self) -> String {
        if self.snapshot.entries.is_empty() {
            self.empty_hint()
        } else {
            "请选择左侧冲突文件查看三方内容与逐 hunk 解决".to_string()
        }
    }

    /// 渲染冲突面板内容（工具栏 + 状态/错误 + 文件列表 | 三方可视化 + 逐 hunk + 预览）。
    pub fn render(&mut self, cx: &mut Context<ConflictPanel>) -> AnyElement {
        self.ai.refresh_status(cx);
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let amber: Hsla = rgb(0xe5b445).into();
        let green: Hsla = rgb(0x2fbf71).into();
        let blue: Hsla = rgb(0x4c8bf5).into();
        let status_text = self.status_text();
        let kind_badge = self.kind_badge_text();
        let has_operation = self.snapshot.operation.is_some();
        let acting = self.acting;
        let labels = self.labels;
        let mode_label = self.app_diff.mode_label();
        let ai_available = self.ai.is_available();
        let ai_loading = self.ai.is_loading();
        let consent_open = self.ai.consent_prompt().is_some();

        let toolbar = h_flex()
            .w_full()
            .flex_none()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .id(ElementId::Name("conflict-status".into()))
                    .test_support()
                    .aria_label(status_text.clone())
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(status_text)),
            )
            .child(
                div()
                    .id(ElementId::Name("conflict-kind-badge".into()))
                    .test_support()
                    .aria_label(kind_badge.clone())
                    .flex_none()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(if has_operation { amber } else { border })
                    .text_size(px(11.0))
                    .text_color(if has_operation { amber } else { muted })
                    .child(SharedString::from(kind_badge)),
            )
            .child(chip(
                "conflict-refresh",
                "刷新",
                false,
                !acting,
                ChipTone::Normal,
                cx,
                |this, _window, cx| {
                    if let Some(view) = this.conflict_view_mut() {
                        view.refresh_now(cx);
                    }
                },
            ))
            .child(chip(
                "conflict-mode-toggle",
                format!(
                    "切到 {}",
                    if mode_label == "Split" {
                        "Unified"
                    } else {
                        "Split"
                    }
                ),
                false,
                !acting,
                ChipTone::Normal,
                cx,
                |this, _window, cx| {
                    if let Some(view) = this.conflict_view_mut() {
                        view.toggle_mode(cx);
                    }
                },
            ))
            .child(chip(
                "conflict-continue",
                "Continue",
                false,
                has_operation && !acting,
                ChipTone::Primary,
                cx,
                |this, _window, cx| {
                    if let Some(view) = this.conflict_view_mut() {
                        view.continue_op(cx);
                    }
                },
            ))
            .child(chip(
                "conflict-abort",
                "Abort",
                false,
                has_operation && !acting,
                ChipTone::Danger,
                cx,
                |this, _window, cx| {
                    if let Some(view) = this.conflict_view_mut() {
                        view.abort_op(cx);
                    }
                },
            ));

        let mut info = v_flex()
            .w_full()
            .flex_none()
            .px_2()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(border);
        if let Some(quick_sync) = self.snapshot.quick_sync_label.clone() {
            info = info.child(
                div()
                    .id(ElementId::Name("conflict-quick-sync".into()))
                    .test_support()
                    .aria_label(quick_sync.clone())
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(0x1c2333))
                    .border_1()
                    .border_color(rgb(0x4c8bf5))
                    .text_size(px(11.0))
                    .text_color(rgb(0x9cc3ff))
                    .whitespace_normal()
                    .child(SharedString::from(quick_sync)),
            );
        }
        // AI 首次使用同意对话框（未配置 provider 时不可能出现；未点击同意前绝不发请求）。
        if let Some(prompt) = self.ai.consent_prompt().cloned() {
            let summary_text = prompt.summary.clone();
            let detail_text = format!(
                "仓库：{} · provider_id={} · 文件={} · hunks={:?} · 脱敏替换={} · 上下文截断={} · 用途=conflict_resolution（与提交信息用途隔离）。同意后写入本地同意记录；返回仅为建议，绝不自动 add/continue/commit。",
                prompt.repo_key,
                prompt.provider_id,
                prompt.file_path,
                prompt.hunk_ids,
                prompt.redaction_applied,
                prompt.truncated,
            );
            info = info.child(
                v_flex()
                    .id(ElementId::Name("conflict-ai-consent-dialog".into()))
                    .test_support()
                    .aria_label(format!("AI 同意对话框 · {summary_text}"))
                    .w_full()
                    .flex_none()
                    .p_2()
                    .rounded_sm()
                    .border_2()
                    .border_color(blue)
                    .bg(rgb(0x162033))
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(0xdde6f0))
                            .child("AI 冲突合并 · 首次使用同意确认（每仓库 + provider）"),
                    )
                    .child(
                        div()
                            .id(ElementId::Name("conflict-ai-consent-lines".into()))
                            .test_support()
                            .aria_label(summary_text.clone())
                            .text_size(px(12.0))
                            .text_color(rgb(0x9cc3ff))
                            .child(SharedString::from(summary_text)),
                    )
                    .child(
                        div()
                            .id(ElementId::Name("conflict-ai-consent-detail".into()))
                            .test_support()
                            .aria_label(detail_text.clone())
                            .text_size(px(10.0))
                            .text_color(rgb(0xb8c4d4))
                            .whitespace_normal()
                            .child(SharedString::from(detail_text)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(chip(
                                "conflict-ai-consent-accept",
                                "同意并发送",
                                false,
                                !acting,
                                ChipTone::Primary,
                                cx,
                                |this, _window, cx| {
                                    if let Some(view) = this.conflict_view_mut() {
                                        view.accept_ai_consent(cx);
                                    }
                                },
                            ))
                            .child(chip(
                                "conflict-ai-consent-cancel",
                                "取消（不发送）",
                                false,
                                !acting,
                                ChipTone::Danger,
                                cx,
                                |this, _window, cx| {
                                    if let Some(view) = this.conflict_view_mut() {
                                        view.cancel_ai_consent(cx);
                                    }
                                },
                            )),
                    ),
            );
        }

        // 平凡冲突启发式审核队列（支持审核/应用选择/跳过/暂停/继续，不自动应用）。
        if let Some(queue) = self.ai.trivial_queue() {
            let state = queue.state();
            let status_line = format!(
                "平凡冲突队列 · 状态 {} · 已处理 {}/{} · 剩余 {}",
                state.label(),
                queue.cursor(),
                queue.items().len(),
                queue.remaining()
            );
            let current_item = queue.current().map(|cur| {
                let text = format!(
                    "当前项 hunk #{} · {} · {} · 建议：{}",
                    cur.hunk_id,
                    cur.kind.label(),
                    cur.summary,
                    choice_label(&cur.suggested_choice, labels)
                );
                (cur.hunk_id, text)
            });
            let item_rows: Vec<(usize, String)> = queue
                .items()
                .iter()
                .take(100)
                .enumerate()
                .map(|(ix, item)| {
                    (
                        ix,
                        format!(
                            "hunk #{} · {} · {} · {}",
                            item.conflict.hunk_id,
                            item.conflict.kind.label(),
                            queue_item_state_label(item.state),
                            item.conflict.summary
                        ),
                    )
                })
                .collect();
            let more_items = queue.items().len().saturating_sub(item_rows.len());
            let non_trivial_remaining = self.ai.non_trivial_hunks(self.conflict_hunks());
            let running = state == QueueState::Running;
            let completed = state == QueueState::Completed;

            let mut box_el = v_flex()
                .id(ElementId::Name("conflict-trivial-panel".into()))
                .test_support()
                .aria_label(status_line.clone())
                .w_full()
                .flex_none()
                .p_2()
                .rounded_sm()
                .border_1()
                .border_color(blue)
                .bg(rgb(0x141c2b))
                .gap_1()
                .child(
                    div()
                        .id(ElementId::Name("conflict-trivial-status".into()))
                        .test_support()
                        .aria_label(status_line.clone())
                        .text_size(px(11.0))
                        .text_color(rgb(0x9cc3ff))
                        .child(SharedString::from(status_line)),
                );
            if let Some((_cur_id, text)) = current_item {
                box_el = box_el.child(
                    div()
                        .id(ElementId::Name("conflict-trivial-current".into()))
                        .test_support()
                        .aria_label(text.clone())
                        .text_size(px(11.0))
                        .text_color(rgb(0xdde6f0))
                        .whitespace_normal()
                        .child(SharedString::from(text)),
                );
            }
            let mut controls = h_flex().gap_2().flex_wrap().items_center().child(chip(
                "conflict-trivial-accept",
                "应用此项（仅选择）",
                false,
                running,
                ChipTone::Primary,
                cx,
                |this, _window, cx| {
                    if let Some(view) = this.conflict_view_mut() {
                        view.trivial_accept_current(cx);
                    }
                },
            ));
            controls = controls.child(chip(
                "conflict-trivial-skip",
                "跳过",
                false,
                running,
                ChipTone::Normal,
                cx,
                |this, _window, cx| {
                    if let Some(view) = this.conflict_view_mut() {
                        view.trivial_skip_current(cx);
                    }
                },
            ));
            if running {
                controls = controls.child(chip(
                    "conflict-trivial-pause",
                    "暂停",
                    false,
                    true,
                    ChipTone::Normal,
                    cx,
                    |this, _window, cx| {
                        if let Some(view) = this.conflict_view_mut() {
                            view.trivial_pause_queue(cx);
                        }
                    },
                ));
            }
            if state == QueueState::Paused {
                controls = controls.child(chip(
                    "conflict-trivial-resume",
                    "继续",
                    false,
                    true,
                    ChipTone::Primary,
                    cx,
                    |this, _window, cx| {
                        if let Some(view) = this.conflict_view_mut() {
                            view.trivial_resume_queue(cx);
                        }
                    },
                ));
            }
            if completed && ai_available && !non_trivial_remaining.is_empty() {
                controls = controls.child(chip(
                    "conflict-trivial-ai-remaining",
                    format!("剩余 {} 个非平凡 hunk 交 AI", non_trivial_remaining.len()),
                    false,
                    !ai_loading && !consent_open,
                    ChipTone::Primary,
                    cx,
                    |this, _window, cx| {
                        if let Some(view) = this.conflict_view_mut() {
                            view.request_ai_remaining_after_trivial(cx);
                        }
                    },
                ));
            }
            controls = controls.child(chip(
                "conflict-trivial-close",
                "关闭队列",
                false,
                true,
                ChipTone::Normal,
                cx,
                |this, _window, cx| {
                    if let Some(view) = this.conflict_view_mut() {
                        view.close_trivial_queue(cx);
                    }
                },
            ));
            box_el = box_el.child(controls);

            let mut list_box = v_flex()
                .id(ElementId::Name("conflict-trivial-items-list".into()))
                .test_support()
                .w_full()
                .max_h(px(96.0))
                .overflow_y_scroll()
                .gap_0p5();
            for (ix, text) in item_rows {
                list_box = list_box.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "conflict-trivial-item-{ix}"
                        ))))
                        .test_support()
                        .aria_label(text.clone())
                        .text_size(px(10.0))
                        .text_color(rgb(0xb8c4d4))
                        .child(SharedString::from(text)),
                );
            }
            if more_items > 0 {
                list_box =
                    list_box.child(div().text_size(px(10.0)).text_color(rgb(0xb8c4d4)).child(
                        SharedString::from(format!(
                            "（另有 {more_items} 项，遵守非虚拟列表 ≤100 行上限仅渲染前 100 项）"
                        )),
                    ));
            }
            box_el = box_el.child(list_box);
            info = info.child(box_el);
        }

        let side_text = format!(
            "三方标签（git index 语义，不交换）：base = {} · ours(stage 2) = {} · theirs(stage 3) = {}",
            labels.base, labels.ours, labels.theirs
        );
        info = info.child(
            div()
                .id(ElementId::Name("conflict-side-labels".into()))
                .test_support()
                .aria_label(side_text.clone())
                .w_full()
                .text_size(px(11.0))
                .text_color(muted)
                .whitespace_normal()
                .child(SharedString::from(side_text)),
        );
        if let Some(fallback) = self.ai.fallback() {
            let text = format!(
                "AI 已回退为「仅展示冲突」（响应未通过 schema 校验，不产生建议、未写文件）：{} · 发送摘要：{}",
                fallback.reason, fallback.summary
            );
            info = info.child(
                div()
                    .id(ElementId::Name("conflict-ai-fallback".into()))
                    .test_support()
                    .aria_label(text.clone())
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(0x2a2416))
                    .border_1()
                    .border_color(amber)
                    .text_size(px(11.0))
                    .text_color(amber)
                    .whitespace_normal()
                    .child(SharedString::from(text)),
            );
        }
        if let Some(ai_error) = self.ai.error() {
            let text = format!("AI 错误（未写文件、未 git add）：{ai_error}");
            info = info.child(
                div()
                    .id(ElementId::Name("conflict-ai-error".into()))
                    .test_support()
                    .aria_label(text.clone())
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(0x2a1f1a))
                    .border_1()
                    .border_color(rgb(0xef6e5e))
                    .text_size(px(11.0))
                    .text_color(rgb(0xef6e5e))
                    .whitespace_normal()
                    .child(SharedString::from(text)),
            );
        }
        if let Some(ai_summary) = self.ai.summary() {
            info = info.child(
                div()
                    .id(ElementId::Name("conflict-ai-summary".into()))
                    .test_support()
                    .aria_label(ai_summary.to_string())
                    .w_full()
                    .text_size(px(10.0))
                    .text_color(rgb(0x2563eb))
                    .whitespace_normal()
                    .child(SharedString::from(ai_summary.to_string())),
            );
        }
        if let Some(error) = self.error_message.clone() {
            info = info.child(
                div()
                    .id(ElementId::Name("conflict-error".into()))
                    .test_support()
                    .aria_label(error.clone())
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(0x2a1f1a))
                    .border_1()
                    .border_color(rgb(0xef6e5e))
                    .text_size(px(11.0))
                    .text_color(rgb(0xef6e5e))
                    .whitespace_normal()
                    .child(SharedString::from(error)),
            );
        }
        if let Some(notice) = self.notice.clone() {
            info = info.child(
                div()
                    .id(ElementId::Name("conflict-notice".into()))
                    .test_support()
                    .aria_label(notice.clone())
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(0x16261d))
                    .border_1()
                    .border_color(rgb(0x2fbf71))
                    .text_size(px(11.0))
                    .text_color(rgb(0x2fbf71))
                    .whitespace_normal()
                    .child(notice),
            );
        }

        let entry_count = self.snapshot.entries.len();
        let empty_hint = self.empty_hint();
        let mut left = v_flex()
            .w(px(260.0))
            .h_full()
            .flex_none()
            .min_h_0()
            .border_r_1()
            .border_color(border)
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(format!(
                        "冲突文件 · Conflicted ({entry_count})"
                    ))),
            );
        if entry_count == 0 {
            left = left.child(
                div()
                    .id(ElementId::Name("conflict-empty".into()))
                    .test_support()
                    .aria_label(empty_hint.clone())
                    .px_2()
                    .py_1()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .whitespace_normal()
                    .child(SharedString::from(empty_hint)),
            );
        } else {
            left = left.child(
                div()
                    .id(ElementId::Name("conflict-file-list".into()))
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(List::new(&self.file_list)),
            );
        }

        let mut right = v_flex().flex_1().min_w_0().min_h_0().p_2().gap_1();
        let loaded_snapshot = self.loaded.as_ref().map(|loaded| {
            (
                loaded.entry.path.clone(),
                loaded.hunks.clone(),
                loaded.choices.clone(),
                loaded.labels,
                loaded.resolved.clone(),
                loaded.diff_parse_error.clone(),
            )
        });
        if let Some((path, hunks, choices, loaded_labels, resolved, diff_parse_error)) =
            loaded_snapshot
        {
            let chosen = choices.iter().filter(|choice| choice.is_some()).count();
            let total = hunks.len();
            let all_chosen = chosen == total;
            right = right.child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .id(ElementId::Name("conflict-file-header".into()))
                            .test_support()
                            .aria_label(path.clone())
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(12.0))
                            .text_color(foreground)
                            .child(SharedString::from(path)),
                    )
                    .child(
                        div()
                            .id(ElementId::Name("conflict-progress".into()))
                            .test_support()
                            .aria_label(format!("hunk 已选择 {chosen}/{total}"))
                            .flex_none()
                            .text_size(px(11.0))
                            .text_color(if all_chosen { green } else { muted })
                            .child(SharedString::from(format!("hunk 已选择 {chosen}/{total}"))),
                    )
                    .child(chip(
                        "conflict-apply",
                        "写入工作区（不暂存）",
                        false,
                        !acting,
                        ChipTone::Normal,
                        cx,
                        |this, _window, cx| {
                            if let Some(view) = this.conflict_view_mut() {
                                view.apply_only(cx);
                            }
                        },
                    ))
                    .child(chip(
                        "conflict-stage",
                        "标记已解决（git add）",
                        false,
                        !acting,
                        ChipTone::Primary,
                        cx,
                        |this, _window, cx| {
                            if let Some(view) = this.conflict_view_mut() {
                                view.mark_resolved(cx);
                            }
                        },
                    )),
            );
            let trivial_count = self.loaded.as_ref().map_or(0, |loaded| {
                loaded
                    .hunks
                    .iter()
                    .filter(|hunk| classify_trivial(&loaded.three_way, hunk).is_some())
                    .count()
            });
            let ai_provider_label = self.ai.status().provider_label.clone();
            let ai_reason = self
                .ai
                .status()
                .reason
                .clone()
                .unwrap_or_else(|| "未配置 provider".to_string());
            let mut ai_action_row = h_flex()
                .w_full()
                .flex_none()
                .gap_2()
                .flex_wrap()
                .items_center();
            if ai_available {
                ai_action_row = ai_action_row
                    .child(chip(
                        "conflict-ai-resolve-all",
                        "AI 解决全部",
                        false,
                        !acting && !ai_loading && !consent_open && total > 0,
                        ChipTone::Primary,
                        cx,
                        |this, _window, cx| {
                            if let Some(view) = this.conflict_view_mut() {
                                view.request_ai_all(cx);
                            }
                        },
                    ))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(muted)
                            .child(SharedString::from(format!(
                                "AI provider：{ai_provider_label}（仅给建议；Accept 后仍需手动写入/暂存）"
                            ))),
                    );
            }
            right = right.child(ai_action_row);
            right = right.child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .child(chip(
                        "conflict-trivial-open",
                        format!("先解决平凡冲突 ({trivial_count})"),
                        false,
                        !acting && trivial_count > 0,
                        ChipTone::Normal,
                        cx,
                        |this, _window, cx| {
                            if let Some(view) = this.conflict_view_mut() {
                                view.start_trivial_queue(cx);
                            }
                        },
                    ))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(muted)
                            .child("本地启发式（空白 / import 排序），逐 hunk 审核，可暂停/跳过"),
                    ),
            );
            if !ai_available && total > 0 {
                let hint = format!(
                    "AI 解决按钮已隐藏（{ai_reason}）——如需使用请到 Preferences → AI 配置 provider（API key 只存 OS keychain）。"
                );
                right = right.child(
                    div()
                        .id(ElementId::Name("conflict-ai-unconfigured-hint".into()))
                        .test_support()
                        .aria_label(hint.clone())
                        .text_size(px(10.0))
                        .text_color(muted)
                        .whitespace_normal()
                        .child(SharedString::from(hint)),
                );
            }
            if ai_loading {
                right = right.child(
                    div()
                        .id(ElementId::Name("conflict-ai-loading".into()))
                        .test_support()
                        .aria_label("AI 正在生成建议…")
                        .text_size(px(11.0))
                        .text_color(rgb(0x9cc3ff))
                        .child("正在请求 AI 建议（temperature=0；结果仅为建议，不会自动写文件）…"),
                );
            }
            if let Some(error) = diff_parse_error {
                right = right.child(
                    div()
                        .id(ElementId::Name("conflict-diff-parse-error".into()))
                        .test_support()
                        .aria_label(error.clone())
                        .w_full()
                        .flex_none()
                        .text_size(px(11.0))
                        .text_color(amber)
                        .whitespace_normal()
                        .child(SharedString::from(format!(
                            "DiffConflict 解析警告（已回退为纯文本展示）：{error}"
                        ))),
                );
            }
            let mut hunk_list = v_flex()
                .id(ElementId::Name("conflict-hunks".into()))
                .test_support()
                .w_full()
                .flex_none()
                .max_h(px(300.0))
                .overflow_y_scroll()
                .gap_1();
            if total == 0 {
                hunk_list = hunk_list.child(
                    div()
                        .id(ElementId::Name("conflict-no-hunks".into()))
                        .test_support()
                        .aria_label("该文件没有需要人工选择的行级冲突 hunk（可自动合并）")
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child("该文件没有需要人工选择的行级冲突 hunk（可自动合并）"),
                );
            }
            for hunk in &hunks {
                let hunk_id = hunk.id;
                let current = choices.get(hunk_id).and_then(|choice| choice.as_ref());
                let chosen_text = current
                    .map(|choice| choice_label(choice, loaded_labels))
                    .unwrap_or_else(|| "未选择".to_string());
                let header = format!(
                    "Hunk #{} · base {}..{} · ours {}..{} · theirs {}..{}",
                    hunk_id,
                    hunk.base_range.start,
                    hunk.base_range.end,
                    hunk.ours_range.start,
                    hunk.ours_range.end,
                    hunk.theirs_range.start,
                    hunk.theirs_range.end
                );
                let ours_active = matches!(current, Some(HunkChoice::Ours));
                let theirs_active = matches!(current, Some(HunkChoice::Theirs));
                let both_active = matches!(current, Some(HunkChoice::BothOursThenTheirs));
                let both_rev_active = matches!(current, Some(HunkChoice::BothTheirsThenOurs));
                let manual_active = matches!(current, Some(HunkChoice::Manual(_)));
                let mut card = v_flex()
                    .id(ElementId::Name(SharedString::from(format!(
                        "conflict-hunk-{hunk_id}"
                    ))))
                    .test_support()
                    .aria_label(format!("{header} · 选择：{chosen_text}"))
                    .w_full()
                    .flex_none()
                    .p_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(if current.is_some() { blue } else { border })
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(foreground)
                            .child(SharedString::from(header.clone())),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(muted)
                            .whitespace_normal()
                            .child(SharedString::from(format!(
                                "ours = {} · theirs = {} · 当前选择：{}",
                                loaded_labels.ours, loaded_labels.theirs, chosen_text
                            ))),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .flex_none()
                            .gap_1()
                            .flex_wrap()
                            .child(chip(
                                format!("conflict-hunk-{hunk_id}-ours"),
                                format!("取 {}", loaded_labels.ours),
                                ours_active,
                                !acting,
                                ChipTone::Normal,
                                cx,
                                move |this, window, cx| {
                                    if let Some(view) = this.conflict_view_mut() {
                                        view.choose_hunk(hunk_id, HunkAction::Ours, window, cx);
                                    }
                                },
                            ))
                            .child(chip(
                                format!("conflict-hunk-{hunk_id}-theirs"),
                                format!("取 {}", loaded_labels.theirs),
                                theirs_active,
                                !acting,
                                ChipTone::Normal,
                                cx,
                                move |this, window, cx| {
                                    if let Some(view) = this.conflict_view_mut() {
                                        view.choose_hunk(hunk_id, HunkAction::Theirs, window, cx);
                                    }
                                },
                            ))
                            .child(chip(
                                format!("conflict-hunk-{hunk_id}-both"),
                                format!(
                                    "两者都保留（{} → {}）",
                                    loaded_labels.ours, loaded_labels.theirs
                                ),
                                both_active,
                                !acting,
                                ChipTone::Normal,
                                cx,
                                move |this, window, cx| {
                                    if let Some(view) = this.conflict_view_mut() {
                                        view.choose_hunk(
                                            hunk_id,
                                            HunkAction::BothOursThenTheirs,
                                            window,
                                            cx,
                                        );
                                    }
                                },
                            ))
                            .child(chip(
                                format!("conflict-hunk-{hunk_id}-both-rev"),
                                format!(
                                    "两者都保留（{} → {}）",
                                    loaded_labels.theirs, loaded_labels.ours
                                ),
                                both_rev_active,
                                !acting,
                                ChipTone::Normal,
                                cx,
                                move |this, window, cx| {
                                    if let Some(view) = this.conflict_view_mut() {
                                        view.choose_hunk(
                                            hunk_id,
                                            HunkAction::BothTheirsThenOurs,
                                            window,
                                            cx,
                                        );
                                    }
                                },
                            ))
                            .child(chip(
                                format!("conflict-hunk-{hunk_id}-manual"),
                                "手动编辑",
                                manual_active,
                                !acting,
                                ChipTone::Normal,
                                cx,
                                move |this, window, cx| {
                                    if let Some(view) = this.conflict_view_mut() {
                                        view.choose_hunk(hunk_id, HunkAction::Manual, window, cx);
                                    }
                                },
                            )),
                    );
                if self.manual_hunk == Some(hunk_id) {
                    card = card.child(
                        div()
                            .id(ElementId::Name("conflict-manual-input".into()))
                            .test_support()
                            .w_full()
                            .flex_none()
                            .child(
                                Textarea::new(&self.manual_input)
                                    .w_full()
                                    .h(px(56.0))
                                    .bordered(true),
                            ),
                    );
                }
                if ai_available {
                    card = card.child(
                        h_flex()
                            .w_full()
                            .flex_none()
                            .gap_2()
                            .items_center()
                            .child(chip(
                                format!("conflict-hunk-{hunk_id}-ai"),
                                "AI 解决",
                                false,
                                !acting && !ai_loading && !consent_open,
                                ChipTone::Primary,
                                cx,
                                move |this, _window, cx| {
                                    if let Some(view) = this.conflict_view_mut() {
                                        view.request_ai_hunk(hunk_id, cx);
                                    }
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(muted)
                                    .child("请求 AI 对本 hunk 给建议（首次需同意；不自动写文件）"),
                            ),
                    );
                }
                if let Some(review) = self.ai.suggestion_for(hunk_id).cloned() {
                    let summary_text = suggestion_summary_text(&review, loaded_labels);
                    let note_text = format!(
                        "理由：{} · Accept 仅映射为 HunkChoice 填入选择；写文件、git add、Continue 仍需你显式点击。",
                        review.suggestion.reason
                    );
                    let review_buttons = h_flex()
                        .w_full()
                        .flex_none()
                        .gap_1()
                        .flex_wrap()
                        .child(chip(
                            format!("conflict-ai-accept-{hunk_id}"),
                            "Accept 建议",
                            matches!(review.decision, AiReviewDecision::Accepted),
                            !acting && !ai_loading,
                            ChipTone::Primary,
                            cx,
                            move |this, _window, cx| {
                                if let Some(view) = this.conflict_view_mut() {
                                    view.accept_ai_suggestion(hunk_id, cx);
                                }
                            },
                        ))
                        .child(chip(
                            format!("conflict-ai-reject-{hunk_id}"),
                            "Reject",
                            matches!(review.decision, AiReviewDecision::Rejected),
                            !acting && !ai_loading,
                            ChipTone::Normal,
                            cx,
                            move |this, _window, cx| {
                                if let Some(view) = this.conflict_view_mut() {
                                    view.reject_ai_suggestion(hunk_id, cx);
                                }
                            },
                        ))
                        .child(chip(
                            format!("conflict-ai-edit-{hunk_id}"),
                            "手改",
                            matches!(review.decision, AiReviewDecision::ManualEdited),
                            !acting && !ai_loading,
                            ChipTone::Normal,
                            cx,
                            move |this, window, cx| {
                                if let Some(view) = this.conflict_view_mut() {
                                    view.edit_ai_suggestion(hunk_id, window, cx);
                                }
                            },
                        ));
                    card = card.child(
                        v_flex()
                            .id(ElementId::Name(SharedString::from(format!(
                                "conflict-ai-suggestion-{hunk_id}"
                            ))))
                            .test_support()
                            .aria_label(summary_text.clone())
                            .w_full()
                            .flex_none()
                            .p_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(rgb(0x4c8bf5))
                            .bg(rgb(0x162033))
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(0x9cc3ff))
                                    .whitespace_normal()
                                    .child(SharedString::from(summary_text)),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(0xb8c4d4))
                                    .whitespace_normal()
                                    .child(SharedString::from(note_text)),
                            )
                            .child(review_buttons),
                    );
                }
                hunk_list = hunk_list.child(card);
            }
            right = right.child(hunk_list);
            match &resolved {
                Some(resolved) => {
                    let preview = truncate_preview(&resolved.content);
                    let label_text = format!(
                        "组装结果（resolve_file，complete={}，deleted={}）：\n{}",
                        resolved.complete, resolved.deleted, preview
                    );
                    right = right.child(
                        div()
                            .id(ElementId::Name("conflict-preview".into()))
                            .test_support()
                            .aria_label(label_text)
                            .w_full()
                            .flex_none()
                            .max_h(px(96.0))
                            .overflow_y_scroll()
                            .p_1()
                            .rounded_sm()
                            .bg(rgb(0x16261d))
                            .border_1()
                            .border_color(rgb(0x2fbf71))
                            .text_size(px(10.0))
                            .text_color(foreground)
                            .whitespace_normal()
                            .child(SharedString::from(preview)),
                    );
                }
                None => {
                    let missing = total.saturating_sub(chosen);
                    let message = format!(
                        "还有 {missing} 个 hunk 未选择：全部选择后可写入/标记已解决（组装结果由 conflict::resolve_file 生成）"
                    );
                    right = right.child(
                        div()
                            .id(ElementId::Name("conflict-preview-pending".into()))
                            .test_support()
                            .aria_label(message.clone())
                            .w_full()
                            .flex_none()
                            .text_size(px(11.0))
                            .text_color(amber)
                            .whitespace_normal()
                            .child(SharedString::from(message)),
                    );
                }
            }
            right = right.child(
                div()
                    .id(ElementId::Name("conflict-diff-view".into()))
                    .test_support()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(self.app_diff.render()),
            );
        } else {
            let hint = self.no_file_hint();
            right = right.child(
                div()
                    .id(ElementId::Name("conflict-no-file".into()))
                    .test_support()
                    .aria_label(hint.clone())
                    .w_full()
                    .flex_1()
                    .text_size(px(12.0))
                    .text_color(muted)
                    .whitespace_normal()
                    .child(SharedString::from(hint)),
            );
        }

        v_flex()
            .id(ElementId::Name("conflict-panel".into()))
            .test_support()
            .size_full()
            .text_color(foreground)
            .child(toolbar)
            .child(info)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .items_stretch()
                    .child(left)
                    .child(right),
            )
            .into_any_element()
    }
}

// ---------------------------------------------------------------------------
// 控件 / 泵
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum ChipTone {
    Normal,
    Primary,
    Danger,
}

fn chip(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    enabled: bool,
    tone: ChipTone,
    cx: &mut Context<ConflictPanel>,
    on_click: impl Fn(&mut ConflictPanel, &mut Window, &mut Context<ConflictPanel>) + 'static,
) -> AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let background = cx.theme().background;
    let label: SharedString = label.into();
    let accent: Hsla = match tone {
        ChipTone::Normal => rgb(0x4c8bf5).into(),
        ChipTone::Primary => rgb(0x2fbf71).into(),
        ChipTone::Danger => rgb(0xef6e5e).into(),
    };
    let active_bg: Hsla = match tone {
        ChipTone::Normal => rgb(0x24304a).into(),
        ChipTone::Primary => rgb(0x16261d).into(),
        ChipTone::Danger => rgb(0x2a1f1a).into(),
    };
    let text_color: Hsla = if !enabled {
        muted
    } else if active || !matches!(tone, ChipTone::Normal) {
        accent
    } else {
        muted
    };
    let mut element = div()
        .id(ElementId::Name(id.into()))
        .test_support()
        .aria_label(label.clone())
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(if active { accent } else { border })
        .bg(if active { active_bg } else { background })
        .text_size(px(11.0))
        .text_color(text_color)
        .child(label);
    if enabled {
        element = element
            .hover(|el| el.bg(rgb(0x1f2937)))
            .on_click(cx.listener(move |this, _event, window, cx| {
                on_click(this, window, cx);
                cx.notify();
            }));
    }
    element.into_any_element()
}

/// 冲突面板泵：轮询后台刷新/动作任务（面板释放即退出）。
fn spawn_conflict_pump(window: &mut Window, cx: &mut Context<ConflictPanel>) {
    cx.spawn_in(window, async move |this, cx| {
        loop {
            let busy = this.update_in(cx, |panel, window, cx| {
                let Some(view) = panel.conflict_view_mut() else {
                    return false;
                };
                view.poll_background(window, cx);
                view.refreshing || view.acting || view.ai.is_loading()
            });
            let busy = match busy {
                Ok(busy) => busy,
                Err(_) => return,
            };
            let interval = if busy {
                CONFLICT_POLL_BUSY
            } else {
                CONFLICT_POLL_IDLE
            };
            cx.background_executor().timer(interval).await;
        }
    })
    .detach();
}
