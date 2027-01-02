//! Preferences → AI 设置页与 AI 运行时共享配置（issue #133 / docs/plan.md §10.6、§10.13）。
//!
//! # 安全红线（§10.9 / §10.13）
//!
//! - **API key 只进 OS keychain**：写入/读取/删除一律经 `ai-resolver` 的
//!   [`CredentialStore`]（生产为 [`KeyringCredentialStore`]，service 固定为
//!   `bosk.ai-resolver`）与 `ai_resolver::save_api_key` / `delete_api_key`；测试注入
//!   `ai_resolver::MemoryCredentialStore`，绝不触碰真实 OS keychain。
//! - **设置 JSON 不含明文密钥**：`settings.json` 只保存 provider 类型、base_url、
//!   model、非机密引用名 `ai.key_ref`（keychain 的 account 名）与脱敏规则开关。
//!   `SettingsStore::set_user` 的 `is_secret_key` 守卫继续生效。
//! - **界面不回显密钥**：密码输入框 `masked(true)`，保存成功后立即清空；状态文案
//!   只显示「已配置 / 未配置」与引用名，绝不把 keychain 读出的字符串放进任何文本节点。
//! - **未配置 provider 时整个 AI 功能隐藏**：`provider_kind` 默认为空；只有
//!   `ai-resolver` 的 `AiResolver::availability()`（或测试注入的 provider override）
//!   判定可用时，`AiProviderStatus::configured` 才为 `true`。
//!
//! # 与冲突面板共享
//!
//! [`AiRuntimeShared`] 持有 `Arc<dyn CredentialStore>`、`ConsentStore`（落盘到
//! `<state_dir>/ai-consent.json`）与可选的测试 provider override，通过 GPUI
//! Global [`AiRuntime`] 在 Preferences 与所有 `ConflictView` 之间共享（内部
//! `Arc<Mutex<..>>`，后台 AI 线程只拿不可变快照，不触碰该锁或 GPUI 实体）。
//! 任何配置 / key / 同意变更都会递增 `generation`，冲突面板据此刷新缓存的可用性
//! 状态（避免每帧读 keychain）。

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use ai_resolver::{
    AI_KEYCHAIN_SERVICE, AiProvider, AiResolver, Availability, CommitMessageOptions, ConsentEntry,
    ConsentStore, ContextOptions, CredentialStore, KeyringCredentialStore, PURPOSE_COMMIT_MESSAGE,
    PURPOSE_CONFLICT_RESOLUTION, ProviderConfig, ProviderKind,
};
use crash_reporting::Redactor;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::setting::{SettingGroup, SettingItem, SettingPage};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, ElementId, Entity, Focusable as _, Global, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, WeakEntity, Window, div, px, rgb,
};
use serde_json::{Value, json};

use crate::preferences::SettingsGlobal;
use crate::settings::{is_secret_key, keys};

/// 同意记录文件名（位于 `<state-dir>/`）。
pub const AI_CONSENT_FILE_NAME: &str = "ai-consent.json";

/// Preferences AI 页可选 provider 类型（key 与 `ProviderKind::key()` 对齐；
/// 空串表示「未配置 / 禁用 AI 功能」，也是默认值）。
pub const AI_PROVIDER_KIND_OPTIONS: &[(&str, &str)] = &[
    ("", "未配置（隐藏 AI 功能）"),
    ("openai-compatible", "OpenAI-compatible"),
    ("deepseek", "DeepSeek"),
    ("ollama", "Ollama (本地)"),
    ("anthropic", "Anthropic"),
    ("openai", "OpenAI"),
];

// ---------------------------------------------------------------------------
// 纯函数：provider 类型 / 配置 / 脱敏 / 上下文选项
// ---------------------------------------------------------------------------

/// 解析设置中的 provider 类型 key；空串或未知值返回 `None`（视为未配置）。
pub fn provider_kind_from_key(raw: &str) -> Option<ProviderKind> {
    match raw.trim() {
        "openai-compatible" => Some(ProviderKind::OpenAiCompatible),
        "deepseek" => Some(ProviderKind::DeepSeek),
        "ollama" => Some(ProviderKind::Ollama),
        "anthropic" => Some(ProviderKind::Anthropic),
        "openai" => Some(ProviderKind::OpenAi),
        _ => None,
    }
}

/// 默认 keychain 引用名（account；service 固定 `bosk.ai-resolver`）。
pub fn default_key_ref_for_kind(kind: ProviderKind) -> String {
    format!("bosk-ai-{}", kind.key())
}

/// 从设置构建 `ProviderConfig`；未选择合法 provider 类型时返回 `None`（未配置）。
/// 返回的配置绝不含 API key 明文（只有 `api_key_ref` 引用名）。
pub fn provider_config_from_ai_settings(
    settings: &crate::settings::AiSettings,
) -> Option<ProviderConfig> {
    let kind = provider_kind_from_key(&settings.provider_kind)?;
    let base_url = if settings.base_url.trim().is_empty() {
        kind.default_base_url().to_string()
    } else {
        settings.base_url.trim().to_string()
    };
    let key_ref = settings.key_ref.trim();
    Some(ProviderConfig {
        kind,
        base_url,
        model: settings.model.trim().to_string(),
        api_key_ref: if key_ref.is_empty() {
            None
        } else {
            Some(key_ref.to_string())
        },
    })
}

/// 解析逗号 / 分号（含中文标点）/ 空白分隔的规则列表，去空。
pub fn parse_rule_list(text: &str) -> Vec<String> {
    text.split(|ch: char| ch == ',' || ch == '，' || ch == ';' || ch == '；' || ch.is_whitespace())
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

/// 由设置构建 `Redactor`：PEM / URL 凭据 / Authorization 头等结构性规则由
/// `Redactor` 自身强制保留；默认 token 前缀与默认敏感键名可独立开关，并可追加
/// 自定义前缀与自定义敏感键名 patterns。
pub fn build_redactor(settings: &crate::settings::AiSettings) -> Redactor {
    let mut redactor = Redactor::new();
    if !settings.redact_builtin_prefixes {
        redactor = redactor.with_token_prefixes(Vec::<String>::new());
    }
    let extra_prefixes = parse_rule_list(&settings.redact_custom_prefixes);
    if !extra_prefixes.is_empty() {
        redactor = redactor.with_extra_token_prefixes(extra_prefixes);
    }
    if !settings.redact_builtin_keys {
        redactor = redactor.with_sensitive_keys(Vec::<String>::new());
    }
    let extra_keys = parse_rule_list(&settings.redact_custom_keys);
    if !extra_keys.is_empty() {
        redactor = redactor.with_extra_sensitive_keys(extra_keys);
    }
    redactor
}

/// 由设置构建传给 `AiResolver::with_context_options` 的 `ContextOptions`。
pub fn context_options_from_ai_settings(settings: &crate::settings::AiSettings) -> ContextOptions {
    ContextOptions::default()
        .with_context_lines(settings.context_lines.min(500) as usize)
        .with_redactor(build_redactor(settings))
}

/// 由设置构建传给 commit-msg 生成的 `CommitMessageOptions`（issue #135 / §10.7）：
/// 复用同一份 `Redactor` 脱敏配置与 `rule_template_fallback` 开关，其余有界上限
/// （200KB、lockfile/二进制排除、5–10 条风格示例、默认禁 AI trailer）遵循 ai-resolver 默认。
pub fn commit_message_options_from_ai_settings(
    settings: &crate::settings::AiSettings,
) -> CommitMessageOptions {
    CommitMessageOptions::default()
        .with_redactor(build_redactor(settings))
        .with_rule_template_fallback(settings.rule_template_fallback)
}

/// 检查 keychain 中是否存在非空 API key（只返回 bool，绝不返回明文）。
pub fn key_exists_in_store(credentials: &dyn CredentialStore, key_ref: &str) -> bool {
    let reference = key_ref.trim();
    if reference.is_empty() {
        return false;
    }
    matches!(
        credentials.load(AI_KEYCHAIN_SERVICE, reference),
        Ok(Some(value)) if !value.trim().is_empty()
    )
}

/// provider 可用性视图（供冲突面板决定「显示还是隐藏 AI 按钮」及错误提示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiProviderStatus {
    /// 是否可用（true = 显示 AI 解决按钮；false = 隐藏 AI 按钮）。
    pub configured: bool,
    /// 展示用 provider 名（如 `DeepSeek`）。
    pub provider_label: String,
    /// 同意记录用的 provider 标识（`ProviderConfig::provider_id()` 或 `override:<label>`）。
    pub provider_id: String,
    /// 不可用原因（未配置 / 缺 key / base_url 或 model 非法）。
    pub reason: Option<String>,
}

/// 调用 `ai-resolver` 的可用性判定逻辑生成 [`AiProviderStatus`]。
///
/// 与 `AiResolver::resolve_conflicts` 内部选择 `provider_id` 的规则保持一致：
/// - 有测试/插件 `provider_override` 时：`provider_id = format!("override:{}", label)`；
/// - 否则用 `ProviderConfig` 的 `provider_id()` 与 `AiResolver::availability()`。
pub fn evaluate_provider_status(
    config: Option<&ProviderConfig>,
    credentials: &Arc<dyn CredentialStore>,
    provider_override: Option<&Arc<dyn AiProvider>>,
) -> AiProviderStatus {
    if let Some(provider) = provider_override {
        let label = provider.provider_label();
        return AiProviderStatus {
            configured: true,
            provider_id: format!("override:{label}"),
            provider_label: label,
            reason: None,
        };
    }
    let Some(config) = config else {
        return AiProviderStatus {
            configured: false,
            provider_label: "未配置".to_string(),
            provider_id: String::new(),
            reason: Some("未配置 AI provider（功能不可用）".to_string()),
        };
    };
    let resolver = AiResolver::new()
        .with_config(config.clone())
        .with_credentials(credentials.clone());
    match resolver.availability() {
        Availability::Available { provider } => AiProviderStatus {
            configured: true,
            provider_label: provider,
            provider_id: config.provider_id(),
            reason: None,
        },
        Availability::Unavailable { reason } => AiProviderStatus {
            configured: false,
            provider_label: config.provider_label(),
            provider_id: config.provider_id(),
            reason: Some(reason),
        },
    }
}

// ---------------------------------------------------------------------------
// 测试注入与共享运行时状态
// ---------------------------------------------------------------------------

/// 测试注入项（生产不设置该 Global，全部走真实 OS keychain 与 `<state_dir>/ai-consent.json`）。
#[derive(Default, Clone)]
pub struct AiTestOverrides {
    /// 覆盖凭据存储（测试用 `MemoryCredentialStore`，避免触碰 OS keychain）。
    pub credentials: Option<Arc<dyn CredentialStore>>,
    /// 覆盖 AI provider（测试用 fake/mock provider；label 明确标识 fake）。
    pub provider: Option<Arc<dyn AiProvider>>,
    /// 同意记录 JSON 路径覆盖（测试落盘到临时目录）。
    pub consent_path: Option<PathBuf>,
    /// 强制使用纯内存同意记录（不读写磁盘）。
    pub consent_in_memory: bool,
}

impl Global for AiTestOverrides {}

fn lock_shared(shared: &Arc<Mutex<AiRuntimeShared>>) -> MutexGuard<'_, AiRuntimeShared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn default_state_dir_from_app(cx: &App) -> PathBuf {
    cx.try_global::<SettingsGlobal>()
        .map(|global| global.store.state_dir().to_path_buf())
        .or_else(crate::state::default_state_dir)
        .unwrap_or_else(|| std::env::temp_dir().join("bosk-workbench"))
}

fn open_consent_at(path: &Path) -> (ConsentStore, Option<String>) {
    match ConsentStore::open(path) {
        Ok(store) => (store, None),
        Err(err) => (
            // 失败安全：退回空内存同意记录，绝不因此跳过同意门控，也绝不覆盖损坏文件。
            ConsentStore::in_memory(),
            Some(format!("{}（已回退为内存同意记录，需重新授权）", err)),
        ),
    }
}

fn apply_test_overrides(
    shared: &mut AiRuntimeShared,
    overrides: &AiTestOverrides,
    default_consent_path: &Path,
) {
    if let Some(credentials) = &overrides.credentials {
        shared.credentials = credentials.clone();
    }
    shared.provider_override = overrides.provider.clone();
    shared.key_status.clear();
    shared.cached_status = None;
    if overrides.consent_in_memory {
        shared.consent = ConsentStore::in_memory();
        shared.consent_error = None;
        shared.consent_reload_path = None;
    } else {
        let path = overrides
            .consent_path
            .clone()
            .unwrap_or_else(|| default_consent_path.to_path_buf());
        let (store, error) = open_consent_at(&path);
        shared.consent = store;
        shared.consent_error = error;
        shared.consent_reload_path = path.parent().map(|_| path.clone());
    }
    shared.generation = shared.generation.wrapping_add(1);
}

/// Preferences 与冲突面板共享的 AI 运行时状态（不含任何 key 明文）。
pub struct AiRuntimeShared {
    /// 凭据存储（生产为 OS keychain；测试为内存 store）。
    pub credentials: Arc<dyn CredentialStore>,
    /// 每仓库 + provider + 用途同意记录。
    pub consent: ConsentStore,
    /// 测试/插件注入的 provider（生产为 `None`）。
    pub provider_override: Option<Arc<dyn AiProvider>>,
    /// 同意记录文件读取失败原因（存在时仍强制要求同意）。
    pub consent_error: Option<String>,
    /// 设置页通知文案。
    pub notice: Option<String>,
    /// 设置页错误文案。
    pub error: Option<String>,
    /// 配置 / key / 同意变更代数（递增触发冲突面板刷新缓存可用性）。
    pub generation: u64,
    /// `key_ref` → keychain 是否存有非空 key 的缓存（只存 bool，不存明文）。
    pub key_status: HashMap<String, bool>,
    consent_reload_path: Option<PathBuf>,
    cached_status: Option<(u64, Option<ProviderConfig>, AiProviderStatus)>,
}

impl std::fmt::Debug for AiRuntimeShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiRuntimeShared")
            .field("consent", &self.consent)
            .field("has_provider_override", &self.provider_override.is_some())
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl AiRuntimeShared {
    fn new(credentials: Arc<dyn CredentialStore>, consent: ConsentStore) -> Self {
        let consent_reload_path = consent.path().map(Path::to_path_buf);
        Self {
            credentials,
            consent,
            provider_override: None,
            consent_error: None,
            notice: None,
            error: None,
            generation: 1,
            key_status: HashMap::new(),
            consent_reload_path,
            cached_status: None,
        }
    }

    fn production() -> Self {
        Self::new(
            Arc::new(KeyringCredentialStore::new()),
            ConsentStore::in_memory(),
        )
    }

    pub fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cached_status = None;
    }

    /// 从磁盘重读同意记录（若文件型存储），使多个面板 / 标签保持一致。
    pub fn reload_consent(&mut self) {
        let Some(path) = self.consent_reload_path.clone() else {
            return;
        };
        let (store, error) = open_consent_at(&path);
        self.consent = store;
        self.consent_error = error;
    }

    /// keychain 是否存有指定引用的 key（带 bool 缓存，不缓存明文）。
    pub fn key_configured(&mut self, key_ref: &str) -> bool {
        let reference = key_ref.trim();
        if reference.is_empty() {
            return false;
        }
        if let Some(cached) = self.key_status.get(reference) {
            return *cached;
        }
        let present = key_exists_in_store(self.credentials.as_ref(), reference);
        self.key_status.insert(reference.to_string(), present);
        present
    }

    /// 计算（并缓存）当前 provider 可用性；设置变更或 generation 递增时重算。
    pub fn provider_status(
        &mut self,
        ai_settings: &crate::settings::AiSettings,
    ) -> AiProviderStatus {
        let config = provider_config_from_ai_settings(ai_settings);
        if let Some((generation, cached_config, status)) = &self.cached_status
            && *generation == self.generation
            && *cached_config == config
        {
            return status.clone();
        }
        let status = evaluate_provider_status(
            config.as_ref(),
            &self.credentials,
            self.provider_override.as_ref(),
        );
        self.cached_status = Some((self.generation, config, status.clone()));
        status
    }

    /// 读取同意记录快照（按 repo/provider 排序）。
    pub fn consent_entries(&self) -> Vec<ConsentEntry> {
        self.consent.entries().cloned().collect()
    }
}

/// 挂到 `App` 上的共享运行时 Global。
pub struct AiRuntime {
    pub state: Arc<Mutex<AiRuntimeShared>>,
}

impl Global for AiRuntime {}

/// 懒初始化并返回共享运行时 `Arc`（若已设置 [`AiTestOverrides`] 则在首次创建时应用）。
pub fn ai_runtime_state(cx: &mut App) -> Arc<Mutex<AiRuntimeShared>> {
    if !cx.has_global::<AiRuntime>() {
        let mut shared = AiRuntimeShared::production();
        let default_path = default_state_dir_from_app(cx).join(AI_CONSENT_FILE_NAME);
        let overrides = cx.try_global::<AiTestOverrides>().cloned();
        if let Some(overrides) = &overrides {
            apply_test_overrides(&mut shared, overrides, &default_path);
        } else {
            let (consent, error) = open_consent_at(&default_path);
            shared.consent = consent;
            shared.consent_error = error;
            shared.consent_reload_path = Some(default_path);
        }
        cx.set_global(AiRuntime {
            state: Arc::new(Mutex::new(shared)),
        });
    }
    cx.global::<AiRuntime>().state.clone()
}

/// 非创建式读取（`ConflictView` 构造前未初始化时也安全）。
pub fn ai_runtime_handle(cx: &App) -> Option<Arc<Mutex<AiRuntimeShared>>> {
    cx.try_global::<AiRuntime>()
        .map(|global| global.state.clone())
}

/// 安装/更新测试注入（同步更新已存在的共享运行时，已打开的冲突面板无需重建即可生效）。
pub fn configure_ai_test_overrides(cx: &mut App, overrides: AiTestOverrides) {
    cx.set_global(overrides.clone());
    if cx.has_global::<AiRuntime>() {
        let state = cx.global::<AiRuntime>().state.clone();
        let default_path = default_state_dir_from_app(cx).join(AI_CONSENT_FILE_NAME);
        {
            let mut guard = lock_shared(&state);
            apply_test_overrides(&mut guard, &overrides, &default_path);
        }
    }
    cx.refresh_windows();
}

// ---------------------------------------------------------------------------
// 设置读写与 keychain / 同意操作（供 GPUI 闭包与测试直接调用）
// ---------------------------------------------------------------------------

fn read_ai_settings(cx: &App) -> crate::settings::AiSettings {
    cx.try_global::<SettingsGlobal>()
        .map(|global| global.store.resolve().ai)
        .unwrap_or_default()
}

fn write_setting_value(key: &str, value: Value, cx: &mut App) -> Result<(), String> {
    if is_secret_key(key) {
        return Err(format!("敏感键 {key} 不允许写入设置 JSON"));
    }
    if !cx.has_global::<SettingsGlobal>() {
        return Err("SettingsGlobal 未初始化".to_string());
    }
    cx.global_mut::<SettingsGlobal>()
        .store
        .set_user(key, value)
        .map_err(|err| err.to_string())
}

fn record_settings_result(result: Result<(), String>, success_notice: &str, cx: &mut App) {
    let state = ai_runtime_state(cx);
    {
        let mut guard = lock_shared(&state);
        match result {
            Ok(()) => {
                guard.error = None;
                guard.notice = Some(success_notice.to_string());
            }
            Err(err) => {
                guard.notice = None;
                guard.error = Some(err);
            }
        }
        guard.bump_generation();
    }
    cx.refresh_windows();
}

/// 切换 provider 类型（空串 = 未配置/隐藏 AI）。切到内置类型时若当前 base_url
/// 为空或仍是另一内置默认地址，自动填入新类型的默认 base_url；若尚无 `key_ref`
/// 则生成默认引用名。
pub fn set_ai_provider_kind(kind_key: &str, cx: &mut App) {
    let normalized = kind_key.trim();
    if !AI_PROVIDER_KIND_OPTIONS
        .iter()
        .any(|(candidate, _)| *candidate == normalized)
    {
        record_settings_result(Err(format!("未知 AI provider 类型：{normalized}")), "", cx);
        return;
    }
    let mut result = write_setting_value(keys::AI_PROVIDER_KIND, json!(normalized), cx);
    if let Some(kind) = provider_kind_from_key(normalized) {
        if result.is_ok() {
            let current_base = read_ai_settings(cx).base_url;
            let is_known_default = current_base.trim().is_empty()
                || AI_PROVIDER_KIND_OPTIONS
                    .iter()
                    .filter_map(|(key, _)| provider_kind_from_key(key))
                    .map(ProviderKind::default_base_url)
                    .any(|default| !default.is_empty() && current_base.trim() == default);
            if is_known_default {
                result = write_setting_value(keys::AI_BASE_URL, json!(kind.default_base_url()), cx);
            }
        }
        if result.is_ok() && read_ai_settings(cx).key_ref.trim().is_empty() {
            result =
                write_setting_value(keys::AI_KEY_REF, json!(default_key_ref_for_kind(kind)), cx);
        }
    }
    record_settings_result(result, "已保存 AI provider 类型", cx);
}

/// 保存 base_url（原样保存文本；构造 `ProviderConfig` 时 trim）。
pub fn set_ai_base_url(value: &str, cx: &mut App) {
    let result = write_setting_value(keys::AI_BASE_URL, json!(value), cx);
    record_settings_result(result, "已保存 base_url", cx);
}

/// 保存模型名（原样保存文本；构造 `ProviderConfig` 时 trim）。
pub fn set_ai_model(value: &str, cx: &mut App) {
    let result = write_setting_value(keys::AI_MODEL, json!(value), cx);
    record_settings_result(result, "已保存模型名", cx);
}

/// 保存脱敏开关 / 自定义 patterns 设置。
pub fn set_ai_redaction_setting(key: &'static str, value: Value, cx: &mut App) {
    let result = write_setting_value(key, value, cx);
    record_settings_result(result, "已保存脱敏规则配置", cx);
}

/// 保存上下文行数。
pub fn set_ai_context_lines(lines: u32, cx: &mut App) {
    let result = write_setting_value(keys::AI_CONTEXT_LINES, json!(lines.min(500)), cx);
    record_settings_result(result, "已保存上下文行数", cx);
}

/// 保存提交信息「规则模板回退」开关（issue #135；默认开启）。
/// 该开关同时控制：provider 失败时是否回退本地规则模板草稿，以及未配置 provider
/// 时提交面板是否提供纯本地「本地规则模板」入口（绝不调用 provider）。
pub fn set_ai_rule_template_fallback(enabled: bool, cx: &mut App) {
    let result = write_setting_value(keys::AI_RULE_TEMPLATE_FALLBACK, json!(enabled), cx);
    record_settings_result(result, "已保存规则模板回退开关", cx);
}

/// 保存当前 provider 的 keychain 引用名（非机密字符串）。
pub fn set_ai_key_ref(value: &str, cx: &mut App) {
    let result = write_setting_value(keys::AI_KEY_REF, json!(value.trim()), cx);
    record_settings_result(result, "已保存 keychain 引用名", cx);
}

/// 把 API key 写入 OS keychain（`CredentialStore`），并仅在 settings JSON 记录
/// `key_ref` 引用名。成功后由调用方清空输入框；任何路径都不打印/返回 key 明文。
pub fn save_ai_api_key_to_keychain(secret: &str, cx: &mut App) -> Result<(), String> {
    let secret_trimmed = secret.trim();
    if secret_trimmed.is_empty() {
        let msg = "API key 不能为空（Ollama 本地无需 key 时无需保存）".to_string();
        let state = ai_runtime_state(cx);
        {
            let mut guard = lock_shared(&state);
            guard.notice = None;
            guard.error = Some(msg.clone());
        }
        cx.refresh_windows();
        return Err(msg);
    }
    let ai_settings = read_ai_settings(cx);
    let key_ref = {
        let existing = ai_settings.key_ref.trim();
        if !existing.is_empty() {
            existing.to_string()
        } else if let Some(kind) = provider_kind_from_key(&ai_settings.provider_kind) {
            default_key_ref_for_kind(kind)
        } else {
            let msg = "请先选择 provider 类型，再保存 API key".to_string();
            let state = ai_runtime_state(cx);
            {
                let mut guard = lock_shared(&state);
                guard.error = Some(msg.clone());
            }
            cx.refresh_windows();
            return Err(msg);
        }
    };

    let state = ai_runtime_state(cx);
    let credentials = lock_shared(&state).credentials.clone();
    match ai_resolver::save_api_key(credentials.as_ref(), &key_ref, secret_trimmed) {
        Ok(()) => {
            let result = write_setting_value(keys::AI_KEY_REF, json!(key_ref.clone()), cx);
            {
                let mut guard = lock_shared(&state);
                guard.key_status.insert(key_ref.clone(), true);
                guard.bump_generation();
                match &result {
                    Ok(()) => {
                        guard.error = None;
                        guard.notice = Some(format!(
                            "API key 已写入 OS keychain（service={AI_KEYCHAIN_SERVICE}，ref={key_ref}）；界面不回显明文"
                        ));
                    }
                    Err(err) => {
                        guard.notice = None;
                        guard.error = Some(err.clone());
                    }
                }
            }
            cx.refresh_windows();
            result
        }
        Err(err) => {
            let message = err.to_string();
            {
                let mut guard = lock_shared(&state);
                guard.notice = None;
                guard.error = Some(message.clone());
            }
            cx.refresh_windows();
            Err(message)
        }
    }
}

/// 从 OS keychain 删除当前 `key_ref` 对应的 API key（幂等）。
pub fn delete_ai_api_key_from_keychain(cx: &mut App) -> Result<(), String> {
    let ai_settings = read_ai_settings(cx);
    let key_ref = ai_settings.key_ref.trim().to_string();
    let state = ai_runtime_state(cx);
    if key_ref.is_empty() {
        let mut guard = lock_shared(&state);
        guard.notice = Some("当前没有设置 key_ref，无需删除 keychain key".to_string());
        guard.error = None;
        drop(guard);
        cx.refresh_windows();
        return Ok(());
    }
    let credentials = lock_shared(&state).credentials.clone();
    let outcome = ai_resolver::delete_api_key(credentials.as_ref(), &key_ref);
    {
        let mut guard = lock_shared(&state);
        guard.bump_generation();
        match &outcome {
            Ok(()) => {
                guard.key_status.insert(key_ref.clone(), false);
                guard.error = None;
                guard.notice = Some(format!("已从 OS keychain 删除 API key（ref={key_ref}）"));
            }
            Err(err) => {
                guard.notice = None;
                guard.error = Some(err.to_string());
            }
        }
    }
    cx.refresh_windows();
    outcome.map_err(|err| err.to_string())
}

/// 授予指定仓库对指定 provider 的「冲突合并」用途同意（调用 `ConsentStore` 落盘）。
pub fn grant_conflict_ai_consent(
    repo_key: &str,
    provider_id: &str,
    cx: &mut App,
) -> Result<(), String> {
    let state = ai_runtime_state(cx);
    let result = {
        let mut guard = lock_shared(&state);
        guard.reload_consent();
        guard
            .consent
            .grant_consent_for(repo_key, provider_id, PURPOSE_CONFLICT_RESOLUTION)
            .map_err(|err| err.to_string())
    };
    {
        let mut guard = lock_shared(&state);
        if result.is_ok() {
            guard.bump_generation();
        }
    }
    result
}

/// 撤销指定仓库对指定 provider 的「冲突合并」用途同意（保留 commit_message 等
/// 其他用途同意，符合 §10.7 用途隔离）。
pub fn revoke_conflict_ai_consent(
    repo_key: &str,
    provider_id: &str,
    cx: &mut App,
) -> Result<bool, String> {
    let state = ai_runtime_state(cx);
    let outcome = {
        let mut guard = lock_shared(&state);
        guard.reload_consent();
        let outcome = guard
            .consent
            .revoke_for(repo_key, provider_id, PURPOSE_CONFLICT_RESOLUTION)
            .map_err(|err| err.to_string());
        guard.bump_generation();
        outcome
    };
    match &outcome {
        Ok(true) => {
            lock_shared(&state).notice =
                Some("已撤销该仓库对当前 provider 的 AI 冲突合并同意".to_string());
        }
        Ok(false) => {}
        Err(err) => {
            let mut guard = lock_shared(&state);
            guard.error = Some(err.clone());
        }
    }
    cx.refresh_windows();
    outcome
}

/// 授予指定仓库对指定 provider 的「提交信息生成」（`commit_message`）用途同意并落盘。
/// 与 `conflict_resolution` 严格隔离：不会顺带授予冲突合并用途（issue #135 / §10.7）。
pub fn grant_commit_message_ai_consent(
    repo_key: &str,
    provider_id: &str,
    cx: &mut App,
) -> Result<(), String> {
    let state = ai_runtime_state(cx);
    let result = {
        let mut guard = lock_shared(&state);
        guard.reload_consent();
        guard
            .consent
            .grant_consent_for(repo_key, provider_id, PURPOSE_COMMIT_MESSAGE)
            .map_err(|err| err.to_string())
    };
    {
        let mut guard = lock_shared(&state);
        if result.is_ok() {
            guard.bump_generation();
        }
    }
    cx.refresh_windows();
    result
}

/// 撤销指定仓库对指定 provider 的「提交信息生成」用途同意（保留 `conflict_resolution`
/// 等其他用途同意，符合 §10.7 用途隔离）。
pub fn revoke_commit_message_ai_consent(
    repo_key: &str,
    provider_id: &str,
    cx: &mut App,
) -> Result<bool, String> {
    let state = ai_runtime_state(cx);
    let outcome = {
        let mut guard = lock_shared(&state);
        guard.reload_consent();
        let outcome = guard
            .consent
            .revoke_for(repo_key, provider_id, PURPOSE_COMMIT_MESSAGE)
            .map_err(|err| err.to_string());
        guard.bump_generation();
        outcome
    };
    match &outcome {
        Ok(true) => {
            lock_shared(&state).notice =
                Some("已撤销该仓库对当前 provider 的 AI 提交信息同意".to_string());
        }
        Ok(false) => {}
        Err(err) => {
            let mut guard = lock_shared(&state);
            guard.error = Some(err.clone());
        }
    }
    cx.refresh_windows();
    outcome
}

// ---------------------------------------------------------------------------
// Preferences → AI 页 UI
// ---------------------------------------------------------------------------

struct AiKeyInputHolder {
    input: Entity<InputState>,
}

thread_local! {
    static AI_KEY_INPUT_WEAK: RefCell<Option<WeakEntity<InputState>>> = const { RefCell::new(None) };
    static AI_TEXT_INPUTS: RefCell<HashMap<String, WeakEntity<InputState>>> =
        RefCell::new(HashMap::new());
}

/// 当前 AI 页的 API key 密码输入框实体（测试注入文本用；界面本身绝不回显 keychain 内容）。
pub fn ai_api_key_input_entity() -> Option<Entity<InputState>> {
    AI_KEY_INPUT_WEAK.with(|slot| slot.borrow().as_ref().and_then(WeakEntity::upgrade))
}

/// 按容器 DOM id 取 AI 页非机密文本输入框实体（测试经 `window.input` 模拟真实输入）。
pub fn ai_text_input_entity(input_dom_id: &str) -> Option<Entity<InputState>> {
    AI_TEXT_INPUTS.with(|map| map.borrow().get(input_dom_id).and_then(WeakEntity::upgrade))
}

#[derive(Clone, Copy)]
enum AiChipTone {
    Normal,
    Primary,
    Danger,
}

fn ai_chip(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    enabled: bool,
    tone: AiChipTone,
    cx: &App,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> gpui_kit::AnyElement {
    let border = cx.theme().border;
    let muted = cx.theme().muted_foreground;
    let background = cx.theme().background;
    let label: SharedString = label.into();
    let accent: gpui_kit::Hsla = match tone {
        AiChipTone::Normal => rgb(0x4c8bf5).into(),
        AiChipTone::Primary => rgb(0x2fbf71).into(),
        AiChipTone::Danger => rgb(0xef6e5e).into(),
    };
    let active_bg: gpui_kit::Hsla = match tone {
        AiChipTone::Normal => rgb(0x24304a).into(),
        AiChipTone::Primary => rgb(0x16261d).into(),
        AiChipTone::Danger => rgb(0x2a1f1a).into(),
    };
    let text_color = if !enabled {
        muted
    } else if active || !matches!(tone, AiChipTone::Normal) {
        accent
    } else {
        muted
    };
    let mut element = div()
        .id(ElementId::Name(id.into()))
        .test_support()
        .aria_label(label.clone())
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(if active { accent } else { border })
        .bg(if active { active_bg } else { background })
        .text_size(px(11.0))
        .text_color(text_color)
        .child(label);
    if enabled {
        element = element.hover(|el| el.bg(rgb(0x1f2937))).on_click(
            move |_event, window, cx: &mut App| {
                on_click(window, cx);
            },
        );
    }
    element.into_any_element()
}

struct AiBoundInput {
    input: Entity<InputState>,
    _sub: gpui_kit::Subscription,
}

/// 输入框实体强引用注册表（与 `identity_ui` 同构：滚出视口不销毁实体与订阅）。
#[derive(Default)]
struct AiTextInputRegistry {
    inputs: HashMap<&'static str, Entity<AiBoundInput>>,
}

impl Global for AiTextInputRegistry {}

struct AiTextItemSpec {
    item_id: &'static str,
    input_dom_id: &'static str,
    title: &'static str,
    description: &'static str,
    key: &'static str,
    placeholder: &'static str,
}

/// 非机密文本设置项（写入用户层 `settings.json`，显示当前值；绝不用于 API key）。
fn ai_text_item(spec: AiTextItemSpec) -> SettingItem {
    let key = spec.key;
    SettingItem::render(move |_options, window, cx| {
        let value = cx
            .try_global::<SettingsGlobal>()
            .and_then(|global| global.store.resolve_value(key))
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        if !cx.has_global::<AiTextInputRegistry>() {
            cx.set_global(AiTextInputRegistry::default());
        }
        let existing = cx
            .global::<AiTextInputRegistry>()
            .inputs
            .get(spec.item_id)
            .cloned();
        let holder = match existing {
            Some(holder) => holder,
            None => {
                let initial = value.clone();
                let holder = cx.new(|cx| {
                    let input = cx.new(|cx| {
                        InputState::new(window, cx)
                            .default_value(initial)
                            .placeholder(spec.placeholder)
                    });
                    let _sub = cx.subscribe(
                        &input,
                        move |_field: &mut AiBoundInput, input, event: &InputEvent, cx| {
                            if matches!(event, InputEvent::Change) {
                                let next = input.read(cx).value().to_string();
                                let result = write_setting_value(key, json!(next), cx);
                                if let Err(err) = result {
                                    record_settings_result(Err(err), "", cx);
                                }
                            }
                        },
                    );
                    AiBoundInput { input, _sub }
                });
                cx.global_mut::<AiTextInputRegistry>()
                    .inputs
                    .insert(spec.item_id, holder.clone());
                holder
            }
        };
        holder.update(cx, |field, cx| {
            // 焦点在输入框内时绝不回写：GPUI 订阅回调可能在当前帧渲染后才收到 Change，
            // 若用尚未更新的草稿覆盖会抹掉刚键入的字符（与 identity_ui 同一纪律）。
            let focused = field.input.read(cx).focus_handle(cx).is_focused(window);
            if !focused && field.input.read(cx).value() != value {
                field.input.update(cx, |input, cx| {
                    input.set_value(SharedString::from(value.clone()), window, cx)
                });
            }
        });
        let input_entity = holder.read(cx).input.clone();
        AI_TEXT_INPUTS.with(|map| {
            map.borrow_mut()
                .insert(spec.input_dom_id.to_string(), input_entity.downgrade());
        });
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child(spec.title))
            .child(div().text_sm().text_color(muted).child(spec.description))
            .child(
                div()
                    .id(ElementId::Name(SharedString::from(spec.input_dom_id)))
                    .test_support()
                    .aria_label(value.clone())
                    .w_full()
                    .child(Input::new(&input_entity).w(px(380.0)).into_any_element()),
            )
            .into_any_element()
    })
    .id(spec.item_id)
    .keywords([spec.title, spec.description])
}

fn ai_provider_status_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let ai_settings = read_ai_settings(cx);
        let state = ai_runtime_state(cx);
        let status = lock_shared(&state).provider_status(&ai_settings);
        let label_text = if status.configured {
            format!(
                "AI 可用：{} · model={} · base_url={} · provider_id={}（冲突面板显示 AI 按钮）",
                status.provider_label, ai_settings.model, ai_settings.base_url, status.provider_id
            )
        } else {
            format!(
                "AI 未启用：{}（冲突面板隐藏全部 AI 按钮）",
                status.reason.as_deref().unwrap_or("未配置 provider")
            )
        };
        let color = if status.configured {
            rgb(0x2fbf71)
        } else {
            rgb(0xe5b445)
        };
        v_flex()
            .gap_1()
            .w_full()
            .child(
                div()
                    .id("ai-provider-status")
                    .test_support()
                    .aria_label(label_text.clone())
                    .text_sm()
                    .text_color(color)
                    .whitespace_normal()
                    .child(SharedString::from(label_text)),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        "说明：未配置 provider（或缺少必需 API key / model / base_url）时，冲突面板的 \
                         AI 解决按钮与同意对话框均不出现；AI 只给建议，绝不自动 add / continue / commit。",
                    ),
            )
            .into_any_element()
    })
    .id("ai-provider-status-item")
    .keywords(["AI", "provider", "状态", "可用性"])
}

fn ai_provider_kind_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let ai_settings = read_ai_settings(cx);
        let mut row = h_flex().gap_2().flex_wrap().items_center();
        for (key, label) in AI_PROVIDER_KIND_OPTIONS {
            let dom_key = if key.is_empty() { "none" } else { key };
            row = row.child(ai_chip(
                format!("ai-kind-{dom_key}"),
                *label,
                ai_settings.provider_kind.trim() == *key,
                true,
                AiChipTone::Normal,
                cx,
                move |_window, cx| set_ai_provider_kind(key, cx),
            ));
        }
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child("Provider 类型"))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("选择类型会填入该类型的默认 base_url；选「未配置」立即隐藏冲突面板 AI 功能。"),
            )
            .child(row)
            .into_any_element()
    })
    .id("ai-provider-kind-item")
    .keywords(["provider", "OpenAI", "DeepSeek", "Ollama", "Anthropic"])
}

fn ai_api_key_item() -> SettingItem {
    SettingItem::render(|_, window, cx| {
        let ai_settings = read_ai_settings(cx);
        let state = ai_runtime_state(cx);
        let key_ref = ai_settings.key_ref.trim().to_string();
        let has_key = lock_shared(&state).key_configured(&key_ref);
        let status_text = if has_key {
            format!(
                "API key：已配置（存于 OS keychain · service={AI_KEYCHAIN_SERVICE} · ref={key_ref} · 不显示明文）"
            )
        } else if key_ref.is_empty() {
            "API key：未配置（未设置 keychain 引用名；Ollama 本地可无需 key）".to_string()
        } else {
            format!(
                "API key：未配置（OS keychain 中无 ref={key_ref} 的条目；Ollama 本地可留空）"
            )
        };
        let input_holder = window.use_keyed_state("ai-api-key-password-input", cx, |window, cx| {
            AiKeyInputHolder {
                input: cx.new(|cx| {
                    InputState::new(window, cx)
                        .masked(true)
                        .placeholder("输入 API key（遮蔽显示；保存后立即清空，只写 OS keychain）")
                }),
            }
        });
        let input_entity = input_holder.read(cx).input.clone();
        AI_KEY_INPUT_WEAK.with(|slot| {
            *slot.borrow_mut() = Some(input_entity.downgrade());
        });

        let key_status_id = if has_key {
            "已配置"
        } else {
            "未配置"
        };
        v_flex()
            .gap_2()
            .w_full()
            .child(div().text_sm().child("API key（仅进 OS keychain）"))
            .child(
                div()
                    .id("ai-key-status")
                    .test_support()
                    .aria_label(status_text.clone())
                    .text_sm()
                    .text_color(if has_key { rgb(0x2fbf71) } else { rgb(0xe5b445) })
                    .child(SharedString::from(format!("{status_text} [{key_status_id}]"))),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        "界面从不读取/回显 keychain 中的明文；输入框始终从空白开始，保存成功后立即清空。\
                         settings.json 只保存 ref 引用名。",
                    ),
            )
            .child(
                div()
                    .id("ai-key-input-wrap")
                    .test_support()
                    .aria_label("API key 密码输入框（masked）")
                    .child(Input::new(&input_entity).w(px(380.0))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .child(ai_chip(
                        "ai-key-save",
                        "保存 API key 到 OS keychain",
                        false,
                        true,
                        AiChipTone::Primary,
                        cx,
                        move |window, cx| {
                            if let Some(input) = ai_api_key_input_entity() {
                                let raw = input.read(cx).value().to_string();
                                input.update(cx, |state, cx| {
                                    state.set_value(SharedString::default(), window, cx)
                                });
                                let _ = save_ai_api_key_to_keychain(&raw, cx);
                            }
                        },
                    ))
                    .child(ai_chip(
                        "ai-key-delete",
                        "从 OS keychain 删除 key",
                        false,
                        !key_ref.is_empty(),
                        AiChipTone::Danger,
                        cx,
                        |_window, cx| {
                            let _ = delete_ai_api_key_from_keychain(cx);
                        },
                    )),
            )
            .into_any_element()
    })
    .id("ai-api-key-item")
    .keywords(["API key", "keychain", "BYOK", "密钥"])
}

fn ai_key_ref_item() -> SettingItem {
    ai_text_item(AiTextItemSpec {
        item_id: "ai-key-ref-item",
        input_dom_id: "ai-key-ref-input",
        title: "keychain 引用名（key_ref，非密钥）",
        description: "OS keychain 中的 account 引用名（service 固定 bosk.ai-resolver）；仅用于定位条目，本身不是密钥。",
        key: keys::AI_KEY_REF,
        placeholder: "bosk-ai-deepseek",
    })
}

fn ai_context_lines_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let ai_settings = read_ai_settings(cx);
        let options = vec![
            (20u32, "±20 行"),
            (50u32, "±50 行（默认）"),
            (100u32, "±100 行"),
            (200u32, "±200 行"),
        ];
        let mut row = h_flex().gap_2().flex_wrap().items_center();
        for (value, label) in options {
            row = row.child(ai_chip(
                format!("ai-context-lines-{value}"),
                label,
                ai_settings.context_lines == value,
                true,
                AiChipTone::Normal,
                cx,
                move |_window, cx| set_ai_context_lines(value, cx),
            ));
        }
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child("每个冲突 hunk 上下文行数"))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("上下文安全由 ai-resolver 强制：单文件 / 单请求 ≤ 200KB，排除 lockfile 与二进制，发送前脱敏。"),
            )
            .child(row)
            .into_any_element()
    })
    .id("ai-context-lines-item")
    .keywords(["上下文", "context", "50", "200KB"])
}

fn ai_redact_summary_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let ai_settings = read_ai_settings(cx);
        let redactor = build_redactor(&ai_settings);
        let text = format!(
            "当前生效：token 前缀 {} 个 · 敏感键名 {} 个（内置前缀开关={}，内置敏感键开关={}）",
            redactor.token_prefixes().len(),
            redactor.sensitive_keys().len(),
            ai_settings.redact_builtin_prefixes,
            ai_settings.redact_builtin_keys,
        );
        v_flex()
            .gap_1()
            .w_full()
            .child(
                div()
                    .id("ai-redactor-summary")
                    .test_support()
                    .aria_label(text.clone())
                    .text_sm()
                    .text_color(cx.theme().foreground)
                    .child(SharedString::from(text)),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(cx.theme().muted_foreground)
                    .child("结构性脱敏（PEM 私钥块、URL userinfo 凭据、Authorization 请求头）始终开启不可关闭。"),
            )
            .into_any_element()
    })
    .id("ai-redactor-summary-item")
    .keywords(["脱敏", "redact", "summary"])
}

fn ai_rule_template_fallback_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let ai_settings = read_ai_settings(cx);
        let enabled = ai_settings.rule_template_fallback;
        let state_text = if enabled {
            "规则模板回退：开（当前状态：开启）· AI 生成失败时静默回退本地变更统计模板；未配置 provider 时显示本地规则模板按钮".to_string()
        } else {
            "规则模板回退：关（当前状态：关闭）· AI 失败不自动回退模板；未配置 provider 时提交面板不显示任何生成按钮".to_string()
        };
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child("规则模板回退开关（提交信息生成）"))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .whitespace_normal()
                    .child(
                        "基于变更统计（修改 X 个文件，新增 Y 行，删除 Z 行）纯本地生成，不调用 provider、不消耗 token、无需联网同意。\
                         无论开关如何，生成结果只进「草稿待确认」态，绝不直接替换编辑框或自动提交。",
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .child(ai_chip(
                        "ai-toggle-rule-template-fallback",
                        if enabled {
                            "规则模板回退：开（点击关闭）"
                        } else {
                            "规则模板回退：关（点击开启）"
                        },
                        enabled,
                        true,
                        AiChipTone::Normal,
                        cx,
                        move |_window, cx| {
                            let next = !read_ai_settings(cx).rule_template_fallback;
                            set_ai_rule_template_fallback(next, cx);
                        },
                    ))
                    .child(
                        div()
                            .id("ai-rule-template-fallback-state")
                            .test_support()
                            .aria_label(state_text.clone())
                            .text_size(px(11.0))
                            .text_color(if enabled {
                                rgb(0x2fbf71).into()
                            } else {
                                cx.theme().muted_foreground
                            })
                            .child(SharedString::from(state_text)),
                    ),
            )
            .into_any_element()
    })
    .id("ai-rule-template-fallback-item")
    .keywords(["规则模板", "回退", "提交信息", "commit_message", "rule_template_fallback"])
}

fn ai_consent_management_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let state = ai_runtime_state(cx);
        let (
            entries,
            current_repo,
            consent_error,
            provider_id,
            has_current_consent,
            has_current_commit_consent,
            notice,
            error,
        ) = {
            let mut guard = lock_shared(&state);
            guard.reload_consent();
            let entries = guard.consent_entries();
            let current_repo = cx
                .try_global::<SettingsGlobal>()
                .and_then(|global| global.store.repo_path().map(Path::to_path_buf));
            let ai_settings = read_ai_settings(cx);
            let status = guard.provider_status(&ai_settings);
            let provider_id = status.provider_id;
            let repo_key = current_repo
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned());
            let has_current_consent = repo_key
                .as_deref()
                .filter(|_| !provider_id.is_empty())
                .is_some_and(|repo_key| {
                    guard
                        .consent
                        .has_consent(repo_key, &provider_id, PURPOSE_CONFLICT_RESOLUTION)
                });
            let has_current_commit_consent = repo_key
                .as_deref()
                .filter(|_| !provider_id.is_empty())
                .is_some_and(|repo_key| {
                    guard
                        .consent
                        .has_consent(repo_key, &provider_id, PURPOSE_COMMIT_MESSAGE)
                });
            (
                entries,
                current_repo,
                guard.consent_error.clone(),
                provider_id,
                has_current_consent,
                has_current_commit_consent,
                guard.notice.clone(),
                guard.error.clone(),
            )
        };
        let muted = cx.theme().muted_foreground;
        let current_line = match &current_repo {
            Some(repo) => format!(
                "当前仓库：{} · 当前 provider_id={} · 冲突合并同意：{} · 提交信息同意：{}",
                repo.display(),
                if provider_id.is_empty() {
                    "未配置"
                } else {
                    &provider_id
                },
                if has_current_consent {
                    "已同意"
                } else {
                    "未同意"
                },
                if has_current_commit_consent {
                    "已同意"
                } else {
                    "未同意"
                }
            ),
            None => "当前仓库：未打开仓库（活动标签切换时自动跟随）".to_string(),
        };

        let mut column = v_flex()
            .gap_2()
            .w_full()
            .child(
                div()
                    .text_sm()
                    .child("每仓库同意管理（用途隔离：conflict_resolution / commit_message）"),
            )
            .child(
                div()
                    .id("ai-consent-current-repo")
                    .test_support()
                    .aria_label(current_line.clone())
                    .text_sm()
                    .text_color(muted)
                    .child(SharedString::from(current_line)),
            );

        if let Some(error) = consent_error {
            column = column.child(
                div()
                    .text_sm()
                    .text_color(rgb(0xef6e5e))
                    .child(SharedString::from(format!("同意记录文件警告：{error}"))),
            );
        }

        if let Some(repo) = &current_repo {
            let repo_key = repo.to_string_lossy().into_owned();
            let pid = provider_id.clone();
            let repo_key_commit = repo_key.clone();
            let pid_commit = provider_id.clone();
            column = column.child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(ai_chip(
                        "ai-consent-revoke-current",
                        "撤销当前仓库对本 provider 的同意",
                        false,
                        has_current_consent && !provider_id.is_empty(),
                        AiChipTone::Danger,
                        cx,
                        move |_window, cx| {
                            let _ = revoke_conflict_ai_consent(&repo_key, &pid, cx);
                        },
                    ))
                    .child(ai_chip(
                        "ai-consent-revoke-commit-current",
                        "撤销当前仓库提交信息同意",
                        false,
                        has_current_commit_consent && !provider_id.is_empty(),
                        AiChipTone::Danger,
                        cx,
                        move |_window, cx| {
                            let _ =
                                revoke_commit_message_ai_consent(&repo_key_commit, &pid_commit, cx);
                        },
                    )),
            );
        }

        if entries.is_empty() {
            column = column.child(
                div()
                    .id("ai-consent-empty")
                    .test_support()
                    .aria_label("尚无已记录的 AI 同意")
                    .text_sm()
                    .text_color(muted)
                    .child("尚无已记录的 AI 同意（每仓库每 provider 首次使用时弹窗确认）"),
            );
        } else {
            let total = entries.len();
            for (ix, entry) in entries.iter().take(100).enumerate() {
                let purposes: Vec<&str> = entry.purposes.iter().map(String::as_str).collect();
                let line = format!(
                    "{} · provider={} · 用途=[{}] · granted_at={}",
                    entry.repo_key,
                    entry.provider,
                    purposes.join(", "),
                    entry.granted_at
                );
                let entry_repo = entry.repo_key.clone();
                let entry_provider = entry.provider.clone();
                let entry_repo_commit = entry.repo_key.clone();
                let entry_provider_commit = entry.provider.clone();
                let has_commit_purpose = entry.purposes.iter().any(|p| p == PURPOSE_COMMIT_MESSAGE);
                let has_conflict_purpose = entry
                    .purposes
                    .iter()
                    .any(|p| p == PURPOSE_CONFLICT_RESOLUTION);
                column = column.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .w_full()
                        .p_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(
                            div()
                                .id(ElementId::Name(SharedString::from(format!(
                                    "ai-consent-entry-{ix}"
                                ))))
                                .test_support()
                                .aria_label(line.clone())
                                .flex_1()
                                .min_w_0()
                                .text_size(px(11.0))
                                .text_color(muted)
                                .whitespace_normal()
                                .child(SharedString::from(line)),
                        )
                        .child(ai_chip(
                            format!("ai-consent-revoke-{ix}"),
                            "撤销冲突合并同意",
                            false,
                            has_conflict_purpose,
                            AiChipTone::Danger,
                            cx,
                            move |_window, cx| {
                                let _ =
                                    revoke_conflict_ai_consent(&entry_repo, &entry_provider, cx);
                            },
                        ))
                        .child(ai_chip(
                            format!("ai-consent-revoke-commit-{ix}"),
                            "撤销提交信息同意",
                            false,
                            has_commit_purpose,
                            AiChipTone::Danger,
                            cx,
                            move |_window, cx| {
                                let _ = revoke_commit_message_ai_consent(
                                    &entry_repo_commit,
                                    &entry_provider_commit,
                                    cx,
                                );
                            },
                        )),
                );
            }
            if total > 100 {
                column = column.child(div().text_size(px(11.0)).text_color(muted).child(format!(
                    "共 {total} 条同意记录，仅显示前 100 条（虚拟化纪律：单批渲染 ≤100 行）"
                )));
            }
        }

        if let Some(notice) = notice {
            column = column.child(
                div()
                    .id("ai-settings-notice")
                    .test_support()
                    .aria_label(notice.clone())
                    .text_sm()
                    .text_color(rgb(0x2fbf71))
                    .child(SharedString::from(notice)),
            );
        }
        if let Some(error) = error {
            column = column.child(
                div()
                    .id("ai-settings-error")
                    .test_support()
                    .aria_label(error.clone())
                    .text_sm()
                    .text_color(rgb(0xef6e5e))
                    .child(SharedString::from(error)),
            );
        }
        column.into_any_element()
    })
    .id("ai-consent-management-item")
    .keywords(["同意", "consent", "撤销", "每仓库", "provider"])
}

/// Preferences 的「AI」分组页（在 `preferences::preferences_pages` 中注册）。
pub fn ai_page() -> SettingPage {
    SettingPage::new("AI")
        .description("AI provider（BYOK，冲突合并与提交信息生成共用）· API key 只存 OS keychain · 上下文脱敏 · 每仓库分用途同意")
        .groups([
            SettingGroup::new().title("Provider（BYOK）").items([
                ai_provider_status_item(),
                ai_provider_kind_item(),
                ai_text_item(AiTextItemSpec {
                    item_id: "ai-base-url-item",
                    input_dom_id: "ai-base-url-input",
                    title: "Base URL",
                    description: "OpenAI-compatible / DeepSeek / Ollama 的 /chat/completions 前缀或 Anthropic Messages base；OpenAI-compatible 必填。",
                    key: keys::AI_BASE_URL,
                    placeholder: "https://api.deepseek.com/v1",
                }),
                ai_text_item(AiTextItemSpec {
                    item_id: "ai-model-item",
                    input_dom_id: "ai-model-input",
                    title: "模型名（model）",
                    description: "例如 deepseek-chat / gpt-4o-mini / qwen2.5-coder / claude-sonnet-4-5；不能为空。",
                    key: keys::AI_MODEL,
                    placeholder: "deepseek-chat",
                }),
            ]),
            SettingGroup::new().title("API key（OS keychain）").items([
                ai_api_key_item(),
                ai_key_ref_item(),
            ]),
            SettingGroup::new().title("上下文与脱敏规则").items([
                ai_context_lines_item(),
                ai_redact_summary_item(),
                SettingItem::render(|_, _, cx| {
                    let s = read_ai_settings(cx);
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(ai_chip(
                            "ai-toggle-builtin-prefixes",
                            if s.redact_builtin_prefixes {
                                "默认 token 前缀脱敏：开（点击关闭）"
                            } else {
                                "默认 token 前缀脱敏：关（点击开启）"
                            },
                            s.redact_builtin_prefixes,
                            true,
                            AiChipTone::Normal,
                            cx,
                            |_window, cx| {
                                let next = !read_ai_settings(cx).redact_builtin_prefixes;
                                set_ai_redaction_setting(
                                    keys::AI_REDACT_BUILTIN_PREFIXES,
                                    json!(next),
                                    cx,
                                );
                            },
                        ))
                        .child(ai_chip(
                            "ai-toggle-builtin-keys",
                            if s.redact_builtin_keys {
                                "默认敏感键名脱敏：开（点击关闭）"
                            } else {
                                "默认敏感键名脱敏：关（点击开启）"
                            },
                            s.redact_builtin_keys,
                            true,
                            AiChipTone::Normal,
                            cx,
                            |_window, cx| {
                                let next = !read_ai_settings(cx).redact_builtin_keys;
                                set_ai_redaction_setting(
                                    keys::AI_REDACT_BUILTIN_KEYS,
                                    json!(next),
                                    cx,
                                );
                            },
                        ))
                        .into_any_element()
                })
                .id("ai-redact-toggles-item")
                .keywords(["脱敏开关", "默认规则"]),
                ai_text_item(AiTextItemSpec {
                    item_id: "ai-redact-custom-prefixes-item",
                    input_dom_id: "ai-redact-custom-prefixes",
                    title: "自定义 token 前缀（追加）",
                    description: "逗号/空格分隔的自定义 token 前缀（如 corp_sk_、mytok_），命中后前缀及其后的 token 体替换为 <redacted>。",
                    key: keys::AI_REDACT_CUSTOM_PREFIXES,
                    placeholder: "corp_sk_, mytok_",
                }),
                ai_text_item(AiTextItemSpec {
                    item_id: "ai-redact-custom-keys-item",
                    input_dom_id: "ai-redact-custom-keys",
                    title: "自定义敏感键名（追加 patterns）",
                    description: "逗号/空格分隔的敏感键名（如 private_token、internal_secret），命中 key=value / JSON 风格键值时替换值为 <redacted>。只填键名，不要填真实密钥。",
                    key: keys::AI_REDACT_CUSTOM_KEYS,
                    placeholder: "private_token, internal_secret",
                }),
            ]),
            SettingGroup::new()
                .title("提交信息生成（§10.7）")
                .item(ai_rule_template_fallback_item()),
            SettingGroup::new()
                .title("每仓库同意")
                .item(ai_consent_management_item()),
        ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Settings, SettingsStore, keys};
    use ai_resolver::MemoryCredentialStore;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bosk-ai-settings-unit-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn ai_settings_keys_roundtrip_and_none_trigger_secret_guard() {
        let all_keys = [
            keys::AI_PROVIDER_KIND,
            keys::AI_BASE_URL,
            keys::AI_MODEL,
            keys::AI_KEY_REF,
            keys::AI_CONTEXT_LINES,
            keys::AI_REDACT_BUILTIN_PREFIXES,
            keys::AI_REDACT_CUSTOM_PREFIXES,
            keys::AI_REDACT_BUILTIN_KEYS,
            keys::AI_REDACT_CUSTOM_KEYS,
            keys::AI_RULE_TEMPLATE_FALLBACK,
        ];
        for key in all_keys {
            assert!(
                !is_secret_key(key),
                "{key} 不应被 is_secret_key 拦截（非明文密钥）"
            );
            assert!(
                crate::settings::default_value_for_key(key).is_some(),
                "{key} 需在默认 schema 中"
            );
        }
        // 真实的明文 key 键名仍然会被 settings 守卫拒绝。
        assert!(is_secret_key("ai.api_key"));
        assert!(is_secret_key("ai.token"));

        let dir = temp_dir("roundtrip");
        let mut store = SettingsStore::new(&dir, None);
        store
            .set_user(keys::AI_PROVIDER_KIND, json!("deepseek"))
            .expect("provider_kind");
        store
            .set_user(keys::AI_BASE_URL, json!("https://api.deepseek.com/v1"))
            .expect("base_url");
        store
            .set_user(keys::AI_MODEL, json!("deepseek-reasoner"))
            .expect("model");
        store
            .set_user(keys::AI_KEY_REF, json!("bosk-ai-deepseek"))
            .expect("key_ref");
        store
            .set_user(keys::AI_CONTEXT_LINES, json!(80))
            .expect("context_lines");
        store
            .set_user(keys::AI_REDACT_BUILTIN_PREFIXES, json!(false))
            .expect("builtin prefixes");
        store
            .set_user(keys::AI_REDACT_CUSTOM_PREFIXES, json!("corpsk_"))
            .expect("custom prefixes");
        store
            .set_user(keys::AI_REDACT_BUILTIN_KEYS, json!(true))
            .expect("builtin keys");
        store
            .set_user(keys::AI_REDACT_CUSTOM_KEYS, json!("internal_pin"))
            .expect("custom keys");
        store
            .set_user(keys::AI_RULE_TEMPLATE_FALLBACK, json!(false))
            .expect("rule_template_fallback");

        let reopened = SettingsStore::open(&dir, None).expect("reopen settings");
        let ai = reopened.resolve().ai;
        assert!(!ai.rule_template_fallback, "规则模板开关应落盘往返为 false");
        assert!(crate::settings::AiSettings::default().rule_template_fallback);
        assert!(!commit_message_options_from_ai_settings(&ai).rule_template_fallback);
        assert_eq!(ai.provider_kind, "deepseek");
        assert_eq!(ai.model, "deepseek-reasoner");
        assert_eq!(ai.key_ref, "bosk-ai-deepseek");
        assert_eq!(ai.context_lines, 80);
        assert!(!ai.redact_builtin_prefixes);
        assert_eq!(ai.redact_custom_prefixes, "corpsk_");
        assert_eq!(ai.redact_custom_keys, "internal_pin");
        // 默认结构包含 ai 字段且可完整序列化往返。
        let full: Settings = reopened.resolve();
        let encoded = serde_json::to_string(&full).unwrap();
        assert!(encoded.contains("\"ai\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redaction_rules_toggles_and_custom_patterns_apply_in_context_options() {
        use conflict::ThreeWayFile;

        let mut ai = crate::settings::AiSettings::default();
        let redactor = build_redactor(&ai);
        let sk_redacted = redactor.redact("token-value = sk-abcdefghijklmnop");
        assert!(!sk_redacted.contains("abcdefghijklmnop"), "{sk_redacted}");

        // 关闭默认前缀与默认敏感键：两者都不再匹配，但结构性规则（Authorization / URL 凭据 / PEM）仍在。
        ai.redact_builtin_prefixes = false;
        ai.redact_builtin_keys = false;
        ai.redact_custom_prefixes = "corpsk_".to_string();
        ai.redact_custom_keys = "internal_pin".to_string();
        let custom = build_redactor(&ai);
        assert_eq!(
            custom.redact("let k = sk-abcdefghijklmnop;"),
            "let k = sk-abcdefghijklmnop;"
        );
        assert_eq!(
            custom.redact("password=hunter2plain"),
            "password=hunter2plain"
        );
        let custom_token = custom.redact("corpsk_secretbody123");
        assert!(!custom_token.contains("secretbody123"), "{custom_token}");
        assert!(custom_token.contains("<redacted>"), "{custom_token}");
        let custom_key = custom.redact("internal_pin = 998877");
        assert!(!custom_key.contains("998877"), "{custom_key}");
        assert!(custom_key.contains("<redacted>"), "{custom_key}");
        let structural =
            custom.redact("Authorization: Bearer plainvalue123 https://user:pass@example.com");
        assert!(!structural.contains("plainvalue123"), "{structural}");
        assert!(
            !structural.contains("pass"),
            "URL 凭据必须始终脱敏：{structural}"
        );

        // ContextOptions 真正接入 build_request，冲突上下文中的敏感值被替换且标记 redaction_applied。
        ai.redact_builtin_prefixes = true;
        ai.redact_builtin_keys = true;
        ai.context_lines = 10;
        let opts = context_options_from_ai_settings(&ai);
        assert_eq!(opts.context_lines, 10);
        let file = ThreeWayFile::new(
            "src/a.rs",
            Some("const A: u32 = 1;\nlet password = \"topsecretpw\";\n".to_string()),
            Some("const A: u32 = 2;\nlet password = \"topsecretpw\";\n".to_string()),
            Some("const A: u32 = 3;\nlet password = \"topsecretpw\";\n".to_string()),
        );
        let analysis = conflict::analyze_three_way(&file);
        let prepared =
            ai_resolver::build_request(&file, &analysis.hunks, &opts).expect("build request");
        assert!(prepared.redaction_applied, "应检测到脱敏替换");
        assert!(
            !prepared.user_prompt.contains("topsecretpw"),
            "发送上下文不得含未脱敏密码"
        );
        assert!(prepared.summary("DeepSeek").contains("将发送约"));
    }

    #[test]
    fn provider_status_reads_only_keychain_store_and_hides_when_unconfigured() {
        let creds: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());
        let empty_ai = crate::settings::AiSettings::default();
        let no_config = provider_config_from_ai_settings(&empty_ai);
        assert!(no_config.is_none(), "默认 provider_kind 为空 → 未配置");
        let status = evaluate_provider_status(no_config.as_ref(), &creds, None);
        assert!(!status.configured);

        // DeepSeek 配置了 base_url/model 但 keychain 无 key → 仍不可用。
        let mut ai = crate::settings::AiSettings {
            provider_kind: "deepseek".to_string(),
            model: "deepseek-chat".to_string(),
            key_ref: default_key_ref_for_kind(ProviderKind::DeepSeek),
            ..Default::default()
        };
        let cfg = provider_config_from_ai_settings(&ai).expect("deepseek config");
        assert_eq!(cfg.base_url, "https://api.deepseek.com/v1");
        let status_no_key = evaluate_provider_status(Some(&cfg), &creds, None);
        assert!(!status_no_key.configured, "缺少 keychain key 时不可用");
        assert!(
            status_no_key
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("key")
        );

        // key 只写 keychain store（MemoryCredentialStore），保存后立即可用；Debug 不含明文。
        let secret = "sk-test-only-in-keychain-123456";
        ai_resolver::save_api_key(creds.as_ref(), cfg.api_key_ref.as_deref().unwrap(), secret)
            .expect("save key");
        let debug_cfg = format!("{cfg:?}");
        assert!(
            !debug_cfg.contains(secret),
            "ProviderConfig Debug 不得含 key 明文"
        );
        let status_with_key = evaluate_provider_status(Some(&cfg), &creds, None);
        assert!(
            status_with_key.configured,
            "keychain 有 key 后可用：{status_with_key:?}"
        );
        ai_resolver::delete_api_key(creds.as_ref(), cfg.api_key_ref.as_deref().unwrap())
            .expect("delete key");
        assert!(!evaluate_provider_status(Some(&cfg), &creds, None).configured);

        // Ollama 本地无需 API key（只需非空 model 与默认 base_url）。
        ai.provider_kind = "ollama".to_string();
        ai.model = "qwen2.5-coder".to_string();
        ai.key_ref.clear();
        let ollama_cfg = provider_config_from_ai_settings(&ai).expect("ollama config");
        assert!(ollama_cfg.api_key_ref.is_none());
        assert!(evaluate_provider_status(Some(&ollama_cfg), &creds, None).configured);
    }
}
