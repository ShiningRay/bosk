//! 更新器持久化状态（`updater-state.json`）与安装结果记录。
//!
//! 记录：上次检查时间与结果、当前/最新版本、已下载产物与验签状态、
//! 最近一次安装（目标版本、旧版本备份路径、状态与消息）、首次运行生成的安装 ID
//! （用于灰度稳定分桶）以及更新历史（尝试/成功/失败/回滚原因）。
//! 状态文件全部通过同目录临时文件 + 原子替换写入，且只写非机密信息。

use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{error::UpdaterError, fsutil::atomic_write_json, signature::VerifiedSignatureInfo};

/// 当前状态文件 schema 版本。
pub const STATE_SCHEMA_VERSION: u32 = 1;
/// 状态文件名。
pub const STATE_FILE_NAME: &str = "updater-state.json";
/// 更新历史保留的最大条数（超出后丢弃最旧条目）。
pub const MAX_UPDATE_HISTORY: usize = 50;

/// 当前 Unix 时间（秒）；系统时钟早于 1970 时返回 0。
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 已下载产物的记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadRecord {
    /// 产物版本（semver 字符串）。
    pub version: String,
    /// 下载并校验通过后 staging 中的最终文件路径。
    pub artifact_path: PathBuf,
    /// 校验通过的 SHA-256（小写 hex）。
    pub sha256: String,
    /// 文件字节数。
    pub size: u64,
    /// 下载通道字符串（`stable` / `beta`）。
    pub channel: String,
    /// 下载完成时间（Unix 秒）。
    pub downloaded_at_unix: u64,
    /// 签名验证状态描述：`verified` / `unsigned` / `unverified_no_key`。
    pub signature_status: String,
    /// 签名验证详情（验签通过时填写；未签名时说明原因）。
    pub signature_note: Option<String>,
    /// 验签详情结构（通过时存在）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_signature: Option<VerifiedSignatureInfo>,
}

/// 签名状态常量字符串。
pub mod signature_status {
    /// 已用公钥验证签名通过。
    pub const VERIFIED: &str = "verified";
    /// 未提供签名且未强制要求签名（仅校验 SHA-256）。
    pub const UNSIGNED: &str = "unsigned";
    /// 产物附带了签名，但未配置公钥，无法验证（未强制要求签名时允许）。
    pub const UNVERIFIED_NO_KEY: &str = "unverified_no_key";
}

/// 安装流程状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallStatus {
    /// 已生成安装计划并派出更新助手（等待旧进程退出/执行替换）。
    Scheduled,
    /// 正在执行替换。
    Applying,
    /// 新版本替换完成并已拉起（或无需拉起）。
    Succeeded,
    /// 安装失败（若已有备份则已尝试恢复）。
    Failed,
    /// 替换/健康检查失败，已自动从备份恢复旧版本。
    RolledBack,
}

/// 更新历史事件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateHistoryEvent {
    /// 安装尝试（安装计划已生成/更新助手开始执行）。
    Attempt,
    /// 安装/升级成功。
    Succeeded,
    /// 安装失败（或下载/安装被策略拒绝）。
    Failed,
    /// 健康检查/拉起失败后自动回滚到旧版本。
    AutoRolledBack,
    /// 检查发现当前版本被撤回（yanked），发出回滚提示。
    RollbackRequested,
    /// 手动或按回滚指令完成回滚到旧版本备份。
    ManualRollback,
}

/// 一条更新历史记录（追加写入 `updater-state.json` 的 `update_history`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateHistoryEntry {
    /// 事件发生时间（Unix 秒）。
    pub timestamp_unix: u64,
    /// 事件类型。
    pub event: UpdateHistoryEvent,
    /// 升级/回滚前版本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_version: Option<String>,
    /// 目标/回滚版本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_version: Option<String>,
    /// 涉及的旧版本备份路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<PathBuf>,
    /// 失败/回滚原因（成功时为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 人类可读说明。
    pub message: String,
}

/// 最近一次安装记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRecord {
    /// 目标安装目录或目标二进制路径。
    pub target: PathBuf,
    /// 目标版本。
    pub target_version: String,
    /// 旧版本备份路径（保留旧版本供回滚；位于目标同卷同级目录）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<PathBuf>,
    /// 安装状态。
    pub status: InstallStatus,
    /// 状态更新时间（Unix 秒）。
    pub updated_at_unix: u64,
    /// 说明信息。
    pub message: String,
    /// 更新助手写出的机器可读结果文件路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_file: Option<PathBuf>,
    /// 升级前的旧版本号（用于 yanked 回滚定位旧备份）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
    /// 失败/回滚原因（成功时为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// 更新器状态文件内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdaterState {
    /// schema 版本。
    pub schema_version: u32,
    /// 首次运行生成并持久化的安装 ID（灰度稳定分桶依据；非机密随机 ID）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_id: Option<String>,
    /// 当前通道。
    pub channel: String,
    /// 最近检查时间（Unix 秒）。
    pub last_check_at_unix: Option<u64>,
    /// 最近检查结果：`update_available` / `up_to_date` / `error`。
    pub last_check_result: Option<String>,
    /// 当前运行版本（检查时上报）。
    pub current_version: Option<String>,
    /// 远端最新可用版本（检查时解析到）。
    pub latest_version: Option<String>,
    /// 最近检查到的 release notes。
    pub notes: Option<String>,
    /// 最近检查错误信息（成功检查时清空）。
    pub last_error: Option<String>,
    /// 最近检查的说明/拦截原因（如灰度未命中、冻结原因、yanked 回滚提示）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check_message: Option<String>,
    /// 最近一次成功下载并校验完成的产物记录。
    pub last_download: Option<DownloadRecord>,
    /// 最近一次安装记录。
    pub last_install: Option<InstallRecord>,
    /// 更新历史（尝试/成功/失败/回滚原因，按时间追加，最多 [`MAX_UPDATE_HISTORY`] 条）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub update_history: Vec<UpdateHistoryEntry>,
}

impl Default for UpdaterState {
    fn default() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            install_id: None,
            channel: "stable".to_string(),
            last_check_at_unix: None,
            last_check_result: None,
            current_version: None,
            latest_version: None,
            notes: None,
            last_error: None,
            last_check_message: None,
            last_download: None,
            last_install: None,
            update_history: Vec::new(),
        }
    }
}

impl UpdaterState {
    /// 从磁盘读取；文件不存在返回默认空状态；JSON 损坏返回错误（不静默覆盖损坏文件）。
    pub fn load(path: &Path) -> Result<Self, UpdaterError> {
        match fs::read_to_string(path) {
            Ok(text) => {
                let state: Self = serde_json::from_str(&text)?;
                Ok(state)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(UpdaterError::Io(e)),
        }
    }

    /// 读取状态（若文件损坏则返回默认状态并把损坏错误写入 `last_error` 字段，供界面读取）。
    pub fn load_lossy(path: &Path) -> Self {
        match Self::load(path) {
            Ok(s) => s,
            Err(e) => Self {
                last_error: Some(format!("状态文件损坏：{e}")),
                ..Self::default()
            },
        }
    }

    /// 原子保存到磁盘。
    pub fn save(&self, path: &Path) -> Result<(), UpdaterError> {
        atomic_write_json(path, self)
    }

    /// 读取-修改-原子写回辅助：尽可能保留已有记录（并发更新助手也会用锁避免交叉写）。
    pub fn update_file<F>(path: &Path, f: F) -> Result<Self, UpdaterError>
    where
        F: FnOnce(&mut Self),
    {
        let mut state = Self::load_lossy(path);
        f(&mut state);
        state.save(path)?;
        Ok(state)
    }

    /// 追加一条更新历史（超过 [`MAX_UPDATE_HISTORY`] 时丢弃最旧条目）。
    pub fn push_history(&mut self, entry: UpdateHistoryEntry) {
        self.update_history.push(entry);
        if self.update_history.len() > MAX_UPDATE_HISTORY {
            let excess = self.update_history.len() - MAX_UPDATE_HISTORY;
            self.update_history.drain(0..excess);
        }
    }
}

/// 生成随机安装 ID（`inst-<32 位 hex>`；优先使用系统安全随机源，失败时退化为时间/PID 哈希）。
pub fn generate_install_id() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 16];
    let rng = SystemRandom::new();
    if rng.fill(&mut bytes).is_ok() {
        return format!("inst-{}", crate::hash::hex_lower(&bytes));
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seed = format!("{nanos}-{}-{}", std::process::id(), now_unix_secs());
    let hash = crate::hash::sha256_bytes(seed.as_bytes());
    format!("inst-{}", &hash[..32])
}

/// 解析生效的安装 ID：
/// - 显式传入（`UpdaterConfig.install_id`）优先且不落盘；
/// - 否则读取状态文件中的 `install_id`；缺失时首次生成并原子持久化到状态文件。
pub fn resolve_install_id(
    state_file: &Path,
    explicit: Option<&str>,
) -> Result<String, UpdaterError> {
    if let Some(id) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(id.to_string());
    }
    let loaded = UpdaterState::load_lossy(state_file);
    if let Some(id) = loaded
        .install_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(id.to_string());
    }
    let generated = generate_install_id();
    let mut effective = generated.clone();
    let _ = UpdaterState::update_file(state_file, |st| {
        if let Some(existing) = st
            .install_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            effective = existing.to_string();
        } else {
            st.install_id = Some(generated.clone());
            effective = generated.clone();
        }
    });
    Ok(effective)
}
