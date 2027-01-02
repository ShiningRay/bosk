//! 更新器统一错误类型。错误消息中的 URL 一律去除 userinfo / query / fragment，
//! 避免把带凭据的下载链接写进日志或状态文件。

use std::{fmt, io, path::PathBuf};

/// 应用内更新器错误。
#[derive(Debug)]
pub enum UpdaterError {
    /// 配置非法（如 require_signature 开启但未配置公钥、非法数值）。
    InvalidConfig(String),
    /// 版本号不是合法 semver。
    InvalidVersion(String),
    /// 更新通道字符串非法（只接受 `stable` / `beta`）。
    InvalidChannel(String),
    /// URL 无法解析。
    InvalidUrl(String),
    /// 非回环地址使用了明文 HTTP（默认拒绝；HTTPS 或本机回环 HTTP 才允许）。
    InsecureUrl(String),
    /// 底层文件 IO 错误。
    Io(io::Error),
    /// HTTP 非 2xx 响应（含状态码、脱敏 URL、截断后的响应片段）。
    HttpStatus {
        /// HTTP 状态码。
        status: u16,
        /// 已脱敏的请求 URL。
        url: String,
        /// 截断并脱敏的响应正文片段（最多 300 字符）。
        body: String,
    },
    /// 请求或读取超时。
    Timeout {
        /// 发生超时的阶段说明。
        context: String,
    },
    /// 网络 / TLS / 连接层错误。
    Transport {
        /// 发生错误的阶段说明。
        context: String,
        /// 底层错误信息（已脱敏）。
        message: String,
    },
    /// 响应体超过配置的字节上限。
    ResponseTooLarge {
        /// 允许的最大字节数。
        limit: u64,
        /// 哪类响应超限。
        context: String,
    },
    /// manifest 结构非法或缺少版本字段。
    InvalidManifest(String),
    /// 清单中找不到适配当前（或指定）平台与架构的产物。
    NoCompatibleArtifact {
        /// 候选版本。
        version: String,
        /// 目标平台（windows / macos / linux）。
        platform: String,
        /// 目标架构（x86_64 / arm64）。
        arch: String,
    },
    /// 产物没有可用的 SHA-256（sha256 校验强制开启，缺失即拒绝）。
    MissingSha256 {
        /// 产物名称。
        artifact: String,
    },
    /// 清单中的 SHA-256 格式非法。
    InvalidSha256(String),
    /// 下载完成后 SHA-256 与期望不匹配（已清理下载文件）。
    Sha256Mismatch {
        /// 期望的 SHA-256（小写 hex）。
        expected: String,
        /// 实际计算出的 SHA-256（小写 hex）。
        actual: String,
    },
    /// 下载字节数与清单声明不一致（已清理下载文件）。
    SizeMismatch {
        /// 期望字节数。
        expected: u64,
        /// 实际字节数。
        actual: u64,
    },
    /// 下载流超过 `max_download_bytes`（已清理下载文件）。
    DownloadTooLarge {
        /// 允许的最大字节数。
        limit: u64,
    },
    /// 已开启要求签名，但产物未提供签名且 sidecar 也不存在（已清理下载文件）。
    SignatureMissing,
    /// 签名校验失败（签名不匹配、全局签名不匹配或 key id 不匹配；已清理下载文件）。
    SignatureInvalid(String),
    /// 签名算法不受支持（例如 minisign SLH-DSA `.minisig2`）。
    SignatureUnsupported(String),
    /// 公钥格式非法。
    PublicKeyInvalid(String),
    /// 压缩包损坏或包含不支持的格式/压缩算法。
    Archive(String),
    /// 压缩包内路径穿越、绝对路径或危险链接（Zip Slip 防护）。
    UnsafeArchivePath(String),
    /// 安装前预检失败（目标/产物缺失等；未触碰现有安装）。
    Preflight(String),
    /// 等待旧进程退出超时。
    ProcessExitTimeout {
        /// 旧进程 PID。
        pid: u32,
        /// 已等待秒数。
        waited_secs: u64,
    },
    /// 同一目标已有另一个安装助手在执行（锁文件存在）。
    AlreadyRunning(PathBuf),
    /// 安装失败且未能完成替换（若备份已生成会自动尝试恢复，详见 message）。
    InstallFailed(String),
    /// 回滚操作本身失败。
    RollbackFailed(String),
    /// 当前安装未命中灰度发布（下载/安装阶段拒绝执行，不产生任何下载或文件改动）。
    NotInRollout {
        /// 未命中原因。
        reason: String,
        /// 安装 ID 分桶 `0..=99`。
        bucket: u8,
        /// 灰度比例 `0..=100`。
        percentage: u8,
    },
    /// 目标版本处于版本冻结期（下载/安装阶段拒绝执行）。
    UpdateFrozen {
        /// 冻结原因。
        reason: String,
    },
    /// 当前版本或目标版本已被撤回（yanked），拒绝继续下载/安装。
    VersionYanked {
        /// 被撤回的版本。
        version: String,
        /// manifest 推荐的 `rollback_to` 版本（若有）。
        rollback_to: Option<String>,
        /// 回滚/处理提示。
        message: String,
    },
    /// 操作被 `CancelToken` 取消。
    Cancelled,
    /// JSON 序列化/反序列化失败。
    Json(serde_json::Error),
    /// 设置键命中 secret 守卫，拒绝写入 JSON 设置层。
    SettingsSecretKey(String),
}

impl fmt::Display for UpdaterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "更新配置无效：{msg}"),
            Self::InvalidVersion(v) => write!(f, "版本号不是合法 semver：{v}"),
            Self::InvalidChannel(c) => write!(f, "未知更新通道 `{c}`（支持 stable / beta）"),
            Self::InvalidUrl(u) => write!(f, "URL 非法：{u}"),
            Self::InsecureUrl(u) => write!(f, "拒绝非回环明文 HTTP URL：{u}（请使用 https）"),
            Self::Io(e) => write!(f, "文件读写失败：{e}"),
            Self::HttpStatus { status, url, body } => {
                if body.is_empty() {
                    write!(f, "HTTP 请求失败（状态码 {status}）：{url}")
                } else {
                    write!(f, "HTTP 请求失败（状态码 {status}）：{url}；{body}")
                }
            }
            Self::Timeout { context } => write!(f, "网络请求超时（{context}）"),
            Self::Transport { context, message } => {
                write!(f, "网络传输错误（{context}）：{message}")
            }
            Self::ResponseTooLarge { limit, context } => {
                write!(f, "{context} 响应超过大小上限 {limit} 字节")
            }
            Self::InvalidManifest(msg) => write!(f, "更新清单格式无效：{msg}"),
            Self::NoCompatibleArtifact {
                version,
                platform,
                arch,
            } => write!(
                f,
                "版本 {version} 没有适配 {platform}-{arch} 的便携更新产物"
            ),
            Self::MissingSha256 { artifact } => {
                write!(f, "产物 {artifact} 缺少 SHA-256 校验值，拒绝下载/安装")
            }
            Self::InvalidSha256(s) => write!(f, "SHA-256 格式非法：{s}"),
            Self::Sha256Mismatch { expected, actual } => write!(
                f,
                "SHA-256 校验不匹配（期望 {expected}，实际 {actual}），已拒绝并清理"
            ),
            Self::SizeMismatch { expected, actual } => {
                write!(
                    f,
                    "产物大小不匹配（期望 {expected} 字节，实际 {actual} 字节）"
                )
            }
            Self::DownloadTooLarge { limit } => {
                write!(f, "下载内容超过大小上限 {limit} 字节，已中止并清理")
            }
            Self::SignatureMissing => {
                write!(f, "已开启「要求签名」，但产物未提供签名文件，已拒绝并清理")
            }
            Self::SignatureInvalid(msg) => write!(f, "签名校验失败：{msg}（已拒绝并清理）"),
            Self::SignatureUnsupported(msg) => write!(f, "不支持的签名算法：{msg}"),
            Self::PublicKeyInvalid(msg) => write!(f, "更新公钥无效：{msg}"),
            Self::Archive(msg) => write!(f, "更新包解压失败：{msg}"),
            Self::UnsafeArchivePath(msg) => write!(f, "更新包包含不安全路径，已拒绝解压：{msg}"),
            Self::Preflight(msg) => write!(f, "安装预检未通过（未修改现有安装）：{msg}"),
            Self::ProcessExitTimeout { pid, waited_secs } => write!(
                f,
                "等待旧进程 PID={pid} 退出超时（已等待 {waited_secs}s），未替换任何文件"
            ),
            Self::AlreadyRunning(lock) => {
                write!(f, "已有更新安装助手正在运行（锁文件 {}）", lock.display())
            }
            Self::InstallFailed(msg) => write!(f, "安装失败：{msg}"),
            Self::RollbackFailed(msg) => write!(f, "回滚失败：{msg}"),
            Self::NotInRollout {
                reason,
                bucket,
                percentage,
            } => write!(
                f,
                "未命中灰度发布（分桶 {bucket}，灰度比例 {percentage}%），拒绝下载/安装：{reason}"
            ),
            Self::UpdateFrozen { reason } => write!(f, "更新已被版本冻结阻止：{reason}"),
            Self::VersionYanked {
                version,
                rollback_to,
                message,
            } => match rollback_to {
                Some(target) => write!(
                    f,
                    "版本 {version} 已被撤回（yanked），拒绝继续使用；请回滚到 {target}：{message}"
                ),
                None => write!(
                    f,
                    "版本 {version} 已被撤回（yanked），拒绝继续使用：{message}"
                ),
            },
            Self::Cancelled => write!(f, "操作已取消"),
            Self::Json(e) => write!(f, "JSON 解析/序列化失败：{e}"),
            Self::SettingsSecretKey(k) => {
                write!(
                    f,
                    "敏感设置键 `{k}` 不允许写入 JSON 设置文件（须使用 OS keychain）"
                )
            }
        }
    }
}

impl std::error::Error for UpdaterError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for UpdaterError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for UpdaterError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}
