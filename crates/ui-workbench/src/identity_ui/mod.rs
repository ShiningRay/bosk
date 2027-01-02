//! 多身份管理 UI（issue #92 / docs/plan.md §10.16，需求⑭ 的 UI 部分）。
//!
//! 本模块是 `crates/identity`（#70）的 UI 适配层：所有解析优先级、目录/remote
//! 规则匹配、仓库显式绑定、SSH key 检查、includeIf 生成与 repo-local 同步计划
//! **一律调用 `identity` 的公开 API**，不在 UI 层重写解析逻辑。
//!
//! 落点：
//! - Preferences → Identities（[`page::identity_page`]）：profile 增删改、默认
//!   profile、目录规则（glob → profile）、remote URL 规则（pattern → profile）、
//!   SSH key 扫描（`~/.ssh/*.pub` 或路径输入）+ `check_ssh_key` 警告、显式开关
//!   「同步到 git config」与 includeIf plan 预览 / 显式 apply / revert；
//! - Preferences → Repository → Identity（[`page::repo_identity_item`]）：当前
//!   仓库生效身份 + 来源（显式绑定 / 目录规则 / remote 规则 / 默认 profile）、
//!   显式绑定 / 解绑（写 `<repo>/.git/bosk-settings.json`，合并写入）、
//!   `git config --show-origin` 生效值对照、repo-local `git config --local`
//!   plan / apply / revert；
//! - Workbench 标签/状态栏（[`active_identity_display`]）：跟随活动标签仓库显示
//!   resolved identity 名称与来源，切标签刷新；新打开仓库命中目录/remote 规则
//!   时自动套用并提示（`workspace_notice`）。
//!
//! 安全红线：identities.json / 仓库绑定只含 profile 元数据与 key **路径**，绝不
//! 保存私钥内容或 passphrase；默认（显式开关关闭时）不写任何 git config。

pub mod page;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use gpui_kit::{App, Global};
use serde_json::json;

use identity::{
    ConfigLoadIssue, DirRule, GitConfigRevertPlan, GitConfigSyncPlan, GitSyncPaths, HostAccount,
    IdentityConfig, IdentityProfile, IdentityStore, RemoteRule, RepoBindingPlan,
    RepoLocalSettingPlan, RepoLocalSyncPlan, ResolveContext, ResolveSource, ResolvedIdentity,
    SigningConfig, SigningFormat as IdentitySigningFormat, apply_include_if_sync,
    apply_repo_local_sync, check_ssh_key, clear_repo_binding, collect_remote_urls,
    is_valid_profile_id, load_repo_binding, plan_include_if_revert, plan_include_if_sync,
    plan_repo_local_sync, revert_include_if_sync, write_repo_binding,
};

use crate::preferences::SettingsGlobal;
use crate::settings::keys;

/// 读取 `git config --show-origin --get-regexp` 时过滤的键（user 身份 + sshCommand
/// + includeIf 条件包含块）。
pub const GIT_CONFIG_KEY_PATTERN: &str = "^(user\\.(name|email)|core\\.sshcommand|includeif\\..*)$";

/// 同步开关未开启时的统一提示（默认不写 git config）。
pub const SYNC_DISABLED_MESSAGE: &str = "同步到 git config 未开启（默认关闭）：请先在 Preferences → Identities 打开「同步到 git config」开关，再预览并显式 apply。";

// ---------------------------------------------------------------------------
// 测试 / 隔离覆盖（生产不设置 → 走真实环境）
// ---------------------------------------------------------------------------

/// 测试用覆盖（全局注册于 `App`）：隔离 home、全局 gitconfig 与 identities 目录，
/// 避免触碰真实用户 `~/.gitconfig` / `~/.ssh` / `~/.config/bosk`。
#[derive(Debug, Clone, Default)]
pub struct IdentityTestOverrides {
    /// 覆盖 `~` 展开基准（目录规则 `~/...`、SSH key 路径、sync paths）。
    pub home_dir: Option<PathBuf>,
    /// 覆盖 `GIT_CONFIG_GLOBAL`（includeIf 同步与 `git config --show-origin`）。
    pub git_config_global: Option<PathBuf>,
    /// 覆盖生成的 profile gitconfig 目录（默认 `<home>/.config/bosk/identities`）。
    pub identities_dir: Option<PathBuf>,
    /// 覆盖 `~/.ssh` 扫描目录。
    pub ssh_dir: Option<PathBuf>,
}

impl Global for IdentityTestOverrides {}

/// 当前生效的覆盖（生产为 `None`）。
pub fn current_overrides(cx: &App) -> Option<IdentityTestOverrides> {
    cx.try_global::<IdentityTestOverrides>().cloned()
}

/// 当前 home 目录（优先测试覆盖，其次 `HOME`/`USERPROFILE`）。
pub fn current_home_dir(cx: &App) -> Option<PathBuf> {
    current_overrides(cx)
        .and_then(|o| o.home_dir)
        .or_else(identity::default_home_dir)
}

/// 当前 `~/.ssh` 目录（优先测试覆盖）。
pub fn current_ssh_dir(cx: &App) -> PathBuf {
    if let Some(dir) = current_overrides(cx).and_then(|o| o.ssh_dir) {
        return dir;
    }
    current_home_dir(cx)
        .map(|home| home.join(".ssh"))
        .unwrap_or_else(|| PathBuf::from(".ssh"))
}

/// 当前状态目录（`--state-dir` / 应用数据目录下 `bosk/`）。
pub fn current_state_dir(cx: &App) -> Option<PathBuf> {
    cx.try_global::<SettingsGlobal>()
        .map(|global| global.store.state_dir().to_path_buf())
        .or_else(crate::state::default_state_dir)
}

/// 当前仓库（Preferences → Repository 的作用对象，由 Workbench 活动标签同步）。
pub fn current_repo_path(cx: &App) -> Option<PathBuf> {
    cx.try_global::<SettingsGlobal>()
        .and_then(|global| global.store.repo_path().map(Path::to_path_buf))
}

// ---------------------------------------------------------------------------
// 纯逻辑：显示名 / 来源标签 / 路径展开
// ---------------------------------------------------------------------------

/// profile 显示名（`name` 为空时回退到 `id`）。
pub fn profile_display_name(profile: &IdentityProfile) -> String {
    let name = profile.name.trim();
    if name.is_empty() {
        profile.id.clone()
    } else {
        name.to_string()
    }
}

/// 解析来源的中文展示标签。
pub fn source_label(source: ResolveSource) -> &'static str {
    match source {
        ResolveSource::RepoExplicit => "仓库显式绑定",
        ResolveSource::DirRule => "目录规则",
        ResolveSource::RemoteRule => "remote 规则",
        ResolveSource::Default => "默认 profile",
    }
}

/// 展开 `~` / `~/...`（Windows 也接受 `~\...`）；无法展开时按字面返回。
pub fn expand_tilde_path(text: &str, home: Option<&Path>) -> PathBuf {
    let trimmed = text.trim();
    if trimmed == "~"
        && let Some(home) = home
    {
        return home.to_path_buf();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = home
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

// ---------------------------------------------------------------------------
// 纯逻辑：仓库解析视图（显式绑定 > 目录规则 > remote 规则 > 默认）
// ---------------------------------------------------------------------------

/// 解析结果视图（profile 元数据 + 来源）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedIdentityView {
    pub profile_id: String,
    pub display_name: String,
    pub user_name: String,
    pub user_email: String,
    pub ssh_key: Option<PathBuf>,
    pub ssh_command: Option<String>,
    pub source: ResolveSource,
}

impl ResolvedIdentityView {
    pub fn from_resolved(resolved: &ResolvedIdentity) -> Self {
        let profile = &resolved.profile;
        Self {
            profile_id: profile.id.clone(),
            display_name: profile_display_name(profile),
            user_name: profile.user_name.clone(),
            user_email: profile.user_email.clone(),
            ssh_key: profile.ssh_key.clone(),
            ssh_command: profile.ssh_command(),
            source: resolved.source,
        }
    }

    /// 来源中文标签。
    pub fn source_label(&self) -> &'static str {
        source_label(self.source)
    }

    /// 来源稳定标识（与 `ResolveSource::as_str` 一致）。
    pub fn source_key(&self) -> &'static str {
        self.source.as_str()
    }
}

/// 仓库身份面板视图（生效身份 + 来源 + 绑定原始信息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoIdentityView {
    pub repo_path: PathBuf,
    pub binding_file: PathBuf,
    pub explicit_binding: Option<String>,
    pub binding_issue: Option<String>,
    pub remote_urls: Vec<String>,
    pub resolved: Option<ResolvedIdentityView>,
}

impl RepoIdentityView {
    /// 面板可读摘要（同时作为 aria_label 供集成测试读取）。
    pub fn summary(&self) -> String {
        match &self.resolved {
            Some(resolved) => format!(
                "生效身份：{}（{}） · 来源：{}",
                resolved.display_name,
                resolved.profile_id,
                resolved.source_label()
            ),
            None => "生效身份：无（无显式绑定、无规则命中、未配置默认 profile）".to_string(),
        }
    }
}

/// 构造解析上下文：显式绑定读 `.git/bosk-settings.json`，remote URL 经
/// `identity::collect_remote_urls` 收集；不在此处重写解析优先级。
pub fn build_resolve_context(repo: &Path, home: Option<&Path>) -> ResolveContext {
    let loaded = load_repo_binding(repo);
    let explicit = if loaded.issue.is_none() {
        loaded.profile_id
    } else {
        None
    };
    let remote_urls = collect_remote_urls(repo).unwrap_or_default();
    let mut context = ResolveContext::new(repo).with_remote_urls(remote_urls);
    if let Some(profile_id) = explicit {
        context = context.with_explicit_profile(profile_id);
    }
    if let Some(home) = home {
        context = context.with_home_dir(home);
    }
    context
}

/// 计算仓库身份面板视图（只读；不改任何文件）。
pub fn build_repo_identity_view(
    config: &IdentityConfig,
    repo: &Path,
    home: Option<&Path>,
) -> RepoIdentityView {
    let loaded = load_repo_binding(repo);
    let binding_issue = loaded.issue.as_ref().map(ToString::to_string);
    let explicit_binding = if loaded.issue.is_none() {
        loaded.profile_id
    } else {
        None
    };
    let remote_urls = collect_remote_urls(repo).unwrap_or_default();
    let mut context = ResolveContext::new(repo).with_remote_urls(remote_urls.clone());
    if let Some(profile_id) = explicit_binding.clone() {
        context = context.with_explicit_profile(profile_id);
    }
    if let Some(home) = home {
        context = context.with_home_dir(home);
    }
    let resolved = config
        .resolve(&context)
        .map(|resolved| ResolvedIdentityView::from_resolved(&resolved));
    RepoIdentityView {
        repo_path: repo.to_path_buf(),
        binding_file: identity::repo_settings_file(repo),
        explicit_binding,
        binding_issue,
        remote_urls,
        resolved,
    }
}

/// Workbench 状态栏/标签显示用的活动标签身份摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveIdentityDisplay {
    pub repo_path: PathBuf,
    pub profile_id: Option<String>,
    pub display_name: Option<String>,
    pub source: Option<ResolveSource>,
}

impl ActiveIdentityDisplay {
    /// 状态栏/标签文案：有解析结果显示 `Identity: <name>（<来源>）`，
    /// 无绑定/无默认显示 `Identity: 未配置`。
    pub fn status_label(&self) -> String {
        match (&self.display_name, self.source) {
            (Some(name), Some(source)) => format!("Identity: {name}（{}）", source_label(source)),
            _ => "Identity: 未配置".to_string(),
        }
    }

    /// 是否由目录规则或 remote 规则自动套用（新打开仓库时提示用）。
    pub fn is_rule_applied(&self) -> bool {
        matches!(
            self.source,
            Some(ResolveSource::DirRule | ResolveSource::RemoteRule)
        )
    }

    /// 自动套用提示（仅目录规则 / remote 规则命中时返回）。
    pub fn auto_apply_notice(&self) -> Option<String> {
        if !self.is_rule_applied() {
            return None;
        }
        let source = self.source?;
        let name = self.display_name.as_deref().unwrap_or("?");
        let id = self.profile_id.as_deref().unwrap_or("?");
        Some(format!(
            "已按{}自动套用身份：{name}（{id}）",
            source_label(source)
        ))
    }
}

/// 从配置解析某仓库的活动身份显示（multi-tab 切换时每个标签独立解析）。
pub fn active_identity_display(
    config: &IdentityConfig,
    repo: &Path,
    home: Option<&Path>,
) -> ActiveIdentityDisplay {
    let view = build_repo_identity_view(config, repo, home);
    match view.resolved {
        Some(resolved) => ActiveIdentityDisplay {
            repo_path: repo.to_path_buf(),
            profile_id: Some(resolved.profile_id),
            display_name: Some(resolved.display_name),
            source: Some(resolved.source),
        },
        None => ActiveIdentityDisplay {
            repo_path: repo.to_path_buf(),
            profile_id: None,
            display_name: None,
            source: None,
        },
    }
}

// ---------------------------------------------------------------------------
// 纯逻辑：git config --show-origin 生效值读取与对照
// ---------------------------------------------------------------------------

/// `git config --show-origin --get-regexp` 解析出的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitConfigEntry {
    /// 来源（如 `file:C:/Users/x/.gitconfig`、`file:.git/config`）。
    pub origin: String,
    /// 小写键名（如 `user.email`、`core.sshcommand`）。
    pub key: String,
    /// 值（保留空格）。
    pub value: String,
}

impl GitConfigEntry {
    /// 展示行：`key = value  [origin]`。
    pub fn display_line(&self) -> String {
        format!("{} = {}  [{}]", self.key, self.value, self.origin)
    }
}

/// 解析 `git config --show-origin --get-regexp` 的 stdout（每行 `origin\tkey value`）。
pub fn parse_show_origin_output(output: &str) -> Vec<GitConfigEntry> {
    let mut entries = Vec::new();
    for line in output.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some((origin, rest)) = line.split_once('\t') else {
            continue;
        };
        let (key, value) = match rest.split_once(' ') {
            Some((key, value)) => (key.to_string(), value.to_string()),
            None => (rest.to_string(), String::new()),
        };
        entries.push(GitConfigEntry {
            origin: origin.to_string(),
            key,
            value,
        });
    }
    entries
}

/// 生效值（同一键多条时最后一条胜出，与 git 读取顺序一致）。
pub fn effective_git_config_value<'a>(entries: &'a [GitConfigEntry], key: &str) -> Option<&'a str> {
    entries
        .iter()
        .rev()
        .find(|entry| entry.key.eq_ignore_ascii_case(key))
        .map(|entry| entry.value.as_str())
}

/// 从覆盖项生成 git 子进程环境（隔离测试的 `GIT_CONFIG_GLOBAL` / `HOME`）。
pub fn git_override_env(overrides: Option<&IdentityTestOverrides>) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Some(overrides) = overrides {
        env.push(("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()));
        env.push(("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()));
        if let Some(global) = &overrides.git_config_global {
            env.push((
                "GIT_CONFIG_GLOBAL".to_string(),
                global.to_string_lossy().into_owned(),
            ));
        }
        if let Some(home) = &overrides.home_dir {
            let text = home.to_string_lossy().into_owned();
            env.push(("HOME".to_string(), text.clone()));
            env.push(("USERPROFILE".to_string(), text));
        }
    }
    env
}

/// 读取仓库生效的 git config 关键键（`--show-origin`），带环境隔离参数。
pub fn read_effective_git_config(
    repo: &Path,
    env: &[(String, String)],
) -> Result<Vec<GitConfigEntry>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "config",
            "--show-origin",
            "--get-regexp",
            GIT_CONFIG_KEY_PATTERN,
        ])
        .envs(
            env.iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )
        .output()
        .map_err(|err| format!("执行 git config --show-origin 失败：{err}"))?;
    if output.status.success() {
        Ok(parse_show_origin_output(&String::from_utf8_lossy(
            &output.stdout,
        )))
    } else if output.status.code() == Some(1) {
        // 没有任何匹配键。
        Ok(Vec::new())
    } else {
        Err(format!(
            "git config --show-origin 失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// 对照 git config 生效值与解析身份（逐项比较非空的 user.name / user.email）。
pub fn git_config_compare_summary(
    entries: &[GitConfigEntry],
    resolved: &ResolvedIdentityView,
) -> String {
    let mut compared = 0usize;
    let mut mismatches = Vec::new();
    for (key, expected) in [
        ("user.name", resolved.user_name.trim()),
        ("user.email", resolved.user_email.trim()),
    ] {
        if expected.is_empty() {
            continue;
        }
        compared += 1;
        match effective_git_config_value(entries, key) {
            Some(actual) if actual == expected => {}
            Some(actual) => mismatches.push(format!("{key}: git config={actual}，身份={expected}")),
            None => mismatches.push(format!("{key}: git config 未设置，身份={expected}")),
        }
    }
    if compared == 0 {
        "生效身份未填写 user.name / user.email，无法与 git config 对照".to_string()
    } else if mismatches.is_empty() {
        format!("git config 与生效身份一致（已核对 {compared} 项）")
    } else {
        format!("git config 与生效身份不一致：{}", mismatches.join("；"))
    }
}

// ---------------------------------------------------------------------------
// 纯逻辑：SSH key 扫描（~/.ssh/*.pub）与 check_ssh_key 检查提示
// ---------------------------------------------------------------------------

/// `~/.ssh/*.pub` 扫描出的一个可选 key（公钥 → 推导出的私钥路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshKeyOption {
    pub public_path: PathBuf,
    pub private_path: PathBuf,
}

impl SshKeyOption {
    pub fn label(&self) -> String {
        format!(
            "{} → 私钥 {}",
            self.public_path.display(),
            self.private_path.display()
        )
    }
}

/// 扫描 `ssh_dir` 下的 `*.pub` 公钥，并从文件名推导同目录私钥路径。
pub fn scan_ssh_keys(ssh_dir: &Path) -> Result<Vec<SshKeyOption>, String> {
    let entries = fs::read_dir(ssh_dir)
        .map_err(|err| format!("无法读取 SSH 目录 {}：{err}", ssh_dir.display()))?;
    let mut options = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let is_pub = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pub"));
        if !is_pub {
            continue;
        }
        let private_name = file_name
            .strip_suffix(".pub")
            .or_else(|| file_name.strip_suffix(".PUB"))
            .unwrap_or(&file_name)
            .to_string();
        options.push(SshKeyOption {
            public_path: path.clone(),
            private_path: path.with_file_name(private_name),
        });
    }
    options.sort_by(|a, b| a.public_path.cmp(&b.public_path));
    Ok(options)
}

/// SSH key 检查提示视图（基于 `identity::check_ssh_key`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshKeyCheckView {
    pub path: PathBuf,
    pub exists: bool,
    pub is_file: bool,
    pub usable: bool,
    pub permissions_checked: bool,
    pub permissions_ok: Option<bool>,
    /// 问题警告（缺失 / 非常规文件 / Unix 权限过宽 / 不可读）。
    pub warning: Option<String>,
    /// 平台说明（Windows 跳过 POSIX 权限检查）。
    pub info: Option<String>,
}

impl SshKeyCheckView {
    /// 可读提示（aria_label / UI 文本）。
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        match &self.warning {
            Some(warning) => parts.push(format!("警告：{warning}")),
            None if self.usable => parts.push(format!("SSH key 可用：{}", self.path.display())),
            None => {}
        }
        if let Some(info) = &self.info {
            parts.push(info.clone());
        }
        parts.join(" · ")
    }
}

/// 对路径输入做 `~` 展开 + `check_ssh_key`；空路径返回 `None`（跟随系统 ssh）。
pub fn ssh_key_check_view(raw: &str, home: Option<&Path>) -> Option<SshKeyCheckView> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = expand_tilde_path(trimmed, home);
    let check = check_ssh_key(&path);
    let warning = if check.issues.is_empty() {
        None
    } else {
        Some(
            check
                .issues
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("；"),
        )
    };
    let info = check.permission_note().map(|note| format!("说明：{note}"));
    Some(SshKeyCheckView {
        path,
        exists: check.exists,
        is_file: check.is_file,
        usable: check.usable(),
        permissions_checked: check.permissions_checked,
        permissions_ok: check.permissions_ok,
        warning,
        info,
    })
}

/// 对已保存 profile 的 SSH key 生成一行提示（未设 key 返回 `None`）。
pub fn profile_ssh_key_feedback(
    profile: &IdentityProfile,
    home: Option<&Path>,
) -> Option<SshKeyCheckView> {
    let key = profile.ssh_key.as_ref()?;
    ssh_key_check_view(&key.to_string_lossy(), home)
}

// ---------------------------------------------------------------------------
// Profile 编辑草稿
// ---------------------------------------------------------------------------

/// 编辑中的 profile 字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileField {
    Id,
    Name,
    UserName,
    UserEmail,
    SshKey,
    Host,
    HostLogin,
    SigningKey,
}

/// Profile 编辑表单草稿（新建或编辑已有 profile）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProfileDraft {
    /// 编辑已有 profile 时的原 id（`None` 表示新建；已有 profile 的 id 不可改）。
    pub original_id: Option<String>,
    pub id: String,
    pub name: String,
    pub user_name: String,
    pub user_email: String,
    pub ssh_key: String,
    pub host: String,
    pub host_login: String,
    pub signing_format: Option<IdentitySigningFormat>,
    pub signing_key: String,
    pub credential_account: Option<String>,
}

impl ProfileDraft {
    pub fn from_profile(profile: &IdentityProfile) -> Self {
        Self {
            original_id: Some(profile.id.clone()),
            id: profile.id.clone(),
            name: profile.name.clone(),
            user_name: profile.user_name.clone(),
            user_email: profile.user_email.clone(),
            ssh_key: profile
                .ssh_key
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            host: profile
                .host_account
                .as_ref()
                .map(|account| account.host.clone())
                .unwrap_or_default(),
            host_login: profile
                .host_account
                .as_ref()
                .map(|account| account.login.clone())
                .unwrap_or_default(),
            signing_format: profile.signing.as_ref().map(|signing| signing.format),
            signing_key: profile
                .signing
                .as_ref()
                .and_then(|signing| signing.key.clone())
                .unwrap_or_default(),
            credential_account: profile.credential_account.clone(),
        }
    }

    /// 校验并转成 [`IdentityProfile`]（`~` 路径按 `home` 展开）。
    pub fn to_profile(&self, home: Option<&Path>) -> Result<IdentityProfile, String> {
        let id = self
            .original_id
            .clone()
            .unwrap_or_else(|| self.id.trim().to_string());
        if !is_valid_profile_id(&id) {
            return Err(format!(
                "profile id 无效：{id:?}（只能包含 ASCII 字母、数字、. _ -，且不能为空）"
            ));
        }
        let host = self.host.trim();
        let login = self.host_login.trim();
        let host_account = if host.is_empty() && login.is_empty() {
            None
        } else if host.is_empty() || login.is_empty() {
            return Err("host 账号需同时填写 host 与 login（或都留空）".to_string());
        } else {
            Some(HostAccount::new(host, login))
        };
        let ssh_key = {
            let raw = self.ssh_key.trim();
            if raw.is_empty() {
                None
            } else {
                Some(expand_tilde_path(raw, home))
            }
        };
        let signing = self.signing_format.map(|format| {
            let key = self.signing_key.trim();
            SigningConfig::new(
                format,
                if key.is_empty() {
                    None
                } else {
                    Some(key.to_string())
                },
            )
        });
        Ok(IdentityProfile {
            id,
            name: self.name.trim().to_string(),
            user_name: self.user_name.trim().to_string(),
            user_email: self.user_email.trim().to_string(),
            signing,
            ssh_key,
            host_account,
            credential_account: self.credential_account.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// 规则草稿 / 规则操作类型
// ---------------------------------------------------------------------------

/// 规则类型（目录规则 / remote URL 规则）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleKind {
    Dir,
    Remote,
}

impl RuleKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Dir => "目录规则",
            Self::Remote => "remote 规则",
        }
    }
}

// ---------------------------------------------------------------------------
// 显式同步视图（includeIf 全局同步 + repo-local 同步）
// ---------------------------------------------------------------------------

/// includeIf 同步预览行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPreviewRow {
    pub file: PathBuf,
    pub section: String,
    pub key: String,
    pub value: String,
}

impl SyncPreviewRow {
    /// `file · section.key = value`。
    pub fn description(&self) -> String {
        format!(
            "{} · {}.{} = {}",
            self.file.display(),
            self.section,
            self.key,
            self.value
        )
    }
}

/// includeIf 同步 plan 的 UI 视图（预览 / 已应用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeIfSyncUi {
    /// 生成该 plan 时用户输入的目录（原样保留，供 apply/revert 复用）。
    pub dir_input: String,
    pub profile_id: String,
    pub gitdir: String,
    pub profile_file: PathBuf,
    pub global_gitconfig: PathBuf,
    pub profile_file_contents: String,
    pub include_if_block: String,
    pub files: Vec<PathBuf>,
    pub rows: Vec<SyncPreviewRow>,
    pub applied: bool,
}

impl IncludeIfSyncUi {
    pub fn from_plan(plan: &GitConfigSyncPlan, dir_input: &str, applied: bool) -> Self {
        let rows = plan
            .settings
            .iter()
            .map(|setting| SyncPreviewRow {
                file: setting.file.clone(),
                section: setting.section.clone(),
                key: setting.key.clone(),
                value: setting.value.clone(),
            })
            .collect();
        Self {
            dir_input: dir_input.to_string(),
            profile_id: plan.profile_id.clone(),
            gitdir: plan.gitdir.clone(),
            profile_file: plan.profile_file.clone(),
            global_gitconfig: plan.global_gitconfig.clone(),
            profile_file_contents: plan.profile_file_contents.clone(),
            include_if_block: plan.include_if_block.clone(),
            files: plan.files.clone(),
            rows,
            applied,
        }
    }

    /// 是否将产生/已产生文件变化。
    pub fn changed(&self) -> bool {
        !self.files.is_empty()
    }

    /// 摘要文案（aria_label）。
    pub fn summary(&self) -> String {
        let action = if self.applied {
            "已应用"
        } else {
            "将修改"
        };
        if self.files.is_empty() {
            if self.applied {
                format!(
                    "已应用 includeIf 同步（profile={}，gitdir={}）：无文件变化（已是最新）",
                    self.profile_id, self.gitdir
                )
            } else {
                format!(
                    "无需修改（profile={}，gitdir={}）：文件与键值已是最新",
                    self.profile_id, self.gitdir
                )
            }
        } else {
            format!(
                "{action} {} 个文件 · {} 条键值（profile={}，gitdir={}）",
                self.files.len(),
                self.rows.len(),
                self.profile_id,
                self.gitdir
            )
        }
    }
}

/// includeIf revert plan 的 UI 视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeIfRevertUi {
    pub dir_input: String,
    pub profile_id: String,
    pub gitdir: String,
    pub global_gitconfig: PathBuf,
    pub global_gitconfig_changed: bool,
    pub profile_file: PathBuf,
    pub profile_file_removed: bool,
    pub files: Vec<PathBuf>,
    pub applied: bool,
}

impl IncludeIfRevertUi {
    pub fn from_plan(plan: &GitConfigRevertPlan, dir_input: &str, applied: bool) -> Self {
        Self {
            dir_input: dir_input.to_string(),
            profile_id: plan.profile_id.clone(),
            gitdir: plan.gitdir.clone(),
            global_gitconfig: plan.global_gitconfig.clone(),
            global_gitconfig_changed: plan.global_gitconfig_changed,
            profile_file: plan.profile_file.clone(),
            profile_file_removed: plan.profile_file_removed,
            files: plan.files.clone(),
            applied,
        }
    }

    /// 摘要文案（aria_label）。
    pub fn summary(&self) -> String {
        if self.files.is_empty() {
            format!(
                "无需回退：未找到 profile={} gitdir={} 的 Bosk 同步块",
                self.profile_id, self.gitdir
            )
        } else {
            let mut parts = Vec::new();
            if self.global_gitconfig_changed {
                parts.push(format!(
                    "修改 {}（移除 Bosk includeIf 标记块）",
                    self.global_gitconfig.display()
                ));
            }
            if self.profile_file_removed {
                parts.push(format!("删除 {}", self.profile_file.display()));
            }
            format!(
                "将回退：{}（profile={}，gitdir={}）",
                parts.join("；"),
                self.profile_id,
                self.gitdir
            )
        }
    }
}

/// repo-local 同步单条设置视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoLocalSettingUi {
    pub key: String,
    pub previous: Option<String>,
    pub value: String,
    pub changed: bool,
}

impl RepoLocalSettingUi {
    pub fn description(&self) -> String {
        let previous = self
            .previous
            .as_deref()
            .map(str::to_string)
            .unwrap_or_else(|| "(未设置)".to_string());
        let changed = if self.changed {
            "将修改"
        } else {
            "无变化"
        };
        format!("{}: {} → {}（{changed}）", self.key, previous, self.value)
    }
}

/// repo-local（`git config --local`）同步 plan 的 UI 视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoLocalSyncUi {
    pub repo_root: PathBuf,
    pub profile_id: String,
    pub settings: Vec<RepoLocalSettingUi>,
    pub applied: bool,
}

impl RepoLocalSyncUi {
    pub fn from_plan(plan: &RepoLocalSyncPlan, profile_id: &str, applied: bool) -> Self {
        Self {
            repo_root: plan.repo_root.clone(),
            profile_id: profile_id.to_string(),
            settings: plan
                .settings
                .iter()
                .map(RepoLocalSettingUi::from_plan)
                .collect(),
            applied,
        }
    }

    pub fn changed(&self) -> bool {
        self.settings.iter().any(|setting| setting.changed)
    }

    pub fn summary(&self) -> String {
        let action = if self.applied {
            "已写入"
        } else {
            "将写入"
        };
        if self.settings.iter().all(|setting| !setting.changed) {
            format!(
                "仓库本地 git config（--local）无改动（profile={}）",
                self.profile_id
            )
        } else {
            format!(
                "{action} {} 项仓库本地 git config（--local，profile={}）：{}",
                self.settings
                    .iter()
                    .filter(|setting| setting.changed)
                    .count(),
                self.profile_id,
                self.settings
                    .iter()
                    .map(RepoLocalSettingUi::description)
                    .collect::<Vec<_>>()
                    .join("；")
            )
        }
    }
}

impl RepoLocalSettingUi {
    fn from_plan(setting: &RepoLocalSettingPlan) -> Self {
        Self {
            key: setting.key.clone(),
            previous: setting.previous.clone(),
            value: setting.value.clone(),
            changed: setting.changed,
        }
    }
}

fn read_local_git_value(repo: &Path, key: &str) -> Result<Option<String>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["config", "--local", "--get", key])
        .output()
        .map_err(|err| format!("执行 git config --local --get {key} 失败：{err}"))?;
    if output.status.success() {
        let mut value = String::from_utf8_lossy(&output.stdout).into_owned();
        while value.ends_with(['\r', '\n']) {
            value.pop();
        }
        Ok(Some(value))
    } else if output.status.code() == Some(1) {
        Ok(None)
    } else {
        Err(format!(
            "git config --local --get {key} 失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn run_local_git_config(repo: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|err| format!("执行 git config --local 失败：{err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git config --local 失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// 恢复 repo-local 设置到写入前的值（`previous=None` → 移除该键）。
/// 返回实际被恢复/移除的键列表；已与 previous 一致的键跳过。
pub fn revert_repo_local_settings(
    repo_root: &Path,
    settings: &[RepoLocalSettingUi],
) -> Result<Vec<String>, String> {
    let mut reverted = Vec::new();
    for setting in settings {
        let current = read_local_git_value(repo_root, &setting.key)?;
        if current == setting.previous {
            continue;
        }
        match &setting.previous {
            Some(previous) => {
                run_local_git_config(
                    repo_root,
                    &["config", "--local", "--replace-all", &setting.key, previous],
                )?;
            }
            None => {
                if current.is_some() {
                    run_local_git_config(
                        repo_root,
                        &["config", "--local", "--unset-all", &setting.key],
                    )?;
                }
            }
        }
        reverted.push(setting.key.clone());
    }
    Ok(reverted)
}

// ---------------------------------------------------------------------------
// 全局 UI 状态与读写动作
// ---------------------------------------------------------------------------

/// 仓库身份面板缓存（避免渲染时频繁 spawn git）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoPanelCache {
    pub repo_path: PathBuf,
    pub revision: u64,
    pub view: RepoIdentityView,
    pub git_entries: Vec<GitConfigEntry>,
    pub git_error: Option<String>,
}

/// Identities 页运行时状态（进程内；identities.json 持久化经 [`IdentityStore`]）。
#[derive(Debug, Clone, Default)]
pub struct IdentityUiState {
    pub loaded: bool,
    pub state_dir: Option<PathBuf>,
    pub config: IdentityConfig,
    pub load_issue: Option<String>,
    /// 任何配置 / 绑定 / 同步改动都会递增；Workbench 据此刷新活动标签身份。
    pub revision: u64,
    pub notice: Option<String>,
    pub error: Option<String>,
    // Profile 编辑器
    pub editor: Option<ProfileDraft>,
    // 规则草稿与编辑状态
    pub dir_pattern: String,
    pub dir_profile: String,
    pub editing_dir_rule: Option<usize>,
    pub remote_pattern: String,
    pub remote_profile: String,
    pub editing_remote_rule: Option<usize>,
    pub rule_error: Option<String>,
    // SSH key 扫描
    pub ssh_options: Vec<SshKeyOption>,
    pub ssh_scan_error: Option<String>,
    // includeIf 同步
    pub sync_profile: String,
    pub sync_dir: String,
    pub sync_plan: Option<IncludeIfSyncUi>,
    pub sync_revert_plan: Option<IncludeIfRevertUi>,
    pub sync_notice: Option<String>,
    pub sync_error: Option<String>,
    // Repository → Identity（绑定 + 生效 git config 对照缓存）
    pub repo_cache: Option<RepoPanelCache>,
    pub repo_notice: Option<String>,
    pub repo_error: Option<String>,
    // repo-local 同步
    pub local_plan: Option<RepoLocalSyncUi>,
    pub local_notice: Option<String>,
    pub local_error: Option<String>,
}

impl IdentityUiState {
    fn init_selections(&mut self) {
        let preferred = self
            .config
            .default_profile
            .clone()
            .filter(|id| self.config.profile_by_id(id).is_some())
            .or_else(|| self.config.profiles.first().map(|p| p.id.clone()))
            .unwrap_or_default();
        self.dir_profile = preferred.clone();
        self.remote_profile = preferred.clone();
        self.sync_profile = preferred;
    }

    fn ensure_selections(&mut self) {
        let preferred = self
            .config
            .default_profile
            .clone()
            .filter(|id| self.config.profile_by_id(id).is_some())
            .or_else(|| self.config.profiles.first().map(|p| p.id.clone()))
            .unwrap_or_default();
        if self.config.profile_by_id(&self.dir_profile).is_none() {
            self.dir_profile = preferred.clone();
        }
        if self.config.profile_by_id(&self.remote_profile).is_none() {
            self.remote_profile = preferred.clone();
        }
        if self.config.profile_by_id(&self.sync_profile).is_none() {
            self.sync_profile = preferred;
        }
    }

    fn persist(&mut self) -> Result<(), String> {
        let Some(dir) = self.state_dir.clone() else {
            return Err("无法确定状态目录，身份配置不会落盘".to_string());
        };
        IdentityStore::new(&dir)
            .save(&self.config)
            .map_err(|err| format!("保存 identities.json 失败：{err}"))?;
        self.revision = self.revision.wrapping_add(1);
        self.repo_cache = None;
        self.load_issue = None;
        Ok(())
    }
}

/// 挂到 `App` 上的身份 UI 运行时状态；首次访问时从 identities.json 懒加载。
#[derive(Default)]
pub struct IdentityUi {
    pub state: Arc<Mutex<IdentityUiState>>,
}

impl Global for IdentityUi {}

fn load_config_from(state_dir: Option<&Path>) -> (IdentityConfig, Option<String>) {
    let Some(dir) = state_dir else {
        return (
            IdentityConfig::default(),
            Some("无法确定状态目录：使用空的身份配置（不持久化）".to_string()),
        );
    };
    let loaded = IdentityStore::new(dir).load();
    let issue = match loaded.issue {
        None | Some(ConfigLoadIssue::Missing) => None,
        Some(other) => Some(other.to_string()),
    };
    (loaded.config, issue)
}

/// 从磁盘加载当前身份配置（Workbench 解析活动标签身份用；不依赖 UI 状态）。
pub fn current_identity_config(cx: &App) -> IdentityConfig {
    match current_state_dir(cx) {
        Some(dir) => IdentityStore::new(dir).load_config(),
        None => IdentityConfig::default(),
    }
}

/// 读取 `IdentityUi` 全局状态（若已初始化）；不触发加载。
fn with_identity_state<R>(cx: &mut App, update: impl FnOnce(&mut IdentityUiState) -> R) -> R {
    if !cx.has_global::<IdentityUi>() {
        cx.set_global(IdentityUi::default());
    }
    let needs_load = {
        let ui = cx.global::<IdentityUi>();
        let guard = ui.state.lock().expect("identity state mutex poisoned");
        !guard.loaded
    };
    if needs_load {
        let state_dir = current_state_dir(cx);
        let (config, issue) = load_config_from(state_dir.as_deref());
        {
            let ui = cx.global::<IdentityUi>();
            let mut guard = ui.state.lock().expect("identity state mutex poisoned");
            if !guard.loaded {
                guard.loaded = true;
                guard.state_dir = state_dir;
                guard.config = config;
                guard.load_issue = issue;
                guard.init_selections();
            }
        }
    }
    let state = cx.global::<IdentityUi>().state.clone();
    let mut guard = state.lock().expect("identity state mutex poisoned");
    update(&mut guard)
}

/// 当前身份 UI 修改代数（Workbench 后台泵检测到变化即刷新活动标签身份）。
pub fn identity_ui_revision(cx: &App) -> u64 {
    cx.try_global::<IdentityUi>()
        .and_then(|ui| ui.state.lock().ok().map(|guard| guard.revision))
        .unwrap_or(0)
}

/// 快照（同时确保已从 identities.json 加载）。测试/渲染用。
pub fn identity_snapshot(cx: &mut App) -> IdentityUiState {
    with_identity_state(cx, |state| state.clone())
}

/// 从 identities.json 重新加载配置（外部修改后手动刷新）。
pub fn identity_refresh(cx: &mut App) {
    let state_dir = current_state_dir(cx);
    let (config, issue) = load_config_from(state_dir.as_deref());
    with_identity_state(cx, |state| {
        state.state_dir = state_dir;
        state.config = config;
        state.load_issue = issue;
        state.ensure_selections();
        state.revision = state.revision.wrapping_add(1);
        state.repo_cache = None;
    });
    cx.refresh_windows();
}

/// 当前同步开关（默认 `false`：不写任何 git config）。
pub fn identity_sync_enabled(cx: &App) -> bool {
    cx.try_global::<SettingsGlobal>()
        .and_then(|global| global.store.resolve_value(keys::IDENTITY_SYNC_ENABLED))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// 显式切换「同步到 git config」开关（持久化到 `settings.json` 的 `identity.sync_enabled`）。
pub fn set_identity_sync_enabled(cx: &mut App, enabled: bool) {
    let result = if cx.has_global::<SettingsGlobal>() {
        cx.global_mut::<SettingsGlobal>()
            .store
            .set_user(keys::IDENTITY_SYNC_ENABLED, json!(enabled))
    } else {
        Ok(())
    };
    if let Err(err) = result {
        with_identity_state(cx, |state| {
            state.sync_error = Some(format!("保存同步开关失败：{err}"));
        });
    } else {
        with_identity_state(cx, |state| {
            state.sync_error = None;
        });
    }
    cx.refresh_windows();
}

/// 当前 [GitSyncPaths]（优先测试覆盖，其次环境变量）。
pub fn current_sync_paths(cx: &App) -> Result<GitSyncPaths, String> {
    let overrides = current_overrides(cx);
    let home = overrides
        .as_ref()
        .and_then(|o| o.home_dir.clone())
        .or_else(identity::default_home_dir)
        .ok_or_else(|| "无法确定 home 目录（HOME / USERPROFILE 均未设置）".to_string())?;
    let mut paths = GitSyncPaths::new(home);
    if let Some(global) = std::env::var_os("GIT_CONFIG_GLOBAL").filter(|value| !value.is_empty()) {
        paths.global_gitconfig = PathBuf::from(global);
    }
    if let Some(overrides) = &overrides {
        if let Some(global) = &overrides.git_config_global {
            paths.global_gitconfig = global.clone();
        }
        if let Some(identities_dir) = &overrides.identities_dir {
            paths.identities_dir = identities_dir.clone();
        }
    }
    Ok(paths)
}

// --- Profile 编辑动作 -------------------------------------------------------

/// 打开新建 profile 表单。
pub fn identity_begin_new_profile(cx: &mut App) {
    with_identity_state(cx, |state| {
        state.notice = None;
        state.error = None;
        state.editor = Some(ProfileDraft::default());
        state.ssh_options.clear();
        state.ssh_scan_error = None;
    });
    cx.refresh_windows();
}

/// 打开编辑已有 profile 表单（id 不可改）。
pub fn identity_begin_edit_profile(cx: &mut App, id: &str) {
    with_identity_state(cx, |state| {
        state.notice = None;
        state.error = None;
        match state.config.profile_by_id(id).cloned() {
            Some(profile) => {
                state.editor = Some(ProfileDraft::from_profile(&profile));
                state.ssh_options.clear();
                state.ssh_scan_error = None;
            }
            None => {
                state.error = Some(format!("未找到 profile：{id}"));
            }
        }
    });
    cx.refresh_windows();
}

/// 关闭编辑表单。
pub fn identity_cancel_editor(cx: &mut App) {
    with_identity_state(cx, |state| {
        state.editor = None;
        state.error = None;
    });
    cx.refresh_windows();
}

/// 更新编辑中的字段。
pub fn identity_editor_set(cx: &mut App, field: ProfileField, value: &str) {
    with_identity_state(cx, |state| {
        if let Some(draft) = state.editor.as_mut() {
            match field {
                ProfileField::Id => draft.id = value.to_string(),
                ProfileField::Name => draft.name = value.to_string(),
                ProfileField::UserName => draft.user_name = value.to_string(),
                ProfileField::UserEmail => draft.user_email = value.to_string(),
                ProfileField::SshKey => draft.ssh_key = value.to_string(),
                ProfileField::Host => draft.host = value.to_string(),
                ProfileField::HostLogin => draft.host_login = value.to_string(),
                ProfileField::SigningKey => draft.signing_key = value.to_string(),
            }
        }
        state.error = None;
    });
    cx.refresh_windows();
}

/// 选择签名格式占位（None / GPG / SSH）。
pub fn identity_editor_set_signing(cx: &mut App, format: Option<IdentitySigningFormat>) {
    with_identity_state(cx, |state| {
        if let Some(draft) = state.editor.as_mut() {
            draft.signing_format = format;
        }
        state.error = None;
    });
    cx.refresh_windows();
}

/// 保存编辑中的 profile（校验 + 写 identities.json）。
pub fn identity_editor_save(cx: &mut App) -> Result<(), String> {
    let home = current_home_dir(cx);
    let result = with_identity_state(cx, |state| {
        let Some(draft) = state.editor.clone() else {
            let message = "没有正在编辑的 profile".to_string();
            state.error = Some(message.clone());
            return Err(message);
        };
        let profile = match draft.to_profile(home.as_deref()) {
            Ok(profile) => profile,
            Err(message) => {
                state.error = Some(message.clone());
                return Err(message);
            }
        };
        let id = profile.id.clone();
        if draft.original_id.is_none() && state.config.profile_by_id(&id).is_some() {
            let message = format!("profile id 已存在：{id}");
            state.error = Some(message.clone());
            return Err(message);
        }
        if let Some(existing) = state
            .config
            .profiles
            .iter_mut()
            .find(|existing| existing.id == id)
        {
            *existing = profile;
        } else {
            state.config.profiles.push(profile);
        }
        state.editor = None;
        state.ssh_options.clear();
        state.ssh_scan_error = None;
        state.ensure_selections();
        match state.persist() {
            Ok(()) => {
                state.notice = Some(format!("已保存 profile {id}"));
                state.error = None;
                Ok(())
            }
            Err(message) => {
                state.error = Some(message.clone());
                Err(message)
            }
        }
    });
    cx.refresh_windows();
    result
}

/// 删除 profile（同时清理引用它的目录/remote 规则与默认 profile）。
pub fn identity_delete_profile(cx: &mut App, id: &str) {
    with_identity_state(cx, |state| {
        let before = state.config.profiles.len();
        state.config.profiles.retain(|profile| profile.id != id);
        if state.config.profiles.len() == before {
            state.error = Some(format!("未找到 profile：{id}"));
            state.notice = None;
            return;
        }
        state.config.dir_rules.retain(|rule| rule.profile != id);
        state.config.remote_rules.retain(|rule| rule.profile != id);
        if state.config.default_profile.as_deref() == Some(id) {
            state.config.default_profile = None;
        }
        if state
            .editor
            .as_ref()
            .and_then(|draft| draft.original_id.as_deref())
            == Some(id)
        {
            state.editor = None;
        }
        if state
            .editing_dir_rule
            .is_some_and(|ix| ix >= state.config.dir_rules.len())
        {
            state.editing_dir_rule = None;
            state.dir_pattern.clear();
        }
        if state
            .editing_remote_rule
            .is_some_and(|ix| ix >= state.config.remote_rules.len())
        {
            state.editing_remote_rule = None;
            state.remote_pattern.clear();
        }
        state.ensure_selections();
        match state.persist() {
            Ok(()) => {
                state.notice = Some(format!(
                    "已删除 profile {id}（同时清理引用它的规则/默认配置）"
                ));
                state.error = None;
            }
            Err(message) => state.error = Some(message),
        }
    });
    cx.refresh_windows();
}

/// 设置默认 profile（`None` = 清除默认）。
pub fn identity_set_default(cx: &mut App, id: Option<&str>) {
    with_identity_state(cx, |state| match id {
        None => {
            state.config.default_profile = None;
            state.ensure_selections();
            match state.persist() {
                Ok(()) => {
                    state.notice = Some("已清除默认 profile".to_string());
                    state.error = None;
                }
                Err(message) => state.error = Some(message),
            }
        }
        Some(id) => {
            if state.config.profile_by_id(id).is_none() {
                state.error = Some(format!("未找到 profile：{id}"));
                return;
            }
            state.config.default_profile = Some(id.to_string());
            state.ensure_selections();
            match state.persist() {
                Ok(()) => {
                    state.notice = Some(format!("默认 profile：{id}"));
                    state.error = None;
                }
                Err(message) => state.error = Some(message),
            }
        }
    });
    cx.refresh_windows();
}

// --- SSH key 扫描 -----------------------------------------------------------

/// 扫描当前 `~/.ssh/*.pub`（或测试覆盖目录）。
pub fn identity_scan_ssh_keys(cx: &mut App) {
    let ssh_dir = current_ssh_dir(cx);
    with_identity_state(cx, |state| match scan_ssh_keys(&ssh_dir) {
        Ok(options) => {
            let count = options.len();
            state.ssh_options = options;
            state.ssh_scan_error = None;
            state.notice = Some(format!(
                "扫描 {}：找到 {count} 个 .pub 公钥",
                ssh_dir.display()
            ));
        }
        Err(message) => {
            state.ssh_options.clear();
            state.ssh_scan_error = Some(message.clone());
            state.error = Some(message);
        }
    });
    cx.refresh_windows();
}

/// 从扫描结果选择私钥路径写入当前编辑草稿。
pub fn identity_select_ssh_key(cx: &mut App, private_path: &Path) {
    with_identity_state(cx, |state| {
        if let Some(draft) = state.editor.as_mut() {
            draft.ssh_key = private_path.to_string_lossy().into_owned();
        }
        state.error = None;
    });
    cx.refresh_windows();
}

// --- 规则（目录 / remote）动作 ---------------------------------------------

/// 更新规则草稿的 pattern。
pub fn identity_rule_set_pattern(cx: &mut App, kind: RuleKind, pattern: &str) {
    with_identity_state(cx, |state| {
        match kind {
            RuleKind::Dir => state.dir_pattern = pattern.to_string(),
            RuleKind::Remote => state.remote_pattern = pattern.to_string(),
        }
        state.rule_error = None;
    });
    cx.refresh_windows();
}

/// 选择规则草稿的目标 profile。
pub fn identity_rule_select_profile(cx: &mut App, kind: RuleKind, profile_id: &str) {
    with_identity_state(cx, |state| match kind {
        RuleKind::Dir => state.dir_profile = profile_id.to_string(),
        RuleKind::Remote => state.remote_profile = profile_id.to_string(),
    });
    cx.refresh_windows();
}

/// 开始编辑已有规则（载入 pattern / profile）。
pub fn identity_rule_edit(cx: &mut App, kind: RuleKind, index: usize) {
    with_identity_state(cx, |state| match kind {
        RuleKind::Dir => match state.config.dir_rules.get(index).cloned() {
            Some(rule) => {
                state.dir_pattern = rule.pattern;
                state.dir_profile = rule.profile;
                state.editing_dir_rule = Some(index);
                state.rule_error = None;
            }
            None => state.rule_error = Some(format!("目录规则 #{index} 不存在")),
        },
        RuleKind::Remote => match state.config.remote_rules.get(index).cloned() {
            Some(rule) => {
                state.remote_pattern = rule.pattern;
                state.remote_profile = rule.profile;
                state.editing_remote_rule = Some(index);
                state.rule_error = None;
            }
            None => state.rule_error = Some(format!("remote 规则 #{index} 不存在")),
        },
    });
    cx.refresh_windows();
}

/// 取消规则编辑态。
pub fn identity_rule_cancel_edit(cx: &mut App, kind: RuleKind) {
    with_identity_state(cx, |state| match kind {
        RuleKind::Dir => {
            state.editing_dir_rule = None;
            state.dir_pattern.clear();
            state.rule_error = None;
        }
        RuleKind::Remote => {
            state.editing_remote_rule = None;
            state.remote_pattern.clear();
            state.rule_error = None;
        }
    });
    cx.refresh_windows();
}

/// 保存规则草稿（添加或更新正在编辑的规则）。
pub fn identity_rule_save(cx: &mut App, kind: RuleKind) -> Result<(), String> {
    let result = with_identity_state(cx, |state| {
        let (pattern, profile) = match kind {
            RuleKind::Dir => (
                state.dir_pattern.trim().to_string(),
                state.dir_profile.clone(),
            ),
            RuleKind::Remote => (
                state.remote_pattern.trim().to_string(),
                state.remote_profile.clone(),
            ),
        };
        if pattern.is_empty() {
            let message = format!("{} pattern 不能为空", kind.label());
            state.rule_error = Some(message.clone());
            return Err(message);
        }
        if state.config.profile_by_id(&profile).is_none() {
            let message = format!("{} 需选择已存在的 profile", kind.label());
            state.rule_error = Some(message.clone());
            return Err(message);
        }
        match kind {
            RuleKind::Dir => {
                if let Some(ix) = state.editing_dir_rule {
                    let Some(rule) = state.config.dir_rules.get_mut(ix) else {
                        let message = format!("目录规则 #{ix} 不存在");
                        state.rule_error = Some(message.clone());
                        return Err(message);
                    };
                    rule.pattern = pattern;
                    rule.profile = profile;
                    state.editing_dir_rule = None;
                } else {
                    state.config.dir_rules.push(DirRule { pattern, profile });
                }
                state.dir_pattern.clear();
            }
            RuleKind::Remote => {
                if let Some(ix) = state.editing_remote_rule {
                    let Some(rule) = state.config.remote_rules.get_mut(ix) else {
                        let message = format!("remote 规则 #{ix} 不存在");
                        state.rule_error = Some(message.clone());
                        return Err(message);
                    };
                    rule.pattern = pattern;
                    rule.profile = profile;
                    state.editing_remote_rule = None;
                } else {
                    state
                        .config
                        .remote_rules
                        .push(RemoteRule { pattern, profile });
                }
                state.remote_pattern.clear();
            }
        }
        state.ensure_selections();
        match state.persist() {
            Ok(()) => {
                state.notice = Some(format!("已保存{}", kind.label()));
                state.rule_error = None;
                Ok(())
            }
            Err(message) => {
                state.rule_error = Some(message.clone());
                Err(message)
            }
        }
    });
    cx.refresh_windows();
    result
}

/// 删除规则（按索引）。
pub fn identity_rule_delete(cx: &mut App, kind: RuleKind, index: usize) {
    with_identity_state(cx, |state| match kind {
        RuleKind::Dir => {
            if index >= state.config.dir_rules.len() {
                state.rule_error = Some(format!("目录规则 #{index} 不存在"));
                return;
            }
            state.config.dir_rules.remove(index);
            match state.editing_dir_rule {
                Some(editing) if editing == index => {
                    state.editing_dir_rule = None;
                    state.dir_pattern.clear();
                }
                Some(editing) if editing > index => {
                    state.editing_dir_rule = Some(editing - 1);
                }
                _ => {}
            }
            match state.persist() {
                Ok(()) => {
                    state.notice = Some("已删除目录规则".to_string());
                    state.rule_error = None;
                }
                Err(message) => state.rule_error = Some(message),
            }
        }
        RuleKind::Remote => {
            if index >= state.config.remote_rules.len() {
                state.rule_error = Some(format!("remote 规则 #{index} 不存在"));
                return;
            }
            state.config.remote_rules.remove(index);
            match state.editing_remote_rule {
                Some(editing) if editing == index => {
                    state.editing_remote_rule = None;
                    state.remote_pattern.clear();
                }
                Some(editing) if editing > index => {
                    state.editing_remote_rule = Some(editing - 1);
                }
                _ => {}
            }
            match state.persist() {
                Ok(()) => {
                    state.notice = Some("已删除 remote 规则".to_string());
                    state.rule_error = None;
                }
                Err(message) => state.rule_error = Some(message),
            }
        }
    });
    cx.refresh_windows();
}

// --- 仓库显式绑定 -----------------------------------------------------------

fn reload_settings_repo(cx: &mut App) {
    if !cx.has_global::<SettingsGlobal>() {
        return;
    }
    let result = cx.global_mut::<SettingsGlobal>().store.reload_repo();
    if let Err(err) = result {
        with_identity_state(cx, |state| {
            state.repo_error = Some(format!("重新加载仓库设置层失败：{err}"));
        });
    }
}

/// 显式绑定仓库到 profile（合并写入 `<repo>/.git/bosk-settings.json`）。
pub fn identity_bind_repo(cx: &mut App, repo: &Path, profile_id: &str) {
    let exists = with_identity_state(cx, |state| state.config.profile_by_id(profile_id).is_some());
    if !exists {
        with_identity_state(cx, |state| {
            state.repo_error = Some(format!("profile 不存在：{profile_id}"));
            state.repo_notice = None;
        });
        cx.refresh_windows();
        return;
    }
    let outcome = write_repo_binding(repo, Some(profile_id));
    match outcome {
        Ok(plan) => {
            reload_settings_repo(cx);
            with_identity_state(cx, |state| {
                state.repo_notice = Some(if plan.changed {
                    format!(
                        "已显式绑定 profile {profile_id}（{}，保留其它键 {} 个）",
                        plan.path.display(),
                        plan.preserved_keys.len()
                    )
                } else {
                    format!("仓库已绑定 profile {profile_id}（无变化）")
                });
                state.repo_error = None;
                state.revision = state.revision.wrapping_add(1);
                state.repo_cache = None;
                state.local_plan = None;
                state.local_notice = None;
                state.local_error = None;
            });
        }
        Err(err) => {
            with_identity_state(cx, |state| {
                state.repo_error = Some(format!("写入仓库显式绑定失败：{err}"));
                state.repo_notice = None;
            });
        }
    }
    cx.refresh_windows();
}

/// 解除仓库显式绑定（只移除 `identity.profile` 键，保留其它键）。
pub fn identity_unbind_repo(cx: &mut App, repo: &Path) {
    match clear_repo_binding(repo) {
        Ok(plan) => {
            reload_settings_repo(cx);
            with_identity_state(cx, |state| {
                state.repo_notice = Some(if plan.changed {
                    format!("已解除仓库显式绑定（{}）", plan.path.display())
                } else {
                    "仓库原本没有显式绑定".to_string()
                });
                state.repo_error = None;
                state.revision = state.revision.wrapping_add(1);
                state.repo_cache = None;
                state.local_plan = None;
                state.local_notice = None;
                state.local_error = None;
            });
        }
        Err(err) => {
            with_identity_state(cx, |state| {
                state.repo_error = Some(format!("解除仓库显式绑定失败：{err}"));
                state.repo_notice = None;
            });
        }
    }
    cx.refresh_windows();
}

/// 刷新仓库身份面板缓存（读取绑定、解析身份、`git config --show-origin`）。
/// 返回 (视图, git config 条目, git config 错误)。
pub fn refresh_repo_panel(
    cx: &mut App,
    repo: &Path,
) -> Option<(RepoIdentityView, Vec<GitConfigEntry>, Option<String>)> {
    let home = current_home_dir(cx);
    let env = git_override_env(current_overrides(cx).as_ref());
    with_identity_state(cx, |state| {
        let needs_refresh = match &state.repo_cache {
            Some(cache) => cache.repo_path != repo || cache.revision != state.revision,
            None => true,
        };
        if needs_refresh {
            let view = build_repo_identity_view(&state.config, repo, home.as_deref());
            let (git_entries, git_error) = match read_effective_git_config(repo, &env) {
                Ok(entries) => (entries, None),
                Err(err) => (Vec::new(), Some(err)),
            };
            state.repo_cache = Some(RepoPanelCache {
                repo_path: repo.to_path_buf(),
                revision: state.revision,
                view: view.clone(),
                git_entries: git_entries.clone(),
                git_error: git_error.clone(),
            });
            Some((view, git_entries, git_error))
        } else {
            state.repo_cache.as_ref().map(|cache| {
                (
                    cache.view.clone(),
                    cache.git_entries.clone(),
                    cache.git_error.clone(),
                )
            })
        }
    })
}

/// 清空仓库身份面板缓存并刷新（手动「刷新」按钮 / 外部变更后调用）。
pub fn identity_invalidate_repo_panel(cx: &mut App) {
    with_identity_state(cx, |state| {
        state.repo_cache = None;
        state.revision = state.revision.wrapping_add(1);
    });
    cx.refresh_windows();
}

// --- includeIf 同步（显式开关 + 预览 + apply + revert） ---------------------

/// 设置同步目录输入（原样保存；支持 `~/...` 与绝对路径）。
pub fn identity_sync_set_dir(cx: &mut App, dir: &str) {
    with_identity_state(cx, |state| {
        state.sync_dir = dir.to_string();
        state.sync_error = None;
    });
    cx.refresh_windows();
}

/// 选择要同步的 profile。
pub fn identity_sync_select_profile(cx: &mut App, profile_id: &str) {
    with_identity_state(cx, |state| {
        state.sync_profile = profile_id.to_string();
        state.sync_error = None;
    });
    cx.refresh_windows();
}

/// 「使用当前仓库」：把当前活动仓库路径填入同步目录。
pub fn identity_sync_use_current_repo(cx: &mut App) {
    let repo = current_repo_path(cx);
    with_identity_state(cx, |state| match repo {
        Some(path) => {
            state.sync_dir = path.to_string_lossy().into_owned();
            state.sync_error = None;
        }
        None => {
            state.sync_error = Some("当前没有打开仓库：请手动填写同步目录".to_string());
        }
    });
    cx.refresh_windows();
}

/// 预览 includeIf 同步 plan（只读，不落盘）。
pub fn identity_sync_preview(cx: &mut App) -> Result<(), String> {
    let paths = match current_sync_paths(cx) {
        Ok(paths) => paths,
        Err(message) => {
            with_identity_state(cx, |state| state.sync_error = Some(message.clone()));
            cx.refresh_windows();
            return Err(message);
        }
    };
    let result = with_identity_state(cx, |state| {
        state.sync_error = None;
        state.sync_notice = None;
        let profile_id = state.sync_profile.trim().to_string();
        let Some(profile) = state.config.profile_by_id(&profile_id).cloned() else {
            let message = "请选择要同步的 profile".to_string();
            state.sync_error = Some(message.clone());
            state.sync_plan = None;
            return Err(message);
        };
        let dir_input = state.sync_dir.trim().to_string();
        if dir_input.is_empty() {
            let message =
                "请填写同步目录（如当前仓库路径或 ~/work；可点击「使用当前仓库」）".to_string();
            state.sync_error = Some(message.clone());
            state.sync_plan = None;
            return Err(message);
        }
        match plan_include_if_sync(&profile, Path::new(&dir_input), &paths) {
            Ok(plan) => {
                state.sync_plan = Some(IncludeIfSyncUi::from_plan(&plan, &dir_input, false));
                state.sync_revert_plan = None;
                Ok(())
            }
            Err(err) => {
                let message = format!("生成 includeIf 同步 plan 失败：{err}");
                state.sync_error = Some(message.clone());
                state.sync_plan = None;
                Err(message)
            }
        }
    });
    cx.refresh_windows();
    result
}

/// 显式 apply includeIf 同步（需开启「同步到 git config」开关 + 先预览 plan）。
pub fn identity_sync_apply(cx: &mut App) -> Result<(), String> {
    if !identity_sync_enabled(cx) {
        with_identity_state(cx, |state| {
            state.sync_error = Some(SYNC_DISABLED_MESSAGE.to_string());
        });
        cx.refresh_windows();
        return Err(SYNC_DISABLED_MESSAGE.to_string());
    }
    let paths = match current_sync_paths(cx) {
        Ok(paths) => paths,
        Err(message) => {
            with_identity_state(cx, |state| state.sync_error = Some(message.clone()));
            cx.refresh_windows();
            return Err(message);
        }
    };
    let result = with_identity_state(cx, |state| {
        state.sync_error = None;
        state.sync_notice = None;
        let Some(preview) = state.sync_plan.clone() else {
            let message = "请先「预览 plan」确认将修改的文件与键值，再显式 apply".to_string();
            state.sync_error = Some(message.clone());
            return Err(message);
        };
        if preview.applied {
            let message = "该 plan 已应用；如需重新写入请重新预览".to_string();
            state.sync_error = Some(message.clone());
            return Err(message);
        }
        let Some(profile) = state.config.profile_by_id(&preview.profile_id).cloned() else {
            let message = format!("profile 不存在：{}", preview.profile_id);
            state.sync_error = Some(message.clone());
            return Err(message);
        };
        match apply_include_if_sync(&profile, Path::new(&preview.dir_input), &paths) {
            Ok(plan) => {
                let written = plan.files.len();
                state.sync_plan = Some(IncludeIfSyncUi::from_plan(&plan, &preview.dir_input, true));
                state.sync_revert_plan = None;
                state.sync_notice = Some(format!(
                    "已应用 includeIf 同步（profile={}，写入/更新 {written} 个文件）",
                    preview.profile_id
                ));
                state.sync_error = None;
                state.revision = state.revision.wrapping_add(1);
                state.repo_cache = None;
                Ok(())
            }
            Err(err) => {
                let message = format!("应用 includeIf 同步失败：{err}");
                state.sync_error = Some(message.clone());
                Err(message)
            }
        }
    });
    cx.refresh_windows();
    result
}

/// 预览 includeIf revert plan（只读）。
pub fn identity_sync_revert_preview(cx: &mut App) -> Result<(), String> {
    let paths = match current_sync_paths(cx) {
        Ok(paths) => paths,
        Err(message) => {
            with_identity_state(cx, |state| state.sync_error = Some(message.clone()));
            cx.refresh_windows();
            return Err(message);
        }
    };
    let result = with_identity_state(cx, |state| {
        state.sync_error = None;
        state.sync_notice = None;
        let profile_id = state.sync_profile.trim().to_string();
        if profile_id.is_empty() {
            let message = "请选择要回退的 profile".to_string();
            state.sync_error = Some(message.clone());
            return Err(message);
        }
        let dir_input = state.sync_dir.trim().to_string();
        if dir_input.is_empty() {
            let message = "请填写要回退的同步目录（与 apply 时一致）".to_string();
            state.sync_error = Some(message.clone());
            return Err(message);
        }
        match plan_include_if_revert(&profile_id, Path::new(&dir_input), &paths) {
            Ok(plan) => {
                state.sync_revert_plan =
                    Some(IncludeIfRevertUi::from_plan(&plan, &dir_input, false));
                Ok(())
            }
            Err(err) => {
                let message = format!("生成 includeIf revert plan 失败：{err}");
                state.sync_error = Some(message.clone());
                state.sync_revert_plan = None;
                Err(message)
            }
        }
    });
    cx.refresh_windows();
    result
}

/// 显式 revert includeIf 同步（移除 Bosk 标记块并按需删除 profile gitconfig）。
pub fn identity_sync_revert_apply(cx: &mut App) -> Result<(), String> {
    let paths = match current_sync_paths(cx) {
        Ok(paths) => paths,
        Err(message) => {
            with_identity_state(cx, |state| state.sync_error = Some(message.clone()));
            cx.refresh_windows();
            return Err(message);
        }
    };
    let result = with_identity_state(cx, |state| {
        state.sync_error = None;
        state.sync_notice = None;
        let Some(preview) = state.sync_revert_plan.clone() else {
            let message = "请先「预览 revert」确认将修改/删除的文件".to_string();
            state.sync_error = Some(message.clone());
            return Err(message);
        };
        if preview.files.is_empty() {
            let message = "没有可回退的 Bosk 同步块".to_string();
            state.sync_error = Some(message.clone());
            return Err(message);
        }
        match revert_include_if_sync(&preview.profile_id, Path::new(&preview.dir_input), &paths) {
            Ok(plan) => {
                let files = plan.files.len();
                state.sync_revert_plan = None;
                state.sync_plan = None;
                state.sync_notice = Some(format!(
                    "已 revert includeIf 同步（profile={}，修改/删除 {files} 个文件）",
                    preview.profile_id
                ));
                state.sync_error = None;
                state.revision = state.revision.wrapping_add(1);
                state.repo_cache = None;
                Ok(())
            }
            Err(err) => {
                let message = format!("revert includeIf 同步失败：{err}");
                state.sync_error = Some(message.clone());
                Err(message)
            }
        }
    });
    cx.refresh_windows();
    result
}

// --- repo-local（git config --local）同步 -----------------------------------

/// 预览 repo-local 同步 plan（只读；基于当前仓库生效身份）。
pub fn identity_local_preview(cx: &mut App, repo: &Path) -> Result<(), String> {
    let home = current_home_dir(cx);
    let result = with_identity_state(cx, |state| {
        state.local_error = None;
        state.local_notice = None;
        let view = build_repo_identity_view(&state.config, repo, home.as_deref());
        let Some(resolved) = view.resolved else {
            let message =
                "当前仓库没有生效身份：请先配置 profile + 规则/默认，或在下方显式绑定 profile"
                    .to_string();
            state.local_error = Some(message.clone());
            state.local_plan = None;
            return Err(message);
        };
        let Some(profile) = state.config.profile_by_id(&resolved.profile_id).cloned() else {
            let message = format!("profile 不存在：{}", resolved.profile_id);
            state.local_error = Some(message.clone());
            state.local_plan = None;
            return Err(message);
        };
        match plan_repo_local_sync(&profile, repo) {
            Ok(plan) => {
                state.local_plan = Some(RepoLocalSyncUi::from_plan(&plan, &profile.id, false));
                Ok(())
            }
            Err(err) => {
                let message = format!("生成 repo-local 同步 plan 失败：{err}");
                state.local_error = Some(message.clone());
                state.local_plan = None;
                Err(message)
            }
        }
    });
    cx.refresh_windows();
    result
}

/// 显式 apply repo-local 同步（需开启「同步到 git config」开关 + 先预览 plan）。
pub fn identity_local_apply(cx: &mut App, repo: &Path) -> Result<(), String> {
    if !identity_sync_enabled(cx) {
        with_identity_state(cx, |state| {
            state.local_error = Some(SYNC_DISABLED_MESSAGE.to_string());
        });
        cx.refresh_windows();
        return Err(SYNC_DISABLED_MESSAGE.to_string());
    }
    let result = with_identity_state(cx, |state| {
        state.local_error = None;
        state.local_notice = None;
        let Some(preview) = state.local_plan.clone() else {
            let message = "请先「预览 --local plan」确认将写入的键值，再显式 apply".to_string();
            state.local_error = Some(message.clone());
            return Err(message);
        };
        if preview.applied {
            let message = "该 repo-local plan 已应用；如需重新写入请重新预览".to_string();
            state.local_error = Some(message.clone());
            return Err(message);
        }
        if !preview.changed() {
            let message = "plan 无改动：仓库本地 git config 已与生效身份一致".to_string();
            state.local_error = Some(message.clone());
            return Err(message);
        }
        let Some(profile) = state.config.profile_by_id(&preview.profile_id).cloned() else {
            let message = format!("profile 不存在：{}", preview.profile_id);
            state.local_error = Some(message.clone());
            return Err(message);
        };
        match apply_repo_local_sync(&profile, repo) {
            Ok(plan) => {
                let count = plan
                    .settings
                    .iter()
                    .filter(|setting| setting.changed)
                    .count();
                state.local_plan = Some(RepoLocalSyncUi::from_plan(&plan, &profile.id, true));
                state.local_notice = Some(format!(
                    "已写入仓库本地 git config（--local，profile={}）：{count} 项",
                    profile.id
                ));
                state.local_error = None;
                state.revision = state.revision.wrapping_add(1);
                state.repo_cache = None;
                Ok(())
            }
            Err(err) => {
                let message = format!("应用 repo-local 同步失败：{err}");
                state.local_error = Some(message.clone());
                Err(message)
            }
        }
    });
    cx.refresh_windows();
    result
}

/// revert 最近一次 repo-local plan 写入的键（恢复 previous 值 / 移除新建键）。
pub fn identity_local_revert(cx: &mut App, repo: &Path) -> Result<(), String> {
    let result = with_identity_state(cx, |state| {
        state.local_error = None;
        state.local_notice = None;
        let Some(plan) = state.local_plan.clone() else {
            let message = "请先「预览 --local plan」再 revert".to_string();
            state.local_error = Some(message.clone());
            return Err(message);
        };
        match revert_repo_local_settings(repo, &plan.settings) {
            Ok(reverted) => {
                state.local_plan = None;
                state.local_notice = Some(format!(
                    "已 revert 仓库本地 git config（--local）：恢复/移除 {} 个键",
                    reverted.len()
                ));
                state.local_error = None;
                state.revision = state.revision.wrapping_add(1);
                state.repo_cache = None;
                Ok(())
            }
            Err(message) => {
                state.local_error = Some(message.clone());
                Err(message)
            }
        }
    });
    cx.refresh_windows();
    result
}

/// 供 UI / 测试使用的 repo-local 预览行描述辅助。
pub fn repo_local_plan_from_identity(
    profile: &IdentityProfile,
    repo: &Path,
) -> Result<RepoLocalSyncUi, String> {
    let plan: RepoLocalSyncPlan =
        plan_repo_local_sync(profile, repo).map_err(|err| err.to_string())?;
    Ok(RepoLocalSyncUi::from_plan(&plan, &profile.id, false))
}

/// 写仓库显式绑定的底层纯 helper（供测试直接断言返回计划）。
pub fn bind_repo_profile(repo: &Path, profile_id: &str) -> Result<RepoBindingPlan, String> {
    write_repo_binding(repo, Some(profile_id)).map_err(|err| err.to_string())
}

/// 解除仓库显式绑定的底层纯 helper。
pub fn unbind_repo_profile(repo: &Path) -> Result<RepoBindingPlan, String> {
    clear_repo_binding(repo).map_err(|err| err.to_string())
}
