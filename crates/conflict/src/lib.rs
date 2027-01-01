//! # conflict — Bosk 冲突解决器核心（docs/plan.md §7 Phase 2 / §10.6 手动部分，issue #29）
//!
//! 纯逻辑 + git CLI，无 UI 依赖；UI 冲突面板 / GPUI Kit `DiffConflict` 展示为后续独立 issue。
//!
//! 能力：
//! 1. **冲突状态检测**：[`detect_conflict_state`] 识别 merge / rebase（merge 或 apply 后端）/
//!    cherry-pick / revert；[`list_conflicts`] 用 `git ls-files -u -z` 列出冲突路径及
//!    stage 1(base)/2(ours)/3(theirs) OID。
//! 2. **三方内容**：[`read_three_way_file`] 读取 index stage blob（`git cat-file -s/blob`，
//!    读取前大小上限保护），缺失 stage 用 `Option`（add/add、delete/modify 等）。
//! 3. **区段模型**：[`analyze_three_way`] 输出稳定 [`ConflictHunk`]（`id` + 行区间）与
//!    unchanged / auto-merged 片段，区分纯冲突与可自动合并区段。
//! 4. **逐 hunk 解决**：[`HunkChoice`] + 纯函数 [`resolve_file`] 组装 [`ResolvedFile`]，
//!    并提供全取 ours / theirs / both 默认策略。
//! 5. **显式动作**：[`apply_resolution`] 只写工作区不 stage；[`stage_resolved`] 显式
//!    `git add -- path`；[`continue_operation`] / [`abort_operation`] 显式继续/中止。
//!    **任何函数都不会隐式 add / continue / abort**。
//!
//! ## rebase 下 ours/theirs 语义（必读）
//!
//! git index 的 stage 编号语义固定：stage 2 = ours，stage 3 = theirs。但在 **rebase**
//! 中 `HEAD` 是正在 rebase 到的 upstream，所以：
//! - **ours（stage 2）= 当前 HEAD / upstream**（已经检出的分支）；
//! - **theirs（stage 3）= 被重放的提交（rebase 源）**。
//!
//! 这与 merge 时“ours=我的分支、theirs=对方分支”的直觉相反。本 crate 字段名严格沿用
//! git index（不偷偷交换）；UI 请用 [`side_labels`] 获得明确标签（如
//! “当前(HEAD/upstream)” / “传入(rebase 源)”）。详见 `crates/conflict/README.md`。

pub mod error;
mod git;
pub mod merge;
pub mod ops;
pub mod state;

pub use error::{BlobStage, ConflictError};
pub use merge::{
    AutoMergeSide, ConflictAnalysis, ConflictHunk, DefaultStrategy, HunkChoice, LineRange,
    MergeSegment, ResolvedFile, Text, ThreeWayFile, analyze_three_way, default_choices,
    resolve_all_both, resolve_all_ours, resolve_all_theirs, resolve_file,
    resolve_file_with_strategy,
};
pub use ops::{
    CommandOutcome, abort_operation, apply_deletion, apply_resolution, apply_resolved_file,
    continue_operation, stage_resolved,
};
pub use state::{
    ConflictEntry, ConflictState, DEFAULT_MAX_BLOB_BYTES, OperationKind, RebaseKind, SideLabels,
    detect_conflict_state, list_conflicts, read_three_way_file, read_three_way_file_from_entry,
    read_three_way_file_with_limit, side_labels,
};
