//! Preferences → Accounts & Profiles 下的多账号凭据管理（issue #126）。
//!
//! 只读/显式调用 `crates/github` 的 [`AccountManager`]（`add_account` / `remove_account` /
//! `forget_all` / `list_accounts` / `load_account_token`）：
//!
//! - **token 只进 OS keychain**（`service = bosk.github`，`account = <host>/<login>`）；生产
//!   默认 [`KeyringTokenStore`]，测试/演示通过 [`AccountCredentialsTestOverrides`] 注入
//!   `MemoryTokenStore` 或故障 store。
//! - **索引 JSON 与 settings.json 不含 token**：索引文件由 `AccountManager` 维护（只写
//!   `host` / `login` / `account_id`），本模块绝不向 [`SettingsGlobal`] 写入多账号字段或 token。
//! - **界面不回显明文**：token 输入框 `masked(true)`，点击添加后**立即清空输入框**（成功或失败
//!   均清空）；`AccountRowView` / `AccountCredentialsSnapshot` 只保存 `token_configured: bool`
//!   （`已配置` / `未配置`）与脱敏后的状态/错误文案，不持有 token 字符串；错误文案额外经
//!   `github::secret::redact_text` 兜底。
//! - **全部显式操作**：添加、移除、Forget all、刷新、在线「检查连接」（`GET /user`）都必须
//!   用户显式点击，不自动联网校验、不自动删除。未连接 / 已连接 / 错误状态均在行内展示。

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use github::{AccountManager, GitHubHost, KeyringTokenStore, SecretToken, TokenStore};
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::setting::{SettingGroup, SettingItem};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, ElementId, Entity, Global, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, WeakEntity, Window, div, px, rgb,
};

use crate::preferences::SettingsGlobal;

/// 多账号列表最多直接展开的行数（远低于 100 非虚拟列表上限）。
pub const MAX_ACCOUNT_ROWS: usize = 50;

/// 多账号输入框字段标识（配合 [`multi_account_input_entity`] 供 GPUI 测试聚焦真实输入）。
pub const INPUT_FIELD_HOST: &str = "host";
pub const INPUT_FIELD_LOGIN: &str = "login";
pub const INPUT_FIELD_TOKEN: &str = "token";

/// 测试/演示注入（生产不设置该 Global，使用 OS keychain 与 `<state_dir>/github-accounts.json`）。
#[derive(Default, Clone)]
pub struct AccountCredentialsTestOverrides {
    /// 覆盖 keychain TokenStore（测试用 `MemoryTokenStore` / 故障 store）。
    pub token_store: Option<Arc<dyn TokenStore>>,
    /// 覆盖多账号索引 JSON 路径（默认 `<SettingsGlobal.state_dir>/github-accounts.json`）。
    pub index_path: Option<PathBuf>,
    /// 覆盖「检查连接」请求的目标端点（测试指向本地 `MockServer`；生产 None 按账号 host 解析）。
    pub connection_host: Option<GitHubHost>,
}

impl Global for AccountCredentialsTestOverrides {}

/// 单个账号的在线连接状态（只存结果元数据，不存 token）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountConnectionStatus {
    NotConnected { reason: String },
    Checking,
    Connected { verified_login: String },
    Error { message: String },
}

impl AccountConnectionStatus {
    pub fn label(&self) -> String {
        match self {
            Self::NotConnected { reason } => format!("未连接：{reason}"),
            Self::Checking => "正在检查连接…".to_string(),
            Self::Connected { verified_login } => {
                format!("已连接：{verified_login}（GET /user 已验证）")
            }
            Self::Error { message } => format!("连接错误：{message}"),
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }
}

/// 一行多账号展示数据（**不含 token 明文**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRowView {
    pub host: String,
    pub login: String,
    pub account_id: Option<u64>,
    pub token_configured: bool,
    pub token_status_error: Option<String>,
    pub connection: AccountConnectionStatus,
}

impl AccountRowView {
    pub fn token_status_label(&self) -> String {
        if self.token_status_error.is_some() {
            "Token：读取状态失败".to_string()
        } else if self.token_configured {
            "Token：已配置".to_string()
        } else {
            "Token：未配置".to_string()
        }
    }

    pub fn summary_label(&self) -> String {
        format!(
            "{} / {} · {} · {}",
            self.host,
            self.login,
            self.token_status_label(),
            self.connection.label()
        )
    }
}

/// 多账号 UI 快照（可直接 `Debug` 打印到测试断言信息，绝不含 token 明文）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountCredentialsSnapshot {
    pub rows: Vec<AccountRowView>,
    pub index_path: Option<PathBuf>,
    pub loaded: bool,
    /// 列表重载完成次数。
    pub seq: u64,
    pub list_error: Option<String>,
    pub error: Option<String>,
    pub notice: Option<String>,
}

#[derive(Default)]
struct AccountCredentialsShared {
    snapshot: AccountCredentialsSnapshot,
    check_requests: HashMap<String, u64>,
    next_request: u64,
}

/// 挂到 `App` 的多账号 UI 状态全局（内部无 token 明文）。
pub struct AccountCredentialsUi {
    shared: Arc<Mutex<AccountCredentialsShared>>,
}

impl Global for AccountCredentialsUi {}

fn lock_shared(
    shared: &Arc<Mutex<AccountCredentialsShared>>,
) -> MutexGuard<'_, AccountCredentialsShared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn ensure_shared(cx: &mut App) -> Arc<Mutex<AccountCredentialsShared>> {
    if !cx.has_global::<AccountCredentialsUi>() {
        cx.set_global(AccountCredentialsUi {
            shared: Arc::new(Mutex::new(AccountCredentialsShared::default())),
        });
    }
    cx.global::<AccountCredentialsUi>().shared.clone()
}

/// 当前多账号 UI 快照（不含任何 token 明文）。
pub fn multi_account_snapshot(cx: &App) -> AccountCredentialsSnapshot {
    cx.try_global::<AccountCredentialsUi>()
        .map(|ui| lock_shared(&ui.shared).snapshot.clone())
        .unwrap_or_default()
}

fn state_dir_from(cx: &App) -> PathBuf {
    cx.try_global::<SettingsGlobal>()
        .map(|g| g.store.state_dir().to_path_buf())
        .or_else(crate::state::default_state_dir)
        .unwrap_or_else(|| std::env::temp_dir().join("bosk-workbench"))
}

/// 多账号索引 JSON 路径（与 `AccountManager::in_state_dir` 默认文件名一致）。
pub fn multi_account_index_path(cx: &App) -> PathBuf {
    cx.try_global::<AccountCredentialsTestOverrides>()
        .and_then(|o| o.index_path.clone())
        .unwrap_or_else(|| state_dir_from(cx).join(github::GITHUB_ACCOUNTS_FILE))
}

/// 在局部 `Arc<dyn TokenStore>` 存活期内构造 `AccountManager` 并执行闭包。
fn with_manager<R>(cx: &App, f: impl FnOnce(&AccountManager<'_>) -> R) -> R {
    let overrides = cx.try_global::<AccountCredentialsTestOverrides>();
    let store: Arc<dyn TokenStore> = overrides
        .and_then(|o| o.token_store.clone())
        .unwrap_or_else(|| Arc::new(KeyringTokenStore::new()));
    let index_path = overrides
        .and_then(|o| o.index_path.clone())
        .unwrap_or_else(|| state_dir_from(cx).join(github::GITHUB_ACCOUNTS_FILE));
    let manager = AccountManager::new(store.as_ref(), index_path);
    f(&manager)
}

fn account_key(host: &str, login: &str) -> String {
    format!("{host}\u{0}{login}")
}

fn account_slug(host: &str, login: &str) -> String {
    let raw = format!("{host}/{login}");
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    raw.hash(&mut hasher);
    format!("{clean}-{:08x}", hasher.finish() as u32)
}

pub fn account_row_dom_id(host: &str, login: &str) -> String {
    format!("multi-account-row-{}", account_slug(host, login))
}

pub fn account_token_status_dom_id(host: &str, login: &str) -> String {
    format!("multi-account-token-status-{}", account_slug(host, login))
}

pub fn account_connection_status_dom_id(host: &str, login: &str) -> String {
    format!("multi-account-connection-{}", account_slug(host, login))
}

pub fn account_remove_button_id(host: &str, login: &str) -> String {
    format!("multi-account-remove-{}", account_slug(host, login))
}

pub fn account_check_button_id(host: &str, login: &str) -> String {
    format!("multi-account-check-{}", account_slug(host, login))
}

fn default_connection(
    token_configured: bool,
    token_error: Option<&str>,
) -> AccountConnectionStatus {
    if let Some(err) = token_error {
        return AccountConnectionStatus::NotConnected {
            reason: format!("keychain 状态读取失败：{err}"),
        };
    }
    if token_configured {
        AccountConnectionStatus::NotConnected {
            reason: "token 已存 keychain，尚未在线验证".to_string(),
        }
    } else {
        AccountConnectionStatus::NotConnected {
            reason: "OS keychain 中无该账号 token".to_string(),
        }
    }
}

/// 从 `AccountManager` 重建行视图；只读取 token 是否存在并立即 drop，绝不保留明文。
fn reload_rows_with_manager(
    manager: &AccountManager<'_>,
    previous_rows: &[AccountRowView],
    preserve_connections: bool,
) -> (Vec<AccountRowView>, Option<String>) {
    let records = match manager.list_accounts() {
        Ok(records) => records,
        Err(err) => return (Vec::new(), Some(err.to_string())),
    };
    let mut rows = Vec::with_capacity(records.len());
    for record in records {
        let (token_configured, token_status_error) = match GitHubHost::parse(&record.host) {
            Ok(host) => match manager.load_account_token(&host, &record.login) {
                Ok(token_opt) => {
                    let configured = token_opt.as_ref().is_some_and(|token| !token.is_empty());
                    drop(token_opt);
                    (configured, None)
                }
                Err(err) => (false, Some(err.to_string())),
            },
            Err(err) => (false, Some(err.to_string())),
        };
        let previous = previous_rows
            .iter()
            .find(|row| row.host == record.host && row.login == record.login);
        let connection = if preserve_connections
            && token_status_error.is_none()
            && previous.is_some_and(|prev| {
                prev.token_configured == token_configured && prev.token_status_error.is_none()
            }) {
            previous
                .map(|prev| prev.connection.clone())
                .unwrap_or_else(|| {
                    default_connection(token_configured, token_status_error.as_deref())
                })
        } else {
            default_connection(token_configured, token_status_error.as_deref())
        };
        rows.push(AccountRowView {
            host: record.host,
            login: record.login,
            account_id: record.account_id,
            token_configured,
            token_status_error,
            connection,
        });
    }
    (rows, None)
}

fn reload_rows(
    cx: &App,
    shared: &Arc<Mutex<AccountCredentialsShared>>,
    preserve_connections: bool,
) {
    with_manager(cx, |manager| {
        let index_path = manager.index_path().to_path_buf();
        let mut guard = lock_shared(shared);
        let (rows, list_error) =
            reload_rows_with_manager(manager, &guard.snapshot.rows, preserve_connections);
        guard.snapshot.index_path = Some(index_path);
        guard.snapshot.rows = rows;
        guard.snapshot.list_error = list_error;
        guard.snapshot.loaded = true;
        guard.snapshot.seq = guard.snapshot.seq.wrapping_add(1);
    });
}

#[derive(Default)]
struct AccountPageLoadFlag {
    loaded_once: bool,
}

/// 每个新打开的 Preferences 窗口首次渲染时从索引 JSON + keychain 重新加载一次；
/// 同一窗口内后续渲染不重读磁盘/keychain，避免每帧 IO。
fn ensure_window_accounts_loaded(window: &mut Window, cx: &mut App) {
    let flag = window.use_keyed_state("multi-account-window-loaded-once", cx, |_window, _cx| {
        AccountPageLoadFlag::default()
    });
    let needs_load = !flag.read(cx).loaded_once;
    if needs_load {
        flag.update(cx, |state, _cx| state.loaded_once = true);
        let shared = ensure_shared(cx);
        reload_rows(cx, &shared, true);
    }
}

/// 显式刷新：重新读取 `github-accounts.json` 与 keychain 中 token 是否存在。
pub fn refresh_multi_accounts(cx: &mut App) {
    let shared = ensure_shared(cx);
    reload_rows(cx, &shared, true);
    {
        let mut guard = lock_shared(&shared);
        if guard.snapshot.list_error.is_none() {
            guard.snapshot.error = None;
            guard.snapshot.notice =
                Some("已刷新账号列表（重新读取索引与 keychain 状态）".to_string());
        }
    }
    cx.refresh_windows();
}

fn finish_error(cx: &mut App, message: impl Into<String>) {
    let shared = ensure_shared(cx);
    {
        let mut guard = lock_shared(&shared);
        guard.snapshot.error = Some(message.into());
        guard.snapshot.notice = None;
    }
    cx.refresh_windows();
}

/// 从窗口内输入框读取并添加/更新账号；token 立即清空，只经 `AccountManager` 写 keychain。
pub fn add_multi_account_from_inputs(cx: &mut App, window: &mut Window) {
    let Some(host_input) = multi_account_input_entity(INPUT_FIELD_HOST) else {
        finish_error(cx, "Host 输入框尚未初始化，请稍后重试");
        return;
    };
    let Some(login_input) = multi_account_input_entity(INPUT_FIELD_LOGIN) else {
        finish_error(cx, "Login 输入框尚未初始化，请稍后重试");
        return;
    };
    let Some(token_input) = multi_account_input_entity(INPUT_FIELD_TOKEN) else {
        finish_error(cx, "Token 输入框尚未初始化，请稍后重试");
        return;
    };

    let host_text = host_input.read(cx).value().to_string();
    let login_text = login_input.read(cx).value().trim().to_string();
    let raw_token = token_input.read(cx).value().to_string();

    // 先清空 token 输入框：后续无论成功或失败都不会把明文留在输入框里。
    token_input.update(cx, |input, cx| {
        input.set_value(SharedString::default(), window, cx)
    });

    if login_text.is_empty() {
        finish_error(cx, "请输入账号 login（不能为空）；token 输入框已清空");
        return;
    }
    let host_input_trimmed = host_text.trim();
    let host = match GitHubHost::parse(if host_input_trimmed.is_empty() {
        "github.com"
    } else {
        host_input_trimmed
    }) {
        Ok(host) => host,
        Err(err) => {
            finish_error(cx, format!("{}（token 输入框已清空）", err));
            return;
        }
    };
    let token = SecretToken::new(raw_token.trim());
    drop(raw_token);
    if token.is_empty() {
        drop(token);
        finish_error(cx, "请输入 GitHub token / PAT（不能为空）");
        return;
    }

    let result = with_manager(cx, |manager| {
        manager.add_account(&host, &login_text, &token)
    });
    match result {
        Ok(record) => {
            drop(token);
            // 成功后重置表单（host / login / token 全部清空），下次添加从干净占位开始。
            host_input.update(cx, |input, cx| {
                input.set_value(SharedString::default(), window, cx)
            });
            login_input.update(cx, |input, cx| {
                input.set_value(SharedString::default(), window, cx)
            });
            let shared = ensure_shared(cx);
            {
                let mut guard = lock_shared(&shared);
                guard
                    .check_requests
                    .remove(&account_key(&record.host, &record.login));
                guard.snapshot.error = None;
                guard.snapshot.notice = Some(format!(
                    "已添加/更新账号 {} / {}：token 只写入 OS keychain（account={}），界面只显示已配置/未配置",
                    record.host,
                    record.login,
                    record.keychain_account()
                ));
            }
            reload_rows(cx, &shared, true);
            {
                let mut guard = lock_shared(&shared);
                if let Some(row) = guard
                    .snapshot
                    .rows
                    .iter_mut()
                    .find(|row| row.host == record.host && row.login == record.login)
                {
                    row.connection =
                        default_connection(row.token_configured, row.token_status_error.as_deref());
                }
            }
            cx.refresh_windows();
        }
        Err(err) => {
            let safe = github::secret::redact_text(&err.to_string(), Some(&token));
            drop(token);
            finish_error(cx, safe);
        }
    }
}

/// 显式移除指定 host/login 的 keychain token 与索引记录。
pub fn remove_multi_account(cx: &mut App, host: &str, login: &str) {
    let parsed = match GitHubHost::parse(host) {
        Ok(host) => host,
        Err(err) => {
            finish_error(cx, err.to_string());
            return;
        }
    };
    match with_manager(cx, |manager| manager.remove_account(&parsed, login)) {
        Ok(removed) => {
            let shared = ensure_shared(cx);
            {
                let mut guard = lock_shared(&shared);
                guard.check_requests.remove(&account_key(host, login));
                guard.snapshot.error = None;
                guard.snapshot.notice = Some(if removed {
                    format!("已移除账号 {host}/{login}（keychain token 与索引记录已删除）")
                } else {
                    format!("索引中无 {host}/{login}；已确保对应 keychain token 删除")
                });
            }
            reload_rows(cx, &shared, true);
            cx.refresh_windows();
        }
        Err(err) => finish_error(cx, err.to_string()),
    }
}

/// 显式 Forget all：删除索引中全部账号的 keychain token 并写空索引。
pub fn forget_all_multi_accounts(cx: &mut App) {
    match with_manager(cx, |manager| manager.forget_all()) {
        Ok(count) => {
            let shared = ensure_shared(cx);
            {
                let mut guard = lock_shared(&shared);
                guard.check_requests.clear();
                guard.snapshot.error = None;
                guard.snapshot.notice = Some(format!(
                    "已忘记全部多账号凭据（Forget all）：删除 {count} 个账号的 keychain token 并写空索引"
                ));
            }
            reload_rows(cx, &shared, false);
            cx.refresh_windows();
        }
        Err(err) => finish_error(cx, err.to_string()),
    }
}

fn set_row_connection(
    shared: &Arc<Mutex<AccountCredentialsShared>>,
    host: &str,
    login: &str,
    status: AccountConnectionStatus,
) {
    let mut guard = lock_shared(shared);
    if let Some(row) = guard
        .snapshot
        .rows
        .iter_mut()
        .find(|row| row.host == host && row.login == login)
    {
        row.connection = status;
        guard.snapshot.seq = guard.snapshot.seq.wrapping_add(1);
    }
}

/// 显式在线「检查连接」（后台线程 GET /user；不自动触发、不写 settings）。
pub fn check_multi_account_connection(cx: &mut App, host: &str, login: &str) {
    let host = host.to_string();
    let login = login.to_string();
    let parsed_host = match GitHubHost::parse(&host) {
        Ok(host) => host,
        Err(err) => {
            let message = err.to_string();
            let shared = ensure_shared(cx);
            set_row_connection(
                &shared,
                &host,
                &login,
                AccountConnectionStatus::Error {
                    message: message.clone(),
                },
            );
            finish_error(cx, message);
            return;
        }
    };
    match with_manager(cx, |manager| {
        manager.load_account_token(&parsed_host, &login)
    }) {
        Ok(token_opt) => {
            let usable = token_opt.as_ref().is_some_and(|token| !token.is_empty());
            let Some(token) = token_opt.filter(|_| usable) else {
                let shared = ensure_shared(cx);
                set_row_connection(
                    &shared,
                    &host,
                    &login,
                    AccountConnectionStatus::NotConnected {
                        reason: "OS keychain 中无该账号 token".to_string(),
                    },
                );
                finish_error(
                    cx,
                    format!("未连接：{host}/{login} 的 OS keychain 中没有 token"),
                );
                return;
            };
            // token 非空：交给后台闭包执行 GET /user 后随闭包释放，绝不写入共享 UI 状态。
            let check_host = cx
                .try_global::<AccountCredentialsTestOverrides>()
                .and_then(|o| o.connection_host.clone())
                .unwrap_or(parsed_host);
            let key = account_key(&host, &login);
            let shared = ensure_shared(cx);
            let request_id = {
                let mut guard = lock_shared(&shared);
                guard.next_request = guard.next_request.wrapping_add(1);
                let request_id = guard.next_request;
                guard.check_requests.insert(key.clone(), request_id);
                if let Some(row) = guard
                    .snapshot
                    .rows
                    .iter_mut()
                    .find(|row| row.host == host && row.login == login)
                {
                    row.connection = AccountConnectionStatus::Checking;
                }
                guard.snapshot.error = None;
                guard.snapshot.seq = guard.snapshot.seq.wrapping_add(1);
                request_id
            };
            cx.refresh_windows();
            cx.spawn(async move |cx| {
                let outcome = cx
                    .background_executor()
                    .spawn(async move {
                        match github::validate_token(&check_host, token.clone()) {
                            Ok(user) => Ok(user),
                            Err(err) => {
                                Err(github::secret::redact_text(&err.to_string(), Some(&token)))
                            }
                        }
                    })
                    .await;
                cx.update(move |cx| {
                    {
                        let mut guard = lock_shared(&shared);
                        if guard.check_requests.get(&key).copied() != Some(request_id) {
                            return;
                        }
                        let status = match outcome {
                            Ok(user) if user.login.eq_ignore_ascii_case(&login) => {
                                AccountConnectionStatus::Connected {
                                    verified_login: user.login,
                                }
                            }
                            Ok(user) => AccountConnectionStatus::Error {
                                message: format!(
                                    "token 对应的账号为 {}，与所选 login {} 不一致",
                                    user.login, login
                                ),
                            },
                            Err(message) => AccountConnectionStatus::Error { message },
                        };
                        if let Some(row) = guard
                            .snapshot
                            .rows
                            .iter_mut()
                            .find(|row| row.host == host && row.login == login)
                        {
                            row.connection = status;
                        }
                        guard.snapshot.seq = guard.snapshot.seq.wrapping_add(1);
                    }
                    cx.refresh_windows();
                });
            })
            .detach();
        }
        Err(err) => {
            let message = err.to_string();
            let shared = ensure_shared(cx);
            set_row_connection(
                &shared,
                &host,
                &login,
                AccountConnectionStatus::Error {
                    message: message.clone(),
                },
            );
            finish_error(cx, message);
        }
    }
}

// ---------------------------------------------------------------------------
// GPUI 输入与页面项
// ---------------------------------------------------------------------------

struct AccountInputHolder {
    input: Entity<InputState>,
}

thread_local! {
    static MULTI_ACCOUNT_INPUT_WEAK: RefCell<HashMap<&'static str, WeakEntity<InputState>>> =
        RefCell::new(HashMap::new());
}

fn register_input_weak(field: &'static str, input: &Entity<InputState>) {
    MULTI_ACCOUNT_INPUT_WEAK.with(|map| {
        map.borrow_mut().insert(field, input.downgrade());
    });
}

/// 取当前窗口多账号输入框的真实 `InputState`（测试聚焦 + `window.input` 真实键入用）。
pub fn multi_account_input_entity(field: &str) -> Option<Entity<InputState>> {
    MULTI_ACCOUNT_INPUT_WEAK.with(|map| map.borrow().get(field).and_then(WeakEntity::upgrade))
}

/// Preferences → Accounts & Profiles 的「多账号凭据管理」分组。
pub fn multi_account_group() -> SettingGroup {
    SettingGroup::new()
        .title("多账号凭据管理（AccountManager · #126）")
        .description(
            "同一 host 可添加多个 login；token 只进 OS keychain（account=<host>/<login>），\
             github-accounts.json 索引只存 host/login/account_id，settings.json 不存多账号 token。",
        )
        .items([multi_account_overview_item(), multi_account_add_item()])
}

fn multi_account_overview_item() -> SettingItem {
    SettingItem::render(|_, window, cx| {
        ensure_window_accounts_loaded(window, cx);
        let snapshot = multi_account_snapshot(cx);
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let border = cx.theme().border;

        let mut column = v_flex().gap_2().w_full().child(
            h_flex()
                .gap_2()
                .flex_wrap()
                .items_center()
                .child(
                    Button::new("multi-account-refresh")
                        .label("刷新账号列表")
                        .small()
                        .outline()
                        .on_click(|_, _, cx: &mut App| refresh_multi_accounts(cx)),
                )
                .child(
                    Button::new("multi-account-forget-all")
                        .label("忘记全部账号（Forget all）")
                        .small()
                        .outline()
                        .on_click(|_, _, cx: &mut App| forget_all_multi_accounts(cx)),
                ),
        );

        let index_info = format!(
            "索引文件：{} · 共 {} 个账号（JSON 仅 host/login/account_id，不含 token）",
            snapshot
                .index_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| multi_account_index_path(cx).display().to_string()),
            snapshot.rows.len()
        );
        column = column.child(
            div()
                .id(ElementId::Name(SharedString::from(
                    "multi-account-index-info",
                )))
                .test_support()
                .aria_label(index_info.clone())
                .text_size(px(11.0))
                .text_color(muted)
                .whitespace_normal()
                .child(SharedString::from(index_info)),
        );

        if let Some(error) = &snapshot.list_error {
            let text = format!("账号索引读取错误（未覆盖原文件）：{error}");
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from(
                        "multi-account-list-error",
                    )))
                    .test_support()
                    .aria_label(text.clone())
                    .text_sm()
                    .text_color(rgb(0xef6e5e))
                    .whitespace_normal()
                    .child(SharedString::from(text)),
            );
        }
        if let Some(error) = &snapshot.error {
            let text = format!("多账号操作状态/错误：{error}");
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from("multi-account-error")))
                    .test_support()
                    .aria_label(text.clone())
                    .text_sm()
                    .text_color(rgb(0xef6e5e))
                    .whitespace_normal()
                    .child(SharedString::from(text)),
            );
        }
        if let Some(notice) = &snapshot.notice {
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from("multi-account-notice")))
                    .test_support()
                    .aria_label(notice.clone())
                    .text_sm()
                    .text_color(rgb(0x2fbf71))
                    .whitespace_normal()
                    .child(SharedString::from(notice.clone())),
            );
        }

        if snapshot.rows.is_empty() && snapshot.list_error.is_none() {
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from("multi-account-empty")))
                    .test_support()
                    .aria_label("尚未添加多账号凭据（索引为空）")
                    .text_sm()
                    .text_color(muted)
                    .child("尚未添加多账号凭据（索引为空）。可在下方添加 host / login 与 token。"),
            );
        }

        for row in snapshot.rows.iter().take(MAX_ACCOUNT_ROWS) {
            column = column.child(render_account_row(row, border, foreground, muted));
        }
        if snapshot.rows.len() > MAX_ACCOUNT_ROWS {
            column = column.child(div().text_size(px(11.0)).text_color(muted).child(
                SharedString::from(format!(
                    "… 其余 {} 个账号省略（仅展示前 {MAX_ACCOUNT_ROWS} 个）",
                    snapshot.rows.len() - MAX_ACCOUNT_ROWS
                )),
            ));
        }

        column.into_any_element()
    })
    .id("multi-account-overview-item")
    .keywords([
        "Accounts",
        "多账号",
        "AccountManager",
        "keychain",
        "Forget all",
    ])
}

fn render_account_row(
    row: &AccountRowView,
    border: gpui_kit::Hsla,
    foreground: gpui_kit::Hsla,
    muted: gpui_kit::Hsla,
) -> gpui_kit::AnyElement {
    let summary = row.summary_label();
    let token_status = row.token_status_label();
    let conn_status = row.connection.label();
    let host_for_check = row.host.clone();
    let login_for_check = row.login.clone();
    let host_for_remove = row.host.clone();
    let login_for_remove = row.login.clone();
    let checking = matches!(row.connection, AccountConnectionStatus::Checking);
    let token_color: gpui_kit::Hsla = if row.token_configured {
        rgb(0x2fbf71).into()
    } else {
        rgb(0xf0b44c).into()
    };
    let conn_color: gpui_kit::Hsla = if row.connection.is_connected() {
        rgb(0x2fbf71).into()
    } else {
        muted
    };

    let mut card = v_flex()
        .id(ElementId::Name(SharedString::from(account_row_dom_id(
            &row.host, &row.login,
        ))))
        .test_support()
        .aria_label(summary)
        .gap_1()
        .w_full()
        .px_2()
        .py_1()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .child(
            h_flex()
                .gap_2()
                .flex_wrap()
                .items_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(foreground)
                        .child(SharedString::from(format!("{} / {}", row.host, row.login))),
                )
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(
                            account_token_status_dom_id(&row.host, &row.login),
                        )))
                        .test_support()
                        .aria_label(token_status.clone())
                        .text_size(px(11.0))
                        .text_color(token_color)
                        .child(SharedString::from(token_status)),
                )
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(
                            account_connection_status_dom_id(&row.host, &row.login),
                        )))
                        .test_support()
                        .aria_label(conn_status.clone())
                        .text_size(px(11.0))
                        .text_color(conn_color)
                        .child(SharedString::from(conn_status)),
                ),
        );
    if let Some(err) = &row.token_status_error {
        card = card.child(
            div()
                .text_size(px(11.0))
                .text_color(rgb(0xef6e5e))
                .whitespace_normal()
                .child(SharedString::from(format!("keychain 读取错误：{err}"))),
        );
    }
    card = card.child(
        h_flex()
            .gap_2()
            .items_center()
            .child(
                Button::new(account_check_button_id(&row.host, &row.login))
                    .label("检查连接")
                    .small()
                    .outline()
                    .disabled(checking)
                    .on_click(move |_, _, cx: &mut App| {
                        check_multi_account_connection(cx, &host_for_check, &login_for_check);
                    }),
            )
            .child(
                Button::new(account_remove_button_id(&row.host, &row.login))
                    .label("移除账号")
                    .small()
                    .outline()
                    .on_click(move |_, _, cx: &mut App| {
                        remove_multi_account(cx, &host_for_remove, &login_for_remove);
                    }),
            ),
    );
    card.into_any_element()
}

fn multi_account_add_item() -> SettingItem {
    SettingItem::render(|_, window, cx| {
        ensure_window_accounts_loaded(window, cx);
        let muted = cx.theme().muted_foreground;

        let host_holder = window.use_keyed_state(
            "multi-account-host-input-state",
            cx,
            |window, cx| AccountInputHolder {
                input: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("github.com（留空默认；或 GHE host）")
                }),
            },
        );
        let login_holder = window.use_keyed_state(
            "multi-account-login-input-state",
            cx,
            |window, cx| AccountInputHolder {
                input: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("login（如 octocat；同 host 可多个）")
                }),
            },
        );
        let token_holder = window.use_keyed_state(
            "multi-account-token-input-state",
            cx,
            |window, cx| AccountInputHolder {
                input: cx.new(|cx| {
                    InputState::new(window, cx)
                        .masked(true)
                        .placeholder("Token / PAT（masked，保存后清空，只进 keychain）")
                }),
            },
        );
        let host_entity = host_holder.read(cx).input.clone();
        let login_entity = login_holder.read(cx).input.clone();
        let token_entity = token_holder.read(cx).input.clone();
        register_input_weak(INPUT_FIELD_HOST, &host_entity);
        register_input_weak(INPUT_FIELD_LOGIN, &login_entity);
        register_input_weak(INPUT_FIELD_TOKEN, &token_entity);

        v_flex()
            .gap_2()
            .w_full()
            .child(div().text_sm().child("添加 / 更新多账号（全部显式操作）"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .whitespace_normal()
                    .child(
                        "Host 支持 github.com 与 GHE；同一 host 可保存多个不同 login 的 token（keychain account 为 <host>/<login>）。\
                         添加只写 keychain 与多账号索引 JSON，不写 settings.json，也不自动发网络请求。",
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from("multi-account-host-input")))
                            .test_support()
                            .aria_label("多账号 Host 输入框")
                            .child(Input::new(&host_entity).w(px(300.0))),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from("multi-account-login-input")))
                            .test_support()
                            .aria_label("多账号 login 输入框")
                            .child(Input::new(&login_entity).w(px(240.0))),
                    ),
            )
            .child(
                div()
                    .id(ElementId::Name(SharedString::from("multi-account-token-input")))
                    .test_support()
                    .aria_label("多账号 Token 密码输入框（masked）")
                    .child(Input::new(&token_entity).w(px(440.0))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("multi-account-add")
                            .label("添加 / 更新账号到 keychain")
                            .small()
                            .outline()
                            .on_click(|_, window, cx: &mut App| {
                                add_multi_account_from_inputs(cx, window);
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(muted)
                            .child("输入框始终 masked(true)；点击后立即清空，界面从不回显 token 明文。"),
                    ),
            )
            .into_any_element()
    })
    .id("multi-account-add-item")
    .keywords(["添加账号", "token", "PAT", "host", "login", "keychain"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use github::MemoryTokenStore;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bosk-accounts-ui-unit-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn dom_id_helpers_are_unique_and_element_safe() {
        let a = account_row_dom_id("github.com", "octocat");
        let b = account_row_dom_id("ghe.example.com", "octocat");
        let c = account_row_dom_id("github.com", "octo cat");
        assert_ne!(a, b);
        assert_ne!(a, c);
        for id in [a, b, c] {
            assert!(id.starts_with("multi-account-row-"));
            assert!(
                id.chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
            );
        }
        assert_ne!(
            account_remove_button_id("github.com", "octocat"),
            account_check_button_id("github.com", "octocat")
        );
    }

    #[test]
    fn row_status_labels_cover_configured_unconfigured_and_connection_states() {
        let mut row = AccountRowView {
            host: "github.com".to_string(),
            login: "octocat".to_string(),
            account_id: Some(42),
            token_configured: true,
            token_status_error: None,
            connection: default_connection(true, None),
        };
        assert_eq!(row.token_status_label(), "Token：已配置");
        assert!(row.connection.label().starts_with("未连接"));
        row.token_configured = false;
        assert_eq!(row.token_status_label(), "Token：未配置");
        assert_eq!(
            AccountConnectionStatus::Connected {
                verified_login: "octocat".to_string()
            }
            .label(),
            "已连接：octocat（GET /user 已验证）"
        );
        assert!(
            AccountConnectionStatus::Error {
                message: "HTTP 401".to_string()
            }
            .label()
            .contains("连接错误")
        );
    }

    #[test]
    fn real_manager_index_and_reload_never_expose_token_and_track_external_store_delete() {
        const SECRET: &str = "ghp_unit_secret_value_must_not_leak_98765";
        let dir = temp_dir("manager");
        let index_path = dir.join("github-accounts.json");
        let store = MemoryTokenStore::new();
        {
            let manager = AccountManager::new(&store, &index_path);
            let gh = GitHubHost::github_com();
            manager
                .add_account(&gh, "octocat", &SecretToken::new(SECRET))
                .unwrap();
            let (rows, list_error) = reload_rows_with_manager(&manager, &[], true);
            assert!(list_error.is_none(), "{list_error:?}");
            assert_eq!(rows.len(), 1);
            assert!(rows[0].token_configured);
            assert_eq!(rows[0].token_status_label(), "Token：已配置");
            assert!(!format!("{rows:?}").contains(SECRET));

            let records = manager.list_accounts().unwrap();
            store
                .delete(
                    github::GITHUB_KEYCHAIN_SERVICE,
                    &records[0].keychain_account(),
                )
                .unwrap();
            let (rows_after, _) = reload_rows_with_manager(&manager, &rows, true);
            assert!(!rows_after[0].token_configured);
            assert_eq!(rows_after[0].token_status_label(), "Token：未配置");
        }
        let json_text = std::fs::read_to_string(&index_path).unwrap();
        assert!(!json_text.contains(SECRET), "索引 JSON 绝不能含 token 明文");
        let parsed: serde_json::Value = serde_json::from_str(&json_text).unwrap();
        for account in parsed["accounts"].as_array().unwrap() {
            let obj = account.as_object().unwrap();
            for key in obj.keys() {
                assert!(matches!(key.as_str(), "host" | "login" | "account_id"));
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
