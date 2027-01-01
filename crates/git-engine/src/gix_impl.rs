//! [`GitEngine`] 的 gix 实现（gix 只存在于本模块，公开 API 全为自有类型）。
//!
//! 结构：[`GixEngine`] 持有 `gix::ThreadSafeRepository`（Send+Sync，依赖
//! `parallel` feature）与打开时快照的 [`RepoInfo`]；每个操作在当前线程
//! `to_thread_local()` 出一个线程局部 `Repository`（含各自的 object cache），
//! 因此 trait 天然跨线程并发安全。流式读取在独立 OS 线程上跑
//! `rev_walk(selected)`：按提交时间新→旧优先队列，谓词实现 generation
//! cutoff 剪枝（commit-graph 存在时谓词查图剪除整个低 generation 子图）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::Instant;

use gix::bstr::ByteSlice;
use gix::hash::ObjectId;
use gix::object::Kind;
use gix::objs::tree::EntryKind as GixEntryKind;
use gix::refs::TargetRef;
use gix::revision::walk::{CommitTimeOrder, Sorting};

use crate::cat_file::{CatFileMeta, CatFileObject, CatFilePool, CatFileType};
use crate::engine::GitEngine;
use crate::error::{EngineError, EngineErrorKind, EngineResult, cancelled_send};
use crate::model::{
    BINARY_PROBE_BYTES, BlobData, BlobOptions, CommitDetails, CommitGraphInfo, CommitQuery,
    CommitRow, EntryKind, HeadInfo, Oid, RefDecoration, RefInfo, RefKind, RepoInfo, Signature,
    TreeEntry,
};
use crate::status::{StatusEntry, StatusImpl};
use crate::stream::{CommitStream, StreamEvent};

/// walk 期间的对象缓存（ByCommitTime 排序下提交会重复访问，gix 文档建议）。
const OBJECT_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// gix 读引擎（[`crate::open`] 构造；[`GitEngine`] 唯一实现）。
#[derive(Clone)]
pub struct GixEngine {
    repo: gix::ThreadSafeRepository,
    /// 发现仓库时传入的路径（供 CLI 校验/日志定位）。
    origin_path: PathBuf,
    info: RepoInfo,
    /// 长驻 `git cat-file` 子进程池（issue #11）：blob 读取走池（原生 git
    /// pack 解压 + 免每文件 fork），基础设施故障回退 gix 直读。懒创建，
    /// 克隆间共享同一实例；一旦创建失败（理论上仅配置非法）永久退回 gix。
    cat_file: Arc<OnceLock<CatFilePool>>,
    /// 最近一次 status 扫描使用的后端（issue #12 配置切换的可观测证据，
    /// 测试/诊断用）。None = 尚未调用；Arc 内共享使 Clone 语义保持一致。
    last_status_backend: Arc<AtomicU8>,
}

impl std::fmt::Debug for GixEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GixEngine")
            .field("origin_path", &self.origin_path)
            .field("info", &self.info)
            .field("cat_file_pool_live", &self.cat_file().live_process_count())
            .finish()
    }
}

impl GixEngine {
    pub fn open(path: impl AsRef<Path>) -> EngineResult<Self> {
        let path = path.as_ref();
        let tsr = gix::ThreadSafeRepository::discover(path)
            .map_err(|err| EngineError::wrap(EngineErrorKind::RepoOpen, "discover repo", err))?;
        Self::from_thread_safe(tsr, path.to_path_buf())
    }

    fn from_thread_safe(
        tsr: gix::ThreadSafeRepository,
        origin_path: PathBuf,
    ) -> EngineResult<Self> {
        let repo = gix::Repository::from(&tsr);
        if repo.object_hash() != gix::hash::Kind::Sha1 {
            return Err(EngineError::new(
                EngineErrorKind::Unsupported,
                "open repo",
                "sha256 repositories are not supported yet (public Oid is 40-hex sha1)",
            ));
        }
        let shallow = repo.is_shallow().unwrap_or(false);
        // commit-graph 是可选加速件：读取失败一律按 Absent 处理（与 git
        // 「cache 可选」语义一致），不让坏图挡住正常读路径。
        let commit_graph = match repo.commit_graph_if_enabled() {
            Ok(Some(graph)) => CommitGraphInfo::Present {
                commit_count: graph.num_commits(),
                generations_available: graph.generation_numbers_available(),
                corrected_commit_dates: graph.corrected_commit_dates_available(),
            },
            Ok(None) | Err(_) => CommitGraphInfo::Absent,
        };
        let info = RepoInfo {
            work_dir: tsr.work_dir().map(Path::to_path_buf),
            git_dir: tsr.git_dir().to_path_buf(),
            shallow,
            commit_graph,
        };
        Ok(Self {
            repo: tsr,
            origin_path,
            info,
            cat_file: Arc::new(OnceLock::new()),
            last_status_backend: Arc::new(AtomicU8::new(0)),
        })
    }

    fn tl(&self) -> gix::Repository {
        gix::Repository::from(&self.repo)
    }

    /// 诊断（测试/运维用）：最近一次 [`GitEngine::status_with`] 实际使用的
    /// 后端——配置切换是否生效的可观测证据；尚未调用过 status 时为 `None`。
    #[doc(hidden)]
    pub fn status_backend_last_used(&self) -> Option<StatusImpl> {
        match self.last_status_backend.load(Ordering::Relaxed) {
            1 => Some(StatusImpl::Gix),
            2 => Some(StatusImpl::GitCli),
            _ => None,
        }
    }

    /// 懒创建并共享 cat-file 池（克隆共用同一实例）。
    fn cat_file(&self) -> &CatFilePool {
        self.cat_file
            .get_or_init(|| CatFilePool::open(&self.origin_path))
    }

    /// 诊断（测试/运维用）：cat-file 池当前存活的子进程 pid 列表。
    #[doc(hidden)]
    pub fn cat_file_process_ids(&self) -> Vec<u32> {
        self.cat_file().process_ids()
    }

    fn resolve_tree_id(repo: &gix::Repository, id: ObjectId) -> EngineResult<ObjectId> {
        let header = repo
            .try_find_header(id)
            .map_err(|err| {
                EngineError::wrap(EngineErrorKind::ObjectRead, "read object header", err)
            })?
            .ok_or_else(|| {
                EngineError::new(
                    EngineErrorKind::ObjectMissing,
                    "read object header",
                    format!("object {id} not found"),
                )
            })?;
        match header.kind() {
            Kind::Tree => Ok(id),
            Kind::Commit => repo
                .find_commit(id)
                .and_then(|commit| commit.tree_id())
                .map(|tree| tree.detach())
                .map_err(|err| {
                    EngineError::wrap(EngineErrorKind::ObjectRead, "peel commit to tree", err)
                }),
            other => Err(EngineError::new(
                EngineErrorKind::InvalidInput,
                "resolve tree",
                format!("oid {id} is a {other:?}, not a tree or commit"),
            )),
        }
    }

    fn read_blob_inner(
        repo: &gix::Repository,
        id: ObjectId,
        opts: BlobOptions,
    ) -> EngineResult<BlobData> {
        let oid = Oid::from_gix(id)?;
        let header = repo
            .try_find_header(id)
            .map_err(|err| EngineError::wrap(EngineErrorKind::ObjectRead, "read blob header", err))?
            .ok_or_else(|| {
                EngineError::new(
                    EngineErrorKind::ObjectMissing,
                    "read blob header",
                    format!("object {id} not found"),
                )
            })?;
        if header.kind() != Kind::Blob {
            return Err(EngineError::new(
                EngineErrorKind::InvalidInput,
                "read blob",
                format!("oid {id} is a {:?}, not a blob", header.kind()),
            ));
        }
        let total = header.size();
        // 大小上限保护：超限不解压对象本体（gix 只能整体解码），只透出
        // total_size，把「文件过大」的判断交给 UI/diff-core。
        if total > opts.max_bytes as u64 {
            return Ok(blob_from_parts(oid, total, Vec::new(), true));
        }
        let object = repo
            .find_object(id)
            .map_err(|err| EngineError::wrap(EngineErrorKind::ObjectRead, "decode blob", err))?;
        // blob 已被 BlobOptions.max_bytes 约束（默认 ≤16MiB），clone 开销可控。
        Ok(blob_from_parts(oid, total, object.data.clone(), false))
    }

    /// cat-file 池读 blob：先 `--batch-check` 拿大小（超限不解压内容，与
    /// gix 路径同语义），未超限再 `--batch` 读全量。
    fn read_blob_via_pool(
        pool: &CatFilePool,
        oid: Oid,
        opts: BlobOptions,
    ) -> EngineResult<BlobData> {
        let request = oid.to_string();
        let meta: CatFileMeta = pool.check(&request)?;
        if meta.kind != CatFileType::Blob {
            return Err(EngineError::new(
                EngineErrorKind::InvalidInput,
                "read blob (cat-file)",
                format!("oid {oid} is a {}, not a blob", meta.kind),
            ));
        }
        if meta.size > opts.max_bytes as u64 {
            return Ok(blob_from_parts(meta.oid, meta.size, Vec::new(), true));
        }
        let obj: CatFileObject = pool.read(&request)?;
        if obj.meta.size != meta.size {
            return Err(EngineError::new(
                EngineErrorKind::ProcessFailed,
                "read blob (cat-file)",
                format!(
                    "size changed between check and read: {} vs {}",
                    meta.size, obj.meta.size
                ),
            ));
        }
        Ok(blob_from_parts(meta.oid, meta.size, obj.data, false))
    }

    fn list_tree_inner(repo: &gix::Repository, id: ObjectId) -> EngineResult<Vec<TreeEntry>> {
        let tree_id = Self::resolve_tree_id(repo, id)?;
        let tree = repo
            .find_tree(tree_id)
            .map_err(|err| EngineError::wrap(EngineErrorKind::ObjectRead, "find tree", err))?;
        let decoded = tree
            .decode()
            .map_err(|err| EngineError::wrap(EngineErrorKind::ObjectRead, "decode tree", err))?;
        let mut out = Vec::with_capacity(decoded.entries.len());
        for entry in &decoded.entries {
            out.push(TreeEntry {
                name: entry.filename.to_str_lossy().into_owned(),
                oid: Oid::from_gix(ObjectId::from(entry.oid))?,
                mode: u32::from(entry.mode.value()),
                kind: map_entry_kind(entry.mode.kind()),
            });
        }
        Ok(out)
    }
}

fn map_entry_kind(kind: GixEntryKind) -> EntryKind {
    match kind {
        GixEntryKind::Tree => EntryKind::Tree,
        GixEntryKind::Blob => EntryKind::Blob,
        GixEntryKind::BlobExecutable => EntryKind::Executable,
        GixEntryKind::Link => EntryKind::Link,
        GixEntryKind::Commit => EntryKind::Commit,
    }
}

/// 组装 [`BlobData`]（gix 与 cat-file 池两条读路径共用的收尾：二进制嗅探
/// 与文本解码；截断时按 git 启发式恒标 binary）。
pub(crate) fn blob_from_parts(
    oid: Oid,
    total_size: u64,
    data: Vec<u8>,
    truncated: bool,
) -> BlobData {
    let binary = truncated || data[..data.len().min(BINARY_PROBE_BYTES)].contains(&0u8);
    let text = (!binary).then(|| String::from_utf8_lossy(&data).into_owned());
    BlobData {
        oid,
        total_size,
        data,
        truncated,
        binary,
        text,
    }
}

fn signature_from(sig: &gix::actor::SignatureRef<'_>) -> Signature {
    // 时间字段是原始串；损坏/缺失时按 0 兜底（与 gix-object 同策略）。
    let time = sig.time().unwrap_or_default();
    Signature {
        name: sig.name.to_str_lossy().into_owned(),
        email: sig.email.to_str_lossy().into_owned(),
        time_unix: time.seconds,
        tz_offset_minutes: time.offset / 60,
    }
}

/// 校验 tree 内相对路径：`/` 分隔、禁空段/`.`/`..`/反斜杠/NUL。
fn validate_tree_path(path: &str) -> EngineResult<Vec<String>> {
    if path.is_empty() {
        return Err(EngineError::new(
            EngineErrorKind::PathInvalid,
            "parse path",
            "empty path",
        ));
    }
    let mut comps = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(EngineError::new(
                EngineErrorKind::PathInvalid,
                "parse path",
                format!("invalid path component in {path:?}"),
            ));
        }
        if comp.contains('\\') || comp.contains('\0') {
            return Err(EngineError::new(
                EngineErrorKind::PathInvalid,
                "parse path",
                format!("path separator or NUL inside component: {path:?}"),
            ));
        }
        comps.push(comp.to_string());
    }
    Ok(comps)
}

/// 行内装饰表：提交 id → 装饰列表。
type Decorations = HashMap<ObjectId, Vec<RefDecoration>>;

/// refs 装饰表 + HEAD 提交 id（分离 HEAD 行内标记用）。
fn build_decorations(repo: &gix::Repository) -> EngineResult<(Decorations, Option<ObjectId>)> {
    let mut head = repo.head().ok();
    let head_commit = head
        .as_mut()
        .and_then(|h| h.peel_to_commit().ok())
        .map(|commit| commit.id);
    let head_ref_name = head
        .as_ref()
        .and_then(|h| h.referent_name())
        .map(|name| name.as_bstr().to_owned());

    let mut decorations: HashMap<ObjectId, Vec<RefDecoration>> = HashMap::new();
    for reference in repo
        .references()
        .map_err(|err| EngineError::wrap(EngineErrorKind::RefsRead, "open references", err))?
        .all()
        .map_err(|err| EngineError::wrap(EngineErrorKind::RefsRead, "iterate references", err))?
    {
        let reference = reference
            .map_err(|err| EngineError::wrap(EngineErrorKind::RefsRead, "read reference", err))?;
        let full = reference.name().as_bstr();
        let full_bytes = full.as_bytes();
        // 行内装饰只放本地分支与标签（与 git log --decorate 默认一致）；
        // 远程分支走 list_refs 侧栏。
        let (kind, short) = if let Some(rest) = full_bytes.strip_prefix(b"refs/heads/") {
            (RefKind::LocalBranch, rest)
        } else if let Some(rest) = full_bytes.strip_prefix(b"refs/tags/") {
            (RefKind::Tag, rest)
        } else {
            continue;
        };
        let TargetRef::Object(id) = reference.target() else {
            continue; // 符号引用（HEAD、origin/HEAD）不作为装饰。
        };
        let is_head = head_ref_name
            .as_ref()
            .is_some_and(|h| h.as_bytes() == full_bytes);
        decorations
            .entry(ObjectId::from(id))
            .or_default()
            .push(RefDecoration {
                name: short.to_str_lossy().into_owned(),
                kind,
                is_head,
            });
    }
    Ok((decorations, head_commit))
}

/// 解析查询的起始 tips；unborn/空 → 空流。
fn resolve_tips(repo: &gix::Repository, query: &CommitQuery) -> EngineResult<Vec<ObjectId>> {
    if !query.tips.is_empty() {
        return Ok(query.tips.iter().map(|o| o.to_gix()).collect::<Vec<_>>());
    }
    let head = match repo.head() {
        Ok(head) => head,
        // fresh init：HEAD 符号指向尚不存在的分支。
        Err(_) => return Ok(Vec::new()),
    };
    let mut head = head;
    let commit = match head.peel_to_commit() {
        Ok(commit) => commit,
        Err(_) => return Ok(Vec::new()),
    };
    Ok(vec![commit.id])
}

impl GitEngine for GixEngine {
    fn repo_path(&self) -> &Path {
        &self.origin_path
    }

    fn repo_info(&self) -> &RepoInfo {
        &self.info
    }

    fn resolve_head(&self) -> EngineResult<HeadInfo> {
        let repo = self.tl();
        let mut head = repo
            .head()
            .map_err(|err| EngineError::wrap(EngineErrorKind::HeadResolve, "read HEAD", err))?;
        let branch = head.referent_name().map(|name| {
            let full = name.as_bstr().as_bytes();
            let short = full.strip_prefix(b"refs/heads/").unwrap_or(full);
            String::from_utf8_lossy(short).into_owned()
        });
        let commit = head
            .peel_to_commit()
            .ok()
            .and_then(|commit| Oid::from_gix(commit.id).ok());
        Ok(HeadInfo {
            commit,
            branch,
            detached: head.is_detached(),
            unborn: head.is_unborn(),
        })
    }

    fn list_refs(&self) -> EngineResult<Vec<RefInfo>> {
        let repo = self.tl();
        let head_ref_name = repo
            .head()
            .ok()
            .and_then(|head| head.referent_name().map(|name| name.as_bstr().to_owned()));

        let mut out: Vec<RefInfo> = Vec::new();
        for reference in repo
            .references()
            .map_err(|err| EngineError::wrap(EngineErrorKind::RefsRead, "open references", err))?
            .all()
            .map_err(|err| {
                EngineError::wrap(EngineErrorKind::RefsRead, "iterate references", err)
            })?
        {
            let mut reference = reference.map_err(|err| {
                EngineError::wrap(EngineErrorKind::RefsRead, "read reference", err)
            })?;
            // 先拷出名字（owned），后面 peel_to_id 需要 &mut reference。
            let name = reference.name().as_bstr().to_owned();
            let full_bytes = name.as_bytes();
            let (kind, short) = if let Some(rest) = full_bytes.strip_prefix(b"refs/heads/") {
                (RefKind::LocalBranch, rest)
            } else if let Some(rest) = full_bytes.strip_prefix(b"refs/tags/") {
                (RefKind::Tag, rest)
            } else if let Some(rest) = full_bytes.strip_prefix(b"refs/remotes/") {
                (RefKind::RemoteBranch, rest)
            } else {
                continue;
            };
            let TargetRef::Object(id_ref) = reference.target() else {
                continue; // 符号引用（HEAD、origin/HEAD）跳过。
            };
            let id = ObjectId::from(id_ref);
            let is_head = head_ref_name
                .as_ref()
                .is_some_and(|h| h.as_bytes() == full_bytes);
            // annotated tag 解包到首个非 tag 对象（装饰映射与跳转用）。
            let peeled = if kind == RefKind::Tag {
                reference
                    .peel_to_id()
                    .ok()
                    .map(|peeled| peeled.detach())
                    .filter(|peeled| *peeled != id)
                    .and_then(|peeled| Oid::from_gix(peeled).ok())
            } else {
                None
            };
            out.push(RefInfo {
                name: short.to_str_lossy().into_owned(),
                kind,
                target: Oid::from_gix(id)?,
                peeled,
                is_head,
            });
        }
        out.sort_by(|a, b| {
            kind_rank(a.kind)
                .cmp(&kind_rank(b.kind))
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(out)
    }

    fn stream_commits(&self, query: CommitQuery) -> EngineResult<CommitStream> {
        let (tx, rx) = channel::<StreamEvent>();
        let stopped = std::sync::Arc::new(AtomicBool::new(false));
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let tsr = self.repo.clone();
        let stopped_for_thread = std::sync::Arc::clone(&stopped);
        let cancel_for_thread = std::sync::Arc::clone(&cancel);
        thread::Builder::new()
            .name("git-engine-reader".into())
            .spawn(move || {
                run_stream(&tsr, query, &tx, &cancel_for_thread);
                stopped_for_thread.store(true, Ordering::Release);
            })
            .map_err(|err| {
                EngineError::wrap(EngineErrorKind::WalkStart, "spawn reader thread", err)
            })?;
        Ok(CommitStream::new(rx, stopped, cancel))
    }

    fn commit_details(&self, oid: Oid) -> EngineResult<CommitDetails> {
        let repo = self.tl();
        let id = oid.to_gix();
        let commit = repo
            .find_commit(id)
            .map_err(|err| EngineError::wrap(EngineErrorKind::ObjectMissing, "find commit", err))?;
        let message = commit
            .message()
            .map_err(|err| EngineError::wrap(EngineErrorKind::ObjectRead, "read message", err))?;
        let author = commit
            .author()
            .map(|sig| signature_from(&sig))
            .map_err(|err| EngineError::wrap(EngineErrorKind::ObjectRead, "read author", err))?;
        let committer = commit
            .committer()
            .map(|sig| signature_from(&sig))
            .map_err(|err| EngineError::wrap(EngineErrorKind::ObjectRead, "read committer", err))?;
        let tree = commit
            .tree_id()
            .map_err(|err| EngineError::wrap(EngineErrorKind::ObjectRead, "read tree id", err))?
            .detach();
        let parents = commit
            .parent_ids()
            .map(|p| Oid::from_gix(p.detach()))
            .collect::<EngineResult<Vec<_>>>()?;
        let tree_entries = Self::list_tree_inner(&repo, tree)?;
        Ok(CommitDetails {
            oid,
            tree: Oid::from_gix(tree)?,
            parents,
            author,
            committer,
            subject: String::from_utf8_lossy(message.summary().as_bytes()).into_owned(),
            body: message
                .body
                .map(|body| String::from_utf8_lossy(body.as_bytes()).into_owned()),
            tree_entries,
        })
    }

    fn list_tree(&self, tree_or_commit: Oid) -> EngineResult<Vec<TreeEntry>> {
        let repo = self.tl();
        Self::list_tree_inner(&repo, tree_or_commit.to_gix())
    }

    fn read_blob(&self, oid: Oid, opts: BlobOptions) -> EngineResult<BlobData> {
        // 池路径优先（issue #11）；语义错误（missing/非 blob）原样透出，
        // 基础设施故障（git 不在 PATH、超时、进程死亡）回退 gix 直读。
        match Self::read_blob_via_pool(self.cat_file(), oid, opts) {
            Ok(blob) => return Ok(blob),
            Err(err)
                if matches!(
                    err.kind,
                    EngineErrorKind::ObjectMissing | EngineErrorKind::InvalidInput
                ) =>
            {
                return Err(err);
            }
            Err(_) => {}
        }
        let repo = self.tl();
        Self::read_blob_inner(&repo, oid.to_gix(), opts)
    }

    fn read_blob_by_path(
        &self,
        tree_or_commit: Oid,
        path: &str,
        opts: BlobOptions,
    ) -> EngineResult<Option<BlobData>> {
        let repo = self.tl();
        let comps = validate_tree_path(path)?;
        // 池路径优先（issue #11）：`<oid>:<path>` 一次请求直达 blob，免去
        // gix 逐层树遍历。路径含 CR/LF 会破坏行协议，此类路径直接走 gix。
        if !path.contains(['\n', '\r']) {
            let request = format!("{tree_or_commit}:{path}");
            let pool = self.cat_file();
            match pool.check(&request) {
                Ok(meta) if meta.kind != CatFileType::Blob => return Ok(None),
                Ok(meta) if meta.size > opts.max_bytes as u64 => {
                    return Ok(Some(blob_from_parts(meta.oid, meta.size, Vec::new(), true)));
                }
                Ok(meta) => {
                    if let Ok(obj) = pool.read(&request) {
                        return Ok(Some(blob_from_parts(meta.oid, meta.size, obj.data, false)));
                    }
                    // read 阶段基础设施故障 → 落到下方 gix 回退。
                }
                // 路径无 blob（目录树解析失败 / gitlink / 不存在）→ None，
                // 与 gix 路径的 None 语义一致。
                Err(err) if err.kind == EngineErrorKind::ObjectMissing => return Ok(None),
                Err(_) => {}
            }
        }
        let tree_id = Self::resolve_tree_id(&repo, tree_or_commit.to_gix())?;
        let tree = repo
            .find_tree(tree_id)
            .map_err(|err| EngineError::wrap(EngineErrorKind::ObjectRead, "find tree", err))?;
        let rel: PathBuf = comps.iter().fold(PathBuf::new(), |p, c| p.join(c));
        match tree
            .lookup_entry_by_path(&rel)
            .map_err(|err| EngineError::wrap(EngineErrorKind::ObjectRead, "lookup path", err))?
        {
            // 目录 / 缺失 → None；子模块条目对象不是 blob → read_blob_inner 报
            // InvalidInput（在 match 内转为 None：该路径确实没有 blob）。
            None => Ok(None),
            Some(entry) => {
                let id = entry.object_id();
                match Self::read_blob_inner(&repo, id, opts) {
                    Ok(blob) => Ok(Some(blob)),
                    Err(err) if err.kind == EngineErrorKind::InvalidInput => Ok(None),
                    Err(err) => Err(err),
                }
            }
        }
    }

    fn max_generation(&self) -> EngineResult<Option<u32>> {
        let repo = self.tl();
        Ok(repo
            .commit_graph_if_enabled()
            .unwrap_or(None)
            .filter(|graph| graph.generation_numbers_available())
            .and_then(|graph| graph.iter_commits().map(|commit| commit.generation()).max()))
    }

    fn status_with(&self, backend: StatusImpl) -> EngineResult<Vec<StatusEntry>> {
        self.last_status_backend.store(
            match backend {
                StatusImpl::Gix => 1,
                StatusImpl::GitCli => 2,
            },
            Ordering::Relaxed,
        );
        match backend {
            // 进程内 gix status 平台：HEAD 树 vs index 与 index vs worktree。
            StatusImpl::Gix => crate::status::status_via_gix(&self.repo),
            // 系统 git CLI porcelain v2（复用 cat-file 的真 git 直连解析）。
            StatusImpl::GitCli => crate::status::status_via_cli(&self.origin_path),
        }
    }
}

fn kind_rank(kind: RefKind) -> u8 {
    match kind {
        RefKind::LocalBranch => 0,
        RefKind::RemoteBranch => 1,
        RefKind::Tag => 2,
    }
}

// ---------------------------------------------------------------------------
// 流式读取（后台线程）
// ---------------------------------------------------------------------------

fn run_stream(
    tsr: &gix::ThreadSafeRepository,
    query: CommitQuery,
    tx: &Sender<StreamEvent>,
    cancel: &AtomicBool,
) {
    if let Err(err) = try_run_stream(tsr, query, tx, cancel) {
        let _ = tx.send(StreamEvent::Error(err));
    }
}

fn try_run_stream(
    tsr: &gix::ThreadSafeRepository,
    query: CommitQuery,
    tx: &Sender<StreamEvent>,
    cancel: &AtomicBool,
) -> EngineResult<()> {
    let started = Instant::now();
    let mut repo = gix::Repository::from(tsr);
    repo.object_cache_size_if_unset(OBJECT_CACHE_BYTES);

    let tips = resolve_tips(&repo, &query)?;
    let chunk = query.chunk_size.max(1);

    // commit-graph / generation cutoff：有图且 generation 可用才启用；否则
    // 退化为不截断（Done.cutoff_applied=false 如实透出）。
    let graph = repo.commit_graph_if_enabled().unwrap_or(None);
    let min_generation = query.min_generation.unwrap_or(0);
    let cutoff_applied = min_generation >= 1
        && graph
            .as_ref()
            .is_some_and(|g| g.generation_numbers_available());

    if tips.is_empty() {
        tx.send(StreamEvent::Done {
            total: 0,
            elapsed_ms: started.elapsed().as_millis(),
            cutoff_applied: false,
        })
        .map_err(|_| cancelled_send())?;
        return Ok(());
    }

    let (mut decorations, head_id) = build_decorations(&repo)?;

    let sorting = match query.since {
        Some(since) => Sorting::ByCommitTimeCutoff {
            order: CommitTimeOrder::NewestFirst,
            seconds: since,
        },
        None => Sorting::ByCommitTime(CommitTimeOrder::NewestFirst),
    };
    let platform = repo.rev_walk(tips).sorting(sorting);
    // 谓词在提交入队时调用：返回 false 连同其祖先整枝剪除（generation 沿
    // 父方向严格递减，低 generation 子图不可能再产出行）。图里查不到的
    // 提交（图落后于 HEAD 的新提交）按包含处理，保守不丢数据。
    let selected = if cutoff_applied {
        let graph_ref = graph.as_ref().expect("cutoff applied implies graph");
        platform.selected(move |id| {
            graph_ref
                .commit_by_id(id)
                .is_none_or(|commit| commit.generation() >= min_generation)
        })
    } else {
        platform.selected(|_| true)
    };
    let walk = selected
        .map_err(|err| EngineError::wrap(EngineErrorKind::WalkStart, "start revision walk", err))?;

    let mut sent = 0usize;
    let mut batch: Vec<CommitRow> = Vec::with_capacity(chunk);
    for info in walk {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::new(
                EngineErrorKind::Cancelled,
                "stream cancelled",
                "reader stopped by request",
            ));
        }
        if sent >= query.max_count {
            break;
        }
        let info =
            info.map_err(|err| EngineError::wrap(EngineErrorKind::WalkRead, "walk commit", err))?;
        // 元数据（author/subject）需要整个对象；parents/时间在 ByCommitTime
        // 排序下已由 walk 取过（有 commit-graph 时直接命中图，不重复解压）。
        let commit = info.object().map_err(|err| {
            EngineError::wrap(EngineErrorKind::WalkRead, "load commit object", err)
        })?;
        let subject = String::from_utf8_lossy(
            commit
                .message()
                .map_err(|err| EngineError::wrap(EngineErrorKind::WalkRead, "read message", err))?
                .summary()
                .as_bytes(),
        )
        .into_owned();
        let author = commit
            .author()
            .map_err(|err| EngineError::wrap(EngineErrorKind::WalkRead, "read author", err))?
            .name
            .to_str_lossy()
            .into_owned();

        let mut refs = decorations.remove(&info.id).unwrap_or_default();
        if Some(info.id) == head_id && refs.is_empty() {
            // 分离 HEAD：给行内一个可跳转的标记。
            refs.push(RefDecoration {
                name: "HEAD".into(),
                kind: RefKind::LocalBranch,
                is_head: true,
            });
        }
        let row = CommitRow {
            oid: Oid::from_gix(info.id)?,
            parents: info
                .parent_ids
                .iter()
                .map(|p| Oid::from_gix(*p))
                .collect::<EngineResult<Vec<_>>>()?,
            author,
            commit_time: info.commit_time.unwrap_or_default(),
            subject,
            refs,
            generation: info.generation,
        };
        batch.push(row);
        sent += 1;
        if batch.len() >= chunk {
            let rows = std::mem::take(&mut batch);
            tx.send(StreamEvent::Batch {
                start_index: sent - rows.len(),
                rows,
            })
            .map_err(|_| cancelled_send())?;
            batch = Vec::with_capacity(chunk);
        }
    }
    if !batch.is_empty() {
        tx.send(StreamEvent::Batch {
            start_index: sent - batch.len(),
            rows: batch,
        })
        .map_err(|_| cancelled_send())?;
    }
    tx.send(StreamEvent::Done {
        total: sent,
        elapsed_ms: started.elapsed().as_millis(),
        cutoff_applied,
    })
    .map_err(|_| cancelled_send())?;
    Ok(())
}
