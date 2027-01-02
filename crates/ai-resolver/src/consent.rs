//! 每仓库首次使用 AI 功能的显式同意记录（本地 JSON）。
//!
//! 记录按 `repo_key + provider + purpose` 建索引；未经同意时调用方必须返回
//! [`AiError::ConsentRequired`](crate::AiError::ConsentRequired) 并且不发送任何
//! 网络请求。用途（purpose）显式区分：`conflict_resolution` 与未来的
//! `commit_message` 不互相默认并入（docs/plan.md §10.7）。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::AiError;

/// 同意记录文件格式版本。
pub const CONSENT_VERSION: u32 = 1;
/// 用途：AI 冲突合并建议。
pub const PURPOSE_CONFLICT_RESOLUTION: &str = "conflict_resolution";
/// 用途：AI 提交信息生成（预留，不与冲突合并合并同意）。
pub const PURPOSE_COMMIT_MESSAGE: &str = "commit_message";

fn default_purpose() -> String {
    PURPOSE_CONFLICT_RESOLUTION.to_string()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// 单条同意记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsentEntry {
    /// 仓库标识（调用方约定，通常为仓库路径）。
    pub repo_key: String,
    /// provider 标识（见 `ProviderConfig::provider_id`）。
    pub provider: String,
    /// 用途（默认 `conflict_resolution`）。
    #[serde(default = "default_purpose")]
    pub purpose: String,
    /// 授权时间（Unix 秒）。
    pub granted_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsentFile {
    version: u32,
    entries: Vec<ConsentEntry>,
}

/// 本地 JSON 同意记录存储（也可纯内存使用，适合测试）。
#[derive(Debug, Clone)]
pub struct ConsentStore {
    path: Option<PathBuf>,
    entries: BTreeMap<(String, String, String), ConsentEntry>,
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
    /// [`AiError::ConsentStore`]，不覆盖已有文件。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, AiError> {
        let path = path.as_ref().to_path_buf();
        match fs::read(&path) {
            Ok(bytes) => {
                let file: ConsentFile = serde_json::from_slice(&bytes)
                    .map_err(|err| AiError::ConsentStore(format!("同意记录 JSON 损坏：{err}")))?;
                if file.version != CONSENT_VERSION {
                    return Err(AiError::ConsentStore(format!(
                        "不支持的同意记录版本 {}（期望 {}）",
                        file.version, CONSENT_VERSION
                    )));
                }
                let mut entries = BTreeMap::new();
                for entry in file.entries {
                    entries.insert(
                        (
                            entry.repo_key.clone(),
                            entry.provider.clone(),
                            entry.purpose.clone(),
                        ),
                        entry,
                    );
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

    /// 该仓库是否仍需对指定 provider 取得「冲突合并」用途的同意。
    pub fn requires_consent(&self, repo_key: &str, provider: &str) -> bool {
        !self.has_consent(repo_key, provider, PURPOSE_CONFLICT_RESOLUTION)
    }

    /// 是否已有指定用途的同意。
    pub fn has_consent(&self, repo_key: &str, provider: &str, purpose: &str) -> bool {
        self.entries.contains_key(&(
            repo_key.to_string(),
            provider.to_string(),
            purpose.to_string(),
        ))
    }

    /// 授予「冲突合并」用途同意并持久化。
    pub fn grant_consent(&mut self, repo_key: &str, provider: &str) -> Result<(), AiError> {
        self.grant_consent_for(repo_key, provider, PURPOSE_CONFLICT_RESOLUTION)
    }

    /// 授予指定用途同意并持久化。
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
        let entry = ConsentEntry {
            repo_key: repo_key.to_string(),
            provider: provider.to_string(),
            purpose: purpose.to_string(),
            granted_at: unix_now(),
        };
        self.entries.insert(
            (
                entry.repo_key.clone(),
                entry.provider.clone(),
                entry.purpose.clone(),
            ),
            entry,
        );
        self.persist()
    }

    /// 撤销「冲突合并」用途同意（返回是否确有记录被移除）。
    pub fn revoke(&mut self, repo_key: &str, provider: &str) -> Result<bool, AiError> {
        self.revoke_for(repo_key, provider, PURPOSE_CONFLICT_RESOLUTION)
    }

    /// 撤销指定用途同意（返回是否确有记录被移除）。
    pub fn revoke_for(
        &mut self,
        repo_key: &str,
        provider: &str,
        purpose: &str,
    ) -> Result<bool, AiError> {
        let removed = self
            .entries
            .remove(&(
                repo_key.to_string(),
                provider.to_string(),
                purpose.to_string(),
            ))
            .is_some();
        if removed {
            self.persist()?;
        }
        Ok(removed)
    }

    /// 当前全部同意记录（按 repo/provider/purpose 排序）。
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
