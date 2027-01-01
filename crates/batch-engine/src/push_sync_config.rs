//! 推送自动同步策略配置（docs/plan.md §10.11 B / issue #60）。
//!
//! 持久化到 `<state-dir>/push-sync.json`（默认平台应用数据目录下的
//! `bosk/`，与 sync-scheduler 的 `fetch-schedule.json` 同一状态目录、独立
//! 文件，避免两个 crate 互相覆写）：
//! ```json
//! {
//!   "version": 1,
//!   "global": { "strategy": "auto_rebase", "allow_force_with_lease": false },
//!   "repos": {
//!     "C:/work/repo": { "strategy": "auto_merge", "allow_force_with_lease": false }
//!   }
//! }
//! ```
//! 缺失、JSON 损坏或版本不匹配均回退默认配置（`AutoRebase`、不启用
//! force）并报告 [`PushSyncConfigIssue`]，不 panic。旧文件缺少字段时由
//! serde 默认值补齐（全局默认 `AutoRebase`、仓库覆盖全部 `None`）。

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::layout::normalize_path_key;

/// 配置 schema 版本；不匹配则视为不可用并回退默认。
pub const PUSH_SYNC_CONFIG_VERSION: u32 = 1;
/// 配置文件名称（位于 `<state-dir>/`）。
pub const PUSH_SYNC_CONFIG_FILE_NAME: &str = "push-sync.json";

/// push 被拒（non-fast-forward / 远端领先）时的自动同步策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PushSyncStrategy {
    /// 默认：fetch → 远端领先 → 自动 `git rebase` → 重试 push。
    #[default]
    AutoRebase,
    /// fetch → 远端领先 → 自动 `git merge --no-edit`（可能产生 merge commit）→ 重试 push。
    AutoMerge,
    /// 返回需要用户确认的状态，不自动执行同步或重试。
    Ask,
    /// 不自动同步，保留原始 push 失败。
    Never,
}

impl PushSyncStrategy {
    /// 稳定短标签（配置 / 结果 / 状态展示）。
    pub fn label(self) -> &'static str {
        match self {
            Self::AutoRebase => "auto_rebase",
            Self::AutoMerge => "auto_merge",
            Self::Ask => "ask",
            Self::Never => "never",
        }
    }

    /// 从稳定短标签解析（持久化状态恢复用）。
    pub(crate) fn from_label(label: &str) -> Option<Self> {
        match label.trim() {
            "auto_rebase" | "autorebase" => Some(Self::AutoRebase),
            "auto_merge" | "automerge" => Some(Self::AutoMerge),
            "ask" => Some(Self::Ask),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

impl fmt::Display for PushSyncStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// 全局推送自动同步默认配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalPushSync {
    /// 默认策略（`AutoRebase`）。
    pub strategy: PushSyncStrategy,
    /// 是否显式允许 `--force-with-lease`（默认关闭，绝不隐式开启）。
    pub allow_force_with_lease: bool,
}

impl Default for GlobalPushSync {
    fn default() -> Self {
        Self {
            strategy: PushSyncStrategy::AutoRebase,
            allow_force_with_lease: false,
        }
    }
}

/// 仓库级覆盖（字段为 `None` 时继承全局）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPushSyncOverride {
    /// 覆盖全局策略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<PushSyncStrategy>,
    /// 覆盖全局 force-with-lease 开关。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_force_with_lease: Option<bool>,
}

impl RepoPushSyncOverride {
    /// 是否所有字段均未设置（空覆盖）。
    pub fn is_empty(&self) -> bool {
        self.strategy.is_none() && self.allow_force_with_lease.is_none()
    }
}

/// 推送自动同步配置根结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushSyncConfig {
    /// schema 版本（当前 [`PUSH_SYNC_CONFIG_VERSION`]）。
    pub version: u32,
    /// 全局默认。
    #[serde(default)]
    pub global: GlobalPushSync,
    /// 仓库级覆盖：规范化仓库路径 key → 覆盖项。
    #[serde(default)]
    pub repos: BTreeMap<String, RepoPushSyncOverride>,
}

impl Default for PushSyncConfig {
    fn default() -> Self {
        Self {
            version: PUSH_SYNC_CONFIG_VERSION,
            global: GlobalPushSync::default(),
            repos: BTreeMap::new(),
        }
    }
}

/// 合并全局与仓库覆盖后的生效推送同步策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPushSync {
    /// 生效策略。
    pub strategy: PushSyncStrategy,
    /// 生效的显式 `--force-with-lease` 开关（默认 false）。
    pub allow_force_with_lease: bool,
}

impl PushSyncConfig {
    /// 以全局默认构造空覆盖配置。
    pub fn new(global: GlobalPushSync) -> Self {
        Self {
            version: PUSH_SYNC_CONFIG_VERSION,
            global,
            repos: BTreeMap::new(),
        }
    }

    /// 写仓库级覆盖；空覆盖等价删除。
    pub fn set_repo_override(
        &mut self,
        repo: impl AsRef<Path>,
        override_: RepoPushSyncOverride,
    ) -> Option<RepoPushSyncOverride> {
        let key = push_repo_key(repo.as_ref());
        if override_.is_empty() {
            self.repos.remove(&key)
        } else {
            self.repos.insert(key, override_)
        }
    }

    /// 删除仓库级覆盖。
    pub fn clear_repo_override(&mut self, repo: impl AsRef<Path>) -> Option<RepoPushSyncOverride> {
        self.repos.remove(&push_repo_key(repo.as_ref()))
    }

    /// 按规范化 key 查仓库覆盖（Windows 下大小写不敏感）。
    pub fn repo_override_for_key(&self, key: &str) -> Option<&RepoPushSyncOverride> {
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

    /// 计算某仓库生效策略（内置默认 ← 全局 ← 仓库覆盖）。
    pub fn resolve(&self, repo: &Path) -> ResolvedPushSync {
        self.resolve_key(&push_repo_key(repo))
    }

    /// 按规范化 key 计算生效策略。
    pub fn resolve_key(&self, key: &str) -> ResolvedPushSync {
        let repo_override = self.repo_override_for_key(key);
        ResolvedPushSync {
            strategy: repo_override
                .and_then(|o| o.strategy)
                .unwrap_or(self.global.strategy),
            allow_force_with_lease: repo_override
                .and_then(|o| o.allow_force_with_lease)
                .unwrap_or(self.global.allow_force_with_lease),
        }
    }
}

/// 推送配置使用的仓库路径规范化 key。
pub fn push_repo_key(repo: &Path) -> String {
    normalize_path_key(repo)
}

/// 配置加载问题（用于回退默认时向调用方说明原因）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushSyncConfigIssue {
    /// 配置文件不存在（首次运行）。
    Missing,
    /// JSON 解析失败或字段非法。
    Corrupt(String),
    /// 版本字段不是 [`PUSH_SYNC_CONFIG_VERSION`]。
    UnsupportedVersion(u32),
    /// 读文件 I/O 失败。
    Io(String),
}

impl fmt::Display for PushSyncConfigIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("push sync config file missing; using defaults"),
            Self::Corrupt(message) => {
                write!(f, "push sync config corrupt; using defaults: {message}")
            }
            Self::UnsupportedVersion(version) => write!(
                f,
                "push sync config version {version} unsupported (expected {PUSH_SYNC_CONFIG_VERSION}); using defaults"
            ),
            Self::Io(message) => {
                write!(f, "push sync config unreadable; using defaults: {message}")
            }
        }
    }
}

impl std::error::Error for PushSyncConfigIssue {}

/// 加载结果：配置 + 回退原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPushSyncConfig {
    /// 可用配置（问题存在时为默认配置）。
    pub config: PushSyncConfig,
    /// 缺失/损坏/版本不匹配等回退原因；正常加载为 `None`。
    pub issue: Option<PushSyncConfigIssue>,
}

impl LoadedPushSyncConfig {
    /// 是否发生了默认值回退。
    pub fn recovered(&self) -> bool {
        self.issue.is_some()
    }
}

/// 推送自动同步配置存取器（`<state-dir>/push-sync.json`，临时文件 + rename
/// 原子替换）。
#[derive(Debug, Clone)]
pub struct PushSyncStore {
    state_dir: PathBuf,
}

impl PushSyncStore {
    /// 面向指定状态目录创建。
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
        }
    }

    /// 状态目录。
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// 配置文件完整路径。
    pub fn config_path(&self) -> PathBuf {
        self.state_dir.join(PUSH_SYNC_CONFIG_FILE_NAME)
    }

    /// 加载配置：缺失 / 损坏 / 版本不匹配 / I/O 失败均回退默认并给出
    /// [`PushSyncConfigIssue`]，不 panic。
    pub fn load(&self) -> LoadedPushSyncConfig {
        let text = match fs::read_to_string(self.config_path()) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return LoadedPushSyncConfig {
                    config: PushSyncConfig::default(),
                    issue: Some(PushSyncConfigIssue::Missing),
                };
            }
            Err(err) => {
                return LoadedPushSyncConfig {
                    config: PushSyncConfig::default(),
                    issue: Some(PushSyncConfigIssue::Io(err.to_string())),
                };
            }
        };
        match serde_json::from_str::<PushSyncConfig>(&text) {
            Ok(mut config) if config.version == PUSH_SYNC_CONFIG_VERSION => {
                config.version = PUSH_SYNC_CONFIG_VERSION;
                LoadedPushSyncConfig {
                    config,
                    issue: None,
                }
            }
            Ok(config) => LoadedPushSyncConfig {
                config: PushSyncConfig::default(),
                issue: Some(PushSyncConfigIssue::UnsupportedVersion(config.version)),
            },
            Err(err) => LoadedPushSyncConfig {
                config: PushSyncConfig::default(),
                issue: Some(PushSyncConfigIssue::Corrupt(err.to_string())),
            },
        }
    }

    /// 加载配置并丢弃问题详情。
    pub fn load_config(&self) -> PushSyncConfig {
        self.load().config
    }

    /// 保存配置（建目录 + 临时文件 + rename 原子替换）。
    pub fn save(&self, config: &PushSyncConfig) -> io::Result<()> {
        fs::create_dir_all(&self.state_dir)?;
        let text = serde_json::to_string_pretty(config)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        atomic_write(&self.config_path(), text.as_bytes())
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
