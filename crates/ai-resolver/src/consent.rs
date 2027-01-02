//! 每仓库首次使用 AI 功能的显式同意记录（本地 JSON）。
//!
//! 记录按 `repo_key + provider` 建索引，每条记录携带用途集合（`purposes`）：
//! `conflict_resolution` 与 `commit_message` 显式隔离，不互相默认并入
//! （docs/plan.md §10.7）。未经指定用途同意时调用方必须返回
//! [`AiError::ConsentRequired`](crate::AiError::ConsentRequired) 并且不发送任何
//! 网络请求。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::AiError;

/// 同意记录文件格式版本（兼容旧版单用途 `purpose` 字段读取）。
pub const CONSENT_VERSION: u32 = 1;
/// 用途：AI 冲突合并建议。
pub const PURPOSE_CONFLICT_RESOLUTION: &str = "conflict_resolution";
/// 用途：AI 提交信息生成（与冲突合并隔离，不默认并入）。
pub const PURPOSE_COMMIT_MESSAGE: &str = "commit_message";

/// 结构化用途枚举（供集合授权 API 使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsentPurpose {
    /// AI 冲突合并建议。
    ConflictResolution,
    /// AI 提交信息生成。
    CommitMessage,
}

impl ConsentPurpose {
    /// 稳定字符串（与 [`PURPOSE_CONFLICT_RESOLUTION`] / [`PURPOSE_COMMIT_MESSAGE`] 一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConflictResolution => PURPOSE_CONFLICT_RESOLUTION,
            Self::CommitMessage => PURPOSE_COMMIT_MESSAGE,
        }
    }

    /// 解析用途字符串；未知用途返回 `None`。
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw {
            PURPOSE_CONFLICT_RESOLUTION => Some(Self::ConflictResolution),
            PURPOSE_COMMIT_MESSAGE => Some(Self::CommitMessage),
            _ => None,
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// 单条同意记录（一个 repo + provider 对应一组显式用途）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsentEntry {
    /// 仓库标识（调用方约定，通常为仓库路径）。
    pub repo_key: String,
    /// provider 标识（见 `ProviderConfig::provider_id`）。
    pub provider: String,
    /// 已同意的用途集合（显式列出；不会因旧记录自动扩展）。
    pub purposes: BTreeSet<String>,
    /// 最近一次授权时间（Unix 秒）。
    pub granted_at: u64,
}

/// 兼容旧版单用途字段的读取形态。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConsentEntry {
    repo_key: String,
    provider: String,
    #[serde(default)]
    purpose: Option<String>,
    #[serde(default)]
    purposes: Vec<String>,
    granted_at: u64,
}

impl RawConsentEntry {
    fn into_entry(self) -> ConsentEntry {
        let mut purposes = BTreeSet::new();
        if let Some(purpose) = self.purpose
            && !purpose.trim().is_empty()
        {
            purposes.insert(purpose);
        }
        for purpose in self.purposes {
            if !purpose.trim().is_empty() {
                purposes.insert(purpose);
            }
        }
        ConsentEntry {
            repo_key: self.repo_key,
            provider: self.provider,
            purposes,
            granted_at: self.granted_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsentFile {
    version: u32,
    entries: Vec<ConsentEntry>,
}

/// 旧版文件读取形态（`entries` 为单用途条目）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConsentFile {
    version: u32,
    entries: Vec<RawConsentEntry>,
}

/// 本地 JSON 同意记录存储（也可纯内存使用，适合测试）。
#[derive(Debug, Clone)]
pub struct ConsentStore {
    path: Option<PathBuf>,
    entries: BTreeMap<(String, String), ConsentEntry>,
}

impl ConsentStore {
    /// 纯内存存储（不落盘）。
    pub fn in_memory() -> Self {
        Self {
            path: None,
            entries: BTreeMap::new(),
        }
    }

    /// 打开（或延迟创建）本地同意记录文件。
    ///
    /// 文件不存在视为空记录；文件存在但 JSON 损坏或版本不支持时拒绝并返回
    /// [`AiError::ConsentStore`]，不覆盖已有文件。旧版单用途 `purpose` 条目会被
    /// 读取为仅含该用途的集合，不会自动扩展为其它用途。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, AiError> {
        let path = path.as_ref().to_path_buf();
        match fs::read(&path) {
            Ok(bytes) => {
                let file: RawConsentFile = serde_json::from_slice(&bytes)
                    .map_err(|err| AiError::ConsentStore(format!("同意记录 JSON 损坏：{err}")))?;
                if file.version != CONSENT_VERSION {
                    return Err(AiError::ConsentStore(format!(
                        "不支持的同意记录版本 {}（期望 {}）",
                        file.version, CONSENT_VERSION
                    )));
                }
                let mut entries: BTreeMap<(String, String), ConsentEntry> = BTreeMap::new();
                for raw in file.entries {
                    let entry = raw.into_entry();
                    let key = (entry.repo_key.clone(), entry.provider.clone());
                    match entries.get_mut(&key) {
                        Some(existing) => {
                            existing.purposes.extend(entry.purposes);
                            existing.granted_at = existing.granted_at.max(entry.granted_at);
                        }
                        None => {
                            entries.insert(key, entry);
                        }
                    }
                }
                Ok(Self {
                    path: Some(path),
                    entries,
                })
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                path: Some(path),
                entries: BTreeMap::new(),
            }),
            Err(err) => Err(AiError::ConsentStore(format!(
                "读取同意记录 {} 失败：{err}",
                path.display()
            ))),
        }
    }

    /// 关联的本地文件路径（纯内存存储为 `None`）。
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 该仓库是否仍需对指定 provider 取得「冲突合并」用途的同意
    /// （兼容 #54 的默认用途）。
    pub fn requires_consent(&self, repo_key: &str, provider: &str) -> bool {
        self.requires_consent_for(repo_key, provider, PURPOSE_CONFLICT_RESOLUTION)
    }

    /// 该仓库是否仍需对指定 provider 取得指定用途的同意。
    pub fn requires_consent_for(&self, repo_key: &str, provider: &str, purpose: &str) -> bool {
        !self.has_consent(repo_key, provider, purpose)
    }

    /// 该仓库是否仍需对指定 provider 取得指定用途枚举的同意。
    pub fn requires_consent_purpose(
        &self,
        repo_key: &str,
        provider: &str,
        purpose: ConsentPurpose,
    ) -> bool {
        self.requires_consent_for(repo_key, provider, purpose.as_str())
    }

    /// 给定用途集合是否全部缺失检查；任一用途未同意即返回 `true`。
    pub fn requires_consents(
        &self,
        repo_key: &str,
        provider: &str,
        purposes: &[ConsentPurpose],
    ) -> bool {
        !self.has_consents(repo_key, provider, purposes)
    }

    /// 给定用途集合是否全部已同意（空集合视为已同意）。
    pub fn has_consents(
        &self,
        repo_key: &str,
        provider: &str,
        purposes: &[ConsentPurpose],
    ) -> bool {
        purposes
            .iter()
            .all(|purpose| self.has_consent(repo_key, provider, purpose.as_str()))
    }

    /// 是否已有指定用途的同意。
    pub fn has_consent(&self, repo_key: &str, provider: &str, purpose: &str) -> bool {
        self.entries
            .get(&(repo_key.to_string(), provider.to_string()))
            .is_some_and(|entry| entry.purposes.contains(purpose))
    }

    /// 是否已有指定用途枚举的同意。
    pub fn has_consent_purpose(
        &self,
        repo_key: &str,
        provider: &str,
        purpose: ConsentPurpose,
    ) -> bool {
        self.has_consent(repo_key, provider, purpose.as_str())
    }

    /// 授予「冲突合并」用途同意并持久化（兼容 #54 API）。
    pub fn grant_consent(&mut self, repo_key: &str, provider: &str) -> Result<(), AiError> {
        self.grant_consent_for(repo_key, provider, PURPOSE_CONFLICT_RESOLUTION)
    }

    /// 授予指定用途同意并持久化（同一 repo+provider 的其他用途保持不变）。
    pub fn grant_consent_for(
        &mut self,
        repo_key: &str,
        provider: &str,
        purpose: &str,
    ) -> Result<(), AiError> {
        if repo_key.trim().is_empty() || provider.trim().is_empty() || purpose.trim().is_empty() {
            return Err(AiError::Config(
                "repo_key / provider / purpose 不能为空".to_string(),
            ));
        }
        let key = (repo_key.to_string(), provider.to_string());
        let entry = self.entries.entry(key).or_insert_with(|| ConsentEntry {
            repo_key: repo_key.to_string(),
            provider: provider.to_string(),
            purposes: BTreeSet::new(),
            granted_at: unix_now(),
        });
        entry.purposes.insert(purpose.to_string());
        entry.granted_at = unix_now();
        self.persist()
    }

    /// 一次授予多个用途（例如 `[ConflictResolution, CommitMessage]`）。
    pub fn grant_consents(
        &mut self,
        repo_key: &str,
        provider: &str,
        purposes: &[ConsentPurpose],
    ) -> Result<(), AiError> {
        if repo_key.trim().is_empty() || provider.trim().is_empty() {
            return Err(AiError::Config("repo_key / provider 不能为空".to_string()));
        }
        if purposes.is_empty() {
            return Err(AiError::Config("至少需要一个同意用途".to_string()));
        }
        let key = (repo_key.to_string(), provider.to_string());
        let entry = self.entries.entry(key).or_insert_with(|| ConsentEntry {
            repo_key: repo_key.to_string(),
            provider: provider.to_string(),
            purposes: BTreeSet::new(),
            granted_at: unix_now(),
        });
        for purpose in purposes {
            entry.purposes.insert(purpose.as_str().to_string());
        }
        entry.granted_at = unix_now();
        self.persist()
    }

    /// 撤销「冲突合并」用途同意（返回是否确有记录被移除；兼容 #54 API）。
    pub fn revoke(&mut self, repo_key: &str, provider: &str) -> Result<bool, AiError> {
        self.revoke_for(repo_key, provider, PURPOSE_CONFLICT_RESOLUTION)
    }

    /// 撤销指定用途同意（返回是否确有该用途被移除；同一记录的其他用途保留）。
    pub fn revoke_for(
        &mut self,
        repo_key: &str,
        provider: &str,
        purpose: &str,
    ) -> Result<bool, AiError> {
        let key = (repo_key.to_string(), provider.to_string());
        let removed = match self.entries.get_mut(&key) {
            Some(entry) => {
                let removed = entry.purposes.remove(purpose);
                if entry.purposes.is_empty() {
                    self.entries.remove(&key);
                }
                removed
            }
            None => false,
        };
        if removed {
            self.persist()?;
        }
        Ok(removed)
    }

    /// 撤销指定用途枚举的同意。
    pub fn revoke_consent_purpose(
        &mut self,
        repo_key: &str,
        provider: &str,
        purpose: ConsentPurpose,
    ) -> Result<bool, AiError> {
        self.revoke_for(repo_key, provider, purpose.as_str())
    }

    /// 撤销该 repo+provider 的全部用途同意。
    pub fn revoke_all(&mut self, repo_key: &str, provider: &str) -> Result<bool, AiError> {
        let removed = self
            .entries
            .remove(&(repo_key.to_string(), provider.to_string()))
            .is_some();
        if removed {
            self.persist()?;
        }
        Ok(removed)
    }

    /// 当前全部同意记录（按 repo/provider 排序）。
    pub fn entries(&self) -> impl Iterator<Item = &ConsentEntry> {
        self.entries.values()
    }

    fn persist(&self) -> Result<(), AiError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| AiError::Io {
                path: parent.to_path_buf(),
                message: err.to_string(),
            })?;
        }
        let file = ConsentFile {
            version: CONSENT_VERSION,
            entries: self.entries.values().cloned().collect(),
        };
        let json = serde_json::to_vec_pretty(&file)
            .map_err(|err| AiError::ConsentStore(format!("序列化同意记录失败：{err}")))?;
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "ai-consent.json".to_string());
        let tmp = path.with_file_name(format!(
            ".{file_name}.{}.{}.tmp",
            std::process::id(),
            unix_now()
        ));
        fs::write(&tmp, &json).map_err(|err| AiError::Io {
            path: tmp.clone(),
            message: err.to_string(),
        })?;
        if let Err(err) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(AiError::Io {
                path: path.clone(),
                message: err.to_string(),
            });
        }
        Ok(())
    }
}
