//! git-engine：Bosk 正式的 `GitEngine` 读路径抽象（docs/plan.md §6.1
//! 「Git Engine Layer」、§6.2「批量读历史」、§6.3 异步纪律；对应 issue #10）。
//!
//! # 边界
//! - **读路径（本 crate，gix 实现）**：open / HEAD / refs（本地+远程+标签，
//!   含 annotated tag peeled）/ 流式提交（bounded、默认 10,000 可配、接收端
//!   断开或显式 cancel 即停线程）/ 提交详情（parents、author、时间、
//!   subject、tree 条目）/ blob 内容（Oid 或路径，大小上限保护）。
//! - **commit-graph**：打开时探测并在 [`RepoInfo`] 快照；walk 自动借图加速；
//!   [`CommitQuery::min_generation`] 用 generation 数剪枝（沿父方向严格
//!   递减 → 可安全剪除整个子图，避免遍历全部历史）；无图时退化为不截断，
//!   `Done.cutoff_applied` 如实透出。
//! - **写路径**：不进 [`GitEngine`]。见 [`write`] 模块——接口 + 错误模型已
//!   定稿，Phase 2 以系统 git CLI 执行器实现；[`GixEngine`] 不实现写 trait，
//!   读引擎在类型系统上不可能产生写副作用。
//! - **Diff 输入边界**：[`GitEngine::read_blob`] / [`GitEngine::read_blob_by_path`]
//!   供 diff-core 消费，返回自有 [`BlobData`]（bytes + total_size + 截断标志
//!   + 二进制嗅探 + 文本）。
//! - **cat-file 进程池**（issue #11，§6.2「批量读 blob / tree 内容」）：
//!   [`CatFilePool`] 长驻 `git cat-file --batch` / `--batch-check` 子进程
//!   （每仓默认保活 2–4 个），供 blob 批量读走原生 git 的 pack 解压与
//!   100% 格式兼容；`GixEngine` 的 `read_blob` / `read_blob_by_path` 默认
//!   走池、基础设施故障回退 gix，其余读路径仍走 gix（见 [`cat_file`]）。
//! - **status 扫描**（issue #12，§6.2「status 扫描」）：两套实现（gix
//!   status 平台 / 系统 git CLI porcelain v2 -z）映射到统一
//!   [`StatusEntry`] 模型；默认走基准胜者 [`StatusImpl::Gix`]，
//!   [`GitEngine::status_with`] 配置切换（见 [`status`]）。
//! - **remote 执行器**（issue #27，§6.2「所有写操作」行 + 凭据行、§8 R5）：
//!   fetch/pull/push 一律经系统 `git` CLI 子进程（argv 数组，绝不拼 shell
//!   字符串），流式进度（`--progress` stderr 的 `\r`/`\n` 行 → 结构化
//!   [`RemoteEvent`]）、取消/超时（kill 进程树，无僵尸）、凭据
//!   （`GIT_TERMINAL_PROMPT=0` + 自定义 `GIT_ASKPASS` 回调桥 + OS keychain
//!   存储抽象；SSH 走系统 ssh-agent，本层不接管）。见 [`remote`]。
//! - **公开 API 不暴露 gix 类型**：gix 只存在于 crate 内部（`gix_impl`）。
//!
//! # 用法
//! ```no_run
//! use git_engine::{open, CommitQuery, GitEngine};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let engine = open("some/repo")?;
//! let head = engine.resolve_head()?;
//! let refs = engine.list_refs()?;
//! let stream = engine.stream_commits(CommitQuery::default())?;
//! // UI 线程循环里非阻塞聚合：
//! // git_engine::drain_available(&stream, |event| { /* 批量 append + 一次 notify */ });
//! # Ok(())
//! # }
//! ```
//!
//! # 排序选型（承 Day 3–5 切片实测，2027-01）
//! 默认提交时间新→旧流式优先队列（等价 `Sorting::ByCommitTime`）。gix 的
//! Topo/DateOrder 在首次产出前要探索全部可见历史，1M 级仓库首屏会整段
//! 阻塞；时间单调仓（含 bench-gen 夹具与绝大多数真实仓库）下其输出满足
//! 「子先父后」，与 `git rev-list --date-order` 一致（[`verify`] 与集成测试
//! 校验）。时钟倒流仓库可能出孤泳道，属已知取舍（plan §6.3 跳转恢复机制
//! 在后续切片处理）。

pub mod cat_file;
pub mod error;
pub mod model;
pub mod remote;
pub mod status;
pub mod stream;
pub mod verify;
pub mod write;

mod engine;
mod gix_impl;
mod proc;

pub use cat_file::{CatFileConfig, CatFileMeta, CatFileObject, CatFilePool, CatFileType};
pub use engine::{GitEngine, open};
pub use error::{EngineError, EngineErrorKind, EngineResult};
pub use gix_impl::GixEngine;
pub use model::{
    BlobData, BlobOptions, CHUNK_SIZE, CommitDetails, CommitGraphInfo, CommitQuery, CommitRow,
    DEFAULT_BLOB_MAX_BYTES, DEFAULT_MAX_COUNT, EntryKind, HeadInfo, Oid, RefDecoration, RefInfo,
    RefKind, RepoInfo, Signature, TreeEntry,
};
pub use remote::{
    AskpassRequest, CredentialProvider, CredentialStore, CredentialStoreError, FetchOptions,
    GitRemote, KeyringCredentialStore, MemoryCredentialStore, ProgressEvent, ProgressPhase,
    PullOptions, PullStrategy, PushOptions, RemoteError, RemoteEvent, RemoteOutcome, RunOptions,
    redact_url_credentials,
};
pub use status::{
    StatusDiff, StatusEntry, StatusImpl, StatusKind, StatusState, SubmoduleState,
    compare_status_sets, parse_porcelain_v2,
};
pub use stream::{CommitStream, DrainEvent, DrainOutcome, StreamEvent, drain_available};
pub use write::{GitWriteEngine, WriteError, WriteErrorKind, WriteEvent, WriteOp, WriteOutcome};
