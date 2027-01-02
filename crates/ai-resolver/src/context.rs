//! 上下文安全：三方有界上下文（± N 行）、单文件 / 单请求大小上限、
//! 排除二进制与 lockfile、发送前脱敏、以及「将发送约 N 行到 <provider>」统计。
//!
//! 默认参数对齐 docs/plan.md §10.6：
//! - 每个冲突 hunk 前后各 50 行上下文（可配）；
//! - 单个 stage 文件内容 ≤ 200KB（超出返回 [`AiError::ContextTooLarge`]）；
//! - 单次请求的上下文文本 ≤ 200KB（超出自动缩减上下文行数并显式声明截断）；
//! - 默认排除 `Cargo.lock` / `package-lock.json` / `yarn.lock` / `pnpm-lock.yaml`
//!   / `go.sum` 等 lockfile（可配）；
//! - 二进制（扩展名或内容含 NUL/控制字符）直接拒绝；
//! - 发送前对完整上下文应用可配置 [`Redactor`]（复用 `crash-reporting` 的
//!   URL 凭据 / Authorization / token 前缀 / key=value / PEM 等规则）。

use conflict::{ConflictHunk, ThreeWayFile};
use crash_reporting::Redactor;

use crate::error::{AiError, ExcludeReason};
use crate::provider::ResolutionRequest;

/// 默认每个冲突 hunk 前后保留的上下文行数。
pub const DEFAULT_CONTEXT_LINES: usize = 50;
/// 默认单个 stage 文件字节上限（200KB）。
pub const DEFAULT_MAX_FILE_BYTES: usize = 200 * 1024;
/// 默认单次请求上下文文本字节上限（200KB）。
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 200 * 1024;

/// 默认排除的 lockfile 文件名。
pub const DEFAULT_EXCLUDED_FILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "go.sum",
    "composer.lock",
    "Gemfile.lock",
    "poetry.lock",
    "Pipfile.lock",
    "uv.lock",
    "bun.lock",
    "bun.lockb",
    "flake.lock",
];

const BINARY_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "bmp", "ico", "webp", "tiff", "pdf", "zip", "gz", "tar", "xz",
    "7z", "rar", "exe", "dll", "so", "dylib", "class", "jar", "woff", "woff2", "ttf", "otf", "mp3",
    "mp4", "mov", "avi", "wasm", "bin", "o", "a", "obj", "lib", "sqlite", "db",
];

/// 系统提示词：要求只输出严格 JSON，temperature 由请求固定为 0。
pub const SYSTEM_PROMPT: &str = "\
你是 Bosk 的 Git 冲突合并助手。你会收到一个冲突文件的三方上下文（base/ours/theirs）和若干冲突 hunk。
请仅根据给出的上下文，为每个 hunk 给出解决建议。
必须只输出一个 JSON 对象，不要输出 Markdown 代码块或额外说明，格式严格为：
{\"resolutions\":[{\"hunk_id\":0,\"resolution\":\"ours|theirs|both|manual\",\"resolved_text\":\"仅 manual 必填\",\"reason\":\"简短理由\",\"confidence\":0.0}]}
规则：
1. hunk_id 必须是请求中出现的 hunk 编号，且每个 hunk 恰好一条；
2. resolution 只能是 \"ours\"、\"theirs\"、\"both\"、\"manual\"；
3. \"manual\" 必须提供 resolved_text 字段；
4. confidence 为 0 到 1 之间的数字；
5. 不得编造上下文中不存在的内容；上下文被截断时不要臆测未提供的内容。";

/// 上下文安全与脱敏配置。
#[derive(Debug, Clone)]
pub struct ContextOptions {
    /// 每个冲突 hunk 前后保留的上下文行数（默认 50）。
    pub context_lines: usize,
    /// 单个 stage 文件字节上限（默认 200KB）。
    pub max_file_bytes: usize,
    /// 单次请求上下文文本字节上限（默认 200KB）。
    pub max_request_bytes: usize,
    /// 排除的 lockfile 文件名列表（按文件名比较，大小写不敏感）。
    pub excluded_files: Vec<String>,
    /// 发送前应用的脱敏器。
    pub redactor: Redactor,
}

impl Default for ContextOptions {
    fn default() -> Self {
        Self {
            context_lines: DEFAULT_CONTEXT_LINES,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            excluded_files: DEFAULT_EXCLUDED_FILES
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            redactor: Redactor::default(),
        }
    }
}

impl ContextOptions {
    /// 默认配置。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置每个 hunk 的上下文行数。
    pub fn with_context_lines(mut self, context_lines: usize) -> Self {
        self.context_lines = context_lines;
        self
    }

    /// 设置单文件字节上限。
    pub fn with_max_file_bytes(mut self, max_file_bytes: usize) -> Self {
        self.max_file_bytes = max_file_bytes;
        self
    }

    /// 设置单请求上下文文本字节上限。
    pub fn with_max_request_bytes(mut self, max_request_bytes: usize) -> Self {
        self.max_request_bytes = max_request_bytes;
        self
    }

    /// 替换排除文件名列表。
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
}

/// 准备好的请求（含上下文统计与脱敏后的提示词）。
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedRequest {
    /// 仓库相对路径。
    pub path: String,
    /// 系统提示词。
    pub system_prompt: String,
    /// 用户提示词（含三方上下文，已脱敏、截断处已显式声明）。
    pub user_prompt: String,
    /// 请求的 hunk id 列表。
    pub hunk_ids: Vec<usize>,
    /// 实际发送的上下文内容行数（base + ours + theirs 窗口行数之和）。
    pub sent_lines: usize,
    /// 各侧发送行数 `[base, ours, theirs]`。
    pub side_lines: [usize; 3],
    /// 未发送的文件行数（各侧窗口未覆盖的行数之和）。
    pub omitted_lines: usize,
    /// 实际生效的每个 hunk 上下文行数（预算不足时小于配置值）。
    pub effective_context_lines: usize,
    /// 是否发生截断（存在未发送行或预算缩减），提示词中会显式声明。
    pub truncated: bool,
    /// 是否因 200KB 请求预算而缩减了上下文行数。
    pub budget_truncated: bool,
    /// 用户提示词字节数。
    pub byte_len: usize,
    /// 是否检测到并替换了敏感内容。
    pub redaction_applied: bool,
}

impl PreparedRequest {
    /// 「将发送约 N 行到 <provider>」提示文案。
    pub fn summary(&self, provider_label: &str) -> String {
        format!("将发送约 {} 行到 {}", self.sent_lines, provider_label)
    }

    /// 转为 provider 请求（temperature 固定 0）。
    pub fn resolution_request(&self) -> ResolutionRequest {
        ResolutionRequest {
            system_prompt: self.system_prompt.clone(),
            user_prompt: self.user_prompt.clone(),
            hunk_ids: self.hunk_ids.clone(),
            temperature: 0.0,
        }
    }
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (idx, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            lines.push(&text[start..=idx]);
            start = idx + 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn is_excluded_file(path: &str, excluded: &[String]) -> bool {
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

fn contains_binary_content(text: &str) -> bool {
    text.contains('\0')
        || text
            .chars()
            .take(8192)
            .any(|ch| matches!(ch, '\u{01}'..='\u{08}' | '\u{0b}' | '\u{0c}' | '\u{0e}'..='\u{1f}'))
}

fn check_exclusions_and_limits(
    file: &ThreeWayFile,
    options: &ContextOptions,
) -> Result<(), AiError> {
    if is_excluded_file(&file.path, &options.excluded_files) {
        return Err(AiError::Excluded {
            path: file.path.clone(),
            reason: ExcludeReason::Lockfile,
        });
    }
    if has_binary_extension(&file.path) {
        return Err(AiError::Excluded {
            path: file.path.clone(),
            reason: ExcludeReason::Binary,
        });
    }
    for stage in [&file.base, &file.ours, &file.theirs] {
        if let Some(text) = stage.as_deref() {
            if contains_binary_content(text) {
                return Err(AiError::Excluded {
                    path: file.path.clone(),
                    reason: ExcludeReason::Binary,
                });
            }
            if text.len() > options.max_file_bytes {
                return Err(AiError::ContextTooLarge {
                    path: file.path.clone(),
                    size: text.len(),
                    limit: options.max_file_bytes,
                });
            }
        }
    }
    Ok(())
}

const SIDE_LABELS: [&str; 3] = ["base", "ours", "theirs"];

struct ContextStats {
    raw_context: String,
    sent_lines: usize,
    side_lines: [usize; 3],
    omitted_lines: usize,
}

fn union_len(intervals: &mut [(usize, usize)]) -> usize {
    intervals.sort_unstable();
    let mut total = 0usize;
    let mut current: Option<(usize, usize)> = None;
    for &(start, end) in intervals.iter() {
        if start >= end {
            continue;
        }
        match current {
            None => current = Some((start, end)),
            Some((cur_start, cur_end)) => {
                if start <= cur_end {
                    current = Some((cur_start, cur_end.max(end)));
                } else {
                    total += cur_end - cur_start;
                    current = Some((start, end));
                }
            }
        }
    }
    if let Some((cur_start, cur_end)) = current {
        total += cur_end - cur_start;
    }
    total
}

fn build_context(
    file: &ThreeWayFile,
    hunks: &[ConflictHunk],
    effective_context_lines: usize,
) -> ContextStats {
    let base_lines = split_lines(file.base.as_deref().unwrap_or(""));
    let ours_lines = split_lines(file.ours.as_deref().unwrap_or(""));
    let theirs_lines = split_lines(file.theirs.as_deref().unwrap_or(""));
    let all_lines: [&[&str]; 3] = [&base_lines, &ours_lines, &theirs_lines];
    let texts: [Option<&str>; 3] = [
        file.base.as_deref(),
        file.ours.as_deref(),
        file.theirs.as_deref(),
    ];
    let mut covered: [Vec<(usize, usize)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut raw = String::new();
    let mut side_lines = [0usize; 3];

    for hunk in hunks {
        raw.push_str(&format!("### hunk {}\n", hunk.id));
        let ranges = [&hunk.base_range, &hunk.ours_range, &hunk.theirs_range];
        for side in 0..3 {
            let label = SIDE_LABELS[side];
            if texts[side].is_none() {
                raw.push_str(&format!(
                    "[{label}] <该侧无此文件（缺失 stage 或已删除）>\n"
                ));
                continue;
            }
            let lines = all_lines[side];
            let range = ranges[side];
            let total = lines.len();
            let conflict_start = range.start.min(total);
            let conflict_end = range.end.min(total).max(conflict_start);
            let start = conflict_start.saturating_sub(effective_context_lines);
            let end = conflict_end
                .saturating_add(effective_context_lines)
                .min(total);
            raw.push_str(&format!(
                "[{label}] 行 {}-{}（冲突区段 {}-{}）:\n",
                start + 1,
                end,
                conflict_start + 1,
                conflict_end
            ));
            if start >= end {
                raw.push_str("<空>\n");
                continue;
            }
            for line in &lines[start..end] {
                raw.push_str(line);
                if !line.ends_with('\n') {
                    raw.push('\n');
                }
            }
            side_lines[side] += end - start;
            covered[side].push((start, end));
        }
        raw.push('\n');
    }

    let mut omitted_lines = 0usize;
    for side in 0..3 {
        if texts[side].is_some() {
            let covered_len = union_len(&mut covered[side]);
            omitted_lines += all_lines[side].len().saturating_sub(covered_len);
        }
    }

    ContextStats {
        raw_context: raw,
        sent_lines: side_lines.iter().sum(),
        side_lines,
        omitted_lines,
    }
}

struct Composed {
    user_prompt: String,
    sent_lines: usize,
    side_lines: [usize; 3],
    omitted_lines: usize,
    effective_context_lines: usize,
    truncated: bool,
    redaction_applied: bool,
}

fn compose_prompt(
    file: &ThreeWayFile,
    hunks: &[ConflictHunk],
    options: &ContextOptions,
    effective_context_lines: usize,
    budget_truncated: bool,
) -> Composed {
    let stats = build_context(file, hunks, effective_context_lines);
    let redacted = options.redactor.redact(&stats.raw_context);
    let redaction_applied = redacted != stats.raw_context;
    let truncated = stats.omitted_lines > 0 || budget_truncated;

    let mut user = String::new();
    user.push_str(&format!("文件：{}\n", options.redactor.redact(&file.path)));
    user.push_str(
        "说明：上下文来自 git index stage 1/2/3（base/ours/theirs）；rebase 时 ours=当前 HEAD/upstream、theirs=被重放提交，请按内容语义解决冲突。\n",
    );
    user.push_str(&format!(
        "上下文统计：共约 {} 行（base {} 行 / ours {} 行 / theirs {} 行），每个冲突 hunk 前后各保留最多 {} 行。\n",
        stats.sent_lines,
        stats.side_lines[0],
        stats.side_lines[1],
        stats.side_lines[2],
        effective_context_lines
    ));
    if truncated {
        user.push_str(&format!(
            "注意：上下文已截断（省略 {} 行；每个 hunk 仅包含前后 {} 行，且受 {} 字节上下文预算限制）。未提供的内容不可臆测。\n",
            stats.omitted_lines, effective_context_lines, options.max_request_bytes
        ));
    }
    let hunk_ids: Vec<String> = hunks.iter().map(|hunk| hunk.id.to_string()).collect();
    user.push_str(&format!(
        "需要解决的 hunk_id：{}。\n\n",
        hunk_ids.join(", ")
    ));
    user.push_str(&redacted);
    user.push_str(
        "\n请只输出 JSON 对象：{\"resolutions\":[{\"hunk_id\":0,\"resolution\":\"ours|theirs|both|manual\",\"resolved_text\":\"仅 manual 必填\",\"reason\":\"...\",\"confidence\":0.5}]}。\n",
    );

    Composed {
        user_prompt: user,
        sent_lines: stats.sent_lines,
        side_lines: stats.side_lines,
        omitted_lines: stats.omitted_lines,
        effective_context_lines,
        truncated,
        redaction_applied,
    }
}

/// 构造发往 provider 的请求（docs/plan.md §10.6 上下文安全）。
///
/// 行为：
/// 1. 先做排除与大小检查：lockfile / 二进制 / 单 stage > 200KB 直接返回错误；
/// 2. 为每个冲突 hunk 截取三方各 ±`context_lines` 行（默认 ±50）；
/// 3. 对完整上下文应用脱敏器；
/// 4. 若用户提示词超过 `max_request_bytes`（默认 200KB），通过缩减上下文行数
///    直到满足预算（最小仅保留冲突行本身），并在提示词中显式声明截断；仍超限
///    则返回 [`AiError::ContextTooLarge`]。
pub fn build_request(
    file: &ThreeWayFile,
    hunks: &[ConflictHunk],
    options: &ContextOptions,
) -> Result<PreparedRequest, AiError> {
    check_exclusions_and_limits(file, options)?;
    if hunks.is_empty() {
        return Err(AiError::Config(format!(
            "文件 {} 没有可发送的冲突 hunk",
            file.path
        )));
    }

    let full = compose_prompt(file, hunks, options, options.context_lines, false);
    let (chosen, budget_truncated) = if full.user_prompt.len() <= options.max_request_bytes {
        (full, false)
    } else {
        let minimal = compose_prompt(file, hunks, options, 0, true);
        if minimal.user_prompt.len() > options.max_request_bytes {
            return Err(AiError::ContextTooLarge {
                path: file.path.clone(),
                size: minimal.user_prompt.len(),
                limit: options.max_request_bytes,
            });
        }
        let mut best = minimal;
        let mut lo = 1usize;
        let mut hi = options.context_lines;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let candidate = compose_prompt(file, hunks, options, mid, true);
            if candidate.user_prompt.len() <= options.max_request_bytes {
                best = candidate;
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        (best, true)
    };

    let byte_len = chosen.user_prompt.len();
    Ok(PreparedRequest {
        path: file.path.clone(),
        system_prompt: SYSTEM_PROMPT.to_string(),
        user_prompt: chosen.user_prompt,
        hunk_ids: hunks.iter().map(|hunk| hunk.id).collect(),
        sent_lines: chosen.sent_lines,
        side_lines: chosen.side_lines,
        omitted_lines: chosen.omitted_lines,
        effective_context_lines: chosen.effective_context_lines,
        truncated: chosen.truncated,
        budget_truncated,
        byte_len,
        redaction_applied: chosen.redaction_applied,
    })
}

/// 使用默认 [`ContextOptions`]（±50 行、单文件/单请求 200KB、默认 lockfile
/// 排除、默认脱敏规则）构造请求。
pub fn build_request_default(
    file: &ThreeWayFile,
    hunks: &[ConflictHunk],
) -> Result<PreparedRequest, AiError> {
    build_request(file, hunks, &ContextOptions::default())
}
