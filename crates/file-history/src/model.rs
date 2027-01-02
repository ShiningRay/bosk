//! 文件历史输出数据模型。

/// 单次提交对目标文件的变更类型（对应 `git log --name-status` 的状态字母）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileChangeStatus {
    /// 新增文件（`A`）。
    Added,
    /// 修改文件内容或模式（`M`）。
    Modified,
    /// 删除文件（`D`）。
    Deleted,
    /// 重命名（`R`，可带相似度分数，如 `R100`）。
    Renamed,
    /// 复制（`C`，`--follow` 下 git 会检测复制来源）。
    Copied,
    /// 文件类型变更（`T`，如普通文件 ↔ 符号链接）。
    TypeChanged,
    /// 未合并冲突（`U`）。
    Unmerged,
    /// 未知或 git 未输出文件状态（`X` 或未识别的状态字母）。
    Unknown,
}

impl FileChangeStatus {
    /// 由 `--name-status` 状态字母构造。
    pub fn from_code(code: char) -> Self {
        match code {
            'A' => Self::Added,
            'M' => Self::Modified,
            'D' => Self::Deleted,
            'R' => Self::Renamed,
            'C' => Self::Copied,
            'T' => Self::TypeChanged,
            'U' => Self::Unmerged,
            _ => Self::Unknown,
        }
    }

    /// 规范状态字母（`Unknown` 返回 `X`）。
    pub fn code(self) -> char {
        match self {
            Self::Added => 'A',
            Self::Modified => 'M',
            Self::Deleted => 'D',
            Self::Renamed => 'R',
            Self::Copied => 'C',
            Self::TypeChanged => 'T',
            Self::Unmerged => 'U',
            Self::Unknown => 'X',
        }
    }

    /// 是否为改名/复制（携带来源路径 `old_path`）。
    pub fn has_source_path(self) -> bool {
        matches!(self, Self::Renamed | Self::Copied)
    }
}

/// 目标文件历史上的一条提交记录。
///
/// 字段语义：
/// - `oid` / `author` / `author_time` / `subject` 来自 `git log --format`（`%H` /
///   `%an` / `%at` / `%s`）；`committer_time` 来自 `%ct`（Unix 秒，UTC）。
/// - `status` 是 git 报告的该提交对目标文件的变更类型。
/// - `old_path`：`Renamed` / `Copied` 的来源路径；`Deleted` 的被删路径；其余为 `None`。
/// - `new_path`：`Added` / `Modified` / `TypeChanged` / `Unmerged` / `Renamed` /
///   `Copied` / 未识别状态的提交后路径；`Deleted` 为 `None`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCommit {
    /// 提交完整 OID（40 位 SHA-1 或 64 位 SHA-256 十六进制）。
    pub oid: String,
    /// 作者名（`%an`）。
    pub author: String,
    /// 作者时间（Unix 秒，UTC；`%at`）。
    pub author_time: i64,
    /// 提交者时间（Unix 秒，UTC；`%ct`；缺失时 `None`）。
    pub committer_time: Option<i64>,
    /// 提交标题（`%s`，首行）。
    pub subject: String,
    /// 该提交对目标文件的变更类型。
    pub status: FileChangeStatus,
    /// 变更前路径（改名/复制来源或被删路径）。
    pub old_path: Option<String>,
    /// 变更后路径。
    pub new_path: Option<String>,
}

/// 一次文件历史查询的结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileHistoryResult {
    /// 按 git log 顺序（默认新→旧）排列的提交列表，最多 `options.limit` 条。
    pub commits: Vec<FileCommit>,
    /// 是否因 `options.limit` 截断（历史中还有更多提交）。
    pub truncated: bool,
}

impl FileHistoryResult {
    /// 返回提交条数。
    pub fn len(&self) -> usize {
        self.commits.len()
    }

    /// 是否没有任何提交（正常结果不会为空，空历史以 `PathNotFound` 错误返回）。
    pub fn is_empty(&self) -> bool {
        self.commits.is_empty()
    }
}
