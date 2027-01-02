//! Preferences 面板（issue #63 / docs/plan.md §10.13，需求⑪）。
//!
//! 基于 gpui-kit 1.2.0 自带的 `setting` 框架（侧栏分组页签 + 内置搜索 +
//! 页级「恢复默认」），页签：General / Git / Commit Signing（#105）/
//! Identities（#92 身份档案 / 规则 / SSH key / 同步 git config）/
//! Accounts & Profiles（GitHub 账号连接 #65 + Profiles/SSH 占位）/ External Tools /
//! Appearance / Repository（含 #92 仓库级 Identity 分组）/ Advanced / AI（#133：
//! provider 配置 + API key 只进 keychain + 脱敏规则 + 每仓库同意管理）。
//! 新增 AI 页追加在末尾（索引 9），不改变既有页签索引（Commit Signing=2、Identities=3、
//! Repository=7）。
//! #126 不新增页签、不改既有页签索引：Commit Signing 页追加 SSH 公钥/agent 与 GPG
//! 环境只读检查分组；Accounts & Profiles 页并入 `AccountManager` 多账号凭据管理；
//! Repository 页追加 Git LFS 检测详情与 InstallHint 展示。
//!
//! - 每个字段经 [`SettingField`] 的 get/set 闭包直接读写
//!   [`SettingsGlobal`]（`cx.global`）：get 读合并后的有效值，
//!   set 写用户层并原子落盘；
//! - Repository 页签是仓库级覆盖入口：仅 [`repo_scoped_keys`] 列出的键，
//!   写 `<repo>/.git/bosk-settings.json`，与全局值有「本仓库覆盖 /
//!   跟随全局」徽章区分，可逐项「恢复继承」；
//! - 敏感值不入 JSON（见 [`settings::is_secret_key`]），占位按钮一律
//!   disabled 并在说明里注明接入 issue，不做假交互。
//!
//! 打开方式：`Cmd/Cmd+,`（[`crate::workbench::preferences_key_bindings`]）
//! 或标签条上的 Preferences 按钮 → [`open_preferences`]。

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::component::button::Button;
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::dialog::{DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::setting::{
    NumberFieldOptions, SelectIndex, SettingField, SettingGroup, SettingItem, SettingPage,
    Settings, SettingsState,
};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    App, AppContext as _, Entity, Global, IntoElement, ParentElement as _, SharedString,
    Styled as _, Subscription, Window, div, px, rgb,
};
use serde_json::{Value, json};

use github::{
    AuthMethod, AuthenticatedUser, DEFAULT_DEVICE_FLOW_SCOPES, DeviceFlow, DeviceFlowError,
    DeviceFlowPoll, GhCli, GitHubError, GitHubHost, KeyringTokenStore, SecretToken,
    connect_with_device_token, connect_with_gh_cli, connect_with_pat, delete_host_token,
    resolve_client_id_from_env,
};

use crate::settings::{
    CustomCommand, EXPORT_SANITIZATION_NOTE, SettingsStore, default_value_for_key,
    format_custom_commands, keys, parse_custom_commands, parse_env_vars, repo_scoped_keys,
};

/// 挂到 `App` 上的设置全局：持有一个 [`SettingsStore`]。
///
/// `main` 在打开窗口前 `set_global`；面板字段闭包与标签切换都经它读写。
pub struct SettingsGlobal {
    pub store: SettingsStore,
}

impl Global for SettingsGlobal {}

// ---------------------------------------------------------------------------
// 字段读写助手（所有面板闭包共用）
// ---------------------------------------------------------------------------

fn settings_store(cx: &App) -> &SettingsStore {
    &cx.global::<SettingsGlobal>().store
}

/// 面板字段写回闭包（文本 → 设置层），抽别名以压低类型复杂度。
type FieldWriter = Rc<dyn Fn(String, &mut App)>;

fn save_user_setting(key: &'static str, value: Value, cx: &mut App) {
    let result = cx.global_mut::<SettingsGlobal>().store.set_user(key, value);
    if let Err(err) = result {
        eprintln!("ui-workbench: 保存设置 {key} 失败：{err}");
    }
    cx.refresh_windows();
}

fn save_repo_setting(key: &'static str, value: Value, cx: &mut App) {
    let result = cx.global_mut::<SettingsGlobal>().store.set_repo(key, value);
    if let Err(err) = result {
        eprintln!("ui-workbench: 保存仓库级设置 {key} 失败：{err}");
    }
    cx.refresh_windows();
}

fn remove_repo_setting(key: &'static str, cx: &mut App) {
    let result = cx.global_mut::<SettingsGlobal>().store.remove_repo(key);
    if let Err(err) = result {
        eprintln!("ui-workbench: 移除仓库级设置 {key} 失败：{err}");
    }
    cx.refresh_windows();
}

fn resolved_str(cx: &App, key: &'static str) -> String {
    settings_store(cx)
        .resolve_value(key)
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn resolved_bool(cx: &App, key: &'static str) -> bool {
    settings_store(cx)
        .resolve_value(key)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn resolved_f64(cx: &App, key: &'static str) -> f64 {
    settings_store(cx)
        .resolve_value(key)
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
}

/// 自定义命令的文本编辑视图（存储始终是结构化 JSON 数组）。
fn custom_commands_text(cx: &App) -> String {
    let commands: Vec<CustomCommand> = settings_store(cx)
        .resolve_value(keys::EXTERNAL_CUSTOM_COMMANDS)
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    format_custom_commands(&commands)
}

// ---------------------------------------------------------------------------
// 常规字段构造器（switch / input / number / dropdown / textarea）
// ---------------------------------------------------------------------------

fn bool_item(key: &'static str, title: &'static str, description: &'static str) -> SettingItem {
    let default = default_value_for_key(key)
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    SettingItem::new(
        title,
        SettingField::switch(
            move |cx| resolved_bool(cx, key),
            move |v, cx| save_user_setting(key, json!(v), cx),
        )
        .default_value(default),
    )
    .id(key)
    .description(description)
}

fn string_item(key: &'static str, title: &'static str, description: &'static str) -> SettingItem {
    let default = SharedString::from(
        default_value_for_key(key)
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
    );
    SettingItem::new(
        title,
        SettingField::input(
            move |cx| SharedString::from(resolved_str(cx, key)),
            move |v: SharedString, cx| save_user_setting(key, json!(v.to_string()), cx),
        )
        .default_value(default),
    )
    .id(key)
    .description(description)
}

fn number_item_u32(
    key: &'static str,
    title: &'static str,
    description: &'static str,
    min: f64,
    max: f64,
    step: f64,
) -> SettingItem {
    let default = default_value_for_key(key)
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    SettingItem::new(
        title,
        SettingField::number_input(
            NumberFieldOptions { min, max, step },
            move |cx| resolved_f64(cx, key),
            move |v, cx| {
                let v = v.round().clamp(0.0, u32::MAX as f64) as u32;
                save_user_setting(key, json!(v), cx)
            },
        )
        .default_value(default),
    )
    .id(key)
    .description(description)
}

fn number_item_f64(
    key: &'static str,
    title: &'static str,
    description: &'static str,
    min: f64,
    max: f64,
    step: f64,
) -> SettingItem {
    let default = default_value_for_key(key)
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    SettingItem::new(
        title,
        SettingField::number_input(
            NumberFieldOptions { min, max, step },
            move |cx| resolved_f64(cx, key),
            move |v, cx| save_user_setting(key, json!(v), cx),
        )
        .default_value(default),
    )
    .id(key)
    .description(description)
}

fn dropdown_item(
    key: &'static str,
    title: &'static str,
    description: &'static str,
    options: &'static [(&'static str, &'static str)],
) -> SettingItem {
    let default = SharedString::from(
        default_value_for_key(key)
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
    );
    let opts: Vec<(SharedString, SharedString)> = options
        .iter()
        .map(|(value, label)| (SharedString::from(*value), SharedString::from(*label)))
        .collect();
    SettingItem::new(
        title,
        SettingField::dropdown(
            opts,
            move |cx| SharedString::from(resolved_str(cx, key)),
            move |v: SharedString, cx| save_user_setting(key, json!(v.to_string()), cx),
        )
        .default_value(default),
    )
    .id(key)
    .description(description)
}

/// 多行文本项（自定义环境变量 / 自定义命令的行式编辑视图）。
///
/// 存储契约：环境变量是 `KEY=VALUE; K2=V2` 单字符串；自定义命令是
/// 结构化 JSON 数组（见 [`parse_custom_commands`]）。解析失败的输入
/// 不写盘（说明文案里注明格式）。
fn textarea_item(key: &'static str, title: &'static str, description: &'static str) -> SettingItem {
    SettingItem::new(
        title,
        SettingField::render(move |_options, window, cx| {
            let text = textarea_text(key, cx);
            let state =
                window.use_keyed_state(SharedString::from(format!("textarea-state-{key}")), cx, {
                    let text = text.clone();
                    move |window, cx| {
                        let ta = cx.new(|cx| TextareaState::new(window, cx).default_value(text));
                        let writer: FieldWriter =
                            Rc::new(move |value, cx| textarea_write(key, value, cx));
                        let _subscription = cx.subscribe(&ta, {
                            let writer = writer.clone();
                            move |state: &mut TextAreaFieldState, _ta, event: &InputEvent, cx| {
                                if matches!(event, InputEvent::Change) {
                                    let value = state.ta.read(cx).value().to_string();
                                    writer(value, cx);
                                }
                            }
                        });
                        TextAreaFieldState { ta, _subscription }
                    }
                });
            // 设置在面板外被改（恢复默认）时同步回显。
            state.update(cx, |state, cx| {
                let text = textarea_text(key, cx);
                if state.ta.read(cx).value() != text {
                    state.ta.update(cx, |ta, cx| {
                        ta.set_value(SharedString::from(text), window, cx)
                    });
                }
            });
            Textarea::new(&state.read(cx).ta)
                .h(px(96.0))
                .bordered(true)
                .into_any_element()
        })
        .on_reset(
            move |cx| {
                let default = default_value_for_key(key)
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                textarea_text(key, cx) != default
            },
            move |_, cx| textarea_write(key, String::new(), cx),
        ),
    )
    .id(key)
    .description(description)
}

struct TextAreaFieldState {
    ta: Entity<TextareaState>,
    _subscription: Subscription,
}

fn textarea_text(key: &'static str, cx: &App) -> String {
    if key == keys::EXTERNAL_CUSTOM_COMMANDS {
        custom_commands_text(cx)
    } else {
        resolved_str(cx, key)
    }
}

fn textarea_write(key: &'static str, text: String, cx: &mut App) {
    let value = if key == keys::EXTERNAL_CUSTOM_COMMANDS {
        match parse_custom_commands(&text) {
            Ok(commands) => serde_json::to_value(commands).unwrap_or_else(|_| json!([])),
            Err(err) => {
                eprintln!("ui-workbench: 自定义命令格式无效，未保存：{err}");
                return;
            }
        }
    } else if key == keys::GIT_CUSTOM_ENV_VARS {
        if let Err(err) = parse_env_vars(&text) {
            eprintln!("ui-workbench: 环境变量格式无效，未保存：{err}");
            return;
        }
        json!(text)
    } else {
        json!(text)
    };
    save_user_setting(key, value, cx);
}

// ---------------------------------------------------------------------------
// 仓库级覆盖项（Repository 页签）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum RepoFieldKind {
    Text,
    Number,
    Bool,
}

struct RepoInputState {
    input: Entity<InputState>,
    _subscription: Subscription,
}

/// 仓库级覆盖项：值写 `<repo>/.git/bosk-settings.json`；徽章区分
/// 「本仓库覆盖 / 跟随全局」；「恢复继承」移除覆盖（reset 语义）。
fn repo_override_item(
    key: &'static str,
    title: &'static str,
    description: &'static str,
    kind: RepoFieldKind,
) -> SettingItem {
    SettingItem::render(move |_options, window, cx| {
        let store = settings_store(cx);
        let overridden = store.is_repo_overridden(key);
        let muted = cx.theme().muted_foreground;

        let badge = if overridden {
            div()
                .px_1()
                .rounded_sm()
                .text_size(px(10.0))
                .bg(rgb(0x27436b))
                .text_color(rgb(0x9ecbff))
                .child("本仓库覆盖")
        } else {
            div()
                .px_1()
                .rounded_sm()
                .text_size(px(10.0))
                .bg(rgb(0x243040))
                .text_color(muted)
                .child("跟随全局")
        };

        let effective_text = match kind {
            RepoFieldKind::Bool => String::new(),
            RepoFieldKind::Number => {
                let v = resolved_f64(cx, key);
                format!("{}", v as u32)
            }
            RepoFieldKind::Text => resolved_str(cx, key),
        };

        let control: gpui_kit::AnyElement = match kind {
            RepoFieldKind::Bool => {
                let checked = resolved_bool(cx, key);
                Switch::new(SharedString::from(format!("repo-switch-{key}")))
                    .checked(checked)
                    .on_click(move |checked: &bool, _, cx: &mut App| {
                        save_repo_setting(key, json!(checked), cx)
                    })
                    .into_any_element()
            }
            RepoFieldKind::Text | RepoFieldKind::Number => {
                let state =
                    window.use_keyed_state(SharedString::from(format!("repo-input-{key}")), cx, {
                        let effective_text = effective_text.clone();
                        move |window, cx| {
                            let input = cx.new(|cx| {
                                InputState::new(window, cx).default_value(effective_text)
                            });
                            let write: FieldWriter = Rc::new({
                                move |value, cx| {
                                    if kind == RepoFieldKind::Number {
                                        match value.trim().parse::<u32>() {
                                            Ok(v) => save_repo_setting(key, json!(v), cx),
                                            Err(_) => {
                                                // 非法数字不落盘（输入框保留所见文本）。
                                            }
                                        }
                                    } else {
                                        save_repo_setting(key, json!(value), cx);
                                    }
                                }
                            });
                            let _subscription = cx.subscribe(&input, {
                                let write = write.clone();
                                move |state: &mut RepoInputState, _input, event: &InputEvent, cx| {
                                    if matches!(event, InputEvent::Change) {
                                        let value = state.input.read(cx).value().to_string();
                                        write(value, cx);
                                    }
                                }
                            });
                            RepoInputState {
                                input,
                                _subscription,
                            }
                        }
                    });
                state.update(cx, |state, cx| {
                    if state.input.read(cx).value() != effective_text {
                        state.input.update(cx, |input, cx| {
                            input.set_value(SharedString::from(effective_text.clone()), window, cx)
                        });
                    }
                });
                Input::new(&state.read(cx).input)
                    .w(px(240.0))
                    .into_any_element()
            }
        };

        let mut row = v_flex().gap_1().w_full().child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().text_sm().child(SharedString::from(title)))
                .child(badge),
        );
        row = row.child(
            div()
                .text_sm()
                .text_color(muted)
                .child(SharedString::from(description)),
        );
        let mut controls = h_flex().gap_2().items_center().child(control);
        if overridden {
            controls = controls.child(
                Button::new(SharedString::from(format!("repo-inherit-{key}")))
                    .label("恢复继承")
                    .ghost()
                    .small()
                    .on_click(move |_, _, cx: &mut App| remove_repo_setting(key, cx)),
            );
        }
        row = row.child(controls);
        row.into_any_element()
    })
    .id(SharedString::from(format!("repo-item-{key}")))
    .keywords([title, description])
    .on_reset(
        move |cx| settings_store(cx).is_repo_overridden(key),
        move |_, cx| remove_repo_setting(key, cx),
    )
}

/// Repository 页签顶部的当前仓库信息项。
fn repo_path_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let store = settings_store(cx);
        let line = match store.repo_path() {
            Some(path) => format!("当前仓库：{}", path.display()),
            None => "当前仓库：未打开仓库（打开仓库后此处显示仓库级设置）".to_string(),
        };
        div()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(SharedString::from(line))
            .into_any_element()
    })
    .keywords(["当前仓库", "仓库路径", "repository"])
}

// ---------------------------------------------------------------------------
// 占位项（未实现功能，一律 disabled，不做假交互）
// ---------------------------------------------------------------------------

fn placeholder_button_item(
    id: &'static str,
    title: &'static str,
    note: &'static str,
) -> SettingItem {
    SettingItem::render(move |_, _, cx| {
        v_flex()
            .gap_1()
            .w_full()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().child(SharedString::from(title))),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(note)),
            )
            .child(
                Button::new(id)
                    .label("待实现")
                    .disabled(true)
                    .small()
                    .outline(),
            )
            .into_any_element()
    })
    .id(id)
    .keywords([title, note])
}

/// General · 凭据组：忘记所有凭据（按钮占位）。
fn forget_credentials_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        v_flex()
            .gap_1()
            .w_full()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        "移除 Bosk 在 OS keychain 中保存的所有凭据（token / 密码）。\
                         占位：待 §6.2 凭据助手接入后启用（#61 调度线同批）。",
                    ),
            )
            .child(
                Button::new("forget-all-credentials")
                    .label("忘记所有凭据")
                    .disabled(true)
                    .small()
                    .outline(),
            )
            .into_any_element()
    })
    .id("forget-all-credentials")
    .keywords(["凭据", "credentials", "keychain", "忘记"])
}

/// Git · git config 编辑入口（显示真实路径，编辑动作占位）。
fn git_config_entry_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let store = settings_store(cx);
        let global_path = std::env::var_os("GIT_CONFIG_GLOBAL")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "~/.gitconfig".to_string());
        let repo_line = match store.repo_path() {
            Some(repo) => format!("本仓库：{}", repo.join(".git").join("config").display()),
            None => "本仓库：未打开仓库".to_string(),
        };
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child("git config 文件"))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(format!("全局：{global_path}"))),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(repo_line)),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        "说明：user.name / user.email 等兼容项目前存于 Bosk 设置层；\
                         写 git config 的读写接口（GitConfigCli，spawn `git config`）已实现于 \
                         settings.rs，面板自动同步在后续 issue 接入。",
                    ),
            )
            .child(
                Button::new("open-git-config-editor")
                    .label("打开 git config 编辑")
                    .disabled(true)
                    .small()
                    .outline(),
            )
            .into_any_element()
    })
    .id("git-config-entry")
    .keywords(["git config", "编辑", "配置文件"])
}

/// Advanced · 存储位置（真实路径）。
fn storage_paths_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let store = settings_store(cx);
        let user_line = format!("用户设置：{}", store.user_file().display());
        let repo_line = match store.repo_file() {
            Some(path) => format!("仓库覆盖：{}", path.display()),
            None => "仓库覆盖：未打开仓库".to_string(),
        };
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child("设置文件位置"))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(user_line)),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(repo_line)),
            )
            .into_any_element()
    })
    .id("storage-paths")
    .keywords(["存储", "文件", "路径", "settings.json"])
}

/// Advanced · 安全与导出说明（含脱敏提示）。
fn security_note_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        v_flex()
            .gap_1()
            .w_full()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        "安全红线：设置 JSON 不含任何密钥（API key / token 只进 OS keychain，\
                         keychain 集成在后续版本落地）；写入路径对敏感键名直接拒绝。",
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(EXPORT_SANITIZATION_NOTE)),
            )
            .child(
                Button::new("export-settings")
                    .label("导出设置…")
                    .disabled(true)
                    .small()
                    .outline(),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("外部工具命令将以参数数组执行、不拼 shell（执行层在后续 issue 落地）。"),
            )
            .into_any_element()
    })
    .id("security-note")
    .keywords(["安全", "导出", "脱敏", "keychain", "export"])
}

// ---------------------------------------------------------------------------
// 页签组装
// ---------------------------------------------------------------------------

/// 全部 Preferences 页（纯数据构造；字段闭包在渲染时读 `App` 全局）。
pub fn preferences_pages() -> Vec<SettingPage> {
    vec![
        general_page(),
        git_page(),
        crate::signing_ui::signing_page()
            .group(crate::ssh_keys_ui::ssh_key_agent_group())
            .group(crate::ssh_keys_ui::gpg_environment_group()),
        crate::identity_ui::page::identity_page(),
        accounts_page(),
        external_tools_page(),
        appearance_page(),
        repository_page().group(crate::lfs_ui::repository_lfs_group()),
        advanced_page(),
        crate::ai_settings::ai_page(),
    ]
}

fn general_page() -> SettingPage {
    SettingPage::new("General")
        .description("通用行为（v1.0 P1）")
        .groups([
            SettingGroup::new().title("后台同步").items([
                number_item_u32(
                    keys::AUTO_FETCH_INTERVAL,
                    "自动 fetch 间隔（分钟）",
                    "0 = 关闭。当前仅存储；由 #61（定时 fetch 远端，§10.12）消费。",
                    0.0,
                    60.0,
                    1.0,
                ),
                bool_item(
                    keys::AUTO_PRUNE,
                    "Auto-Prune",
                    "fetch 后自动清理已删除的远程跟踪引用（`--prune`）。当前仅存储；由 #61 消费。",
                ),
            ]),
            SettingGroup::new().title("仓库与克隆").items([
                string_item(
                    keys::DEFAULT_BRANCH_NAME,
                    "默认分支名",
                    "init / clone 新仓库时的默认分支名。",
                ),
                string_item(
                    keys::DEFAULT_CLONE_DIR,
                    "默认克隆目录",
                    "克隆目标父目录；留空则每次询问。",
                ),
                bool_item(
                    keys::REMEMBER_TABS,
                    "记住标签页与布局",
                    "已接入：关闭后启动不再恢复上次的仓库标签与 Dock 布局。",
                ),
                bool_item(
                    keys::DELETE_ORIG_FILES,
                    "合并后删除 .orig",
                    "占位：由后续合并流程消费。",
                ),
            ]),
            SettingGroup::new().title("历史加载").items([
                number_item_u32(
                    keys::INITIAL_COMMIT_COUNT,
                    "初始提交数",
                    "首屏加载的提交数上限；占位，由 #18 Commit Graph 消费。",
                    100.0,
                    100_000.0,
                    100.0,
                ),
                bool_item(
                    keys::LAZY_LOAD_HISTORY,
                    "懒加载历史",
                    "滚动到顶部时按需补拉更早提交；占位，由 #18 消费。",
                ),
            ]),
            SettingGroup::new().title("Windows 兼容").items([
                bool_item(
                    keys::WINDOWS_LONGPATHS,
                    "Windows 长路径",
                    "对应 git config `core.longpaths`；git config 同步方式见 Git 页签说明。",
                ),
                dropdown_item(
                    keys::WINDOWS_AUTOCRLF,
                    "AutoCRLF",
                    "对应 git config `core.autocrlf`。",
                    AUTO_CRLF_OPTIONS,
                ),
            ]),
            SettingGroup::new()
                .title("凭据")
                .item(forget_credentials_item()),
        ])
}

fn git_page() -> SettingPage {
    SettingPage::new("Git").description("Git 身份与可执行配置（提交签名已移至 Commit Signing 页签）").groups([
        SettingGroup::new().title("身份（全局）").items([
            string_item(
                keys::GIT_USER_NAME,
                "user.name",
                "全局提交作者名。本版存于 Bosk 设置层（写 git config 的接口已预留，见本页「git config」）；仓库级覆盖在 Repository 页签。",
            ),
            string_item(
                keys::GIT_USER_EMAIL,
                "user.email",
                "全局提交作者邮箱。语义同上；测试与读写均以临时 GIT_CONFIG_GLOBAL 隔离。",
            ),
        ]),
        SettingGroup::new().title("Git 可执行").items([string_item(
            keys::GIT_EXECUTABLE_PATH,
            "Git 可执行文件路径",
            "默认 PATH 上的 `git`；内置 Git（Embedded vs System）后续版本提供。",
        )]),
        SettingGroup::new().title("环境变量").items([textarea_item(
            keys::GIT_CUSTOM_ENV_VARS,
            "自定义环境变量",
            "每条 `KEY=VALUE`，以 `;` 分隔，例：`GIT_TRACE=1; GIT_SSH_COMMAND=ssh -i key`。随 git 命令注入；由后续执行层消费。",
        )]),
        SettingGroup::new()
            .title("git config")
            .item(git_config_entry_item()),
    ])
}

// ---------------------------------------------------------------------------
// Accounts & Profiles · GitHub 账号（issue #65）
// ---------------------------------------------------------------------------

/// Accounts 页运行时状态（仅进程内；token / device_code 绝不写 settings JSON）。
#[derive(Default)]
pub struct GitHubAccountsUiState {
    /// 操作代数：取消/断开/重新发起时递增，旧后台任务回写时据此丢弃结果。
    pub generation: u64,
    pub busy: bool,
    pub device_flow: Option<DeviceFlowUi>,
    pub error: Option<String>,
    pub notice: Option<String>,
}

/// Device Flow 进行中的 UI 状态（device_code 只留在内存）。
pub struct DeviceFlowUi {
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub status: String,
    pub device_code: SecretToken,
    pub host: GitHubHost,
    pub client_id: String,
    pub interval_secs: u64,
    pub expires_in_secs: u64,
}

/// 挂到 `App` 的 Accounts 运行时状态；首次渲染时懒注册。
#[derive(Default)]
pub struct GitHubAccountsUi {
    pub state: Arc<Mutex<GitHubAccountsUiState>>,
}

impl Global for GitHubAccountsUi {}

struct PatInputState {
    input: Entity<InputState>,
}

fn accounts_state(cx: &mut App) -> Arc<Mutex<GitHubAccountsUiState>> {
    if !cx.has_global::<GitHubAccountsUi>() {
        cx.set_global(GitHubAccountsUi::default());
    }
    cx.global::<GitHubAccountsUi>().state.clone()
}

fn with_accounts_state<R>(cx: &mut App, update: impl FnOnce(&mut GitHubAccountsUiState) -> R) -> R {
    let state = accounts_state(cx);
    let mut guard = state.lock().expect("accounts state mutex poisoned");
    update(&mut guard)
}

fn github_host_from_settings(cx: &App) -> Result<GitHubHost, GitHubError> {
    GitHubHost::parse(&resolved_str(cx, keys::GITHUB_HOST))
}

fn github_client_id_from_settings(cx: &App) -> Result<String, GitHubError> {
    let configured = resolved_str(cx, keys::GITHUB_CLIENT_ID);
    resolve_client_id_from_env(&configured)
}

/// 已连接状态文案（login 仅来自 settings 元数据；token 始终在 keychain）。
fn github_connected_status(login: &str, auth_method: &str, host: &str) -> Option<String> {
    let login = login.trim();
    if login.is_empty() {
        return None;
    }
    let method = AuthMethod::parse(auth_method)
        .map(AuthMethod::label)
        .unwrap_or("未知认证方式");
    Some(format!(
        "已连接：{login}（{method}）· host {host} · token 存于 OS keychain（service={}，account=host）",
        github::GITHUB_KEYCHAIN_SERVICE
    ))
}

fn set_github_error_without_operation(cx: &mut App, message: impl Into<String>) {
    let message = message.into();
    with_accounts_state(cx, |state| {
        state.error = Some(message);
        state.notice = None;
    });
    cx.refresh_windows();
}

/// 开始一次新的连接操作：递增代数、置 busy、清旧错误；已有操作时返回 `None`。
fn begin_github_operation(cx: &mut App, message: &str) -> Option<u64> {
    let generation = with_accounts_state(cx, |state| {
        if state.busy {
            return None;
        }
        state.generation = state.generation.wrapping_add(1);
        state.busy = true;
        state.error = None;
        state.notice = Some(message.to_string());
        state.device_flow = None;
        Some(state.generation)
    });
    if generation.is_some() {
        cx.refresh_windows();
    }
    generation
}

fn finish_github_error(cx: &mut App, generation: u64, message: impl Into<String>) {
    let message = message.into();
    with_accounts_state(cx, |state| {
        if state.generation != generation {
            return;
        }
        state.busy = false;
        state.device_flow = None;
        state.notice = None;
        state.error = Some(message);
    });
    cx.refresh_windows();
}

fn finish_github_connected(
    cx: &mut App,
    generation: u64,
    user: &AuthenticatedUser,
    method: AuthMethod,
    host_name: &str,
) {
    let still_active = with_accounts_state(cx, |state| state.generation == generation);
    if !still_active {
        return;
    }
    // 只写元数据到 settings JSON；token 已在前一步存入 OS keychain。
    save_user_setting(keys::GITHUB_HOST, json!(host_name), cx);
    save_user_setting(keys::GITHUB_LOGIN, json!(user.login), cx);
    save_user_setting(keys::GITHUB_AUTH_METHOD, json!(method.as_str()), cx);
    with_accounts_state(cx, |state| {
        if state.generation != generation {
            return;
        }
        state.busy = false;
        state.device_flow = None;
        state.error = None;
        state.notice = Some(format!(
            "已连接 GitHub 账号 {}（{}）",
            user.login,
            method.label()
        ));
    });
    cx.refresh_windows();
}

fn finish_github_error_async(cx: &mut gpui_kit::AsyncApp, generation: u64, message: String) {
    cx.update(move |cx| finish_github_error(cx, generation, message));
}

fn update_device_flow_status(cx: &mut App, generation: u64, status: String) {
    let updated = with_accounts_state(cx, |state| {
        if state.generation != generation {
            return false;
        }
        let Some(flow) = state.device_flow.as_mut() else {
            return false;
        };
        flow.status = status;
        true
    });
    if updated {
        cx.refresh_windows();
    }
}

fn update_device_flow_status_async(cx: &mut gpui_kit::AsyncApp, generation: u64, status: String) {
    cx.update(move |cx| update_device_flow_status(cx, generation, status));
}

fn connect_github_pat(cx: &mut App, token_text: String) {
    let token_text = token_text.trim().to_string();
    if token_text.is_empty() {
        set_github_error_without_operation(cx, "请输入 Fine-grained PAT（不能为空）");
        return;
    }
    let host = match github_host_from_settings(cx) {
        Ok(host) => host,
        Err(err) => {
            set_github_error_without_operation(cx, err.to_string());
            return;
        }
    };
    let Some(generation) =
        begin_github_operation(cx, "正在校验 PAT（GET /user）并写入 OS keychain…")
    else {
        return;
    };
    let host_name = host.name.clone();
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                let store = KeyringTokenStore::new();
                connect_with_pat(&store, &host, SecretToken::new(token_text))
            })
            .await;
        cx.update(move |cx| match result {
            Ok(user) => finish_github_connected(cx, generation, &user, AuthMethod::Pat, &host_name),
            Err(err) => finish_github_error(cx, generation, err.to_string()),
        });
    })
    .detach();
}

fn connect_github_from_gh_cli(cx: &mut App) {
    let host = match github_host_from_settings(cx) {
        Ok(host) => host,
        Err(err) => {
            set_github_error_without_operation(cx, err.to_string());
            return;
        }
    };
    let Some(generation) =
        begin_github_operation(cx, "正在从 gh CLI 读取 token（`gh auth token`）并校验…")
    else {
        return;
    };
    let host_name = host.name.clone();
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                let store = KeyringTokenStore::new();
                connect_with_gh_cli(&store, &host, &GhCli::new())
            })
            .await;
        cx.update(move |cx| match result {
            Ok(user) => {
                finish_github_connected(cx, generation, &user, AuthMethod::GhCli, &host_name)
            }
            Err(err) => finish_github_error(cx, generation, err.to_string()),
        });
    })
    .detach();
}

fn cancel_github_device_flow(cx: &mut App) {
    with_accounts_state(cx, |state| {
        state.generation = state.generation.wrapping_add(1);
        state.busy = false;
        state.device_flow = None;
        state.error = None;
        state.notice = Some("已取消 Device Flow 登录".to_string());
    });
    cx.refresh_windows();
}

fn disconnect_github(cx: &mut App) {
    let host = match github_host_from_settings(cx) {
        Ok(host) => host,
        Err(err) => {
            set_github_error_without_operation(cx, err.to_string());
            return;
        }
    };
    let generation = with_accounts_state(cx, |state| {
        state.generation = state.generation.wrapping_add(1);
        state.busy = true;
        state.device_flow = None;
        state.error = None;
        state.notice = Some("正在从 OS keychain 删除 token…".to_string());
        state.generation
    });
    cx.refresh_windows();
    let host_name = host.name.clone();
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                let store = KeyringTokenStore::new();
                delete_host_token(&store, &host)
            })
            .await;
        cx.update(move |cx| match result {
            Ok(()) => {
                let still_active = with_accounts_state(cx, |state| state.generation == generation);
                if !still_active {
                    return;
                }
                save_user_setting(keys::GITHUB_LOGIN, json!(""), cx);
                save_user_setting(keys::GITHUB_AUTH_METHOD, json!(""), cx);
                with_accounts_state(cx, |state| {
                    if state.generation != generation {
                        return;
                    }
                    state.busy = false;
                    state.device_flow = None;
                    state.error = None;
                    state.notice = Some(format!(
                        "已断开 GitHub 账号（host={host_name} 的 keychain token 已删除）"
                    ));
                });
                cx.refresh_windows();
            }
            Err(err) => finish_github_error(cx, generation, err.to_string()),
        });
    })
    .detach();
}

fn start_github_device_flow(cx: &mut App) {
    let host = match github_host_from_settings(cx) {
        Ok(host) => host,
        Err(err) => {
            set_github_error_without_operation(cx, err.to_string());
            return;
        }
    };
    let client_id = match github_client_id_from_settings(cx) {
        Ok(client_id) => client_id,
        Err(err) => {
            set_github_error_without_operation(cx, err.to_string());
            return;
        }
    };
    let Some(generation) = begin_github_operation(cx, "正在请求 GitHub Device Flow 设备码…")
    else {
        return;
    };
    cx.spawn(async move |cx| {
        let host_for_start = host.clone();
        let client_id_for_start = client_id.clone();
        let result = cx
            .background_executor()
            .spawn(async move {
                let flow = DeviceFlow::new(
                    host_for_start,
                    client_id_for_start,
                    DEFAULT_DEVICE_FLOW_SCOPES,
                )?;
                flow.start()
            })
            .await;
        cx.update(move |cx| match result {
            Ok(start) => {
                let still_active = with_accounts_state(cx, |state| state.generation == generation);
                if !still_active {
                    return;
                }
                let open_url = start
                    .verification_uri_complete
                    .clone()
                    .unwrap_or_else(|| start.verification_uri.clone());
                let interval = start.interval.max(1);
                let expires_in = start.expires_in;
                with_accounts_state(cx, |state| {
                    state.notice = None;
                    state.error = None;
                    state.busy = true;
                    state.device_flow = Some(DeviceFlowUi {
                        user_code: start.user_code.clone(),
                        verification_uri: start.verification_uri.clone(),
                        verification_uri_complete: start.verification_uri_complete.clone(),
                        status: format!("等待在浏览器中完成授权（每 {interval}s 轮询一次）…"),
                        device_code: start.device_code.clone(),
                        host: host.clone(),
                        client_id: client_id.clone(),
                        interval_secs: interval,
                        expires_in_secs: expires_in,
                    });
                });
                cx.refresh_windows();
                cx.open_url(&open_url);
                spawn_github_device_flow_poll(
                    cx,
                    generation,
                    host,
                    client_id,
                    start.device_code,
                    interval,
                    expires_in,
                );
            }
            Err(err) => finish_github_error(cx, generation, err.to_string()),
        });
    })
    .detach();
}

fn spawn_github_device_flow_poll(
    cx: &mut App,
    generation: u64,
    host: GitHubHost,
    client_id: String,
    device_code: SecretToken,
    initial_interval: u64,
    expires_in: u64,
) {
    cx.spawn(async move |cx| {
        let mut interval = initial_interval.max(1);
        let mut elapsed = 0u64;
        let mut polls = 0u32;
        loop {
            let active = cx.update(|cx| {
                with_accounts_state(cx, |state| {
                    state.generation == generation && state.device_flow.is_some()
                })
            });
            if !active {
                return;
            }
            if elapsed >= expires_in {
                finish_github_error_async(
                    cx,
                    generation,
                    GitHubError::DeviceFlow(DeviceFlowError::Timeout {
                        waited_secs: elapsed,
                    })
                    .to_string(),
                );
                return;
            }
            let step = interval.min(expires_in - elapsed);
            if step < interval {
                cx.background_executor()
                    .timer(Duration::from_secs(step))
                    .await;
                finish_github_error_async(
                    cx,
                    generation,
                    GitHubError::DeviceFlow(DeviceFlowError::Timeout {
                        waited_secs: expires_in,
                    })
                    .to_string(),
                );
                return;
            }
            cx.background_executor()
                .timer(Duration::from_secs(step))
                .await;
            elapsed += step;
            let active = cx.update(|cx| {
                with_accounts_state(cx, |state| {
                    state.generation == generation && state.device_flow.is_some()
                })
            });
            if !active {
                return;
            }
            let host_for_poll = host.clone();
            let client_id_for_poll = client_id.clone();
            let code_for_poll = device_code.clone();
            let poll_result = cx
                .background_executor()
                .spawn(async move {
                    let flow = DeviceFlow::new(
                        host_for_poll,
                        client_id_for_poll,
                        DEFAULT_DEVICE_FLOW_SCOPES,
                    )?;
                    flow.poll_once(&code_for_poll)
                })
                .await;
            polls += 1;
            match poll_result {
                Ok(DeviceFlowPoll::Pending) => {
                    let remaining = expires_in.saturating_sub(elapsed);
                    update_device_flow_status_async(
                        cx,
                        generation,
                        format!("等待授权…（已轮询 {polls} 次，剩余约 {remaining}s）"),
                    );
                }
                Ok(DeviceFlowPoll::SlowDown) => {
                    interval = interval.saturating_add(github::SLOW_DOWN_INCREMENT_SECS);
                    update_device_flow_status_async(
                        cx,
                        generation,
                        format!("GitHub 要求降低轮询频率（slow_down），间隔调整为 {interval}s"),
                    );
                }
                Ok(DeviceFlowPoll::Authorized(token)) => {
                    update_device_flow_status_async(
                        cx,
                        generation,
                        "已授权，正在校验并保存 token 到 OS keychain…".to_string(),
                    );
                    let host_for_connect = host.clone();
                    let connect_result = cx
                        .background_executor()
                        .spawn(async move {
                            let store = KeyringTokenStore::new();
                            connect_with_device_token(&store, &host_for_connect, token)
                        })
                        .await;
                    match connect_result {
                        Ok(user) => {
                            let host_name = host.name.clone();
                            cx.update(move |cx| {
                                finish_github_connected(
                                    cx,
                                    generation,
                                    &user,
                                    AuthMethod::DeviceFlow,
                                    &host_name,
                                );
                            });
                        }
                        Err(err) => {
                            finish_github_error_async(cx, generation, err.to_string());
                        }
                    }
                    return;
                }
                Err(err) => {
                    finish_github_error_async(cx, generation, err.to_string());
                    return;
                }
            }
        }
    })
    .detach();
}

fn github_account_status_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let host_input = resolved_str(cx, keys::GITHUB_HOST);
        let login = resolved_str(cx, keys::GITHUB_LOGIN);
        let auth_method = resolved_str(cx, keys::GITHUB_AUTH_METHOD);
        let (busy, device_flow, error, notice) = with_accounts_state(cx, |state| {
            (
                state.busy,
                state.device_flow.as_ref().map(|flow| {
                    (
                        flow.user_code.clone(),
                        flow.verification_uri.clone(),
                        flow.verification_uri_complete.clone(),
                        flow.status.clone(),
                    )
                }),
                state.error.clone(),
                state.notice.clone(),
            )
        });
        let muted = cx.theme().muted_foreground;
        let connected = github_connected_status(&login, &auth_method, &host_input);
        let status_line = match &connected {
            Some(line) => line.clone(),
            None => {
                let host_label = if host_input.trim().is_empty() {
                    "(未配置)".to_string()
                } else {
                    host_input.trim().to_string()
                };
                format!("未连接：host {host_label} 上尚未登录 GitHub 账号。")
            }
        };
        let mut column = v_flex()
            .gap_2()
            .w_full()
            .child(div().text_sm().child("GitHub 账号连接状态"))
            .child(div().text_sm().child(SharedString::from(status_line)));
        if let Some(error) = error {
            column = column.child(
                div()
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .child(SharedString::from(format!("错误：{error}"))),
            );
        }
        if let Some(notice) = notice {
            column = column.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(SharedString::from(notice)),
            );
        }
        if let Some((user_code, verification_uri, verification_uri_complete, status)) = device_flow {
            let open_url =
                verification_uri_complete.unwrap_or_else(|| verification_uri.clone());
            column = column.child(
                v_flex()
                    .gap_1()
                    .w_full()
                    .child(
                        div()
                            .text_sm()
                            .child(SharedString::from(format!("Device Flow 一次性代码：{user_code}"))),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(SharedString::from(format!(
                                "在浏览器打开 {verification_uri} 并输入上面的代码（已尝试自动打开）。"
                            ))),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(SharedString::from(status)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("github-device-open-browser")
                                    .label("打开浏览器")
                                    .small()
                                    .outline()
                                    .on_click(move |_, _, cx: &mut App| cx.open_url(&open_url)),
                            )
                            .child(
                                Button::new("github-device-cancel")
                                    .label("取消")
                                    .ghost()
                                    .small()
                                    .on_click(|_, _, cx: &mut App| cancel_github_device_flow(cx)),
                            ),
                    ),
            );
        }
        if !login.trim().is_empty() {
            column = column.child(
                Button::new("github-disconnect")
                    .label("断开 GitHub 账号")
                    .small()
                    .outline()
                    .disabled(busy)
                    .on_click(|_, _, cx: &mut App| disconnect_github(cx)),
            );
        }
        column.into_any_element()
    })
    .id("github-account-status")
    .keywords(["GitHub", "账号", "连接", "断开", "keychain", "login"])
}

fn github_device_flow_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let busy = with_accounts_state(cx, |state| state.busy);
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child("OAuth 2.0 Device Flow"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(
                        "浏览器授权：显示 user_code、打开浏览器并轮询（authorization_pending / slow_down / \
                         expired_token / access_denied 全状态机，默认 900s 过期）。需 OAuth App client_id 且已启用 Device Flow；\
                         scope 为 repo read:user。",
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("github-device-connect")
                            .label("使用 Device Flow 连接")
                            .small()
                            .outline()
                            .disabled(busy)
                            .on_click(|_, _, cx: &mut App| start_github_device_flow(cx)),
                    ),
            )
            .into_any_element()
    })
    .id("github-account-device-flow")
    .keywords(["GitHub", "Device Flow", "OAuth", "user_code", "浏览器"])
}

fn github_pat_item() -> SettingItem {
    SettingItem::render(|_, window, cx| {
        let busy = with_accounts_state(cx, |state| state.busy);
        let muted = cx.theme().muted_foreground;
        let input_state = window.use_keyed_state(
            "accounts-github-pat-input",
            cx,
            |window, cx| {
                let input = cx.new(|cx| InputState::new(window, cx).masked(true));
                PatInputState { input }
            },
        );
        let input_entity = input_state.read(cx).input.clone();
        let click_state = input_state.clone();
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child("Fine-grained PAT"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(
                        "输入后经 GET /user 校验并保存：token 只写入 OS keychain，绝不进入 settings JSON / 日志；\
                         UI 输入框在提交后立即清空。network 校验失败时显示错误原因（不含 token）。",
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Input::new(&input_entity).w(px(300.0)))
                    .child(
                        Button::new("github-pat-connect")
                            .label("验证并保存")
                            .small()
                            .outline()
                            .disabled(busy)
                            .on_click(move |_, window, cx: &mut App| {
                                let input_entity = click_state.read(cx).input.clone();
                                let raw = input_entity.read(cx).value().to_string();
                                input_entity.update(cx, |input, cx| {
                                    input.set_value(SharedString::default(), window, cx)
                                });
                                connect_github_pat(cx, raw);
                            }),
                    ),
            )
            .into_any_element()
    })
    .id("github-account-pat")
    .keywords(["GitHub", "PAT", "token", "Fine-grained", "keychain"])
}

fn github_gh_cli_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let busy = with_accounts_state(cx, |state| state.busy);
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_1()
            .w_full()
            .child(div().text_sm().child("复用 gh CLI 已登录 token"))
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(
                        "调用本机 `gh auth token`（子进程；不打印 token、失败不回显输出），再 GET /user 校验并存入 OS keychain。\
                         需要本机已安装 gh 并执行过 `gh auth login`。",
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("github-gh-cli-import")
                            .label("从 gh CLI 导入 token")
                            .small()
                            .outline()
                            .disabled(busy)
                            .on_click(|_, _, cx: &mut App| connect_github_from_gh_cli(cx)),
                    ),
            )
            .into_any_element()
    })
    .id("github-account-gh-cli")
    .keywords(["GitHub", "gh", "CLI", "token", "导入"])
}

fn accounts_page() -> SettingPage {
    SettingPage::new("Accounts & Profiles")
        .description(
            "GitHub 账号连接（#65：OAuth Device Flow / Fine-grained PAT / gh CLI；\
             token 只存 OS keychain，settings JSON 只存 host/login 元数据）+ 多账号凭据管理（#126：AccountManager）；\
             SSH 公钥 / ssh-agent 管理已接入 Commit Signing 页下方分组，Profiles 仍为 P2 占位。",
        )
        .groups([
            SettingGroup::new().title("GitHub 账号").items([
                github_account_status_item(),
                github_device_flow_item(),
                github_pat_item(),
                github_gh_cli_item(),
            ]),
            crate::accounts_ui::multi_account_group(),
            SettingGroup::new()
                .title("GitHub host 与 OAuth App")
                .items([
                    string_item(
                        keys::GITHUB_HOST,
                        "GitHub Host",
                        "`github.com` 或 GitHub Enterprise 主机名（如 `ghe.example.com`，可带端口）。\
                         GHE 使用 `https://<host>/api/v3`（REST）与 `https://<host>/api/graphql`（GraphQL）。",
                    ),
                    string_item(
                        keys::GITHUB_CLIENT_ID,
                        "OAuth App client_id",
                        "Device Flow 需要已启用 Device Flow 的 OAuth App client_id（非机密；非 client_secret）；\
                         留空则读取环境变量 `BOSK_GITHUB_CLIENT_ID`。仓库不内置真实 OAuth App，未配置时无法发起 Device Flow。",
                    ),
                ]),
            SettingGroup::new().title("Profiles（P2 占位）").items([
                placeholder_item_profiles(),
            ]),
        ])
}

fn placeholder_item_profiles() -> SettingItem {
    placeholder_button_item(
        "placeholder-profiles",
        "Profiles",
        "身份 / 集成 / 标签按 profile 隔离（GitKraken 风格）。",
    )
}

fn external_tools_page() -> SettingPage {
    SettingPage::new("External Tools").description("外部工具与自定义命令").groups([
        SettingGroup::new().title("编辑器 / 终端").items([
            string_item(
                keys::EXTERNAL_EDITOR,
                "外部编辑器",
                "占位 #46：打开文件用；命令以参数数组执行、不拼 shell。",
            ),
            string_item(
                keys::EXTERNAL_TERMINAL,
                "默认终端",
                "空 = 系统默认终端；占位。",
            ),
        ]),
        SettingGroup::new().title("Diff / Merge 工具").items([
            string_item(
                keys::EXTERNAL_DIFF_TOOL,
                "外部 Diff 工具",
                "命令；占位（#19 Diff 视图接入后消费）。",
            ),
            string_item(
                keys::EXTERNAL_DIFF_ARGS,
                "Diff 工具参数",
                "空格分隔；$LOCAL/$REMOTE 占位符替换由后续执行层实现。",
            ),
            string_item(
                keys::EXTERNAL_MERGE_TOOL,
                "外部 Merge 工具",
                "命令；占位。",
            ),
            string_item(
                keys::EXTERNAL_MERGE_ARGS,
                "Merge 工具参数",
                "空格分隔；占位符替换由后续执行层实现。",
            ),
        ]),
        SettingGroup::new().title("自定义命令").items([textarea_item(
            keys::EXTERNAL_CUSTOM_COMMANDS,
            "Custom Commands",
            "每行一条：`名称 | 命令 | 参数 | 快捷键`（快捷键可省略）。参数以空格分隔，支持占位符 $SHA / $FILE / $REPO / $BRANCH（由后续执行层替换）。",
        )]),
    ])
}

fn appearance_page() -> SettingPage {
    SettingPage::new("Appearance")
        .description("主题与 Diff 显示")
        .groups([
            SettingGroup::new().title("主题与格式").items([
                dropdown_item(
                    keys::APPEARANCE_THEME,
                    "主题",
                    "light / dark / system；#39 占位：本版只存值，不切换实际主题。",
                    THEME_OPTIONS,
                ),
                string_item(
                    keys::APPEARANCE_DATE_FORMAT,
                    "日期时间格式",
                    "提交时间的显示格式；占位。",
                ),
                number_item_u32(
                    keys::APPEARANCE_COMMIT_MESSAGE_RULER,
                    "提交信息 Ruler 列宽",
                    "提交信息编辑器的标尺列宽，0 = 关闭；占位。",
                    0.0,
                    200.0,
                    1.0,
                ),
            ]),
            SettingGroup::new().title("Diff").items([
                number_item_f64(
                    keys::APPEARANCE_DIFF_FONT_SIZE,
                    "Diff 字号",
                    "占位，由 #19 Diff 视图消费。",
                    8.0,
                    32.0,
                    0.5,
                ),
                number_item_f64(
                    keys::APPEARANCE_DIFF_TAB_WIDTH,
                    "Tab 宽度",
                    "占位，由 #19 消费。",
                    1.0,
                    16.0,
                    1.0,
                ),
                bool_item(
                    keys::APPEARANCE_DIFF_WORD_WRAP,
                    "自动换行（word wrap）",
                    "占位，由 #19 消费。",
                ),
                bool_item(
                    keys::APPEARANCE_DIFF_LINE_NUMBERS,
                    "显示行号",
                    "占位，由 #19 消费。",
                ),
                bool_item(
                    keys::APPEARANCE_DIFF_SYNTAX_HIGHLIGHTING,
                    "语法高亮",
                    "占位，由 #19 消费。",
                ),
                dropdown_item(
                    keys::APPEARANCE_DIFF_VIEW_MODE,
                    "Diff 视图模式",
                    "Inline（合并）或 Side-by-Side（分栏）；占位，由 #19 消费。",
                    DIFF_VIEW_MODE_OPTIONS,
                ),
            ]),
        ])
}

fn repository_page() -> SettingPage {
    SettingPage::new("Repository")
        .description(
            "本仓库设置：覆盖项写入 <repo>/.git/bosk-settings.json，不影响其它仓库；\
             Identity 分组显示生效身份 + 来源并支持显式绑定 / 解绑与 git config 对照。",
        )
        .groups([
            SettingGroup::new().item(repo_path_item()),
            SettingGroup::new()
                .title("Identity（仓库身份 · #92）")
                .items([crate::identity_ui::page::repo_identity_item()]),
            SettingGroup::new().title("本仓库覆盖").items([
                repo_override_item(
                    keys::GIT_USER_NAME,
                    "user.name",
                    "本仓库提交作者名；「恢复继承」回退到全局值。",
                    RepoFieldKind::Text,
                ),
                repo_override_item(
                    keys::GIT_USER_EMAIL,
                    "user.email",
                    "本仓库提交作者邮箱；「恢复继承」回退到全局值。",
                    RepoFieldKind::Text,
                ),
                repo_override_item(
                    keys::AUTO_FETCH_INTERVAL,
                    "自动 fetch 间隔（分钟）",
                    "仅合法数字会保存；0 = 关闭。覆盖全局默认（接 #61）。",
                    RepoFieldKind::Number,
                ),
                repo_override_item(
                    keys::AUTO_PRUNE,
                    "Auto-Prune",
                    "覆盖全局默认（接 #61）。",
                    RepoFieldKind::Bool,
                ),
            ]),
        ])
}

fn advanced_page() -> SettingPage {
    SettingPage::new("Advanced")
        .description("存储、安全与导出")
        .groups([
            SettingGroup::new()
                .title("存储位置")
                .item(storage_paths_item()),
            SettingGroup::new()
                .title("安全与导出")
                .item(security_note_item()),
        ])
}

// ---------------------------------------------------------------------------
// 下拉选项表
// ---------------------------------------------------------------------------

const THEME_OPTIONS: &[(&str, &str)] =
    &[("system", "跟随系统"), ("light", "浅色"), ("dark", "深色")];

const DIFF_VIEW_MODE_OPTIONS: &[(&str, &str)] = &[
    ("inline", "Inline（合并视图）"),
    ("side_by_side", "Side-by-Side（分栏）"),
];

const AUTO_CRLF_OPTIONS: &[(&str, &str)] = &[
    ("false", "false（原样检出）"),
    ("true", "true（检出转 CRLF）"),
    ("input", "input（提交转 LF）"),
];

/// 允许仓库级覆盖的键（供 Repository 页签与测试对齐）。
pub fn repository_page_keys() -> &'static [&'static str] {
    repo_scoped_keys()
}

// ---------------------------------------------------------------------------
// 对话框入口
// ---------------------------------------------------------------------------

/// 打开 Preferences 对话框（`Cmd/Ctrl+,` 或标签条按钮）。
pub fn open_preferences(window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, |dialog, _window, _cx| {
        dialog
            .title("Preferences")
            .width(px(980.0))
            .overlay_closable(true)
            .content(|content, _window, _cx| {
                content.child(
                    div()
                        .h(px(640.0))
                        .w_full()
                        .child(Settings::new("bosk-preferences").pages(preferences_pages())),
                )
            })
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().trigger(|button| button.label("关闭").outline())),
            )
    });
}

/// 「AI」页在 `preferences_pages()` 中的索引（追加在末尾，索引 9）。
pub const AI_PREFERENCES_PAGE_INDEX: usize = 9;
/// Commit Signing 页索引（#126 SSH key / agent / GPG 检查分组挂载在该页下方）。
pub const COMMIT_SIGNING_PREFERENCES_PAGE_INDEX: usize = 2;
/// Accounts & Profiles 页索引（#126 多账号凭据分组挂载在该页）。
pub const ACCOUNTS_PREFERENCES_PAGE_INDEX: usize = 4;
/// Repository 页索引（#126 LFS 详情分组挂载在该页）。
pub const REPOSITORY_PREFERENCES_PAGE_INDEX: usize = 7;

/// 打开 Preferences 并定位到任意指定页签与设置项（供 #126 演示/截图入口与「去设置」使用）。
pub fn open_preferences_section(window: &mut Window, cx: &mut App, page_ix: usize, item_id: &str) {
    let label = match page_ix {
        COMMIT_SIGNING_PREFERENCES_PAGE_INDEX => "Commit Signing",
        ACCOUNTS_PREFERENCES_PAGE_INDEX => "Accounts",
        REPOSITORY_PREFERENCES_PAGE_INDEX => "Repository",
        AI_PREFERENCES_PAGE_INDEX => "AI",
        _ => "Preferences",
    };
    open_preferences_tab_inner(
        window,
        cx,
        page_ix,
        "bosk-preferences-section-tab-state",
        "bosk-preferences-section",
        format!("Preferences · {label}"),
        Some(item_id.to_string()),
    );
}

/// 打开 Preferences 并直接定位到「AI」页（供 `--ai-conflict-demo` 截图与后续
/// 「去设置」入口使用）。
pub fn open_preferences_ai(window: &mut Window, cx: &mut App) {
    open_preferences_ai_inner(window, cx, None);
}

/// 打开 Preferences「AI」页并自动滚动到指定设置项（如 `"ai-api-key-item"`）。
pub fn open_preferences_ai_section(window: &mut Window, cx: &mut App, item_id: &str) {
    open_preferences_ai_inner(window, cx, Some(item_id.to_string()));
}

fn open_preferences_ai_inner(window: &mut Window, cx: &mut App, reveal_id: Option<String>) {
    open_preferences_tab_inner(
        window,
        cx,
        AI_PREFERENCES_PAGE_INDEX,
        "bosk-preferences-ai-tab-state",
        "bosk-preferences-ai",
        "Preferences · AI".to_string(),
        reveal_id,
    );
}

fn open_preferences_tab_inner(
    window: &mut Window,
    cx: &mut App,
    page_ix: usize,
    state_key: &'static str,
    control_id: &'static str,
    dialog_title: String,
    reveal_id: Option<String>,
) {
    window.open_dialog(cx, move |dialog, window, cx| {
        let state = window.use_keyed_state(SharedString::from(state_key), cx, |window, cx| {
            let mut state = SettingsState::new(window, cx);
            state.set_selected_index(
                SelectIndex {
                    page_ix,
                    group_ix: None,
                },
                cx,
            );
            state
        });
        let scheduled = Rc::new(std::cell::RefCell::new(false));
        let reveal_for_content = reveal_id.clone();
        dialog
            .title(dialog_title.clone())
            .width(px(1020.0))
            .overlay_closable(true)
            .content(move |content, window, cx| {
                if let Some(item_id) = reveal_for_content.clone()
                    && !*scheduled.borrow()
                {
                    *scheduled.borrow_mut() = true;
                    let st = state.clone();
                    let win_handle = window.window_handle();
                    cx.spawn(async move |cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(500))
                            .await;
                        let _ = win_handle.update(cx, |_view, _window, cx| {
                            st.update(cx, |s, cx| {
                                s.reveal_item(SharedString::from(item_id), cx);
                            });
                            cx.refresh_windows();
                        });
                    })
                    .detach();
                }
                content.child(
                    div().h(px(680.0)).w_full().child(
                        Settings::new(control_id)
                            .pages(preferences_pages())
                            .state(&state),
                    ),
                )
            })
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().trigger(|button| button.label("关闭").outline())),
            )
    });
}

// ---------------------------------------------------------------------------
// 测试（纯数据构造，不需要窗口）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_cover_all_ten_tabs() {
        let pages = preferences_pages();
        assert_eq!(
            pages.len(),
            10,
            "十个分组页签：General/Git/Commit Signing/Identities/Accounts/External/Appearance/Repository/Advanced/AI"
        );
    }

    #[test]
    fn repository_page_uses_repo_scoped_keys_only() {
        // Repository 页签覆盖项与存储层的 repo_scoped_keys 对齐。
        let scoped = repo_scoped_keys();
        for key in [
            keys::GIT_USER_NAME,
            keys::GIT_USER_EMAIL,
            keys::AUTO_FETCH_INTERVAL,
            keys::AUTO_PRUNE,
        ] {
            assert!(scoped.contains(&key), "{key} must be repo-scoped");
        }
    }

    #[test]
    fn github_account_status_text_uses_metadata_only() {
        assert_eq!(github_connected_status("", "pat", "github.com"), None);
        let line = github_connected_status("octocat", "device_flow", "ghe.example.com").unwrap();
        assert!(line.contains("octocat"), "{line}");
        assert!(line.contains("OAuth Device Flow"), "{line}");
        assert!(line.contains("ghe.example.com"), "{line}");
        assert!(line.contains("OS keychain"), "{line}");
        // 未知认证方式不 panic，回退标签。
        let unknown = github_connected_status("octocat", "future_method", "github.com").unwrap();
        assert!(unknown.contains("未知认证方式"), "{unknown}");
    }
}
