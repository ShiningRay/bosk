//! 扫描结果 JSON 缓存（含版本号与 Unix 时间戳），load/save 与有效性检查。

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::ScanConfig;
use crate::error::{ScanError, ScanResult};
use crate::model::{DiscoveredRepo, RepoGroup, ScanReport, ScanStats};
use crate::path_util::{normalize_path, path_key, same_path};

/// 缓存格式版本；不兼容变更时递增，旧缓存加载返回 `UnsupportedCacheVersion`。
pub const CACHE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanCache {
    pub version: u32,
    pub timestamp_unix_secs: u64,
    pub root: std::path::PathBuf,
    pub config: ScanConfig,
    pub repos: Vec<DiscoveredRepo>,
    pub groups: Vec<RepoGroup>,
    pub stats: ScanStats,
}

impl ScanCache {
    pub fn now(report: &ScanReport, config: &ScanConfig) -> Self {
        let timestamp_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self::with_timestamp(report, config, timestamp_unix_secs)
    }

    pub fn with_timestamp(report: &ScanReport, config: &ScanConfig, ts: u64) -> Self {
        Self {
            version: CACHE_VERSION,
            timestamp_unix_secs: ts,
            root: report.root.clone(),
            config: config.clone(),
            repos: report.repos.clone(),
            groups: report.groups.clone(),
            stats: report.stats.clone(),
        }
    }

    pub fn into_report(self) -> ScanReport {
        ScanReport {
            root: self.root,
            repos: self.repos,
            groups: self.groups,
            stats: self.stats,
        }
    }

    pub fn to_report(&self) -> ScanReport {
        ScanReport {
            root: self.root.clone(),
            repos: self.repos.clone(),
            groups: self.groups.clone(),
            stats: self.stats.clone(),
        }
    }

    /// 校验缓存是否对应当前根目录与扫描配置（版本校验由 [`Self::load`] 负责）。
    pub fn is_valid_for(&self, root: &Path, config: &ScanConfig) -> bool {
        let expected_root = std::path::absolute(root)
            .map(|p| normalize_path(&p))
            .unwrap_or_else(|_| root.to_path_buf());
        self.version == CACHE_VERSION
            && same_path(&self.root, &expected_root)
            && self.config == *config
    }

    pub fn save(&self, path: &Path) -> ScanResult<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|source| ScanError::CacheIo {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(ScanError::CacheSerialize)?;
        fs::write(path, bytes).map_err(|source| ScanError::CacheIo {
            path: path.to_path_buf(),
            source,
        })
    }

    pub fn load(path: &Path) -> ScanResult<Self> {
        let bytes = fs::read(path).map_err(|source| ScanError::CacheIo {
            path: path.to_path_buf(),
            source,
        })?;
        let cache: Self =
            serde_json::from_slice(&bytes).map_err(|source| ScanError::CacheParse {
                path: path.to_path_buf(),
                source,
            })?;
        if cache.version != CACHE_VERSION {
            return Err(ScanError::UnsupportedCacheVersion {
                found: cache.version,
                expected: CACHE_VERSION,
            });
        }
        Ok(cache)
    }

    /// 加载并在版本/根目录/配置不匹配时返回 `None`。
    pub fn load_if_valid(
        path: &Path,
        root: &Path,
        config: &ScanConfig,
    ) -> ScanResult<Option<Self>> {
        let cache = Self::load(path)?;
        Ok(cache.is_valid_for(root, config).then_some(cache))
    }

    /// 缓存中仓库路径键集合（便于调用方做轻量对比/调试）。
    pub fn repo_keys(&self) -> Vec<String> {
        self.repos.iter().map(|r| path_key(&r.path)).collect()
    }
}
