//! updater — Bosk Phase 3 应用内更新器核心（GitHub issue #41 / `docs/plan.md` §7 Phase 3）。
//!
//! # 能力概览
//! - **更新通道与设置**：[`Channel::Stable`] / [`Channel::Beta`] + manifest 端点 URL；
//!   兼容 `<state-dir>/settings.json`（扁平 key 路径 map）中的 `update.channel`、
//!   `update.endpoint`、`update.auto_check`、`update.require_signature`、
//!   `update.check_interval_hours`、`update.public_key`，或全部显式参数覆盖。
//!   默认端点为 GitHub Releases API（`ShiningRay/bosk`），同时兼容 #40 `version.json`。
//! - **检查更新**：[`Updater::check`] → [`CheckOutcome::UpdateAvailable`]（含
//!   `current/latest/notes/url/sha256/size/channel` 等字段）或 [`CheckOutcome::UpToDate`]；
//!   支持超时、manifest 大小上限、stable/beta prerelease 过滤、HTTP 错误与取消。
//! - **下载与校验**：[`Updater::download`] 流式写入 staging（Windows 默认
//!   `%LOCALAPPDATA%\Bosk\updates`），**强制 SHA-256 匹配**（不匹配拒绝并清理）；
//!   Ed25519（原始 detached base64/hex）与 minisign `.minisig`（`ED` BLAKE2b 预哈希 +
//!   `Ed` legacy + key id + 全局签名）验签。未配置公钥时如实记录「未签名 / 未验证」不阻塞；
//!   开启 `require_signature` 时无公钥直接配置报错、无签名或验签失败拒绝并清理。
//! - **安装、重启与回滚**：[`Updater::install_and_restart`] 是显式动作（UI 点击或 CLI
//!   显式调用）：解压 staging、派生独立 `bosk-updater --apply-update` 助手，等待旧进程
//!   退出后在目标同卷做「复制 staging → 旧目录 rename 备份 → 新目录 rename 就位」，
//!   可选健康检查并在失败/拉起失败时自动回滚，保留旧版本备份供手动回滚，写
//!   `updater-state.json`（last check / last_download / last_install）与独立 `apply-result.json`。
//!   macOS `.app` 目录替换与 Linux 目录 / AppImage 单文件替换均有对应实现路径。
//! - **绝不自动安装/重启**：[`Updater::check`] 与定时检查 [`PeriodicUpdateChecker`] 只检查
//!   并通过事件/返回值提示有新版本；从不自动调用 `download` 或 `install_*`。
//!
//! # 典型调用流程（供 UI 集成参考）
//! ```no_run
//! use std::{path::PathBuf, time::Duration};
//! use updater::{CheckOutcome, InstallOptions, Updater, UpdaterConfig};
//!
//! let mut cfg = UpdaterConfig::default();
//! cfg.current_version = Some("0.1.0".to_string());
//! let updater = Updater::new(cfg).unwrap();
//!
//! match updater.check().unwrap() {
//!     CheckOutcome::UpdateAvailable(u) => {
//!         // 用户点击「下载更新」后才下载；下载完成仅落在 staging。
//!         let downloaded = updater.download(&u).unwrap();
//!         // 用户在确认弹窗点击「安装并重启」后才调用：
//!         let mut opts = InstallOptions {
//!             target: PathBuf::from(r"C:\Users\me\AppData\Local\Bosk"),
//!             restart_args: vec![],
//!             ..InstallOptions::default()
//!         };
//!         opts.verify_timeout = Duration::from_secs(20);
//!         let handle = updater.install_and_restart(&downloaded, opts).unwrap();
//!         // UI 随后退出当前进程；助手等待 PID 退出后替换并拉起新版本。
//!         let _ = handle;
//!     }
//!     CheckOutcome::UpToDate => { /* 提示已是最新 */ }
//!     // NotInRollout / Frozen / RollbackRequired：按策略不下载不安装，可展示原因或回滚提示。
//!     other => { let _ = other.reason(); }
//! }
//! ```

#![warn(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod apply;
mod archive;
pub mod blake2b;
pub mod config;
pub mod download;
pub mod error;
pub mod fsutil;
pub mod hash;
mod http;
pub mod manifest;
pub mod procwait;
pub mod rollout;
pub mod schedule;
pub mod signature;
pub mod state;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub use apply::{ApplyPlan, ApplyReport, InstallOptions, TargetKind};
pub use archive::{ArchiveFormat, ExtractSummary, detect_format, extract_artifact};
pub use config::{
    BUILTIN_UPDATE_PUBLIC_KEY, Channel, DEFAULT_ENDPOINT, DEFAULT_GITHUB_REPO, LayerMap,
    SETTINGS_FILE_NAME, UpdaterConfig, UpdaterSettings, default_staging_dir, is_secret_key, keys,
    load_settings_layer, save_settings_to_file, set_update_setting_value, settings_from_file,
};
pub use download::{DownloadedUpdate, SignatureStatus, download_update};
pub use error::UpdaterError;
pub use manifest::{CheckOutcome, UpdateAvailable, parse_manifest_value_for_check};
pub use rollout::{
    FreezePolicy, ManifestPolicy, NotInRollout, ROLLOUT_BUCKETS, RollbackAction, RollbackDirective,
    RolloutPolicy, RolloutSummary, UpdateBlocked, VersionRange, rollout_bucket,
};
pub use schedule::{PeriodicUpdateChecker, UpdateEvent, outcome_into_result, schedule_check_once};
pub use signature::{PublicKey, VerifiedSignatureInfo, verify_bytes, verify_file};
pub use state::{
    DownloadRecord, InstallRecord, InstallStatus, STATE_FILE_NAME, UpdateHistoryEntry,
    UpdateHistoryEvent, UpdaterState, generate_install_id, resolve_install_id,
};

use task_scheduler::{CancelToken, Priority, Scheduler, TaskHandle};

/// 已派出的安装助手句柄（`install_and_restart` 返回值）。
///
/// 助手进程独立运行，不随当前进程退出而被杀死；调用方可用 [`InstallHandle::wait_report`]
/// 在「不立即退出进程」的场景（如测试或后台脚本）等待结果，UI 则通常直接退出当前进程。
#[derive(Debug, Clone)]
pub struct InstallHandle {
    /// 安装计划 JSON 路径。
    pub plan_path: PathBuf,
    /// 助手写出的机器可读结果文件路径。
    pub result_file: PathBuf,
    /// 状态文件路径（`updater-state.json`）。
    pub state_file: PathBuf,
    /// 已派生的助手进程 PID。
    pub helper_pid: u32,
    /// 助手标准输出/错误日志路径。
    pub helper_log: PathBuf,
}

impl InstallHandle {
    /// 非阻塞读取当前结果（若结果文件尚未生成或尚未完整写完返回 `Ok(None)`）。
    pub fn try_report(&self) -> Result<Option<ApplyReport>, UpdaterError> {
        match fs::read(&self.result_file) {
            Ok(bytes) => match serde_json::from_slice::<ApplyReport>(&bytes) {
                Ok(report) => Ok(Some(report)),
                // 极短窗口内正在写入时忽略（正式写入用原子替换，不应出现半截 JSON）。
                Err(_) => Ok(None),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(UpdaterError::Io(e)),
        }
    }

    /// 阻塞轮询等待助手写出结果，直到超时。
    pub fn wait_report(&self, timeout: Duration) -> Result<ApplyReport, UpdaterError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(report) = self.try_report()? {
                return Ok(report);
            }
            if Instant::now() >= deadline {
                let tail = fs::read_to_string(&self.helper_log).unwrap_or_default();
                let tail_short: String = tail.chars().take(1000).collect();
                return Err(UpdaterError::Timeout {
                    context: format!(
                        "等待更新助手 PID={} 完成超时（结果文件 {}）；助手日志尾部：{tail_short}",
                        self.helper_pid,
                        self.result_file.display()
                    ),
                });
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// 应用内更新器门面（无全局状态、可多实例并存；线程安全）。
#[derive(Debug, Clone)]
pub struct Updater {
    config: UpdaterConfig,
}

impl Updater {
    /// 创建更新器并校验配置（URL scheme、`require_signature` 必须有公钥、公钥格式等）。
    pub fn new(config: UpdaterConfig) -> Result<Self, UpdaterError> {
        config.validate()?;
        Ok(Self { config })
    }

    /// 读取当前配置。
    pub fn config(&self) -> &UpdaterConfig {
        &self.config
    }

    /// 当前版本（显式 `current_version` 或 `CARGO_PKG_VERSION`）。
    pub fn current_version(&self) -> String {
        self.config.current_version_str()
    }

    /// 读取状态文件内容（不存在时返回默认空状态）。
    pub fn state(&self) -> UpdaterState {
        UpdaterState::load_lossy(&self.config.state_file())
    }

    /// 从远端检查更新（不做任何下载/安装，不自动重启）。
    pub fn check(&self) -> Result<CheckOutcome, UpdaterError> {
        self.check_inner(None)
    }

    /// 支持 `task_scheduler::CancelToken` 取消的检查。
    pub fn check_with_cancel(&self, cancel: &CancelToken) -> Result<CheckOutcome, UpdaterError> {
        self.check_inner(Some(cancel))
    }

    fn check_inner(&self, cancel: Option<&CancelToken>) -> Result<CheckOutcome, UpdaterError> {
        let result = manifest::fetch_and_select(&self.config, cancel);
        let state_file = self.config.state_file();
        let channel_str = self.config.channel.as_str().to_string();
        let current_str = self.current_version();
        let now = state::now_unix_secs();
        match &result {
            Ok(CheckOutcome::UpdateAvailable(u)) => {
                let latest = u.latest.clone();
                let notes = u.notes.clone();
                let _ = UpdaterState::update_file(&state_file, |st| {
                    st.channel = channel_str;
                    st.last_check_at_unix = Some(now);
                    st.last_check_result = Some("update_available".to_string());
                    st.current_version = Some(current_str);
                    st.latest_version = Some(latest);
                    st.notes = notes;
                    st.last_error = None;
                    st.last_check_message = None;
                });
            }
            Ok(CheckOutcome::UpToDate) => {
                let cur = current_str.clone();
                let _ = UpdaterState::update_file(&state_file, |st| {
                    st.channel = channel_str;
                    st.last_check_at_unix = Some(now);
                    st.last_check_result = Some("up_to_date".to_string());
                    st.current_version = Some(current_str);
                    st.latest_version = Some(cur);
                    st.notes = None;
                    st.last_error = None;
                    st.last_check_message = None;
                });
            }
            Ok(CheckOutcome::NotInRollout(n)) => {
                let latest = n.latest.clone();
                let reason = n.reason.clone();
                let _ = UpdaterState::update_file(&state_file, |st| {
                    st.channel = channel_str;
                    st.last_check_at_unix = Some(now);
                    st.last_check_result = Some("not_in_rollout".to_string());
                    st.current_version = Some(current_str);
                    st.latest_version = Some(latest);
                    st.notes = None;
                    st.last_error = None;
                    st.last_check_message = Some(reason);
                });
            }
            Ok(CheckOutcome::Frozen(b)) => {
                let latest = b.latest.clone();
                let reason = b.reason.clone();
                let _ = UpdaterState::update_file(&state_file, |st| {
                    st.channel = channel_str;
                    st.last_check_at_unix = Some(now);
                    st.last_check_result = Some("frozen".to_string());
                    st.current_version = Some(current_str);
                    if latest.is_some() {
                        st.latest_version = latest;
                    }
                    st.notes = None;
                    st.last_error = None;
                    st.last_check_message = Some(reason);
                });
            }
            Ok(CheckOutcome::RollbackRequired(d)) => {
                let message = d.message.clone();
                let reason = d.reason.clone();
                let rollback_to = d.rollback_to.clone();
                let backup_path = d.backup_path.clone();
                let current_for_history = current_str.clone();
                let _ = UpdaterState::update_file(&state_file, |st| {
                    st.channel = channel_str;
                    st.last_check_at_unix = Some(now);
                    st.last_check_result = Some("rollback_required".to_string());
                    st.current_version = Some(current_str);
                    st.notes = None;
                    st.last_error = None;
                    st.last_check_message = Some(message.clone());
                    let duplicate = st.update_history.last().is_some_and(|last| {
                        last.event == state::UpdateHistoryEvent::RollbackRequested
                            && last.from_version.as_deref() == Some(current_for_history.as_str())
                            && last.reason.as_deref() == Some(reason.as_str())
                    });
                    if !duplicate {
                        st.push_history(state::UpdateHistoryEntry {
                            timestamp_unix: now,
                            event: state::UpdateHistoryEvent::RollbackRequested,
                            from_version: Some(current_for_history),
                            to_version: rollback_to,
                            backup_path,
                            reason: Some(reason),
                            message,
                        });
                    }
                });
            }
            Err(e) => {
                let is_cancel = matches!(e, UpdaterError::Cancelled);
                let msg = e.to_string();
                let _ = UpdaterState::update_file(&state_file, |st| {
                    st.channel = channel_str;
                    st.last_check_at_unix = Some(now);
                    st.last_check_result =
                        Some(if is_cancel { "cancelled" } else { "error" }.to_string());
                    st.current_version = Some(current_str);
                    st.last_error = if is_cancel { None } else { Some(msg) };
                    st.last_check_message = None;
                });
            }
        }
        result
    }

    /// 下载并校验更新产物到 staging（**仅下载与校验，不安装、不重启**）。
    pub fn download(&self, update: &UpdateAvailable) -> Result<DownloadedUpdate, UpdaterError> {
        download_update(&self.config, update, None, None)
    }

    /// 带进度回调与取消令牌的下载（进度回调参数为 `(已下载字节, 期望总字节 Option)`）。
    pub fn download_with_options(
        &self,
        update: &UpdateAvailable,
        progress: Option<&(dyn Fn(u64, Option<u64>) + Sync)>,
        cancel: Option<&CancelToken>,
    ) -> Result<DownloadedUpdate, UpdaterError> {
        download_update(&self.config, update, progress, cancel)
    }

    /// 显式「检查并下载（若有新版本）」便捷方法；`UpToDate` 返回 `Ok(None)`。
    /// 绝不安装或重启。
    pub fn check_and_download(&self) -> Result<Option<DownloadedUpdate>, UpdaterError> {
        match self.check()? {
            CheckOutcome::UpdateAvailable(u) => Ok(Some(self.download(&u)?)),
            _ => Ok(None),
        }
    }

    /// 生效的安装 ID（灰度稳定分桶依据）：显式配置优先，否则读取状态文件或首次生成并持久化。
    pub fn install_id(&self) -> Result<String, UpdaterError> {
        state::resolve_install_id(&self.config.state_file(), self.config.install_id.as_deref())
    }

    /// 准备安装：复核下载文件 SHA-256（防下载后被替换）→ 解压到 staging → 生成并落盘
    /// `ApplyPlan`。**不触碰正式安装目录**。
    pub fn prepare_install(
        &self,
        downloaded: &DownloadedUpdate,
        options: &InstallOptions,
    ) -> Result<(ApplyPlan, PathBuf), UpdaterError> {
        if !downloaded.artifact_path.is_file() {
            return Err(UpdaterError::Preflight(format!(
                "下载产物文件不存在：{}",
                downloaded.artifact_path.display()
            )));
        }
        let actual_sha = hash::sha256_file(&downloaded.artifact_path)?;
        if !actual_sha.eq_ignore_ascii_case(&downloaded.sha256) {
            return Err(UpdaterError::Sha256Mismatch {
                expected: downloaded.sha256.to_ascii_lowercase(),
                actual: actual_sha,
            });
        }
        if self.config.require_signature && downloaded.signature_status != SignatureStatus::Verified
        {
            return Err(UpdaterError::SignatureMissing);
        }

        // 安装准备阶段复核灰度/冻结/撤版策略；未通过时不生成安装计划、不派生助手。
        let install_id = match manifest::validate_update_gate(
            &self.config,
            manifest::UpdateGateInfo {
                rollout: downloaded.rollout.as_ref(),
                freeze_reason: downloaded.freeze_reason.as_deref(),
                min_supported_version: downloaded.min_supported_version.as_deref(),
                yanked_versions: &downloaded.yanked_versions,
                rollback_to: downloaded.rollback_to.as_deref(),
                latest: &downloaded.version,
            },
        ) {
            Ok(id) => id,
            Err(err) => {
                let msg = format!("安装被更新策略拒绝：{err}");
                let state_file = self.config.state_file();
                let from = self.current_version();
                let to = downloaded.version.clone();
                let reason = err.to_string();
                let _ = UpdaterState::update_file(&state_file, |st| {
                    st.last_error = Some(msg.clone());
                    st.push_history(state::UpdateHistoryEntry {
                        timestamp_unix: state::now_unix_secs(),
                        event: state::UpdateHistoryEvent::Failed,
                        from_version: Some(from),
                        to_version: Some(to),
                        backup_path: None,
                        reason: Some(reason),
                        message: msg,
                    });
                });
                return Err(err);
            }
        };

        let staging_dir = self.config.staging_dir();
        let mut plan = apply::prepare_apply_plan(
            &downloaded.artifact_path,
            &downloaded.version,
            options,
            &staging_dir,
            &self.config.state_file(),
            self.config.max_extracted_bytes,
        )?;
        plan.rollout = downloaded.rollout.clone();
        plan.rollout_channel = Some(self.config.channel);
        plan.rollout_install_id = Some(install_id);
        plan.rollout_cohort = self.config.rollout_cohort.clone();
        plan.rollout_current_version = Some(self.current_version());
        let plans_dir = staging_dir.join("plans");
        fs::create_dir_all(&plans_dir)?;
        let plan_path = plans_dir.join(format!(
            "apply-plan-{}-{}.json",
            plan.target_version,
            state::now_unix_secs()
        ));
        plan.save(&plan_path)?;

        let target = plan.target.clone();
        let target_version = plan.target_version.clone();
        let prev = options.previous_version.clone();
        let backup = plan.backup_path.clone();
        let res_file = plan.result_file.clone();
        let plan_path_for_state = plan_path.clone();
        let _ = UpdaterState::update_file(&self.config.state_file(), |st| {
            let from_version = prev.clone().or_else(|| st.current_version.clone());
            st.last_install = Some(InstallRecord {
                target,
                target_version,
                backup_path: Some(backup),
                status: InstallStatus::Scheduled,
                updated_at_unix: state::now_unix_secs(),
                message: format!(
                    "安装计划已生成（{}），尚未替换正式目录",
                    plan_path_for_state.display()
                ),
                result_file: Some(res_file),
                previous_version: from_version.clone(),
                reason: None,
            });
            st.push_history(state::UpdateHistoryEntry {
                timestamp_unix: state::now_unix_secs(),
                event: state::UpdateHistoryEvent::Attempt,
                from_version,
                to_version: Some(plan.target_version.clone()),
                backup_path: Some(plan.backup_path.clone()),
                reason: None,
                message: format!(
                    "安装计划已生成（{}），尚未替换正式目录",
                    plan_path_for_state.display()
                ),
            });
            if let Some(p) = prev {
                st.current_version = Some(p);
            }
        });

        Ok((plan, plan_path))
    }

    /// 在当前进程内同步执行替换（显式动作；适用于目标进程未运行、或调用方自身不是
    /// 被替换目标/已交由外部托管的场景）。若 `options.wait_pid` 等于本进程 PID 会拒绝
    /// （防止自己等自己死锁），请改用 [`Updater::install_and_restart`]。
    pub fn apply_now(
        &self,
        downloaded: &DownloadedUpdate,
        options: &InstallOptions,
    ) -> Result<ApplyReport, UpdaterError> {
        let (plan, _plan_path) = self.prepare_install(downloaded, options)?;
        if plan.wait_pid == Some(std::process::id()) {
            return Err(UpdaterError::InvalidConfig(
                "apply_now 不能等待当前进程自身退出；请改用 install_and_restart 派生外部助手"
                    .to_string(),
            ));
        }
        apply::execute_apply_plan(&plan)
    }

    /// **显式「安装并重启」动作**（UI 按钮或 CLI 显式调用）：
    /// 准备 staging 与计划 → 派生独立 `bosk-updater --apply-update --plan ...` 助手 →
    /// 立即返回 [`InstallHandle`]。助手会等待 `options.wait_pid`（未指定时默认当前进程 PID）
    /// 退出后执行替换、健康检查与拉起，并记录结果。
    ///
    /// 本函数**不会杀死或退出当前进程**：UI 在确认弹窗点「安装并重启」、调用本函数拿到
    /// `InstallHandle` 后，由 UI 自身正常关闭窗口/退出进程。
    pub fn install_and_restart(
        &self,
        downloaded: &DownloadedUpdate,
        mut options: InstallOptions,
    ) -> Result<InstallHandle, UpdaterError> {
        if options.wait_pid.is_none() {
            options.wait_pid = Some(std::process::id());
        }
        let (plan, plan_path) = self.prepare_install(downloaded, &options)?;

        let helper_src = locate_helper_binary(options.helper_exe.as_deref())?;
        // 复制助手到 staging 下独立路径，确保目标目录整体替换时不影响运行中的助手自身。
        let helper_dir = self.config.staging_dir().join("helper");
        fs::create_dir_all(&helper_dir)?;
        let ext = if cfg!(windows) { ".exe" } else { "" };
        let helper_copy =
            helper_dir.join(format!("bosk-updater-helper-{}{}", std::process::id(), ext));
        if !same_path(&helper_src, &helper_copy) {
            fs::copy(&helper_src, &helper_copy)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&helper_copy, fs::Permissions::from_mode(0o755))?;
            }
        }

        let log_path = plan
            .result_file
            .with_extension(format!("helper-{}.log", std::process::id()));
        if let Some(parent) = log_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let stdout_log = fs::File::create(&log_path)?;
        let stderr_log = stdout_log.try_clone()?;

        let mut cmd = Command::new(&helper_copy);
        cmd.arg("--apply-update")
            .arg("--plan")
            .arg(&plan_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_log))
            .stderr(Stdio::from(stderr_log));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }
        let child = cmd.spawn().map_err(|e| {
            UpdaterError::InstallFailed(format!("派生更新助手 {} 失败：{e}", helper_copy.display()))
        })?;

        Ok(InstallHandle {
            plan_path,
            result_file: plan.result_file.clone(),
            state_file: plan.state_file.clone(),
            helper_pid: child.id(),
            helper_log: log_path,
        })
    }

    /// 手动回滚到指定备份（如 `install_and_restart` 成功记录中保留的 `backup_path`）。
    pub fn rollback(
        &self,
        backup_path: &Path,
        target: &Path,
        restart_exe: Option<&Path>,
        restart_args: &[String],
    ) -> Result<ApplyReport, UpdaterError> {
        apply::rollback_to_backup(
            backup_path,
            target,
            restart_exe,
            restart_args,
            Some(&self.config.state_file()),
        )
    }

    /// 从状态文件记录的旧版本备份自动回滚（`yanked_versions` 触发或手动调用），
    /// 可选拉起恢复后的旧版本，并把回滚原因写入 `update_history`。
    ///
    /// 备份解析顺序：`last_install.backup_path` → `update_history` 中最近仍存在的备份；
    /// 未找到可用备份时返回 [`UpdaterError::Preflight`]（提示手动回滚）。
    pub fn rollback_to_previous(
        &self,
        target: &Path,
        restart_exe: Option<&Path>,
        restart_args: &[String],
        reason: Option<&str>,
    ) -> Result<ApplyReport, UpdaterError> {
        let state_file = self.config.state_file();
        let state = UpdaterState::load_lossy(&state_file);
        let Some((backup_path, backup_version)) = rollout::find_rollback_backup(&state, None)
        else {
            return Err(UpdaterError::Preflight(
                "状态文件中没有可用的旧版本备份，无法自动回滚；请手动重新安装安全版本或从已知备份恢复"
                    .to_string(),
            ));
        };
        apply::rollback_to_backup_with_reason(
            &backup_path,
            target,
            restart_exe,
            restart_args,
            Some(&state_file),
            reason,
            backup_version.as_deref(),
        )
    }

    /// 按检查返回的 [`RollbackDirective`] 执行回滚（当前版本被 yanked 时）：
    /// 优先使用指令中的备份路径，其次回退到状态文件中的最近备份；重开旧进程并记录原因。
    pub fn apply_rollback_directive(
        &self,
        directive: &RollbackDirective,
        target: &Path,
        restart_exe: Option<&Path>,
        restart_args: &[String],
    ) -> Result<ApplyReport, UpdaterError> {
        let state_file = self.config.state_file();
        let (backup_path, backup_version) =
            match directive.backup_path.as_ref().filter(|p| p.exists()) {
                Some(path) => (path.clone(), directive.backup_version.clone()),
                None => {
                    let state = UpdaterState::load_lossy(&state_file);
                    match rollout::find_rollback_backup(&state, directive.rollback_to.as_deref()) {
                        Some((path, version)) => {
                            (path, directive.backup_version.clone().or(version))
                        }
                        None => {
                            return Err(UpdaterError::Preflight(directive.message.clone()));
                        }
                    }
                }
            };
        let reason = match &directive.rollback_to {
            Some(target_version) => {
                format!("{}（目标回退版本 {target_version}）", directive.reason)
            }
            None => directive.reason.clone(),
        };
        apply::rollback_to_backup_with_reason(
            &backup_path,
            target,
            restart_exe,
            restart_args,
            Some(&state_file),
            Some(&reason),
            backup_version.as_deref(),
        )
    }

    /// 向已有 `task_scheduler::Scheduler` 池提交一次性后台检查任务（支持取消）。
    pub fn schedule_check_once(
        &self,
        pool: &Scheduler,
        priority: Priority,
    ) -> TaskHandle<Result<CheckOutcome, UpdaterError>> {
        schedule::schedule_check_once(self.config.clone(), pool, priority)
    }

    /// 启动可选定时检查器（只检查与发事件提示，绝不自动下载/安装）。
    ///
    /// `self.config.auto_check` 作为开关传入：为 false 时定时器不运行、`is_running()` 为 false。
    pub fn start_periodic_checks(
        &self,
        interval: Duration,
        initial_delay: Duration,
    ) -> Result<PeriodicUpdateChecker, UpdaterError> {
        PeriodicUpdateChecker::start(
            self.config.clone(),
            self.config.auto_check,
            interval,
            initial_delay,
        )
    }

    /// 按设置中的 `check_interval_hours` 启动定时检查（`initial_delay` 可调）。
    pub fn start_periodic_checks_from_settings(
        &self,
        initial_delay: Duration,
    ) -> Result<PeriodicUpdateChecker, UpdaterError> {
        let hours = self.config.check_interval_hours.max(1);
        self.start_periodic_checks(Duration::from_secs(hours * 3600), initial_delay)
    }
}

/// 从计划 JSON 文件执行 `--apply-update` 安装（供 `bosk-updater` CLI 或宿主程序自身
/// 支持 `--apply-update --plan <path>` 分支直接调用）。
pub fn apply_plan_from_file(plan_path: &Path) -> Result<ApplyReport, UpdaterError> {
    let plan = ApplyPlan::load(plan_path)?;
    apply::execute_apply_plan(&plan)
}

fn locate_helper_binary(explicit: Option<&Path>) -> Result<PathBuf, UpdaterError> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        return Err(UpdaterError::InvalidConfig(format!(
            "显式指定的 bosk-updater 助手不存在：{}",
            p.display()
        )));
    }
    if let Ok(env_p) = std::env::var("BOSK_UPDATER_HELPER")
        && !env_p.trim().is_empty()
        && Path::new(&env_p).is_file()
    {
        return Ok(PathBuf::from(env_p));
    }

    // 若当前进程本身就是 bosk-updater CLI（如 `bosk-updater install-and-restart`），
    // 直接复制当前可执行文件副本作为助手——文件名兼容 `bosk-updater` / `bosk_updater` /
    // 带 hash 后缀的测试构建命名，不依赖外部目录布局。
    if let Ok(cur) = std::env::current_exe() {
        if cur.is_file()
            && let Some(stem) = cur.file_stem().and_then(|s| s.to_str())
        {
            let lower = stem.to_ascii_lowercase();
            if lower.starts_with("bosk-updater") || lower.starts_with("bosk_updater") {
                return Ok(cur);
            }
        }

        // 宿主进程（如 ui-workbench）调用库时：在宿主 exe 旁找 bosk-updater 助手。
        // 同时兼容 hyphen / underscore 命名（部分 Cargo 包装器输出下划线命名）。
        let names: &[&str] = if cfg!(windows) {
            &["bosk-updater.exe", "bosk_updater.exe"]
        } else {
            &["bosk-updater", "bosk_updater"]
        };
        let mut search_dirs: Vec<PathBuf> = Vec::new();
        if let Some(dir) = cur.parent() {
            search_dirs.push(dir.to_path_buf());
            if dir
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n == "deps")
                && let Some(parent) = dir.parent()
            {
                search_dirs.push(parent.to_path_buf());
            }
        }
        let mut tried: Vec<PathBuf> = Vec::new();
        for d in &search_dirs {
            for n in names {
                let candidate = d.join(n);
                if candidate.is_file() {
                    return Ok(candidate);
                }
                tried.push(candidate);
            }
        }
        return Err(UpdaterError::InvalidConfig(format!(
            "找不到 bosk-updater 助手可执行文件（尝试过 {tried:?}）；请通过 InstallOptions.helper_exe 或 BOSK_UPDATER_HELPER 指定，并先构建 bosk-updater"
        )));
    }

    Err(UpdaterError::InvalidConfig(
        "无法定位当前可执行文件以查找 bosk-updater 助手；请显式传入 helper_exe".to_string(),
    ))
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}
