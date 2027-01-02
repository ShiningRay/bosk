//! 提交信息输出解析、安全清理、草稿模型与规则模板回退
//! （docs/plan.md §10.7 / issue #55）。
//!
//! - 结构化 JSON `{ subject, body?, type, confidence }` 严格 schema 校验；
//! - 校验失败回退纯文本解析（首行 subject，其余为 body）；
//! - 安全三条：剔除未在分支名中出现的 `#issue` 引用与 URL；默认剔除
//!   `Co-Authored-By` 等 AI 署名 trailer（显式 `allow_ai_trailer` 才保留）；
//!   生成失败回退基于变更统计的规则模板；
//! - subject 长度遵循仓库历史惯例（≤50 / 72，由 [`RepoStyle`] 判定）。

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::commit_context::{ChangeStats, RepoStyle, conventional_type};
use crate::error::AiError;

/// 草稿来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftSource {
    /// 模型返回并通过严格 schema 校验的 JSON。
    AiJson,
    /// 模型返回非 JSON / schema 失败后经纯文本解析。
    AiPlainText,
    /// provider 失败或无有效输出时的规则模板回退（基于变更统计）。
    RuleTemplate,
}

impl DraftSource {
    /// 稳定短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::AiJson => "ai_json",
            Self::AiPlainText => "ai_plain_text",
            Self::RuleTemplate => "rule_template",
        }
    }
}

/// 提交信息草稿（**只生成草稿，绝不自动提交**）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitMessageDraft {
    /// 提交主题。
    pub subject: String,
    /// 可选正文。
    pub body: Option<String>,
    /// conventional type（如 `feat` / `fix`；非 conventional 输出为 `other`）。
    #[serde(rename = "type")]
    pub r#type: String,
    /// 置信度（0..=1）。
    pub confidence: f32,
    /// 生成时的暂存区树哈希（用于失效检测与缓存）。
    pub tree_hash: String,
    /// 草稿来源。
    pub source: DraftSource,
}

impl CommitMessageDraft {
    /// 当前暂存区树哈希是否已不同于生成时的树哈希（草稿已过期）。
    pub fn is_draft_stale(&self, current_index: &str) -> bool {
        self.tree_hash != current_index
    }

    /// 组装为完整提交信息文本（subject + 可选空行 + body）。
    pub fn message_text(&self) -> String {
        match &self.body {
            Some(body) if !body.trim().is_empty() => {
                format!("{}\n\n{}\n", self.subject, body.trim())
            }
            _ => format!("{}\n", self.subject),
        }
    }
}

/// 通过 schema 校验或纯文本解析后的模型输出（清理前）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitMessageModel {
    /// 提交主题。
    pub subject: String,
    /// 可选正文。
    pub body: Option<String>,
    /// conventional type。
    #[serde(rename = "type")]
    pub r#type: String,
    /// 置信度。
    pub confidence: f32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCommitMessage {
    subject: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(rename = "type")]
    commit_type: String,
    confidence: f64,
}

fn strip_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let rest = rest
            .split_once('\n')
            .map(|(_, remainder)| remainder)
            .unwrap_or("");
        if let Some(end) = rest.rfind("```") {
            return rest[..end].trim();
        }
        return rest.trim();
    }
    trimmed
}

fn validate_model(model: CommitMessageModel) -> Result<CommitMessageModel, AiError> {
    let subject = model.subject.trim().to_string();
    if subject.is_empty() {
        return Err(AiError::SchemaValidation("subject 不能为空".to_string()));
    }
    let commit_type = model.r#type.trim().to_ascii_lowercase();
    if commit_type.is_empty() {
        return Err(AiError::SchemaValidation("type 不能为空".to_string()));
    }
    if !model.confidence.is_finite() || !(0.0..=1.0).contains(&model.confidence) {
        return Err(AiError::SchemaValidation(format!(
            "confidence {} 超出 0..1",
            model.confidence
        )));
    }
    let body = model
        .body
        .map(|body| body.trim().to_string())
        .filter(|body| !body.is_empty());
    Ok(CommitMessageModel {
        subject,
        body,
        r#type: commit_type,
        confidence: model.confidence,
    })
}

/// 严格解析结构化 JSON `{ subject, body?, type, confidence }`。
///
/// - 非合法 JSON（含去除 Markdown 代码围栏后）→ [`AiError::InvalidResponse`]；
/// - JSON 合法但字段 missing / 多余 / 类型错误 / confidence 越界 / 空 subject
///   或空 type → [`AiError::SchemaValidation`]。
pub fn parse_structured_commit_message(raw: &str) -> Result<CommitMessageModel, AiError> {
    let text = strip_code_fence(raw);
    let value: Value = serde_json::from_str(text)
        .map_err(|err| AiError::InvalidResponse(format!("模型输出不是合法 JSON：{err}")))?;
    let raw_message: RawCommitMessage = serde_json::from_value(value)
        .map_err(|err| AiError::SchemaValidation(format!("提交信息响应不符合 schema：{err}")))?;
    validate_model(CommitMessageModel {
        subject: raw_message.subject,
        body: raw_message.body,
        r#type: raw_message.commit_type,
        confidence: raw_message.confidence as f32,
    })
}

/// 纯文本回退解析：首行 subject，其余（去掉前导空行）为 body；type 从
/// conventional 前缀推断，无法推断时为 `other`。JSON 形态文本会被拒绝，
/// 避免把坏 JSON 当提交信息。
pub fn parse_plain_text_commit_message(raw: &str) -> Result<CommitMessageModel, AiError> {
    let text = strip_code_fence(raw).replace("\r\n", "\n");
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(AiError::InvalidResponse("模型输出为空".to_string()));
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return Err(AiError::SchemaValidation(
            "模型输出是 JSON 形态，无法按纯文本回退解析".to_string(),
        ));
    }
    let mut lines = trimmed.lines();
    let subject = lines.next().unwrap_or("").trim().to_string();
    if subject.is_empty() {
        return Err(AiError::InvalidResponse(
            "纯文本提交信息缺少 subject 行".to_string(),
        ));
    }
    let rest: Vec<&str> = lines.collect();
    let body = rest
        .iter()
        .position(|line| !line.trim().is_empty())
        .map(|index| rest[index..].join("\n").trim().to_string())
        .filter(|body| !body.is_empty());
    let commit_type = conventional_type(&subject).unwrap_or_else(|| "other".to_string());
    validate_model(CommitMessageModel {
        subject,
        body,
        r#type: commit_type,
        confidence: 0.5,
    })
}

/// 先尝试严格 JSON schema，再回退纯文本解析。
pub fn parse_commit_message_output(
    raw: &str,
) -> Result<(CommitMessageModel, DraftSource), AiError> {
    match parse_structured_commit_message(raw) {
        Ok(model) => Ok((model, DraftSource::AiJson)),
        Err(structured_err) => match parse_plain_text_commit_message(raw) {
            Ok(model) => Ok((model, DraftSource::AiPlainText)),
            Err(_) => Err(structured_err),
        },
    }
}

fn normalize_number(digits: &str) -> String {
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 分支名中可原样引用的 issue 编号集合（非字母数字边界包围的数字串）。
pub fn allowed_issue_numbers(branch_name: &str) -> BTreeSet<String> {
    let bytes = branch_name.as_bytes();
    let mut allowed = BTreeSet::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index].is_ascii_digit() {
            let start = index;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            let prev_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            let next_ok = index == bytes.len() || !bytes[index].is_ascii_alphanumeric();
            if prev_ok && next_ok {
                allowed.insert(normalize_number(&branch_name[start..index]));
            }
        } else {
            index += 1;
        }
    }
    allowed
}

fn strip_urls(text: &str) -> String {
    let mut out = String::new();
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let rest = &text[index..];
        if rest.starts_with("http://") || rest.starts_with("https://") || rest.starts_with("www.") {
            while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
                index += 1;
            }
        } else {
            let Some(ch) = rest.chars().next() else {
                break;
            };
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    out
}

fn strip_issue_refs(text: &str, allowed: &BTreeSet<String>) -> String {
    let mut out = String::new();
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'#' {
            let mut end = index + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > index + 1 {
                let digits = &text[index + 1..end];
                if allowed.contains(&normalize_number(digits)) {
                    out.push_str(&text[index..end]);
                }
                index = end;
                continue;
            }
        }
        let Some(ch) = text[index..].chars().next() else {
            break;
        };
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for ch in text.chars() {
        if ch == ' ' || ch == '\t' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
            }
            prev_space = true;
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn tidy_removed_refs(text: &str) -> String {
    let mut current = text.to_string();
    loop {
        let mut next = current.clone();
        for empty in [
            "( )", "（）", "()", "[]", "【】", "（ ）", "[ ]", "（）", "()",
        ] {
            next = next.replace(empty, "");
        }
        if next == current {
            break;
        }
        current = next;
    }
    let lines: Vec<String> = current
        .replace("\r\n", "\n")
        .split('\n')
        .map(collapse_whitespace)
        .collect();
    // 保留段落结构，去掉尾部空行。
    let mut out = lines.join("\n");
    while out.ends_with('\n') {
        out.pop();
    }
    out.trim().to_string()
}

/// 清理文本中的未验证 issue 引用（非分支名来源的 `#123`）与 URL。
pub fn sanitize_issue_references(text: &str, branch_name: &str) -> String {
    let allowed = allowed_issue_numbers(branch_name);
    let without_urls = strip_urls(text);
    let without_refs = strip_issue_refs(&without_urls, &allowed);
    tidy_removed_refs(&without_refs)
}

const AI_TRAILER_PREFIXES: &[&str] = &[
    "co-authored-by:",
    "co-authored-by :",
    "ai-assisted-by:",
    "assisted-by:",
    "generated-by:",
];

/// 剔除 `Co-Authored-By` 等 AI 署名 trailer 行。
pub fn strip_ai_trailers(text: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let normalized = text.replace("\r\n", "\n");
    for line in normalized.split('\n') {
        let lower = line.trim_start().to_ascii_lowercase();
        let is_trailer = AI_TRAILER_PREFIXES
            .iter()
            .any(|prefix| lower.starts_with(prefix));
        if !is_trailer {
            kept.push(line);
        }
    }
    while kept.last().is_some_and(|line| line.trim().is_empty()) {
        kept.pop();
    }
    kept.join("\n").trim().to_string()
}

fn normalize_subject(subject: &str, limit: usize) -> String {
    let collapsed = collapse_whitespace(subject);
    if collapsed.chars().count() <= limit {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(limit).collect();
    while cut.ends_with(' ') || cut.ends_with('\t') {
        cut.pop();
    }
    cut
}

/// 将解析后的模型输出做安全清理（issue 引用 / 链接 / AI trailer / subject 长度）
/// 并构造草稿。
pub fn draft_from_model(
    model: CommitMessageModel,
    source: DraftSource,
    tree_hash: &str,
    branch_name: &str,
    style: &RepoStyle,
    allow_ai_trailer: bool,
) -> Result<CommitMessageDraft, AiError> {
    let subject = sanitize_issue_references(&model.subject, branch_name);
    let subject = normalize_subject(&subject, style.subject_limit);
    if subject.is_empty() {
        return Err(AiError::SchemaValidation(
            "subject 在安全清理后为空".to_string(),
        ));
    }
    let body = model.body.map(|body| {
        let mut cleaned = sanitize_issue_references(&body, branch_name);
        if !allow_ai_trailer {
            cleaned = strip_ai_trailers(&cleaned);
        }
        cleaned.trim().to_string()
    });
    let body = body.filter(|body| !body.is_empty());
    Ok(CommitMessageDraft {
        subject,
        body,
        r#type: model.r#type,
        confidence: model.confidence,
        tree_hash: tree_hash.to_string(),
        source,
    })
}

/// 基于变更统计的规则模板回退草稿：
/// subject = `修改 X 个文件，新增 Y 行，删除 Z 行`。
pub fn rule_template_draft(stats: &ChangeStats, tree_hash: &str) -> CommitMessageDraft {
    CommitMessageDraft {
        subject: format!(
            "修改 {} 个文件，新增 {} 行，删除 {} 行",
            stats.files_changed, stats.insertions, stats.deletions
        ),
        body: None,
        r#type: "other".to_string(),
        confidence: 0.0,
        tree_hash: tree_hash.to_string(),
        source: DraftSource::RuleTemplate,
    }
}
