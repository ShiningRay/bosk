//! 全局身份配置（`<state-dir>/identities.json`）与持久化。
//!
//! 配置模型：
//! ```json
//! {
//!   "version": 1,
//!   "profiles": [ ... ],
//!   "default_profile": "personal",
//!   "dir_rules": [
//!     { "pattern": "~/work/**", "profile": "work" }
//!   ],
//!   "remote_rules": [
//!     { "pattern": "git@github.com:work-org/**", "profile": "work" }
//!   ]
//! }
//! ```
//!
//! 仓库显式绑定（`repo_bindings`）**不**写入本文件，而是保存在各仓库
//! `<repo>/.git/bosk-settings.json` 的 `identity.profile` 键（见 [`crate::repo_binding`]），
//! 避免把同一绑定存两份。
//!
//! 读取容错：文件缺失 / JSON 损坏 / 版本不匹配 / I/O 失败均回退到默认空配置并给出
//! [`ConfigLoadIssue`]，不 panic。

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::IdentityProfile;
use crate::util::{atomic_write, default_state_dir};

/// 身份配置 schema 版本；不匹配则回退默认并报告。
pub const CONFIG_VERSION: u32 = 1;
/// 全局身份配置文件名（位于 `<state-dir>/`）。
pub const IDENTITIES_FILE_NAME: &str = "identities.json";

/// 目录规则：repo 路径匹配 glob 时套用指定 profile。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirRule {
    /// 目录 glob（支持 `~`、`*`、`**`、`?`），如 `~/work/**`。
    pub pattern: String,
    /// 目标 profile id。
    pub profile: String,
}

/// remote URL 规则：仓库任一 remote URL 匹配 glob 时套用指定 profile。
///
/// 模式语义对齐 git `includeIf "hasconfig:remote.*.url:<pattern>"`（大小写敏感，
/// `*` 不跨 `/`，`**` 可跨组件），如 `git@github.com:work-org/**`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRule {
    /// remote URL glob。
    pub pattern: String,
    /// 目标 profile id。
    pub profile: String,
}

/// 全局身份配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IdentityConfig {
    /// schema 版本。
    pub version: u32,
    /// 所有身份档案。
    pub profiles: Vec<IdentityProfile>,
    /// 默认 profile id；`None` 表示未配置默认身份（无匹配时解析返回 `None`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    /// 目录规则（多条命中时取最具体规则，见 [`crate::resolve`]）。
    pub dir_rules: Vec<DirRule>,
    /// remote URL 规则（多条命中时取最具体规则）。
    pub remote_rules: Vec<RemoteRule>,
}

impl Default for IdentityConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            profiles: Vec::new(),
            default_profile: None,
            dir_rules: Vec::new(),
            remote_rules: Vec::new(),
        }
    }
}

impl IdentityConfig {
    /// 空配置（与 [`Default`] 相同）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 按 id 查找 profile。
    pub fn profile_by_id(&self, id: &str) -> Option<&IdentityProfile> {
        self.profiles.iter().find(|profile| profile.id == id)
    }

    /// 默认 profile（若存在且 id 有效）。
    pub fn default_profile_entry(&self) -> Option<&IdentityProfile> {
        self.default_profile
            .as_deref()
            .and_then(|id| self.profile_by_id(id))
    }

    /// 基础校验：返回可读问题列表（空表示通过）。
    pub fn validation_issues(&self) -> Vec<String> {
        let mut issues = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for profile in &self.profiles {
            if profile.id.is_empty() {
                issues.push("profile id must not be empty".to_string());
            } else if !seen.insert(profile.id.as_str()) {
                issues.push(format!("duplicate profile id: {}", profile.id));
            }
        }
        if let Some(default_id) = self.default_profile.as_deref()
            && self.profile_by_id(default_id).is_none()
        {
            issues.push(format!(
                "default_profile references unknown profile: {default_id}"
            ));
        }
        for rule in &self.dir_rules {
            if self.profile_by_id(&rule.profile).is_none() {
                issues.push(format!(
                    "dir rule {:?} references unknown profile: {}",
                    rule.pattern, rule.profile
                ));
            }
        }
        for rule in &self.remote_rules {
            if self.profile_by_id(&rule.profile).is_none() {
                issues.push(format!(
                    "remote rule {:?} references unknown profile: {}",
                    rule.pattern, rule.profile
                ));
            }
        }
        issues
    }
}

/// 配置加载回退原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigLoadIssue {
    /// 文件不存在（首次使用）。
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
            Self::Missing => f.write_str("identities config file missing; using empty defaults"),
            Self::Corrupt(message) => {
                write!(
                    f,
                    "identities config corrupt; using empty defaults: {message}"
                )
            }
            Self::UnsupportedVersion(version) => write!(
                f,
                "identities config version {version} unsupported (expected {CONFIG_VERSION}); using empty defaults"
            ),
            Self::Io(message) => {
                write!(
                    f,
                    "identities config unreadable; using empty defaults: {message}"
                )
            }
        }
    }
}

impl std::error::Error for ConfigLoadIssue {}

/// 加载结果：配置 + 回退原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedIdentityConfig {
    /// 可用配置（发生问题时为空默认配置）。
    pub config: IdentityConfig,
    /// 缺失 / 损坏 / 版本不匹配等回退原因；正常加载为 `None`。
    pub issue: Option<ConfigLoadIssue>,
}

impl LoadedIdentityConfig {
    /// 是否发生了默认值回退。
    pub fn recovered(&self) -> bool {
        self.issue.is_some()
    }
}

/// 身份配置存取器（`<state-dir>/identities.json`）。写入为临时文件 + rename 原子替换。
#[derive(Debug, Clone)]
pub struct IdentityStore {
    state_dir: PathBuf,
}

impl IdentityStore {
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

    /// 配置文件完整路径（`<state-dir>/identities.json`）。
    pub fn config_path(&self) -> PathBuf {
        self.state_dir.join(IDENTITIES_FILE_NAME)
    }

    /// 加载配置：缺失 / 损坏 / 版本不匹配 / I/O 失败均回退空默认配置并给出原因。
    pub fn load(&self) -> LoadedIdentityConfig {
        let text = match fs::read_to_string(self.config_path()) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return LoadedIdentityConfig {
                    config: IdentityConfig::default(),
                    issue: Some(ConfigLoadIssue::Missing),
                };
            }
            Err(err) => {
                return LoadedIdentityConfig {
                    config: IdentityConfig::default(),
                    issue: Some(ConfigLoadIssue::Io(err.to_string())),
                };
            }
        };
        match serde_json::from_str::<IdentityConfig>(&text) {
            Ok(config) if config.version == CONFIG_VERSION => LoadedIdentityConfig {
                config,
                issue: None,
            },
            Ok(config) => LoadedIdentityConfig {
                config: IdentityConfig::default(),
                issue: Some(ConfigLoadIssue::UnsupportedVersion(config.version)),
            },
            Err(err) => LoadedIdentityConfig {
                config: IdentityConfig::default(),
                issue: Some(ConfigLoadIssue::Corrupt(err.to_string())),
            },
        }
    }

    /// 加载并丢弃回退原因（调用方仍可经 [`Self::load`] 取原因）。
    pub fn load_config(&self) -> IdentityConfig {
        self.load().config
    }

    /// 保存配置（建目录 + 临时文件 + rename 原子替换）。
    pub fn save(&self, config: &IdentityConfig) -> io::Result<()> {
        fs::create_dir_all(&self.state_dir)?;
        let text = serde_json::to_string_pretty(config)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        let text = format!("{text}\n");
        atomic_write(&self.config_path(), text.as_bytes())
    }
}
