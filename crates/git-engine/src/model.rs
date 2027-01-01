//! 引擎公开数据模型：全部自有类型，不暴露 gix（issue #10「UI 不直接接触
//! gix 类型」）。Oid 为 40 位 SHA-1；sha256 仓库在 `open` 时即拒绝
//!（gix 未启用 sha256 feature 时 discover 失败 → RepoOpen；若上游可
//! discover 则 object_hash 检查兜底 → Unsupported）。

use std::fmt;
use std::path::PathBuf;

use crate::error::{EngineError, EngineErrorKind, EngineResult};

/// 默认读取条数（docs/plan.md §7 Phase 1：bounded，默认 10,000 可配）。
pub const DEFAULT_MAX_COUNT: usize = 10_000;
/// 每批推给 UI 的提交数：约 16ms 一批（§6.3 chunk 纪律）。
pub const CHUNK_SIZE: usize = 500;
/// blob 单次读取默认上限：16 MiB（diff 输入边界保护）。
pub const DEFAULT_BLOB_MAX_BYTES: usize = 16 * 1024 * 1024;
/// 二进制嗅探窗口：与 git 一致取首 8 KiB。
pub(crate) const BINARY_PROBE_BYTES: usize = 8192;

// ---------------------------------------------------------------------------
// Oid
// ---------------------------------------------------------------------------

/// 40 位 SHA-1 提交/对象 id（自有类型，Display 输出小写 hex）。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Oid([u8; 20]);

impl Oid {
    /// 从 20 字节原始值构造；长度不符报 [`EngineErrorKind::InvalidInput`]。
    pub fn from_bytes(bytes: &[u8]) -> EngineResult<Self> {
        let raw: [u8; 20] = bytes.try_into().map_err(|_| {
            EngineError::new(
                EngineErrorKind::InvalidInput,
                "parse oid",
                format!("expected 20-byte sha1, got {} bytes", bytes.len()),
            )
        })?;
        Ok(Self(raw))
    }

    /// 从 40 位 hex 字符串构造（大小写均可）。
    pub fn from_hex(hex: &str) -> EngineResult<Self> {
        let bytes = hex.as_bytes();
        if bytes.len() != 40 || !bytes.iter().all(u8::is_ascii_hexdigit) {
            return Err(EngineError::new(
                EngineErrorKind::InvalidInput,
                "parse oid",
                format!("expected 40 hex chars, got {hex:?}"),
            ));
        }
        let mut raw = [0u8; 20];
        for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
            let hi = (pair[0] as char).to_digit(16).unwrap_or(0) as u8;
            let lo = (pair[1] as char).to_digit(16).unwrap_or(0) as u8;
            raw[i] = (hi << 4) | lo;
        }
        Ok(Self(raw))
    }

    /// 20 字节原始值。
    pub fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }

    /// 该 oid 的 hex 是否以 `prefix` 开头（hash 前缀跳转用）；`prefix`
    /// 含非 hex 字符时返回 false。
    pub fn starts_with_hex(&self, prefix: &str) -> bool {
        let b = prefix.as_bytes();
        if b.is_empty() || b.len() > 40 {
            return false;
        }
        for (i, &c) in b.iter().enumerate() {
            let nib = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return false,
            };
            let byte = self.0[i / 2];
            let half = if i % 2 == 0 { byte >> 4 } else { byte & 0x0f };
            if half != nib {
                return false;
            }
        }
        true
    }

    /// 前 `len`（≤40）位 hex 字符串。
    pub fn hex_prefix(&self, len: usize) -> String {
        let full = self.to_string();
        full[..len.min(40)].to_string()
    }

    pub(crate) fn to_gix(self) -> gix::hash::ObjectId {
        gix::hash::ObjectId::Sha1(self.0)
    }

    pub(crate) fn from_gix(id: gix::hash::ObjectId) -> EngineResult<Self> {
        if id.kind() == gix::hash::Kind::Sha1 {
            let mut raw = [0u8; 20];
            raw.copy_from_slice(id.as_bytes());
            Ok(Self(raw))
        } else {
            Err(EngineError::new(
                EngineErrorKind::Unsupported,
                "oid kind",
                "sha256 object ids are not supported",
            ))
        }
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Oid({self})")
    }
}

// ---------------------------------------------------------------------------
// refs / head
// ---------------------------------------------------------------------------

/// ref 装饰/条目类型（含远程分支；issue #10 要求本地分支、远程分支、标签）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    LocalBranch,
    RemoteBranch,
    Tag,
}

/// 分支/标签装饰（commit 列表行内显示与跳转入口）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefDecoration {
    /// 短名：`main`、`feat-0`、`v1.0`。
    pub name: String,
    pub kind: RefKind,
    /// 该 ref 是否是当前 HEAD 的引用分支。
    pub is_head: bool,
}

/// [`GitEngine::list_refs`](crate::GitEngine::list_refs) 的一条 ref。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefInfo {
    /// 短名：`main`、`origin/main`、`v1.0`。
    pub name: String,
    pub kind: RefKind,
    /// ref 直指的对象（annotated tag 为 tag 对象）。
    pub target: Oid,
    /// annotated tag 逐层解包到首个非 tag 对象；轻量 tag / 分支为 `None`
    ///（此时 `target` 即指向的对象）。
    pub peeled: Option<Oid>,
    /// 仅本地分支可能为 true（HEAD 符号引用指向它）。
    pub is_head: bool,
}

/// [`GitEngine::resolve_head`](crate::GitEngine::resolve_head) 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadInfo {
    /// HEAD 解出的提交；空仓库（unborn）或 HEAD 非 commit 时为 `None`。
    pub commit: Option<Oid>,
    /// HEAD 符号指向的分支短名（detached 为 `None`；unborn 也有名字）。
    pub branch: Option<String>,
    pub detached: bool,
    /// HEAD 指向的分支尚无任何提交（fresh init）。
    pub unborn: bool,
}

// ---------------------------------------------------------------------------
// repo / commit-graph
// ---------------------------------------------------------------------------

/// commit-graph 文件状态（打开仓库时快照；graph 属可选加速件，读取出错按
/// `Absent` 处理——与 git「cache 可选」语义一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitGraphInfo {
    /// 存在且可用。`generations_available` 为 false 表示图内 generation 全零
    ///（旧格式/损坏），此时 generation cutoff 退化为不截断。
    Present {
        commit_count: u32,
        generations_available: bool,
        corrected_commit_dates: bool,
    },
    /// 无 commit-graph（或 shallow / replacements 下不可用）。
    Absent,
}

/// 仓库静态信息（打开时快照）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    /// 工作目录；bare 仓库为 `None`。
    pub work_dir: Option<PathBuf>,
    pub git_dir: PathBuf,
    /// shallow clone（walk 语义受影响，UI 可据此提示）。
    pub shallow: bool,
    pub commit_graph: CommitGraphInfo,
}

// ---------------------------------------------------------------------------
// commit 行 / 详情
// ---------------------------------------------------------------------------

/// 签名（作者/提交者共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    pub name: String,
    pub email: String,
    /// committer/author 时间（unix 秒）。
    pub time_unix: i64,
    /// 时区偏移（分钟，含符号）。
    pub tz_offset_minutes: i32,
}

/// 一行提交（列表行 + 泳道布局的输入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRow {
    pub oid: Oid,
    /// 父提交（git 第一父在前顺序）。
    pub parents: Vec<Oid>,
    pub author: String,
    /// committer 时间（unix 秒；walk 排序键）。
    pub commit_time: i64,
    /// message 首行（summary）。
    pub subject: String,
    pub refs: Vec<RefDecoration>,
    /// commit-graph generation 数（无图时为 `None`；generation cutoff 的依据）。
    pub generation: Option<u32>,
}

/// 树条目类型（git 规范化 mode 的离散化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Tree,
    Blob,
    Executable,
    Link,
    /// 子模块 gitlink。
    Commit,
}

/// 树条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub name: String,
    pub oid: Oid,
    /// git 原始 mode（如 0o100644）。
    pub mode: u32,
    pub kind: EntryKind,
}

/// [`GitEngine::commit_details`](crate::GitEngine::commit_details) 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitDetails {
    pub oid: Oid,
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub author: Signature,
    pub committer: Signature,
    pub subject: String,
    /// 首个空行之后的正文（无正文为 `None`）。
    pub body: Option<String>,
    /// 根树的单层条目（非递归）。
    pub tree_entries: Vec<TreeEntry>,
}

// ---------------------------------------------------------------------------
// 查询 / blob 选项
// ---------------------------------------------------------------------------

/// 流式读取提交的查询（[`GitEngine::stream_commits`](crate::GitEngine::stream_commits)）。
///
/// 排序为提交时间新→旧（与 `git rev-list --date-order` 在提交时间单调仓库
/// 逐位一致，校验见 `verify` 模块）；生成 cutoff 语义见 `min_generation`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitQuery {
    /// 起始 tips；**空 = HEAD**（unborn HEAD → 空流）。
    pub tips: Vec<Oid>,
    /// 最多读取条数（bounded）。
    pub max_count: usize,
    /// 每批条数（≤16ms 一批）。
    pub chunk_size: usize,
    /// 提交时间早于该值（不含）即停止遍历（gix ByCommitTimeCutoff：队列头
    /// 早于 cutoff 时提前收尾，避免遍历全历史）。
    pub since: Option<i64>,
    /// 最小 generation 截断：仅遍历 generation ≥ N 的提交（generation 沿父
    /// 方向严格递减，故可安全剪除整个子图）。**依赖 commit-graph**：仓库无图
    /// 或图内 generation 不可用时退化为不截断（`Done.cutoff_applied == false`
    /// 透出真实行为）。
    pub min_generation: Option<u32>,
}

impl Default for CommitQuery {
    fn default() -> Self {
        Self {
            tips: Vec::new(),
            max_count: DEFAULT_MAX_COUNT,
            chunk_size: CHUNK_SIZE,
            since: None,
            min_generation: None,
        }
    }
}

/// blob 读取选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobOptions {
    /// 单次读取的最大字节数；超过则**不解压对象**（防把大 blob 整体读进
    /// 内存），返回 `truncated: true` + `total_size`。0 表示只查大小不读内容。
    pub max_bytes: usize,
}

impl Default for BlobOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_BLOB_MAX_BYTES,
        }
    }
}

/// blob 内容（Diff 输入边界）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobData {
    pub oid: Oid,
    /// 对象总字节数（header 读出；截断时也有值）。
    pub total_size: u64,
    /// 实际读到的字节；截断时为空（见 [`BlobOptions::max_bytes`]）。
    pub data: Vec<u8>,
    pub truncated: bool,
    /// 首 8 KiB 含 NUL（git 二进制启发式）。截断未读内容时恒为 true。
    pub binary: bool,
    /// 非 binary 时的 lossy UTF-8 解码文本；binary/截断时为 `None`。
    pub text: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oid_hex_roundtrip() {
        let hex = "0123456789abcdef0123456789abcdef01234567";
        let oid = Oid::from_hex(hex).expect("valid hex");
        assert_eq!(oid.to_string(), hex);
        assert!(oid.starts_with_hex("012345"));
        assert!(oid.starts_with_hex("0123456789abcdef0123456789abcdef01234567"));
        assert!(!oid.starts_with_hex("012346"));
        assert!(!oid.starts_with_hex(""));
        assert!(!oid.starts_with_hex("zz"));
        assert!(!oid.starts_with_hex("0123456789abcdef0123456789abcdef012345678"));
    }

    #[test]
    fn oid_hex_case_insensitive_and_errors() {
        let oid = Oid::from_hex("0123456789ABCDEF0123456789ABCDEF01234567").expect("uppercase");
        assert_eq!(oid.to_string(), "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(oid.hex_prefix(7), "0123456");
        let err = Oid::from_hex("1234").unwrap_err();
        assert_eq!(err.kind, EngineErrorKind::InvalidInput);
        let err = Oid::from_bytes(&[0u8; 19]).unwrap_err();
        assert_eq!(err.kind, EngineErrorKind::InvalidInput);
    }
}
