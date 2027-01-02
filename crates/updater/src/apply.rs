//! 原子替换安装、显式重启、健康检查、自动回滚与手动回滚。
//!
//! 核心安全性质：
//! 1. **绝不自动静默安装**：本模块只由显式调用方触发（UI 点击「安装并重启」、CLI 子命令
//!    或 `bosk-updater --apply-update --plan ...` 助手进程）。定时检查模块只调 `check`。
//! 2. **先备后换、同卷原子 rename**：
//!    - 先把新版本完整复制到目标同卷同级临时路径 `.new-<pid>`（跨盘 staging 也不会
//!      在替换瞬间触发跨设备错误）；
//!    - 再把现有目标 `rename` 到同级 `.bosk-backup-<version>-<ts>`（保留旧版本）；
//!    - 最后把 `.new-<pid>` `rename` 到正式目标。任一步失败立即恢复备份。
//! 3. **等待旧进程退出**（可选 `wait_pid` + 超时）：超时则未动任何文件直接报错。
//! 4. **健康检查与启动验证**：支持替换后先以 `verify_args` 运行新二进制并核对退出码
//!    与期望输出子串，再正式拉起；健康检查失败或正式拉起失败都会自动回滚到备份并记录。
//! 5. **状态与结果双落盘**：`updater-state.json` 记录 `last_install`，助手另写独立
//!    `apply-result.json`（即使原进程已退出，外部调用方/UI 重启后也能读到确定结果）。

use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    config::Channel,
    error::UpdaterError,
    fsutil::{atomic_write_json, copy_dir_contents, remove_path_any, sibling_temp_path},
    rollout::RolloutSummary,
    state::{
        InstallRecord, InstallStatus, UpdateHistoryEntry, UpdateHistoryEvent, UpdaterState,
        now_unix_secs,
    },
};

/// 安装计划 schema 版本。
pub const APPLY_PLAN_SCHEMA: u32 = 1;

/// 安装目标类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    /// 便携目录整体替换（Windows zip 目录 / Linux tar.gz 目录 / macOS `.app` bundle 目录）。
    Directory,
    /// 单个可执行文件替换（单 exe / AppImage / 裸二进制）。
    Binary,
}

/// 调用方构造安装计划时的选项。
#[derive(Debug, Clone)]
pub struct InstallOptions {
    /// 安装目标路径：`Directory` 模式为安装目录（如 `C:\...\Bosk` 或 `/Applications/Bosk.app`），
    /// `Binary` 模式为目标 exe / AppImage 文件完整路径。
    pub target: PathBuf,
    /// 目标类型（默认 `Directory`）。
    pub kind: TargetKind,
    /// 包内主可执行文件名（默认 Windows `ui-workbench.exe`、其它平台 `ui-workbench`）。
    pub binary_name: Option<String>,
    /// 等待退出的旧进程 PID（`None` = 调用方保证目标未运行，立即替换）。
    pub wait_pid: Option<u32>,
    /// 等待旧进程退出超时（默认 120s）。
    pub wait_timeout: Duration,
    /// 重命名遇到文件锁时的重试时长（默认 30s）。
    pub rename_retry_timeout: Duration,
    /// 拉起新进程的参数（默认空参数）。
    pub restart_args: Vec<String>,
    /// 拉起新进程的工作目录（默认目标所在目录）。
    pub restart_current_dir: Option<PathBuf>,
    /// 仅替换文件而不拉起新进程（默认 false；即便如此也必须显式调用安装动作才会执行）。
    pub no_restart: bool,
    /// 可选健康检查参数（替换后、正式拉起前先运行，退出码非 0 / 超时 / 输出不匹配即回滚）。
    pub verify_args: Option<Vec<String>>,
    /// 健康检查超时（默认 20s）。
    pub verify_timeout: Duration,
    /// 健康检查 stdout 中必须包含的子串（如目标版本号）。
    pub verify_expect_substring: Option<String>,
    /// 成功后是否保留旧版本备份目录（默认 true，供手动回滚）。
    pub keep_backup: bool,
    /// 旧版本号（记录到状态文件）。
    pub previous_version: Option<String>,
    /// 覆盖结果 JSON 输出路径（默认 `<staging>/apply-results/result-<ts>.json`）。
    pub result_file: Option<PathBuf>,
    /// 可选的 `bosk-updater` 助手可执行文件路径（`install_and_restart` 用；默认自动探测
    /// `BOSK_UPDATER_HELPER` 环境变量或当前可执行文件旁的 `bosk-updater`）。
    pub helper_exe: Option<PathBuf>,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            target: PathBuf::new(),
            kind: TargetKind::Directory,
            binary_name: None,
            wait_pid: None,
            wait_timeout: Duration::from_secs(120),
            rename_retry_timeout: Duration::from_secs(30),
            restart_args: Vec::new(),
            restart_current_dir: None,
            no_restart: false,
            verify_args: None,
            verify_timeout: Duration::from_secs(20),
            verify_expect_substring: None,
            keep_backup: true,
            previous_version: None,
            result_file: None,
            helper_exe: None,
        }
    }
}

/// 交给更新助手执行的完整自包含计划（JSON 持久化后由独立进程读取）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyPlan {
    /// schema 版本（当前 `1`）。
    pub schema_version: u32,
    /// 目标类型。
    pub kind: TargetKind,
    /// 已准备好的新文件/目录源（位于 staging）。
    pub prepared_source: PathBuf,
    /// 正式安装目标路径。
    pub target: PathBuf,
    /// 主可执行文件相对目标根的路径（用于健康检查与重启）。
    pub binary_rel_path: PathBuf,
    /// 旧版本备份目标路径（同级同卷）。
    pub backup_path: PathBuf,
    /// `updater-state.json` 路径。
    pub state_file: PathBuf,
    /// 独立结果文件路径（`ApplyReport` JSON）。
    pub result_file: PathBuf,
    /// 互斥锁文件路径（固定 per-target，不含 pid）。
    pub lock_file: PathBuf,
    /// 等待退出的旧进程 PID。
    pub wait_pid: Option<u32>,
    /// 等待进程退出超时秒数。
    pub wait_timeout_secs: u64,
    /// 重命名锁重试秒数。
    pub rename_retry_secs: u64,
    /// 替换成功后要拉起的新进程路径（`None` 表示只替换不拉起）。
    pub restart_exe: Option<PathBuf>,
    /// 拉起参数。
    pub restart_args: Vec<String>,
    /// 拉起工作目录。
    pub restart_current_dir: Option<PathBuf>,
    /// 健康检查参数。
    pub verify_args: Option<Vec<String>>,
    /// 健康检查超时秒数。
    pub verify_timeout_secs: u64,
    /// 健康检查期望输出子串。
    pub verify_expect_substring: Option<String>,
    /// 回滚成功后是否拉起恢复的旧版本。
    pub restart_on_rollback: bool,
    /// 成功后是否保留旧版本备份。
    pub keep_backup: bool,
    /// 目标版本。
    pub target_version: String,
    /// 旧版本号。
    pub previous_version: Option<String>,
    /// 灰度发布策略快照（若该更新受灰度门禁约束；apply 阶段据此复核，未命中则拒绝安装）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<RolloutSummary>,
    /// 灰度决策所用通道。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_channel: Option<Channel>,
    /// 灰度决策所用安装 ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_install_id: Option<String>,
    /// 灰度决策所用分组（`update.rollout_cohort`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_cohort: Option<String>,
    /// 灰度决策所用当前版本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_current_version: Option<String>,
}

/// 更新助手执行结果（原子写入 `result_file`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyReport {
    /// 执行状态：`succeeded` / `failed` / `rolled_back`。
    pub status: InstallStatus,
    /// 正式安装目标路径。
    pub target: PathBuf,
    /// 旧版本备份路径（保留时存在）。
    pub backup_path: Option<PathBuf>,
    /// 已拉起的新（或回滚恢复后的）进程 PID。
    pub restarted_pid: Option<u32>,
    /// 计划目标版本。
    pub target_version: String,
    /// 结果说明。
    pub message: String,
    /// 完成时间（Unix 秒）。
    pub finished_at_unix: u64,
    /// 本报告落盘路径。
    pub result_file: PathBuf,
}

impl ApplyPlan {
    /// 把计划原子写入 JSON 文件。
    pub fn save(&self, path: &Path) -> Result<(), UpdaterError> {
        atomic_write_json(path, self)
    }

    /// 从 JSON 文件读取并校验 schema 版本。
    pub fn load(path: &Path) -> Result<Self, UpdaterError> {
        let text = fs::read_to_string(path)?;
        let plan: Self = serde_json::from_str(&text)?;
        if plan.schema_version != APPLY_PLAN_SCHEMA {
            return Err(UpdaterError::InvalidConfig(format!(
                "ApplyPlan schema_version={} 不受支持（期望 {APPLY_PLAN_SCHEMA}）",
                plan.schema_version
            )));
        }
        Ok(plan)
    }
}

fn default_binary_name(kind: TargetKind, binary_name: Option<&str>, target: &Path) -> String {
    if let Some(n) = binary_name.filter(|s| !s.is_empty()) {
        return n.to_string();
    }
    if kind == TargetKind::Binary
        && let Some(name) = target.file_name().and_then(|s| s.to_str())
    {
        return name.to_string();
    }
    if cfg!(windows) {
        "ui-workbench.exe".to_string()
    } else {
        "ui-workbench".to_string()
    }
}

fn collect_files_matching(
    dir: &Path,
    wanted_names: &[String],
    depth: usize,
    out: &mut Vec<PathBuf>,
) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();
    for p in entries {
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_files_matching(&p, wanted_names, depth + 1, out);
        } else if meta.is_file()
            && let Some(name) = p.file_name().and_then(|s| s.to_str())
            && wanted_names.iter().any(|w| w.eq_ignore_ascii_case(name))
        {
            out.push(p);
        }
    }
}

fn collect_app_bundles(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 5 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();
    for p in entries {
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() && !meta.file_type().is_symlink() {
            let is_app = p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("app"));
            if is_app {
                out.push(p);
            } else {
                collect_app_bundles(&p, depth + 1, out);
            }
        }
    }
}

/// 将已下载并校验通过的产物解包到 staging，定位主程序并构造 `ApplyPlan`。
///
/// 只准备计划与 staging 文件，**绝不触碰正式安装目录**。
pub fn prepare_apply_plan(
    artifact_path: &Path,
    target_version: &str,
    options: &InstallOptions,
    staging_dir: &Path,
    state_file: &Path,
    max_extracted_bytes: u64,
) -> Result<ApplyPlan, UpdaterError> {
    if !artifact_path.is_file() {
        return Err(UpdaterError::Preflight(format!(
            "已下载产物不存在：{}",
            artifact_path.display()
        )));
    }
    if options.target.as_os_str().is_empty() {
        return Err(UpdaterError::InvalidConfig(
            "InstallOptions.target 不能为空".to_string(),
        ));
    }

    let ts = now_unix_secs();
    let extract_dir = staging_dir
        .join("prepared")
        .join(format!("{target_version}-{}-{ts}", std::process::id()));
    let summary = crate::archive::extract_artifact(
        artifact_path,
        &extract_dir,
        max_extracted_bytes,
        crate::archive::DEFAULT_MAX_ENTRIES,
    )?;

    let target = &options.target;
    let binary_hint = options.binary_name.as_deref();

    let (prepared_source, binary_rel_path, restart_exe_default) = match options.kind {
        TargetKind::Binary => {
            let candidates_name = default_binary_name(options.kind, binary_hint, target);
            let mut wanted = vec![candidates_name.clone()];
            if cfg!(windows) && !candidates_name.to_ascii_lowercase().ends_with(".exe") {
                wanted.push(format!("{candidates_name}.exe"));
            }
            let mut matches = Vec::new();
            collect_files_matching(&extract_dir, &wanted, 0, &mut matches);
            let bin = if matches.is_empty()
                && summary.format == crate::archive::ArchiveFormat::RawBinary
            {
                // RawBinary 复制保留原文件名，若找不到同名则取 extract_dir 唯一文件。
                let mut all = Vec::new();
                collect_all_files(&extract_dir, 0, &mut all);
                all.into_iter().next()
            } else {
                matches
                    .into_iter()
                    .min_by_key(|p| (p.components().count(), p.clone()))
            };
            let bin = bin.ok_or_else(|| {
                UpdaterError::Preflight(format!(
                    "更新包内找不到目标二进制 `{candidates_name}`（解压目录 {}）",
                    extract_dir.display()
                ))
            })?;
            let rel = PathBuf::from(bin.file_name().unwrap_or_default());
            (bin, rel, target.clone())
        }
        TargetKind::Directory => {
            let is_app_target = target
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("app"));
            if is_app_target {
                let mut apps = Vec::new();
                collect_app_bundles(&extract_dir, 0, &mut apps);
                let hint_name = binary_hint
                    .map(str::to_string)
                    .unwrap_or_else(|| "ui-workbench".to_string());
                let mut chosen: Option<(PathBuf, PathBuf)> = None;
                for app in apps {
                    let macos_dir = app.join("Contents").join("MacOS");
                    if !macos_dir.is_dir() {
                        continue;
                    }
                    let mut wanted = vec![hint_name.clone()];
                    if cfg!(windows) {
                        wanted.push(format!("{hint_name}.exe"));
                    }
                    let mut bins = Vec::new();
                    collect_files_matching(&macos_dir, &wanted, 0, &mut bins);
                    let bin = bins
                        .into_iter()
                        .min_by_key(|p| (p.components().count(), p.clone()))
                        .or_else(|| {
                            let mut all = Vec::new();
                            collect_all_files(&macos_dir, 0, &mut all);
                            all.into_iter().min_by_key(|p| p.components().count())
                        });
                    if let Some(bin_path) = bin
                        && let Ok(rel) = bin_path.strip_prefix(&app)
                    {
                        chosen = Some((app, rel.to_path_buf()));
                        break;
                    }
                }
                let (app_dir, rel) = chosen.ok_or_else(|| {
                    UpdaterError::Preflight(
                        "更新包内找不到包含 Contents/MacOS/<binary> 的 .app bundle".to_string(),
                    )
                })?;
                let restart = target.join(&rel);
                (app_dir, rel, restart)
            } else {
                let hint_name = binary_hint.map(str::to_string).unwrap_or_else(|| {
                    if cfg!(windows) {
                        "ui-workbench.exe".to_string()
                    } else {
                        "ui-workbench".to_string()
                    }
                });
                let mut wanted = vec![hint_name.clone()];
                if cfg!(windows) && !hint_name.to_ascii_lowercase().ends_with(".exe") {
                    wanted.push(format!("{hint_name}.exe"));
                }
                let mut matches = Vec::new();
                collect_files_matching(&extract_dir, &wanted, 0, &mut matches);
                let bin = matches
                    .into_iter()
                    .min_by_key(|p| (p.components().count(), p.clone()))
                    .ok_or_else(|| {
                        UpdaterError::Preflight(format!(
                            "更新包内找不到主程序 `{hint_name}`（解压目录 {}）",
                            extract_dir.display()
                        ))
                    })?;
                let payload_root = bin.parent().unwrap_or(&extract_dir).to_path_buf();
                let rel = bin
                    .strip_prefix(&payload_root)
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|_| PathBuf::from(&hint_name));
                let restart = target.join(&rel);
                (payload_root, rel, restart)
            }
        }
    };

    let target_parent = target.parent().ok_or_else(|| {
        UpdaterError::Preflight(format!("目标路径没有父目录：{}", target.display()))
    })?;
    fs::create_dir_all(target_parent)?;
    let target_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("bosk-install");
    let backup_path = target_parent.join(format!(
        ".{target_name}.bosk-backup-{target_version}-{}-{ts}",
        std::process::id()
    ));
    let lock_file = target_parent.join(format!(".{target_name}.bosk-updater.lock"));
    let result_file = options.result_file.clone().unwrap_or_else(|| {
        staging_dir.join("apply-results").join(format!(
            "apply-result-{target_version}-{}-{ts}.json",
            std::process::id()
        ))
    });

    let restart_exe = if options.no_restart {
        None
    } else {
        Some(restart_exe_default)
    };

    Ok(ApplyPlan {
        schema_version: APPLY_PLAN_SCHEMA,
        kind: options.kind,
        prepared_source,
        target: target.clone(),
        binary_rel_path,
        backup_path,
        state_file: state_file.to_path_buf(),
        result_file,
        lock_file,
        wait_pid: options.wait_pid,
        wait_timeout_secs: options.wait_timeout.as_secs().max(1),
        rename_retry_secs: options.rename_retry_timeout.as_secs(),
        restart_exe,
        restart_args: options.restart_args.clone(),
        restart_current_dir: options.restart_current_dir.clone(),
        verify_args: options.verify_args.clone(),
        verify_timeout_secs: options.verify_timeout.as_secs().max(1),
        verify_expect_substring: options.verify_expect_substring.clone(),
        restart_on_rollback: !options.no_restart,
        keep_backup: options.keep_backup,
        target_version: target_version.to_string(),
        previous_version: options.previous_version.clone(),
        rollout: None,
        rollout_channel: None,
        rollout_install_id: None,
        rollout_cohort: None,
        rollout_current_version: None,
    })
}

fn collect_all_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 8 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.filter_map(|e| e.ok()) {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() && !meta.file_type().is_symlink() {
            collect_all_files(&p, depth + 1, out);
        } else if meta.is_file() {
            out.push(p);
        }
    }
}

struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_lock(path: &Path) -> Result<LockGuard, UpdaterError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => {
            let _ = file.set_len(0);
            Ok(LockGuard {
                path: path.to_path_buf(),
            })
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            // 清理超过 2 小时的残留死锁文件后重试一次。
            let stale = fs::metadata(path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(2 * 3600));
            if stale {
                let _ = fs::remove_file(path);
                if let Ok(_f) = OpenOptions::new().write(true).create_new(true).open(path) {
                    return Ok(LockGuard {
                        path: path.to_path_buf(),
                    });
                }
            }
            Err(UpdaterError::AlreadyRunning(path.to_path_buf()))
        }
        Err(e) => Err(UpdaterError::Io(e)),
    }
}

fn rename_with_retry(from: &Path, to: &Path, max_wait: Duration) -> io::Result<()> {
    let deadline = Instant::now() + max_wait;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(e);
                }
                let retryable = matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::AlreadyExists
                        | io::ErrorKind::NotFound
                );
                if !retryable {
                    return Err(e);
                }
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn update_install_state(state_file: &Path, record: InstallRecord, current_version: Option<String>) {
    let status = record.status;
    let _ = UpdaterState::update_file(state_file, |st| {
        if let Some(v) = &current_version {
            st.current_version = Some(v.clone());
        }
        if status == InstallStatus::Succeeded {
            st.current_version = Some(record.target_version.clone());
        }
        st.last_install = Some(record);
    });
}

fn write_report(plan: &ApplyPlan, report: &ApplyReport) {
    let _ = atomic_write_json(&plan.result_file, report);
    let backup_for_state = if plan.keep_backup || report.status != InstallStatus::Succeeded {
        report.backup_path.clone()
    } else {
        None
    };
    let cv = if report.status == InstallStatus::Succeeded {
        Some(plan.target_version.clone())
    } else {
        plan.previous_version.clone()
    };
    let reason = match report.status {
        InstallStatus::Failed | InstallStatus::RolledBack => Some(report.message.clone()),
        _ => None,
    };
    let history_event = match report.status {
        InstallStatus::Succeeded => UpdateHistoryEvent::Succeeded,
        InstallStatus::RolledBack => UpdateHistoryEvent::AutoRolledBack,
        InstallStatus::Failed => UpdateHistoryEvent::Failed,
        InstallStatus::Scheduled | InstallStatus::Applying => UpdateHistoryEvent::Attempt,
    };
    let now = now_unix_secs();
    let _ = UpdaterState::update_file(&plan.state_file, |st| {
        if let Some(v) = &cv {
            st.current_version = Some(v.clone());
        }
        if report.status == InstallStatus::Succeeded {
            st.current_version = Some(plan.target_version.clone());
        }
        st.last_install = Some(InstallRecord {
            target: plan.target.clone(),
            target_version: plan.target_version.clone(),
            backup_path: backup_for_state.clone(),
            status: report.status,
            updated_at_unix: now,
            message: report.message.clone(),
            result_file: Some(plan.result_file.clone()),
            previous_version: plan.previous_version.clone(),
            reason: reason.clone(),
        });
        st.push_history(UpdateHistoryEntry {
            timestamp_unix: now,
            event: history_event,
            from_version: plan.previous_version.clone(),
            to_version: Some(plan.target_version.clone()),
            backup_path: backup_for_state,
            reason,
            message: report.message.clone(),
        });
    });
}

fn make_report(
    plan: &ApplyPlan,
    status: InstallStatus,
    backup_path: Option<PathBuf>,
    restarted_pid: Option<u32>,
    message: String,
) -> ApplyReport {
    ApplyReport {
        status,
        target: plan.target.clone(),
        backup_path,
        restarted_pid,
        target_version: plan.target_version.clone(),
        message,
        finished_at_unix: now_unix_secs(),
        result_file: plan.result_file.clone(),
    }
}

fn spawn_detached(
    exe: &Path,
    args: &[String],
    current_dir: Option<&Path>,
) -> Result<u32, UpdaterError> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = current_dir {
        cmd.current_dir(dir);
    } else if let Some(parent) = exe.parent() {
        cmd.current_dir(parent);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    let child = cmd.spawn().map_err(|e| {
        UpdaterError::InstallFailed(format!("启动新进程 {} 失败：{e}", exe.display()))
    })?;
    Ok(child.id())
}

fn run_health_check(plan: &ApplyPlan, exe: &Path) -> Result<String, String> {
    if !exe.is_file() {
        return Err(format!("主可执行文件不存在：{}", exe.display()));
    }
    let Some(verify_args) = &plan.verify_args else {
        let meta = fs::metadata(exe).map_err(|e| format!("无法读取主程序元数据：{e}"))?;
        if meta.len() == 0 {
            return Err("主可执行文件大小为 0".to_string());
        }
        return Ok("binary present and non-empty".to_string());
    };

    let log_path = plan
        .result_file
        .with_extension(format!("health-{}.log", std::process::id()));
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let stdout_file = File::create(&log_path).map_err(|e| format!("无法创建健康检查日志：{e}"))?;
    let stderr_file = stdout_file
        .try_clone()
        .map_err(|e| format!("克隆健康检查日志句柄失败：{e}"))?;

    let mut cmd = Command::new(exe);
    cmd.args(verify_args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    if let Some(dir) = &plan.restart_current_dir {
        cmd.current_dir(dir);
    } else if let Some(parent) = exe.parent() {
        cmd.current_dir(parent);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动健康检查进程失败：{e}"))?;
    let deadline = Instant::now() + Duration::from_secs(plan.verify_timeout_secs.max(1));
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!(
                        "健康检查超过 {}s 未退出",
                        plan.verify_timeout_secs.max(1)
                    ));
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => break Err(format!("等待健康检查进程出错：{e}")),
        }
    };

    let log_text = fs::read_to_string(&log_path).unwrap_or_default();
    match status {
        Err(msg) => Err(format!("{msg}；输出：{}", truncate(&log_text, 300))),
        Ok(st) if !st.success() => Err(format!(
            "健康检查退出码非 0（{:?}）；输出：{}",
            st.code(),
            truncate(&log_text, 300)
        )),
        Ok(_) => {
            if let Some(needle) = &plan.verify_expect_substring
                && !log_text.contains(needle)
            {
                return Err(format!(
                    "健康检查输出未包含期望内容 `{needle}`；实际输出：{}",
                    truncate(&log_text, 300)
                ));
            }
            Ok(truncate(log_text.trim(), 200))
        }
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// 执行安装计划（供 `bosk-updater --apply-update --plan ...` 助手进程或库内直接调用）。
///
/// 本函数永不 panic，并尽可能把结果写入 `result_file` 与 `updater-state.json`。
/// 返回 `Ok(ApplyReport)` 涵盖三种业务结果：`Succeeded` / `RolledBack`（回滚成功恢复旧版本）
/// / `Failed`（失败但目标未被破坏，或回滚失败——详见 `message`）。锁冲突返回 `Err(AlreadyRunning)`。
pub fn execute_apply_plan(plan: &ApplyPlan) -> Result<ApplyReport, UpdaterError> {
    let _guard = match acquire_lock(&plan.lock_file) {
        Ok(g) => g,
        Err(err @ UpdaterError::AlreadyRunning(_)) => return Err(err),
        Err(err) => {
            let report = make_report(
                plan,
                InstallStatus::Failed,
                None,
                None,
                format!("获取安装锁失败：{err}"),
            );
            write_report(plan, &report);
            return Ok(report);
        }
    };

    // 应用阶段复核灰度发布决策：未命中时拒绝安装且绝不触碰目标目录。
    if let Some(rollout) = &plan.rollout {
        let install_id = match &plan.rollout_install_id {
            Some(id) if !id.trim().is_empty() => id.clone(),
            _ => crate::state::resolve_install_id(&plan.state_file, None)?,
        };
        let current_text = plan
            .rollout_current_version
            .clone()
            .or_else(|| plan.previous_version.clone())
            .unwrap_or_else(|| "0.0.0".to_string());
        let eval = match semver::Version::parse(current_text.trim_start_matches('v')) {
            Ok(current) => rollout.policy.evaluate(
                &install_id,
                &current,
                plan.rollout_channel.unwrap_or(Channel::Stable),
                plan.rollout_cohort.as_deref(),
            ),
            Err(_) => RolloutSummary {
                policy: rollout.policy.clone(),
                bucket: rollout.bucket,
                eligible: false,
                cohort: plan.rollout_cohort.clone(),
                reason: Some(format!("无法解析当前版本 `{current_text}` 以复核灰度决策")),
            },
        };
        if !eval.eligible {
            let report = make_report(
                plan,
                InstallStatus::Failed,
                None,
                None,
                format!(
                    "灰度发布未命中，拒绝安装：{}",
                    eval.reason.unwrap_or_else(|| "未命中灰度发布".to_string())
                ),
            );
            write_report(plan, &report);
            return Ok(report);
        }
    }

    let prior_state = UpdaterState::load_lossy(&plan.state_file);
    let already_recorded_attempt = prior_state.last_install.as_ref().is_some_and(|r| {
        r.target_version == plan.target_version && r.status == InstallStatus::Scheduled
    });
    if !already_recorded_attempt {
        let _ = UpdaterState::update_file(&plan.state_file, |st| {
            st.push_history(UpdateHistoryEntry {
                timestamp_unix: now_unix_secs(),
                event: UpdateHistoryEvent::Attempt,
                from_version: plan.previous_version.clone(),
                to_version: Some(plan.target_version.clone()),
                backup_path: None,
                reason: None,
                message: "更新助手开始执行安装计划".to_string(),
            });
        });
    }

    update_install_state(
        &plan.state_file,
        InstallRecord {
            target: plan.target.clone(),
            target_version: plan.target_version.clone(),
            backup_path: None,
            status: InstallStatus::Applying,
            updated_at_unix: now_unix_secs(),
            message: "更新助手已开始执行（等待旧进程退出/准备替换）".to_string(),
            result_file: Some(plan.result_file.clone()),
            previous_version: plan.previous_version.clone(),
            reason: None,
        },
        plan.previous_version.clone(),
    );

    let report = run_swap_flow(plan);
    write_report(plan, &report);
    Ok(report)
}

fn run_swap_flow(plan: &ApplyPlan) -> ApplyReport {
    // 1) 等待旧进程退出（未退出则不动任何文件）。
    if let Some(pid) = plan.wait_pid
        && let Err(e) = crate::procwait::wait_for_process_exit(
            pid,
            Duration::from_secs(plan.wait_timeout_secs.max(1)),
        )
    {
        return make_report(
            plan,
            InstallStatus::Failed,
            None,
            None,
            format!("等待旧进程退出失败，未修改安装目录：{e}"),
        );
    }

    // 2) 预检（不动正式目标）。
    if !plan.prepared_source.exists() {
        return make_report(
            plan,
            InstallStatus::Failed,
            None,
            None,
            format!(
                "staging 中待安装产物不存在：{}",
                plan.prepared_source.display()
            ),
        );
    }
    let preflight_bin = plan.prepared_source.join(&plan.binary_rel_path);
    match plan.kind {
        TargetKind::Directory => {
            if !plan.prepared_source.is_dir() || !preflight_bin.is_file() {
                return make_report(
                    plan,
                    InstallStatus::Failed,
                    None,
                    None,
                    format!(
                        "staging 目录结构预检失败（缺少 {}）",
                        preflight_bin.display()
                    ),
                );
            }
        }
        TargetKind::Binary => {
            if !plan.prepared_source.is_file() {
                return make_report(
                    plan,
                    InstallStatus::Failed,
                    None,
                    None,
                    "staging 待安装二进制不存在".to_string(),
                );
            }
        }
    }

    // 3) 在同卷准备 `.new` 临时副本。
    let new_sibling = match sibling_temp_path(&plan.target, "new") {
        Ok(p) => p,
        Err(e) => {
            return make_report(plan, InstallStatus::Failed, None, None, format!("{e}"));
        }
    };
    let _ = remove_path_any(&new_sibling);
    let stage_copy_res: io::Result<()> = (|| {
        match plan.kind {
            TargetKind::Directory => copy_dir_contents(&plan.prepared_source, &new_sibling)?,
            TargetKind::Binary => {
                fs::copy(&plan.prepared_source, &new_sibling)?;
            }
        }
        // Unix 下确保主可执行文件带可执行权限：部分打包工具（如 Windows 上 Python zipfile）
        // 写入的 zip 不保留 Unix exec 位，安装主程序必须保证可执行。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bin_path = match plan.kind {
                TargetKind::Directory => new_sibling.join(&plan.binary_rel_path),
                TargetKind::Binary => new_sibling.clone(),
            };
            if bin_path.is_file() {
                let cur_mode = fs::metadata(&bin_path)?.permissions().mode();
                fs::set_permissions(
                    &bin_path,
                    fs::Permissions::from_mode((cur_mode & 0o777) | 0o755),
                )?;
            }
        }
        Ok(())
    })();
    if let Err(e) = stage_copy_res {
        let _ = remove_path_any(&new_sibling);
        return make_report(
            plan,
            InstallStatus::Failed,
            None,
            None,
            format!("复制新版本到目标同卷 staging 失败（未修改现有安装）：{e}"),
        );
    }

    // 清理可能残留的同名旧备份（只清理我们生成的 `.bosk-backup-` 命名路径）。
    if plan.backup_path.exists()
        && plan
            .backup_path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.contains(".bosk-backup-"))
    {
        let _ = remove_path_any(&plan.backup_path);
    }

    let had_original = plan.target.exists();
    let retry_dur = Duration::from_secs(plan.rename_retry_secs);
    let mut backup_moved = false;

    // 4) 旧目标 -> 备份路径（原子 rename）。
    if had_original {
        if let Err(e) = rename_with_retry(&plan.target, &plan.backup_path, retry_dur) {
            let _ = remove_path_any(&new_sibling);
            return make_report(
                plan,
                InstallStatus::Failed,
                None,
                None,
                format!("将现有安装重命名为备份失败（原安装保持不变）：{e}；新 staging 副本已清理"),
            );
        }
        backup_moved = true;
    }

    // 5) `.new` -> 正式目标。
    if let Err(e) = rename_with_retry(&new_sibling, &plan.target, retry_dur) {
        let restore_res = if backup_moved {
            rename_with_retry(&plan.backup_path, &plan.target, retry_dur)
        } else {
            Ok(())
        };
        let _ = remove_path_any(&new_sibling);
        return match restore_res {
            Ok(()) => make_report(
                plan,
                InstallStatus::RolledBack,
                None,
                None,
                format!("新版本就位失败（{e}），已恢复原安装到目标位置"),
            ),
            Err(re) => make_report(
                plan,
                InstallStatus::Failed,
                plan.backup_path.exists().then(|| plan.backup_path.clone()),
                None,
                format!(
                    "新版本就位失败（{e}）且自动恢复备份也失败（{re}）；备份位于 {}",
                    plan.backup_path.display()
                ),
            ),
        };
    }

    // 6) 健康检查（若配置 verify_args 或默认二进制存在性检查）。
    let exe_for_check = resolve_target_exe(plan);
    if let Err(reason) = run_health_check(plan, &exe_for_check) {
        return rollback_after_failed_install(plan, retry_dur, &format!("健康检查失败：{reason}"));
    }

    // 7) 拉起新版本（配置了 restart_exe 时拉起失败也回滚）。
    let mut restarted_pid = None;
    if let Some(restart_exe) = &plan.restart_exe {
        match spawn_detached(
            restart_exe,
            &plan.restart_args,
            plan.restart_current_dir.as_deref(),
        ) {
            Ok(pid) => restarted_pid = Some(pid),
            Err(e) => {
                return rollback_after_failed_install(
                    plan,
                    retry_dur,
                    &format!("拉起新版本失败：{e}"),
                );
            }
        }
    }

    if !plan.keep_backup && backup_moved {
        let _ = remove_path_any(&plan.backup_path);
    }

    let backup_out = if backup_moved && plan.keep_backup {
        Some(plan.backup_path.clone())
    } else {
        None
    };
    make_report(
        plan,
        InstallStatus::Succeeded,
        backup_out,
        restarted_pid,
        format!(
            "已成功安装版本 {} 到 {}（旧版本备份{}）",
            plan.target_version,
            plan.target.display(),
            if backup_moved {
                format!("保留在 {}", plan.backup_path.display())
            } else {
                "未保留/无旧版本".to_string()
            }
        ),
    )
}

fn resolve_target_exe(plan: &ApplyPlan) -> PathBuf {
    match plan.kind {
        TargetKind::Directory => plan.target.join(&plan.binary_rel_path),
        TargetKind::Binary => plan.target.clone(),
    }
}

fn rollback_after_failed_install(
    plan: &ApplyPlan,
    retry_dur: Duration,
    reason: &str,
) -> ApplyReport {
    // 先把坏的新版本挪到旁边的 `.bosk-failed-<pid>`（不直接删，避免句柄未释放时删除失败），
    // 再把备份 rename 回正式目标。
    let failed_new = sibling_temp_path(&plan.target, "failed")
        .unwrap_or_else(|_| plan.target.with_extension("bosk-failed"));
    let _ = remove_path_any(&failed_new);
    let target_exists = plan.target.exists();
    let moved_out = if target_exists {
        rename_with_retry(&plan.target, &failed_new, retry_dur).is_ok()
    } else {
        true
    };

    let backup_restored = if plan.backup_path.exists() {
        rename_with_retry(&plan.backup_path, &plan.target, retry_dur)
    } else {
        Err(io::Error::new(io::ErrorKind::NotFound, "备份路径不存在"))
    };

    match (moved_out, backup_restored) {
        (true, Ok(())) => {
            let _ = remove_path_any(&failed_new);
            let mut restarted_pid = None;
            let mut msg_extra = String::new();
            if plan.restart_on_rollback
                && let Some(restart_exe) = &plan.restart_exe
            {
                match spawn_detached(
                    restart_exe,
                    &plan.restart_args,
                    plan.restart_current_dir.as_deref(),
                ) {
                    Ok(pid) => restarted_pid = Some(pid),
                    Err(e) => {
                        msg_extra = format!("；但拉起回滚后旧版本失败：{e}");
                    }
                }
            }
            make_report(
                plan,
                InstallStatus::RolledBack,
                None,
                restarted_pid,
                format!(
                    "{reason}；已自动从备份恢复旧版本到 {}{msg_extra}",
                    plan.target.display()
                ),
            )
        }
        _ => make_report(
            plan,
            InstallStatus::Failed,
            plan.backup_path.exists().then(|| plan.backup_path.clone()),
            None,
            format!(
                "{reason}；且自动回滚恢复失败（moved_out={moved_out}）！请手动从备份 {} 恢复",
                plan.backup_path.display()
            ),
        ),
    }
}

/// 显式手动回滚：把 `backup_path`（此前安装保留的旧版本备份）恢复回 `target`，
/// 可选拉起恢复后的旧进程并更新状态文件。
pub fn rollback_to_backup(
    backup_path: &Path,
    target: &Path,
    restart_exe: Option<&Path>,
    restart_args: &[String],
    state_file: Option<&Path>,
) -> Result<ApplyReport, UpdaterError> {
    rollback_to_backup_with_reason(
        backup_path,
        target,
        restart_exe,
        restart_args,
        state_file,
        None,
        None,
    )
}

/// 显式手动/按指令回滚（带原因与恢复版本记录）：把 `backup_path` 恢复回 `target`，
/// 可选拉起恢复后的旧进程，并在状态文件中记录 `last_install` 与 `update_history`
/// （`ManualRollback` 事件、`reason` 与 `from_version`/`to_version`）。
pub fn rollback_to_backup_with_reason(
    backup_path: &Path,
    target: &Path,
    restart_exe: Option<&Path>,
    restart_args: &[String],
    state_file: Option<&Path>,
    reason: Option<&str>,
    restored_version: Option<&str>,
) -> Result<ApplyReport, UpdaterError> {
    if !backup_path.exists() {
        return Err(UpdaterError::Preflight(format!(
            "回滚备份不存在：{}",
            backup_path.display()
        )));
    }
    let result_file = state_file
        .and_then(Path::parent)
        .unwrap_or_else(|| backup_path.parent().unwrap_or(Path::new(".")))
        .join(format!(
            "manual-rollback-{}-{}.json",
            std::process::id(),
            now_unix_secs()
        ));
    let retry_dur = Duration::from_secs(30);
    let rolled_out = sibling_temp_path(target, "rolled-out")?;
    let _ = remove_path_any(&rolled_out);

    let had_target = target.exists();
    if had_target {
        rename_with_retry(target, &rolled_out, retry_dur).map_err(|e| {
            UpdaterError::RollbackFailed(format!("移动当前目标到临时目录失败（未改动备份）：{e}"))
        })?;
    }
    if let Err(e) = rename_with_retry(backup_path, target, retry_dur) {
        if had_target {
            let _ = rename_with_retry(&rolled_out, target, retry_dur);
        }
        return Err(UpdaterError::RollbackFailed(format!(
            "把备份恢复到目标失败（已尝试恢复原目标）：{e}"
        )));
    }
    let _ = remove_path_any(&rolled_out);

    let mut restarted_pid = None;
    if let Some(exe) = restart_exe {
        restarted_pid = Some(spawn_detached(exe, restart_args, None)?);
    }

    let previous_version = state_file
        .filter(|p| !p.as_os_str().is_empty())
        .and_then(|p| UpdaterState::load_lossy(p).current_version);
    let target_version = restored_version.unwrap_or("rollback").to_string();
    let message = match reason.map(str::trim).filter(|s| !s.is_empty()) {
        Some(reason_text) => format!(
            "手动回滚完成：已从备份 {} 恢复旧版本到 {}（原因：{reason_text}）",
            backup_path.display(),
            target.display()
        ),
        None => format!(
            "手动回滚完成：已从备份 {} 恢复旧版本到 {}",
            backup_path.display(),
            target.display()
        ),
    };
    let report = ApplyReport {
        status: InstallStatus::Succeeded,
        target: target.to_path_buf(),
        backup_path: None,
        restarted_pid,
        target_version: target_version.clone(),
        message: message.clone(),
        finished_at_unix: now_unix_secs(),
        result_file: result_file.clone(),
    };
    atomic_write_json(&result_file, &report)?;
    if let Some(st_path) = state_file
        && !st_path.as_os_str().is_empty()
    {
        let now = now_unix_secs();
        let reason_owned = reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let _ = UpdaterState::update_file(st_path, |st| {
            let from_version = previous_version
                .clone()
                .or_else(|| st.current_version.clone());
            if let Some(v) = restored_version {
                st.current_version = Some(v.to_string());
            }
            st.last_install = Some(InstallRecord {
                target: target.to_path_buf(),
                target_version: target_version.clone(),
                backup_path: None,
                status: InstallStatus::Succeeded,
                updated_at_unix: now,
                message: message.clone(),
                result_file: Some(result_file.clone()),
                previous_version: from_version.clone(),
                reason: reason_owned.clone(),
            });
            st.push_history(UpdateHistoryEntry {
                timestamp_unix: now,
                event: UpdateHistoryEvent::ManualRollback,
                from_version,
                to_version: restored_version.map(str::to_string),
                backup_path: Some(backup_path.to_path_buf()),
                reason: reason_owned.clone(),
                message: message.clone(),
            });
        });
    }
    Ok(report)
}
