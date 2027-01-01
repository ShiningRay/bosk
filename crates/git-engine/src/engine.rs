//! `GitEngine` trait 定稿（issue #10 / docs/plan.md §6.1 Git Engine Layer）。
//!
//! 读路径全部在 trait 上；公开 API 不暴露 gix 类型（gix 只存在于 crate 内部
//! 实现）。写路径不进本 trait：见 [`crate::write::GitWriteEngine`] 边界设计
//!（Phase 2 以系统 git CLI 执行器实现）。Alpha-0 视图直接消费
//! `Arc<dyn GitEngine>`。

use std::path::Path;

use crate::error::EngineResult;
use crate::gix_impl::GixEngine;
use crate::model::{
    BlobData, BlobOptions, CommitDetails, CommitQuery, CommitRow, HeadInfo, RefInfo, RepoInfo,
    TreeEntry,
};
use crate::status::{StatusEntry, StatusImpl};
use crate::stream::CommitStream;
use crate::verify::VerifyReport;

/// Git 读路径引擎抽象：open 后按需调用；所有方法可在多线程并发调用
///（每次调用独立开线程局部句柄，无共享可变状态）。
pub trait GitEngine: Send + Sync {
    /// 仓库工作目录（发现仓库的起点路径）。
    fn repo_path(&self) -> &Path;

    /// 仓库静态信息（打开时快照：workdir/gitdir/shallow/commit-graph）。
    fn repo_info(&self) -> &RepoInfo;

    /// 解析 HEAD（unborn 空仓库也返回成功，见 [`HeadInfo`]）。
    fn resolve_head(&self) -> EngineResult<HeadInfo>;

    /// 枚举 refs：本地分支、远程分支（`refs/remotes/*`）、标签（含
    /// annotated tag 的 peeled）；符号引用跳过；按 (类型, 名) 排序。
    fn list_refs(&self) -> EngineResult<Vec<RefInfo>>;

    /// 流式读取提交（bounded：默认 10,000 可配）。后台线程按 chunk 经
    /// channel 推送；接收端断开或显式 cancel 即停线程。
    fn stream_commits(&self, query: CommitQuery) -> EngineResult<CommitStream>;

    /// 读取单条提交详情：parents、author/committer 签名、时间、subject/body、
    /// 根树条目。
    fn commit_details(&self, oid: crate::model::Oid) -> EngineResult<CommitDetails>;

    /// 列出树的单层条目；传 commit oid 自动解到其根树。
    fn list_tree(&self, tree_or_commit: crate::model::Oid) -> EngineResult<Vec<TreeEntry>>;

    /// 按 oid 读 blob（大小上限保护，见 [`BlobOptions`]）。
    fn read_blob(&self, oid: crate::model::Oid, opts: BlobOptions) -> EngineResult<BlobData>;

    /// 按路径读 blob（diff 输入边界）；路径无 blob（目录/缺失/子模块）时
    /// 返回 `Ok(None)`。
    fn read_blob_by_path(
        &self,
        tree_or_commit: crate::model::Oid,
        path: &str,
        opts: BlobOptions,
    ) -> EngineResult<Option<BlobData>>;

    /// commit-graph 内的最大 generation；无图/不可用时 `None`。
    fn max_generation(&self) -> EngineResult<Option<u32>>;

    /// 扫描工作区 status（issue #12，docs/plan.md §6.2「status 扫描」），
    /// 统一 [`StatusEntry`] 模型，默认走基准胜者 [`StatusImpl::default`]。
    fn status(&self) -> EngineResult<Vec<StatusEntry>> {
        self.status_with(StatusImpl::default())
    }

    /// 以指定后端扫描 status（issue #12 的配置切换入口）。两套实现
    /// （git CLI porcelain v2 / gix status 平台）输出同一模型。
    fn status_with(&self, backend: StatusImpl) -> EngineResult<Vec<StatusEntry>>;

    /// 与系统 git CLI 对照校验（count / 首条 / 集合 / date-order / 子先父后）。
    /// 需要系统 PATH 中的 `git`；仅测试与 `--verify` 路径使用。
    fn verify_against_git_cli(&self, rows: &[CommitRow], git_scope_limit: usize) -> VerifyReport {
        crate::verify::verify_against_git_cli(self.repo_path(), rows, git_scope_limit)
    }
}

/// 打开仓库（当前唯一实现为 gix 读引擎 [`GixEngine`]）。
pub fn open(path: impl AsRef<Path>) -> EngineResult<GixEngine> {
    GixEngine::open(path)
}
