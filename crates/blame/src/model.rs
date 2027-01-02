//! blame 输出数据模型。

use std::collections::HashMap;

/// 被 blame 的单个最终行及其归属。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameLine {
    /// 文件中的最终行号（1-based，`-L` 时仍为文件绝对行号）。
    pub final_line: u32,
    /// 引入该行的提交完整 OID；工作区未提交行为全零 OID。
    pub oid: String,
    /// 作者名。
    pub author: String,
    /// 作者邮箱（已去掉 porcelain 的 `<...>` 包裹；缺失时 `None`）。
    pub author_mail: Option<String>,
    /// 作者时间（Unix 秒，UTC 时间戳，对应 porcelain `author-time`）。
    pub author_time: i64,
    /// 提交标题（porcelain `summary`）。
    pub summary: String,
    /// 该行在原提交文件中的行号（1-based）。
    pub orig_line: u32,
    /// 行内容（去掉 porcelain 的 `\t` 前缀与行尾 LF；CRLF 的 `\r` 保留，
    /// 与 `diff-core` 的 `PatchLine::content` 口径一致；非法 UTF-8 以替换字符解码）。
    pub content: String,
}

/// 某行在历史中的前驱提交（porcelain `previous`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviousCommit {
    /// 前驱提交 OID。
    pub oid: String,
    /// 前驱文件名（可含空格；缺失时 `None`）。
    pub filename: Option<String>,
}

/// 每个提交的元数据（`BlameResult.commits` 以 OID 为键去重）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameCommit {
    /// 提交完整 OID（工作区未提交行为全零）。
    pub oid: String,
    /// 作者名。
    pub author: String,
    /// 作者邮箱（去掉 `<...>`；缺失时 `None`）。
    pub author_mail: Option<String>,
    /// 作者时间（Unix 秒）。
    pub author_time: i64,
    /// 作者时区（如 `+0800`）。
    pub author_tz: Option<String>,
    /// 提交者名。
    pub committer: Option<String>,
    /// 提交者邮箱（去掉 `<...>`）。
    pub committer_mail: Option<String>,
    /// 提交者时间（Unix 秒）。
    pub committer_time: Option<i64>,
    /// 提交者时区。
    pub committer_tz: Option<String>,
    /// 提交标题。
    pub summary: String,
    /// 该提交中的文件名（porcelain `filename`；rename 时可为旧路径）。
    pub filename: Option<String>,
    /// 是否为边界提交（porcelain `boundary`，通常是根提交）。
    pub boundary: bool,
    /// 前驱提交信息（porcelain `previous`）。
    pub previous: Option<PreviousCommit>,
}

/// 一次 blame 的完整结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlameResult {
    /// 按最终行号升序排列的逐行归属。
    pub lines: Vec<BlameLine>,
    /// 每行归属提交的元数据，按 OID 去重。
    pub commits: HashMap<String, BlameCommit>,
}

impl BlameResult {
    /// 返回行数。
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// 是否没有任何行（空文件）。
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// 按 OID 查询提交元数据。
    pub fn commit(&self, oid: &str) -> Option<&BlameCommit> {
        self.commits.get(oid)
    }
}
