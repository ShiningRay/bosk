//! 查询模型与 `git log` argv 规划。
//!
//! 所有查询条件都变成独立 argv 元素（`--author=<v>` / `--grep=<v>` /
//! `-S<v>` / `-G<v>` / `--` 后的路径），经 `Command::args` 直接传给 git，
//! 绝不经过 shell 拼接。

use crate::error::{SearchError, SearchErrorKind};

/// 默认返回上限（`--max-count` = limit + 1，多取一条用于判定截断）。
pub const DEFAULT_LIMIT: usize = 500;

/// 固定记录格式：OID、作者名、作者邮箱、作者日期（严格 ISO 8601）、标题。
///
/// 字段以 ASCII unit separator（0x1f）分隔；配合 `git log -z`，每条记录以
/// NUL 结尾，因此标题/作者中的换行、空格、引号不会破坏解析。
pub const RECORD_FORMAT: &str = "%H%x1f%an%x1f%ae%x1f%aI%x1f%s";

/// Pickaxe 内容搜索模式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pickaxe {
    /// `-S<string>`：匹配“该字符串出现次数发生变化”的提交（字面量，非正则）。
    S(String),
    /// `-G<regex>`：匹配 diff 中新增/删除行命中正则的提交。
    G(String),
}

impl Pickaxe {
    /// 传给 git 的单个 argv 元素（`-S<string>` 或 `-G<regex>`）。
    pub fn git_arg(&self) -> String {
        match self {
            Pickaxe::S(pattern) => format!("-S{pattern}"),
            Pickaxe::G(pattern) => format!("-G{pattern}"),
        }
    }

    /// 模式文本（校验/展示用）。
    pub fn pattern(&self) -> &str {
        match self {
            Pickaxe::S(pattern) | Pickaxe::G(pattern) => pattern,
        }
    }
}

/// 历史搜索查询。
///
/// 至少需要一个过滤条件（`author` / `message` / `pickaxe` / `paths`）；
/// 无条件全量遍历会被 `InvalidQuery` 拒绝。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    /// 作者过滤 → `--author=<pattern>`（匹配作者名/邮箱）。
    pub author: Option<String>,
    /// 路径过滤 → `-- <paths...>`（可多个；每个元素独立 argv）。
    pub paths: Vec<String>,
    /// 提交消息过滤 → `--grep=<pattern>`（只匹配标题/正文）。
    pub message: Option<String>,
    /// 内容 pickaxe → `-S<string>` 或 `-G<regex>`。
    pub pickaxe: Option<Pickaxe>,
    /// `true`：`author` / `message` 按扩展正则（`--extended-regexp`）匹配；
    /// `false`：按字面量（`--fixed-strings`）匹配。`-S` 始终字面量；`-G`
    /// 始终是 git 正则（不受 `--fixed-strings` 影响）。
    pub regex: bool,
    /// `true`：追加 `--all` 搜索所有引用（默认只搜当前 HEAD 可达历史）。
    pub all_refs: bool,
    /// 最大返回条数（默认 [`DEFAULT_LIMIT`]；必须 ≥ 1）。
    pub limit: usize,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            author: None,
            paths: Vec::new(),
            message: None,
            pickaxe: None,
            regex: false,
            all_refs: false,
            limit: DEFAULT_LIMIT,
        }
    }
}

impl SearchQuery {
    /// 空查询（默认 limit = [`DEFAULT_LIMIT`]、字面量匹配、仅当前 HEAD）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置作者过滤。
    pub fn author(mut self, author: impl Into<String>) -> Self {
        self.author = Some(author.into());
        self
    }

    /// 追加一个路径过滤。
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.paths.push(path.into());
        self
    }

    /// 追加多个路径过滤。
    pub fn paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.paths.extend(paths.into_iter().map(Into::into));
        self
    }

    /// 设置提交消息过滤。
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// 设置 pickaxe 模式。
    pub fn pickaxe(mut self, pickaxe: Pickaxe) -> Self {
        self.pickaxe = Some(pickaxe);
        self
    }

    /// 设置 `-S<string>` pickaxe。
    pub fn pickaxe_s(mut self, pattern: impl Into<String>) -> Self {
        self.pickaxe = Some(Pickaxe::S(pattern.into()));
        self
    }

    /// 设置 `-G<regex>` pickaxe。
    pub fn pickaxe_g(mut self, pattern: impl Into<String>) -> Self {
        self.pickaxe = Some(Pickaxe::G(pattern.into()));
        self
    }

    /// 是否按正则解释 `author` / `message`。
    pub fn regex(mut self, regex: bool) -> Self {
        self.regex = regex;
        self
    }

    /// 是否追加 `--all`。
    pub fn all_refs(mut self, all_refs: bool) -> Self {
        self.all_refs = all_refs;
        self
    }

    /// 设置返回上限。
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// 校验查询（spawn 前；不访问文件系统）。
    pub fn validate(&self) -> Result<(), SearchError> {
        if self.limit == 0 {
            return Err(invalid_query("limit", "limit must be at least 1"));
        }
        if self.limit == usize::MAX {
            return Err(invalid_query(
                "limit",
                "limit is too large (must leave room for truncation probe)",
            ));
        }
        if self.author.is_none()
            && self.message.is_none()
            && self.pickaxe.is_none()
            && self.paths.is_empty()
        {
            return Err(invalid_query(
                "query",
                "at least one filter is required (author, message, pickaxe, or path)",
            ));
        }
        if let Some(author) = &self.author {
            validate_pattern("author", author)?;
        }
        if let Some(message) = &self.message {
            validate_pattern("message", message)?;
        }
        if let Some(pickaxe) = &self.pickaxe {
            validate_pattern("pickaxe", pickaxe.pattern())?;
        }
        for path in &self.paths {
            validate_pattern("path", path)?;
        }
        Ok(())
    }
}

/// 规划传给 `git -C <repo>` 的参数（不含 `git -C <repo>` 本身）。
///
/// 顺序固定：`log`、`--format=`、`-z`、`--date-order`、`--max-count=`、
/// `--all?`、`--author=?`、`--grep=?`、`--extended-regexp`/`--fixed-strings`、
/// pickaxe、`--` 与路径。
pub fn search_argv(query: &SearchQuery) -> Result<Vec<String>, SearchError> {
    query.validate()?;
    // 多取一条用于判断是否还有更多结果（truncated）。
    let max_count = query.limit + 1;
    let mut argv = Vec::with_capacity(10 + query.paths.len());
    argv.push("log".to_owned());
    argv.push(format!("--format={RECORD_FORMAT}"));
    argv.push("-z".to_owned());
    argv.push("--date-order".to_owned());
    argv.push(format!("--max-count={max_count}"));
    if query.all_refs {
        argv.push("--all".to_owned());
    }
    if let Some(author) = &query.author {
        argv.push(format!("--author={author}"));
    }
    if let Some(message) = &query.message {
        argv.push(format!("--grep={message}"));
    }
    // --fixed-strings / --extended-regexp 只约束 --grep 与 --author。
    // 实测 git 的 -G 始终按正则处理，不受 --fixed-strings 影响；-S 始终字面量。
    if query.author.is_some() || query.message.is_some() {
        argv.push(if query.regex {
            "--extended-regexp".to_owned()
        } else {
            "--fixed-strings".to_owned()
        });
    }
    if let Some(pickaxe) = &query.pickaxe {
        argv.push(pickaxe.git_arg());
    }
    if !query.paths.is_empty() {
        argv.push("--".to_owned());
        argv.extend(query.paths.iter().cloned());
    }
    Ok(argv)
}

fn validate_pattern(context: &'static str, value: &str) -> Result<(), SearchError> {
    if value.is_empty() {
        return Err(invalid_query(context, "value must not be empty"));
    }
    if value.as_bytes().contains(&0) {
        return Err(invalid_query(context, "value must not contain NUL"));
    }
    Ok(())
}

pub(crate) fn invalid_query(context: &'static str, message: impl Into<String>) -> SearchError {
    SearchError::new(SearchErrorKind::InvalidQuery, context, message)
}
