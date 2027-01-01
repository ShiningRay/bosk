//! diff-core — Bosk Phase 0 Diff 视图切片的纯逻辑层（无 UI 依赖）。
//!
//! 三块能力（docs/plan.md §6.2 / §6.3 / §7 Day 3–5 切片 2）：
//! 1. [`patch`]：unified diff / patch 解析（文件段、hunk、旧/新行号映射、
//!    `\ No newline at end of file`、CRLF、CJK/超长行）。
//! 2. [`textdiff`]：基于 `imara-diff`（histogram + indent heuristic）的
//!    行级与词级 diff 计算。
//! 3. [`stage`]：行选区 → 最小 patch 构造 → `git apply --cached` /
//!    `--reverse --cached` 暂存与取消暂存引擎（子进程参数数组，绝不拼 shell）。
//!
//! 黄金测试（`tests/staging_golden.rs`）在临时 git 仓库里用真实 `git` 2.x
//! 验证「选若干行 → 暂存 → `git diff --cached` 与选区逐字一致」，
//! 覆盖中文注释、无尾换行、CRLF、超长行、多 hunk、部分行重叠等边界。

pub mod gitcli;
pub mod patch;
pub mod stage;
pub mod textdiff;

pub use patch::{parse_patch, FilePatch, Hunk, LineKind, ParseError, PatchLine};
pub use stage::{
    build_staging_patch, changed_lines, selection_for_line_marks, selection_for_new_lines,
    stage_selection, unstage_selection, FileSelection, HunkSelection, StageError,
};
pub use textdiff::{line_hunks, word_diff_char_spans, word_hunks};
