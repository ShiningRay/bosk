//! diff-core — Bosk Diff 视图与暂存引擎的纯逻辑层（无 UI 依赖；Phase 0 切片
//! + Phase 2 暂存引擎完整化）。
//!
//! 三块能力（docs/plan.md §6.2 / §6.3 / §7 Phase 0 & Phase 2）：
//! 1. [`patch`]：unified diff / patch 解析（文件段、hunk、旧/新行号映射、
//!    `\ No newline at end of file`、CRLF、CJK/超长行、rename/mode/二进制）。
//! 2. [`textdiff`]：基于 `imara-diff`（histogram + indent heuristic）的
//!    行级与词级 diff 计算。
//! 3. [`stage`]：hunk / 行 / 整文件选区 → 最小合法 patch 构造 →
//!    `git apply --cached` / `--reverse --cached` 暂存与取消暂存引擎
//!    （子进程参数数组，绝不拼 shell；apply 前先 `--check --cached` 预检）。
//!    统一入口为 [`StageRequest`] + [`StageSelection`] + [`PatchBuilder`]，
//!    双向入口 [`stage`] / [`unstage`]；兼容旧 `*_selection` 系列函数。
//!
//! 黄金测试（`tests/staging_golden.rs`）在临时 git 仓库里用真实 `git` 2.x
//! 验证「选区 → 暂存 → `git diff --cached` / `git ls-files -s` 黄金一致 →
//! 取消暂存恢复」，覆盖中文注释、无尾换行、CRLF、空文件、新文件/删除/rename/
//! 模式变化、二进制拒绝、apply 失败 index 不变、多 hunk/相邻 hunk/部分行重叠等。

pub mod gitcli;
pub mod patch;
pub mod stage;
pub mod textdiff;

pub use patch::{parse_patch, FilePatch, Hunk, LineKind, ParseError, PatchLine};
pub use stage::{
    apply_request, build_staging_patch, changed_lines, line_is_changed,
    selection_for_line_marks, selection_for_new_lines, stage, stage_selection, unstage,
    unstage_selection, BuiltPatch, FileSelection, HunkSelection, PatchBuilder, StageDirection,
    StageError, StageOutcome, StageRequest, StageSelection,
};
pub use textdiff::{line_hunks, word_diff_char_spans, word_hunks};
