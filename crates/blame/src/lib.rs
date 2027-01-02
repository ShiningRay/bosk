//! blame：Bosk blame 核心（`docs/plan.md` §7 Phase 3、issue #35 核心部分）。
//!
//! 按文件运行系统 `git blame --line-porcelain`，返回逐行归属与提交元数据；
//! 所有参数以独立 argv 元素传递（绝不拼 shell 字符串，`--` 分隔 revision 与
//! 路径）。本 crate 只交付后台读 API；blame 视图 UI（虚拟列表、逐行 hover
//! 摘要、与 Diff/Commit 跳转）留待后续 UI issue。
//!
//! # 能力
//! - **逐行结果**：[`BlameLine`] 含
//!   `final_line` / `oid` / `author` / `author_mail` / `author_time` /
//!   `summary` / `orig_line` / `content`；[`BlameResult::commits`] 以 OID 去重
//!   保存 [`BlameCommit`] 元数据。
//! - **选项**：[`BlameOptions`] 支持 `rev`、`line_range`（`-L start,end`，
//!   1-based 闭区间）以及可选的 `-M`（`detect_moves`）/ `-C`（`detect_copies`），
//!   默认均关闭。
//! - **精确 argv**：[`blame_argv`] 返回传给 `Command::new(git_binary)` 的完整
//!   参数（不含可执行文件本身），与执行路径共用同一规划函数。
//! - **流式 + 有界内存**：stdout 由后台线程按 LF 切行走有界队列，调用线程
//!   逐行解析；单行 16 MiB 上限、stderr 64 KiB 上限；不保存 porcelain 原文。
//! - **取消**：传入 [`CancelToken`]（复用并再导出 `task_scheduler::CancelToken`）；
//!   取消时终止整棵 git 进程树并返回 [`BlameErrorKind::Cancelled`]。
//! - **错误分类**：[`BlameErrorKind`] 区分 `InvalidPath` / `InvalidRevision` /
//!   `InvalidRange` / `NotARepository` / `PathNotFound` / `BinaryFile` /
//!   `GitNotFound` / `SpawnFailed` / `ProcessFailed` / `MalformedOutput` /
//!   `Cancelled` / `Io`。
//! - **二进制检测**：被 blame 的输出行内容出现 NUL 字节时返回 `BinaryFile`
//!   （git blame 本身不会拒绝二进制；无 NUL 的二进制内容按 git 的文本口径处理）。
//!
//! # 示例
//! ```no_run
//! use blame::{BlameOptions, blame_file};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let options = BlameOptions::new()
//!     .rev("HEAD")
//!     .line_range(10, 20)
//!     .detect_moves(true);
//! let result = blame_file("path/to/repo", "src/lib.rs", &options)?;
//! for line in &result.lines {
//!     let commit = result.commit(&line.oid);
//!     let _ = (line.final_line, &line.author, &line.summary, line.content.as_str(), commit);
//! }
//! # Ok(())
//! # }
//! ```
//!
//! 取消/自定义 git 二进制（在后台线程中运行）：
//! ```no_run
//! use blame::{BlameExecOptions, BlameOptions, CancelToken, blame_file_with};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let token = CancelToken::new();
//! let options = BlameOptions::default();
//! let result = blame_file_with(
//!     "some/repo",
//!     "src/main.rs",
//!     &options,
//!     &BlameExecOptions::default(),
//!     &token,
//! )?;
//! # let _ = result;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod blame;
mod error;
mod model;
mod options;
mod parser;

pub use blame::{blame_file, blame_file_cancellable, blame_file_with};
pub use error::{BlameError, BlameErrorKind};
pub use model::{BlameCommit, BlameLine, BlameResult, PreviousCommit};
pub use options::{BlameExecOptions, BlameOptions, DEFAULT_POLL_INTERVAL, blame_argv};
pub use task_scheduler::CancelToken;
