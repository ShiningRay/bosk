//! 结构化输出模型与严格 schema 校验。
//!
//! 模型必须输出：
//! ```json
//! { "resolutions": [ { "hunk_id": 0, "resolution": "ours"|"theirs"|"both"|"manual",
//!   "resolved_text"?: "...", "reason": "...", "confidence": 0.0 } ] }
//! ```
//! 校验规则：
//! - JSON 语法错误 → [`AiError::InvalidResponse`]；
//! - JSON 合法但结构/取值不合规（未知字段、未知/重复/缺失 hunk_id、
//!   非法 resolution、confidence 超出 0..1、manual 缺 `resolved_text`、
//!   空 reason）→ [`AiError::SchemaValidation`]；
//! - 上层编排把这两类错误统一回退为 `Fallback`（仅展示冲突，不产生建议）。

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Value;

use crate::error::AiError;
use crate::provider::ResolutionRequest;

/// 模型给出的解决方式（schema 层，映射前）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelResolutionKind {
    /// 采用 ours。
    Ours,
    /// 采用 theirs。
    Theirs,
    /// 两侧拼接（先 ours 后 theirs）。
    Both,
    /// 手改文本（必须带 `resolved_text`）。
    Manual,
}

impl ModelResolutionKind {
    /// 稳定短标签（schema 字符串）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Ours => "ours",
            Self::Theirs => "theirs",
            Self::Both => "both",
            Self::Manual => "manual",
        }
    }

    /// 解析 schema 字符串；只接受四个小写字面量。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ours" => Some(Self::Ours),
            "theirs" => Some(Self::Theirs),
            "both" => Some(Self::Both),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

/// 单个 hunk 的模型结果（已通过 schema 校验）。
#[derive(Debug, Clone, PartialEq)]
pub struct ModelResolution {
    /// 对应请求中的 hunk id。
    pub hunk_id: usize,
    /// 解决方式。
    pub resolution: ModelResolutionKind,
    /// 手改文本（`manual` 必有；其他类型忽略）。
    pub resolved_text: Option<String>,
    /// 模型给出的简短理由。
    pub reason: String,
    /// 置信度（0..=1）。
    pub confidence: f32,
}

/// 模型响应（已通过 schema 校验）。
#[derive(Debug, Clone, PartialEq)]
pub struct ResolutionResponse {
    /// 逐 hunk 结果。
    pub resolutions: Vec<ModelResolution>,
    /// provider 响应中报告的模型名（如有）。
    pub model: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEnvelope {
    resolutions: Vec<RawResolution>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawResolution {
    hunk_id: usize,
    resolution: String,
    #[serde(default)]
    resolved_text: Option<String>,
    reason: String,
    confidence: f64,
}

fn preview(text: &str) -> String {
    const MAX: usize = 60;
    if text.chars().count() <= MAX {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(MAX).collect();
        out.push('…');
        out
    }
}

/// 解析模型输出文本并严格校验 schema。
///
/// `request.hunk_ids` 是本次请求的合法 hunk id 全集：响应必须恰好覆盖每个
/// hunk 一次，不能出现未知 id、重复 id 或遗漏。
pub fn parse_and_validate(
    raw: &str,
    request: &ResolutionRequest,
) -> Result<ResolutionResponse, AiError> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|err| AiError::InvalidResponse(format!("模型输出不是合法 JSON：{err}")))?;
    let envelope: RawEnvelope = serde_json::from_value(value)
        .map_err(|err| AiError::SchemaValidation(format!("响应不符合 schema：{err}")))?;

    let requested: BTreeSet<usize> = request.hunk_ids.iter().copied().collect();
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    let mut resolutions = Vec::with_capacity(envelope.resolutions.len());
    for raw_res in envelope.resolutions {
        if !requested.contains(&raw_res.hunk_id) {
            return Err(AiError::SchemaValidation(format!(
                "hunk_id {} 不存在于请求中",
                raw_res.hunk_id
            )));
        }
        if !seen.insert(raw_res.hunk_id) {
            return Err(AiError::SchemaValidation(format!(
                "hunk_id {} 重复",
                raw_res.hunk_id
            )));
        }
        let Some(kind) = ModelResolutionKind::parse(&raw_res.resolution) else {
            return Err(AiError::SchemaValidation(format!(
                "hunk_id {} 的 resolution {:?} 非法（只允许 ours/theirs/both/manual）",
                raw_res.hunk_id,
                preview(&raw_res.resolution)
            )));
        };
        if raw_res.reason.trim().is_empty() {
            return Err(AiError::SchemaValidation(format!(
                "hunk_id {} 的 reason 不能为空",
                raw_res.hunk_id
            )));
        }
        if !raw_res.confidence.is_finite() || !(0.0..=1.0).contains(&raw_res.confidence) {
            return Err(AiError::SchemaValidation(format!(
                "hunk_id {} 的 confidence {} 超出 0..1",
                raw_res.hunk_id, raw_res.confidence
            )));
        }
        if kind == ModelResolutionKind::Manual && raw_res.resolved_text.is_none() {
            return Err(AiError::SchemaValidation(format!(
                "hunk_id {} 选择 manual 时必须提供 resolved_text",
                raw_res.hunk_id
            )));
        }
        resolutions.push(ModelResolution {
            hunk_id: raw_res.hunk_id,
            resolution: kind,
            resolved_text: raw_res.resolved_text,
            reason: raw_res.reason,
            confidence: raw_res.confidence as f32,
        });
    }

    let missing: Vec<usize> = requested.difference(&seen).copied().collect();
    if !missing.is_empty() {
        return Err(AiError::SchemaValidation(format!(
            "缺少 hunk_id {missing:?} 的 resolution"
        )));
    }

    Ok(ResolutionResponse {
        resolutions,
        model: None,
    })
}
