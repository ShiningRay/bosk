//! 定时 fetch / 定时更新配置模型与持久化（docs/plan.md §10.12「配置」与
//! §10.11 A「定时更新」）。
//!
//! 文件形态：`<state-dir>/fetch-schedule.json`（默认平台应用数据目录下的
//! `bosk/`，与 ui-workbench 的 `default_state_dir` 保持一致）：
//! ```json
//! {
//!   "version": 2,
//!   "global": {
//!     "enabled": true,
//!     "interval": 900,
//!     "auto_prune": false,
//!     "remotes": [],
//!     "action": "fetch_only"
//!   },
//!   "repos": {
//!     "C:/work/repo": {
//!       "enabled": true,
//!       "interval": 300,
//!       "auto_prune": true,
//!       "action": "quick_sync"
//!     }
//!   }
//! }
//! ```
//! `interval` 单位为秒：5/15/30/60 分钟预设即 300/900/1800/3600，其余值
//! 视为自定义秒数。缺失、JSON 损坏或版本不匹配均回退默认配置并报告
//! [`ConfigLoadIssue`]，不 panic。
//!
//! 向后兼容 #61（schema 版本 1）：旧文件缺少 `action` 字段时按默认
//! `FetchOnly` 补齐，加载后版本号归一到当前 [`CONFIG_VERSION`]。

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::clock::TimestampMs;
use crate::status::{
    FetchStatus, PersistedStatusFile, PersistedUpdateStatusFile, STATUS_VERSION,
    UPDATE_STATUS_FILE_NAME, UPDATE_STATUS_VERSION, UpdateStatus,
};

/// 配置 schema 版本；不匹配则视为不可用并回退默认。
pub const CONFIG_VERSION: u32 = 2;
/// 仍可加载并自动升级的旧 schema 版本（#61 的版本 1）。
pub const LEGACY_CONFIG_VERSIONS: [u32; 1] = [1];
/// 配置文件名称（位于 `<state-dir>/`）。
pub const SCHEDULE_FILE_NAME: &str = "fetch-schedule.json";
/// 可选状态文件名称（位于 `<state-dir>/`）。
pub const STATUS_FILE_NAME: &str = "fetch-status.json";
/// 间隔预设（分钟）：5 / 15 / 30 / 60（docs/plan.md §10.12）。
pub const PRESET_INTERVALS_MINUTES: [u64; 4] = [5, 15, 30, 60];
/// 默认全局间隔（分钟）。
pub const DEFAULT_INTERVAL_MINUTES: u64 = 15;

/// 定时更新到点执行的动作（docs/plan.md §10.11 A「动作」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleAction {
    /// 默认（最安全）：只 `git fetch --all --prune`，只更新远端引用，不改工作区。
    #[default]
    FetchOnly,
    /// 到点后复用 batch-engine 的 Quick Sync 守护状态机（dirty → 命名 stash →
    /// pull --rebase → 仅领先才 push → stash pop；冲突不 pop，标 Conflict）。
    QuickSync,
}

impl ScheduleAction {
    /// 稳定短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::FetchOnly => "fetch-only",
            Self::QuickSync => "quick-sync",
        }
    }
}

impl fmt::Display for ScheduleAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// 非法间隔（0 秒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidInterval;

impl fmt::Display for InvalidInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("fetch interval must be greater than zero seconds")
    }
}

impl std::error::Error for InvalidInterval {}

/// fetch 间隔（秒），支持 5/15/30/60 分钟预设与任意自定义秒数。
///
/// serde 形态为单个整数（秒），便于 JSON 手改。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Interval(u64);

impl Interval {
    /// 5 分钟预设。
    pub const MIN_5: Self = Self(5 * 60);
    /// 15 分钟预设（默认）。
    pub const MIN_15: Self = Self(15 * 60);
    /// 30 分钟预设。
    pub const MIN_30: Self = Self(30 * 60);
    /// 60 分钟预设。
    pub const MIN_60: Self = Self(60 * 60);
    /// 预设列表（顺序对应 [`PRESET_INTERVALS_MINUTES`]）。
    pub const PRESETS: [Self; 4] = [Self::MIN_5, Self::MIN_15, Self::MIN_30, Self::MIN_60];
    /// 默认间隔（15 分钟）。
    pub const DEFAULT: Self = Self::MIN_15;

    /// 由分钟数构造预设（仅接受 5/15/30/60，其它返回 `None`）。
    pub const fn preset_minutes(minutes: u64) -> Option<Self> {
        match minutes {
            5 => Some(Self::MIN_5),
            15 => Some(Self::MIN_15),
            30 => Some(Self::MIN_30),
            60 => Some(Self::MIN_60),
            _ => None,
        }
    }

    /// 由自定义秒数构造（0 秒非法）。
    pub fn from_seconds(seconds: u64) -> Result<Self, InvalidInterval> {
        if seconds == 0 {
            Err(InvalidInterval)
        } else {
            Ok(Self(seconds))
        }
    }

    /// 秒数。
    pub const fn seconds(self) -> u64 {
        self.0
    }

    /// 毫秒数（调度核内部单位；饱和到 `i64`）。
    pub fn as_millis(self) -> i64 {
        i64::try_from(self.0.saturating_mul(1000)).unwrap_or(i64::MAX)
    }

    /// 作为 [`Duration`]。
    pub const fn duration(self) -> Duration {
        Duration::from_secs(self.0)
    }

    /// 是否为 5/15/30/60 分钟预设。
    pub fn is_preset(self) -> bool {
        Self::PRESETS.contains(&self)
    }

    /// 若恰为预设则返回对应分钟数。
    pub fn preset_minutes_value(self) -> Option<u64> {
        match self.0 {
            300 => Some(5),
            900 => Some(15),
            1800 => Some(30),
            3600 => Some(60),
            _ => None,
        }
    }
}

impl Default for Interval {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(minutes) = self.preset_minutes_value() {
            write!(f, "{minutes}m")
        } else {
            write!(f, "{}s", self.0)
        }
    }
}

impl Serialize for Interval {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.0)
    }
}

impl<'de> Deserialize<'de> for Interval {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let seconds = u64::deserialize(deserializer)?;
        Self::from_seconds(seconds)
            .map_err(|_| serde::de::Error::custom("interval must be > 0 seconds"))
    }
}

/// 全局默认配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalSchedule {
    /// 全局启用开关（默认开启）。
    pub enabled: bool,
    /// 全局间隔（默认 15 分钟）。
    pub interval: Interval,
    /// fetch 时是否 `--prune`（默认关闭）。
    pub auto_prune: bool,
    /// 可选 remote 白名单；空 = `--all`（抓取全部 remote）。
    pub remotes: Vec<String>,
    /// 到点动作（默认 `FetchOnly`：只 fetch，不改工作区）。
    #[serde(default)]
    pub action: ScheduleAction,
}

impl Default for GlobalSchedule {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: Interval::DEFAULT,
            auto_prune: false,
            remotes: Vec::new(),
            action: ScheduleAction::FetchOnly,
        }
    }
}

/// 仓库级覆盖（字段为 `None` 时继承全局）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoOverride {
    /// 启用/禁用该仓库的定时 fetch。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// 自定义间隔。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<Interval>,
    /// 覆盖全局 `auto_prune`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_prune: Option<bool>,
    /// 覆盖全局 remote 白名单（`Some(vec![])` 等价于全部 remote）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remotes: Option<Vec<String>>,
    /// 覆盖全局动作（`FetchOnly` / `QuickSync`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ScheduleAction>,
}

impl RepoOverride {
    /// 是否所有字段均未设置（空覆盖）。
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.interval.is_none()
            && self.auto_prune.is_none()
            && self.remotes.is_none()
            && self.action.is_none()
    }
}

/// 配置文件根结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchScheduleConfig {
    /// schema 版本（当前 [`CONFIG_VERSION`]）。
    pub version: u32,
    /// 全局默认。
    #[serde(default)]
    pub global: GlobalSchedule,
    /// 仓库级覆盖：规范化仓库路径 key → 覆盖项。
    #[serde(default)]
    pub repos: BTreeMap<String, RepoOverride>,
}

impl Default for FetchScheduleConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            global: GlobalSchedule::default(),
            repos: BTreeMap::new(),
        }
    }
}

/// 合并全局与仓库覆盖后的生效策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPolicy {
    /// 最终是否启用。
    pub enabled: bool,
    /// 最终间隔。
    pub interval: Interval,
    /// 最终是否 `--prune`。
    pub auto_prune: bool,
    /// 最终 remote 白名单（空 = `--all`）。
    pub remotes: Vec<String>,
    /// 最终动作。
    pub action: ScheduleAction,
}

impl FetchScheduleConfig {
    /// 以全局默认构造空覆盖配置。
    pub fn new(global: GlobalSchedule) -> Self {
        Self {
            version: CONFIG_VERSION,
            global,
            repos: BTreeMap::new(),
        }
    }

    /// 写配置：规范化仓库路径 key 并插入/替换覆盖；空覆盖等价删除。
    pub fn set_repo_override(
        &mut self,
        repo: impl AsRef<Path>,
        override_: RepoOverride,
    ) -> Option<RepoOverride> {
        let key = repo_key(repo.as_ref());
        if override_.is_empty() {
            self.repos.remove(&key)
        } else {
            self.repos.insert(key, override_)
        }
    }

    /// 删除仓库级覆盖。
    pub fn clear_repo_override(&mut self, repo: impl AsRef<Path>) -> Option<RepoOverride> {
        self.repos.remove(&repo_key(repo.as_ref()))
    }

    /// 按规范化 key 查覆盖（Windows 下路径大小写不敏感）。
    pub fn repo_override_for_key(&self, key: &str) -> Option<&RepoOverride> {
        #[cfg(windows)]
        {
            self.repos.get(key).or_else(|| {
                self.repos
                    .iter()
                    .find(|(candidate, _)| candidate.eq_ignore_ascii_case(key))
                    .map(|(_, value)| value)
            })
        }
        #[cfg(not(windows))]
        {
            self.repos.get(key)
        }
    }

    /// 计算某仓库的生效策略（内置默认 ← 全局 ← 仓库覆盖）。
    pub fn resolve(&self, repo: &Path) -> ResolvedPolicy {
        self.resolve_key(&repo_key(repo))
    }

    /// 按规范化 key 计算生效策略。
    pub fn resolve_key(&self, key: &str) -> ResolvedPolicy {
        let repo_override = self.repo_override_for_key(key);
        ResolvedPolicy {
            enabled: self.global.enabled && repo_override.and_then(|o| o.enabled).unwrap_or(true),
            interval: repo_override
                .and_then(|o| o.interval)
                .unwrap_or(self.global.interval),
            auto_prune: repo_override
                .and_then(|o| o.auto_prune)
                .unwrap_or(self.global.auto_prune),
            remotes: repo_override
                .and_then(|o| o.remotes.clone())
                .unwrap_or_else(|| self.global.remotes.clone()),
            action: repo_override
                .and_then(|o| o.action)
                .unwrap_or(self.global.action),
        }
    }
}

/// 仓库路径规范化 key（配置文件与状态快照共用）。
///
/// 统一用 `/` 分隔并去掉尾部分隔符；Windows 上不做小写化（保留原貌，
/// 查找走大小写不敏感比较）。
pub fn repo_key(repo: &Path) -> String {
    let raw = repo.to_string_lossy().replace('\\', "/");
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        raw
    } else {
        trimmed.to_string()
    }
}

/// 配置加载问题（用于回退默认时向调用方说明原因）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigLoadIssue {
    /// 配置文件不存在（首次运行）。
    Missing,
    /// JSON 解析失败或字段非法。
    Corrupt(String),
    /// 版本字段不是 [`CONFIG_VERSION`]。
    UnsupportedVersion(u32),
    /// 读文件 I/O 失败。
    Io(String),
}

impl fmt::Display for ConfigLoadIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("fetch schedule config file missing; using defaults"),
            Self::Corrupt(message) => {
                write!(
                    f,
                    "fetch schedule config corrupt; using defaults: {message}"
                )
            }
            Self::UnsupportedVersion(version) => write!(
                f,
                "fetch schedule config version {version} unsupported (expected {CONFIG_VERSION}); using defaults"
            ),
            Self::Io(message) => {
                write!(
                    f,
                    "fetch schedule config unreadable; using defaults: {message}"
                )
            }
        }
    }
}

impl std::error::Error for ConfigLoadIssue {}

/// 加载结果：配置 + 回退原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedConfig {
    /// 可用配置（问题存在时为默认配置）。
    pub config: FetchScheduleConfig,
    /// 缺失/损坏/版本不匹配等回退原因；正常加载为 `None`。
    pub issue: Option<ConfigLoadIssue>,
}

impl LoadedConfig {
    /// 是否发生了默认值回退。
    pub fn recovered(&self) -> bool {
        self.issue.is_some()
    }
}

/// 平台默认状态目录（`…/bosk`），与 ui-workbench 的约定一致：
/// Windows `%APPDATA%\bosk`、macOS `~/Library/Application Support/bosk`、
/// Linux `$XDG_CONFIG_HOME/bosk` 或 `~/.config/bosk`。取不到环境变量返回 `None`。
pub fn default_state_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("bosk"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("bosk")
        })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
            Some(PathBuf::from(dir).join("bosk"))
        } else {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config").join("bosk"))
        }
    }
}

/// 配置与状态文件的存取器（`<state-dir>/fetch-schedule.json` 与可选的
/// `<state-dir>/fetch-status.json`）。写入为「临时文件 + rename」原子替换。
#[derive(Debug, Clone)]
pub struct ScheduleStore {
    state_dir: PathBuf,
}

impl ScheduleStore {
    /// 面向指定状态目录创建（测试 / `--state-dir` 覆盖）。
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
        }
    }

    /// 使用平台默认状态目录；环境变量缺失时返回 `None`。
    pub fn default_store() -> Option<Self> {
        default_state_dir().map(Self::new)
    }

    /// 状态目录。
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// 配置文件完整路径。
    pub fn config_path(&self) -> PathBuf {
        self.state_dir.join(SCHEDULE_FILE_NAME)
    }

    /// 可选状态文件完整路径。
    pub fn status_path(&self) -> PathBuf {
        self.state_dir.join(STATUS_FILE_NAME)
    }

    /// 定时更新状态文件完整路径（`<state-dir>/update-status.json`）。
    pub fn update_status_path(&self) -> PathBuf {
        self.state_dir.join(UPDATE_STATUS_FILE_NAME)
    }

    /// 加载配置：缺失 / 损坏 / 版本不匹配 / I/O 失败均回退默认并给出
    /// [`ConfigLoadIssue`]，不 panic。
    pub fn load(&self) -> LoadedConfig {
        let text = match fs::read_to_string(self.config_path()) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return LoadedConfig {
                    config: FetchScheduleConfig::default(),
                    issue: Some(ConfigLoadIssue::Missing),
                };
            }
            Err(err) => {
                return LoadedConfig {
                    config: FetchScheduleConfig::default(),
                    issue: Some(ConfigLoadIssue::Io(err.to_string())),
                };
            }
        };
        match serde_json::from_str::<FetchScheduleConfig>(&text) {
            Ok(mut config)
                if config.version == CONFIG_VERSION
                    || LEGACY_CONFIG_VERSIONS.contains(&config.version) =>
            {
                config.version = CONFIG_VERSION;
                LoadedConfig {
                    config,
                    issue: None,
                }
            }
            Ok(config) => LoadedConfig {
                config: FetchScheduleConfig::default(),
                issue: Some(ConfigLoadIssue::UnsupportedVersion(config.version)),
            },
            Err(err) => LoadedConfig {
                config: FetchScheduleConfig::default(),
                issue: Some(ConfigLoadIssue::Corrupt(err.to_string())),
            },
        }
    }

    /// 加载配置并在有问题时丢弃问题详情（调用方仍可经 [`Self::load`] 取原因）。
    pub fn load_config(&self) -> FetchScheduleConfig {
        self.load().config
    }

    /// 保存配置（建目录 + 临时文件 + rename 原子替换）。
    pub fn save(&self, config: &FetchScheduleConfig) -> io::Result<()> {
        fs::create_dir_all(&self.state_dir)?;
        let text = serde_json::to_string_pretty(config)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        atomic_write(&self.config_path(), text.as_bytes())
    }

    /// 写入可选的上次结果状态快照（`fetch-status.json`）。
    pub fn save_status(
        &self,
        statuses: &[FetchStatus],
        saved_at_ms: Option<TimestampMs>,
    ) -> io::Result<()> {
        fs::create_dir_all(&self.state_dir)?;
        let file = PersistedStatusFile {
            version: STATUS_VERSION,
            saved_at_ms,
            repos: statuses.to_vec(),
        };
        let text = serde_json::to_string_pretty(&file)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        atomic_write(&self.status_path(), text.as_bytes())
    }

    /// 读取状态快照；文件不存在返回 `Ok(None)`，损坏返回 `InvalidData`。
    pub fn load_status(&self) -> io::Result<Option<PersistedStatusFile>> {
        let text = match fs::read_to_string(self.status_path()) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    /// 写入可选的定时更新状态快照（`update-status.json`）。
    pub fn save_update_status(
        &self,
        statuses: &[UpdateStatus],
        saved_at_ms: Option<TimestampMs>,
    ) -> io::Result<()> {
        fs::create_dir_all(&self.state_dir)?;
        let file = PersistedUpdateStatusFile {
            version: UPDATE_STATUS_VERSION,
            saved_at_ms,
            repos: statuses.to_vec(),
        };
        let text = serde_json::to_string_pretty(&file)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        atomic_write(&self.update_status_path(), text.as_bytes())
    }

    /// 读取定时更新状态快照；文件不存在返回 `Ok(None)`，损坏返回 `InvalidData`。
    pub fn load_update_status(&self) -> io::Result<Option<PersistedUpdateStatusFile>> {
        let text = match fs::read_to_string(self.update_status_path()) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state".into());
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!("{file_name}.tmp-{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(err)
        }
    }
}
