//! Manifest 获取、解析与按通道/平台选择更新。
//!
//! 兼容三类响应体（自动识别，无需额外配置格式）：
//! 1. **#40 打包脚本 `version.json`**：`version`、`platform`、`arch`、`artifacts: [{name, kind, bytes, sha256, ...}]`
//!    （`artifacts` 项无 `url` 时按 manifest URL 所在目录解析 `name` 得到下载 URL）；
//! 2. **GitHub Releases API**：`/repos/{owner}/{repo}/releases` 数组、`/releases/latest`
//!    单个 release 对象（`tag_name`、`prerelease`、`draft`、`body`、`assets[]`）。
//!    SHA-256 依次取自 artifact `sha256`、GitHub asset `digest`、release `version.json` 资产、
//!    `<asset>.sha256` / `SHA256SUMS` 资产（#40 发布产物含 `SHA256SUMS`）或 `<artifact>.sha256`
//!    sidecar；签名可取 release 中 `<asset>.minisig` / `<asset>.sig` sidecar 资产的下载 URL；
//! 3. **通用多平台清单**：`artifacts` 为 map（`{"windows-x86_64": {"url":..., "sha256":...}}`）
//!    或 `platforms` / `files` map，或顶层直接含 `url` + `sha256` 的单产物清单。
//!
//! 选择规则：先按通道（`stable` 排除 prerelease/draft/预发布 channel 标记；`beta` 接受
//! prerelease）与 semver precedence 选出最高版本；若最高版本不高于当前版本立即返回
//! `UpToDate`（不做多余下载）；再评估发布策略（撤版 `yanked_versions` / 回滚 `rollback_to`、
//! 版本冻结 `freeze` / 最低安全版本 `min_supported_version`、灰度 `rollout`，详见
//! [`crate::rollout`]）；策略放行后再在该版本的候选条目中匹配当前平台/架构的便携产物
//! （排除 `.msi`/`.dmg`/`.deb`/`.minisig`/`.sha256` 等非便携自替换格式），最后强制解析
//! SHA-256（缺失返回 `MissingSha256`，绝不跳过哈希校验）。

use reqwest::Url;
use semver::Version;
use serde::{Deserialize, Serialize};
use task_scheduler::CancelToken;

use std::collections::BTreeMap;

use crate::{
    config::{Channel, UpdaterConfig, normalize_arch, normalize_endpoint, normalize_platform},
    error::UpdaterError,
    hash::{normalize_sha256, parse_sha256sums, parse_single_sha256},
    http::{BoundedGet, build_client, get_bounded_bytes, get_optional_sidecar},
    rollout::{
        FreezePolicy, ManifestPolicy, NotInRollout, RollbackDirective, RolloutPolicy,
        RolloutSummary, UpdateBlocked, build_rollback_directive, version_matches_list,
    },
    state::{UpdaterState, resolve_install_id},
};

/// 检查到有新版本时返回的完整信息（可直接序列化传给 UI）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAvailable {
    /// 当前版本字符串。
    pub current: String,
    /// 远端最新版本（规范化的 semver 字符串，不含 `v` 前缀）。
    pub latest: String,
    /// 更新说明 / release notes。
    pub notes: Option<String>,
    /// 当前平台产物下载 URL（已解析为绝对 URL）。
    pub url: String,
    /// 期望 SHA-256（小写 hex）。
    pub sha256: String,
    /// 产物大小（字节；清单未提供时为 `0`）。
    pub size: u64,
    /// 检查所用通道。
    pub channel: Channel,
    /// manifest 内联签名（base64/hex/minisig 文本）或指向签名文件的 URL。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// 显式签名 sidecar URL（manifest `signature_url` / GitHub `.sig` / `.minisig` 资产）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_url: Option<String>,
    /// 产物文件名（用于日志与 staging 命名）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_name: Option<String>,
    /// 该版本是否预发布版本。
    #[serde(default)]
    pub prerelease: bool,
    /// 灰度发布决策摘要（manifest 配置了 `rollout` 时存在，且必然为命中）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<RolloutSummary>,
    /// manifest 声明的最低安全版本（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_supported_version: Option<String>,
    /// 因「当前版本低于最低安全版本」而越过冻结期的原因说明（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze_reason: Option<String>,
    /// manifest 声明的撤版列表（供下载/安装阶段复核）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub yanked_versions: Vec<String>,
    /// manifest 声明的推荐回退版本（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_to: Option<String>,
}

/// 更新检查结论：`UpdateAvailable`、`UpToDate`，或由灰度/冻结/撤版策略产生的拦截结果。
// 枚举仅在一次更新检查完成后由 UI 短暂持有/匹配一次，保留未装箱的 `UpdateAvailable`
// 载荷让调用方直接读字段（`u.url` / `u.sha256`）更直观。
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    /// 有更高版本可用（绝不自动下载或安装）。
    UpdateAvailable(UpdateAvailable),
    /// 已是最新（或无高于当前版本的符合通道的版本）。
    UpToDate,
    /// 有新版本但当前安装未命中灰度发布（不下载不安装）。
    NotInRollout(NotInRollout),
    /// 有新版本但处于版本冻结期（不下载不安装；低于最低安全版本的升级例外除外）。
    Frozen(UpdateBlocked),
    /// 当前运行版本已被撤回（yanked），拒绝继续使用并提示回滚到旧版本备份/安全版本。
    RollbackRequired(RollbackDirective),
}

impl CheckOutcome {
    /// 若结果为 `UpdateAvailable` 返回其引用。
    pub fn update_available(&self) -> Option<&UpdateAvailable> {
        match self {
            Self::UpdateAvailable(u) => Some(u),
            _ => None,
        }
    }

    /// 是否为新版本可用。
    pub fn is_update_available(&self) -> bool {
        matches!(self, Self::UpdateAvailable(_))
    }

    /// 是否不需要执行更新（`UpToDate` / 灰度未命中 / 冻结）。
    pub fn is_no_update(&self) -> bool {
        matches!(
            self,
            Self::UpToDate | Self::NotInRollout(_) | Self::Frozen(_)
        )
    }

    /// 拦截原因（`NotInRollout` / `Frozen` / `RollbackRequired` 时返回原因文本）。
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::NotInRollout(n) => Some(n.reason.as_str()),
            Self::Frozen(b) => Some(b.reason.as_str()),
            Self::RollbackRequired(d) => Some(d.reason.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct RawArtifact {
    name: String,
    url: String,
    size: Option<u64>,
    sha256: Option<String>,
    signature: Option<String>,
    signature_url: Option<String>,
    kind: Option<String>,
    platform: Option<String>,
    arch: Option<String>,
    map_key: Option<String>,
}

#[derive(Debug, Default)]
struct GitHubSidecarRefs {
    version_json_url: Option<Url>,
    sha256_sums_url: Option<Url>,
    /// asset name -> `.sha256` asset URL
    sha256_assets: BTreeMap<String, Url>,
    /// asset name -> (`<name>.minisig` 或 `<name>.sig`) sidecar 资产下载 URL
    signature_assets: BTreeMap<String, Url>,
}

#[derive(Debug)]
struct Candidate {
    version: Version,
    prerelease: bool,
    draft: bool,
    notes: Option<String>,
    channel_hint: Option<Channel>,
    artifacts: Vec<RawArtifact>,
    github: Option<GitHubSidecarRefs>,
    policy: ManifestPolicy,
}

#[derive(Debug, Default)]
struct ParsedManifest {
    global: ManifestPolicy,
    candidates: Vec<Candidate>,
}

#[derive(Default)]
struct SigFields {
    sig: Option<String>,
    sig_url: Option<String>,
}

pub(crate) fn endpoint_url(config: &UpdaterConfig) -> Result<Url, UpdaterError> {
    let normalized = normalize_endpoint(&config.endpoint)?;
    crate::http::parse_checked_url(&normalized, config.allow_insecure_http)
}

/// 获取并解析远端清单，与当前版本比较（不触碰状态文件，由 `Updater` 门面负责落状态）。
pub(crate) fn fetch_and_select(
    config: &UpdaterConfig,
    cancel: Option<&CancelToken>,
) -> Result<CheckOutcome, UpdaterError> {
    config.validate()?;
    let client = build_client(config)?;
    let endpoint = endpoint_url(config)?;
    fetch_and_select_with_client(config, &client, &endpoint, cancel)
}

pub(crate) fn fetch_and_select_with_client(
    config: &UpdaterConfig,
    client: &reqwest::blocking::Client,
    endpoint: &Url,
    cancel: Option<&CancelToken>,
) -> Result<CheckOutcome, UpdaterError> {
    config.validate()?;
    let body = get_bounded_bytes(
        client,
        config,
        endpoint,
        BoundedGet {
            url: endpoint,
            max_bytes: config.max_manifest_bytes,
            context: "更新清单",
            accept: "application/json, application/vnd.github+json, */*",
            timeout: config.request_timeout,
        },
        cancel,
    )?;
    let value: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|e| UpdaterError::InvalidManifest(format!("manifest 不是合法 JSON：{e}")))?;
    let parsed = parse_manifest(&value, endpoint)?;
    select_from_candidates(config, Some((client, cancel)), &parsed)
}

/// 纯本地解析入口（不走 HTTP，用于纯解析/离线测试；产物必须内联 `sha256`）。
pub fn parse_manifest_value_for_check(
    value: &serde_json::Value,
    manifest_url: &str,
    config: &UpdaterConfig,
) -> Result<CheckOutcome, UpdaterError> {
    config.validate()?;
    let base = Url::parse(manifest_url)
        .map_err(|e| UpdaterError::InvalidUrl(format!("{manifest_url}：{e}")))?;
    let parsed = parse_manifest(value, &base)?;
    select_from_candidates(config, None, &parsed)
}

/// 后续阶段（download / prepare_install）复核策略所需的策略快照字段。
pub(crate) struct UpdateGateInfo<'a> {
    pub rollout: Option<&'a RolloutSummary>,
    pub freeze_reason: Option<&'a str>,
    pub min_supported_version: Option<&'a str>,
    pub yanked_versions: &'a [String],
    pub rollback_to: Option<&'a str>,
    pub latest: &'a str,
}

/// 下载/安装阶段复核灰度、冻结、撤版策略；通过时返回本次生效的安装 ID。
pub(crate) fn validate_update_gate(
    config: &UpdaterConfig,
    gate: UpdateGateInfo<'_>,
) -> Result<String, UpdaterError> {
    let current_text = config.current_version_str();
    let current = Version::parse(current_text.trim_start_matches('v'))
        .map_err(|_| UpdaterError::InvalidVersion(current_text.clone()))?;
    let state_file = config.state_file();
    let install_id = resolve_install_id(&state_file, config.install_id.as_deref())?;

    if let Some(summary) = gate.rollout {
        let eval = summary.policy.evaluate(
            &install_id,
            &current,
            config.channel,
            config.rollout_cohort.as_deref(),
        );
        if !eval.eligible {
            let reason = eval.reason.unwrap_or_else(|| "未命中灰度发布".to_string());
            return Err(UpdaterError::NotInRollout {
                reason,
                bucket: eval.bucket,
                percentage: eval.policy.percentage,
            });
        }
    }

    if let Some(reason) = gate.freeze_reason {
        let min_supported = gate
            .min_supported_version
            .and_then(|s| Version::parse(s.trim_start_matches('v')).ok());
        let target = Version::parse(gate.latest.trim_start_matches('v')).ok();
        let allowed = match (min_supported, target) {
            (Some(min_v), Some(target_v)) => {
                current.cmp_precedence(&min_v).is_lt()
                    && target_v.cmp_precedence(&min_v).is_ge()
                    && target_v.cmp_precedence(&current).is_gt()
            }
            _ => false,
        };
        if !allowed {
            return Err(UpdaterError::UpdateFrozen {
                reason: reason.to_string(),
            });
        }
    }

    if version_matches_list(&current, gate.yanked_versions) {
        return Err(UpdaterError::VersionYanked {
            version: current.to_string(),
            rollback_to: gate.rollback_to.map(str::to_string),
            message: format!(
                "当前版本 {current} 位于 manifest yanked_versions 中，拒绝继续下载/安装"
            ),
        });
    }
    if let Ok(target_v) = Version::parse(gate.latest.trim_start_matches('v'))
        && version_matches_list(&target_v, gate.yanked_versions)
    {
        return Err(UpdaterError::VersionYanked {
            version: target_v.to_string(),
            rollback_to: gate.rollback_to.map(str::to_string),
            message: format!("目标版本 {target_v} 位于 manifest yanked_versions 中，拒绝下载/安装"),
        });
    }
    Ok(install_id)
}

fn effective_rollout(global: &ManifestPolicy, cands: &[&Candidate]) -> Option<RolloutPolicy> {
    cands
        .iter()
        .find_map(|c| c.policy.rollout.clone())
        .or_else(|| global.rollout.clone())
}

fn effective_min_supported(global: &ManifestPolicy, cands: &[&Candidate]) -> Option<String> {
    cands
        .iter()
        .find_map(|c| c.policy.min_supported_version.clone())
        .or_else(|| global.min_supported_version.clone())
}

fn collect_freeze_policies<'a>(
    global: &'a ManifestPolicy,
    cands: &[&'a Candidate],
) -> Vec<&'a FreezePolicy> {
    let mut out: Vec<&FreezePolicy> = Vec::new();
    if let Some(f) = &global.freeze {
        out.push(f);
    }
    for c in cands {
        if let Some(f) = &c.policy.freeze
            && !out.contains(&f)
        {
            out.push(f);
        }
    }
    out
}

fn freeze_block_info(
    freezes: &[&FreezePolicy],
    rollout: Option<&RolloutPolicy>,
    channel: Channel,
    target: &Version,
) -> Option<(String, Vec<String>, Vec<String>)> {
    let mut reasons: Vec<String> = Vec::new();
    let mut channels: Vec<String> = Vec::new();
    let mut versions: Vec<String> = Vec::new();
    for f in freezes {
        if f.is_active(channel, target) {
            reasons.push(f.block_reason(channel, target));
            for label in f.channel_labels() {
                if !channels.contains(&label) {
                    channels.push(label);
                }
            }
            for label in f.version_labels() {
                if !versions.contains(&label) {
                    versions.push(label);
                }
            }
        }
    }
    if let Some(r) = rollout
        && r.freeze
    {
        let reason = r
            .reason
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "灰度发布已暂停（rollout.freeze=true）".to_string());
        reasons.push(reason);
        let ch: Vec<String> = if r.channels.is_empty() {
            vec!["all".to_string()]
        } else {
            r.channels.iter().map(|c| c.as_str().to_string()).collect()
        };
        for label in ch {
            if !channels.contains(&label) {
                channels.push(label);
            }
        }
        let ver: Vec<String> = match (&r.min_version, &r.max_version) {
            (None, None) => vec!["all".to_string()],
            (min, max) => {
                let mut v = Vec::new();
                if let Some(min) = min {
                    v.push(format!(">={min}"));
                }
                if let Some(max) = max {
                    v.push(format!("<={max}"));
                }
                v
            }
        };
        for label in ver {
            if !versions.contains(&label) {
                versions.push(label);
            }
        }
    }
    if reasons.is_empty() {
        None
    } else {
        Some((reasons.join("；"), channels, versions))
    }
}

fn select_from_candidates(
    config: &UpdaterConfig,
    http: Option<(&reqwest::blocking::Client, Option<&CancelToken>)>,
    parsed: &ParsedManifest,
) -> Result<CheckOutcome, UpdaterError> {
    let current_text = config.current_version_str();
    let current_version = Version::parse(current_text.trim_start_matches('v'))
        .map_err(|_| UpdaterError::InvalidVersion(current_text.clone()))?;
    let global = &parsed.global;
    let candidates = &parsed.candidates;
    let state_file = config.state_file();
    let install_id = resolve_install_id(&state_file, config.install_id.as_deref())?;
    let state = UpdaterState::load_lossy(&state_file);

    // 汇总全清单的撤版列表与推荐回滚版本（全局 + 各候选）。
    let mut yanked_versions: Vec<String> = global.yanked_versions.clone();
    for c in candidates {
        for v in &c.policy.yanked_versions {
            if !yanked_versions.contains(v) {
                yanked_versions.push(v.clone());
            }
        }
    }
    let rollback_to = global
        .rollback_to
        .clone()
        .or_else(|| candidates.iter().find_map(|c| c.policy.rollback_to.clone()));

    // 1) 当前版本被撤回：拒绝继续使用并给出回滚指令（即使有更高版本也不继续升级）。
    if version_matches_list(&current_version, &yanked_versions) {
        let directive =
            build_rollback_directive(&current_version, yanked_versions, rollback_to, &state);
        return Ok(CheckOutcome::RollbackRequired(directive));
    }

    let mut eligible: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| !c.draft)
        .filter(|c| match config.channel {
            Channel::Stable => {
                !c.prerelease && c.version.pre.is_empty() && c.channel_hint != Some(Channel::Beta)
            }
            Channel::Beta => true,
        })
        .filter(|c| !version_matches_list(&c.version, &yanked_versions))
        .collect();

    if eligible.is_empty() {
        return Ok(CheckOutcome::UpToDate);
    }

    eligible.sort_by(|a, b| a.version.cmp_precedence(&b.version));
    let top_version = eligible
        .last()
        .map(|c| c.version.clone())
        .ok_or_else(|| UpdaterError::InvalidManifest("候选版本为空".to_string()))?;

    // 先比版本再选产物：已是最新/当前更新时不报 NoCompatibleArtifact，也不发 sidecar 请求。
    if top_version.cmp_precedence(&current_version).is_le() {
        return Ok(CheckOutcome::UpToDate);
    }

    // 同一最高版本可能有多个按平台拆分的 manifest 条目。
    let top_cands: Vec<&Candidate> = eligible
        .iter()
        .filter(|c| c.version.cmp_precedence(&top_version).is_eq())
        .copied()
        .collect();

    let mut target_version = top_version.clone();
    let mut target_cands: Vec<&Candidate> = top_cands.clone();
    let mut freeze_reason: Option<String> = None;

    // 2) 冻结评估（含 rollout.freeze 暂停标记）。
    let top_freezes = collect_freeze_policies(global, &top_cands);
    let top_rollout = effective_rollout(global, &top_cands);
    let top_min_supported = effective_min_supported(global, &top_cands);
    if let Some((reason, frozen_channels, frozen_versions)) = freeze_block_info(
        &top_freezes,
        top_rollout.as_ref(),
        config.channel,
        &top_version,
    ) {
        let min_ok = top_min_supported
            .as_deref()
            .and_then(|s| Version::parse(s.trim_start_matches('v')).ok())
            .is_some_and(|min_v| current_version.cmp_precedence(&min_v).is_lt());
        if min_ok {
            let min_v = Version::parse(
                top_min_supported
                    .as_deref()
                    .unwrap_or("0.0.0")
                    .trim_start_matches('v'),
            )
            .map_err(|_| UpdaterError::InvalidManifest("min_supported_version 非法".to_string()))?;
            // 低于最低安全版本：允许升级到不低于该值的最低可用版本（绝不降级）。
            let chosen = eligible.iter().copied().find(|c| {
                c.version.cmp_precedence(&current_version).is_gt()
                    && c.version.cmp_precedence(&min_v).is_ge()
            });
            if let Some(chosen_cand) = chosen {
                let chosen_version = chosen_cand.version.clone();
                let chosen_cands: Vec<&Candidate> = eligible
                    .iter()
                    .copied()
                    .filter(|c| c.version.cmp_precedence(&chosen_version).is_eq())
                    .collect();
                let chosen_freezes = collect_freeze_policies(global, &chosen_cands);
                let chosen_rollout = effective_rollout(global, &chosen_cands);
                let chosen_frozen = freeze_block_info(
                    &chosen_freezes,
                    chosen_rollout.as_ref(),
                    config.channel,
                    &chosen_version,
                );
                let combined = match chosen_frozen {
                    Some((chosen_reason, _, _)) => format!("{reason}；{chosen_reason}"),
                    None => reason,
                };
                freeze_reason = Some(format!(
                    "{combined}（安全升级例外：当前版本 {current_version} 低于最低支持版本 {min_v}，允许升级到 {chosen_version}）"
                ));
                target_version = chosen_version;
                target_cands = chosen_cands;
            } else {
                return Ok(CheckOutcome::Frozen(UpdateBlocked {
                    current: current_version.to_string(),
                    latest: Some(top_version.to_string()),
                    channel: config.channel,
                    reason: format!(
                        "{reason}；当前版本 {current_version} 低于最低支持版本 {min_v}，但清单中没有可用的安全升级版本"
                    ),
                    frozen_channels,
                    frozen_versions,
                    min_supported_version: top_min_supported,
                }));
            }
        } else {
            return Ok(CheckOutcome::Frozen(UpdateBlocked {
                current: current_version.to_string(),
                latest: Some(top_version.to_string()),
                channel: config.channel,
                reason,
                frozen_channels,
                frozen_versions,
                min_supported_version: top_min_supported,
            }));
        }
    }

    // 3) 灰度评估（channels / min_version / max_version / cohorts / 百分比分桶）。
    let target_rollout_policy = effective_rollout(global, &target_cands);
    let mut rollout_summary: Option<RolloutSummary> = None;
    if let Some(policy) = &target_rollout_policy {
        let summary = policy.evaluate(
            &install_id,
            &current_version,
            config.channel,
            config.rollout_cohort.as_deref(),
        );
        if !summary.eligible {
            let reason = summary
                .reason
                .clone()
                .unwrap_or_else(|| "未命中灰度发布".to_string());
            return Ok(CheckOutcome::NotInRollout(NotInRollout {
                current: current_version.to_string(),
                latest: target_version.to_string(),
                channel: config.channel,
                bucket: summary.bucket,
                percentage: summary.policy.percentage,
                salt: summary.policy.salt.clone(),
                cohort: config.rollout_cohort.clone(),
                reason,
            }));
        }
        rollout_summary = Some(summary);
    }

    let target_platform = config.platform_name();
    let target_arch = config.arch_name();
    let mut chosen: Option<(&Candidate, RawArtifact, Url)> = None;
    for cand in &target_cands {
        if let Some((raw, url)) = pick_artifact_for_target(&cand.artifacts, config)? {
            chosen = Some((*cand, raw, url));
            break;
        }
    }

    let Some((cand, raw_artifact, artifact_url)) = chosen else {
        return Err(UpdaterError::NoCompatibleArtifact {
            version: target_version.to_string(),
            platform: target_platform,
            arch: target_arch,
        });
    };

    let mut sig_fields = SigFields {
        sig: raw_artifact.signature.clone(),
        sig_url: raw_artifact.signature_url.clone(),
    };
    let sha256 = match &raw_artifact.sha256 {
        Some(h) => normalize_sha256(h).ok_or_else(|| UpdaterError::InvalidSha256(h.clone()))?,
        None => {
            if let Some((client, cancel)) = http {
                resolve_missing_sha256(
                    config,
                    client,
                    &endpoint_url(config)?,
                    cand,
                    &raw_artifact,
                    cancel,
                    &mut sig_fields,
                )?
                .ok_or_else(|| UpdaterError::MissingSha256 {
                    artifact: raw_artifact.name.clone(),
                })?
            } else {
                return Err(UpdaterError::MissingSha256 {
                    artifact: raw_artifact.name.clone(),
                });
            }
        }
    };

    // signature_url 若为相对路径（如 `/sig` 或 `sig`），相对产物 URL 解析为绝对 URL。
    if let Some(su) = &sig_fields.sig_url
        && !su.starts_with("http://")
        && !su.starts_with("https://")
        && let Ok(abs) = artifact_url.join(su)
    {
        sig_fields.sig_url = Some(abs.to_string());
    }

    // manifest 的 `signature` 若本身是 URL 或 `.sig`/`.minisig` 相对路径，归一为 `signature_url`。
    if let Some(sig) = &sig_fields.sig
        && is_signature_locator(sig)
    {
        let resolved = artifact_url
            .join(sig)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| sig.clone());
        sig_fields.sig_url = Some(resolved);
        sig_fields.sig = None;
    }

    Ok(CheckOutcome::UpdateAvailable(UpdateAvailable {
        current: current_version.to_string(),
        latest: target_version.to_string(),
        notes: cand.notes.clone().filter(|s| !s.trim().is_empty()),
        url: artifact_url.to_string(),
        sha256,
        size: raw_artifact.size.unwrap_or(0),
        channel: config.channel,
        signature: sig_fields.sig,
        signature_url: sig_fields.sig_url,
        asset_name: Some(raw_artifact.name),
        prerelease: cand.prerelease,
        rollout: rollout_summary,
        min_supported_version: effective_min_supported(global, &target_cands),
        freeze_reason,
        yanked_versions,
        rollback_to,
    }))
}

fn is_signature_locator(s: &str) -> bool {
    let t = s.trim();
    if t.starts_with("http://") || t.starts_with("https://") {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    !t.contains('\n')
        && t.len() <= 512
        && (lower.ends_with(".sig") || lower.ends_with(".minisig"))
        && !t.contains(' ')
}

fn resolve_missing_sha256(
    config: &UpdaterConfig,
    client: &reqwest::blocking::Client,
    endpoint: &Url,
    cand: &Candidate,
    artifact: &RawArtifact,
    cancel: Option<&CancelToken>,
    sig_fields: &mut SigFields,
) -> Result<Option<String>, UpdaterError> {
    if let Some(gh) = &cand.github {
        if let Some(vj_url) = &gh.version_json_url
            && let Ok(bytes) = get_bounded_bytes(
                client,
                config,
                endpoint,
                BoundedGet {
                    url: vj_url,
                    max_bytes: config.max_manifest_bytes,
                    context: "release version.json 资产",
                    accept: "application/json",
                    timeout: config.request_timeout,
                },
                cancel,
            )
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some((sha, sig, sig_url)) =
                sha_from_version_json_value(&val, vj_url, &artifact.name, config)
        {
            if sig_fields.sig.is_none() {
                sig_fields.sig = sig;
            }
            if sig_fields.sig_url.is_none() {
                sig_fields.sig_url = sig_url.or_else(|| {
                    gh.signature_assets
                        .get(&artifact.name)
                        .map(|u| u.to_string())
                });
            }
            if let Some(h) = sha {
                return Ok(Some(h));
            }
        }

        if let Some(sha_url) = gh.sha256_assets.get(&artifact.name)
            && let Ok(bytes) = get_bounded_bytes(
                client,
                config,
                endpoint,
                BoundedGet {
                    url: sha_url,
                    max_bytes: config.max_manifest_bytes,
                    context: "产物 .sha256 sidecar",
                    accept: "text/plain, */*",
                    timeout: config.request_timeout,
                },
                cancel,
            )
            && let Ok(text) = std::str::from_utf8(&bytes)
            && let Some(h) = parse_single_sha256(text)
        {
            if sig_fields.sig_url.is_none() {
                sig_fields.sig_url = gh
                    .signature_assets
                    .get(&artifact.name)
                    .map(|u| u.to_string());
            }
            return Ok(Some(h));
        }

        if let Some(sums_url) = &gh.sha256_sums_url
            && let Ok(bytes) = get_bounded_bytes(
                client,
                config,
                endpoint,
                BoundedGet {
                    url: sums_url,
                    max_bytes: config.max_manifest_bytes,
                    context: "release SHA256SUMS",
                    accept: "text/plain, */*",
                    timeout: config.request_timeout,
                },
                cancel,
            )
            && let Ok(text) = std::str::from_utf8(&bytes)
        {
            let map = parse_sha256sums(text);
            let base_name = artifact.name.rsplit('/').next().unwrap_or(&artifact.name);
            if let Some(h) = map.get(&artifact.name).or_else(|| map.get(base_name)) {
                if sig_fields.sig_url.is_none() {
                    sig_fields.sig_url = gh
                        .signature_assets
                        .get(&artifact.name)
                        .map(|u| u.to_string());
                }
                return Ok(Some(h.clone()));
            }
        }

        if sig_fields.sig_url.is_none()
            && sig_fields.sig.is_none()
            && let Some(sig_u) = gh.signature_assets.get(&artifact.name)
        {
            sig_fields.sig_url = Some(sig_u.to_string());
        }
    }

    let artifact_url = Url::parse(&artifact.url)
        .map_err(|e| UpdaterError::InvalidUrl(format!("{}：{e}", artifact.url)))?;
    let mut sidecar_url = artifact_url.clone();
    sidecar_url.set_path(&format!("{}.sha256", artifact_url.path()));
    sidecar_url.set_query(artifact_url.query());
    if let Ok(Some(bytes)) = get_optional_sidecar(
        client,
        config,
        endpoint,
        &sidecar_url,
        config.max_manifest_bytes,
        cancel,
    ) && let Ok(text) = std::str::from_utf8(&bytes)
        && let Some(h) = parse_single_sha256(text)
    {
        return Ok(Some(h));
    }

    Ok(None)
}

fn sha_from_version_json_value(
    val: &serde_json::Value,
    vj_url: &Url,
    asset_name: &str,
    _config: &UpdaterConfig,
) -> Option<(Option<String>, Option<String>, Option<String>)> {
    let candidates = collect_raw_artifacts(val, vj_url);
    let base = asset_name.rsplit('/').next().unwrap_or(asset_name);
    for a in candidates {
        let a_base = a.name.rsplit('/').next().unwrap_or(&a.name);
        if a.name == asset_name || a_base == base {
            let sig_url = a
                .signature_url
                .map(|s| resolve_url(vj_url, &s).map(|u| u.to_string()).unwrap_or(s));
            return Some((
                a.sha256.and_then(|s| normalize_sha256(&s)),
                a.signature,
                sig_url,
            ));
        }
    }
    None
}

fn parse_candidate_list(
    arr: &[serde_json::Value],
    endpoint: &Url,
) -> Result<Vec<Candidate>, UpdaterError> {
    let mut out = Vec::new();
    for item in arr {
        match candidate_from_object(item, endpoint) {
            Ok(c) => out.push(c),
            Err(UpdaterError::InvalidManifest(_)) | Err(UpdaterError::InvalidVersion(_)) => {
                // 列表中个别非发布/无版本号对象跳过；全列无效时统一报错。
            }
            Err(e) => return Err(e),
        }
    }
    if arr.is_empty() {
        return Ok(Vec::new());
    }
    if out.is_empty() {
        return Err(UpdaterError::InvalidManifest(
            "列表响应中没有任何含合法 semver 版本号的条目".to_string(),
        ));
    }
    Ok(out)
}

fn parse_manifest(
    value: &serde_json::Value,
    endpoint: &Url,
) -> Result<ParsedManifest, UpdaterError> {
    match value {
        serde_json::Value::Array(arr) => Ok(ParsedManifest {
            global: ManifestPolicy::default(),
            candidates: parse_candidate_list(arr, endpoint)?,
        }),
        serde_json::Value::Object(obj) => {
            if let Some(list) = obj.get("releases").and_then(serde_json::Value::as_array) {
                let global = ManifestPolicy::from_object(obj)?;
                let candidates = parse_candidate_list(list, endpoint)?;
                return Ok(ParsedManifest { global, candidates });
            }
            let policy = ManifestPolicy::from_object(obj)?;
            let mut candidate = candidate_from_object(value, endpoint)?;
            // 单对象清单：策略统一由 global 承载，避免重复/歧义。
            candidate.policy = ManifestPolicy::default();
            Ok(ParsedManifest {
                global: policy,
                candidates: vec![candidate],
            })
        }
        _ => Err(UpdaterError::InvalidManifest(
            "manifest 顶层必须是 JSON object 或 array".to_string(),
        )),
    }
}

fn str_field<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    names: &[&str],
) -> Option<&'a str> {
    for n in names {
        if let Some(s) = obj.get(*n).and_then(serde_json::Value::as_str) {
            return Some(s);
        }
    }
    None
}

fn bool_field(obj: &serde_json::Map<String, serde_json::Value>, name: &str) -> Option<bool> {
    obj.get(name).and_then(serde_json::Value::as_bool)
}

fn u64_field(obj: &serde_json::Map<String, serde_json::Value>, names: &[&str]) -> Option<u64> {
    for n in names {
        if let Some(v) = obj.get(*n) {
            if let Some(u) = v.as_u64() {
                return Some(u);
            }
            if let Some(s) = v.as_str()
                && let Ok(parsed) = s.trim().parse::<u64>()
            {
                return Some(parsed);
            }
        }
    }
    None
}

fn parse_version_text(raw: &str) -> Result<Version, UpdaterError> {
    let t = raw.trim();
    let stripped = t
        .strip_prefix('v')
        .or_else(|| t.strip_prefix('V'))
        .unwrap_or(t);
    Version::parse(stripped).map_err(|_| UpdaterError::InvalidVersion(raw.to_string()))
}

fn candidate_from_object(
    value: &serde_json::Value,
    endpoint: &Url,
) -> Result<Candidate, UpdaterError> {
    let obj = value.as_object().ok_or_else(|| {
        UpdaterError::InvalidManifest("manifest 条目必须是 JSON object".to_string())
    })?;
    let policy = ManifestPolicy::from_object(obj)?;

    if let Some(tag) = str_field(obj, &["tag_name"]) {
        let version = parse_version_text(tag)?;
        let draft = bool_field(obj, "draft").unwrap_or(false);
        let channel_hint = str_field(obj, &["channel"]).and_then(|s| Channel::parse(s).ok());
        let prerelease = bool_field(obj, "prerelease").unwrap_or(false)
            || !version.pre.is_empty()
            || channel_hint == Some(Channel::Beta);
        let notes = str_field(obj, &["body", "notes", "releaseNotes"]).map(str::to_string);

        if let Some(assets) = obj.get("assets").and_then(serde_json::Value::as_array) {
            let mut gh = GitHubSidecarRefs::default();
            let mut signature_assets: BTreeMap<String, Url> = BTreeMap::new();
            for a in assets {
                let Some(ao) = a.as_object() else { continue };
                let Some(name) = str_field(ao, &["name"]) else {
                    continue;
                };
                let url_str = str_field(ao, &["browser_download_url", "url"]).unwrap_or("");
                if url_str.is_empty() {
                    continue;
                }
                let url = resolve_url(endpoint, url_str)?;
                let lower = name.to_ascii_lowercase();
                if lower == "version.json" {
                    gh.version_json_url = Some(url);
                } else if lower == "sha256sums" || lower == "sha256sums.txt" {
                    gh.sha256_sums_url = Some(url);
                } else if let Some(stem) = name.strip_suffix(".sha256") {
                    gh.sha256_assets.insert(stem.to_string(), url);
                } else if let Some(stem) = name.strip_suffix(".minisig") {
                    signature_assets
                        .entry(stem.to_string())
                        .or_insert_with(|| url.clone());
                } else if let Some(stem) = name.strip_suffix(".sig") {
                    signature_assets
                        .entry(stem.to_string())
                        .or_insert_with(|| url.clone());
                }
            }
            gh.signature_assets = signature_assets.clone();

            let mut artifacts = Vec::new();
            for a in assets {
                let Some(ao) = a.as_object() else { continue };
                let Some(name) = str_field(ao, &["name"]) else {
                    continue;
                };
                if is_sidecar_or_metadata_name(name) {
                    continue;
                }
                let url_str = str_field(ao, &["browser_download_url", "url"]).unwrap_or("");
                if url_str.is_empty() {
                    continue;
                }
                let url = resolve_url(endpoint, url_str)?;
                let size = u64_field(ao, &["size", "bytes"]);
                let digest_sha = str_field(ao, &["digest"]).and_then(normalize_sha256);
                let sha256 = str_field(ao, &["sha256"])
                    .map(str::to_string)
                    .or(digest_sha);
                let signature = str_field(ao, &["signature"]).map(str::to_string);
                let signature_url = str_field(ao, &["signature_url", "signatureUrl"])
                    .map(str::to_string)
                    .or_else(|| gh.signature_assets.get(name).map(|u| u.to_string()));
                let kind = str_field(ao, &["kind", "type"]).map(str::to_string);
                artifacts.push(RawArtifact {
                    name: name.to_string(),
                    url: url.to_string(),
                    size,
                    sha256,
                    signature,
                    signature_url,
                    kind,
                    platform: str_field(ao, &["platform", "os"]).map(normalize_platform),
                    arch: str_field(ao, &["arch"]).map(normalize_arch),
                    map_key: None,
                });
            }
            if artifacts.is_empty() && obj.get("url").is_some() {
                artifacts = collect_raw_artifacts(value, endpoint);
            }

            return Ok(Candidate {
                version,
                prerelease,
                draft,
                notes,
                channel_hint,
                artifacts,
                github: Some(gh),
                policy,
            });
        }

        let artifacts = collect_raw_artifacts(value, endpoint);
        return Ok(Candidate {
            version,
            prerelease,
            draft,
            notes,
            channel_hint,
            artifacts,
            github: None,
            policy,
        });
    }

    let version_raw = str_field(obj, &["version", "latest", "tag"]).ok_or_else(|| {
        UpdaterError::InvalidManifest("清单缺少 version 或 tag_name 字段".to_string())
    })?;
    let version = parse_version_text(version_raw)?;
    let channel_hint = str_field(obj, &["channel"]).and_then(|s| Channel::parse(s).ok());
    let prerelease = bool_field(obj, "prerelease").unwrap_or(false)
        || !version.pre.is_empty()
        || channel_hint == Some(Channel::Beta);
    let draft = bool_field(obj, "draft").unwrap_or(false);
    let notes = str_field(obj, &["notes", "body", "releaseNotes"]).map(str::to_string);

    let base_url = if let Some(u) = obj.get("base_url").and_then(|v| v.as_str()) {
        endpoint
            .join(u)
            .map_err(|e| UpdaterError::InvalidUrl(format!("base_url {u}：{e}")))?
    } else {
        endpoint.clone()
    };
    let entry_platform = str_field(obj, &["platform", "os"]).map(normalize_platform);
    let entry_arch = str_field(obj, &["arch"]).map(normalize_arch);
    let artifacts = collect_raw_artifacts(value, &base_url)
        .into_iter()
        .map(|mut a| {
            if a.platform.is_none() {
                a.platform = entry_platform.clone();
            }
            if a.arch.is_none() {
                a.arch = entry_arch.clone();
            }
            a
        })
        .collect();

    Ok(Candidate {
        version,
        prerelease,
        draft,
        notes,
        channel_hint,
        artifacts,
        github: None,
        policy,
    })
}

fn resolve_url(base: &Url, raw: &str) -> Result<Url, UpdaterError> {
    let t = raw.trim();
    if let Ok(abs) = Url::parse(t) {
        return Ok(abs);
    }
    base.join(t).map_err(|e| {
        UpdaterError::InvalidUrl(format!(
            "无法解析相对 URL `{raw}`（基准 {}）：{e}",
            base.as_str()
        ))
    })
}

fn is_sidecar_or_metadata_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".sha256")
        || lower.ends_with(".sha256sum")
        || lower.ends_with(".sig")
        || lower.ends_with(".minisig")
        || lower.ends_with(".asc")
        || lower.ends_with(".json")
        || lower.ends_with(".txt")
        || lower.ends_with(".dmg")
        || lower.ends_with(".msi")
        || lower.ends_with(".deb")
        || lower.ends_with(".rpm")
        || lower.ends_with(".flatpak")
        || lower.ends_with(".pkg")
        || lower.ends_with("-setup.exe")
}

fn is_supported_payload(a: &RawArtifact) -> bool {
    if is_sidecar_or_metadata_name(&a.name) {
        return false;
    }
    if let Some(kind) = &a.kind {
        let kl = kind.to_ascii_lowercase();
        if kl.contains("installer")
            || kl == "msi-wix"
            || kl == "nsis-exe"
            || kl == "dmg"
            || kl == "deb"
        {
            return false;
        }
    }
    true
}

fn infer_platform_from_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(['-', '_', '.', '/'])
        .filter(|s| !s.is_empty())
        .collect();
    for t in &tokens {
        match *t {
            "windows" | "win64" | "win32" => return Some("windows".to_string()),
            "macos" | "darwin" | "osx" => return Some("macos".to_string()),
            "linux" => return Some("linux".to_string()),
            _ => {}
        }
    }
    None
}

fn infer_arch_from_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("x86_64") || lower.contains("amd64") {
        return Some("x86_64".to_string());
    }
    let tokens: Vec<&str> = lower
        .split(['-', '_', '.', '/'])
        .filter(|s| !s.is_empty())
        .collect();
    for t in &tokens {
        match *t {
            "x64" => return Some("x86_64".to_string()),
            "arm64" | "aarch64" => return Some("arm64".to_string()),
            _ => {}
        }
    }
    None
}

fn collect_raw_artifacts(value: &serde_json::Value, base_url: &Url) -> Vec<RawArtifact> {
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };

    // 顶层平铺单产物：{"version":..., "url":..., "sha256":...}
    // 注意排除 GitHub Release 对象的顶层 API `url` 字段。
    let has_container = obj.get("artifacts").is_some()
        || obj.get("platforms").is_some()
        || obj.get("files").is_some();
    let is_release_object = obj.get("tag_name").is_some() || obj.get("assets").is_some();
    if !has_container
        && !is_release_object
        && let Some(url_str) = str_field(obj, &["url", "download_url", "downloadUrl"])
    {
        let name = str_field(obj, &["asset_name", "filename"])
            .map(str::to_string)
            .or_else(|| {
                url_str
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "bosk-update".to_string());
        let resolved = resolve_url(base_url, url_str)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| url_str.to_string());
        return vec![RawArtifact {
            name,
            url: resolved,
            size: u64_field(obj, &["size", "bytes"]),
            sha256: str_field(obj, &["sha256", "sha256Hex"]).map(str::to_string),
            signature: str_field(obj, &["signature"]).map(str::to_string),
            signature_url: str_field(obj, &["signature_url", "signatureUrl"]).map(str::to_string),
            kind: str_field(obj, &["kind", "format", "type"]).map(str::to_string),
            platform: str_field(obj, &["platform", "os"]).map(normalize_platform),
            arch: str_field(obj, &["arch"]).map(normalize_arch),
            map_key: None,
        }];
    }

    let container = obj
        .get("artifacts")
        .or_else(|| obj.get("platforms"))
        .or_else(|| obj.get("files"));
    let mut out = Vec::new();
    let Some(container) = container else {
        return out;
    };

    match container {
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Some(ao) = item.as_object() {
                    let raw_url = str_field(
                        ao,
                        &["url", "download_url", "downloadUrl", "browser_download_url"],
                    );
                    let name = str_field(ao, &["name", "filename", "file"])
                        .map(str::to_string)
                        .or_else(|| raw_url.and_then(|u| u.rsplit('/').next().map(str::to_string)))
                        .unwrap_or_default();
                    let resolved_url = match raw_url {
                        Some(u) => resolve_url(base_url, u)
                            .map(|x| x.to_string())
                            .unwrap_or_else(|_| u.to_string()),
                        None if !name.is_empty() => resolve_url(base_url, &name)
                            .map(|x| x.to_string())
                            .unwrap_or_default(),
                        None => String::new(),
                    };
                    if resolved_url.is_empty() {
                        continue;
                    }
                    out.push(RawArtifact {
                        name,
                        url: resolved_url,
                        size: u64_field(ao, &["size", "bytes"]),
                        sha256: str_field(ao, &["sha256", "sha256Hex"]).map(str::to_string),
                        signature: str_field(ao, &["signature"]).map(str::to_string),
                        signature_url: str_field(ao, &["signature_url", "signatureUrl"])
                            .map(str::to_string),
                        kind: str_field(ao, &["kind", "format", "type"]).map(str::to_string),
                        platform: str_field(ao, &["platform", "os"]).map(normalize_platform),
                        arch: str_field(ao, &["arch"]).map(normalize_arch),
                        map_key: None,
                    });
                } else if let Some(u) = item.as_str() {
                    let resolved_url = resolve_url(base_url, u)
                        .map(|x| x.to_string())
                        .unwrap_or_else(|_| u.to_string());
                    let name = u.rsplit('/').next().unwrap_or("bosk-update").to_string();
                    out.push(RawArtifact {
                        name,
                        url: resolved_url,
                        size: None,
                        sha256: None,
                        signature: None,
                        signature_url: None,
                        kind: None,
                        platform: None,
                        arch: None,
                        map_key: None,
                    });
                }
            }
        }
        serde_json::Value::Object(map) => {
            for (key, entry) in map {
                let (mut platform, mut arch) =
                    (infer_platform_from_text(key), infer_arch_from_text(key));
                match entry {
                    serde_json::Value::String(u_str) => {
                        let url = resolve_url(base_url, u_str)
                            .map(|x| x.to_string())
                            .unwrap_or_else(|_| u_str.to_string());
                        let name = u_str
                            .rsplit('/')
                            .next()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(key)
                            .to_string();
                        out.push(RawArtifact {
                            name,
                            url,
                            size: None,
                            sha256: None,
                            signature: None,
                            signature_url: None,
                            kind: None,
                            platform: platform.take(),
                            arch: arch.take(),
                            map_key: Some(key.clone()),
                        });
                    }
                    serde_json::Value::Object(eo) => {
                        if let Some(p) = str_field(eo, &["platform", "os"]) {
                            platform = Some(normalize_platform(p));
                        }
                        if let Some(a) = str_field(eo, &["arch"]) {
                            arch = Some(normalize_arch(a));
                        }
                        let url_str =
                            str_field(eo, &["url", "download_url", "browser_download_url"]);
                        let name = str_field(eo, &["name", "filename"])
                            .map(str::to_string)
                            .or_else(|| {
                                url_str.and_then(|u| u.rsplit('/').next().map(str::to_string))
                            })
                            .unwrap_or_else(|| key.clone());
                        let url = match url_str {
                            Some(u) => resolve_url(base_url, u)
                                .map(|x| x.to_string())
                                .unwrap_or_else(|_| u.to_string()),
                            None => resolve_url(base_url, &name)
                                .map(|x| x.to_string())
                                .unwrap_or_default(),
                        };
                        if url.is_empty() {
                            continue;
                        }
                        out.push(RawArtifact {
                            name,
                            url,
                            size: u64_field(eo, &["size", "bytes"]),
                            sha256: str_field(eo, &["sha256", "sha256Hex"]).map(str::to_string),
                            signature: str_field(eo, &["signature"]).map(str::to_string),
                            signature_url: str_field(eo, &["signature_url", "signatureUrl"])
                                .map(str::to_string),
                            kind: str_field(eo, &["kind", "format", "type"]).map(str::to_string),
                            platform,
                            arch,
                            map_key: Some(key.clone()),
                        });
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    out
}

fn pick_artifact_for_target(
    artifacts: &[RawArtifact],
    config: &UpdaterConfig,
) -> Result<Option<(RawArtifact, Url)>, UpdaterError> {
    let target_platform = config.platform_name();
    let target_arch = config.arch_name();
    let target_label = config.target_label();

    let mut scored: Vec<(i32, usize, &RawArtifact)> = Vec::new();
    for a in artifacts {
        if !is_supported_payload(a) {
            continue;
        }
        let name_or_key = a.map_key.as_deref().unwrap_or(&a.name);
        let a_platform = a
            .platform
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| infer_platform_from_text(&a.name))
            .or_else(|| infer_platform_from_text(name_or_key));
        if let Some(p) = &a_platform
            && normalize_platform(p) != target_platform
        {
            continue;
        }

        let a_arch = a
            .arch
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| infer_arch_from_text(name_or_key))
            .or_else(|| infer_arch_from_text(&a.name));
        if let Some(ar) = &a_arch
            && normalize_arch(ar) != target_arch
        {
            continue;
        }

        let lower = a.name.to_ascii_lowercase();
        let mut score = 0i32;
        if target_platform == "linux" {
            if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
                score += 180;
                if lower.contains("appdir") {
                    score -= 40;
                }
            } else if lower.ends_with(".appimage") {
                score += 120;
            } else if lower.ends_with(".zip") {
                score += 100;
            } else {
                score += 50;
            }
        } else if lower.ends_with(".zip") {
            score += 180;
        } else if lower.ends_with(".tar.gz") {
            score += 100;
        } else {
            score += 40;
        }

        if a.kind.as_deref() == Some("zip-portable") && target_platform == "windows" {
            score += 40;
        }
        if a.map_key.is_some() {
            score += 30;
        }
        if lower.contains(&target_label.to_ascii_lowercase()) {
            score += 50;
        } else if target_arch == "arm64"
            && lower.contains("macos-aarch64")
            && target_platform == "macos"
        {
            score += 45;
        }

        if crate::http::parse_checked_url(&a.url, config.allow_insecure_http).is_err() {
            continue;
        }
        scored.push((score, a.name.len(), a));
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.name.cmp(&b.2.name))
    });
    if let Some((_, _, best)) = scored.first() {
        let url = Url::parse(&best.url)
            .map_err(|e| UpdaterError::InvalidUrl(format!("{}：{e}", best.url)))?;
        return Ok(Some(((*best).clone(), url)));
    }
    Ok(None)
}
