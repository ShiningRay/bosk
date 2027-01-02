//! Commit Signing 设置页与签名徽标逻辑（issue #105 / docs/plan.md §10.15）。
//!
//! # 范围
//! - Preferences → Commit Signing 页：格式 off/openpgp/ssh、全局默认与仓库级
//!   覆盖（git config local）、Sign commits/tags by default、GPG program +
//!   secret key 发现、SSH `~/.ssh/*.pub` 发现 + allowed_signers 文件维护；
//! - **写前 plan 预览**：所有 git config 修改先经
//!   [`signing::GitConfig::plan_signing_config`] 列出键 / 旧值 / 新值，用户
//!   显式点击「应用」后才调用 `apply_signing_config_plan`（绝不静默改配置）；
//! - GitHub 公钥对接：上传 GPG 公钥（`POST /user/gpg_keys`）与 SSH 签名公钥
//!   （`POST /user/ssh_signing_keys`）、与 `GET` 列表按 fingerprint / key blob
//!   比对是否已上传、可删除；未连接 GitHub 时明确提示；
//! - 签名徽标：本地验证（`crates/signing` 的 `%G?` / verify-commit 解析）→
//!   Good / Bad / Unknown / Unsigned；GitHub 提交验证 API 返回的
//!   `verified=true` 才显示 **Verified**，否则显示 Unverified + 原因诊断。
//!   **绝不伪造 Verified**。
//!
//! # 安全
//! - 只保存公钥 / 配置，不保存私钥、passphrase 或 token；
//! - token 只在后台从 OS keychain 读取后交给 `GitHubClient` 的
//!   `Authorization` 头；不进入 UI 状态 / 错误文案 / 设置 JSON；
//! - 所有 `git` / `gpg` 子进程都以 argv 数组调用，不拼 shell 字符串。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::component::button::Button;
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::setting::{SettingGroup, SettingItem, SettingPage};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Entity, Global, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    TestSupportExt as _, div, px, rgb,
};
use serde_json::{Value, json};

use github::{
    GitHubClient, GitHubError, GitHubHost, GpgKey as UploadedGpgKey, SecretToken,
    SshSigningKey as UploadedSshKey, TokenStore,
};
use signing::{
    GitConfig, GitConfigScope, GpgKey as LocalGpgKey, SignatureInfo, SigningConfig,
    SigningConfigPlan, SigningFormat, SigningStatus, SshPublicKey, allowed_signers_line,
    detect_gpg_program, detect_ssh_keygen_program, list_secret_keys, list_ssh_public_keys,
    list_ssh_public_keys_with_fingerprints, parse_ssh_public_key, remove_allowed_signer,
    upsert_allowed_signer,
};

use crate::diff_view::run_git_bounded;
use crate::preferences::SettingsGlobal;
use crate::settings::{SettingsStore, default_value_for_key, keys};

// ---------------------------------------------------------------------------
// 表单模型 / scope
// ---------------------------------------------------------------------------

/// git config 写入作用域选择（全局默认 vs 本仓库 local 覆盖）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum SigningScopeChoice {
    /// `git config --global`（Bosk 用户设置层对应 `signing.*` 键）。
    #[default]
    Global,
    /// `git config --local`（仓库级覆盖，存 `<repo>/.git/bosk-settings.json`）。
    Local,
}

impl SigningScopeChoice {
    pub const ALL: [SigningScopeChoice; 2] = [Self::Global, Self::Local];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Local => "local",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Global => "全局默认（global）",
            Self::Local => "本仓库覆盖（local）",
        }
    }

    pub fn config_scope(self) -> GitConfigScope {
        match self {
            Self::Global => GitConfigScope::Global,
            Self::Local => GitConfigScope::Local,
        }
    }
}

/// Commit Signing 页的完整配置表单（与 [`SigningConfig`] 一一对应）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigningForm {
    pub format: SigningFormat,
    pub signing_key: String,
    pub gpg_program: String,
    pub ssh_program: String,
    pub allowed_signers_file: String,
    pub sign_commits: bool,
    pub sign_tags: bool,
}

impl Default for SigningForm {
    fn default() -> Self {
        Self {
            format: SigningFormat::Off,
            signing_key: String::new(),
            gpg_program: String::new(),
            ssh_program: String::new(),
            allowed_signers_file: String::new(),
            sign_commits: false,
            sign_tags: false,
        }
    }
}

impl SigningForm {
    /// 转为 `crates/signing` 的配置模型（空字符串归一为 `None`）。
    pub fn to_config(&self) -> SigningConfig {
        let mut config =
            SigningConfig::new(self.format).with_defaults(self.sign_commits, self.sign_tags);
        let non_empty = |value: &str| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        if let Some(key) = non_empty(&self.signing_key) {
            config = config.with_signing_key(key);
        }
        if let Some(program) = non_empty(&self.gpg_program) {
            config = config.with_gpg_program(program);
        }
        if let Some(program) = non_empty(&self.ssh_program) {
            config = config.with_ssh_program(program);
        }
        if let Some(path) = non_empty(&self.allowed_signers_file) {
            config = config.with_allowed_signers_file(path);
        }
        config
    }
}

// ---------------------------------------------------------------------------
// git config plan 预览
// ---------------------------------------------------------------------------

/// 一条 plan 预览行（键 / 新值 / 旧值 / 是否改动）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPreviewRow {
    pub key: String,
    pub value: String,
    pub previous: Option<String>,
    pub changed: bool,
}

impl PlanPreviewRow {
    pub fn description(&self) -> String {
        let current = self.previous.as_deref().unwrap_or("（未设置）");
        if self.changed {
            format!("{}: {} → {}（将修改）", self.key, current, self.value)
        } else {
            format!("{}: {}（无变化）", self.key, self.value)
        }
    }
}

/// plan 预览快照（含原始 [`SigningConfigPlan`]，供显式 apply 使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPreview {
    pub scope: SigningScopeChoice,
    pub scope_label: String,
    pub plan: SigningConfigPlan,
    pub applied: bool,
}

impl PlanPreview {
    pub fn rows(&self) -> Vec<PlanPreviewRow> {
        self.plan
            .settings
            .iter()
            .map(|setting| PlanPreviewRow {
                key: setting.key.clone(),
                value: setting.value.clone(),
                previous: setting.previous.clone(),
                changed: setting.changed,
            })
            .collect()
    }

    pub fn changed_count(&self) -> usize {
        self.plan.settings.iter().filter(|s| s.changed).count()
    }

    pub fn is_unchanged(&self) -> bool {
        self.plan.is_unchanged()
    }

    pub fn summary(&self) -> String {
        let changed = self.changed_count();
        if self.plan.settings.is_empty() {
            return format!(
                "{}：格式为 off，不会修改任何 git config 键",
                self.scope_label
            );
        }
        if changed == 0 {
            format!(
                "{}：无改动（{} 个键均已是目标值）",
                self.scope_label,
                self.plan.settings.len()
            )
        } else {
            format!(
                "{}：将修改 {} / {} 个 git config 键",
                self.scope_label,
                changed,
                self.plan.settings.len()
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 测试注入（与 PrHubFactoryOverride 同类：避免测试触碰真实 keychain / gpg）
// ---------------------------------------------------------------------------

/// 测试注入的 GitHub 连接（本地 mock server + 假 token）。
#[derive(Clone)]
pub struct GitHubTestConnection {
    pub host: GitHubHost,
    pub token: SecretToken,
}

/// 测试覆盖项（生产运行时为 `None`，全部走真实 git / gpg / keychain）。
#[derive(Default, Clone)]
pub struct SigningTestOverrides {
    /// 隔离全局 git config：设置后所有 GitConfig 操作带
    /// `GIT_CONFIG_GLOBAL=<path>` 与 `GIT_CONFIG_NOSYSTEM=1`。
    pub git_config_global: Option<PathBuf>,
    /// 覆盖 GPG secret key 发现结果（不 spawn gpg）。
    pub gpg_keys: Option<Vec<LocalGpgKey>>,
    /// 覆盖 GPG 公钥导出文本（不 spawn gpg）。
    pub gpg_public_key: Option<String>,
    /// 覆盖 SSH 公钥发现结果。
    pub ssh_keys: Option<Vec<SshPublicKey>>,
    /// 覆盖 SSH 目录（默认 `~/.ssh`）。
    pub ssh_dir: Option<PathBuf>,
    /// 覆盖 `ssh-keygen` 程序路径。
    pub ssh_keygen_program: Option<String>,
    /// 覆盖 GitHub 连接（默认使用设置里的 host + OS keychain token）。
    pub github: Option<GitHubTestConnection>,
    /// 覆盖生产 keychain token store（测试用 MemoryTokenStore 避免触碰
    /// 真实 OS keychain；`github` 为 `Some` 时优先使用字面连接）。
    pub github_token_store: Option<Arc<dyn TokenStore>>,
}

impl Global for SigningTestOverrides {}

pub fn test_overrides(cx: &App) -> Option<&SigningTestOverrides> {
    cx.try_global::<SigningTestOverrides>()
}

// ---------------------------------------------------------------------------
// Key 发现 / 解析 / 匹配
// ---------------------------------------------------------------------------

/// 一次 key 发现的结果（后台线程计算，主线程写入 [`SigningUiState`]）。
#[derive(Debug, Clone, Default)]
pub struct KeyDiscoveryResult {
    pub gpg_keys: Vec<LocalGpgKey>,
    pub gpg_program: Option<String>,
    pub gpg_error: Option<String>,
    pub ssh_keys: Vec<SshPublicKey>,
    pub ssh_dir: Option<PathBuf>,
    pub ssh_keygen_program: Option<String>,
    pub ssh_error: Option<String>,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// 解析实际使用的 gpg 程序：表单显式值优先，否则自动探测（PATH / Gpg4win /
/// Git for Windows / Homebrew / Unix 常见路径），最后回退 `"gpg"`。
pub fn effective_gpg_program(form: &SigningForm) -> String {
    let configured = form.gpg_program.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    detect_gpg_program()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "gpg".to_string())
}

/// 解析实际使用的 ssh-keygen 程序。
pub fn effective_ssh_program(
    form: &SigningForm,
    overrides: Option<&SigningTestOverrides>,
) -> String {
    if let Some(program) = overrides.and_then(|o| o.ssh_keygen_program.clone()) {
        return program;
    }
    let configured = form.ssh_program.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    detect_ssh_keygen_program()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "ssh-keygen".to_string())
}

/// 解析实际使用的 SSH 公钥目录（`~/.ssh` 或测试覆盖）。
pub fn effective_ssh_dir(overrides: Option<&SigningTestOverrides>) -> Option<PathBuf> {
    if let Some(dir) = overrides.and_then(|o| o.ssh_dir.clone()) {
        return Some(dir);
    }
    home_dir().map(|home| home.join(".ssh"))
}

/// 同步发现 GPG secret keys 与 SSH 公钥（后台任务与测试共用）。
pub fn discover_signing_keys(
    form: &SigningForm,
    overrides: &SigningTestOverrides,
) -> KeyDiscoveryResult {
    let mut result = KeyDiscoveryResult::default();

    // ---- GPG ----
    let gpg_program = effective_gpg_program(form);
    result.gpg_program = Some(gpg_program.clone());
    if let Some(keys) = &overrides.gpg_keys {
        result.gpg_keys = keys.clone();
    } else {
        match list_secret_keys(&gpg_program) {
            Ok(keys) => result.gpg_keys = keys,
            Err(err) => result.gpg_error = Some(err.to_string()),
        }
    }

    // ---- SSH ----
    let ssh_dir = effective_ssh_dir(Some(overrides));
    let ssh_program = effective_ssh_program(form, Some(overrides));
    result.ssh_dir = ssh_dir.clone();
    result.ssh_keygen_program = Some(ssh_program.clone());
    if let Some(keys) = &overrides.ssh_keys {
        result.ssh_keys = keys.clone();
    } else if let Some(dir) = &ssh_dir {
        match list_ssh_public_keys_with_fingerprints(dir, &ssh_program) {
            Ok(keys) => result.ssh_keys = keys,
            Err(err) => {
                // ssh-keygen 缺失 / 指纹失败时仍尽量列出公钥文件，只是无指纹。
                match list_ssh_public_keys(dir) {
                    Ok(keys) => {
                        result.ssh_keys = keys;
                        result.ssh_error = Some(format!(
                            "未能读取全部 SSH 公钥指纹（{err}）；公钥列表已加载但无指纹"
                        ));
                    }
                    Err(fallback_err) => result.ssh_error = Some(fallback_err.to_string()),
                }
            }
        }
    }
    result
}

/// 在已发现的 GPG keys 中解析当前 `user.signingkey` 指向的 key。
pub fn resolve_gpg_selection(form: &SigningForm, keys: &[LocalGpgKey]) -> Option<LocalGpgKey> {
    let needle = form.signing_key.trim();
    if needle.is_empty() {
        return None;
    }
    let needle_upper = needle.to_ascii_uppercase();
    keys.iter()
        .find(|key| {
            key.key_id.eq_ignore_ascii_case(needle)
                || key.fingerprint.eq_ignore_ascii_case(needle)
                || (!key.fingerprint.is_empty()
                    && key
                        .fingerprint
                        .to_ascii_uppercase()
                        .ends_with(&needle_upper))
        })
        .cloned()
}

/// 当前选择的 GPG 公钥指纹（优先从已发现 key 解析；否则若签名 key 本身像
/// 40 位指纹则原样使用）。
pub fn selected_gpg_fingerprint(form: &SigningForm, keys: &[LocalGpgKey]) -> Option<String> {
    if let Some(key) = resolve_gpg_selection(form, keys) {
        if !key.fingerprint.is_empty() {
            return Some(key.fingerprint);
        }
        if !key.key_id.is_empty() {
            return Some(key.key_id);
        }
    }
    let needle = form.signing_key.trim();
    let compact: String = needle
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase();
    if compact.len() >= 16 && compact.chars().all(|ch| ch.is_ascii_hexdigit()) {
        Some(compact)
    } else {
        None
    }
}

/// 在已发现的 SSH 公钥中解析当前 `user.signingkey` 指向的 key。
pub fn resolve_ssh_selection(form: &SigningForm, keys: &[SshPublicKey]) -> Option<SshPublicKey> {
    let desired = form.signing_key.trim();
    if desired.is_empty() {
        return None;
    }
    if let Some(key) = keys
        .iter()
        .find(|key| paths_equivalent(&key.path, Path::new(desired)))
    {
        return Some(key.clone());
    }
    // 列表尚未扫描时尝试直接读取 `.pub` 文件。
    if desired.ends_with(".pub") {
        let path = Path::new(desired);
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(key) = parse_ssh_public_key(path, &text)
        {
            return Some(key);
        }
    }
    None
}

fn paths_equivalent(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    a.to_string_lossy()
        .replace('\\', "/")
        .eq_ignore_ascii_case(&b.to_string_lossy().replace('\\', "/"))
}

/// 已上传的 GPG 公钥中匹配当前选择的那一条（按 fingerprint / key id）。
pub fn matching_uploaded_gpg<'a>(
    form: &SigningForm,
    local_keys: &[LocalGpgKey],
    uploaded: &'a [UploadedGpgKey],
) -> Option<&'a UploadedGpgKey> {
    let selected = resolve_gpg_selection(form, local_keys);
    let needle = selected
        .as_ref()
        .map(|key| {
            if !key.fingerprint.is_empty() {
                key.fingerprint.clone()
            } else {
                key.key_id.clone()
            }
        })
        .or_else(|| {
            let raw = form.signing_key.trim();
            (!raw.is_empty()).then(|| raw.to_string())
        })?;
    uploaded
        .iter()
        .find(|key| key.matches_fingerprint_or_id(&needle))
}

/// 已上传的 SSH 签名公钥中匹配当前选择的那一条（key blob 或指纹）。
pub fn matching_uploaded_ssh<'a>(
    form: &SigningForm,
    local_keys: &[SshPublicKey],
    uploaded: &'a [UploadedSshKey],
) -> Option<&'a UploadedSshKey> {
    let selected = resolve_ssh_selection(form, local_keys)?;
    let blob = selected.allowed_signers_pubkey();
    uploaded.iter().find(|key| {
        key.key_blob() == blob
            || selected
                .fingerprint
                .as_deref()
                .zip(key.fingerprint.as_deref())
                .is_some_and(|(local, remote)| local.trim().eq_ignore_ascii_case(remote.trim()))
    })
}

// ---------------------------------------------------------------------------
// 本地 / GitHub 验证徽标与诊断
// ---------------------------------------------------------------------------

/// 本地签名状态徽标文案（Good / Bad / Unknown / Unsigned + 过期/撤销等）。
pub fn local_signature_badge_label(status: SigningStatus) -> &'static str {
    match status {
        SigningStatus::Good => "Good",
        SigningStatus::Bad => "Bad",
        SigningStatus::Unknown => "Unknown",
        SigningStatus::Unsigned => "Unsigned",
        SigningStatus::ExpiredSignature => "Expired signature",
        SigningStatus::ExpiredKey => "Expired key",
        SigningStatus::RevokedKey => "Revoked key",
        SigningStatus::MissingKey => "Missing key",
        SigningStatus::Other(_) => "Unknown",
    }
}

/// 本地签名状态徽标颜色（与 PR/checks 调色板一致）。
pub fn local_signature_badge_color(status: SigningStatus) -> u32 {
    match status {
        SigningStatus::Good => 0x2fbf71,
        SigningStatus::Bad => 0xef6e5e,
        SigningStatus::Unsigned => 0x8b949e,
        SigningStatus::Unknown
        | SigningStatus::ExpiredSignature
        | SigningStatus::ExpiredKey
        | SigningStatus::RevokedKey
        | SigningStatus::MissingKey
        | SigningStatus::Other(_) => 0xe5b445,
    }
}

/// 本地验证详情文案（徽标 aria / 提交详情展示）。
pub fn describe_signature_info(info: &SignatureInfo) -> String {
    let mut parts = vec![format!(
        "本地验证：{}",
        local_signature_badge_label(info.status)
    )];
    if let Some(signer) = &info.signer {
        parts.push(format!("signer={signer}"));
    }
    if let Some(key_id) = &info.key_id {
        parts.push(format!("key={key_id}"));
    }
    if let Some(fingerprint) = &info.fingerprint
        && info.key_id.as_deref() != Some(fingerprint.as_str())
    {
        parts.push(format!("fingerprint={fingerprint}"));
    }
    if let Some(hint) = &info.hint {
        parts.push(format!("提示：{hint}"));
    }
    parts.join(" · ")
}

/// GitHub 提交验证状态（只来自 GitHub API 返回）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GitHubVerificationState {
    #[default]
    NotChecked,
    Loading,
    /// GitHub API 明确返回 `verified = true`。
    Verified {
        verified_at: Option<String>,
    },
    /// GitHub API 明确返回 `verified = false` 及原因诊断。
    Unverified {
        reason: Option<String>,
        detail: String,
    },
    /// 无 GitHub 远端 / 未连接 / API 失败（不是 Verified，也不是 Unverified）。
    Unavailable {
        message: String,
    },
}

impl GitHubVerificationState {
    /// 只有 API 返回的 `verified = true` 才能得到 `true`。
    pub fn is_verified(&self) -> bool {
        matches!(self, Self::Verified { .. })
    }

    /// 徽标文案与颜色（None = 不显示徽标）。
    pub fn badge(&self) -> Option<(&'static str, u32)> {
        match self {
            Self::NotChecked | Self::Unavailable { .. } => None,
            Self::Loading => Some(("GitHub 验证中…", 0x8b949e)),
            Self::Verified { .. } => Some(("Verified", 0x2fbf71)),
            Self::Unverified { .. } => Some(("Unverified", 0xe5b445)),
        }
    }

    pub fn detail_text(&self) -> String {
        match self {
            Self::NotChecked => "GitHub 验证：尚未检查".to_string(),
            Self::Loading => "GitHub 验证：正在查询 commit verification API…".to_string(),
            Self::Verified { verified_at } => match verified_at {
                Some(at) if !at.trim().is_empty() => {
                    format!("GitHub Verified（verified_at={}）", at.trim())
                }
                _ => "GitHub Verified（verified=true）".to_string(),
            },
            Self::Unverified { detail, .. } => format!("GitHub Unverified：{detail}"),
            Self::Unavailable { message } => format!("GitHub 验证不可用：{message}"),
        }
    }
}

/// 把 GitHub commit verification API 的返回映射为 UI 状态。
///
/// **绝不伪造 Verified**：只有 `verification.verified == true` 才返回
/// [`GitHubVerificationState::Verified`]。
pub fn github_verification_from_api(
    verification: &github::CommitVerification,
) -> GitHubVerificationState {
    if verification.verified {
        GitHubVerificationState::Verified {
            verified_at: verification.verified_at.clone(),
        }
    } else {
        GitHubVerificationState::Unverified {
            reason: verification.reason.clone(),
            detail: github_verification_diagnosis(verification.reason.as_deref()),
        }
    }
}

/// 将 GitHub 未验证原因翻译成可操作诊断（保留原因为英文 code）。
pub fn github_verification_diagnosis(reason: Option<&str>) -> String {
    let Some(reason) = reason.map(str::trim).filter(|reason| !reason.is_empty()) else {
        return "GitHub 未验证（API 未返回原因）".to_string();
    };
    match reason {
        "unverified_email" => "提交/签名邮箱不属于 GitHub 账号已验证邮箱（unverified_email）：请在 GitHub Settings → Emails 添加并验证该邮箱".to_string(),
        "no_user" => "提交/签名邮箱没有对应的 GitHub 账号（no_user）".to_string(),
        "unknown_key" => "签名公钥尚未上传到 GitHub 账号（unknown_key）：请在 Commit Signing 页上传对应公钥".to_string(),
        "bad_email" => "签名密钥 UID 中的邮箱与提交邮箱不匹配（bad_email）".to_string(),
        "bad_signature" => "签名本身无效，GitHub 无法验证（bad_signature）".to_string(),
        "expired_key" => "签名密钥已过期（expired_key）".to_string(),
        "revoked_key" => "签名密钥已撤销（revoked_key）".to_string(),
        "unsupported_signature_type" => {
            "GitHub 不支持该签名类型（unsupported_signature_type）".to_string()
        }
        "gpgverify_error" => "GitHub GPG 验证出错（gpgverify_error），稍后重试".to_string(),
        "gpgverify_unavailable" => {
            "GitHub GPG 验证服务暂不可用（gpgverify_unavailable）".to_string()
        }
        other => format!("GitHub 未验证（原因：{other}）"),
    }
}

/// 单个提交的完整验证结果（本地 `git` 验证 + 可选 GitHub verification API）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitVerificationOutcome {
    pub local: Result<SignatureInfo, String>,
    pub github: GitHubVerificationState,
    pub github_remote: Option<String>,
}

/// 后台线程同步执行：本地 `signing::verify_commit`，若仓库有 GitHub 远端且
/// 已连接账号（或测试注入）则调用 `GET /repos/{owner}/{repo}/commits/{ref}`
/// 解析 `commit.verification`。只有 API 返回 `verified=true` 才为 Verified。
pub fn verify_commit_details_blocking(
    repo: &Path,
    oid_hex: &str,
    configured_host: &str,
    overrides: Option<&SigningTestOverrides>,
) -> CommitVerificationOutcome {
    let local = signing::verify_commit(repo, oid_hex).map_err(|err| err.to_string());
    let detected = crate::github_pr::read_git_remotes(repo)
        .ok()
        .and_then(|output| {
            crate::github_pr::select_pr_repo(
                &crate::github_pr::parse_git_remote_output(&output),
                Some(configured_host),
            )
        });
    let Some(detected) = detected else {
        return CommitVerificationOutcome {
            local,
            github: GitHubVerificationState::Unavailable {
                message: "当前仓库没有 GitHub 远端（仅显示本地签名验证）".to_string(),
            },
            github_remote: None,
        };
    };
    let full_name = detected.target.full_name();
    let source = if let Some(connection) = overrides.and_then(|o| o.github.clone()) {
        GitHubConnectionSource::Literal(connection)
    } else {
        GitHubConnectionSource::Keyring {
            host: detected.target.host.clone(),
            token_store: overrides
                .and_then(|o| o.github_token_store.clone())
                .unwrap_or_else(|| Arc::new(github::KeyringTokenStore::new())),
        }
    };
    let github = match source.build_client() {
        Ok(client) => match client.get_commit_verification(
            &detected.target.owner,
            &detected.target.repo,
            oid_hex,
        ) {
            Ok(verification) => github_verification_from_api(&verification),
            Err(err) => GitHubVerificationState::Unavailable {
                message: format!(
                    "GitHub commit verification API 失败：{}",
                    format_github_error(&err)
                ),
            },
        },
        Err(err) => GitHubVerificationState::Unavailable { message: err },
    };
    CommitVerificationOutcome {
        local,
        github,
        github_remote: Some(full_name),
    }
}

/// Commit Graph 行签名状态映射（oid hex → 本地 `%G?` 状态）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RowSignatureMap {
    pub statuses: HashMap<String, SigningStatus>,
    pub signers: HashMap<String, String>,
    pub error: Option<String>,
}

impl RowSignatureMap {
    pub fn status_for_oid(&self, oid: &str) -> Option<SigningStatus> {
        self.statuses.get(&oid.to_ascii_lowercase()).copied()
    }

    pub fn signer_for_oid(&self, oid: &str) -> Option<&str> {
        self.signers
            .get(&oid.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// 批量读取已加载提交窗口的本地签名状态（单次 `git log --format=%H%x1f%G?…`，
/// 用 `crates/signing::parse_git_log_signature` 解析；后台线程调用）。
pub fn load_row_signatures(repo: &Path, max_count: usize) -> Result<RowSignatureMap, String> {
    if max_count == 0 {
        return Ok(RowSignatureMap::default());
    }
    let max_count = max_count.min(10_000);
    let count_arg = max_count.to_string();
    let format_arg = "--format=%H%x1f%G?%x1f%GS%x1f%GK%x1f%GF";
    let token = task_scheduler::CancelToken::new();
    let (bytes, truncated) = run_git_bounded(
        repo,
        &[
            "log",
            "--no-show-signature",
            "-n",
            &count_arg,
            format_arg,
            "HEAD",
        ],
        &token,
        Duration::from_secs(8),
        4 * 1024 * 1024,
    )
    .map_err(|err| err.to_string())?;
    if truncated {
        return Err("git log 签名状态输出被截断".to_string());
    }
    let text = String::from_utf8_lossy(&bytes);
    Ok(parse_row_signatures_output(&text))
}

/// 解析 [`load_row_signatures`] 使用的 `git log` 输出（纯函数，便于测试）。
pub fn parse_row_signatures_output(output: &str) -> RowSignatureMap {
    let mut map = RowSignatureMap::default();
    for line in output.lines() {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\x1f').collect();
        if fields.len() < 2 {
            continue;
        }
        let oid = fields[0].trim().to_ascii_lowercase();
        if oid.is_empty() {
            continue;
        }
        let tail = fields[1..].join("\x1f");
        match signing::parse_git_log_signature(&tail) {
            Ok(info) => {
                map.statuses.insert(oid.clone(), info.status);
                if let Some(signer) = info.signer {
                    map.signers.insert(oid, signer);
                }
            }
            Err(_) => {
                let code = fields[1].trim();
                if !code.is_empty() {
                    map.statuses.insert(oid, signing::parse_git_goodness(code));
                }
            }
        }
    }
    map
}

// ---------------------------------------------------------------------------
// Git config / GitHub 后台操作（同步核心，可单测）
// ---------------------------------------------------------------------------

fn build_git_config(repo: Option<&Path>, overrides: Option<&SigningTestOverrides>) -> GitConfig {
    let mut config = match repo {
        Some(repo) => GitConfig::new(repo),
        None => GitConfig::global(),
    };
    if let Some(global) = overrides.and_then(|o| o.git_config_global.as_ref()) {
        config = config
            .with_env("GIT_CONFIG_GLOBAL", global.to_string_lossy().into_owned())
            .with_env("GIT_CONFIG_NOSYSTEM", "1");
    }
    config
}

/// 同步构建 git config plan 预览（不写盘）。
pub fn preview_signing_plan_blocking(
    form: &SigningForm,
    scope: SigningScopeChoice,
    repo: Option<&Path>,
    overrides: Option<&SigningTestOverrides>,
) -> Result<PlanPreview, String> {
    if scope == SigningScopeChoice::Local && repo.is_none() {
        return Err("未打开仓库：本仓库覆盖（local）需要先打开仓库".to_string());
    }
    let git = build_git_config(repo, overrides);
    let plan = git
        .plan_signing_config(scope.config_scope(), &form.to_config())
        .map_err(|err| err.to_string())?;
    let scope_label = match scope {
        SigningScopeChoice::Global => "全局 git config（--global）".to_string(),
        SigningScopeChoice::Local => format!(
            "仓库级 git config（--local）：{}",
            repo.map(|path| path.display().to_string())
                .unwrap_or_else(|| "<未打开仓库>".to_string())
        ),
    };
    Ok(PlanPreview {
        scope,
        scope_label,
        plan,
        applied: false,
    })
}

/// 同步应用已有 plan（仅 changed=true 的键；调用方必须已展示 plan）。
pub fn apply_signing_plan_blocking(
    preview: &PlanPreview,
    repo: Option<&Path>,
    overrides: Option<&SigningTestOverrides>,
) -> Result<(), String> {
    if preview.scope == SigningScopeChoice::Local && repo.is_none() {
        return Err("未打开仓库：无法应用仓库级 git config plan".to_string());
    }
    let git = build_git_config(repo, overrides);
    git.apply_signing_config_plan(&preview.plan)
        .map_err(|err| err.to_string())
}

/// GitHub 连接来源（测试注入或生产 keychain）。
#[derive(Clone)]
pub enum GitHubConnectionSource {
    Literal(GitHubTestConnection),
    Keyring {
        host: GitHubHost,
        token_store: Arc<dyn TokenStore>,
    },
}

impl GitHubConnectionSource {
    pub fn build_client(&self) -> Result<GitHubClient, String> {
        match self {
            Self::Literal(connection) => {
                GitHubClient::with_token(connection.host.clone(), connection.token.clone())
                    .map_err(|err| format_github_error(&err))
            }
            Self::Keyring { host, token_store } => {
                let token = github::load_host_token(token_store.as_ref(), host)
                    .map_err(|err| format!("读取 OS keychain token 失败：{err}"))?
                    .ok_or_else(|| {
                        format!(
                            "未连接 GitHub 账号（host {}）：请先在 Preferences → Accounts & Profiles 连接；token 只存于 OS keychain",
                            host.name
                        )
                    })?;
                GitHubClient::with_token(host.clone(), token)
                    .map_err(|err| format_github_error(&err))
            }
        }
    }
}

/// 解析 GitHub 连接来源（不从网络 / keychain 读取 token，只准备配置）。
pub fn github_connection_source(
    configured_host: &str,
    overrides: Option<&SigningTestOverrides>,
) -> Result<GitHubConnectionSource, String> {
    if let Some(connection) = overrides.and_then(|o| o.github.clone()) {
        return Ok(GitHubConnectionSource::Literal(connection));
    }
    let host = GitHubHost::parse(configured_host).map_err(|err| err.to_string())?;
    Ok(GitHubConnectionSource::Keyring {
        host,
        token_store: overrides
            .and_then(|o| o.github_token_store.clone())
            .unwrap_or_else(|| Arc::new(github::KeyringTokenStore::new())),
    })
}

/// GitHub 错误文案（token 脱敏由 `github` crate 保证；401 给出重连提示）。
pub fn format_github_error(error: &GitHubError) -> String {
    match error {
        GitHubError::AuthExpired => {
            "GitHub 认证已过期或 token 无效：请到 Preferences → Accounts & Profiles 重新连接"
                .to_string()
        }
        GitHubError::RateLimited { .. } => {
            format!("{error}（稍后重试；Bosk 不会自动重试写操作）")
        }
        other => other.to_string(),
    }
}

/// 从 `gpg --armor --export <key>` 导出 ASCII-armored 公钥（绝不含私钥）。
pub fn export_gpg_public_key(program: &str, key_ref: &str) -> Result<String, String> {
    let key_ref = key_ref.trim();
    if key_ref.is_empty() || key_ref.starts_with('-') {
        return Err("GPG 公钥导出需要合法的 key id / fingerprint".to_string());
    }
    let output = Command::new(program)
        .args(["--armor", "--export", key_ref])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| {
            format!("无法启动 gpg 程序 `{program}` 导出公钥：{err}；请在页面配置 gpg.program")
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("gpg --armor --export {key_ref} 失败：{stderr}"));
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !text.contains("BEGIN PGP PUBLIC KEY BLOCK") {
        return Err(format!(
            "gpg 未返回 ASCII-armored 公钥（key={key_ref}）：请确认密钥存在"
        ));
    }
    Ok(text)
}

/// 读取 SSH `.pub` 公钥行（验证格式；不含私钥）。
pub fn read_ssh_public_key_line(path: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("读取 SSH 公钥 {} 失败：{err}", path.display()))?;
    parse_ssh_public_key(path, &text)
        .map(|key| key.raw_line())
        .map_err(|err| err.to_string())
}

/// 同步读取 GitHub 已上传 GPG / SSH 公钥列表。
pub fn list_github_keys_blocking(
    source: &GitHubConnectionSource,
) -> Result<(Vec<UploadedGpgKey>, Vec<UploadedSshKey>), String> {
    let client = source.build_client()?;
    let gpg = client
        .list_gpg_keys()
        .map_err(|err| format_github_error(&err))?;
    let ssh = client
        .list_ssh_signing_keys()
        .map_err(|err| format_github_error(&err))?;
    Ok((gpg, ssh))
}

/// GPG 上传时 armored 公钥的来源（测试可直接给字面值，生产在后台导出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpgArmoredSource {
    Literal(String),
    Export { program: String, key_ref: String },
}

impl GpgArmoredSource {
    fn resolve(&self) -> Result<String, String> {
        match self {
            Self::Literal(text) => Ok(text.clone()),
            Self::Export { program, key_ref } => export_gpg_public_key(program, key_ref),
        }
    }
}

/// 同步上传 GPG 公钥并刷新已上传列表。
pub fn upload_gpg_key_blocking(
    source: &GitHubConnectionSource,
    armored: &GpgArmoredSource,
    name: Option<&str>,
) -> Result<(UploadedGpgKey, Vec<UploadedGpgKey>, Vec<UploadedSshKey>), String> {
    let client = source.build_client()?;
    let armored_text = armored.resolve()?;
    let created = client
        .create_gpg_key(&armored_text, name)
        .map_err(|err| format_github_error(&err))?;
    let (gpg, ssh) = list_github_keys_blocking(source)?;
    Ok((created, gpg, ssh))
}

/// 同步上传 SSH 签名公钥并刷新已上传列表。
pub fn upload_ssh_key_blocking(
    source: &GitHubConnectionSource,
    key: &str,
    title: Option<&str>,
) -> Result<(UploadedSshKey, Vec<UploadedGpgKey>, Vec<UploadedSshKey>), String> {
    let client = source.build_client()?;
    let created = client
        .create_ssh_signing_key(key, title)
        .map_err(|err| format_github_error(&err))?;
    let (gpg, ssh) = list_github_keys_blocking(source)?;
    Ok((created, gpg, ssh))
}

/// 已上传公钥种类（用于删除确认状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitHubKeyKind {
    Gpg,
    Ssh,
}

impl GitHubKeyKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Gpg => "GPG 公钥",
            Self::Ssh => "SSH 签名公钥",
        }
    }
}

/// 同步删除 GitHub 上已上传公钥并刷新列表。
pub fn delete_github_key_blocking(
    source: &GitHubConnectionSource,
    kind: GitHubKeyKind,
    id: u64,
) -> Result<(Vec<UploadedGpgKey>, Vec<UploadedSshKey>), String> {
    let client = source.build_client()?;
    match kind {
        GitHubKeyKind::Gpg => client
            .delete_gpg_key(id)
            .map_err(|err| format_github_error(&err))?,
        GitHubKeyKind::Ssh => client
            .delete_ssh_signing_key(id)
            .map_err(|err| format_github_error(&err))?,
    }
    list_github_keys_blocking(source)
}

// ---------------------------------------------------------------------------
// UI 全局状态
// ---------------------------------------------------------------------------

/// 待确认删除的 GitHub 公钥（两阶段确认，避免误删）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubKeyDeleteTarget {
    pub kind: GitHubKeyKind,
    pub id: u64,
    pub label: String,
}

/// 运行时 UI 状态（仅进程内；不含 token / 私钥 / passphrase）。
#[derive(Debug, Clone, Default)]
pub struct SigningUiState {
    pub scope: SigningScopeChoice,
    pub gpg_keys: Vec<LocalGpgKey>,
    pub gpg_loading: bool,
    pub gpg_program_effective: Option<String>,
    pub gpg_error: Option<String>,
    pub ssh_keys: Vec<SshPublicKey>,
    pub ssh_loading: bool,
    pub ssh_dir_used: Option<String>,
    pub ssh_keygen_program: Option<String>,
    pub ssh_error: Option<String>,
    pub allowed_email: String,
    pub allowed_status: Option<String>,
    pub allowed_error: Option<String>,
    pub plan: Option<PlanPreview>,
    pub plan_loading: bool,
    pub plan_generation: u64,
    pub plan_error: Option<String>,
    pub plan_notice: Option<String>,
    pub github_gpg_keys: Vec<UploadedGpgKey>,
    pub github_ssh_keys: Vec<UploadedSshKey>,
    pub github_loaded: bool,
    pub github_busy: bool,
    pub github_generation: u64,
    pub github_error: Option<String>,
    pub github_notice: Option<String>,
    pub confirm_delete: Option<GitHubKeyDeleteTarget>,
}

/// 挂到 `App` 上的 Commit Signing 运行时状态（首次使用时懒注册）。
#[derive(Default)]
pub struct SigningUi {
    pub state: Arc<Mutex<SigningUiState>>,
}

impl Global for SigningUi {}

fn signing_state(cx: &mut App) -> Arc<Mutex<SigningUiState>> {
    if !cx.has_global::<SigningUi>() {
        cx.set_global(SigningUi::default());
    }
    cx.global::<SigningUi>().state.clone()
}

fn with_signing_state<R>(cx: &mut App, update: impl FnOnce(&mut SigningUiState) -> R) -> R {
    let state = signing_state(cx);
    let mut guard = state.lock().expect("signing ui state mutex poisoned");
    update(&mut guard)
}

/// 读取 Commit Signing UI 状态快照（测试 / 渲染用）。
pub fn signing_snapshot(cx: &mut App) -> SigningUiState {
    with_signing_state(cx, |state| state.clone())
}

/// 设置 allowed_signers principal 邮箱（默认由 `git.user_email` 初始化）。
pub fn set_allowed_signer_email(cx: &mut App, email: &str) {
    with_signing_state(cx, |state| {
        state.allowed_email = email.trim().to_string();
        state.allowed_status = None;
        state.allowed_error = None;
    });
    cx.refresh_windows();
}

fn ensure_allowed_email(cx: &mut App, fallback: &str) {
    let empty = with_signing_state(cx, |state| state.allowed_email.trim().is_empty());
    if empty && !fallback.trim().is_empty() {
        with_signing_state(cx, |state| {
            state.allowed_email = fallback.trim().to_string();
        });
    }
}

/// 扫描 key 列表（后台线程执行 gpg / ssh-keygen；结果写回 UI 状态）。
pub fn refresh_signing_keys(cx: &mut App, form: SigningForm) {
    let overrides = test_overrides(cx).cloned().unwrap_or_default();
    with_signing_state(cx, |state| {
        state.gpg_loading = true;
        state.ssh_loading = true;
        state.gpg_error = None;
        state.ssh_error = None;
    });
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move { discover_signing_keys(&form, &overrides) })
            .await;
        cx.update(move |cx| {
            with_signing_state(cx, |state| {
                state.gpg_loading = false;
                state.ssh_loading = false;
                state.gpg_keys = result.gpg_keys;
                state.ssh_keys = result.ssh_keys;
                state.gpg_program_effective = result.gpg_program;
                state.gpg_error = result.gpg_error;
                state.ssh_dir_used = result.ssh_dir.map(|path| path.display().to_string());
                state.ssh_keygen_program = result.ssh_keygen_program;
                state.ssh_error = result.ssh_error;
            });
            cx.refresh_windows();
        });
    })
    .detach();
}

/// 预览 git config plan（只读，不写盘）。
pub fn preview_signing_plan(
    cx: &mut App,
    form: SigningForm,
    scope: SigningScopeChoice,
    repo: Option<PathBuf>,
) {
    let overrides = test_overrides(cx).cloned();
    let generation = with_signing_state(cx, |state| {
        state.plan_generation = state.plan_generation.wrapping_add(1);
        state.plan_loading = true;
        state.plan_error = None;
        state.plan_notice = None;
        state.plan = None;
        state.plan_generation
    });
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                preview_signing_plan_blocking(&form, scope, repo.as_deref(), overrides.as_ref())
            })
            .await;
        cx.update(move |cx| {
            with_signing_state(cx, |state| {
                if state.plan_generation != generation {
                    return;
                }
                state.plan_loading = false;
                match result {
                    Ok(preview) => {
                        state.plan = Some(preview);
                        state.plan_error = None;
                    }
                    Err(err) => {
                        state.plan = None;
                        state.plan_error = Some(err);
                    }
                }
            });
            cx.refresh_windows();
        });
    })
    .detach();
}

/// 显式应用当前已展示的 plan（只写 changed=true 的键）。
pub fn apply_signing_plan(cx: &mut App, preview: PlanPreview, repo: Option<PathBuf>) {
    let overrides = test_overrides(cx).cloned();
    let plan_generation = with_signing_state(cx, |state| {
        state.plan_loading = true;
        state.plan_error = None;
        state.plan_notice = None;
        state.plan_generation
    });
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let preview_for_bg = preview.clone();
        let result = cx
            .background_executor()
            .spawn(async move {
                apply_signing_plan_blocking(&preview_for_bg, repo.as_deref(), overrides.as_ref())
            })
            .await;
        cx.update(move |cx| {
            with_signing_state(cx, |state| {
                if state.plan_generation != plan_generation {
                    return;
                }
                state.plan_loading = false;
                match result {
                    Ok(()) => {
                        let changed = preview.changed_count();
                        if let Some(current) = state.plan.as_mut()
                            && current.scope == preview.scope
                        {
                            current.applied = true;
                        }
                        state.plan_notice = Some(format!(
                            "已应用 {} 项 git config 修改（{}）；未经预览的键不会被改动",
                            changed, preview.scope_label
                        ));
                        state.plan_error = None;
                    }
                    Err(err) => {
                        state.plan_error = Some(err);
                    }
                }
            });
            cx.refresh_windows();
        });
    })
    .detach();
}

/// 刷新 GitHub 已上传公钥列表。
pub fn refresh_github_signing_keys(cx: &mut App, configured_host: &str) {
    let source = match github_connection_source(configured_host, test_overrides(cx)) {
        Ok(source) => source,
        Err(err) => {
            with_signing_state(cx, |state| {
                state.github_error = Some(err);
                state.github_notice = None;
            });
            cx.refresh_windows();
            return;
        }
    };
    let generation = with_signing_state(cx, |state| {
        state.github_generation = state.github_generation.wrapping_add(1);
        state.github_busy = true;
        state.github_error = None;
        state.github_notice = Some(
            "正在读取 GitHub 已上传公钥（GET /user/gpg_keys + /user/ssh_signing_keys）…"
                .to_string(),
        );
        state.confirm_delete = None;
        state.github_generation
    });
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move { list_github_keys_blocking(&source) })
            .await;
        cx.update(move |cx| {
            with_signing_state(cx, |state| {
                if state.github_generation != generation {
                    return;
                }
                state.github_busy = false;
                match result {
                    Ok((gpg, ssh)) => {
                        state.github_loaded = true;
                        state.github_notice = Some(format!(
                            "已读取 GitHub 已上传公钥：GPG {} · SSH {}",
                            gpg.len(),
                            ssh.len()
                        ));
                        state.github_gpg_keys = gpg;
                        state.github_ssh_keys = ssh;
                        state.github_error = None;
                    }
                    Err(err) => {
                        state.github_error = Some(err);
                        state.github_notice = None;
                    }
                }
            });
            cx.refresh_windows();
        });
    })
    .detach();
}

/// 上传 GPG 公钥到 GitHub（显式操作；失败清晰展示，不静默重试）。
pub fn upload_gpg_key_to_github(
    cx: &mut App,
    configured_host: &str,
    armored: GpgArmoredSource,
    name: Option<String>,
) {
    let source = match github_connection_source(configured_host, test_overrides(cx)) {
        Ok(source) => source,
        Err(err) => {
            with_signing_state(cx, |state| {
                state.github_error = Some(err);
                state.github_notice = None;
            });
            cx.refresh_windows();
            return;
        }
    };
    let generation = with_signing_state(cx, |state| {
        state.github_generation = state.github_generation.wrapping_add(1);
        state.github_busy = true;
        state.github_error = None;
        state.github_notice = Some("正在上传 GPG 公钥（POST /user/gpg_keys）…".to_string());
        state.confirm_delete = None;
        state.github_generation
    });
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move { upload_gpg_key_blocking(&source, &armored, name.as_deref()) })
            .await;
        cx.update(move |cx| {
            with_signing_state(cx, |state| {
                if state.github_generation != generation {
                    return;
                }
                state.github_busy = false;
                match result {
                    Ok((created, gpg, ssh)) => {
                        state.github_loaded = true;
                        state.github_gpg_keys = gpg;
                        state.github_ssh_keys = ssh;
                        state.github_notice = Some(format!(
                            "已上传 GPG 公钥：id={} · key_id={} · fingerprint={}",
                            created.id, created.key_id, created.fingerprint
                        ));
                        state.github_error = None;
                    }
                    Err(err) => {
                        state.github_error = Some(err);
                        state.github_notice = None;
                    }
                }
            });
            cx.refresh_windows();
        });
    })
    .detach();
}

/// 上传 SSH 签名公钥到 GitHub。
pub fn upload_ssh_key_to_github(
    cx: &mut App,
    configured_host: &str,
    key: String,
    title: Option<String>,
    fingerprint: Option<String>,
) {
    let source = match github_connection_source(configured_host, test_overrides(cx)) {
        Ok(source) => source,
        Err(err) => {
            with_signing_state(cx, |state| {
                state.github_error = Some(err);
                state.github_notice = None;
            });
            cx.refresh_windows();
            return;
        }
    };
    let generation = with_signing_state(cx, |state| {
        state.github_generation = state.github_generation.wrapping_add(1);
        state.github_busy = true;
        state.github_error = None;
        state.github_notice =
            Some("正在上传 SSH 签名公钥（POST /user/ssh_signing_keys）…".to_string());
        state.confirm_delete = None;
        state.github_generation
    });
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move { upload_ssh_key_blocking(&source, &key, title.as_deref()) })
            .await;
        cx.update(move |cx| {
            with_signing_state(cx, |state| {
                if state.github_generation != generation {
                    return;
                }
                state.github_busy = false;
                match result {
                    Ok((created, gpg, ssh)) => {
                        state.github_loaded = true;
                        state.github_gpg_keys = gpg;
                        state.github_ssh_keys = ssh;
                        state.github_notice = Some(format!(
                            "已上传 SSH 签名公钥：id={} · title={}{}",
                            created.id,
                            created.title.as_deref().unwrap_or("（无标题）"),
                            fingerprint
                                .as_deref()
                                .map(|fp| format!(" · fingerprint={fp}"))
                                .unwrap_or_default()
                        ));
                        state.github_error = None;
                    }
                    Err(err) => {
                        state.github_error = Some(err);
                        state.github_notice = None;
                    }
                }
            });
            cx.refresh_windows();
        });
    })
    .detach();
}

/// 第一阶段：请求删除 GitHub 公钥（UI 显示确认按钮）。
pub fn request_delete_github_key(cx: &mut App, kind: GitHubKeyKind, id: u64, label: String) {
    with_signing_state(cx, |state| {
        state.confirm_delete = Some(GitHubKeyDeleteTarget { kind, id, label });
        state.github_error = None;
    });
    cx.refresh_windows();
}

pub fn cancel_delete_github_key(cx: &mut App) {
    with_signing_state(cx, |state| {
        state.confirm_delete = None;
    });
    cx.refresh_windows();
}

/// 第二阶段：确认删除 GitHub 公钥（显式确认后才发 DELETE）。
pub fn confirm_delete_github_key(cx: &mut App, configured_host: &str) {
    let Some(target) = with_signing_state(cx, |state| state.confirm_delete.take()) else {
        return;
    };
    let source = match github_connection_source(configured_host, test_overrides(cx)) {
        Ok(source) => source,
        Err(err) => {
            with_signing_state(cx, |state| {
                state.github_error = Some(err);
                state.github_notice = None;
            });
            cx.refresh_windows();
            return;
        }
    };
    let generation = with_signing_state(cx, |state| {
        state.github_generation = state.github_generation.wrapping_add(1);
        state.github_busy = true;
        state.github_error = None;
        state.github_notice = Some(format!(
            "正在从 GitHub 删除 {}（id={}）…",
            target.kind.label(),
            target.id
        ));
        state.github_generation
    });
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                delete_github_key_blocking(&source, target.kind, target.id)
                    .map(|lists| (lists, target.label.clone()))
            })
            .await;
        cx.update(move |cx| {
            with_signing_state(cx, |state| {
                if state.github_generation != generation {
                    return;
                }
                state.github_busy = false;
                match result {
                    Ok(((gpg, ssh), label)) => {
                        state.github_loaded = true;
                        state.github_gpg_keys = gpg;
                        state.github_ssh_keys = ssh;
                        state.github_notice = Some(format!("已从 GitHub 删除 {label}"));
                        state.github_error = None;
                    }
                    Err(err) => {
                        state.github_error = Some(err);
                        state.github_notice = None;
                    }
                }
            });
            cx.refresh_windows();
        });
    })
    .detach();
}

/// 写入 / 更新 allowed_signers 条目（显式按钮；幂等 upsert）。
pub fn upsert_allowed_signer_action(cx: &mut App, path: PathBuf, email: String, key: SshPublicKey) {
    with_signing_state(cx, |state| {
        state.allowed_status = Some("正在写入 allowed_signers 条目…".to_string());
        state.allowed_error = None;
    });
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move { upsert_allowed_signer(&path, &email, &key) })
            .await;
        cx.update(move |cx| {
            with_signing_state(cx, |state| match result {
                Ok(update) => {
                    state.allowed_status = Some(format!(
                        "{}：{}（共 {} 条签名者）",
                        if update.changed {
                            "已更新 allowed_signers"
                        } else {
                            "allowed_signers 已是最新（未改动）"
                        },
                        update.path.display(),
                        update.entry_count
                    ));
                    state.allowed_error = None;
                }
                Err(err) => {
                    state.allowed_error = Some(err.to_string());
                    state.allowed_status = None;
                }
            });
            cx.refresh_windows();
        });
    })
    .detach();
}

/// 移除 allowed_signers 中某邮箱条目。
pub fn remove_allowed_signer_action(cx: &mut App, path: PathBuf, email: String) {
    with_signing_state(cx, |state| {
        state.allowed_status = Some("正在移除 allowed_signers 条目…".to_string());
        state.allowed_error = None;
    });
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let path_for_bg = path.clone();
        let email_for_bg = email.clone();
        let result = cx
            .background_executor()
            .spawn(async move { remove_allowed_signer(&path_for_bg, &email_for_bg) })
            .await;
        cx.update(move |cx| {
            with_signing_state(cx, |state| match result {
                Ok(true) => {
                    state.allowed_status = Some(format!(
                        "已从 {} 移除 {} 的 allowed_signers 条目",
                        path.display(),
                        email
                    ));
                    state.allowed_error = None;
                }
                Ok(false) => {
                    state.allowed_status = Some(format!(
                        "{} 中没有 {} 的条目（未改动）",
                        path.display(),
                        email
                    ));
                    state.allowed_error = None;
                }
                Err(err) => {
                    state.allowed_error = Some(err.to_string());
                    state.allowed_status = None;
                }
            });
            cx.refresh_windows();
        });
    })
    .detach();
}

// ---------------------------------------------------------------------------
// 设置读写（scope 感知：global = 用户层；local = 仓库级覆盖层）
// ---------------------------------------------------------------------------

fn settings_store(cx: &App) -> &SettingsStore {
    &cx.global::<SettingsGlobal>().store
}

fn global_scope_value(cx: &App, key: &'static str) -> Value {
    let store = settings_store(cx);
    store
        .user_value(key)
        .cloned()
        .or_else(|| default_value_for_key(key))
        .unwrap_or(Value::Null)
}

fn scope_value(cx: &App, scope: SigningScopeChoice, key: &'static str) -> Value {
    if scope == SigningScopeChoice::Local
        && let Some(value) = settings_store(cx).repo_value(key)
    {
        return value.clone();
    }
    global_scope_value(cx, key)
}

fn scope_str(cx: &App, scope: SigningScopeChoice, key: &'static str) -> String {
    scope_value(cx, scope, key)
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn scope_bool(cx: &App, scope: SigningScopeChoice, key: &'static str) -> bool {
    scope_value(cx, scope, key).as_bool().unwrap_or(false)
}

fn invalidate_plan(cx: &mut App) {
    with_signing_state(cx, |state| {
        state.plan = None;
        state.plan_error = None;
        state.plan_notice = None;
    });
}

fn save_scope_setting(cx: &mut App, scope: SigningScopeChoice, key: &'static str, value: Value) {
    let result = match scope {
        SigningScopeChoice::Global => cx.global_mut::<SettingsGlobal>().store.set_user(key, value),
        SigningScopeChoice::Local => cx.global_mut::<SettingsGlobal>().store.set_repo(key, value),
    };
    match result {
        Ok(()) => {
            invalidate_plan(cx);
        }
        Err(err) => {
            with_signing_state(cx, |state| {
                state.plan = None;
                state.plan_notice = None;
                state.plan_error = Some(format!("保存设置 {key} 失败：{err}"));
            });
        }
    }
    cx.refresh_windows();
}

fn remove_scope_override(cx: &mut App, key: &'static str) {
    let result = cx.global_mut::<SettingsGlobal>().store.remove_repo(key);
    match result {
        Ok(_) => {
            invalidate_plan(cx);
        }
        Err(err) => {
            with_signing_state(cx, |state| {
                state.plan_error = Some(format!("移除仓库级覆盖 {key} 失败：{err}"));
            });
        }
    }
    cx.refresh_windows();
}

/// 当前 scope 下的完整表单（从 Bosk 设置层解析）。
pub fn form_from_settings(cx: &App, scope: SigningScopeChoice) -> SigningForm {
    let format_raw = scope_str(cx, scope, keys::SIGNING_FORMAT);
    let format = match format_raw.trim().to_ascii_lowercase().as_str() {
        "openpgp" | "gpg" => SigningFormat::OpenPgp,
        "ssh" => SigningFormat::Ssh,
        _ => SigningFormat::Off,
    };
    SigningForm {
        format,
        signing_key: scope_str(cx, scope, keys::SIGNING_KEY),
        gpg_program: scope_str(cx, scope, keys::SIGNING_GPG_PROGRAM),
        ssh_program: scope_str(cx, scope, keys::SIGNING_SSH_PROGRAM),
        allowed_signers_file: scope_str(cx, scope, keys::SIGNING_ALLOWED_SIGNERS_FILE),
        sign_commits: scope_bool(cx, scope, keys::SIGNING_SIGN_COMMITS),
        sign_tags: scope_bool(cx, scope, keys::SIGNING_SIGN_TAGS),
    }
}

/// 默认 allowed_signers 文件路径（`~/.ssh/allowed_signers`）。
fn default_allowed_signers_path() -> String {
    home_dir()
        .map(|home| home.join(".ssh").join("allowed_signers"))
        .unwrap_or_else(|| PathBuf::from("allowed_signers"))
        .display()
        .to_string()
}

fn current_repo_path(cx: &App) -> Option<PathBuf> {
    settings_store(cx).repo_path().map(Path::to_path_buf)
}

// ---------------------------------------------------------------------------
// GPUI 页面渲染（Preferences → Commit Signing）
// ---------------------------------------------------------------------------

fn badge_like(cx: &App, label: &str, color: u32) -> AnyElement {
    let _ = cx;
    div()
        .px_1()
        .rounded_sm()
        .bg(rgb(color).opacity(0.18))
        .text_color(rgb(color))
        .text_size(px(10.0))
        .child(SharedString::from(label.to_string()))
        .into_any_element()
}

fn choice_chip(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    enabled: bool,
    cx: &mut App,
    on_click: impl Fn(&mut App) + 'static,
) -> AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let background = cx.theme().background;
    let label: SharedString = label.into();
    let mut chip = div()
        .id(gpui_kit::ElementId::Name(id.into()))
        .test_support()
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(if active { rgb(0x4c8bf5).into() } else { border })
        .bg(if active {
            rgb(0x24304a).into()
        } else {
            background
        })
        .text_size(px(11.0))
        .text_color(if enabled {
            if active { rgb(0xdde6f0).into() } else { muted }
        } else {
            muted
        })
        .child(label);
    if enabled {
        chip =
            chip.hover(|el| el.bg(rgb(0x1f2937)))
                .on_click(move |_event, _window, cx: &mut App| {
                    on_click(cx);
                });
    }
    chip.into_any_element()
}

fn action_button(
    id: impl Into<SharedString>,
    label: &'static str,
    enabled: bool,
    cx: &mut App,
    on_click: impl Fn(&mut App) + 'static,
) -> AnyElement {
    let _ = cx;
    let id: SharedString = id.into();
    Button::new(id)
        .label(label)
        .small()
        .outline()
        .disabled(!enabled)
        .on_click(move |_, _, cx: &mut App| {
            on_click(cx);
        })
        .into_any_element()
}

struct ScopedInputState {
    input: Entity<InputState>,
    _subscription: Subscription,
}

/// scope 感知文本项（global 写用户层；local 写仓库层；显示「本仓库覆盖 /
/// 跟随全局」徽章，local 可恢复继承）。
fn scope_string_item(
    key: &'static str,
    title: &'static str,
    description: &'static str,
    placeholder: &'static str,
) -> SettingItem {
    SettingItem::render(move |_options, window, cx| {
        let scope = with_signing_state(cx, |state| state.scope);
        let store = settings_store(cx);
        let overridden = store.is_repo_overridden(key);
        let muted = cx.theme().muted_foreground;
        let value = scope_str(cx, scope, key);
        let state_key = SharedString::from(format!("signing-input-{key}-{}", scope.as_str()));
        let input_state = window.use_keyed_state(state_key, cx, {
            let value = value.clone();
            move |window, cx| {
                let input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .default_value(value)
                        .placeholder(placeholder)
                });
                let _subscription = cx.subscribe(&input, {
                    move |field: &mut ScopedInputState, _input, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            let value = field.input.read(cx).value().to_string();
                            save_scope_setting(cx, scope, key, json!(value));
                        }
                    }
                });
                ScopedInputState {
                    input,
                    _subscription,
                }
            }
        });
        input_state.update(cx, |field, cx| {
            if field.input.read(cx).value() != value {
                field.input.update(cx, |input, cx| {
                    input.set_value(SharedString::from(value.clone()), window, cx);
                });
            }
        });
        let mut badge = if scope == SigningScopeChoice::Local {
            if overridden {
                Some(badge_like(cx, "本仓库覆盖", 0x9ecbff))
            } else {
                Some(badge_like(cx, "跟随全局", 0x8b949e))
            }
        } else {
            None
        };
        let _ = &mut badge;
        let control = Input::new(&input_state.read(cx).input)
            .w(px(320.0))
            .into_any_element();
        let mut row = v_flex().gap_1().w_full().child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().text_sm().child(SharedString::from(title)))
                .when_some(badge.take(), |el, badge| el.child(badge)),
        );
        row = row.child(
            div()
                .text_sm()
                .text_color(muted)
                .child(SharedString::from(description)),
        );
        let mut controls = h_flex().gap_2().items_center().child(control);
        if scope == SigningScopeChoice::Local && overridden {
            controls = controls.child(
                Button::new(SharedString::from(format!("signing-inherit-{key}")))
                    .label("恢复继承")
                    .ghost()
                    .small()
                    .on_click(move |_, _, cx: &mut App| remove_scope_override(cx, key)),
            );
        }
        row = row.child(controls);
        row.into_any_element()
    })
    .id(SharedString::from(format!("signing-item-{key}")))
    .keywords([title, description])
    .on_reset(
        move |cx| {
            let store = settings_store(cx);
            store.is_repo_overridden(key) || store.user_value(key).is_some()
        },
        move |_, cx| {
            let _ = cx.global_mut::<SettingsGlobal>().store.remove_user(key);
            remove_scope_override(cx, key);
        },
    )
}

fn scope_bool_item(
    key: &'static str,
    title: &'static str,
    description: &'static str,
) -> SettingItem {
    SettingItem::render(move |_options, _window, cx| {
        let scope = with_signing_state(cx, |state| state.scope);
        let muted = cx.theme().muted_foreground;
        let checked = scope_bool(cx, scope, key);
        let overridden = settings_store(cx).is_repo_overridden(key);
        let mut header = h_flex()
            .gap_2()
            .items_center()
            .child(div().text_sm().child(SharedString::from(title)));
        if scope == SigningScopeChoice::Local {
            header = header.child(if overridden {
                badge_like(cx, "本仓库覆盖", 0x9ecbff)
            } else {
                badge_like(cx, "跟随全局", 0x8b949e)
            });
        }
        let mut controls = h_flex().gap_2().items_center().child(
            Switch::new(SharedString::from(format!("signing-switch-{key}")))
                .checked(checked)
                .on_click(move |checked: &bool, _, cx: &mut App| {
                    save_scope_setting(cx, scope, key, json!(checked));
                }),
        );
        if scope == SigningScopeChoice::Local && overridden {
            controls = controls.child(
                Button::new(SharedString::from(format!("signing-inherit-{key}")))
                    .label("恢复继承")
                    .ghost()
                    .small()
                    .on_click(move |_, _, cx: &mut App| remove_scope_override(cx, key)),
            );
        }
        v_flex()
            .gap_1()
            .w_full()
            .child(header)
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(SharedString::from(description)),
            )
            .child(controls)
            .into_any_element()
    })
    .id(SharedString::from(format!("signing-bool-{key}")))
    .keywords([title, description])
    .on_reset(
        move |cx| {
            let store = settings_store(cx);
            store.is_repo_overridden(key) || store.user_value(key).is_some()
        },
        move |_, cx| {
            let _ = cx.global_mut::<SettingsGlobal>().store.remove_user(key);
            remove_scope_override(cx, key);
        },
    )
}

fn signing_scope_item() -> SettingItem {
    SettingItem::render(|_options, _window, cx| {
        let scope = with_signing_state(cx, |state| state.scope);
        let muted = cx.theme().muted_foreground;
        let repo_line = match current_repo_path(cx) {
            Some(path) => format!("当前仓库：{}", path.display()),
            None => "当前仓库：未打开仓库（local 覆盖暂不可写）".to_string(),
        };
        let mut chips = h_flex().gap_2().items_center();
        for choice in SigningScopeChoice::ALL {
            let next = choice;
            chips = chips.child(choice_chip(
                match choice {
                    SigningScopeChoice::Global => "signing-scope-global",
                    SigningScopeChoice::Local => "signing-scope-local",
                },
                choice.label(),
                scope == choice,
                true,
                cx,
                move |cx| {
                    with_signing_state(cx, |state| state.scope = next);
                    invalidate_plan(cx);
                    cx.refresh_windows();
                },
            ));
        }
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child("配置作用域"))
            .child(div().text_sm().text_color(muted).child(
                "全局默认写 git config --global；本仓库覆盖（local）写 \
                         git config --local，优先生效且只影响当前仓库。",
            ))
            .child(chips)
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(SharedString::from(repo_line)),
            )
            .into_any_element()
    })
    .id("signing-scope")
    .keywords(["scope", "global", "local", "仓库级覆盖", "作用域"])
}

fn signing_format_item() -> SettingItem {
    SettingItem::render(|_options, _window, cx| {
        let scope = with_signing_state(cx, |state| state.scope);
        let muted = cx.theme().muted_foreground;
        let form = form_from_settings(cx, scope);
        let mut chips = h_flex().gap_2().items_center();
        for (id, format, label) in [
            ("signing-format-off", SigningFormat::Off, "off（不启用）"),
            (
                "signing-format-openpgp",
                SigningFormat::OpenPgp,
                "openpgp（GPG）",
            ),
            ("signing-format-ssh", SigningFormat::Ssh, "ssh"),
        ] {
            chips = chips.child(choice_chip(
                id,
                label,
                form.format == format,
                true,
                cx,
                move |cx| {
                    let scope = with_signing_state(cx, |state| state.scope);
                    save_scope_setting(cx, scope, keys::SIGNING_FORMAT, json!(format.as_str()));
                },
            ));
        }
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child("签名格式（gpg.format）"))
            .child(div().text_sm().text_color(muted).child(
                "off 时不修改任何 git config；openpgp / ssh 需选择对应 key。\
                         S/MIME（x509）不在本期支持范围。",
            ))
            .child(chips)
            .into_any_element()
    })
    .id("signing-format")
    .keywords(["format", "gpg.format", "openpgp", "ssh", "off", "签名格式"])
}

fn signing_gpg_item() -> SettingItem {
    SettingItem::render(|_options, _window, cx| {
        let scope = with_signing_state(cx, |state| state.scope);
        let snapshot = with_signing_state(cx, |state| state.clone());
        let resolved = form_from_settings(cx, scope);
        let muted = cx.theme().muted_foreground;
        let selected_key = resolve_gpg_selection(&resolved, &snapshot.gpg_keys);
        let selected_line = match &selected_key {
            Some(key) => format!(
                "当前选择：{} · {} · fingerprint {}",
                key.key_id, key.uid, key.fingerprint
            ),
            None => {
                if resolved.signing_key.trim().is_empty() {
                    "当前选择：未选择 GPG key".to_string()
                } else {
                    format!(
                        "当前 user.signingkey：{}（尚未扫描 / 未匹配到 secret key）",
                        resolved.signing_key
                    )
                }
            }
        };
        let mut column = v_flex()
            .gap_2()
            .w_full()
            .child(div().text_sm().child("GPG secret keys（签名 key 下拉）"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(
                        "解析 `gpg --list-secret-keys --keyid-format=long --with-colons`；\
                         选择后写入 user.signingkey。只读取 key 标识，不读取/保存私钥或 passphrase。",
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(action_button(
                        "signing-gpg-scan",
                        "扫描 GPG keys",
                        !snapshot.gpg_loading,
                        cx,
                        move |cx| {
                            let scope = with_signing_state(cx, |state| state.scope);
                            let form = form_from_settings(cx, scope);
                            refresh_signing_keys(cx, form);
                        },
                    ))
                    .child(div().text_sm().text_color(muted).child(SharedString::from(
                        match &snapshot.gpg_program_effective {
                            Some(program) => format!("gpg.program：{program}"),
                            None => format!(
                                "gpg.program：{}（自动探测）",
                                effective_gpg_program(&resolved)
                            ),
                        },
                    ))),
            )
            .child(
                div()
                    .text_sm()
                    .child(SharedString::from(selected_line)),
            );
        if let Some(error) = &snapshot.gpg_error {
            column = column.child(
                div()
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .child(SharedString::from(format!("GPG key 扫描失败：{error}"))),
            );
        }
        if snapshot.gpg_keys.is_empty() {
            column = column.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("尚无 secret key 列表：点击「扫描 GPG keys」或配置 gpg.program 后重试。"),
            );
        } else {
            let mut list = v_flex().gap_1().w_full();
            for key in &snapshot.gpg_keys {
                let key_id = key.key_id.clone();
                let fingerprint = key.fingerprint.clone();
                let active = resolved.signing_key.eq_ignore_ascii_case(&fingerprint)
                    || resolved.signing_key.eq_ignore_ascii_case(&key_id);
                let mut label = format!("{} · {}", key.key_id, key.uid);
                if key.expired {
                    label.push_str(" · 已过期");
                } else if let Some(expires) = key.expires {
                    label.push_str(&format!(" · 到期 {expires}"));
                }
                list = list.child(choice_chip(
                    format!("signing-gpg-key-{}", key.key_id),
                    label,
                    active,
                    true,
                    cx,
                    move |cx| {
                        let scope = with_signing_state(cx, |state| state.scope);
                        let value = if fingerprint.is_empty() {
                            key_id.clone()
                        } else {
                            fingerprint.clone()
                        };
                        save_scope_setting(cx, scope, keys::SIGNING_KEY, json!(value));
                    },
                ));
            }
            column = column.child(list);
        }
        column.into_any_element()
    })
    .id("signing-gpg-keys")
    .keywords(["GPG", "gpg.program", "secret key", "user.signingkey", "签名 key"])
}

fn signing_ssh_item() -> SettingItem {
    SettingItem::render(|_options, window, cx| {
        let scope = with_signing_state(cx, |state| state.scope);
        let snapshot = with_signing_state(cx, |state| state.clone());
        let resolved = form_from_settings(cx, scope);
        let muted = cx.theme().muted_foreground;
        let selected_key = resolve_ssh_selection(&resolved, &snapshot.ssh_keys);
        let selected_line = match &selected_key {
            Some(key) => format!(
                "当前选择：{} · {} · fingerprint {}",
                key.path.display(),
                key.key_type,
                key.fingerprint.as_deref().unwrap_or("（未知）")
            ),
            None => {
                if resolved.signing_key.trim().is_empty() {
                    "当前选择：未选择 SSH 公钥".to_string()
                } else {
                    format!(
                        "当前 user.signingkey：{}（尚未扫描 / 未匹配到 .pub）",
                        resolved.signing_key
                    )
                }
            }
        };
        let mut column =
            v_flex()
                .gap_2()
                .w_full()
                .child(div().text_sm().child("SSH 公钥（~/.ssh/*.pub）"))
                .child(div().text_sm().text_color(muted).child(
                    "列出 ~/.ssh/*.pub 并用 `ssh-keygen -lf` 读取指纹；选择后写入 \
                         user.signingkey（需 Git ≥ 2.34 与 OpenSSH ≥ 8.1）。",
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(action_button(
                            "signing-ssh-scan",
                            "扫描 ~/.ssh/*.pub",
                            !snapshot.ssh_loading,
                            cx,
                            move |cx| {
                                let scope = with_signing_state(cx, |state| state.scope);
                                let form = form_from_settings(cx, scope);
                                refresh_signing_keys(cx, form);
                            },
                        ))
                        .child(div().text_sm().text_color(muted).child(SharedString::from(
                            format!(
                                    "目录：{}",
                                    snapshot
                                        .ssh_dir_used
                                        .clone()
                                        .or_else(|| effective_ssh_dir(test_overrides(cx))
                                            .map(|p| p.display().to_string()))
                                        .unwrap_or_else(|| "（未知）".to_string())
                                ),
                        )))
                        .child(div().text_sm().text_color(muted).child(SharedString::from(
                            format!(
                                "ssh 程序：{}",
                                snapshot.ssh_keygen_program.clone().unwrap_or_else(|| {
                                    effective_ssh_program(&resolved, test_overrides(cx))
                                })
                            ),
                        ))),
                )
                .child(div().text_sm().child(SharedString::from(selected_line)));
        if let Some(error) = &snapshot.ssh_error {
            column = column.child(
                div()
                    .text_sm()
                    .text_color(rgb(0xe5b445))
                    .child(SharedString::from(format!("SSH key 扫描提示：{error}"))),
            );
        }
        if snapshot.ssh_keys.is_empty() {
            column = column.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("尚无 SSH 公钥列表：点击「扫描 ~/.ssh/*.pub」。"),
            );
        } else {
            let mut list = v_flex().gap_1().w_full();
            let form_key_for_id = resolved.signing_key.clone();
            for (ix, key) in snapshot.ssh_keys.iter().enumerate() {
                let path = key.path.clone();
                let path_text = path.display().to_string();
                let active = paths_equivalent(&path, Path::new(form_key_for_id.trim()));
                let label = format!(
                    "{} · {} · {}",
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path_text.clone()),
                    key.key_type,
                    key.fingerprint.as_deref().unwrap_or("（无指纹）")
                );
                list = list.child(choice_chip(
                    format!("signing-ssh-key-{ix}"),
                    label,
                    active,
                    true,
                    cx,
                    move |cx| {
                        let scope = with_signing_state(cx, |state| state.scope);
                        save_scope_setting(cx, scope, keys::SIGNING_KEY, json!(path_text.clone()));
                    },
                ));
            }
            column = column.child(list);
        }
        // allowed_signers 维护区（同页，作为一个 item 渲染；设置项结构保持简单）。
        let _ = window;
        column.into_any_element()
    })
    .id("signing-ssh-keys")
    .keywords(["SSH", "ssh-keygen", "公钥", "allowed_signers", "~/.ssh"])
}

fn signing_allowed_signers_item() -> SettingItem {
    SettingItem::render(|_options, window, cx| {
        let scope = with_signing_state(cx, |state| state.scope);
        let snapshot = with_signing_state(cx, |state| state.clone());
        let fallback_email = {
            let store = settings_store(cx);
            store
                .repo_value(keys::GIT_USER_EMAIL)
                .and_then(|v| v.as_str().map(str::to_string))
                .or_else(|| {
                    store
                        .user_value(keys::GIT_USER_EMAIL)
                        .and_then(|v| v.as_str().map(str::to_string))
                })
                .unwrap_or_default()
        };
        ensure_allowed_email(cx, &fallback_email);
        let email = with_signing_state(cx, |state| state.allowed_email.clone());
        let resolved = form_from_settings(cx, scope);
        let muted = cx.theme().muted_foreground;
        let selected_key = resolve_ssh_selection(&resolved, &snapshot.ssh_keys);
        let path_text = if resolved.allowed_signers_file.trim().is_empty() {
            default_allowed_signers_path()
        } else {
            resolved.allowed_signers_file.trim().to_string()
        };
        let preview_line = selected_key
            .as_ref()
            .and_then(|key| allowed_signers_line(&email, key).ok())
            .or_else(|| {
                selected_key.as_ref().and_then(|key| {
                    if email.trim().is_empty() {
                        Some(format!("（先填写邮箱）namespaces=\"git\" {}", key.allowed_signers_pubkey()))
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_else(|| "（先选择 SSH 公钥并填写邮箱以生成条目预览）".to_string());
        let email_state = window.use_keyed_state("signing-allowed-email-input", cx, {
            let email = email.clone();
            move |window, cx| {
                let input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .default_value(email)
                        .placeholder("allowed_signers principal 邮箱（默认取 git user.email）")
                });
                let _subscription = cx.subscribe(&input, {
                    move |field: &mut ScopedInputState, _input, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            let value = field.input.read(cx).value().to_string();
                            set_allowed_signer_email(cx, &value);
                        }
                    }
                });
                ScopedInputState {
                    input,
                    _subscription,
                }
            }
        });
        email_state.update(cx, |field, cx| {
            if field.input.read(cx).value() != email {
                field.input.update(cx, |input, cx| {
                    input.set_value(SharedString::from(email.clone()), window, cx);
                });
            }
        });
        let file_for_upsert = PathBuf::from(path_text.clone());
        let email_for_upsert = email.clone();
        let key_for_upsert = selected_key.clone();
        let has_email = !email.trim().is_empty();
        let status = snapshot.allowed_status.clone();
        let error = snapshot.allowed_error.clone();
        let mut column = v_flex()
            .gap_2()
            .w_full()
            .child(div().text_sm().child("allowed_signers 文件与条目"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(
                        "格式：`<email> namespaces=\"git\" <pubkey>`；\
                         幂等更新同一邮箱条目，不破坏其它行 / 注释。用于 SSH 签名本地验证 Good。",
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .child(SharedString::from(format!("文件：{path_text}"))),
                    )
                    .child(Input::new(&email_state.read(cx).input).w(px(280.0))),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(
                        "提示：可在上方 SSH / GPG 区修改 signing.allowed_signers_file（\u{201c}gpg.ssh.allowedSignersFile\u{201d}）；\
                         留空时默认使用 ~/.ssh/allowed_signers。",
                    ),
            )
            .child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "signing-allowed-preview",
                    )))
                    .test_support()
                    .text_sm()
                    .aria_label(preview_line.clone())
                    .child(SharedString::from(format!("条目预览：{preview_line}"))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(action_button(
                        "signing-allowed-upsert",
                        "写入 / 更新 allowed_signers 条目",
                        key_for_upsert.is_some() && has_email,
                        cx,
                        move |cx| {
                            if let Some(key) = key_for_upsert.clone()
                                && !email_for_upsert.trim().is_empty()
                            {
                                upsert_allowed_signer_action(
                                    cx,
                                    file_for_upsert.clone(),
                                    email_for_upsert.clone(),
                                    key,
                                );
                            }
                        },
                    ))
                    .child(action_button(
                        "signing-allowed-remove",
                        "移除该邮箱条目",
                        !email.trim().is_empty(),
                        cx,
                        {
                            let file = PathBuf::from(path_text.clone());
                            let email = email.clone();
                            move |cx| {
                                if !email.trim().is_empty() {
                                    remove_allowed_signer_action(cx, file.clone(), email.clone());
                                }
                            }
                        },
                    )),
            );
        if let Some(status) = status
            && !status.trim().is_empty()
        {
            column = column.child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "signing-allowed-status",
                    )))
                    .test_support()
                    .text_sm()
                    .text_color(muted)
                    .aria_label(status.clone())
                    .child(SharedString::from(status)),
            );
        }
        if let Some(error) = error
            && !error.trim().is_empty()
        {
            column = column.child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "signing-allowed-error",
                    )))
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .aria_label(error.clone())
                    .child(SharedString::from(error)),
            );
        }
        column.into_any_element()
    })
    .id("signing-allowed-signers")
    .keywords(["allowed_signers", "SSH", "gpg.ssh.allowedSignersFile", "签名者"])
}

fn signing_plan_item() -> SettingItem {
    SettingItem::render(|_options, _window, cx| {
        let scope = with_signing_state(cx, |state| state.scope);
        let snapshot = with_signing_state(cx, |state| state.clone());
        let muted = cx.theme().muted_foreground;
        let can_apply = snapshot
            .plan
            .as_ref()
            .is_some_and(|plan| !plan.applied && !plan.is_unchanged() && !snapshot.plan_loading);
        let scope_label = match scope {
            SigningScopeChoice::Global => "全局（--global）".to_string(),
            SigningScopeChoice::Local => "本仓库（--local）".to_string(),
        };
        let mut column = v_flex()
            .gap_2()
            .w_full()
            .child(div().text_sm().child("git config plan（写前预览与显式确认）"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(SharedString::from(format!(
                        "目标作用域：{scope_label}。点击「预览 plan」只会读取当前 git config 并列出将修改的键值；\
                         只有点击「应用 plan」才会真正写入。绝不静默修改用户 git config。"
                    ))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(action_button(
                        "signing-plan-preview",
                        "预览 git config plan",
                        !snapshot.plan_loading,
                        cx,
                        move |cx| {
                            let scope = with_signing_state(cx, |state| state.scope);
                            let form = form_from_settings(cx, scope);
                            let repo = current_repo_path(cx);
                            preview_signing_plan(cx, form, scope, repo);
                        },
                    ))
                    .child(action_button(
                        "signing-plan-apply",
                        "应用 plan（写入 git config）",
                        can_apply,
                        cx,
                        move |cx| {
                            let preview = with_signing_state(cx, |state| state.plan.clone());
                            if let Some(preview) = preview
                                && !preview.applied
                            {
                                let repo = current_repo_path(cx);
                                apply_signing_plan(cx, preview, repo);
                            }
                        },
                    )),
            );
        if let Some(plan) = &snapshot.plan {
            let mut plan_box = v_flex()
                .id(gpui_kit::ElementId::Name(SharedString::from(
                    "signing-plan-summary",
                )))
                .test_support()
                .gap_1()
                .w_full()
                .p_1()
                .rounded_sm()
                .border_1()
                .border_color(cx.theme().border)
                .aria_label(plan.summary())
                .child(
                    div()
                        .text_size(px(11.0))
                        .child(SharedString::from(plan.summary())),
                );
            for row in plan.rows() {
                let text = row.description();
                let row_id = format!("signing-plan-row-{}", row.key);
                plan_box = plan_box.child(
                    div()
                        .id(gpui_kit::ElementId::Name(SharedString::from(row_id)))
                        .test_support()
                        .text_size(px(11.0))
                        .text_color(if row.changed {
                            rgb(0x9ecbff).into()
                        } else {
                            muted
                        })
                        .aria_label(text.clone())
                        .child(SharedString::from(text)),
                );
            }
            column = column.child(plan_box);
        } else if snapshot.plan_loading {
            column = column.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("正在生成 plan 预览…"),
            );
        } else {
            column = column.child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "signing-plan-empty",
                    )))
                    .test_support()
                    .text_sm()
                    .text_color(muted)
                    .child("尚未生成 plan。配置表单不会自动写入 git config。"),
            );
        }
        if let Some(notice) = &snapshot.plan_notice {
            column = column.child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "signing-plan-notice",
                    )))
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0x2fbf71))
                    .aria_label(notice.clone())
                    .child(SharedString::from(notice.clone())),
            );
        }
        if let Some(error) = &snapshot.plan_error {
            column = column.child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "signing-plan-error",
                    )))
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .aria_label(error.clone())
                    .child(SharedString::from(error.clone())),
            );
        }
        column.into_any_element()
    })
    .id("signing-plan")
    .keywords(["plan", "apply", "git config", "预览", "应用", "确认"])
}

fn signing_github_item() -> SettingItem {
    SettingItem::render(|_options, _window, cx| {
        let scope = with_signing_state(cx, |state| state.scope);
        let snapshot = with_signing_state(cx, |state| state.clone());
        let resolved = form_from_settings(cx, scope);
        let muted = cx.theme().muted_foreground;
        let login = {
            let store = settings_store(cx);
            store
                .user_value(keys::GITHUB_LOGIN)
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default()
        };
        let connected_line = if login.trim().is_empty() {
            "未连接 GitHub 账号：请先在 Preferences → Accounts & Profiles 连接（token 只存于 OS keychain）".to_string()
        } else {
            format!("已连接 GitHub 账号：{login}（token 只存于 OS keychain；上传/删除需 write:gpg_key / write:ssh_signing_key scope）")
        };
        let gpg_selected = resolve_gpg_selection(&resolved, &snapshot.gpg_keys);
        let gpg_fingerprint = selected_gpg_fingerprint(&resolved, &snapshot.gpg_keys);
        let gpg_match = matching_uploaded_gpg(
            &resolved,
            &snapshot.gpg_keys,
            &snapshot.github_gpg_keys,
        );
        let ssh_selected = resolve_ssh_selection(&resolved, &snapshot.ssh_keys);
        let ssh_match = matching_uploaded_ssh(
            &resolved,
            &snapshot.ssh_keys,
            &snapshot.github_ssh_keys,
        );
        let gpg_fp_line = match (&gpg_selected, &gpg_fingerprint) {
            (Some(key), _) => format!("GPG 公钥 fingerprint：{}（key_id {}）", key.fingerprint, key.key_id),
            (None, Some(fp)) => format!("GPG 公钥 fingerprint：{fp}（尚未扫描 secret key 列表）"),
            _ => "GPG 公钥：尚未配置/选择（需先在上方扫描并选择 GPG key）".to_string(),
        };
        let ssh_fp_line = match &ssh_selected {
            Some(key) => format!(
                "SSH 公钥 fingerprint：{} · {}",
                key.fingerprint.as_deref().unwrap_or("（未知）"),
                key.path.display()
            ),
            None => "SSH 公钥：尚未配置/选择（需先在上方扫描并选择 ~/.ssh/*.pub）".to_string(),
        };
        let gpg_status = if gpg_match.is_some() {
            "已上传".to_string()
        } else if gpg_selected.is_some() || gpg_fingerprint.is_some() {
            "未上传".to_string()
        } else {
            "未选择".to_string()
        };
        let ssh_status = if ssh_match.is_some() {
            "已上传".to_string()
        } else if ssh_selected.is_some() {
            "未上传".to_string()
        } else {
            "未选择".to_string()
        };
        let gpg_armored_source = {
            let overrides = test_overrides(cx);
            if let Some(literal) = overrides.and_then(|o| o.gpg_public_key.clone()) {
                Some(GpgArmoredSource::Literal(literal))
            } else if gpg_selected.is_some() || gpg_fingerprint.is_some() {
                let key_ref = gpg_selected
                    .as_ref()
                    .map(|key| {
                        if !key.fingerprint.is_empty() {
                            key.fingerprint.clone()
                        } else {
                            key.key_id.clone()
                        }
                    })
                    .or_else(|| gpg_fingerprint.clone())
                    .unwrap_or_default();
                Some(GpgArmoredSource::Export {
                    program: effective_gpg_program(&resolved),
                    key_ref,
                })
            } else {
                None
            }
        };
        let gpg_name = gpg_selected.as_ref().map(|key| key.uid.clone());
        let ssh_upload_payload = ssh_selected.as_ref().map(|key| {
            let title = key
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
            (key.raw_line(), title, key.fingerprint.clone())
        });
        let configured_host = {
            let store = settings_store(cx);
            store
                .user_value(keys::GITHUB_HOST)
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "github.com".to_string())
        };
        let mut column = v_flex()
            .gap_2()
            .w_full()
            .child(div().text_sm().child("Upload to GitHub（公钥上传 / 比对 / 删除）"))
            .child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "signing-github-status",
                    )))
                    .test_support()
                    .text_sm()
                    .text_color(muted)
                    .child(SharedString::from(connected_line)),
            )
            .child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "signing-gpg-upload-status",
                    )))
                    .test_support()
                    .text_sm()
                    .aria_label(format!("{gpg_fp_line} · 状态：{gpg_status}"))
                    .child(SharedString::from(format!("{gpg_fp_line} · 状态：{gpg_status}"))),
            )
            .child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "signing-ssh-upload-status",
                    )))
                    .test_support()
                    .text_sm()
                    .aria_label(format!("{ssh_fp_line} · 状态：{ssh_status}"))
                    .child(SharedString::from(format!("{ssh_fp_line} · 状态：{ssh_status}"))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(action_button(
                        "signing-github-refresh",
                        "刷新已上传列表",
                        !snapshot.github_busy,
                        cx,
                        {
                            let host = configured_host.clone();
                            move |cx| refresh_github_signing_keys(cx, &host)
                        },
                    ))
                    .child(action_button(
                        "signing-gpg-upload",
                        "上传 GPG 公钥到 GitHub",
                        !snapshot.github_busy && gpg_armored_source.is_some(),
                        cx,
                        {
                            let host = configured_host.clone();
                            let armored = gpg_armored_source.clone();
                            let name = gpg_name.clone();
                            move |cx| {
                                if let Some(armored) = armored.clone() {
                                    upload_gpg_key_to_github(cx, &host, armored, name.clone());
                                }
                            }
                        },
                    ))
                    .child(action_button(
                        "signing-ssh-upload",
                        "上传 SSH 公钥到 GitHub",
                        !snapshot.github_busy && ssh_upload_payload.is_some(),
                        cx,
                        {
                            let host = configured_host.clone();
                            let payload = ssh_upload_payload.clone();
                            move |cx| {
                                if let Some((key, title, fingerprint)) = payload.clone() {
                                    upload_ssh_key_to_github(
                                        cx,
                                        &host,
                                        key,
                                        title,
                                        fingerprint,
                                    );
                                }
                            }
                        },
                    )),
            );
        if let Some(notice) = &snapshot.github_notice {
            column = column.child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "signing-github-notice",
                    )))
                    .test_support()
                    .text_sm()
                    .text_color(muted)
                    .aria_label(notice.clone())
                    .child(SharedString::from(notice.clone())),
            );
        }
        if let Some(error) = &snapshot.github_error {
            column = column.child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "signing-github-error",
                    )))
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .aria_label(error.clone())
                    .child(SharedString::from(error.clone())),
            );
        }
        if let Some(target) = &snapshot.confirm_delete {
            column = column.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(0xe5b445))
                            .child(SharedString::from(format!(
                                "确认从 GitHub 删除 {}（id={}）？此操作不可撤销。",
                                target.kind.label(),
                                target.id
                            ))),
                    )
                    .child(action_button(
                        "signing-github-confirm-delete",
                        "确认删除",
                        !snapshot.github_busy,
                        cx,
                        {
                            let host = configured_host.clone();
                            move |cx| confirm_delete_github_key(cx, &host)
                        },
                    ))
                    .child(action_button(
                        "signing-github-cancel-delete",
                        "取消",
                        true,
                        cx,
                        cancel_delete_github_key,
                    )),
            );
        }
        // 已上传 GPG / SSH 列表（数量很少，不做虚拟化；每条可显式删除）。
        if !snapshot.github_gpg_keys.is_empty() {
            let mut list = v_flex().gap_1().w_full().child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(format!(
                        "GitHub 已上传 GPG 公钥（{}）",
                        snapshot.github_gpg_keys.len()
                    ))),
            );
            for key in &snapshot.github_gpg_keys {
                let id = key.id;
                let label = format!(
                    "id={} · key_id={} · fingerprint={} · {}",
                    key.id,
                    key.key_id,
                    key.fingerprint,
                    key.name.as_deref().unwrap_or("")
                );
                let delete_id = format!("signing-github-delete-gpg-{id}");
                let match_marker = gpg_match.is_some_and(|m| m.id == key.id);
                list = list.child(
                    h_flex()
                        .id(gpui_kit::ElementId::Name(SharedString::from(format!(
                            "signing-github-gpg-{id}"
                        ))))
                        .test_support()
                        .gap_2()
                        .items_center()
                        .text_size(px(11.0))
                        .aria_label(format!(
                            "{}{}",
                            if match_marker { "★ 当前 key · " } else { "" },
                            label
                        ))
                        .child(div().flex_1().child(SharedString::from(format!(
                            "{}{}",
                            if match_marker { "★ 当前 key · " } else { "" },
                            label
                        ))))
                        .child(action_button(
                            delete_id,
                            "从 GitHub 删除",
                            !snapshot.github_busy,
                            cx,
                            move |cx| {
                                request_delete_github_key(
                                    cx,
                                    GitHubKeyKind::Gpg,
                                    id,
                                    format!("GPG 公钥 id={id}"),
                                );
                            },
                        )),
                );
            }
            column = column.child(list);
        }
        if !snapshot.github_ssh_keys.is_empty() {
            let mut list = v_flex().gap_1().w_full().child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(format!(
                        "GitHub 已上传 SSH 签名公钥（{}）",
                        snapshot.github_ssh_keys.len()
                    ))),
            );
            for key in &snapshot.github_ssh_keys {
                let id = key.id;
                let label = format!(
                    "id={} · title={} · {}",
                    key.id,
                    key.title.as_deref().unwrap_or("（无标题）"),
                    github::ssh_key_blob(&key.key)
                );
                let delete_id = format!("signing-github-delete-ssh-{id}");
                let match_marker = ssh_match.is_some_and(|m| m.id == key.id);
                list = list.child(
                    h_flex()
                        .id(gpui_kit::ElementId::Name(SharedString::from(format!(
                            "signing-github-ssh-{id}"
                        ))))
                        .test_support()
                        .gap_2()
                        .items_center()
                        .text_size(px(11.0))
                        .aria_label(format!(
                            "{}{}",
                            if match_marker { "★ 当前 key · " } else { "" },
                            label
                        ))
                        .child(div().flex_1().child(SharedString::from(format!(
                            "{}{}",
                            if match_marker { "★ 当前 key · " } else { "" },
                            label
                        ))))
                        .child(action_button(
                            delete_id,
                            "从 GitHub 删除",
                            !snapshot.github_busy,
                            cx,
                            move |cx| {
                                request_delete_github_key(
                                    cx,
                                    GitHubKeyKind::Ssh,
                                    id,
                                    format!("SSH 签名公钥 id={id}"),
                                );
                            },
                        )),
                );
            }
            column = column.child(list);
        }
        column.into_any_element()
    })
    .id("signing-github-upload")
    .keywords(["GitHub", "upload", "gpg_keys", "ssh_signing_keys", "公钥上传", "Verified"])
}

fn signing_skills_note_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child("Verified 判定规则（绝不伪造）"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(
                        "本地徽标只显示 git 验证结果（Good / Bad / Unknown / Unsigned）；\
                         GitHub 徽标只显示 commit verification API 返回值：verified=true 才是 Verified，\
                         否则显示 Unverified + 原因诊断（unverified_email / no_user / unknown_key / bad_email 等）。\
                         Verified 需要：签名有效 + 公钥已上传 + 提交邮箱属于账号已验证邮箱。",
                    ),
            )
            .into_any_element()
    })
    .id("signing-verified-rule")
    .keywords(["Verified", "Unverified", "诊断", "安全"])
}

/// Preferences → Commit Signing 页（接 #63 Preferences 结构）。
pub fn signing_page() -> SettingPage {
    SettingPage::new("Commit Signing")
        .description(
            "提交/标签签名（GPG / SSH）与 GitHub Verified 对接（#105）：\
             写 git config 前先预览 plan 并显式确认；只在本地保存配置与公钥，不保存私钥/passphrase/token。",
        )
        .groups([
            SettingGroup::new().title("作用域与默认开关").items([
                signing_scope_item(),
                signing_format_item(),
                scope_bool_item(
                    keys::SIGNING_SIGN_COMMITS,
                    "Sign commits by default（commit.gpgsign）",
                    "默认对每次提交签名；提交面板仍可单次覆盖（默认 / 是 -S / 否 --no-gpg-sign）。",
                ),
                scope_bool_item(
                    keys::SIGNING_SIGN_TAGS,
                    "Sign tags by default（tag.gpgsign）",
                    "默认对 annotated tag 签名（`-s`）；轻量标签不能签名。",
                ),
            ]),
            SettingGroup::new().title("GPG").items([
                scope_string_item(
                    keys::SIGNING_GPG_PROGRAM,
                    "gpg.program 路径",
                    "留空自动探测（PATH / Gpg4win / Git for Windows / Homebrew / Unix 常见路径）。",
                    "例如 C:\\Program Files\\Git\\usr\\bin\\gpg.exe（留空自动探测）",
                ),
                scope_string_item(
                    keys::SIGNING_KEY,
                    "签名 Key（user.signingkey / GPG key id 或 SSH .pub 路径）",
                    "GPG 选择下方扫描出的 secret key 指纹/ key id；SSH 选择 ~/.ssh/*.pub 路径。",
                    "GPG key id / fingerprint 或 SSH 公钥路径",
                ),
                signing_gpg_item(),
            ]),
            SettingGroup::new().title("SSH").items([
                scope_string_item(
                    keys::SIGNING_SSH_PROGRAM,
                    "gpg.ssh.program 路径",
                    "SSH 签名程序（留空自动探测 ssh-keygen）。",
                    "例如 C:\\Windows\\System32\\OpenSSH\\ssh-keygen.exe（留空自动探测）",
                ),
                scope_string_item(
                    keys::SIGNING_ALLOWED_SIGNERS_FILE,
                    "gpg.ssh.allowedSignersFile 路径",
                    "本地 SSH 签名验证所需 allowed_signers 文件；留空默认 ~/.ssh/allowed_signers。",
                    "allowed_signers 文件路径",
                ),
                signing_ssh_item(),
                signing_allowed_signers_item(),
            ]),
            SettingGroup::new().title("Plan / Apply（写前确认）").items([signing_plan_item()]),
            SettingGroup::new()
                .title("GitHub 公钥与 Verified")
                .items([signing_github_item(), signing_skills_note_item()]),
        ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_to_signing_config_trims_and_maps_optional_values() {
        let form = SigningForm {
            format: SigningFormat::Ssh,
            signing_key: "  /home/u/.ssh/id_ed25519.pub  ".to_string(),
            gpg_program: String::new(),
            ssh_program: " ssh-keygen ".to_string(),
            allowed_signers_file: "/home/u/.ssh/allowed_signers".to_string(),
            sign_commits: true,
            sign_tags: false,
        };
        let config = form.to_config();
        assert_eq!(config.format, SigningFormat::Ssh);
        assert_eq!(
            config.signing_key.as_deref(),
            Some("/home/u/.ssh/id_ed25519.pub")
        );
        assert_eq!(config.gpg_program, None);
        assert_eq!(config.ssh_program.as_deref(), Some("ssh-keygen"));
        assert_eq!(
            config.allowed_signers_file,
            Some(PathBuf::from("/home/u/.ssh/allowed_signers"))
        );
        assert!(config.sign_commits);
        assert!(!config.sign_tags);

        let off = SigningForm::default().to_config();
        assert_eq!(off.format, SigningFormat::Off);
    }

    #[test]
    fn local_signature_badge_labels_colors_and_describe() {
        assert_eq!(local_signature_badge_label(SigningStatus::Good), "Good");
        assert_eq!(local_signature_badge_label(SigningStatus::Bad), "Bad");
        assert_eq!(
            local_signature_badge_label(SigningStatus::Unknown),
            "Unknown"
        );
        assert_eq!(
            local_signature_badge_label(SigningStatus::Unsigned),
            "Unsigned"
        );
        assert_eq!(local_signature_badge_color(SigningStatus::Good), 0x2fbf71);
        assert_eq!(local_signature_badge_color(SigningStatus::Bad), 0xef6e5e);

        let info = SignatureInfo {
            status: SigningStatus::Good,
            signer: Some("Alice <alice@example.com>".to_string()),
            key_id: Some("9DC6B398BC89DDC4".to_string()),
            fingerprint: Some("CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4".to_string()),
            hint: None,
            output: String::new(),
        };
        let text = describe_signature_info(&info);
        assert!(text.contains("Good"), "{text}");
        assert!(text.contains("Alice"), "{text}");
        assert!(text.contains("fingerprint=CF7C"), "{text}");
    }

    #[test]
    fn github_verification_never_fabricates_verified_and_diagnoses_reasons() {
        let verified = github::CommitVerification {
            verified: true,
            reason: Some("valid".to_string()),
            verified_at: Some("2027-01-02T03:04:05Z".to_string()),
            signature: Some("sig".to_string()),
            payload: Some("payload".to_string()),
        };
        let state = github_verification_from_api(&verified);
        assert!(state.is_verified());
        assert_eq!(state.badge(), Some(("Verified", 0x2fbf71)));
        assert!(state.detail_text().contains("verified_at=2027-01-02"));

        for (reason, needle) in [
            ("unverified_email", "已验证邮箱"),
            ("no_user", "没有对应的 GitHub 账号"),
            ("unknown_key", "尚未上传"),
            ("bad_email", "UID"),
            ("bad_signature", "签名本身无效"),
            ("expired_key", "过期"),
            ("revoked_key", "撤销"),
            ("future_reason", "future_reason"),
        ] {
            let unverified = github::CommitVerification {
                verified: false,
                reason: Some(reason.to_string()),
                verified_at: None,
                signature: None,
                payload: None,
            };
            let state = github_verification_from_api(&unverified);
            assert!(!state.is_verified(), "{reason} must not be Verified");
            assert_eq!(state.badge(), Some(("Unverified", 0xe5b445)));
            let detail = state.detail_text();
            assert!(detail.contains("Unverified"), "{detail}");
            assert!(detail.contains(reason), "{detail}");
            assert!(detail.contains(needle), "{detail}");
        }

        // 缺失 verification 的默认值（verified=false, reason=None）仍是 Unverified。
        let missing = github::CommitVerification::default();
        let state = github_verification_from_api(&missing);
        assert!(!state.is_verified());
        assert!(!state.badge().unwrap().0.eq("Verified"));
        assert!(state.detail_text().contains("未返回原因"));
    }

    #[test]
    fn upload_matching_by_fingerprint_and_key_blob() {
        let local_gpg = LocalGpgKey {
            key_id: "9DC6B398BC89DDC4".to_string(),
            fingerprint: "CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4".to_string(),
            uid: "Alice <alice@example.com>".to_string(),
            emails: vec!["alice@example.com".to_string()],
            expires: None,
            expired: false,
            uids: vec!["Alice <alice@example.com>".to_string()],
            subkeys: Vec::new(),
        };
        let form = SigningForm {
            format: SigningFormat::OpenPgp,
            signing_key: local_gpg.key_id.clone(),
            ..SigningForm::default()
        };
        let uploaded = vec![UploadedGpgKey {
            id: 7,
            key_id: "9DC6B398BC89DDC4".to_string(),
            fingerprint: "cf7c82970da1b18e036f0df19dc6b398bc89ddc4".to_string(),
            emails: vec!["alice@example.com".to_string()],
            ..UploadedGpgKey::default()
        }];
        assert_eq!(
            matching_uploaded_gpg(&form, std::slice::from_ref(&local_gpg), &uploaded).map(|k| k.id),
            Some(7)
        );
        assert!(
            matching_uploaded_gpg(
                &SigningForm::default(),
                std::slice::from_ref(&local_gpg),
                &uploaded
            )
            .is_none()
        );

        let local_ssh = parse_ssh_public_key(
            Path::new("/home/u/.ssh/id_ed25519.pub"),
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyData alice@example.com\n",
        )
        .unwrap();
        let ssh_form = SigningForm {
            format: SigningFormat::Ssh,
            signing_key: "/home/u/.ssh/id_ed25519.pub".to_string(),
            ..SigningForm::default()
        };
        let uploaded_ssh = vec![UploadedSshKey {
            id: 2,
            key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyData other-comment".to_string(),
            ..UploadedSshKey::default()
        }];
        assert_eq!(
            matching_uploaded_ssh(&ssh_form, std::slice::from_ref(&local_ssh), &uploaded_ssh)
                .map(|k| k.id),
            Some(2)
        );
    }

    #[test]
    fn parses_batch_row_signatures_output_via_signing_crate() {
        let output = concat!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\x1fG\x1fAlice <alice@example.com>\x1f9DC6B398BC89DDC4\x1fCF7C82970DA1B18E036F0DF19DC6B398BC89DDC4\n",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\x1fN\x1f\x1f\x1f\x1f\n",
            "cccccccccccccccccccccccccccccccccccccccc\x1fB\x1fBad <bad@example.com>\x1fKEY\x1fFP\n",
            "malformed-line-without-separator\n",
        );
        let map = parse_row_signatures_output(output);
        assert_eq!(
            map.status_for_oid("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            Some(SigningStatus::Good)
        );
        assert_eq!(
            map.signer_for_oid("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            Some("Alice <alice@example.com>")
        );
        assert_eq!(
            map.status_for_oid("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            Some(SigningStatus::Unsigned)
        );
        assert_eq!(
            map.status_for_oid("cccccccccccccccccccccccccccccccccccccccc"),
            Some(SigningStatus::Bad)
        );
        let empty = parse_row_signatures_output("");
        assert!(empty.statuses.is_empty());
    }

    #[test]
    fn plan_preview_summary_and_row_description() {
        let plan = SigningConfigPlan {
            scope: GitConfigScope::Global,
            settings: vec![
                signing::PlannedGitConfig {
                    key: "gpg.format".to_string(),
                    value: "ssh".to_string(),
                    previous: None,
                    changed: true,
                },
                signing::PlannedGitConfig {
                    key: "commit.gpgsign".to_string(),
                    value: "true".to_string(),
                    previous: Some("true".to_string()),
                    changed: false,
                },
            ],
        };
        let preview = PlanPreview {
            scope: SigningScopeChoice::Global,
            scope_label: "global".to_string(),
            plan,
            applied: false,
        };
        assert_eq!(preview.changed_count(), 1);
        assert_eq!(
            preview.rows()[0].description(),
            "gpg.format: （未设置） → ssh（将修改）"
        );
        assert_eq!(
            preview.rows()[1].description(),
            "commit.gpgsign: true（无变化）"
        );
        assert!(preview.summary().contains("将修改 1 / 2"));
    }

    #[test]
    fn preview_and_apply_use_isolated_global_config_without_silent_write() {
        let dir = std::env::temp_dir().join(format!(
            "bosk-signing-ui-plan-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let global_config = dir.join("gitconfig");
        let overrides = SigningTestOverrides {
            git_config_global: Some(global_config.clone()),
            ..SigningTestOverrides::default()
        };
        let form = SigningForm {
            format: SigningFormat::Ssh,
            signing_key: "/home/u/.ssh/id_ed25519.pub".to_string(),
            ssh_program: "ssh-keygen".to_string(),
            allowed_signers_file: "/home/u/.ssh/allowed_signers".to_string(),
            sign_commits: true,
            sign_tags: true,
            ..SigningForm::default()
        };
        let preview = preview_signing_plan_blocking(
            &form,
            SigningScopeChoice::Global,
            None,
            Some(&overrides),
        )
        .expect("plan");
        assert_eq!(preview.changed_count(), 6);
        assert!(!global_config.exists(), "plan 预览绝不能写 git config");

        apply_signing_plan_blocking(&preview, None, Some(&overrides)).expect("apply");
        let text = std::fs::read_to_string(&global_config).expect("global config written");
        assert!(text.contains("format = ssh"), "{text}");
        assert!(text.contains("gpgsign = true"), "{text}");
        assert!(text.contains("allowedSignersFile"), "{text}");

        // 再次预览应无改动（幂等）。
        let again = preview_signing_plan_blocking(
            &form,
            SigningScopeChoice::Global,
            None,
            Some(&overrides),
        )
        .unwrap();
        assert!(again.is_unchanged(), "{:?}", again.rows());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
