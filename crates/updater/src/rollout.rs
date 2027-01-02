//! 灰度发布、版本冻结、撤版与回滚策略（GitHub issue #47 / `docs/plan.md` §7 Phase 4）。
//!
//! # Manifest 策略字段（均可选）
//!
//! - `rollout`：灰度分批配置。支持布尔值（`true` = 100%，`false` = 0%）或对象：
//!   - `percentage`（`0..=100`，默认 `100`）：按安装 ID 稳定分桶 `0..99`，`bucket < percentage` 命中；
//!   - `salt`（字符串，默认空）：与安装 ID 拼接后做 SHA-256 分桶，换 salt 可重新洗牌；
//!   - `cohorts`（字符串数组，可选）：白名单，安装的 `update.rollout_cohort` 必须在列表内；
//!   - `channels`（`"stable"` / `"beta"` 数组，可选）：白名单，当前通道必须在列表内；
//!   - `min_version` / `max_version`（semver，可选）：只对当前已安装版本在该闭区间内的安装生效；
//!   - `freeze`（布尔，默认 `false`）：暂停灰度发布（命中 `Frozen` 拦截）；
//!   - `reason`（可选说明文本）。
//! - `freeze`：版本冻结。支持布尔值（`true` = 冻结全部，`false` = 不冻结）或对象：
//!   - `all`（布尔）：`true` 冻结全部，`false` 不冻结；
//!   - `channels`（数组，可选）：仅冻结指定通道；
//!   - `versions`（semver 精确版本或比较器范围字符串/数组，可选），例如
//!     `">=0.2.0 <0.3.0"`、`["0.2.0", "0.3.0"]`；
//!   - `reason`（可选冻结原因）。
//!     对象未给出 `all` 且 `channels` / `versions` 均为空时视为冻结全部。
//! - `min_supported_version`：最低安全版本。当前版本低于该值时，即使处于冻结期也允许升级到
//!   不低于该值的最低可用版本；当前版本已达到该值时绝不降级。
//! - `yanked_versions`：已撤回版本列表。当前运行版本命中时检查返回
//!   [`CheckOutcome::RollbackRequired`](crate::CheckOutcome::RollbackRequired)，拒绝继续使用并提供
//!   可用的旧版本备份或手动回滚指引；被撤回的版本也不会再作为升级目标。
//! - `rollback_to`：推荐回退版本（semver）；当前版本被撤回时优先匹配该版本的旧备份。
//!
//! 所有策略均在 `check` / `download` / `apply` 阶段生效；未命中灰度返回 `NotInRollout`，
//! 冻结返回 `Frozen`，被撤回返回 `RollbackRequired`，均不下载、不安装。

use std::path::PathBuf;

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::{config::Channel, error::UpdaterError, hash::sha256_bytes, state::UpdaterState};

/// 灰度分桶总数（桶编号 `0..99`）。
pub const ROLLOUT_BUCKETS: u8 = 100;

/// 按安装 ID + salt 计算稳定灰度分桶（`0..=99`）。
///
/// 算法：`SHA-256("{salt}:{install_id}")` 取前 4 字节大端整数对 100 取模。
/// 同一安装 ID 与 salt 的决策在任意次检查间完全一致。
pub fn rollout_bucket(install_id: &str, salt: &str) -> u8 {
    let digest = sha256_bytes(format!("{salt}:{install_id}").as_bytes());
    let prefix = u32::from_str_radix(&digest[..8], 16).unwrap_or(0);
    (prefix % u32::from(ROLLOUT_BUCKETS)) as u8
}

fn parse_semver_text(raw: &str) -> Result<Version, UpdaterError> {
    let t = raw.trim();
    let stripped = t
        .strip_prefix('v')
        .or_else(|| t.strip_prefix('V'))
        .unwrap_or(t);
    Version::parse(stripped).map_err(|_| UpdaterError::InvalidVersion(raw.to_string()))
}

/// 灰度发布策略（manifest `rollout` 字段解析结果）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutPolicy {
    /// 放量比例 `0..=100`（百分比）。
    pub percentage: u8,
    /// 分桶盐值（与安装 ID 拼接后做 SHA-256）。
    #[serde(default)]
    pub salt: String,
    /// 灰度分组白名单（匹配 `update.rollout_cohort`）；空表示不限制分组。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cohorts: Vec<String>,
    /// 通道白名单（`stable` / `beta`）；空表示不限制通道。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<Channel>,
    /// 当前已安装版本下限（semver，含）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_version: Option<String>,
    /// 当前已安装版本上限（semver，含）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_version: Option<String>,
    /// 是否暂停灰度发布（`true` 时表现为冻结拦截）。
    #[serde(default)]
    pub freeze: bool,
    /// 可选的策略说明/原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl RolloutPolicy {
    /// 从 manifest 的 `rollout` JSON 值解析策略；`false`/`null`/缺失返回 `Ok(None)`。
    pub fn parse_value(value: &serde_json::Value) -> Result<Option<Self>, UpdaterError> {
        use serde_json::Value;
        match value {
            Value::Null => Ok(None),
            Value::Bool(false) => Ok(None),
            Value::Bool(true) => Ok(Some(Self {
                percentage: 100,
                salt: String::new(),
                cohorts: Vec::new(),
                channels: Vec::new(),
                min_version: None,
                max_version: None,
                freeze: false,
                reason: None,
            })),
            Value::Number(n) => {
                let pct = n.as_u64().ok_or_else(|| {
                    UpdaterError::InvalidManifest("rollout.percentage 必须是非负整数".to_string())
                })?;
                if pct > 100 {
                    return Err(UpdaterError::InvalidManifest(format!(
                        "rollout.percentage={pct} 超出 0..=100"
                    )));
                }
                Ok(Some(Self {
                    percentage: pct as u8,
                    ..Self::default_full()
                }))
            }
            Value::Object(obj) => {
                let percentage = match obj.get("percentage") {
                    None | Some(Value::Null) => 100,
                    Some(v) => {
                        let pct = v
                            .as_u64()
                            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                            .ok_or_else(|| {
                                UpdaterError::InvalidManifest(
                                    "rollout.percentage 必须是 0..=100 的整数".to_string(),
                                )
                            })?;
                        if pct > 100 {
                            return Err(UpdaterError::InvalidManifest(format!(
                                "rollout.percentage={pct} 超出 0..=100"
                            )));
                        }
                        pct as u8
                    }
                };
                let salt = match obj.get("salt") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(s)) => s.clone(),
                    Some(_) => {
                        return Err(UpdaterError::InvalidManifest(
                            "rollout.salt 必须是字符串".to_string(),
                        ));
                    }
                };
                let cohorts = parse_string_list(obj.get("cohorts"), "rollout.cohorts")?;
                let channels = parse_channels(obj.get("channels"), "rollout.channels")?;
                let min_version = parse_optional_version(
                    obj.get("min_version").or_else(|| obj.get("minVersion")),
                    "rollout.min_version",
                )?;
                let max_version = parse_optional_version(
                    obj.get("max_version").or_else(|| obj.get("maxVersion")),
                    "rollout.max_version",
                )?;
                if let (Some(min), Some(max)) = (&min_version, &max_version) {
                    let min_v = parse_semver_text(min)?;
                    let max_v = parse_semver_text(max)?;
                    if min_v.cmp_precedence(&max_v).is_gt() {
                        return Err(UpdaterError::InvalidManifest(format!(
                            "rollout.min_version={min} 高于 rollout.max_version={max}"
                        )));
                    }
                }
                let freeze = obj
                    .get("freeze")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let reason = obj
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                Ok(Some(Self {
                    percentage,
                    salt,
                    cohorts,
                    channels,
                    min_version,
                    max_version,
                    freeze,
                    reason,
                }))
            }
            _ => Err(UpdaterError::InvalidManifest(
                "rollout 必须是布尔值或对象".to_string(),
            )),
        }
    }

    fn default_full() -> Self {
        Self {
            percentage: 100,
            salt: String::new(),
            cohorts: Vec::new(),
            channels: Vec::new(),
            min_version: None,
            max_version: None,
            freeze: false,
            reason: None,
        }
    }

    /// 按安装 ID、当前版本、通道与分组评估灰度命中结果（确定性）。
    pub fn evaluate(
        &self,
        install_id: &str,
        current_version: &Version,
        channel: Channel,
        cohort: Option<&str>,
    ) -> RolloutSummary {
        let bucket = rollout_bucket(install_id, &self.salt);
        let mut reasons: Vec<String> = Vec::new();

        if !self.channels.is_empty() && !self.channels.contains(&channel) {
            let names: Vec<&str> = self.channels.iter().map(|c| c.as_str()).collect();
            reasons.push(format!("当前通道 {channel} 不在灰度通道列表 {names:?} 内"));
        }
        if let Some(min) = &self.min_version
            && let Ok(min_v) = parse_semver_text(min)
            && current_version.cmp_precedence(&min_v).is_lt()
        {
            reasons.push(format!("当前版本 {current_version} 低于灰度最低版本 {min}"));
        }
        if let Some(max) = &self.max_version
            && let Ok(max_v) = parse_semver_text(max)
            && current_version.cmp_precedence(&max_v).is_gt()
        {
            reasons.push(format!("当前版本 {current_version} 高于灰度最高版本 {max}"));
        }
        if !self.cohorts.is_empty() {
            match cohort {
                Some(c) if self.cohorts.iter().any(|allowed| allowed == c) => {}
                Some(c) => reasons.push(format!(
                    "当前灰度分组 `{c}` 不在灰度分组列表 {:?} 内",
                    self.cohorts
                )),
                None => reasons.push(format!(
                    "未设置 update.rollout_cohort，不在灰度分组列表 {:?} 内",
                    self.cohorts
                )),
            }
        }
        if bucket >= self.percentage {
            reasons.push(format!(
                "安装 ID 分桶 {bucket} 未命中灰度比例 {}%（salt={:?}）",
                self.percentage, self.salt
            ));
        }

        let eligible = reasons.is_empty();
        RolloutSummary {
            policy: self.clone(),
            bucket,
            eligible,
            cohort: cohort.map(str::to_string),
            reason: if eligible {
                None
            } else {
                Some(reasons.join("；"))
            },
        }
    }
}

/// 单次灰度决策结果（记录在 `UpdateAvailable` / `ApplyPlan` 中供后续阶段复核）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutSummary {
    /// 使用的灰度策略。
    pub policy: RolloutPolicy,
    /// 安装 ID 分桶 `0..=99`。
    pub bucket: u8,
    /// 是否命中可供下载/安装。
    pub eligible: bool,
    /// 决策时的安装分组（`update.rollout_cohort`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cohort: Option<String>,
    /// 未命中原因（命中时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// 版本范围/精确版本匹配器：支持 `*`、精确 `0.2.0`、比较器 `>=`/`>`/`<=`/`<`/`=`（空白或逗号分隔）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionRange {
    spec: String,
    comparators: Vec<Comparator>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Comparator {
    op: CmpOp,
    version: Version,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
}

impl VersionRange {
    /// 解析版本范围表达式（如 `">=0.2.0 <0.3.0"`、`"0.2.0"`、`"*"`）。
    pub fn parse(spec: &str) -> Result<Self, UpdaterError> {
        let raw = spec.trim();
        if raw.is_empty() {
            return Err(UpdaterError::InvalidManifest(
                "freeze.versions 中的版本范围不能为空字符串".to_string(),
            ));
        }
        if raw == "*" || raw.eq_ignore_ascii_case("all") {
            return Ok(Self {
                spec: raw.to_string(),
                comparators: Vec::new(),
            });
        }
        let mut comparators = Vec::new();
        for token in raw
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
        {
            let (op, rest) = if let Some(r) = token.strip_prefix(">=") {
                (CmpOp::Ge, r)
            } else if let Some(r) = token.strip_prefix("<=") {
                (CmpOp::Le, r)
            } else if let Some(r) = token.strip_prefix('>') {
                (CmpOp::Gt, r)
            } else if let Some(r) = token.strip_prefix('<') {
                (CmpOp::Lt, r)
            } else if let Some(r) = token.strip_prefix('=') {
                (CmpOp::Eq, r)
            } else {
                (CmpOp::Eq, token)
            };
            let version = parse_semver_text(rest).map_err(|_| {
                UpdaterError::InvalidManifest(format!("非法版本范围 `{raw}` 中的版本 `{rest}`"))
            })?;
            comparators.push(Comparator { op, version });
        }
        if comparators.is_empty() {
            return Err(UpdaterError::InvalidManifest(format!(
                "非法版本范围 `{raw}`"
            )));
        }
        Ok(Self {
            spec: raw.to_string(),
            comparators,
        })
    }

    /// 原始范围字符串。
    pub fn spec(&self) -> &str {
        &self.spec
    }

    /// 判断版本是否匹配（忽略 build metadata）。
    pub fn matches(&self, version: &Version) -> bool {
        self.comparators.iter().all(|c| {
            let ord = version.cmp_precedence(&c.version);
            match c.op {
                CmpOp::Lt => ord.is_lt(),
                CmpOp::Le => ord.is_le(),
                CmpOp::Gt => ord.is_gt(),
                CmpOp::Ge => ord.is_ge(),
                CmpOp::Eq => ord.is_eq(),
            }
        })
    }
}

/// 版本冻结策略（manifest `freeze` 字段解析结果）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreezePolicy {
    /// 是否冻结全部通道/全部版本。
    pub all: bool,
    /// 仅冻结这些通道（空表示全部通道）。
    pub channels: Vec<Channel>,
    /// 仅冻结命中这些版本的更新（空表示全部版本）。
    pub versions: Vec<VersionRange>,
    /// 冻结原因说明。
    pub reason: Option<String>,
}

impl FreezePolicy {
    /// 从 manifest 的 `freeze` JSON 值解析策略；`false`/`null` 返回 `Ok(None)`。
    pub fn parse_value(value: &serde_json::Value) -> Result<Option<Self>, UpdaterError> {
        use serde_json::Value;
        match value {
            Value::Null | Value::Bool(false) => Ok(None),
            Value::Bool(true) => Ok(Some(Self {
                all: true,
                channels: Vec::new(),
                versions: Vec::new(),
                reason: None,
            })),
            Value::Object(obj) => {
                if let Some(false) = obj.get("all").and_then(Value::as_bool) {
                    return Ok(None);
                }
                let all = obj.get("all").and_then(Value::as_bool).unwrap_or(false);
                let channels = parse_channels(obj.get("channels"), "freeze.channels")?;
                let versions = parse_version_ranges(obj.get("versions"), "freeze.versions")?;
                let reason = obj
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let empty_selectors = channels.is_empty() && versions.is_empty();
                Ok(Some(Self {
                    all: all || empty_selectors,
                    channels,
                    versions,
                    reason,
                }))
            }
            _ => Err(UpdaterError::InvalidManifest(
                "freeze 必须是布尔值或对象".to_string(),
            )),
        }
    }

    /// 该冻结策略是否命中给定通道与目标版本。
    pub fn is_active(&self, channel: Channel, target_version: &Version) -> bool {
        if self.all {
            return true;
        }
        let channel_ok = self.channels.is_empty() || self.channels.contains(&channel);
        let version_ok =
            self.versions.is_empty() || self.versions.iter().any(|r| r.matches(target_version));
        channel_ok && version_ok
    }

    /// 拦截原因（包含冻结原因与规则范围）。
    pub fn block_reason(&self, channel: Channel, target_version: &Version) -> String {
        let head = self
            .reason
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("版本 {target_version} 已冻结（通道 {channel}）"));
        let mut detail = Vec::new();
        if self.all {
            detail.push("范围=全部".to_string());
        } else {
            if !self.channels.is_empty() {
                let names: Vec<&str> = self.channels.iter().map(|c| c.as_str()).collect();
                detail.push(format!("通道={names:?}"));
            }
            if !self.versions.is_empty() {
                let specs: Vec<&str> = self.versions.iter().map(VersionRange::spec).collect();
                detail.push(format!("版本={specs:?}"));
            }
        }
        format!("{head}（{}）", detail.join("，"))
    }

    /// 供状态/结果 JSON 展示的冻结通道列表（全冻结/未限制时为 `["all"]`）。
    pub fn channel_labels(&self) -> Vec<String> {
        if self.all || self.channels.is_empty() {
            vec!["all".to_string()]
        } else {
            self.channels
                .iter()
                .map(|c| c.as_str().to_string())
                .collect()
        }
    }

    /// 供状态/结果 JSON 展示的冻结版本范围列表（全冻结/未限制时为 `["all"]`）。
    pub fn version_labels(&self) -> Vec<String> {
        if self.all || self.versions.is_empty() {
            vec!["all".to_string()]
        } else {
            self.versions.iter().map(|r| r.spec().to_string()).collect()
        }
    }
}

/// 从 manifest 顶层/候选对象解析出的发布策略集合。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestPolicy {
    /// 灰度发布策略。
    pub rollout: Option<RolloutPolicy>,
    /// 版本冻结策略。
    pub freeze: Option<FreezePolicy>,
    /// 已撤回版本列表（规范化 semver 字符串）。
    pub yanked_versions: Vec<String>,
    /// 推荐回退版本（规范化 semver 字符串）。
    pub rollback_to: Option<String>,
    /// 最低安全版本（规范化 semver 字符串）。
    pub min_supported_version: Option<String>,
}

impl ManifestPolicy {
    /// 从 JSON object 解析策略字段；缺失字段使用默认值。
    pub fn from_object(
        obj: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Self, UpdaterError> {
        let rollout = match obj.get("rollout") {
            Some(v) => RolloutPolicy::parse_value(v)?,
            None => None,
        };
        let freeze = match obj.get("freeze") {
            Some(v) => FreezePolicy::parse_value(v)?,
            None => None,
        };
        let yanked_versions = parse_yanked(
            obj.get("yanked_versions")
                .or_else(|| obj.get("yankedVersions")),
        )?;
        let rollback_to = parse_optional_version(
            obj.get("rollback_to").or_else(|| obj.get("rollbackTo")),
            "rollback_to",
        )?;
        let min_supported_version = parse_optional_version(
            obj.get("min_supported_version")
                .or_else(|| obj.get("minSupportedVersion")),
            "min_supported_version",
        )?;
        Ok(Self {
            rollout,
            freeze,
            yanked_versions,
            rollback_to,
            min_supported_version,
        })
    }

    /// 本地（候选）策略覆盖全局默认：未显式给出的字段继承全局值，`yanked_versions` 取并集。
    pub fn merged_with_global(&self, global: &ManifestPolicy) -> ManifestPolicy {
        let mut yanked = global.yanked_versions.clone();
        for v in &self.yanked_versions {
            if !yanked.contains(v) {
                yanked.push(v.clone());
            }
        }
        ManifestPolicy {
            rollout: self.rollout.clone().or_else(|| global.rollout.clone()),
            freeze: self.freeze.clone().or_else(|| global.freeze.clone()),
            yanked_versions: yanked,
            rollback_to: self
                .rollback_to
                .clone()
                .or_else(|| global.rollback_to.clone()),
            min_supported_version: self
                .min_supported_version
                .clone()
                .or_else(|| global.min_supported_version.clone()),
        }
    }
}

/// 未命中灰度发布的检查结果详情。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotInRollout {
    /// 当前版本。
    pub current: String,
    /// 远端候选版本。
    pub latest: String,
    /// 当前通道。
    pub channel: Channel,
    /// 安装 ID 分桶 `0..=99`。
    pub bucket: u8,
    /// 灰度比例 `0..=100`。
    pub percentage: u8,
    /// 分桶盐值。
    pub salt: String,
    /// 决策时的灰度分组（`update.rollout_cohort`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cohort: Option<String>,
    /// 未命中原因。
    pub reason: String,
}

/// 版本冻结拦截的检查结果详情。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateBlocked {
    /// 当前版本。
    pub current: String,
    /// 被拦截的远端版本（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    /// 当前通道。
    pub channel: Channel,
    /// 冻结原因。
    pub reason: String,
    /// 生效的冻结通道（全冻结时为 `["all"]`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frozen_channels: Vec<String>,
    /// 生效的冻结版本范围（全冻结时为 `["all"]`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frozen_versions: Vec<String>,
    /// manifest 声明的最低安全版本（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_supported_version: Option<String>,
}

/// 当前版本被撤回（yanked）时的回滚动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackAction {
    /// 状态文件中存在可用的旧版本备份，可直接回滚。
    BackupAvailable,
    /// 未找到可用备份，需手动回滚/重新安装安全版本。
    ManualRequired,
}

/// 当前版本被撤回时的回滚指令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackDirective {
    /// 当前（被撤回的）版本。
    pub current: String,
    /// manifest 的撤版列表。
    pub yanked_versions: Vec<String>,
    /// manifest 推荐的 `rollback_to` 版本（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_to: Option<String>,
    /// 可用的旧版本备份路径（存在备份时）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<PathBuf>,
    /// 备份对应的旧版本号（若能确定）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_version: Option<String>,
    /// 回滚动作类型。
    pub action: RollbackAction,
    /// 拦截/回滚原因。
    pub reason: String,
    /// 面向用户/日志的中文说明与手动回滚提示。
    pub message: String,
}

/// 从状态文件（`last_install` 与 `update_history`）中定位可用于回滚的旧版本备份。
pub(crate) fn find_rollback_backup(
    state: &UpdaterState,
    rollback_to: Option<&str>,
) -> Option<(PathBuf, Option<String>)> {
    let mut found: Vec<(PathBuf, Option<String>)> = Vec::new();
    let mut push = |path: PathBuf, version: Option<String>| {
        if !path.exists() {
            return;
        }
        if found.iter().any(|(p, _)| p == &path) {
            return;
        }
        let version = version.or_else(|| version_from_backup_dir(&path));
        found.push((path, version));
    };

    if let Some(inst) = &state.last_install
        && let Some(bp) = &inst.backup_path
    {
        push(
            bp.clone(),
            inst.previous_version
                .clone()
                .or_else(|| version_from_backup_dir(bp)),
        );
    }
    for entry in state.update_history.iter().rev() {
        if let Some(bp) = &entry.backup_path {
            push(bp.clone(), entry.from_version.clone());
        }
    }

    if let Some(target) = rollback_to {
        if let Some((path, version)) = found
            .iter()
            .find(|(_, v)| v.as_deref().is_some_and(|v| versions_equal_text(v, target)))
        {
            return Some((path.clone(), version.clone()));
        }
        // 备份版本未知时仍可回滚，但优先匹配已知版本。
        if let Some((path, version)) = found.iter().find(|(_, v)| v.is_none()) {
            return Some((path.clone(), version.clone()));
        }
    }
    found.into_iter().next()
}

fn version_from_backup_dir(path: &std::path::Path) -> Option<String> {
    if !path.is_dir() {
        return None;
    }
    let vj = path.join("version.json");
    let text = std::fs::read_to_string(vj).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let version = value.get("version")?.as_str()?.trim();
    parse_semver_text(version).ok().map(|v| v.to_string())
}

fn versions_equal_text(a: &str, b: &str) -> bool {
    match (parse_semver_text(a), parse_semver_text(b)) {
        (Ok(va), Ok(vb)) => va.cmp_precedence(&vb).is_eq(),
        _ => a.trim() == b.trim(),
    }
}

/// 判断规范化版本号是否与 manifest 列表中的版本文本相等。
pub(crate) fn version_matches_list(version: &Version, list: &[String]) -> bool {
    list.iter().any(|v| {
        parse_semver_text(v)
            .map(|parsed| version.cmp_precedence(&parsed).is_eq())
            .unwrap_or(false)
    })
}

/// 构造 `RollbackDirective`（供 manifest 选择逻辑调用）。
pub(crate) fn build_rollback_directive(
    current: &Version,
    yanked_versions: Vec<String>,
    rollback_to: Option<String>,
    state: &UpdaterState,
) -> RollbackDirective {
    let backup = find_rollback_backup(state, rollback_to.as_deref());
    let (backup_path, backup_version, action) = match backup {
        Some((path, version)) => (Some(path), version, RollbackAction::BackupAvailable),
        None => (None, None, RollbackAction::ManualRequired),
    };
    let reason = format!(
        "当前版本 {current} 已被撤回（yanked_versions={yanked_versions:?}），拒绝继续使用该版本"
    );
    let message = match (&backup_path, &backup_version) {
        (Some(path), Some(ver)) => format!(
            "当前版本 {current} 已被撤回；可使用保留的旧版本备份 {ver}（{}）回滚",
            path.display()
        ),
        (Some(path), None) => format!(
            "当前版本 {current} 已被撤回；可使用保留的旧版本备份 {} 回滚",
            path.display()
        ),
        (None, _) => {
            let target_hint = rollback_to
                .as_deref()
                .map(|v| format!("到安全版本 {v}"))
                .unwrap_or_else(|| "到安全版本".to_string());
            format!(
                "当前版本 {current} 已被撤回，但未找到可用旧版本备份；请手动回滚{target_hint}（重新安装该版本或从备份恢复）"
            )
        }
    };
    RollbackDirective {
        current: current.to_string(),
        yanked_versions,
        rollback_to,
        backup_path,
        backup_version,
        action,
        reason,
        message,
    }
}

fn parse_optional_version(
    value: Option<&serde_json::Value>,
    field: &str,
) -> Result<Option<String>, UpdaterError> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(serde_json::Value::String(s)) => parse_semver_text(s)
            .map(|v| Some(v.to_string()))
            .map_err(|_| UpdaterError::InvalidManifest(format!("{field} 不是合法 semver：`{s}`"))),
        Some(_) => Err(UpdaterError::InvalidManifest(format!(
            "{field} 必须是 semver 字符串"
        ))),
    }
}

fn parse_string_list(
    value: Option<&serde_json::Value>,
    field: &str,
) -> Result<Vec<String>, UpdaterError> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(arr)) => {
            let mut out = Vec::new();
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    UpdaterError::InvalidManifest(format!("{field} 必须是字符串数组"))
                })?;
                let trimmed = s.trim();
                if !trimmed.is_empty() && !out.iter().any(|x: &String| x == trimmed) {
                    out.push(trimmed.to_string());
                }
            }
            Ok(out)
        }
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            Ok(if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![trimmed.to_string()]
            })
        }
        Some(_) => Err(UpdaterError::InvalidManifest(format!(
            "{field} 必须是字符串数组"
        ))),
    }
}

fn parse_channels(
    value: Option<&serde_json::Value>,
    field: &str,
) -> Result<Vec<Channel>, UpdaterError> {
    let raw = parse_string_list(value, field)?;
    let mut out = Vec::new();
    for name in raw {
        let ch = Channel::parse(&name).map_err(|_| {
            UpdaterError::InvalidManifest(format!(
                "{field} 含未知通道 `{name}`（只支持 stable / beta）"
            ))
        })?;
        if !out.contains(&ch) {
            out.push(ch);
        }
    }
    Ok(out)
}

fn parse_version_ranges(
    value: Option<&serde_json::Value>,
    field: &str,
) -> Result<Vec<VersionRange>, UpdaterError> {
    let raw = parse_string_list(value, field)?;
    let mut out = Vec::new();
    for spec in raw {
        let range = VersionRange::parse(&spec)?;
        if !out.iter().any(|r: &VersionRange| r.spec == range.spec) {
            out.push(range);
        }
    }
    Ok(out)
}

fn parse_yanked(value: Option<&serde_json::Value>) -> Result<Vec<String>, UpdaterError> {
    let raw = parse_string_list(value, "yanked_versions")?;
    let mut out = Vec::new();
    for item in raw {
        let parsed = parse_semver_text(&item).map_err(|_| {
            UpdaterError::InvalidManifest(format!("yanked_versions 含非法 semver：`{item}`"))
        })?;
        let normalized = parsed.to_string();
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_is_stable_and_covers_full_range() {
        let b1 = rollout_bucket("install-abc", "salt-1");
        let b2 = rollout_bucket("install-abc", "salt-1");
        assert_eq!(b1, b2);
        assert!(b1 < ROLLOUT_BUCKETS);
        // 同一 ID 换 salt 分桶可变化，且大量 ID 覆盖 0..100 的分布。
        let mut seen = [0usize; 100];
        for i in 0..2000 {
            let id = format!("install-{i}");
            let b = rollout_bucket(&id, "bosk-rollout-v1");
            seen[b as usize] += 1;
        }
        let covered = seen.iter().filter(|&&c| c > 0).count();
        assert!(
            covered >= 95,
            "expected buckets to cover nearly all 0..99, got {covered}"
        );
    }

    #[test]
    fn version_range_parsing_and_matching() {
        let r = VersionRange::parse(">=0.2.0 <0.3.0").unwrap();
        assert!(r.matches(&Version::parse("0.2.0").unwrap()));
        assert!(r.matches(&Version::parse("0.2.9").unwrap()));
        assert!(!r.matches(&Version::parse("0.3.0").unwrap()));
        assert!(!r.matches(&Version::parse("0.1.9").unwrap()));
        let exact = VersionRange::parse("v0.2.0").unwrap();
        assert!(exact.matches(&Version::parse("0.2.0").unwrap()));
        assert!(!exact.matches(&Version::parse("0.2.1").unwrap()));
        assert!(
            VersionRange::parse("*")
                .unwrap()
                .matches(&Version::parse("9.9.9").unwrap())
        );
        assert!(VersionRange::parse("not-a-version").is_err());
    }

    #[test]
    fn rollout_policy_parses_and_evaluates_constraints() {
        let v: serde_json::Value = serde_json::json!({
            "percentage": 50,
            "salt": "s",
            "cohorts": ["canary"],
            "channels": ["beta"],
            "min_version": "0.2.0",
            "max_version": "0.9.0"
        });
        let policy = RolloutPolicy::parse_value(&v).unwrap().unwrap();
        assert_eq!(policy.percentage, 50);
        let current = Version::parse("0.5.0").unwrap();
        let hit = policy.evaluate("some-id", &current, Channel::Beta, Some("canary"));
        assert_eq!(hit.bucket, rollout_bucket("some-id", "s"));
        assert_eq!(hit.eligible, hit.bucket < 50);
        let wrong_channel = policy.evaluate("some-id", &current, Channel::Stable, Some("canary"));
        assert!(!wrong_channel.eligible);
        assert!(wrong_channel.reason.unwrap().contains("通道"));
        let wrong_cohort = policy.evaluate("some-id", &current, Channel::Beta, None);
        assert!(!wrong_cohort.eligible);
        assert!(wrong_cohort.reason.unwrap().contains("rollout_cohort"));
        let too_low = policy.evaluate(
            "some-id",
            &Version::parse("0.1.0").unwrap(),
            Channel::Beta,
            Some("canary"),
        );
        assert!(!too_low.eligible);
        assert!(too_low.reason.unwrap().contains("最低版本"));
        assert!(RolloutPolicy::parse_value(&serde_json::json!({"percentage": 101})).is_err());
    }

    #[test]
    fn freeze_policy_selectors() {
        let all = FreezePolicy::parse_value(&serde_json::json!(true))
            .unwrap()
            .unwrap();
        assert!(all.is_active(Channel::Stable, &Version::parse("1.0.0").unwrap()));
        let none = FreezePolicy::parse_value(&serde_json::json!(false)).unwrap();
        assert!(none.is_none());
        let stable_range = FreezePolicy::parse_value(&serde_json::json!({
            "channels": ["stable"],
            "versions": [">=0.2.0 <0.3.0"],
            "reason": "紧急冻结"
        }))
        .unwrap()
        .unwrap();
        assert!(stable_range.is_active(Channel::Stable, &Version::parse("0.2.5").unwrap()));
        assert!(!stable_range.is_active(Channel::Beta, &Version::parse("0.2.5").unwrap()));
        assert!(!stable_range.is_active(Channel::Stable, &Version::parse("0.3.0").unwrap()));
        assert!(
            stable_range
                .block_reason(Channel::Stable, &Version::parse("0.2.5").unwrap())
                .contains("紧急冻结")
        );
    }
}
