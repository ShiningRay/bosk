//! 更新通道、设置键（`update.*`）与运行参数。
//!
//! # 与 Bosk 设置存储的关系（重要事实说明）
//!
//! 仓库当前 `origin/main`（`b14ca2f1`）**没有 `crates/settings` 这个 crate**；
//! 分层设置存储（`SettingsStore` / secret 守卫）位于
//! `crates/ui-workbench/src/settings.rs`，其用户层持久化文件为
//! `<state-dir>/settings.json`，内容是**扁平 key 路径 → JSON 值**的 map
//! （如 `{"general.auto_prune": true}`），secret 守卫按键最后一段匹配
//! `token` / `api_key` / `apikey` / `secret` / `password` / `credential` 拒绝写入。
//!
//! 由于 issue #41 边界禁止修改 `crates/ui-workbench`（另一台机器正在改），
//! 这里在 `updater` 内提供**格式与 secret 守卫完全兼容**的 `update.*` 设置
//! 读取/写入与 `LayerMap`（`BTreeMap<String, serde_json::Value>`）接口：
//! - UI 可直接 `UpdaterSettings::from_layer(&store.user_layer().clone())`（或把
//!   `SettingsStore::resolve_value` 的结果放进 map）；
//! - 也可直接读写 `<state-dir>/settings.json`，只增改 `update.*` 键，绝不改动
//!   既有其他键的值与语义，且同样拒绝写敏感键。
//!
//! 内置 key（均不触发 secret 守卫，均可存入用户层 `settings.json`）：
//! - `update.channel`：`"stable"`（默认）或 `"beta"`；
//! - `update.endpoint`：manifest URL 或 GitHub Releases API URL；默认
//!   `https://api.github.com/repos/ShiningRay/bosk/releases`；
//! - `update.auto_check`：是否允许定时自动检查（默认 `true`；只检查提示，绝不自动安装）；
//! - `update.require_signature`：是否要求产物必须带有效签名（默认 `false`）；
//! - `update.check_interval_hours`：定时检查间隔小时数（默认 `24`）；
//! - `update.public_key`：可选 Ed25519 / minisign 公钥（公钥非机密，允许存 JSON）；
//! - `update.rollout_cohort`：可选灰度分组名（字符串或 null；用于匹配 manifest `rollout.cohorts`
//!   白名单，不破坏既有六键，同样不触发 secret 守卫）。

use std::{
    collections::BTreeMap,
    fmt, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{error::UpdaterError, fsutil::atomic_write_json, signature::PublicKey};

/// 默认 GitHub 仓库（`owner/repo`）。
pub const DEFAULT_GITHUB_REPO: &str = "ShiningRay/bosk";
/// 默认 GitHub Releases API 列表端点（同时覆盖 stable 与 beta 通道，
/// 因为 GitHub `/releases/latest` 会排除 prerelease，列表端点可由客户端按通道精确过滤）。
pub const DEFAULT_ENDPOINT: &str = "https://api.github.com/repos/ShiningRay/bosk/releases";
/// 内置更新签名公钥（仓库当前尚未配置官方更新签名密钥；发布方可编译期填入，
/// 或通过设置 `update.public_key` / 显式参数提供）。公钥为公开信息，非私钥。
pub const BUILTIN_UPDATE_PUBLIC_KEY: Option<&str> = None;
/// 用户设置 JSON 文件名（与 `SettingsStore` 一致：`<state-dir>/settings.json`）。
pub const SETTINGS_FILE_NAME: &str = "settings.json";
/// secret 键提示词（与 `ui-workbench` `SettingsStore::is_secret_key` 保持一致）。
pub const SECRET_KEY_HINTS: [&str; 6] = [
    "token",
    "api_key",
    "apikey",
    "secret",
    "password",
    "credential",
];

/// 更新器设置键名常量。
pub mod keys {
    /// 更新通道（`"stable"` / `"beta"`）。
    pub const UPDATE_CHANNEL: &str = "update.channel";
    /// 更新 manifest 端点 URL。
    pub const UPDATE_ENDPOINT: &str = "update.endpoint";
    /// 是否开启定时自动检查（只提示不安装）。
    pub const UPDATE_AUTO_CHECK: &str = "update.auto_check";
    /// 是否强制要求有效签名。
    pub const UPDATE_REQUIRE_SIGNATURE: &str = "update.require_signature";
    /// 定时检查间隔（小时）。
    pub const UPDATE_CHECK_INTERVAL_HOURS: &str = "update.check_interval_hours";
    /// 更新验证公钥（公钥非机密）。
    pub const UPDATE_PUBLIC_KEY: &str = "update.public_key";
    /// 可选灰度分组名（匹配 manifest `rollout.cohorts` 白名单）。
    pub const UPDATE_ROLLOUT_COHORT: &str = "update.rollout_cohort";
}

/// 扁平设置层：key 路径（如 `update.channel`）→ JSON 值。
pub type LayerMap = BTreeMap<String, serde_json::Value>;

/// 判断 key 是否属于敏感键（与 `SettingsStore::is_secret_key` 相同规则：
/// 取最后一段，大小写不敏感包含 secret 提示子串）。
pub fn is_secret_key(key: &str) -> bool {
    let last = key.rsplit('.').next().unwrap_or(key);
    let lower = last.to_ascii_lowercase();
    SECRET_KEY_HINTS.iter().any(|hint| lower.contains(hint))
}

/// 更新通道：正式版 `stable` 或含预发布版的 `beta`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// 正式版通道：忽略 prerelease / draft / 带 semver 预发布后缀的版本。
    Stable,
    /// 测试通道：接受 prerelease，也接受正式版。
    Beta,
}

impl Channel {
    /// 字符串形式（`"stable"` / `"beta"`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }

    /// 解析通道字符串（大小写不敏感）。
    pub fn parse(s: &str) -> Result<Self, UpdaterError> {
        match s.trim().to_ascii_lowercase().as_str() {
            "stable" => Ok(Self::Stable),
            "beta" => Ok(Self::Beta),
            other => Err(UpdaterError::InvalidChannel(other.to_string())),
        }
    }

    /// 该通道是否允许给定预发布标记与 semver prerelease 段。
    pub fn allows_prerelease(self) -> bool {
        matches!(self, Self::Beta)
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Channel {
    type Err = UpdaterError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// 持久化到设置层的更新器设置（不含任何 secret/token）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdaterSettings {
    /// 更新通道（默认 stable）。
    pub channel: Channel,
    /// manifest 或 GitHub Releases API 端点 URL。
    pub endpoint: String,
    /// 是否启用定时自动检查（由应用显式调用启动定时器时读取）。
    pub auto_check: bool,
    /// 是否强制要求签名。
    pub require_signature: bool,
    /// 定时检查间隔小时数（必须 >= 1）。
    pub check_interval_hours: u64,
    /// 验证公钥（可选）。
    pub public_key: Option<String>,
    /// 可选灰度分组名（匹配 manifest `rollout.cohorts`）。
    pub rollout_cohort: Option<String>,
}

impl Default for UpdaterSettings {
    fn default() -> Self {
        Self {
            channel: Channel::Stable,
            endpoint: DEFAULT_ENDPOINT.to_string(),
            auto_check: true,
            require_signature: false,
            check_interval_hours: 24,
            public_key: BUILTIN_UPDATE_PUBLIC_KEY.map(str::to_string),
            rollout_cohort: None,
        }
    }
}

impl UpdaterSettings {
    /// 从扁平设置层严格解析（遇到非法类型/非法通道/非法值时返回错误）。
    pub fn from_layer(layer: &LayerMap) -> Result<Self, UpdaterError> {
        let mut s = Self::default();
        if let Some(v) = layer.get(keys::UPDATE_CHANNEL) {
            let text = v.as_str().ok_or_else(|| {
                UpdaterError::InvalidConfig("update.channel 必须是字符串".to_string())
            })?;
            s.channel = Channel::parse(text)?;
        }
        if let Some(v) = layer.get(keys::UPDATE_ENDPOINT) {
            let text = v.as_str().ok_or_else(|| {
                UpdaterError::InvalidConfig("update.endpoint 必须是字符串".to_string())
            })?;
            if !text.trim().is_empty() {
                s.endpoint = normalize_endpoint(text.trim())?;
            }
        }
        if let Some(v) = layer.get(keys::UPDATE_AUTO_CHECK) {
            s.auto_check = v.as_bool().ok_or_else(|| {
                UpdaterError::InvalidConfig("update.auto_check 必须是布尔值".to_string())
            })?;
        }
        if let Some(v) = layer.get(keys::UPDATE_REQUIRE_SIGNATURE) {
            s.require_signature = v.as_bool().ok_or_else(|| {
                UpdaterError::InvalidConfig("update.require_signature 必须是布尔值".to_string())
            })?;
        }
        if let Some(v) = layer.get(keys::UPDATE_CHECK_INTERVAL_HOURS) {
            let hours = v.as_u64().ok_or_else(|| {
                UpdaterError::InvalidConfig("update.check_interval_hours 必须是正整数".to_string())
            })?;
            if hours == 0 {
                return Err(UpdaterError::InvalidConfig(
                    "update.check_interval_hours 必须 >= 1".to_string(),
                ));
            }
            s.check_interval_hours = hours;
        }
        if let Some(v) = layer.get(keys::UPDATE_PUBLIC_KEY) {
            match v {
                serde_json::Value::Null => s.public_key = None,
                serde_json::Value::String(text) if text.trim().is_empty() => {
                    s.public_key = BUILTIN_UPDATE_PUBLIC_KEY.map(str::to_string);
                }
                serde_json::Value::String(text) => {
                    // 提前校验公钥格式，避免运行到下载时才暴露配置错误。
                    PublicKey::parse(text)?;
                    s.public_key = Some(text.trim().to_string());
                }
                _ => {
                    return Err(UpdaterError::InvalidConfig(
                        "update.public_key 必须是字符串".to_string(),
                    ));
                }
            }
        }
        if let Some(v) = layer.get(keys::UPDATE_ROLLOUT_COHORT) {
            match v {
                serde_json::Value::Null => s.rollout_cohort = None,
                serde_json::Value::String(text) if text.trim().is_empty() => {
                    s.rollout_cohort = None;
                }
                serde_json::Value::String(text) => {
                    s.rollout_cohort = Some(text.trim().to_string());
                }
                _ => {
                    return Err(UpdaterError::InvalidConfig(
                        "update.rollout_cohort 必须是字符串或 null".to_string(),
                    ));
                }
            }
        }
        Ok(s)
    }

    /// 容错解析：单个键非法时回落到默认值，并把告警原因收集返回（供 UI 提示）。
    pub fn from_layer_lossy(layer: &LayerMap) -> (Self, Vec<String>) {
        let mut merged = Self::default();
        let mut warnings = Vec::new();
        for key in [
            keys::UPDATE_CHANNEL,
            keys::UPDATE_ENDPOINT,
            keys::UPDATE_AUTO_CHECK,
            keys::UPDATE_REQUIRE_SIGNATURE,
            keys::UPDATE_CHECK_INTERVAL_HOURS,
            keys::UPDATE_PUBLIC_KEY,
            keys::UPDATE_ROLLOUT_COHORT,
        ] {
            if let Some(value) = layer.get(key) {
                let mut probe = LayerMap::new();
                probe.insert(key.to_string(), value.clone());
                // 已解析成功的其他键也合入 probe，保证 endpoint 等规范化一致。
                for (k, v) in merged.to_layer_map() {
                    probe.entry(k).or_insert(v);
                }
                match Self::from_layer(&probe) {
                    Ok(candidate) => {
                        merged = candidate;
                    }
                    Err(err) => {
                        warnings.push(format!("{key} 无效已用默认值：{err}"));
                    }
                }
            }
        }
        (merged, warnings)
    }

    /// 导出为扁平 `update.*` 键 map（只含本模块管理的键）。
    pub fn to_layer_map(&self) -> LayerMap {
        let mut map = LayerMap::new();
        map.insert(
            keys::UPDATE_CHANNEL.to_string(),
            serde_json::Value::String(self.channel.as_str().to_string()),
        );
        map.insert(
            keys::UPDATE_ENDPOINT.to_string(),
            serde_json::Value::String(self.endpoint.clone()),
        );
        map.insert(
            keys::UPDATE_AUTO_CHECK.to_string(),
            serde_json::Value::Bool(self.auto_check),
        );
        map.insert(
            keys::UPDATE_REQUIRE_SIGNATURE.to_string(),
            serde_json::Value::Bool(self.require_signature),
        );
        map.insert(
            keys::UPDATE_CHECK_INTERVAL_HOURS.to_string(),
            serde_json::Value::from(self.check_interval_hours),
        );
        if let Some(pk) = &self.public_key {
            map.insert(
                keys::UPDATE_PUBLIC_KEY.to_string(),
                serde_json::Value::String(pk.clone()),
            );
        } else {
            map.insert(keys::UPDATE_PUBLIC_KEY.to_string(), serde_json::Value::Null);
        }
        match &self.rollout_cohort {
            Some(c) => {
                map.insert(
                    keys::UPDATE_ROLLOUT_COHORT.to_string(),
                    serde_json::Value::String(c.clone()),
                );
            }
            None => {
                map.insert(
                    keys::UPDATE_ROLLOUT_COHORT.to_string(),
                    serde_json::Value::Null,
                );
            }
        }
        map
    }

    /// 把 `update.*` 键合入既有层 map；绝不修改其他键。
    pub fn merge_into_layer(&self, layer: &mut LayerMap) {
        for (k, v) in self.to_layer_map() {
            if is_secret_key(&k) {
                continue; // 结构上不会触发，保留防御。
            }
            layer.insert(k, v);
        }
    }
}

/// 读取 `<state-dir>/settings.json` 扁平层（文件不存在返回空 map）。
/// 同时兼容手写的嵌套 `{"update": {"channel": "beta"}}` 形式（合并进 `update.*` 键）。
pub fn load_settings_layer(path: &Path) -> Result<LayerMap, UpdaterError> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LayerMap::new()),
        Err(e) => return Err(UpdaterError::Io(e)),
    };
    let value: serde_json::Value = serde_json::from_str(&text)?;
    let obj = value.as_object().ok_or_else(|| {
        UpdaterError::InvalidConfig(format!("{} 顶层必须是 JSON object", path.display()))
    })?;
    let mut map = LayerMap::new();
    for (k, v) in obj {
        if k == "update" && v.is_object() {
            if let Some(nested) = v.as_object() {
                for (nk, nv) in nested {
                    map.insert(format!("update.{nk}"), nv.clone());
                }
            }
        } else {
            map.insert(k.clone(), v.clone());
        }
    }
    Ok(map)
}

/// 读取设置文件并生成 `UpdaterSettings`（保留 `SettingsStore` 兼容格式）。
pub fn settings_from_file(path: &Path) -> Result<UpdaterSettings, UpdaterError> {
    let layer = load_settings_layer(path)?;
    UpdaterSettings::from_layer(&layer)
}

/// 写单个 `update.*` 键到 `settings.json`（原子写、保留其他既有键、拒绝敏感键、
/// 拒绝写非 `update.` 前缀的键以防误改其他模块设置）。
pub fn set_update_setting_value(
    path: &Path,
    key: &str,
    value: serde_json::Value,
) -> Result<(), UpdaterError> {
    if is_secret_key(key) {
        return Err(UpdaterError::SettingsSecretKey(key.to_string()));
    }
    if !key.starts_with("update.") || key.len() <= "update.".len() {
        return Err(UpdaterError::InvalidConfig(format!(
            "updater 设置写入器只允许写 update.* 键，收到 `{key}`"
        )));
    }
    // 先验证写入后的整层可解析（写入前校验值合法性，避免把坏配置落盘）。
    let mut layer = load_settings_layer(path)?;
    if (key == keys::UPDATE_PUBLIC_KEY || key == keys::UPDATE_ROLLOUT_COHORT) && value.is_null() {
        layer.remove(key);
    } else {
        layer.insert(key.to_string(), value);
    }
    UpdaterSettings::from_layer(&layer)?;
    // 使用原始文件内容合并，避免嵌套非 update 键被扁平化语义影响。
    write_layer_preserving_other_keys(path, key, layer.get(key).cloned())?;
    Ok(())
}

fn write_layer_preserving_other_keys(
    path: &Path,
    changed_key: &str,
    new_value: Option<serde_json::Value>,
) -> Result<(), UpdaterError> {
    let mut root: serde_json::Map<String, serde_json::Value> = match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str::<serde_json::Value>(&text)?
            .as_object()
            .cloned()
            .ok_or_else(|| {
                UpdaterError::InvalidConfig("settings.json 顶层必须是对象".to_string())
            })?,
        _ => serde_json::Map::new(),
    };
    if changed_key.starts_with("update.") {
        if let Some(val) = new_value {
            root.insert(changed_key.to_string(), val);
        } else {
            root.remove(changed_key);
        }
    }
    let map = serde_json::Value::Object(root);
    let mut bytes = serde_json::to_vec_pretty(&map)?;
    bytes.push(b'\n');
    crate::fsutil::atomic_write(path, &bytes)
}

/// 把完整 `UpdaterSettings` 持久化到 `settings.json`（只改 `update.*`，保留其他键）。
pub fn save_settings_to_file(settings: &UpdaterSettings, path: &Path) -> Result<(), UpdaterError> {
    UpdaterSettings::from_layer(&settings.to_layer_map())?;
    let mut root: serde_json::Map<String, serde_json::Value> = match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str::<serde_json::Value>(&text)?
            .as_object()
            .cloned()
            .unwrap_or_default(),
        _ => serde_json::Map::new(),
    };
    // 清掉旧的 update.* 扁平键再写当前值（保留非 update 键不动）。
    root.retain(|k, _| !k.starts_with("update."));
    for (k, v) in settings.to_layer_map() {
        if (k == keys::UPDATE_PUBLIC_KEY || k == keys::UPDATE_ROLLOUT_COHORT) && v.is_null() {
            root.remove(&k);
        } else {
            root.insert(k, v);
        }
    }
    atomic_write_json(path, &serde_json::Value::Object(root))
}

/// 规范化 endpoint：支持 `owner/repo` 简写与 GitHub 网页仓库 URL，或完整 http(s) URL。
pub fn normalize_endpoint(raw: &str) -> Result<String, UpdaterError> {
    let s = raw.trim().trim_end_matches('/');
    if s.is_empty() {
        return Ok(DEFAULT_ENDPOINT.to_string());
    }
    if !s.contains("://") {
        if looks_like_owner_repo(s) {
            return Ok(format!("https://api.github.com/repos/{s}/releases"));
        }
        return Err(UpdaterError::InvalidUrl(format!(
            "{s}（需要 http(s):// URL 或 owner/repo）"
        )));
    }
    if let Some(rest) = s.strip_prefix("https://github.com/") {
        let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() == 2 {
            let owner = parts[0];
            let repo = parts[1].trim_end_matches(".git");
            if looks_like_owner_repo(&format!("{owner}/{repo}")) {
                return Ok(format!(
                    "https://api.github.com/repos/{owner}/{repo}/releases"
                ));
            }
        }
    }
    Ok(s.to_string())
}

fn looks_like_owner_repo(s: &str) -> bool {
    let Some((owner, repo)) = s.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && !repo.is_empty()
        && !repo.contains('/')
        && owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        && repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// 运行期更新器完整配置（显式参数优先于 settings，settings 优先于默认值）。
#[derive(Clone)]
pub struct UpdaterConfig {
    /// 当前应用版本；`None` 时使用本 crate 的 `CARGO_PKG_VERSION`。
    pub current_version: Option<String>,
    /// 更新通道。
    pub channel: Channel,
    /// manifest / GitHub Releases API 端点 URL。
    pub endpoint: String,
    /// 是否允许定时自动检查（仅检查，从不自动安装）。
    pub auto_check: bool,
    /// 定时自动检查间隔小时数（默认 24，来自 `update.check_interval_hours`）。
    pub check_interval_hours: u64,
    /// 是否要求签名；开启时必须有可用公钥，且产物必须带有效签名。
    pub require_signature: bool,
    /// 验证公钥（覆盖内置公钥）；接受 base64/hex 或 minisign `.pub` 文本。
    pub public_key: Option<String>,
    /// staging / 状态目录；`None` 时使用 [`default_staging_dir`]
    /// （Windows `%LOCALAPPDATA%\Bosk\updates`）。
    pub staging_dir: Option<PathBuf>,
    /// HTTP 连接超时（默认 15s）。
    pub connect_timeout: Duration,
    /// manifest / sidecar 请求超时（默认 30s）。
    pub request_timeout: Duration,
    /// 大文件下载超时（默认 15 分钟）。
    pub download_timeout: Duration,
    /// manifest 响应大小上限（默认 4 MiB）。
    pub max_manifest_bytes: u64,
    /// 签名 sidecar 大小上限（默认 64 KiB）。
    pub max_signature_bytes: u64,
    /// 产物下载大小上限（默认 512 MiB）。
    pub max_download_bytes: u64,
    /// 解压后总大小上限（默认 2 GiB，防 zip bomb）。
    pub max_extracted_bytes: u64,
    /// 平台标识覆盖（默认 `std::env::consts::OS`；用于测试跨平台资产选择）。
    pub platform: Option<String>,
    /// 架构标识覆盖（默认 `std::env::consts::ARCH` 规范化）。
    pub arch: Option<String>,
    /// 可选 GitHub API token（只发往与 endpoint 同 host 的请求；绝不写入日志/状态/设置文件）。
    pub bearer_token: Option<String>,
    /// 是否允许非回环明文 HTTP（默认 false；本机回环 `127.0.0.1` / `localhost` / `::1` 始终允许）。
    pub allow_insecure_http: bool,
    /// 可选显式安装 ID 覆盖（用于测试/CLI `--install-id`；`None` 时读取状态文件或首次生成并持久化）。
    pub install_id: Option<String>,
    /// 可选灰度分组名（来自 `update.rollout_cohort` 或配置覆盖）。
    pub rollout_cohort: Option<String>,
}

impl Default for UpdaterConfig {
    fn default() -> Self {
        Self::from_settings(UpdaterSettings::default())
    }
}

impl fmt::Debug for UpdaterConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpdaterConfig")
            .field("current_version", &self.current_version)
            .field("channel", &self.channel)
            .field("endpoint", &self.endpoint)
            .field("auto_check", &self.auto_check)
            .field("check_interval_hours", &self.check_interval_hours)
            .field("require_signature", &self.require_signature)
            .field("public_key_set", &self.public_key.is_some())
            .field("staging_dir", &self.staging_dir)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("download_timeout", &self.download_timeout)
            .field("max_manifest_bytes", &self.max_manifest_bytes)
            .field("max_signature_bytes", &self.max_signature_bytes)
            .field("max_download_bytes", &self.max_download_bytes)
            .field("max_extracted_bytes", &self.max_extracted_bytes)
            .field("platform", &self.platform)
            .field("arch", &self.arch)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("install_id", &self.install_id)
            .field("rollout_cohort", &self.rollout_cohort)
            .finish()
    }
}

impl UpdaterConfig {
    /// 从 `UpdaterSettings` 生成配置。
    pub fn from_settings(settings: UpdaterSettings) -> Self {
        Self {
            current_version: None,
            channel: settings.channel,
            endpoint: settings.endpoint,
            auto_check: settings.auto_check,
            check_interval_hours: settings.check_interval_hours,
            require_signature: settings.require_signature,
            public_key: settings.public_key,
            staging_dir: None,
            connect_timeout: Duration::from_secs(15),
            request_timeout: Duration::from_secs(30),
            download_timeout: Duration::from_secs(15 * 60),
            max_manifest_bytes: 4 * 1024 * 1024,
            max_signature_bytes: 64 * 1024,
            max_download_bytes: 512 * 1024 * 1024,
            max_extracted_bytes: 2 * 1024 * 1024 * 1024,
            platform: None,
            arch: None,
            bearer_token: None,
            allow_insecure_http: false,
            install_id: None,
            rollout_cohort: settings.rollout_cohort,
        }
    }

    /// 从扁平 `LayerMap`（如 `SettingsStore` 用户层）生成配置。
    pub fn from_layer(layer: &LayerMap) -> Result<Self, UpdaterError> {
        Ok(Self::from_settings(UpdaterSettings::from_layer(layer)?))
    }

    /// 从 `<state-dir>/settings.json` 读取并生成配置。
    pub fn from_settings_file(path: &Path) -> Result<Self, UpdaterError> {
        Ok(Self::from_settings(settings_from_file(path)?))
    }

    /// 从环境变量读取可选 GitHub token（`BOSK_GITHUB_TOKEN` 优先，其次 `GITHUB_TOKEN`）；
    /// 仅在调用方显式调用时读取，不会落盘。
    pub fn with_github_token_from_env(mut self) -> Self {
        if self.bearer_token.is_none() {
            self.bearer_token = std::env::var("BOSK_GITHUB_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    std::env::var("GITHUB_TOKEN")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                });
        }
        self
    }

    /// 当前版本字符串：显式 `current_version` 或 `env!("CARGO_PKG_VERSION")`。
    pub fn current_version_str(&self) -> String {
        self.current_version
            .clone()
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
    }

    /// 生效的公钥文本（显式/设置公钥优先，其次内置公钥）。
    pub fn effective_public_key_text(&self) -> Option<String> {
        self.public_key
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| BUILTIN_UPDATE_PUBLIC_KEY.map(str::to_string))
    }

    /// 解析并校验生效公钥对象（若配置了公钥但格式坏则返回错误）。
    pub fn parsed_public_key(&self) -> Result<Option<PublicKey>, UpdaterError> {
        match self.effective_public_key_text() {
            Some(text) => Ok(Some(PublicKey::parse(&text)?)),
            None => Ok(None),
        }
    }

    /// staging 根目录。
    pub fn staging_dir(&self) -> PathBuf {
        self.staging_dir.clone().unwrap_or_else(default_staging_dir)
    }

    /// 状态文件路径（`updater-state.json`）。
    pub fn state_file(&self) -> PathBuf {
        self.staging_dir().join("updater-state.json")
    }

    /// 目标平台标识（`windows` / `macos` / `linux`）。
    pub fn platform_name(&self) -> String {
        self.platform
            .clone()
            .unwrap_or_else(|| std::env::consts::OS.to_string())
    }

    /// 目标架构规范化标识（`x86_64` / `arm64` 等）。
    pub fn arch_name(&self) -> String {
        let raw = self
            .arch
            .clone()
            .unwrap_or_else(|| std::env::consts::ARCH.to_string());
        normalize_arch(&raw)
    }

    /// 组合目标标签，如 `windows-x86_64`、`macos-arm64`。
    pub fn target_label(&self) -> String {
        format!("{}-{}", self.platform_name(), self.arch_name())
    }

    /// 校验配置合法性（URL scheme / require_signature 必须有公钥 / 公钥格式 / 大小上限）。
    pub fn validate(&self) -> Result<(), UpdaterError> {
        let normalized = normalize_endpoint(&self.endpoint)?;
        let url = reqwest::Url::parse(&normalized)
            .map_err(|e| UpdaterError::InvalidUrl(format!("{normalized}：{e}")))?;
        if url.scheme() != "https" {
            if url.scheme() == "http"
                && (self.allow_insecure_http || is_loopback_host(url.host_str()))
            {
                // 允许。
            } else {
                return Err(UpdaterError::InsecureUrl(url.to_string()));
            }
        }
        // semver 合法性提前校验。
        let ver_text = self.current_version_str();
        semver::Version::parse(ver_text.trim_start_matches('v'))
            .map_err(|_| UpdaterError::InvalidVersion(ver_text.clone()))?;
        if self.max_manifest_bytes == 0
            || self.max_download_bytes == 0
            || self.max_signature_bytes == 0
        {
            return Err(UpdaterError::InvalidConfig(
                "manifest/signature/download 大小上限必须大于 0".to_string(),
            ));
        }
        let pk = self.parsed_public_key()?;
        if self.require_signature && pk.is_none() {
            return Err(UpdaterError::InvalidConfig(
                "update.require_signature 已开启，但未配置更新公钥（update.public_key / 参数 / 内置公钥）"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// 平台架构名称规范化（`amd64` -> `x86_64`，`arm64`/`aarch64` -> `arm64`）。
pub fn normalize_arch(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "amd64" | "x86_64" | "x64" => "x86_64".to_string(),
        "arm64" | "aarch64" => "arm64".to_string(),
        other => other.to_string(),
    }
}

/// 平台名称别名规范化（`darwin`/`osx` -> `macos`）。
pub fn normalize_platform(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "darwin" | "osx" | "mac" => "macos".to_string(),
        "win" | "win32" => "windows".to_string(),
        other => other.to_string(),
    }
}

fn is_loopback_host(host: Option<&str>) -> bool {
    let Some(h) = host else {
        return false;
    };
    if h.eq_ignore_ascii_case("localhost") || h.eq_ignore_ascii_case("::1") || h == "[::1]" {
        return true;
    }
    h.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// 默认 staging 目录：
/// - Windows：`%LOCALAPPDATA%\Bosk\updates`
/// - macOS：`~/Library/Application Support/Bosk/updates`
/// - Linux：`$XDG_DATA_HOME/bosk/updates`（未设则 `~/.local/share/bosk/updates`）
/// - 无环境变量兜底：`std::env::temp_dir()/bosk/updates`
pub fn default_staging_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return PathBuf::from(local).join("Bosk").join("updates");
        }
        if let Ok(profile) = std::env::var("USERPROFILE")
            && !profile.trim().is_empty()
        {
            return PathBuf::from(profile)
                .join("AppData")
                .join("Local")
                .join("Bosk")
                .join("updates");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Bosk")
                .join("updates");
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("bosk").join("updates");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("bosk")
                .join("updates");
        }
    }
    std::env::temp_dir().join("bosk").join("updates")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_keys_never_trigger_secret_guard_and_preserve_existing_keys() {
        for k in [
            keys::UPDATE_CHANNEL,
            keys::UPDATE_ENDPOINT,
            keys::UPDATE_AUTO_CHECK,
            keys::UPDATE_REQUIRE_SIGNATURE,
            keys::UPDATE_CHECK_INTERVAL_HOURS,
            keys::UPDATE_PUBLIC_KEY,
            keys::UPDATE_ROLLOUT_COHORT,
        ] {
            assert!(!is_secret_key(k), "{k} must not be secret");
        }
        assert!(is_secret_key("update.token"));
        assert!(is_secret_key("update.github_password"));
        assert!(is_secret_key("accounts.api_key"));

        let dir = std::env::temp_dir().join(format!(
            "bosk-updater-cfg-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let settings_path = dir.join("settings.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &settings_path,
            r#"{"general.auto_prune": true, "appearance.theme": "dark"}"#,
        )
        .unwrap();

        set_update_setting_value(
            &settings_path,
            keys::UPDATE_CHANNEL,
            serde_json::json!("beta"),
        )
        .unwrap();
        set_update_setting_value(
            &settings_path,
            keys::UPDATE_ENDPOINT,
            serde_json::json!("ShiningRay/bosk"),
        )
        .unwrap();
        set_update_setting_value(
            &settings_path,
            keys::UPDATE_AUTO_CHECK,
            serde_json::json!(false),
        )
        .unwrap();
        set_update_setting_value(
            &settings_path,
            keys::UPDATE_ROLLOUT_COHORT,
            serde_json::json!("canary"),
        )
        .unwrap();

        let loaded = settings_from_file(&settings_path).unwrap();
        assert_eq!(loaded.channel, Channel::Beta);
        assert_eq!(loaded.endpoint, DEFAULT_ENDPOINT);
        assert!(!loaded.auto_check);
        assert_eq!(loaded.rollout_cohort.as_deref(), Some("canary"));

        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(raw["general.auto_prune"], serde_json::json!(true));
        assert_eq!(raw["appearance.theme"], serde_json::json!("dark"));
        assert_eq!(raw["update.rollout_cohort"], serde_json::json!("canary"));

        // 拒绝写 secret 键与非 update.* 键，且不落盘。
        assert!(matches!(
            set_update_setting_value(&settings_path, "update.token", serde_json::json!("x")),
            Err(UpdaterError::SettingsSecretKey(_))
        ));
        assert!(matches!(
            set_update_setting_value(
                &settings_path,
                "general.auto_prune",
                serde_json::json!(false)
            ),
            Err(UpdaterError::InvalidConfig(_))
        ));
        assert!(matches!(
            set_update_setting_value(
                &settings_path,
                keys::UPDATE_CHANNEL,
                serde_json::json!("nightly")
            ),
            Err(UpdaterError::InvalidChannel(_))
        ));
        assert!(matches!(
            set_update_setting_value(
                &settings_path,
                keys::UPDATE_ROLLOUT_COHORT,
                serde_json::json!(123)
            ),
            Err(UpdaterError::InvalidConfig(_))
        ));
        // 置 null 等价于清除灰度分组，且不影响既有键。
        set_update_setting_value(
            &settings_path,
            keys::UPDATE_ROLLOUT_COHORT,
            serde_json::Value::Null,
        )
        .unwrap();
        let loaded_cleared = settings_from_file(&settings_path).unwrap();
        assert!(loaded_cleared.rollout_cohort.is_none());
        let raw_after_clear: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(
            raw_after_clear.get("update.rollout_cohort").is_none(),
            "null rollout_cohort should be removed from settings.json"
        );
        assert_eq!(
            raw_after_clear["general.auto_prune"],
            serde_json::json!(true)
        );
        set_update_setting_value(
            &settings_path,
            keys::UPDATE_ROLLOUT_COHORT,
            serde_json::json!("canary"),
        )
        .unwrap();

        // save_settings_to_file 不破坏其他键。
        let mut s = loaded;
        s.channel = Channel::Stable;
        save_settings_to_file(&s, &settings_path).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(raw["general.auto_prune"], serde_json::json!(true));
        assert_eq!(raw["update.channel"], serde_json::json!("stable"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn endpoint_normalization_and_security_validation() {
        assert_eq!(
            normalize_endpoint("ShiningRay/bosk").unwrap(),
            "https://api.github.com/repos/ShiningRay/bosk/releases"
        );
        assert_eq!(
            normalize_endpoint("https://github.com/ShiningRay/bosk").unwrap(),
            "https://api.github.com/repos/ShiningRay/bosk/releases"
        );
        assert_eq!(
            normalize_endpoint("https://example.com/bosk/version.json").unwrap(),
            "https://example.com/bosk/version.json"
        );

        let mut cfg = UpdaterConfig {
            endpoint: "http://example.com/version.json".to_string(),
            ..UpdaterConfig::default()
        };
        assert!(matches!(cfg.validate(), Err(UpdaterError::InsecureUrl(_))));
        cfg.endpoint = "http://127.0.0.1:8080/version.json".to_string();
        assert!(cfg.validate().is_ok());

        cfg.require_signature = true;
        cfg.public_key = None;
        assert!(matches!(
            cfg.validate(),
            Err(UpdaterError::InvalidConfig(_))
        ));
        // 测试 seed 生成的公钥可通过 require_signature 校验。
        let (_, pk_b64) = crate::signature::sign_with_seed(&[9u8; 32], b"x");
        cfg.public_key = Some(pk_b64);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn lossy_layer_collects_warnings() {
        let mut layer = LayerMap::new();
        layer.insert(keys::UPDATE_CHANNEL.to_string(), serde_json::json!("bogus"));
        layer.insert(
            keys::UPDATE_AUTO_CHECK.to_string(),
            serde_json::json!(false),
        );
        let (s, warnings) = UpdaterSettings::from_layer_lossy(&layer);
        assert_eq!(s.channel, Channel::Stable);
        assert!(!s.auto_check);
        assert_eq!(warnings.len(), 1);
    }
}
