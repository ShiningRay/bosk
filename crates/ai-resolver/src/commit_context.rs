//! Commit-msg 上下文提取与有界提示词构造（docs/plan.md §10.7 / issue #55）。
//!
//! 核心规则：**上下文必须等于这次提交将写入的内容**，按提交路径分三支：
//! - [`CommitMode::Normal`]：`git diff --cached`（仅暂存区）；
//! - [`CommitMode::Amend`]：`git diff --cached HEAD~1` + 原提交信息；
//!   root commit 无 `HEAD~1` 时与空树对比，merge commit 使用 `HEAD^1`；
//! - [`CommitMode::All`]：`git commit -a` 等价路径 `git diff HEAD`。
//!
//! 工作区未暂存的修改只会在 `CommitMode::All` 中出现；普通提交与 amend 绝不
//! 把它们放入上下文。未跟踪文件只列文件名（`status --porcelain`），并提示
//! 「先暂存再生成」，绝不把其内容当作 diff。
//!
//! 上下文有界：`--stat` + 逐文件 unified diff 与整条用户提示词均 ≤
//! [`CommitMessageOptions::max_context_bytes`]（默认 200KB）；超限截断并在
//! 提示词中显式声明「已截断」。排除 lockfile / 二进制 / 生成文件；附最近
//! 5–10 条提交主题做风格检测；发送前统一应用 [`Redactor`] 脱敏。

use std::path::Path;
use std::process::{Command, Stdio};

use crash_reporting::Redactor;

use crate::context::{DEFAULT_EXCLUDED_FILES, DEFAULT_MAX_REQUEST_BYTES};
use crate::error::{AiError, ExcludeReason};
use crate::provider::CompletionRequest;

/// 默认附带最近提交主题条数（范围 5–10）。
pub const DEFAULT_RECENT_COMMITS: usize = 8;
/// 最近提交主题最小条数。
pub const MIN_RECENT_COMMITS: usize = 5;
/// 最近提交主题最大条数。
pub const MAX_RECENT_COMMITS: usize = 10;

/// 提交信息生成系统提示词（要求只输出严格 JSON）。
pub const COMMIT_SYSTEM_PROMPT: &str = "\
你是 Bosk 的 Git 提交信息助手。你会收到本次提交的变更统计、有界 unified diff 上下文、仓库最近提交主题风格示例，以及（amend 时的）原提交信息。
请仅根据给出的上下文，为这次提交生成提交信息。
必须只输出一个 JSON 对象，不要输出 Markdown 代码块或额外说明，格式严格为：
{\"subject\":\"...\",\"body\":\"可选正文\",\"type\":\"feat|fix|docs|style|refactor|perf|test|build|ci|chore|other\",\"confidence\":0.0}
规则：
1. subject 必填且简洁概括本次变更；body 可选；type 必填；confidence 为 0 到 1 之间的数字；
2. 只能描述上下文与统计中真实存在的变更，不得编造未出现的内容；上下文已截断时不要臆测未展示的内容；
3. 不得编造 issue / ticket 号或链接；只有分支名或上下文中明确存在的编号可以原样引用；
4. 不要添加 Co-Authored-By 等 AI 署名 trailer；
5. 遵循仓库历史风格（是否使用 conventional commits、语言习惯、subject 长度上限）。";

const BINARY_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "bmp", "ico", "webp", "tiff", "pdf", "zip", "gz", "tar", "xz",
    "7z", "rar", "exe", "dll", "so", "dylib", "class", "jar", "woff", "woff2", "ttf", "otf", "mp3",
    "mp4", "mov", "avi", "wasm", "bin", "o", "a", "obj", "lib", "sqlite", "db",
];

const GENERATED_DIRECTORIES: &[&str] = &[
    "dist",
    "build",
    "target",
    "node_modules",
    "generated",
    "gen",
    "__generated__",
    "coverage",
];

const GENERATED_SUFFIXES: &[&str] = &[
    ".min.js",
    ".min.css",
    ".map",
    ".pb.go",
    ".generated.ts",
    ".generated.rs",
    ".generated.go",
    ".g.dart",
    ".lock",
];

const CONVENTIONAL_TYPES: &[&str] = &[
    "feat", "fix", "docs", "style", "refactor", "perf", "test", "build", "ci", "chore", "revert",
    "other",
];

/// 提交上下文模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CommitMode {
    /// 普通提交：`git diff --cached`（仅暂存区）。
    Normal,
    /// Amend：`git diff --cached HEAD~1`（root 用空树、merge 用 `HEAD^1`）+ 原消息。
    Amend,
    /// `git commit -a` 等价路径：`git diff HEAD`。
    All,
}

impl CommitMode {
    /// 展示用短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "普通提交",
            Self::Amend => "Amend",
            Self::All => "commit -a",
        }
    }

    /// 提示词中的模式说明（含精确 git 命令）。
    pub fn description(self) -> &'static str {
        match self {
            Self::Normal => "普通提交（git diff --cached，仅暂存区；未暂存内容不进入上下文）",
            Self::Amend => {
                "Amend（git diff --cached HEAD~1；root commit 对比空树，merge commit 用 HEAD^1；附原提交信息）"
            }
            Self::All => "commit -a 等价（git diff HEAD，包含已跟踪文件的暂存与未暂存修改）",
        }
    }
}

/// 提交变更统计（规则模板回退与提示词共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChangeStats {
    /// 变更文件数。
    pub files_changed: usize,
    /// 新增行数。
    pub insertions: usize,
    /// 删除行数。
    pub deletions: usize,
}

/// 被排除在上下文之外的变更文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludedCommitFile {
    /// 仓库相对路径。
    pub path: String,
    /// 排除原因（lockfile / 二进制 / 生成文件）。
    pub reason: ExcludeReason,
}

/// 仓库提交风格。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitLanguage {
    /// 历史以中文为主。
    Chinese,
    /// 历史以英文为主。
    English,
}

impl CommitLanguage {
    /// 展示用标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Chinese => "中文",
            Self::English => "英文",
        }
    }
}

/// 自动检测出的仓库提交风格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStyle {
    /// 最近提交是否以 conventional commits 为主。
    pub uses_conventional_commits: bool,
    /// 主要语言习惯。
    pub language: CommitLanguage,
    /// subject 长度上限（按仓库历史惯例判定为 50 或 72）。
    pub subject_limit: usize,
    /// 用于风格学习的最近提交主题（已脱敏、最多 10 条）。
    pub recent_subjects: Vec<String>,
}

impl Default for RepoStyle {
    fn default() -> Self {
        Self {
            uses_conventional_commits: false,
            language: CommitLanguage::English,
            subject_limit: 50,
            recent_subjects: Vec::new(),
        }
    }
}

/// Commit-msg 上下文与提示词配置。
#[derive(Debug, Clone)]
pub struct CommitMessageOptions {
    /// 上下文与用户提示词字节上限（默认 200KB）。
    pub max_context_bytes: usize,
    /// 排除的 lockfile 文件名（按文件名比较，大小写不敏感）。
    pub excluded_files: Vec<String>,
    /// 发送前应用的脱敏器。
    pub redactor: Redactor,
    /// 附带最近提交主题条数（5–10，默认 8）。
    pub recent_commits: usize,
    /// 是否允许模型输出中的 `Co-Authored-By` 等 AI 署名 trailer（默认 false）。
    pub allow_ai_trailer: bool,
    /// provider 失败时是否静默回退规则模板（默认 true）。
    pub rule_template_fallback: bool,
}

impl Default for CommitMessageOptions {
    fn default() -> Self {
        Self {
            max_context_bytes: DEFAULT_MAX_REQUEST_BYTES,
            excluded_files: DEFAULT_EXCLUDED_FILES
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            redactor: Redactor::default(),
            recent_commits: DEFAULT_RECENT_COMMITS,
            allow_ai_trailer: false,
            rule_template_fallback: true,
        }
    }
}

impl CommitMessageOptions {
    /// 默认配置（200KB、默认 lockfile 排除、默认脱敏、8 条风格示例）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置上下文 / 提示词字节上限。
    pub fn with_max_context_bytes(mut self, max_context_bytes: usize) -> Self {
        self.max_context_bytes = max_context_bytes;
        self
    }

    /// 替换排除的 lockfile 文件名列表。
    pub fn with_excluded_files<I, S>(mut self, files: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.excluded_files = files.into_iter().map(Into::into).collect();
        self
    }

    /// 替换脱敏器。
    pub fn with_redactor(mut self, redactor: Redactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// 设置最近提交主题条数（自动夹到 5–10）。
    pub fn with_recent_commits(mut self, recent_commits: usize) -> Self {
        self.recent_commits = recent_commits.clamp(MIN_RECENT_COMMITS, MAX_RECENT_COMMITS);
        self
    }

    /// 是否允许 AI 署名 trailer（默认 false）。
    pub fn with_allow_ai_trailer(mut self, allow: bool) -> Self {
        self.allow_ai_trailer = allow;
        self
    }

    /// 是否在 provider 失败时回退规则模板（默认 true）。
    pub fn with_rule_template_fallback(mut self, enabled: bool) -> Self {
        self.rule_template_fallback = enabled;
        self
    }
}

/// 已提取并按安全 / 大小规则裁剪后的提交上下文。
#[derive(Debug, Clone, PartialEq)]
pub struct CommitContext {
    /// 提交路径模式。
    pub mode: CommitMode,
    /// 生成时暂存区树哈希（`git write-tree`）。
    pub tree_hash: String,
    /// 当前分支名（detached HEAD 时为空）。
    pub branch_name: String,
    /// 实际用于 diff 的基线描述（普通提交为 `None`）。
    pub diff_base: Option<String>,
    /// 全部变更统计（含被排除文件）。
    pub stats: ChangeStats,
    /// 已包含文件的 `git diff --stat` 文本（已脱敏、已限长）。
    pub stat_text: String,
    /// 已包含文件的 unified diff（已脱敏、有界、截断时 `truncated = true`）。
    pub diff_text: String,
    /// 被排除的变更文件（lockfile / 二进制 / 生成文件）。
    pub excluded_files: Vec<ExcludedCommitFile>,
    /// 未跟踪文件名（来自 `status --porcelain`，不含内容）。
    pub untracked_files: Vec<String>,
    /// amend 时的原提交信息（已脱敏）。
    pub original_message: Option<String>,
    /// 检测出的仓库提交风格与历史示例。
    pub style: RepoStyle,
    /// 是否发生截断（提示词中显式声明「已截断」）。
    pub truncated: bool,
    /// 是否检测到并替换了敏感内容。
    pub redaction_applied: bool,
}

impl CommitContext {
    /// 按提交路径算出的 diff 是否为空（禁用条件）。
    pub fn is_empty_diff(&self) -> bool {
        self.stats.files_changed == 0
    }
}

/// 准备好的 commit-msg 请求（含统计与脱敏后的提示词）。
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedCommitRequest {
    /// 系统提示词。
    pub system_prompt: String,
    /// 用户提示词（上下文已脱敏、有界，截断处显式声明「已截断」）。
    pub user_prompt: String,
    /// 提取出的上下文。
    pub context: CommitContext,
    /// 生成时的暂存区树哈希。
    pub tree_hash: String,
    /// 用户提示词行数（用于「将发送约 N 行」）。
    pub sent_lines: usize,
    /// 用户提示词字节数。
    pub byte_len: usize,
}

impl PreparedCommitRequest {
    /// 「将发送约 N 行到 <provider>」提示文案。
    pub fn summary(&self, provider_label: &str) -> String {
        format!("将发送约 {} 行到 {}", self.sent_lines, provider_label)
    }

    /// 转为 provider 补全请求（temperature 固定 0）。
    pub fn completion_request(&self) -> CompletionRequest {
        CompletionRequest::new(self.system_prompt.clone(), self.user_prompt.clone())
    }
}

/// 检测仓库提交风格（conventional / 中文习惯 / subject 长度 50 或 72）。
pub fn detect_repo_style(recent_subjects: &[String]) -> RepoStyle {
    let subjects: Vec<String> = recent_subjects
        .iter()
        .map(|subject| subject.trim().to_string())
        .filter(|subject| !subject.is_empty())
        .collect();
    let total = subjects.len();
    if total == 0 {
        return RepoStyle::default();
    }
    let conventional_count = subjects
        .iter()
        .filter(|subject| conventional_type(subject).is_some())
        .count();
    let uses_conventional_commits = conventional_count * 2 >= total;
    let chinese_count = subjects
        .iter()
        .filter(|subject| subject.chars().any(is_cjk))
        .count();
    let language = if chinese_count * 2 >= total {
        CommitLanguage::Chinese
    } else {
        CommitLanguage::English
    };
    let long_count = subjects
        .iter()
        .filter(|subject| subject.chars().count() > 50)
        .count();
    let subject_limit = if long_count * 2 >= total { 72 } else { 50 };
    RepoStyle {
        uses_conventional_commits,
        language,
        subject_limit,
        recent_subjects: subjects.into_iter().take(MAX_RECENT_COMMITS).collect(),
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(ch, '\u{4e00}'..='\u{9fff}' | '\u{3400}'..='\u{4dbf}')
}

/// 从 subject 中解析 conventional type（若存在）。
pub fn conventional_type(subject: &str) -> Option<String> {
    let (head, _) = subject.split_once(':')?;
    let head = head.trim();
    if head.is_empty() || head.contains(char::is_whitespace) {
        return None;
    }
    let base = head.split('(').next().unwrap_or(head).trim_end_matches('!');
    if CONVENTIONAL_TYPES.contains(&base) {
        Some(base.to_string())
    } else {
        None
    }
}

struct GitOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    success: bool,
}

fn run_git_output(repo: &Path, args: &[&str]) -> Result<GitOutput, AiError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| AiError::Git(format!("无法执行 git {}：{err}", args.join(" "))))?;
    Ok(GitOutput {
        stdout: output.stdout,
        stderr: output.stderr,
        success: output.status.success(),
    })
}

fn git_text(repo: &Path, args: &[&str]) -> Result<String, AiError> {
    let output = run_git_output(repo, args)?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = crash_reporting::redact(stderr.trim());
        return Err(AiError::Git(format!(
            "git {} 失败：{}",
            args.join(" "),
            truncate_chars(&message, 300)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git_optional_text(repo: &Path, args: &[&str]) -> Result<Option<String>, AiError> {
    let output = run_git_output(repo, args)?;
    if !output.success {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn is_excluded_lockfile(path: &str, excluded: &[String]) -> bool {
    let name = file_name(path);
    excluded
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
}

fn has_binary_extension(path: &str) -> bool {
    let name = file_name(path).to_ascii_lowercase();
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    BINARY_EXTENSIONS.contains(&ext)
}

fn is_generated_file(path: &str) -> bool {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let name = file_name(&normalized);
    if GENERATED_SUFFIXES
        .iter()
        .any(|suffix| name.ends_with(suffix) || name.contains(".generated."))
    {
        return true;
    }
    let components: Vec<&str> = normalized.split('/').collect();
    components.len() > 1
        && components[..components.len() - 1]
            .iter()
            .any(|component| GENERATED_DIRECTORIES.contains(component))
}

fn classify_exclusion(
    path: &str,
    binary: bool,
    options: &CommitMessageOptions,
) -> Option<ExcludeReason> {
    if is_excluded_lockfile(path, &options.excluded_files) {
        Some(ExcludeReason::Lockfile)
    } else if binary || has_binary_extension(path) {
        Some(ExcludeReason::Binary)
    } else if is_generated_file(path) {
        Some(ExcludeReason::Generated)
    } else {
        None
    }
}

struct NumstatEntry {
    added: Option<usize>,
    deleted: Option<usize>,
    path: String,
}

fn parse_numstat_z(stdout: &[u8]) -> Vec<NumstatEntry> {
    let mut entries = Vec::new();
    for record in stdout.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let mut parts = record.splitn(3, |byte| *byte == b'\t');
        let Some(added) = parts.next() else {
            continue;
        };
        let Some(deleted) = parts.next() else {
            continue;
        };
        let Some(path) = parts.next() else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let added_text = String::from_utf8_lossy(added);
        let deleted_text = String::from_utf8_lossy(deleted);
        entries.push(NumstatEntry {
            added: added_text.trim().parse::<usize>().ok(),
            deleted: deleted_text.trim().parse::<usize>().ok(),
            path: String::from_utf8_lossy(path).into_owned(),
        });
    }
    entries
}

fn parse_untracked_z(stdout: &[u8]) -> Vec<String> {
    let mut untracked = Vec::new();
    let mut records = stdout.split(|byte| *byte == 0).peekable();
    while let Some(record) = records.next() {
        if record.len() < 4 {
            continue;
        }
        let status = &record[..2];
        let path = String::from_utf8_lossy(&record[3..]).into_owned();
        if status == b"??" {
            untracked.push(path);
        } else if matches!(status[0], b'R' | b'C') {
            // 重命名 / 复制记录的原始路径在下一个 NUL 字段。
            let _ = records.next();
        }
    }
    untracked
}

fn empty_tree_hash(repo: &Path) -> Result<String, AiError> {
    // 空树对象哈希只取决于仓库对象格式；只读查询，不写任何对象。
    let format = git_optional_text(repo, &["rev-parse", "--show-object-format"])?;
    match format.as_deref().map(str::trim) {
        Some("sha256") => {
            Ok("6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321".to_string())
        }
        // 不支持 --show-object-format 的旧 git 只可能使用 SHA-1。
        _ => Ok("4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string()),
    }
}

struct RawDiffFile {
    diff: String,
}

struct ExtractedCommit {
    mode: CommitMode,
    tree_hash: String,
    branch_name: String,
    diff_base: Option<String>,
    stats: ChangeStats,
    stat_text: String,
    diff_files: Vec<RawDiffFile>,
    excluded_files: Vec<ExcludedCommitFile>,
    untracked_files: Vec<String>,
    original_message: Option<String>,
    recent_subjects: Vec<String>,
}

fn extract_commit(
    repo: &Path,
    mode: CommitMode,
    options: &CommitMessageOptions,
) -> Result<ExtractedCommit, AiError> {
    if !repo.exists() {
        return Err(AiError::Git(format!("仓库路径不存在：{}", repo.display())));
    }
    let tree_hash = git_text(repo, &["write-tree"])?.trim().to_string();
    let has_head = git_optional_text(repo, &["rev-parse", "--verify", "--quiet", "HEAD"])?
        .is_some_and(|text| !text.trim().is_empty());

    let branch_name = git_optional_text(repo, &["branch", "--show-current"])?
        .map(|text| text.trim().to_string())
        .unwrap_or_default();

    let empty_tree = empty_tree_hash(repo)?;
    let (diff_base, leading): (Option<String>, Vec<String>) = match mode {
        CommitMode::Normal => (None, vec!["--cached".to_string()]),
        CommitMode::Amend => {
            let base = if !has_head {
                empty_tree
            } else {
                let parents = git_text(repo, &["rev-list", "--parents", "-n", "1", "HEAD"])?;
                let count = parents.split_whitespace().count();
                if count <= 1 {
                    empty_tree
                } else if count == 2 {
                    "HEAD~1".to_string()
                } else {
                    "HEAD^1".to_string()
                }
            };
            (Some(base.clone()), vec!["--cached".to_string(), base])
        }
        CommitMode::All => {
            if has_head {
                (Some("HEAD".to_string()), vec!["HEAD".to_string()])
            } else {
                (
                    Some(empty_tree.clone()),
                    vec!["--cached".to_string(), empty_tree],
                )
            }
        }
    };

    let mut numstat_args = vec![
        "diff".to_string(),
        "--no-renames".to_string(),
        "--numstat".to_string(),
        "-z".to_string(),
    ];
    numstat_args.extend(leading.iter().cloned());
    let numstat_args_ref: Vec<&str> = numstat_args.iter().map(String::as_str).collect();
    let numstat_output = run_git_output(repo, &numstat_args_ref)?;
    if !numstat_output.success {
        return Err(AiError::Git(format!(
            "git {} 失败：{}",
            numstat_args.join(" "),
            truncate_chars(&String::from_utf8_lossy(&numstat_output.stderr), 300)
        )));
    }
    let entries = parse_numstat_z(&numstat_output.stdout);

    let mut stats = ChangeStats::default();
    let mut included_paths: Vec<String> = Vec::new();
    let mut excluded_files = Vec::new();
    for entry in &entries {
        stats.files_changed += 1;
        stats.insertions += entry.added.unwrap_or(0);
        stats.deletions += entry.deleted.unwrap_or(0);
        let binary = entry.added.is_none() || entry.deleted.is_none();
        if let Some(reason) = classify_exclusion(&entry.path, binary, options) {
            excluded_files.push(ExcludedCommitFile {
                path: entry.path.clone(),
                reason,
            });
        } else {
            included_paths.push(entry.path.clone());
        }
    }

    // --stat（仅包含进入上下文的文件）。
    let stat_text = if included_paths.is_empty() {
        String::new()
    } else {
        let mut args = vec![
            "diff".to_string(),
            "--no-renames".to_string(),
            "--stat".to_string(),
        ];
        args.extend(leading.iter().cloned());
        args.push("--".to_string());
        args.extend(included_paths.iter().cloned());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        git_text(repo, &refs)?.trim_end().to_string()
    };

    // 逐文件 unified diff（只对通过排除规则的文件执行）。
    let mut diff_files = Vec::with_capacity(included_paths.len());
    for path in &included_paths {
        let mut args = vec![
            "diff".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            "--no-color".to_string(),
            "--no-renames".to_string(),
        ];
        args.extend(leading.iter().cloned());
        args.push("--".to_string());
        args.push(path.clone());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let diff = git_text(repo, &refs)?;
        diff_files.push(RawDiffFile { diff });
    }

    // 未跟踪文件（仅文件名，不读取内容）。
    let untracked_output = run_git_output(
        repo,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    let untracked_files = if untracked_output.success {
        parse_untracked_z(&untracked_output.stdout)
    } else {
        Vec::new()
    };

    // 最近提交主题（风格学习）。
    let recent_output = git_optional_text(
        repo,
        &[
            "log",
            "-n",
            &options.recent_commits.to_string(),
            "--no-merges",
            "--format=%s",
        ],
    )?;
    let recent_subjects: Vec<String> = recent_output
        .map(|text| {
            text.lines()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect()
        })
        .unwrap_or_default();

    // Amend：原提交信息。
    let original_message = if mode == CommitMode::Amend && has_head {
        git_optional_text(repo, &["log", "-1", "--format=%B", "HEAD"])?
            .map(|text| text.trim().to_string())
    } else {
        None
    };

    Ok(ExtractedCommit {
        mode,
        tree_hash,
        branch_name,
        diff_base,
        stats,
        stat_text,
        diff_files,
        excluded_files,
        untracked_files,
        original_message,
        recent_subjects,
    })
}

fn truncation_note() -> String {
    "注意：以下 diff 上下文已截断（超出上限），未显示的部分不可臆测。\n".to_string()
}

fn bound_context(
    extracted: ExtractedCommit,
    options: &CommitMessageOptions,
) -> (CommitContext, String) {
    let redactor = &options.redactor;
    let mut redaction_applied = false;

    let redact = |text: &str, applied: &mut bool| -> String {
        let redacted = redactor.redact(text);
        if redacted != text {
            *applied = true;
        }
        redacted
    };

    let raw_stat = redact(&extracted.stat_text, &mut redaction_applied);
    // 脱敏风格示例与分支 / 原消息 / 未跟踪文件名。
    let redacted_subjects: Vec<String> = extracted
        .recent_subjects
        .iter()
        .map(|subject| redact(subject, &mut redaction_applied))
        .collect();
    let style = detect_repo_style(&redacted_subjects);
    let branch_name = redact(&extracted.branch_name, &mut redaction_applied);
    let original_message = extracted
        .original_message
        .as_deref()
        .map(|message| redact(message, &mut redaction_applied));
    let untracked_files: Vec<String> = extracted
        .untracked_files
        .iter()
        .map(|path| redact(path, &mut redaction_applied))
        .collect();
    let excluded_files: Vec<ExcludedCommitFile> = extracted
        .excluded_files
        .into_iter()
        .map(|file| ExcludedCommitFile {
            path: redact(&file.path, &mut redaction_applied),
            reason: file.reason,
        })
        .collect();

    // 逐文件 diff 先脱敏，再按预算拼接。
    let mut redacted_diffs = Vec::with_capacity(extracted.diff_files.len());
    for file in &extracted.diff_files {
        let diff = redact(&file.diff, &mut redaction_applied);
        redacted_diffs.push(RawDiffFile { diff });
    }

    let max = options.max_context_bytes.max(1);
    let mut truncated = false;

    // 预留提示词固定文本、截断声明与风格 / 元信息。为了精确控制用户提示词总字节数，
    // 这里先计算非 diff 部分的最小占用，剩余给 stat + diff。
    let fixed = format!(
        "模式：{}\n分支：{}\n暂存区树哈希：{}\n变更统计：修改 {} 个文件，新增 {} 行，删除 {} 行\n仓库风格：conventional commits: {}；语言：{}；subject 长度上限：{} 字符\n",
        extracted.mode.description(),
        branch_name,
        extracted.tree_hash,
        extracted.stats.files_changed,
        extracted.stats.insertions,
        extracted.stats.deletions,
        if style.uses_conventional_commits {
            "是"
        } else {
            "否"
        },
        style.language.label(),
        style.subject_limit,
    );
    let suffix = "\n请只输出 JSON 对象：{\"subject\":\"...\",\"body\":\"...\",\"type\":\"...\",\"confidence\":0.5}。\n";

    // 原提交信息 / 未跟踪清单 / 排除清单在极端情况下也可能很大：逐段限长并标记截断。
    let mut original_message = original_message;
    if let Some(message) = original_message.as_mut() {
        let cap = (max / 8).max(256);
        let (bounded, cut) = truncate_utf8_bytes(message, cap);
        if cut {
            *message = format!("{bounded}\n…（原提交信息已截断）");
            truncated = true;
        }
    }
    let mut untracked_files = untracked_files;
    {
        let mut kept = Vec::new();
        let mut used = 0usize;
        let cap = (max / 8).max(256);
        for path in untracked_files {
            let line_len = path.len() + 3;
            if used + line_len > cap {
                truncated = true;
                break;
            }
            used += line_len;
            kept.push(path);
        }
        untracked_files = kept;
    }
    let mut excluded_files = excluded_files;
    {
        let mut kept = Vec::new();
        let mut used = 0usize;
        let cap = max / 8;
        for file in excluded_files {
            let line_len = file.path.len() + file.reason.label().len() + 16;
            if used + line_len > cap && !kept.is_empty() {
                truncated = true;
                break;
            }
            used += line_len;
            kept.push(file);
        }
        excluded_files = kept;
    }

    // 组装非 diff 附加段（风格示例、原消息、未跟踪、排除清单）。
    let mut extra = String::new();
    if style.recent_subjects.is_empty() {
        extra.push_str("\n最近提交主题示例：\n（无历史提交）\n");
    } else {
        extra.push_str("\n最近提交主题示例：\n");
        for (index, subject) in style.recent_subjects.iter().enumerate() {
            extra.push_str(&format!("{}. {}\n", index + 1, subject));
        }
    }
    if let Some(message) = &original_message {
        extra.push_str("\n原提交信息（amend）：\n");
        extra.push_str(message);
        extra.push('\n');
    }
    if !untracked_files.is_empty() {
        extra.push_str("\n未跟踪文件（不包含在本次上下文中；如需纳入请先暂存再生成）：\n");
        for path in &untracked_files {
            extra.push_str(&format!("- {path}\n"));
        }
    }
    if !excluded_files.is_empty() {
        extra.push_str("\n已排除文件（未包含内容）：\n");
        for file in &excluded_files {
            extra.push_str(&format!("- {}（{}）\n", file.path, file.reason.label()));
        }
    }

    let note = truncation_note();
    // 先给 stat 预留预算（最多占可用空间的 1/3），再算 diff 可用空间。
    let base_without_stat = fixed.len() + extra.len() + suffix.len() + note.len() + 64;
    let stat_budget = max.saturating_sub(base_without_stat);
    let stat_cap = (stat_budget / 3).max(if stat_budget > 0 {
        64.min(stat_budget)
    } else {
        0
    });
    let (stat_bounded, stat_cut) = truncate_utf8_bytes(&raw_stat, stat_cap);
    if stat_cut {
        truncated = true;
    }
    let stat_text = stat_bounded.to_string();

    let mut stat_section = String::from("\n--stat：\n");
    if stat_text.is_empty() {
        stat_section.push_str("（无可展示的包含文件变更；可能全部被排除）\n");
    } else {
        stat_section.push_str(&stat_text);
        stat_section.push('\n');
    }
    let diff_header = "\nunified diff：\n";
    let overhead = fixed.len()
        + extra.len()
        + note.len()
        + stat_section.len()
        + diff_header.len()
        + suffix.len()
        + 16;
    let diff_budget = max.saturating_sub(overhead);

    let mut diff_text = String::new();
    for file in &redacted_diffs {
        if diff_text.len() >= diff_budget {
            truncated = true;
            break;
        }
        let available = diff_budget - diff_text.len();
        if file.diff.len() <= available {
            diff_text.push_str(&file.diff);
        } else {
            let (piece, _) = truncate_utf8_bytes(&file.diff, available);
            diff_text.push_str(piece);
            truncated = true;
            break;
        }
    }

    let mut user_prompt = String::new();
    user_prompt.push_str(&fixed);
    user_prompt.push_str(&extra);
    if truncated {
        user_prompt.push_str(&note);
    }
    user_prompt.push_str(&stat_section);
    user_prompt.push_str(diff_header);
    if diff_text.is_empty() {
        user_prompt.push_str("（无）\n");
    } else {
        user_prompt.push_str(&diff_text);
        if !diff_text.ends_with('\n') {
            user_prompt.push('\n');
        }
    }
    user_prompt.push_str(suffix);

    // 极端配置（极小 max）下仍保证不超过预算。
    if user_prompt.len() > max {
        truncated = true;
        let marker = "\n已截断\n";
        if max >= marker.len() {
            let (head, _) = truncate_utf8_bytes(&user_prompt, max - marker.len());
            user_prompt = format!("{head}{marker}");
        } else {
            let (head, _) = truncate_utf8_bytes(&user_prompt, max);
            user_prompt = head.to_string();
        }
    }

    let context = CommitContext {
        mode: extracted.mode,
        tree_hash: extracted.tree_hash.clone(),
        branch_name,
        diff_base: extracted.diff_base,
        stats: extracted.stats,
        stat_text,
        diff_text,
        excluded_files,
        untracked_files,
        original_message,
        style,
        truncated,
        redaction_applied,
    };
    (context, user_prompt)
}

/// 提取提交上下文（已脱敏、有界；不修改 index、工作区或 HEAD；仅 `git write-tree`
/// 可能向对象库写入缺失的树对象）。
pub fn collect_commit_context(
    repo: &Path,
    mode: CommitMode,
    options: &CommitMessageOptions,
) -> Result<CommitContext, AiError> {
    let extracted = extract_commit(repo, mode, options)?;
    let (context, _) = bound_context(extracted, options);
    Ok(context)
}

/// 构造发往 provider 的 commit-msg 请求（上下文精确等于本次提交内容、有界、
/// 脱敏、附风格示例与未跟踪文件提示）。
pub fn build_commit_request(
    repo: &Path,
    mode: CommitMode,
    options: &CommitMessageOptions,
) -> Result<PreparedCommitRequest, AiError> {
    let extracted = extract_commit(repo, mode, options)?;
    let (context, user_prompt) = bound_context(extracted, options);
    let sent_lines = user_prompt.lines().count();
    let byte_len = user_prompt.len();
    Ok(PreparedCommitRequest {
        system_prompt: COMMIT_SYSTEM_PROMPT.to_string(),
        user_prompt,
        tree_hash: context.tree_hash.clone(),
        context,
        sent_lines,
        byte_len,
    })
}

/// 读取当前暂存区树哈希（`git write-tree`；用于草稿失效检测与缓存键）。
pub fn current_index_tree_hash(repo: &Path) -> Result<String, AiError> {
    Ok(git_text(repo, &["write-tree"])?.trim().to_string())
}

/// 读取未跟踪文件名列表（`git status --porcelain`，不读取内容）。
pub fn untracked_files(repo: &Path) -> Result<Vec<String>, AiError> {
    let output = run_git_output(
        repo,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if !output.success {
        return Err(AiError::Git(format!(
            "git status 失败：{}",
            truncate_chars(&String::from_utf8_lossy(&output.stderr), 200)
        )));
    }
    Ok(parse_untracked_z(&output.stdout))
}
