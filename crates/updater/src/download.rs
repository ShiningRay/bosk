//! 下载到 staging、流式 SHA-256 校验、Ed25519 / minisign 签名校验与失败清理。
//!
//! 落盘顺序：先写 `<name>.part` → 核对字节数与 SHA-256 → 按公钥/`require_signature`
//! 策略验证签名 → 全部通过后才原子改名为正式文件并写入 `last_download` 状态。
//! 任一步失败都会删除本次 `.part` 文件（不会留下可被误安装的未校验产物）。

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use reqwest::Url;
use serde::{Deserialize, Serialize};
use task_scheduler::CancelToken;

use crate::{
    config::{Channel, UpdaterConfig},
    error::UpdaterError,
    fsutil::replace_file,
    hash::{normalize_sha256, sha256_file},
    http::{
        BoundedGet, StreamDownload, build_client, download_stream_to_part, get_bounded_bytes,
        get_optional_sidecar, parse_checked_url,
    },
    manifest::{UpdateAvailable, UpdateGateInfo, endpoint_url, validate_update_gate},
    rollout::RolloutSummary,
    signature::{VerifiedSignatureInfo, verify_file},
    state::{DownloadRecord, UpdateHistoryEntry, UpdateHistoryEvent, UpdaterState, now_unix_secs},
};

/// 下载产物的签名状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureStatus {
    /// 已用配置公钥验证签名通过。
    Verified,
    /// 未找到签名且未强制要求签名（仅按 SHA-256 放行，已如实记录）。
    Unsigned,
    /// 产物带签名，但未配置公钥无法验证（未强制要求签名时允许，如实记录）。
    UnverifiedNoKey,
}

impl SignatureStatus {
    /// 字符串形式（与状态文件 `signature_status` 字段一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Unsigned => "unsigned",
            Self::UnverifiedNoKey => "unverified_no_key",
        }
    }
}

/// 下载并校验完成的产物句柄信息（传给显式安装接口）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadedUpdate {
    /// 版本号。
    pub version: String,
    /// staging 中已校验的最终产物路径。
    pub artifact_path: PathBuf,
    /// 实际校验通过的 SHA-256（小写 hex）。
    pub sha256: String,
    /// 文件字节数。
    pub size: u64,
    /// 下载通道。
    pub channel: Channel,
    /// 签名状态。
    pub signature_status: SignatureStatus,
    /// 验签通过的详细信息（仅 `Verified` 时存在）。
    pub signature_info: Option<VerifiedSignatureInfo>,
    /// 签名说明（未签名/未验证原因，或验签 trusted comment 摘要）。
    pub signature_note: Option<String>,
    /// 来源 URL（已去除 userinfo/query）。
    pub source_url: String,
    /// 灰度发布策略快照（若该更新受灰度门禁约束；安装阶段据此再次复核）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<RolloutSummary>,
    /// 因低于最低安全版本越过冻结期的原因说明（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze_reason: Option<String>,
    /// manifest 声明的最低安全版本（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_supported_version: Option<String>,
    /// manifest 声明的撤版列表（供安装阶段复核）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub yanked_versions: Vec<String>,
    /// manifest 声明的推荐回退版本（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_to: Option<String>,
}

fn safe_file_stem(update: &UpdateAvailable) -> String {
    let raw = update
        .asset_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            Url::parse(&update.url).ok().and_then(|u| {
                u.path_segments()
                    .and_then(|mut s| s.next_back())
                    .map(str::to_string)
            })
        })
        .unwrap_or_else(|| format!("bosk-update-{}", update.latest));
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_start_matches('.');
    let out = if trimmed.is_empty() || trimmed == ".." {
        format!("bosk-update-{}", update.latest)
    } else {
        trimmed.to_string()
    };
    if out.len() > 180 {
        format!("bosk-update-{}", update.latest)
    } else {
        out
    }
}

fn remove_file_retry(path: &Path) {
    for _ in 0..10 {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn record_download_error(state_file: &Path, msg: &str) {
    let m = msg.to_string();
    let _ = UpdaterState::update_file(state_file, |st| {
        st.last_error = Some(m);
    });
}

/// 执行下载 + SHA-256 校验 + 签名策略。
pub fn download_update(
    config: &UpdaterConfig,
    update: &UpdateAvailable,
    progress: Option<&(dyn Fn(u64, Option<u64>) + Sync)>,
    cancel: Option<&CancelToken>,
) -> Result<DownloadedUpdate, UpdaterError> {
    config.validate()?;
    let expected_sha = normalize_sha256(&update.sha256)
        .ok_or_else(|| UpdaterError::InvalidSha256(update.sha256.clone()))?;
    let state_file = config.state_file();

    // 下载阶段复核灰度/冻结/撤版策略：未通过时绝不发起下载请求。
    if let Err(err) = validate_update_gate(
        config,
        UpdateGateInfo {
            rollout: update.rollout.as_ref(),
            freeze_reason: update.freeze_reason.as_deref(),
            min_supported_version: update.min_supported_version.as_deref(),
            yanked_versions: &update.yanked_versions,
            rollback_to: update.rollback_to.as_deref(),
            latest: &update.latest,
        },
    ) {
        let msg = format!("下载被更新策略拒绝：{err}");
        record_download_error(&state_file, &msg);
        let from = update.current.clone();
        let to = update.latest.clone();
        let reason = err.to_string();
        let _ = UpdaterState::update_file(&state_file, |st| {
            st.push_history(UpdateHistoryEntry {
                timestamp_unix: now_unix_secs(),
                event: UpdateHistoryEvent::Failed,
                from_version: Some(from),
                to_version: Some(to),
                backup_path: None,
                reason: Some(reason),
                message: msg,
            });
        });
        return Err(err);
    }

    // 公钥提前解析（坏公钥在下载前就报错，不白下几百 MB）。
    let public_key = config.parsed_public_key()?;
    if config.require_signature && public_key.is_none() {
        return Err(UpdaterError::InvalidConfig(
            "require_signature 已开启但未配置公钥".to_string(),
        ));
    }

    let staging_root = config.staging_dir();
    let dl_dir = staging_root.join("downloads").join(&update.latest);
    std::fs::create_dir_all(&dl_dir)?;
    let final_name = safe_file_stem(update);
    let final_path = dl_dir.join(&final_name);
    let part_path = dl_dir.join(format!("{final_name}.part"));
    remove_file_retry(&part_path);

    let client = build_client(config)?;
    let endpoint = endpoint_url(config)?;
    let artifact_url = parse_checked_url(&update.url, config.allow_insecure_http)?;

    // 1) 流式下载到 .part（内部同时计算 SHA-256 并处理取消/大小上限；失败自动删 .part）。
    let stats = match download_stream_to_part(
        &client,
        config,
        &endpoint,
        StreamDownload {
            url: &artifact_url,
            part_path: &part_path,
            expected_size: (update.size > 0).then_some(update.size),
            max_bytes: config.max_download_bytes,
        },
        progress,
        cancel,
    ) {
        Ok(s) => s,
        Err(e) => {
            remove_file_retry(&part_path);
            record_download_error(&state_file, &format!("下载失败：{e}"));
            return Err(e);
        }
    };

    // 2) SHA-256 强制匹配（不匹配拒绝并清理）。再以流式读盘复核一次，防写盘后内存/句柄异常。
    let actual_on_disk = match sha256_file(&part_path) {
        Ok(h) => h,
        Err(e) => {
            remove_file_retry(&part_path);
            let err = UpdaterError::Io(e);
            record_download_error(&state_file, &format!("SHA-256 复核读取失败：{err}"));
            return Err(err);
        }
    };
    if stats.sha256 != expected_sha || actual_on_disk != expected_sha {
        remove_file_retry(&part_path);
        record_download_error(
            &state_file,
            &format!("SHA-256 不匹配（期望 {expected_sha}，实际 {actual_on_disk}），已拒绝并清理"),
        );
        return Err(UpdaterError::Sha256Mismatch {
            expected: expected_sha,
            actual: actual_on_disk,
        });
    }

    // 3) 签名获取与策略判断。
    let mut sig_text: Option<String> = update.signature.clone();
    if sig_text.is_none()
        && let Some(sig_url_raw) = &update.signature_url
    {
        let sig_url = parse_checked_url(sig_url_raw, config.allow_insecure_http)?;
        match get_bounded_bytes(
            &client,
            config,
            &endpoint,
            BoundedGet {
                url: &sig_url,
                max_bytes: config.max_signature_bytes,
                context: "签名 sidecar 下载",
                accept: "text/plain, application/octet-stream, */*",
                timeout: config.request_timeout,
            },
            cancel,
        ) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(text) if !text.trim().is_empty() => sig_text = Some(text),
                _ => {
                    remove_file_retry(&part_path);
                    record_download_error(&state_file, "签名 sidecar 内容不是非空 UTF-8 文本");
                    return Err(UpdaterError::SignatureInvalid(
                        "签名 sidecar 内容为空或不是合法 UTF-8 文本".to_string(),
                    ));
                }
            },
            Err(e) => {
                remove_file_retry(&part_path);
                record_download_error(&state_file, &format!("下载显式签名失败：{e}"));
                return Err(e);
            }
        }
    }

    // 隐式 sidecar 探测：未给签名且配置了公钥（或要求签名）时，尝试 `<artifact>.minisig` / `.sig`。
    if sig_text.is_none() && (public_key.is_some() || config.require_signature) {
        for suffix in [".minisig", ".sig"] {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                remove_file_retry(&part_path);
                return Err(UpdaterError::Cancelled);
            }
            let mut probe = artifact_url.clone();
            probe.set_path(&format!("{}{suffix}", artifact_url.path()));
            probe.set_query(artifact_url.query());
            if let Ok(Some(bytes)) = get_optional_sidecar(
                &client,
                config,
                &endpoint,
                &probe,
                config.max_signature_bytes,
                cancel,
            ) && let Ok(text) = String::from_utf8(bytes)
                && !text.trim().is_empty()
            {
                sig_text = Some(text);
                break;
            }
        }
    }

    let (signature_status, signature_info, signature_note) = match (&public_key, &sig_text) {
        (Some(pk), Some(text)) => match verify_file(pk, &part_path, text) {
            Ok(info) => {
                let note = info
                    .trusted_comment
                    .clone()
                    .unwrap_or_else(|| "签名验证通过".to_string());
                (SignatureStatus::Verified, Some(info), Some(note))
            }
            Err(e) => {
                remove_file_retry(&part_path);
                record_download_error(&state_file, &format!("签名校验失败：{e}"));
                return Err(e);
            }
        },
        (None, Some(_)) => {
            if config.require_signature {
                remove_file_retry(&part_path);
                record_download_error(&state_file, "要求签名但未配置公钥");
                return Err(UpdaterError::SignatureMissing);
            }
            (
                SignatureStatus::UnverifiedNoKey,
                None,
                Some("产物附带签名但未配置公钥，未做密码学验签（仅校验 SHA-256）".to_string()),
            )
        }
        (_, None) if config.require_signature => {
            remove_file_retry(&part_path);
            record_download_error(&state_file, "要求签名但产物与 sidecar 均未提供签名");
            return Err(UpdaterError::SignatureMissing);
        }
        (Some(_), None) => (
            SignatureStatus::Unsigned,
            None,
            Some("未找到产物签名（require_signature=false，仅按 SHA-256 放行）".to_string()),
        ),
        (None, None) => (
            SignatureStatus::Unsigned,
            None,
            Some("未提供签名且未配置公钥（未签名状态已记录，仅校验 SHA-256）".to_string()),
        ),
    };

    // 4) 全部通过，原子改名为正式 staging 文件（覆盖同版本旧 staging 文件）。
    if let Err(e) = replace_file(&part_path, &final_path) {
        remove_file_retry(&part_path);
        record_download_error(&state_file, &format!("staging 落盘改名失败：{e}"));
        return Err(UpdaterError::Io(e));
    }

    let record = DownloadRecord {
        version: update.latest.clone(),
        artifact_path: final_path.clone(),
        sha256: expected_sha.clone(),
        size: stats.bytes,
        channel: update.channel.as_str().to_string(),
        downloaded_at_unix: now_unix_secs(),
        signature_status: signature_status.as_str().to_string(),
        signature_note: signature_note.clone(),
        verified_signature: signature_info.clone(),
    };
    UpdaterState::update_file(&state_file, |st| {
        st.last_download = Some(record);
        st.last_error = None;
    })?;

    Ok(DownloadedUpdate {
        version: update.latest.clone(),
        artifact_path: final_path,
        sha256: expected_sha,
        size: stats.bytes,
        channel: update.channel,
        signature_status,
        signature_info,
        signature_note,
        source_url: crate::http::redacted_url(&artifact_url),
        rollout: update.rollout.clone(),
        freeze_reason: update.freeze_reason.clone(),
        min_supported_version: update.min_supported_version.clone(),
        yanked_versions: update.yanked_versions.clone(),
        rollback_to: update.rollback_to.clone(),
    })
}
