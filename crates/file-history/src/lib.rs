//! file-history：Bosk 文件历史核心（`docs/plan.md` §7 Phase 3、issue #36 核心部分）。
//!
//! 查询单个文件的提交历史：通过系统 `git` CLI 运行
//! `git log --follow --name-status -M`，返回每条提交的元数据与文件变更状态
//! （新增/修改/删除/重命名/复制等）。所有参数以独立 argv 元素传递（绝不拼
//! shell 字符串，`--` 分隔 revision 与路径）。本 crate 只交付后台读 API 与
//! diff 参数计划；文件历史视图 UI（虚拟列表、与 Diff 视图联动）留待后续 UI
//! issue。
//!
//! # 能力
//! - **单文件历史**：[`file_history`] 返回 [`FileHistoryResult`]：
//!   `commits: Vec<FileCommit>`（默认新→旧）与 `truncated`。每条
//!   [`FileCommit`] 含 `oid` / `author` / `author_time` / `committer_time` /
//!   `subject` / `status` / `old_path` / `new_path`。
//! - **跨重命名追踪**：[`FileHistoryOptions::follow`] 默认 `true`（`--follow`），
//!   重命名（含重命名+修改）之前的历史继续返回，重命名提交带
//!   `status = Renamed` 与 `old_path` / `new_path`；`follow = false` 时不带
//!   `--follow`，历史在改名处截止。
//! - **选项**：[`FileHistoryOptions`] 支持 `rev`（从指定 revision 回溯）、
//!   `follow`、`limit`（返回条数上限，`None` 不截断；`Some(0)` 以
//!   `InvalidOptions` 拒绝）。git 侧以 `--max-count=<limit + 1>` 限流，解析器
//!   最多保留 `limit + 1` 条，最终截断并置 `truncated`。
//! - **精确 argv**：[`file_history_argv`] 返回传给 `Command::new(git_binary)`
//!   的完整参数（不含可执行文件本身），与执行路径共用同一规划函数。
//!   合并提交以 `--diff-merges=first-parent` 输出相对第一父提交的一份状态。
//! - **流式 + 有界内存**：stdout 由后台线程按 LF 切行走有界队列，调用线程逐行
//!   解析；单行 16 MiB 上限、stderr 64 KiB 上限。
//! - **取消**：传入 [`CancelToken`]（复用并再导出 `task_scheduler::CancelToken`）；
//!   取消时终止整棵 git 进程树并返回 [`FileHistoryErrorKind::Cancelled`]。
//! - **错误分类**：[`FileHistoryErrorKind`] 区分 `InvalidPath` / `InvalidOptions` /
//!   `InvalidRevision` / `NotARepository` / `PathNotFound` / `EmptyRepository` /
//!   `GitNotFound` / `SpawnFailed` / `ProcessFailed` / `MalformedOutput` /
//!   `Cancelled` / `Io`。
//! - **Diff 参数计划**：[`file_diff_argv`] 生成
//!   `git diff-tree --no-commit-id --patch --root --diff-merges=first-parent -M
//!   <commit> -- <path>` 参数，供后续 UI 调用 diff 渲染层查看某 commit 对该
//!   path 的补丁。
//!
//! # 示例
//! ```no_run
//! use file_history::{FileHistoryOptions, file_history};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let options = FileHistoryOptions::new().rev("HEAD").limit(200);
//! let result = file_history("path/to/repo", "src/lib.rs", &options)?;
//! for commit in &result.commits {
//!     let _ = (
//!         &commit.oid,
//!         &commit.author,
//!         commit.author_time,
//!         commit.committer_time,
//!         &commit.subject,
//!         commit.status,
//!         &commit.old_path,
//!         &commit.new_path,
//!     );
//! }
//! println!("truncated = {}", result.truncated);
//! # Ok(())
//! # }
//! ```
//!
//! 关闭重命名追踪以及为某条历史记录规划 diff 参数：
//! ```no_run
//! use file_history::{FileHistoryOptions, file_diff_argv, file_history};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let options = FileHistoryOptions::new().follow(false);
//! let history = file_history("some/repo", "docs/guide.md", &options)?;
//! if let Some(first) = history.commits.first() {
//!     let argv = file_diff_argv("some/repo", &first.oid, "docs/guide.md")?;
//!     let _ = argv; // 交给 git 子进程（diff-tree 参数计划）
//! }
//! # Ok(())
//! # }
//! ```
//!
//! 取消/自定义 git 二进制（在后台线程中运行）：
//! ```no_run
//! use file_history::{CancelToken, FileHistoryExecOptions, FileHistoryOptions, file_history_with};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let token = CancelToken::new();
//! let options = FileHistoryOptions::default();
//! let result = file_history_with(
//!     "some/repo",
//!     "src/main.rs",
//!     &options,
//!     &FileHistoryExecOptions::default(),
//!     &token,
//! )?;
//! # let _ = result;
//! # Ok(())
//! # }
//! ```
//!
//! # 边界
//! 本 crate 只提供后台单文件历史读取与 diff 参数计划；不包含 UI 文件历史视图，
//! 不修改 `crates/ui-workbench`、`crates/github`、`crates/blame` 或任何既有 crate。

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;
mod history;
mod model;
mod options;
mod parser;

pub use error::{FileHistoryError, FileHistoryErrorKind};
pub use history::{file_history, file_history_cancellable, file_history_with};
pub use model::{FileChangeStatus, FileCommit, FileHistoryResult};
pub use options::{
    DEFAULT_POLL_INTERVAL, FileHistoryExecOptions, FileHistoryOptions, LOG_FORMAT, file_diff_argv,
    file_history_argv,
};
pub use task_scheduler::CancelToken;
