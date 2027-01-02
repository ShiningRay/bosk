//! Preferences → Commit Signing 下的 SSH 公钥 / ssh-agent / GPG 环境检查（issue #126）。
//!
//! - 只读复用 `crates/signing` 公开接口：
//!   - [`list_ssh_keys_with`]（合并 `~/.ssh/*.pub` 与 `ssh-add -l` agent 身份，给出 `in_agent` 标记、
//!     指纹、类型、注释，容忍坏公钥 / 缺 `ssh-keygen` / agent 不可用）；
//!   - [`signing::SshKeyListOptions`] / [`signing::SshAgentOptions`]（注入 `ssh-add` / `ssh-keygen` /
//!     `SSH_AUTH_SOCK`，测试用 fake agent 脚本而不触碰用户真实 agent）；
//!   - [`signing::gpg_version_with`] 与 [`signing::detect_gpg_program`]（GPG 路径 / 版本 / 是否可用检查）。
//! - 全部只读 + 显式刷新：不自动启动/停止 ssh-agent、不 `ssh-add` 加解密钥、不生成密钥、
//!   不改 `~/.ssh/config` 或 git config。
//! - 子进程扫描在后台线程执行；主线程只读快照渲染。展示 key 行数封顶 [`MAX_SSH_KEY_ROWS`]、
//!   warning 行数封顶 [`MAX_SSH_WARNING_ROWS`]。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use gpui_kit::component::button::Button;
use gpui_kit::component::setting::{SettingGroup, SettingItem};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ElementId, Global, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px, rgb,
};
use signing::{
    GitConfig, SshAgentInfo, SshAgentOptions, SshAgentState, SshKeyEntry, SshKeyListOptions,
    SshKeyListing, detect_gpg_program, detect_ssh_keygen_program, gpg_version_with,
    list_ssh_keys_with,
};

use crate::preferences::SettingsGlobal;
use crate::settings::keys;

/// SSH 公钥列表最多直接展开的行数（远低于 100 非虚拟列表上限）。
pub const MAX_SSH_KEY_ROWS: usize = 50;
/// SSH 扫描非致命 warning 最多展示行数。
pub const MAX_SSH_WARNING_ROWS: usize = 8;

/// 测试/演示注入项（生产不设置该 Global，走真实 HOME/.ssh、PATH 工具与设置项）。
#[derive(Debug, Clone, Default)]
pub struct SshManagerTestOverrides {
    /// 显式覆盖 SSH 目录（优先于 `home_dir`）。
    pub ssh_dir: Option<PathBuf>,
    /// 注入 HOME（未给 `ssh_dir` 时解析为 `<home_dir>/.ssh`）。
    pub home_dir: Option<PathBuf>,
    /// 注入 `ssh-keygen` 路径（用于 `ssh-keygen -lf` 指纹）。
    pub ssh_keygen_program: Option<PathBuf>,
    /// 注入 `ssh-add` 路径（fake agent 脚本或缺失路径）。
    pub ssh_add_program: Option<PathBuf>,
    /// 注入 `SSH_AUTH_SOCK` 显示/传递值。
    pub auth_sock: Option<PathBuf>,
    /// 覆盖 GPG 程序路径（生产 None：settings `signing.gpg_program` → 自动探测 → `"gpg"`）。
    pub gpg_program: Option<String>,
    /// 隔离读取 `git config gpg.program` 时的 `GIT_CONFIG_GLOBAL`（测试用）。
    pub git_config_global: Option<PathBuf>,
}

impl Global for SshManagerTestOverrides {}

/// GPG 程序/环境检查快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpgEnvironmentStatus {
    /// 实际传给 `gpg --version` 的程序名/路径。
    pub program: String,
    /// 展示用 GPG 程序路径（成功时来自 `GpgVersion.program`，失败时为候选路径）。
    pub program_path: String,
    /// 只读读取到的 `git config gpg.program`（未配置为 None）。
    pub git_config_program: Option<String>,
    pub available: bool,
    pub version: Option<String>,
    pub version_raw: Option<String>,
    pub error: Option<String>,
}

impl GpgEnvironmentStatus {
    /// 状态摘要（含可用性、路径、版本或错误原因）。
    pub fn summary_label(&self) -> String {
        if self.available {
            format!(
                "GPG 可用 · 版本 {} · 路径 {}",
                self.version.as_deref().unwrap_or("未知"),
                self.program_path
            )
        } else {
            format!(
                "GPG 不可用 · 程序 {} · {}",
                self.program,
                self.error.as_deref().unwrap_or("未知错误")
            )
        }
    }

    pub fn status_line(&self) -> String {
        if self.available {
            format!(
                "是否可用：可用（gpg --version 成功，版本 {}）",
                self.version.as_deref().unwrap_or("未知")
            )
        } else {
            "是否可用：不可用（未安装、路径错误或执行失败）".to_string()
        }
    }
}

/// SSH key / agent / GPG 合并快照（供 GPUI 渲染与集成测试读取）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SshManagerSnapshot {
    pub ssh_dir: Option<PathBuf>,
    pub listing: Option<SshKeyListing>,
    pub gpg: Option<GpgEnvironmentStatus>,
    pub loading: bool,
    pub loaded: bool,
    /// 已完成的后台扫描次数（每次扫描完成 +1）。
    pub refresh_seq: u64,
    pub generation: u64,
    pub error: Option<String>,
}

#[derive(Default)]
struct SshManagerShared {
    snapshot: SshManagerSnapshot,
}

/// 挂到 `App` 的 SSH/GPG 只读扫描全局状态。
pub struct SshManagerUi {
    shared: Arc<Mutex<SshManagerShared>>,
}

impl Global for SshManagerUi {}

fn lock_shared(shared: &Arc<Mutex<SshManagerShared>>) -> MutexGuard<'_, SshManagerShared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn ensure_shared(cx: &mut App) -> Arc<Mutex<SshManagerShared>> {
    if !cx.has_global::<SshManagerUi>() {
        cx.set_global(SshManagerUi {
            shared: Arc::new(Mutex::new(SshManagerShared::default())),
        });
    }
    cx.global::<SshManagerUi>().shared.clone()
}

/// 配置测试覆盖并重置已加载状态（下次渲染或显式 refresh 时按新覆盖重扫）。
pub fn configure_ssh_manager_test_overrides(cx: &mut App, overrides: SshManagerTestOverrides) {
    cx.set_global(overrides);
    let shared = ensure_shared(cx);
    {
        let mut guard = lock_shared(&shared);
        let next_generation = guard.snapshot.generation.wrapping_add(1);
        guard.snapshot = SshManagerSnapshot {
            generation: next_generation,
            ..SshManagerSnapshot::default()
        };
    }
    cx.refresh_windows();
}

/// 解析 SSH 目录：显式 `ssh_dir` > 注入 `home_dir/.ssh` > 环境 `HOME`/`USERPROFILE` 的 `.ssh`。
pub fn effective_ssh_dir(overrides: Option<&SshManagerTestOverrides>) -> Option<PathBuf> {
    if let Some(dir) = overrides.and_then(|o| o.ssh_dir.clone()) {
        return Some(dir);
    }
    if let Some(home) = overrides.and_then(|o| o.home_dir.clone()) {
        return Some(home.join(".ssh"));
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".ssh"))
}

/// 解析 GPG 检查程序：覆盖项 > Bosk `signing.gpg_program` 设置 > `detect_gpg_program` > `"gpg"`。
pub fn effective_gpg_program(
    overrides: Option<&SshManagerTestOverrides>,
    settings_program: Option<&str>,
) -> String {
    if let Some(program) = overrides
        .and_then(|o| o.gpg_program.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return program.to_string();
    }
    if let Some(program) = settings_program.map(str::trim).filter(|s| !s.is_empty()) {
        return program.to_string();
    }
    detect_gpg_program()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "gpg".to_string())
}

fn settings_gpg_program(cx: &App) -> Option<String> {
    cx.try_global::<SettingsGlobal>()
        .and_then(|g| g.store.resolve_value(keys::SIGNING_GPG_PROGRAM))
        .and_then(|v| v.as_str().map(str::to_string))
        .filter(|s| !s.trim().is_empty())
}

/// 同步执行 SSH key/agent 与 GPG 环境扫描（在后台线程调用；测试也可直接调用）。
pub fn probe_ssh_and_gpg_blocking(
    ssh_dir: &Path,
    key_options: &SshKeyListOptions,
    gpg_program: &str,
    git_config: &GitConfig,
) -> (Result<SshKeyListing, String>, GpgEnvironmentStatus) {
    let listing = list_ssh_keys_with(ssh_dir, key_options).map_err(|err| err.to_string());
    let git_config_program = git_config
        .get(signing::KEY_GPG_PROGRAM, None)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let fallback_path = PathBuf::from(gpg_program).to_string_lossy().into_owned();
    let gpg = match gpg_version_with(gpg_program) {
        Ok(parsed) => GpgEnvironmentStatus {
            program: gpg_program.to_string(),
            program_path: parsed.program.to_string_lossy().into_owned(),
            git_config_program,
            available: true,
            version: Some(parsed.version),
            version_raw: Some(parsed.raw),
            error: None,
        },
        Err(err) => GpgEnvironmentStatus {
            program: gpg_program.to_string(),
            program_path: if fallback_path.trim().is_empty() {
                detect_gpg_program()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "gpg".to_string())
            } else {
                fallback_path
            },
            git_config_program,
            available: false,
            version: None,
            version_raw: None,
            error: Some(err.to_string()),
        },
    };
    (listing, gpg)
}

/// 显式/自动触发一次后台只读扫描（agent 不可达、缺工具只记入状态不 panic）。
pub fn refresh_ssh_manager(cx: &mut App) {
    let overrides = cx
        .try_global::<SshManagerTestOverrides>()
        .cloned()
        .unwrap_or_default();
    let ssh_dir_opt = effective_ssh_dir(Some(&overrides));
    let ssh_dir_for_scan = ssh_dir_opt
        .clone()
        .unwrap_or_else(|| PathBuf::from("__bosk_no_home_ssh_dir__"));

    let mut key_options = SshKeyListOptions::new();
    if let Some(keygen) = overrides
        .ssh_keygen_program
        .clone()
        .or_else(detect_ssh_keygen_program)
    {
        key_options = key_options.with_ssh_keygen_program(keygen);
    }
    let mut agent_options = SshAgentOptions::new();
    if let Some(ssh_add) = &overrides.ssh_add_program {
        agent_options = agent_options.with_ssh_add_program(ssh_add.clone());
    }
    if let Some(sock) = &overrides.auth_sock {
        agent_options = agent_options.with_auth_sock(sock.clone());
    }
    key_options = key_options.with_agent(agent_options);

    let gpg_program = effective_gpg_program(Some(&overrides), settings_gpg_program(cx).as_deref());
    let mut git_config = cx
        .try_global::<SettingsGlobal>()
        .and_then(|g| g.store.repo_path().map(Path::to_path_buf))
        .map_or_else(GitConfig::global, GitConfig::new);
    if let Some(global_path) = &overrides.git_config_global {
        git_config = git_config
            .with_env(
                "GIT_CONFIG_GLOBAL",
                global_path.to_string_lossy().into_owned(),
            )
            .with_env("GIT_CONFIG_NOSYSTEM", "1");
    }

    let shared = ensure_shared(cx);
    let expected_generation = {
        let mut guard = lock_shared(&shared);
        guard.snapshot.generation = guard.snapshot.generation.wrapping_add(1);
        guard.snapshot.loading = true;
        guard.snapshot.error = None;
        guard.snapshot.generation
    };

    cx.spawn(async move |cx| {
        let (listing, gpg) = cx
            .background_executor()
            .spawn(async move {
                probe_ssh_and_gpg_blocking(
                    &ssh_dir_for_scan,
                    &key_options,
                    &gpg_program,
                    &git_config,
                )
            })
            .await;
        cx.update(move |cx| {
            {
                let mut guard = lock_shared(&shared);
                if guard.snapshot.generation != expected_generation {
                    return;
                }
                guard.snapshot.loading = false;
                guard.snapshot.loaded = true;
                guard.snapshot.refresh_seq = guard.snapshot.refresh_seq.wrapping_add(1);
                guard.snapshot.ssh_dir = ssh_dir_opt;
                guard.snapshot.error = listing.as_ref().err().cloned();
                guard.snapshot.listing = listing.ok();
                guard.snapshot.gpg = Some(gpg);
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// 首次渲染时自动加载一次；之后只在用户点击「刷新」或覆盖配置变化时重扫。
pub fn ensure_ssh_manager_loaded(cx: &mut App) {
    let should_load = {
        let shared = ensure_shared(cx);
        let guard = lock_shared(&shared);
        !guard.snapshot.loaded && !guard.snapshot.loading
    };
    if should_load {
        refresh_ssh_manager(cx);
    }
}

/// 当前快照（纯内存克隆；`listing` 不含私钥或 passphrase）。
pub fn ssh_manager_snapshot(cx: &App) -> SshManagerSnapshot {
    shared_or_default_snapshot(cx)
}

fn shared_or_default_snapshot(cx: &App) -> SshManagerSnapshot {
    cx.try_global::<SshManagerUi>()
        .map(|ui| lock_shared(&ui.shared).snapshot.clone())
        .unwrap_or_default()
}

/// 名称列文案：磁盘 `.pub` 文件名，agent-only 身份给出可读标识。
pub fn ssh_entry_name(entry: &SshKeyEntry) -> String {
    if let Some(path) = &entry.path {
        return path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
    }
    entry
        .comment
        .as_deref()
        .map(|c| format!("agent-only（{c}）"))
        .unwrap_or_else(|| "agent-only（无文件名）".to_string())
}

/// SSH agent 状态文案（NoAgent / Unavailable 明确以「SSH agent 不可用」开头）。
pub fn ssh_agent_state_label(agent: &SshAgentInfo) -> String {
    match agent.state {
        SshAgentState::IdentitiesLoaded => {
            format!("SSH agent 可用：已加载 {} 个身份", agent.keys.len())
        }
        SshAgentState::NoIdentities => {
            "SSH agent 可用：已连接但未加载任何 key（no identities）".to_string()
        }
        SshAgentState::NoAgent => format!(
            "SSH agent 不可用（no_agent）：无法连接本机 ssh-agent{}",
            agent
                .message
                .as_deref()
                .map(|m| format!("（{m}）"))
                .unwrap_or_default()
        ),
        SshAgentState::Unavailable => format!(
            "SSH agent 不可用（unavailable）：ssh-add 缺失或探测失败{}",
            agent
                .message
                .as_deref()
                .map(|m| format!("（{m}）"))
                .unwrap_or_default()
        ),
    }
}

pub fn ssh_agent_unavailable(agent: &SshAgentInfo) -> bool {
    matches!(
        agent.state,
        SshAgentState::NoAgent | SshAgentState::Unavailable
    )
}

/// Preferences → Commit Signing 追加的「SSH 公钥与 Agent」分组。
pub fn ssh_key_agent_group() -> SettingGroup {
    SettingGroup::new()
        .title("SSH 公钥与 ssh-agent 管理（#126）")
        .items([ssh_key_agent_item()])
}

fn ssh_key_agent_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        ensure_ssh_manager_loaded(cx);
        let snapshot = ssh_manager_snapshot(cx);
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let border = cx.theme().border;

        let mut column = v_flex()
            .gap_2()
            .w_full()
            .child(
                div()
                    .text_sm()
                    .child("本机 SSH 公钥与 ssh-agent 身份（只读展示，显式刷新）"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .whitespace_normal()
                    .child(
                        "列出 ~/.ssh/*.pub（名称 / 类型 / 指纹 / 注释）并与 `ssh-add -l` 合并显示 in_agent 标记；\
                         agent-only 身份一并列出。不会自动加载 key、不会修改 ssh config。",
                    ),
            );

        let refresh_label = if snapshot.loading {
            "正在刷新…"
        } else {
            "刷新 SSH key / agent"
        };
        let fallback_dir = effective_ssh_dir(None);
        let dir_ref = snapshot.ssh_dir.as_ref().or(fallback_dir.as_ref());
        let dir_text = dir_ref.map(|p| p.display().to_string());
        let dir_line = match &dir_text {
            Some(path) => format!("SSH 目录：{path}"),
            None => "SSH 目录：未找到 HOME/.ssh".to_string(),
        };
        column = column.child(
            h_flex()
                .gap_3()
                .items_center()
                .flex_wrap()
                .child(
                    Button::new("ssh-manager-refresh")
                        .label(refresh_label)
                        .small()
                        .outline()
                        .disabled(snapshot.loading)
                        .on_click(|_, _, cx: &mut App| refresh_ssh_manager(cx)),
                )
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from("ssh-dir-path")))
                        .test_support()
                        .aria_label(dir_line.clone())
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(SharedString::from(dir_line)),
                ),
        );

        if snapshot.listing.is_none() && snapshot.error.is_none() {
            let loading_text = if snapshot.loading {
                "正在后台扫描 ~/.ssh/*.pub、ssh-add -l 与 GPG 环境…"
            } else {
                "尚未加载 SSH 列表：点击「刷新 SSH key / agent」。"
            };
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from("ssh-agent-summary")))
                    .test_support()
                    .aria_label(loading_text)
                    .text_sm()
                    .text_color(muted)
                    .child(loading_text),
            );
        }

        if let Some(listing) = &snapshot.listing {
            let agent = &listing.agent;
            let agent_summary = ssh_agent_state_label(agent);
            let unavailable = ssh_agent_unavailable(agent);
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from("ssh-agent-summary")))
                    .test_support()
                    .aria_label(agent_summary.clone())
                    .text_sm()
                    .text_color(if unavailable {
                        rgb(0xf0b44c)
                    } else {
                        rgb(0x2fbf71)
                    })
                    .whitespace_normal()
                    .child(SharedString::from(agent_summary.clone())),
            );
            let sock_line = format!(
                "SSH_AUTH_SOCK：{}",
                agent
                    .auth_sock
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "未设置".to_string())
            );
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from("ssh-agent-sock")))
                    .test_support()
                    .aria_label(sock_line.clone())
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(sock_line)),
            );
            if unavailable {
                let warning_text = format!(
                    "⚠ {agent_summary}。提示：请确认 ssh-agent 服务已启动、SSH_AUTH_SOCK 正确；Bosk 不会自动启动 agent 或改写配置，处理后点击「刷新 SSH key / agent」。"
                );
                column = column.child(
                    div()
                        .id(ElementId::Name(SharedString::from("ssh-agent-unavailable")))
                        .test_support()
                        .aria_label(warning_text.clone())
                        .text_sm()
                        .text_color(rgb(0xf0b44c))
                        .whitespace_normal()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(rgb(0x2a2214))
                        .border_1()
                        .border_color(rgb(0x6e5624))
                        .child(SharedString::from(warning_text)),
                );
            }

            if !listing.warnings.is_empty() {
                let mut warnings_box = v_flex().gap_1().w_full();
                for (ix, warning) in listing.warnings.iter().take(MAX_SSH_WARNING_ROWS).enumerate() {
                    warnings_box = warnings_box.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "ssh-manager-warning-{ix}"
                            ))))
                            .text_size(px(11.0))
                            .text_color(rgb(0xf0b44c))
                            .whitespace_normal()
                            .child(SharedString::from(format!("提示：{warning}"))),
                    );
                }
                if listing.warnings.len() > MAX_SSH_WARNING_ROWS {
                    warnings_box = warnings_box.child(
                        div().text_size(px(11.0)).text_color(muted).child(
                            SharedString::from(format!(
                                "… 其余 {} 条提示省略",
                                listing.warnings.len() - MAX_SSH_WARNING_ROWS
                            )),
                        ),
                    );
                }
                column = column.child(
                    div()
                        .id(ElementId::Name(SharedString::from("ssh-manager-warnings")))
                        .test_support()
                        .aria_label("SSH key / agent 扫描提示列表")
                        .child(warnings_box),
                );
            }

            if listing.keys.is_empty() {
                column = column.child(
                    div()
                        .id(ElementId::Name(SharedString::from("ssh-key-empty")))
                        .test_support()
                        .text_sm()
                        .text_color(muted)
                        .child("未找到 *.pub 公钥文件，也未发现 agent 已加载身份。"),
                );
            } else {
                let mut list = v_flex().gap_2().w_full();
                for (ix, entry) in listing.keys.iter().take(MAX_SSH_KEY_ROWS).enumerate() {
                    list = list.child(render_ssh_key_row(ix, entry, border, foreground, muted));
                }
                if listing.keys.len() > MAX_SSH_KEY_ROWS {
                    list = list.child(
                        div().text_size(px(11.0)).text_color(muted).child(
                            SharedString::from(format!(
                                "… 其余 {} 个 key 省略（共 {} 个，仅展示前 {MAX_SSH_KEY_ROWS} 个）",
                                listing.keys.len() - MAX_SSH_KEY_ROWS,
                                listing.keys.len()
                            )),
                        ),
                    );
                }
                column = column.child(list);
            }
        }

        if let Some(error) = &snapshot.error {
            let text = format!("SSH key 列表读取错误：{error}");
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from("ssh-manager-error")))
                    .test_support()
                    .aria_label(text.clone())
                    .text_sm()
                    .text_color(rgb(0xef6e5e))
                    .whitespace_normal()
                    .child(SharedString::from(text)),
            );
        }

        column.into_any_element()
    })
    .id("ssh-agent-manager-item")
    .keywords(["SSH", "ssh-agent", "公钥", "in_agent", "ssh-add", "agent"])
}

fn render_ssh_key_row(
    ix: usize,
    entry: &SshKeyEntry,
    border: gpui_kit::Hsla,
    foreground: gpui_kit::Hsla,
    muted: gpui_kit::Hsla,
) -> AnyElement {
    let name = ssh_entry_name(entry);
    let key_type = if entry.key_type.is_empty() {
        "未知类型".to_string()
    } else {
        entry.key_type.clone()
    };
    let fingerprint = entry
        .fingerprint
        .clone()
        .unwrap_or_else(|| "未知（ssh-keygen 指纹不可用）".to_string());
    let comment = entry
        .comment
        .clone()
        .filter(|c| !c.trim().is_empty())
        .unwrap_or_else(|| "（无注释）".to_string());
    let in_agent_text = format!("in_agent: {}", entry.in_agent);
    let in_agent_short = if entry.in_agent {
        "已加载"
    } else {
        "未加载"
    };
    let in_agent_color: gpui_kit::Hsla = if entry.in_agent {
        rgb(0x2fbf71).into()
    } else {
        muted
    };
    let row_aria = format!(
        "名称 {name} · 类型 {key_type} · 指纹 {fingerprint} · 注释 {comment} · {in_agent_text}（{in_agent_short}）"
    );
    let source_line = match &entry.path {
        Some(path) => format!("路径：{}", path.display()),
        None => "来源：仅存在于 ssh-agent（无对应 .pub 文件）".to_string(),
    };

    v_flex()
        .id(ElementId::Name(SharedString::from(format!(
            "ssh-key-row-{ix}"
        ))))
        .test_support()
        .aria_label(row_aria)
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
                .items_center()
                .flex_wrap()
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "ssh-key-name-{ix}"
                        ))))
                        .text_sm()
                        .text_color(foreground)
                        .child(SharedString::from(name)),
                )
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "ssh-key-type-{ix}"
                        ))))
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(SharedString::from(key_type)),
                )
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "ssh-key-in-agent-{ix}"
                        ))))
                        .test_support()
                        .aria_label(format!("{in_agent_text}（{in_agent_short}）"))
                        .text_size(px(11.0))
                        .text_color(in_agent_color)
                        .child(SharedString::from(in_agent_text)),
                ),
        )
        .child(
            h_flex()
                .gap_3()
                .flex_wrap()
                .text_size(px(11.0))
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "ssh-key-fingerprint-{ix}"
                        ))))
                        .text_color(foreground)
                        .child(SharedString::from(format!("指纹：{fingerprint}"))),
                )
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "ssh-key-comment-{ix}"
                        ))))
                        .text_color(muted)
                        .child(SharedString::from(format!("注释：{comment}"))),
                ),
        )
        .child(
            div()
                .text_size(px(10.0))
                .text_color(muted)
                .child(SharedString::from(source_line)),
        )
        .into_any_element()
}

/// Preferences → Commit Signing 追加的「GPG 程序与环境检查」分组。
pub fn gpg_environment_group() -> SettingGroup {
    SettingGroup::new()
        .title("GPG 程序与环境检查（#126）")
        .items([gpg_environment_item()])
}

fn gpg_environment_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        ensure_ssh_manager_loaded(cx);
        let snapshot = ssh_manager_snapshot(cx);
        let muted = cx.theme().muted_foreground;
        let mut column = v_flex()
            .gap_2()
            .w_full()
            .child(
                div()
                    .text_sm()
                    .child("GPG 程序路径 / 版本 / 可用性（只读检查）"),
            )
            .child(div().text_sm().text_color(muted).whitespace_normal().child(
                "仅执行 `gpg --version` 做环境检查并读取 `git config gpg.program`；\
                     不修改 git/gpg 配置、不生成密钥、不配置 pinentry。",
            ))
            .child(
                h_flex().child(
                    Button::new("gpg-env-refresh")
                        .label(if snapshot.loading {
                            "检查中…"
                        } else {
                            "刷新 GPG 检查"
                        })
                        .small()
                        .outline()
                        .disabled(snapshot.loading)
                        .on_click(|_, _, cx: &mut App| refresh_ssh_manager(cx)),
                ),
            );

        if let Some(gpg) = &snapshot.gpg {
            let summary = gpg.summary_label();
            column = column
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from("gpg-env-status")))
                        .test_support()
                        .aria_label(summary.clone())
                        .text_sm()
                        .text_color(if gpg.available {
                            rgb(0x2fbf71)
                        } else {
                            rgb(0xef6e5e)
                        })
                        .whitespace_normal()
                        .child(SharedString::from(gpg.status_line())),
                )
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from("gpg-env-program")))
                        .test_support()
                        .aria_label(format!("GPG 程序路径：{}", gpg.program_path))
                        .text_size(px(12.0))
                        .text_color(muted)
                        .child(SharedString::from(format!(
                            "GPG 程序路径：{}",
                            gpg.program_path
                        ))),
                )
                .child({
                    let git_line = format!(
                        "git config gpg.program：{}",
                        gpg.git_config_program
                            .as_deref()
                            .unwrap_or("未设置（自动探测 / Bosk 设置）")
                    );
                    div()
                        .id(ElementId::Name(SharedString::from("gpg-env-git-config")))
                        .test_support()
                        .aria_label(git_line.clone())
                        .text_size(px(12.0))
                        .text_color(muted)
                        .child(SharedString::from(git_line))
                });
            if let Some(raw) = &gpg.version_raw {
                let version_line = format!(
                    "GPG 版本：{} · {}",
                    gpg.version.as_deref().unwrap_or("未知"),
                    raw
                );
                column = column.child(
                    div()
                        .id(ElementId::Name(SharedString::from("gpg-env-version")))
                        .test_support()
                        .aria_label(version_line.clone())
                        .text_sm()
                        .child(SharedString::from(version_line)),
                );
            }
            if let Some(error) = &gpg.error {
                let error_text = format!("GPG 不可用详情：{error}");
                column = column.child(
                    div()
                        .id(ElementId::Name(SharedString::from("gpg-env-error")))
                        .test_support()
                        .aria_label(error_text.clone())
                        .text_size(px(11.0))
                        .text_color(rgb(0xef6e5e))
                        .whitespace_normal()
                        .child(SharedString::from(error_text)),
                );
            }
        } else {
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from("gpg-env-status")))
                    .test_support()
                    .aria_label("GPG 检查尚未完成")
                    .text_sm()
                    .text_color(muted)
                    .child("GPG 检查尚未完成（自动加载中或点击「刷新 GPG 检查」）"),
            );
        }

        column.into_any_element()
    })
    .id("gpg-environment-item")
    .keywords(["GPG", "gpg", "gpg.program", "版本", "环境检查"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use signing::SshAgentKey;

    #[test]
    fn effective_ssh_dir_prefers_explicit_dir_then_injected_home() {
        let overrides = SshManagerTestOverrides {
            home_dir: Some(PathBuf::from("/home/fixture")),
            ..SshManagerTestOverrides::default()
        };
        assert_eq!(
            effective_ssh_dir(Some(&overrides)),
            Some(PathBuf::from("/home/fixture/.ssh"))
        );
        let explicit = SshManagerTestOverrides {
            ssh_dir: Some(PathBuf::from("/custom/keys")),
            home_dir: Some(PathBuf::from("/home/fixture")),
            ..SshManagerTestOverrides::default()
        };
        assert_eq!(
            effective_ssh_dir(Some(&explicit)),
            Some(PathBuf::from("/custom/keys"))
        );
    }

    #[test]
    fn agent_labels_distinguish_loaded_no_identities_and_unavailable() {
        let base = SshAgentInfo {
            auth_sock: Some(PathBuf::from("/tmp/agent.sock")),
            state: SshAgentState::IdentitiesLoaded,
            keys: vec![SshAgentKey {
                bits: Some(256),
                fingerprint: "SHA256:abc".to_string(),
                comment: None,
                key_type: Some("ssh-ed25519".to_string()),
            }],
            message: None,
        };
        assert!(ssh_agent_state_label(&base).contains("已加载 1 个身份"));
        assert!(!ssh_agent_unavailable(&base));

        let no_id = SshAgentInfo {
            state: SshAgentState::NoIdentities,
            keys: Vec::new(),
            ..base.clone()
        };
        assert!(ssh_agent_state_label(&no_id).contains("未加载任何 key"));
        assert!(!ssh_agent_unavailable(&no_id));

        for state in [SshAgentState::NoAgent, SshAgentState::Unavailable] {
            let bad = SshAgentInfo {
                state,
                keys: Vec::new(),
                message: Some("connect failed".to_string()),
                ..base.clone()
            };
            assert!(ssh_agent_unavailable(&bad));
            assert!(ssh_agent_state_label(&bad).starts_with("SSH agent 不可用"));
        }
    }

    #[test]
    fn gpg_status_labels_cover_available_and_missing() {
        let ok = GpgEnvironmentStatus {
            program: "gpg".to_string(),
            program_path: "/usr/bin/gpg".to_string(),
            git_config_program: None,
            available: true,
            version: Some("2.4.9".to_string()),
            version_raw: Some("gpg (GnuPG) 2.4.9".to_string()),
            error: None,
        };
        assert!(ok.status_line().contains("可用"));
        assert!(ok.summary_label().contains("2.4.9"));
        assert!(ok.summary_label().contains("/usr/bin/gpg"));

        let missing = GpgEnvironmentStatus {
            available: false,
            version: None,
            error: Some("tool not found".to_string()),
            ..ok
        };
        assert!(missing.status_line().contains("不可用"));
        assert!(missing.summary_label().contains("GPG 不可用"));
    }
}
