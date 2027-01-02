//! Preferences → Identities / Repository → Identity 的 GPUI 页面渲染（issue #92）。

use std::collections::HashMap;
use std::path::Path;

use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::setting::{SettingGroup, SettingItem, SettingPage};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ElementId, Entity, Focusable as _, Global,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, Window, div,
    px, rgb,
};

use identity::{IdentityProfile, IdentityStore, SigningFormat as IdentitySigningFormat};

use super::{
    IdentityUiState, ProfileDraft, ProfileField, RepoIdentityView, RuleKind,
    active_identity_display, current_home_dir, current_repo_path, current_sync_paths,
    git_config_compare_summary, identity_begin_edit_profile, identity_begin_new_profile,
    identity_bind_repo, identity_cancel_editor, identity_delete_profile, identity_editor_save,
    identity_editor_set, identity_editor_set_signing, identity_invalidate_repo_panel,
    identity_local_apply, identity_local_preview, identity_local_revert, identity_refresh,
    identity_rule_cancel_edit, identity_rule_delete, identity_rule_edit, identity_rule_save,
    identity_rule_select_profile, identity_rule_set_pattern, identity_scan_ssh_keys,
    identity_select_ssh_key, identity_set_default, identity_snapshot, identity_sync_apply,
    identity_sync_enabled, identity_sync_preview, identity_sync_revert_apply,
    identity_sync_revert_preview, identity_sync_select_profile, identity_sync_set_dir,
    identity_sync_use_current_repo, identity_unbind_repo, profile_display_name,
    profile_ssh_key_feedback, refresh_repo_panel, set_identity_sync_enabled, ssh_key_check_view,
};

/// Preferences → Identities 页（新增第 4 个页签，位于 Commit Signing 之后）。
pub fn identity_page() -> SettingPage {
    SettingPage::new("Identities")
        .description(
            "多身份档案与仓库级配置（docs/plan.md §10.16 / issue #92）：profile、默认 profile、\
             目录/remote 规则、SSH key 检查与显式「同步到 git config」（默认关闭；先预览 plan \
             再 apply，可 revert；只保存 key 路径，绝不保存私钥/passphrase）。",
        )
        .groups([
            SettingGroup::new()
                .title("Profiles（身份档案）")
                .items([identity_profiles_item()]),
            SettingGroup::new()
                .title("默认 Profile")
                .items([identity_default_item()]),
            SettingGroup::new()
                .title("目录规则（glob → profile）")
                .items([identity_rules_item(RuleKind::Dir)]),
            SettingGroup::new()
                .title("Remote URL 规则（pattern → profile）")
                .items([identity_rules_item(RuleKind::Remote)]),
            SettingGroup::new()
                .title("同步到 git config（显式开关 · 默认关闭）")
                .items([identity_sync_item()]),
            SettingGroup::new()
                .title("优先级与安全说明")
                .items([identity_notes_item()]),
        ])
}

// ---------------------------------------------------------------------------
// 基础控件
// ---------------------------------------------------------------------------

fn badge(label: impl Into<SharedString>, color: u32) -> AnyElement {
    div()
        .flex_none()
        .px_1()
        .rounded_sm()
        .bg(rgb(color).opacity(0.18))
        .text_color(rgb(color))
        .text_size(px(10.0))
        .child(label.into())
        .into_any_element()
}

fn action_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    enabled: bool,
    on_click: impl Fn(&mut App) + 'static,
) -> AnyElement {
    Button::new(id.into())
        .label(label.into())
        .small()
        .outline()
        .disabled(!enabled)
        .on_click(move |_, _, cx: &mut App| {
            on_click(cx);
        })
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
        .id(ElementId::Name(id.into()))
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

struct BoundInputState {
    input: Entity<InputState>,
    _subscription: Subscription,
}

/// 由 `bound_input` 创建的输入框实体注册表（稳定存在于 App 作用域，
/// 保证订阅不被重建，也便于测试聚焦真实 `InputState` 输入）。
#[derive(Default)]
struct IdentityInputRegistry {
    inputs: HashMap<&'static str, Entity<BoundInputState>>,
}

impl Global for IdentityInputRegistry {}

/// 按输入框元素 id 取回真实 `InputState` 实体（测试聚焦用；生产渲染不依赖）。
pub fn identity_input_state(cx: &App, key: &str) -> Option<Entity<InputState>> {
    let entity = cx.try_global::<IdentityInputRegistry>()?.inputs.get(key)?;
    Some(entity.read(cx).input.clone())
}

/// 与全局状态双向绑定的单行输入框：渲染时同步值，输入经 GPUI `InputEvent::Change`
/// 回写（原生交互与测试输入均走同一路径）。
fn bound_input(
    window: &mut Window,
    cx: &mut App,
    state_key: &'static str,
    element_id: &'static str,
    value: String,
    placeholder: &'static str,
    on_change: fn(&mut App, String),
) -> AnyElement {
    if !cx.has_global::<IdentityInputRegistry>() {
        cx.set_global(IdentityInputRegistry::default());
    }
    let existing = cx
        .global::<IdentityInputRegistry>()
        .inputs
        .get(state_key)
        .cloned();
    let state = match existing {
        Some(state) => state,
        None => {
            let initial = value.clone();
            let state = cx.new(|cx| {
                let input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .default_value(initial)
                        .placeholder(placeholder)
                });
                let _subscription = cx.subscribe(
                    &input,
                    move |_field: &mut BoundInputState, input, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            let value = input.read(cx).value().to_string();
                            on_change(cx, value);
                        }
                    },
                );
                BoundInputState {
                    input,
                    _subscription,
                }
            });
            cx.global_mut::<IdentityInputRegistry>()
                .inputs
                .insert(state_key, state.clone());
            state
        }
    };
    state.update(cx, |field, cx| {
        // 焦点在输入框内时绝不回写（GPUI 订阅回调可能在本帧渲染之后才收到
        // Change；若此时用尚未更新的草稿覆盖，会把刚键入的文字抹掉）。
        let focused = field.input.read(cx).focus_handle(cx).is_focused(window);
        if !focused && field.input.read(cx).value() != value {
            field.input.update(cx, |input, cx| {
                input.set_value(SharedString::from(value.clone()), window, cx);
            });
        }
    });
    Input::new(&state.read(cx).input)
        .id(element_id)
        .w(px(360.0))
        .h(px(28.0))
        .into_any_element()
}

fn labeled_input(
    label: &'static str,
    window: &mut Window,
    cx: &mut App,
    state_key: &'static str,
    value: String,
    placeholder: &'static str,
    on_change: fn(&mut App, String),
) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    v_flex()
        .gap_0p5()
        .w_full()
        .child(div().text_size(px(11.0)).text_color(muted).child(label))
        .child(bound_input(
            window,
            cx,
            state_key,
            state_key,
            value,
            placeholder,
            on_change,
        ))
        .into_any_element()
}

fn settings_text(cx: &App, key: &str) -> String {
    cx.try_global::<crate::preferences::SettingsGlobal>()
        .and_then(|global| global.store.resolve_value(key))
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn profile_summary_line(profile: &IdentityProfile) -> String {
    let user_name = if profile.user_name.trim().is_empty() {
        "（未填写）".to_string()
    } else {
        profile.user_name.clone()
    };
    let user_email = if profile.user_email.trim().is_empty() {
        "（未填写）".to_string()
    } else {
        profile.user_email.clone()
    };
    let ssh = profile
        .ssh_key
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "跟随系统 ssh config/agent".to_string());
    let host = profile
        .host_account
        .as_ref()
        .map(|account| format!("{}/{}", account.host, account.login))
        .unwrap_or_else(|| "未设置".to_string());
    let signing = profile
        .signing
        .as_ref()
        .map(|signing| {
            let key = signing.key.as_deref().unwrap_or("（无 key）");
            format!("{} · {key}（占位，接 #105）", signing.format.as_str())
        })
        .unwrap_or_else(|| "未设置（接 #105）".to_string());
    format!(
        "user.name: {user_name} · user.email: {user_email} · SSH key: {ssh} · host 账号: {host} · 签名: {signing}"
    )
}

// ---------------------------------------------------------------------------
// Profiles 项
// ---------------------------------------------------------------------------

fn identity_profiles_item() -> SettingItem {
    SettingItem::render(|_options, window, cx| {
        let snapshot = identity_snapshot(cx);
        let muted = cx.theme().muted_foreground;
        let home = current_home_dir(cx);

        let mut column = v_flex().gap_2().w_full();
        let mut header = h_flex().gap_2().items_center().child(
            div()
                .text_sm()
                .child("身份档案（持久化到 <state-dir>/identities.json）"),
        );
        header = header.child(action_button("identity-new-profile", "新建 Profile", true, |cx| {
            identity_begin_new_profile(cx)
        }));
        header = header.child(action_button("identity-refresh", "重新加载", true, |cx| {
            identity_refresh(cx)
        }));
        column = column.child(header);

        let config_path = snapshot.state_dir.as_ref().map(|dir| {
            IdentityStore::new(dir)
                .config_path()
                .display()
                .to_string()
        });
        column = column.child(
            div()
                .id("identity-storage-path")
                .test_support()
                .text_size(px(11.0))
                .text_color(muted)
                .child(SharedString::from(format!(
                    "配置文件：{}",
                    config_path.unwrap_or_else(|| "（未知状态目录）".to_string())
                ))),
        );

        if let Some(issue) = &snapshot.load_issue {
            column = column.child(
                div()
                    .id("identity-load-issue")
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .aria_label(issue.clone())
                    .child(SharedString::from(issue.clone())),
            );
        }
        if let Some(notice) = &snapshot.notice {
            column = column.child(
                div()
                    .id("identity-notice")
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0x2fbf71))
                    .aria_label(notice.clone())
                    .child(SharedString::from(notice.clone())),
            );
        }
        if let Some(error) = &snapshot.error {
            column = column.child(
                div()
                    .id("identity-error")
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .aria_label(error.clone())
                    .child(SharedString::from(error.clone())),
            );
        }

        if snapshot.config.profiles.is_empty() {
            column = column.child(
                div()
                    .id("identity-profiles-empty")
                    .test_support()
                    .text_sm()
                    .text_color(muted)
                    .child(
                        "尚未创建 profile：点击「新建 Profile」配置 name / user.name / user.email / \
                         SSH key（~/.ssh/*.pub 或路径）/ host 账号（可选）/ signing 占位。",
                    ),
            );
        }

        for profile in &snapshot.config.profiles {
            let is_default = snapshot.config.default_profile.as_deref() == Some(profile.id.as_str());
            let summary = profile_summary_line(profile);
            let display_name = profile_display_name(profile);
            let mut row = v_flex()
                .id(ElementId::Name(SharedString::from(format!(
                    "identity-profile-{}",
                    profile.id
                ))))
                .test_support()
                .gap_0p5()
                .w_full()
                .p_1()
                .rounded_sm()
                .border_1()
                .border_color(cx.theme().border);

            let mut row_header = h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .text_sm()
                        .child(SharedString::from(format!(
                            "{display_name}（{}）",
                            profile.id
                        ))),
                )
                .when(is_default, |el| el.child(badge("默认", 0x9ecbff)));
            let edit_id = profile.id.clone();
            row_header = row_header.child(action_button(
                format!("identity-edit-{}", profile.id),
                "编辑",
                true,
                move |cx| identity_begin_edit_profile(cx, &edit_id),
            ));
            let delete_id = profile.id.clone();
            row_header = row_header.child(action_button(
                format!("identity-delete-{}", profile.id),
                "删除",
                true,
                move |cx| identity_delete_profile(cx, &delete_id),
            ));
            row = row.child(row_header);
            row = row.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "identity-profile-summary-{}",
                        profile.id
                    ))))
                    .test_support()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .aria_label(summary.clone())
                    .child(SharedString::from(summary)),
            );
            if let Some(check) = profile_ssh_key_feedback(profile, home.as_deref()) {
                let text = check.summary();
                let color = if check.warning.is_some() {
                    rgb(0xf87171).into()
                } else {
                    muted
                };
                row = row.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "identity-profile-ssh-{}",
                            profile.id
                        ))))
                        .test_support()
                        .text_size(px(11.0))
                        .text_color(color)
                        .aria_label(text.clone())
                        .child(SharedString::from(text)),
                );
            }
            column = column.child(row);
        }

        if let Some(draft) = snapshot.editor.clone() {
            column = column.child(render_profile_editor(
                window,
                cx,
                &draft,
                &snapshot,
                home.as_deref(),
            ));
        }
        column.into_any_element()
    })
    .id("identity-profiles")
    .keywords(["identity", "profile", "身份", "SSH", "user.name", "user.email"])
}

fn render_profile_editor(
    window: &mut Window,
    cx: &mut App,
    draft: &ProfileDraft,
    snapshot: &IdentityUiState,
    home: Option<&Path>,
) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    let is_edit = draft.original_id.is_some();
    let title = match &draft.original_id {
        Some(id) => format!("编辑 Profile：{id}（id 不可修改）"),
        None => "新建 Profile".to_string(),
    };
    let mut panel = v_flex()
        .id("identity-editor")
        .test_support()
        .gap_2()
        .w_full()
        .p_2()
        .rounded_sm()
        .border_1()
        .border_color(cx.theme().border)
        .child(div().text_sm().child(SharedString::from(title)));

    if is_edit {
        let readonly_text = format!("profile id：{}", draft.id);
        panel = panel.child(
            div()
                .id("identity-editor-id-readonly")
                .test_support()
                .text_size(px(11.0))
                .text_color(muted)
                .aria_label(readonly_text.clone())
                .child(SharedString::from(readonly_text)),
        );
    } else {
        panel = panel.child(labeled_input(
            "profile id（稳定标识：ASCII 字母 / 数字 / . _ -，同时用于 <id>.gitconfig 与绑定值）",
            window,
            cx,
            "identity-input-id",
            draft.id.clone(),
            "work",
            |cx, value| identity_editor_set(cx, ProfileField::Id, &value),
        ));
    }

    panel = panel.child(labeled_input(
        "name（显示名）",
        window,
        cx,
        "identity-input-name",
        draft.name.clone(),
        "Work",
        |cx, value| identity_editor_set(cx, ProfileField::Name, &value),
    ));
    panel = panel.child(labeled_input(
        "user.name（git 提交作者名）",
        window,
        cx,
        "identity-input-user-name",
        draft.user_name.clone(),
        "Work User",
        |cx, value| identity_editor_set(cx, ProfileField::UserName, &value),
    ));
    panel = panel.child(labeled_input(
        "user.email（git 提交作者邮箱）",
        window,
        cx,
        "identity-input-user-email",
        draft.user_email.clone(),
        "work@example.com",
        |cx, value| identity_editor_set(cx, ProfileField::UserEmail, &value),
    ));

    // SSH key：路径输入 + ~/.ssh/*.pub 扫描 + check_ssh_key 提示
    panel = panel.child(labeled_input(
        "SSH key 私钥路径（留空 = 跟随系统 ~/.ssh/config 与 ssh-agent；只保存路径，不保存私钥内容）",
        window,
        cx,
        "identity-input-ssh-key",
        draft.ssh_key.clone(),
        "~/.ssh/id_ed25519",
        |cx, value| identity_editor_set(cx, ProfileField::SshKey, &value),
    ));
    let mut ssh_controls = h_flex().gap_2().items_center().child(action_button(
        "identity-ssh-scan",
        "扫描 ~/.ssh/*.pub",
        true,
        identity_scan_ssh_keys,
    ));
    let ssh_check = ssh_key_check_view(&draft.ssh_key, home);
    let ssh_text = match &ssh_check {
        Some(check) => check.summary(),
        None => "SSH key：未指定（跟随系统 ~/.ssh/config 与 ssh-agent）".to_string(),
    };
    let ssh_warning = ssh_check
        .as_ref()
        .is_some_and(|check| check.warning.is_some());
    ssh_controls = ssh_controls.child(
        div()
            .id("identity-ssh-check")
            .test_support()
            .text_size(px(11.0))
            .text_color(if ssh_warning {
                rgb(0xf87171).into()
            } else {
                muted
            })
            .aria_label(ssh_text.clone())
            .child(SharedString::from(ssh_text)),
    );
    panel = panel.child(ssh_controls);
    if let Some(error) = &snapshot.ssh_scan_error {
        panel = panel.child(
            div()
                .id("identity-ssh-scan-status")
                .test_support()
                .text_size(px(11.0))
                .text_color(rgb(0xf87171))
                .aria_label(error.clone())
                .child(SharedString::from(error.clone())),
        );
    } else if !snapshot.ssh_options.is_empty() {
        let mut key_chips = h_flex().gap_1().flex_wrap().items_center();
        for (ix, option) in snapshot.ssh_options.iter().enumerate() {
            let private = option.private_path.clone();
            let file_name = option
                .private_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let active = draft.ssh_key == option.private_path.to_string_lossy();
            key_chips = key_chips.child(choice_chip(
                format!("identity-ssh-option-{ix}"),
                format!("{file_name}（{}）", option.public_path.display()),
                active,
                true,
                cx,
                move |cx| identity_select_ssh_key(cx, &private),
            ));
        }
        panel = panel.child(
            div()
                .id("identity-ssh-options")
                .test_support()
                .child(key_chips),
        );
    }

    // host 账号（可选）
    panel = panel.child(labeled_input(
        "host 账号 host（可选，如 github.com）",
        window,
        cx,
        "identity-input-host",
        draft.host.clone(),
        "github.com",
        |cx, value| identity_editor_set(cx, ProfileField::Host, &value),
    ));
    panel = panel.child(labeled_input(
        "host 账号 login（可选，如 octocat）",
        window,
        cx,
        "identity-input-host-login",
        draft.host_login.clone(),
        "octocat",
        |cx, value| identity_editor_set(cx, ProfileField::HostLogin, &value),
    ));

    // signing 占位（接 #105）
    panel = panel.child(div().text_size(px(11.0)).text_color(muted).child(
        "签名配置占位（profile.signing；实际 commit/tag 签名与 git config 写入由 Preferences → \
                 Commit Signing（#105）管理）",
    ));
    let mut signing_chips = h_flex().gap_2().items_center();
    for (id, format, label) in [
        ("identity-signing-none", None, "不设置"),
        (
            "identity-signing-gpg",
            Some(IdentitySigningFormat::Gpg),
            "GPG",
        ),
        (
            "identity-signing-ssh",
            Some(IdentitySigningFormat::Ssh),
            "SSH",
        ),
    ] {
        signing_chips = signing_chips.child(choice_chip(
            id,
            label,
            draft.signing_format == format,
            true,
            cx,
            move |cx| identity_editor_set_signing(cx, format),
        ));
    }
    panel = panel.child(signing_chips);
    if draft.signing_format.is_some() {
        panel = panel.child(labeled_input(
            "签名 key 标识（GPG key id / fingerprint 或 SSH 公钥路径，可选）",
            window,
            cx,
            "identity-input-signing-key",
            draft.signing_key.clone(),
            "GPG key id / ~/.ssh/id_ed25519.pub",
            |cx, value| identity_editor_set(cx, ProfileField::SigningKey, &value),
        ));
    }
    let signing_format_now = settings_text(cx, crate::settings::keys::SIGNING_FORMAT);
    let signing_key_now = settings_text(cx, crate::settings::keys::SIGNING_KEY);
    panel = panel.child(
        div()
            .id("identity-signing-current")
            .test_support()
            .text_size(px(11.0))
            .text_color(muted)
            .child(SharedString::from(format!(
                "当前 #105 Commit Signing 设置：format={} · key={}",
                if signing_format_now.is_empty() {
                    "（未设置）"
                } else {
                    signing_format_now.as_str()
                },
                if signing_key_now.is_empty() {
                    "（未设置）"
                } else {
                    signing_key_now.as_str()
                }
            ))),
    );

    if let Some(error) = &snapshot.error {
        panel = panel.child(
            div()
                .id("identity-editor-error")
                .test_support()
                .text_sm()
                .text_color(rgb(0xf87171))
                .aria_label(error.clone())
                .child(SharedString::from(error.clone())),
        );
    }

    let mut actions = h_flex()
        .gap_2()
        .items_center()
        .child(action_button(
            "identity-save-profile",
            "保存 Profile",
            true,
            |cx| {
                let _ = identity_editor_save(cx);
            },
        ))
        .child(action_button(
            "identity-cancel-profile",
            "取消",
            true,
            identity_cancel_editor,
        ));
    actions = actions.child(
        div()
            .text_size(px(10.0))
            .text_color(muted)
            .child("保存后写入 identities.json；不会修改任何 git config。"),
    );
    panel = panel.child(actions);
    panel.into_any_element()
}

// ---------------------------------------------------------------------------
// 默认 profile / 规则 / 同步 / 说明
// ---------------------------------------------------------------------------

fn identity_default_item() -> SettingItem {
    SettingItem::render(|_options, _window, cx| {
        let snapshot = identity_snapshot(cx);
        let muted = cx.theme().muted_foreground;
        let current = snapshot.config.default_profile.clone();
        let mut chips = h_flex()
            .gap_2()
            .flex_wrap()
            .items_center()
            .child(choice_chip(
                "identity-default-none",
                "无默认",
                current.is_none(),
                true,
                cx,
                |cx| identity_set_default(cx, None),
            ));
        for profile in &snapshot.config.profiles {
            let id = profile.id.clone();
            let active = current.as_deref() == Some(id.as_str());
            chips = chips.child(choice_chip(
                format!("identity-default-{}", id),
                profile_display_name(profile),
                active,
                true,
                cx,
                move |cx| identity_set_default(cx, Some(&id)),
            ));
        }
        if snapshot.config.profiles.is_empty() {
            chips = chips.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("（请先创建 profile）"),
            );
        }
        v_flex()
            .gap_1()
            .w_full()
            .child(
                div()
                    .text_sm()
                    .child("默认 profile（无显式绑定/无规则命中时使用）"),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("未设置且无规则命中时解析结果为「无」；状态栏显示 Identity: 未配置。"),
            )
            .child(chips)
            .into_any_element()
    })
    .id("identity-default")
    .keywords(["默认", "default", "profile"])
}

fn identity_rules_item(kind: RuleKind) -> SettingItem {
    let prefix = match kind {
        RuleKind::Dir => "identity-dir",
        RuleKind::Remote => "identity-remote",
    };
    let item_id = match kind {
        RuleKind::Dir => "identity-dir-rules",
        RuleKind::Remote => "identity-remote-rules",
    };
    let keywords: Vec<&'static str> = match kind {
        RuleKind::Dir => vec!["目录规则", "dir", "glob", "规则"],
        RuleKind::Remote => vec!["remote", "url", "规则", "pattern"],
    };
    SettingItem::render(move |_options, window, cx| {
        let snapshot = identity_snapshot(cx);
        let muted = cx.theme().muted_foreground;
        let (rules, pattern, selected, editing) = match kind {
            RuleKind::Dir => (
                snapshot
                    .config
                    .dir_rules
                    .iter()
                    .map(|rule| (rule.pattern.clone(), rule.profile.clone()))
                    .collect::<Vec<_>>(),
                snapshot.dir_pattern.clone(),
                snapshot.dir_profile.clone(),
                snapshot.editing_dir_rule,
            ),
            RuleKind::Remote => (
                snapshot
                    .config
                    .remote_rules
                    .iter()
                    .map(|rule| (rule.pattern.clone(), rule.profile.clone()))
                    .collect::<Vec<_>>(),
                snapshot.remote_pattern.clone(),
                snapshot.remote_profile.clone(),
                snapshot.editing_remote_rule,
            ),
        };
        let mut column = v_flex().gap_2().w_full();
        column = column.child(div().text_sm().child(match kind {
            RuleKind::Dir => "目录规则（glob → profile；优先级高于 remote 规则与默认 profile）",
            RuleKind::Remote => "Remote URL 规则（pattern → profile；优先级高于默认 profile）",
        }));
        column = column.child(
            div()
                .text_size(px(11.0))
                .text_color(muted)
                .child(match kind {
                    RuleKind::Dir => {
                        "pattern 例：~/work/**（~ 展开到 home；** 跨目录；多条命中时取最具体规则）。"
                    }
                    RuleKind::Remote => {
                        "pattern 例：git@github.com:work-org/**（匹配仓库任一 remote URL；大小写敏感）。"
                    }
                }),
        );
        if rules.is_empty() {
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "{prefix}-rules-empty"
                    ))))
                    .test_support()
                    .text_sm()
                    .text_color(muted)
                    .child("尚未配置规则"),
            );
        }
        for (ix, (rule_pattern, profile)) in rules.iter().enumerate() {
            let profile_label = snapshot
                .config
                .profile_by_id(profile)
                .map(profile_display_name)
                .unwrap_or_else(|| format!("{profile}（缺失）"));
            let text = format!("{rule_pattern} → {profile_label}（{profile}）");
            let mut row = h_flex()
                .id(ElementId::Name(SharedString::from(format!(
                    "{prefix}-rule-{ix}"
                ))))
                .test_support()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "{prefix}-rule-label-{ix}"
                        ))))
                        .test_support()
                        .text_sm()
                        .aria_label(text.clone())
                        .child(SharedString::from(text)),
                );
            let edit_ix = ix;
            row = row.child(action_button(
                format!("{prefix}-rule-edit-{ix}"),
                "编辑",
                true,
                move |cx| identity_rule_edit(cx, kind, edit_ix),
            ));
            let delete_ix = ix;
            row = row.child(action_button(
                format!("{prefix}-rule-delete-{ix}"),
                "删除",
                true,
                move |cx| identity_rule_delete(cx, kind, delete_ix),
            ));
            column = column.child(row);
        }
        let input_key = match kind {
            RuleKind::Dir => "identity-input-dir-pattern",
            RuleKind::Remote => "identity-input-remote-pattern",
        };
        let on_change: fn(&mut App, String) = match kind {
            RuleKind::Dir => |cx, value| identity_rule_set_pattern(cx, RuleKind::Dir, &value),
            RuleKind::Remote => |cx, value| identity_rule_set_pattern(cx, RuleKind::Remote, &value),
        };
        let placeholder = match kind {
            RuleKind::Dir => "~/work/**",
            RuleKind::Remote => "git@github.com:work-org/**",
        };
        column = column.child(
            div()
                .text_size(px(11.0))
                .text_color(muted)
                .child(match kind {
                    RuleKind::Dir => "pattern（目录 glob）",
                    RuleKind::Remote => "pattern（remote URL glob）",
                }),
        );
        column = column.child(bound_input(
            window,
            cx,
            input_key,
            input_key,
            pattern,
            placeholder,
            on_change,
        ));
        column = column.child(
            div()
                .text_size(px(11.0))
                .text_color(muted)
                .child("目标 profile"),
        );
        let mut chips = h_flex().gap_1().flex_wrap().items_center();
        for profile in &snapshot.config.profiles {
            let id = profile.id.clone();
            let active = selected == profile.id;
            chips = chips.child(choice_chip(
                format!("{prefix}-profile-{}", profile.id),
                profile_display_name(profile),
                active,
                true,
                cx,
                move |cx| identity_rule_select_profile(cx, kind, &id),
            ));
        }
        if snapshot.config.profiles.is_empty() {
            chips = chips.child(div().text_sm().text_color(muted).child("（请先创建 profile）"));
        }
        column = column.child(chips);
        let save_label = if editing.is_some() {
            "保存修改"
        } else {
            "添加规则"
        };
        let mut actions = h_flex().gap_2().items_center().child(action_button(
            format!("{prefix}-save"),
            save_label,
            !snapshot.config.profiles.is_empty(),
            move |cx| {
                let _ = identity_rule_save(cx, kind);
            },
        ));
        if editing.is_some() {
            actions = actions.child(action_button(
                format!("{prefix}-cancel-edit"),
                "取消编辑",
                true,
                move |cx| identity_rule_cancel_edit(cx, kind),
            ));
        }
        column = column.child(actions);
        if let Some(error) = &snapshot.rule_error {
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "{prefix}-rule-error"
                    ))))
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .aria_label(error.clone())
                    .child(SharedString::from(error.clone())),
            );
        }
        column.into_any_element()
    })
    .id(item_id)
    .keywords(keywords)
}

fn identity_sync_item() -> SettingItem {
    SettingItem::render(|_options, window, cx| {
        let snapshot = identity_snapshot(cx);
        let enabled = identity_sync_enabled(cx);
        let muted = cx.theme().muted_foreground;
        let path_note = match current_sync_paths(cx) {
            Ok(paths) => format!(
                "全局 gitconfig={}；identities 目录={}",
                paths.global_gitconfig.display(),
                paths.identities_dir.display()
            ),
            Err(err) => format!("（无法确定路径：{err}）"),
        };

        let mut column = v_flex().gap_2().w_full();
        let mut toggle_row = h_flex().gap_2().items_center().child(
            Switch::new("identity-sync-enabled")
                .checked(enabled)
                .on_click(|checked: &bool, _, cx: &mut App| {
                    set_identity_sync_enabled(cx, *checked);
                }),
        );
        toggle_row = toggle_row.child(div().text_sm().child("同步到 git config（显式开关）"));
        toggle_row = toggle_row.child(if enabled {
            badge("已开启", 0x2fbf71)
        } else {
            badge("默认关闭", 0x8b949e)
        });
        column = column.child(toggle_row);
        column = column.child(
            div()
                .id("identity-sync-state")
                .test_support()
                .text_size(px(11.0))
                .text_color(muted)
                .aria_label(if enabled {
                    "同步已开启：仍需先预览 plan 再显式 apply"
                } else {
                    "同步未开启（默认）：不会修改任何 git config"
                })
                .child(if enabled {
                    "同步已开启：仍需先「预览 plan」再显式 apply；默认不会自动写入任何 git config。"
                } else {
                    "同步未开启（默认）：绝不修改 ~/.gitconfig 或 .git/config；开启后仍需先预览再显式 apply。"
                }),
        );
        column = column.child(
            div()
                .text_size(px(11.0))
                .text_color(muted)
                .child(SharedString::from(format!(
                    "写入目标（仅显式 apply 时）：profile gitconfig → ~/.config/bosk/identities/<profile>.gitconfig；\
                     全局 includeIf 标记块 → ~/.gitconfig。当前路径：{path_note}"
                ))),
        );

        // 选择要同步的 profile
        let mut chips = h_flex().gap_1().flex_wrap().items_center();
        for profile in &snapshot.config.profiles {
            let id = profile.id.clone();
            let active = snapshot.sync_profile == id;
            chips = chips.child(choice_chip(
                format!("identity-sync-profile-{}", id),
                profile_display_name(profile),
                active,
                true,
                cx,
                move |cx| identity_sync_select_profile(cx, &id),
            ));
        }
        if snapshot.config.profiles.is_empty() {
            chips = chips.child(div().text_sm().text_color(muted).child("（请先创建 profile）"));
        }
        column = column.child(
            div()
                .text_size(px(11.0))
                .text_color(muted)
                .child("同步 profile（生成 <profile>.gitconfig 并写入 includeIf 块）"),
        );
        column = column.child(chips);

        // 同步目录输入
        column = column.child(
            div()
                .text_size(px(11.0))
                .text_color(muted)
                .child("同步目录（includeIf gitdir；如当前仓库路径或 ~/work）"),
        );
        let mut dir_row = h_flex().gap_2().items_center();
        dir_row = dir_row.child(bound_input(
            window,
            cx,
            "identity-sync-dir",
            "identity-sync-dir",
            snapshot.sync_dir.clone(),
            "~/work 或仓库绝对路径",
            |cx, value| identity_sync_set_dir(cx, &value),
        ));
        dir_row = dir_row.child(action_button(
            "identity-sync-use-repo",
            "使用当前仓库",
            true,
            identity_sync_use_current_repo,
        ));
        column = column.child(dir_row);

        let can_apply = enabled
            && snapshot
                .sync_plan
                .as_ref()
                .is_some_and(|plan| !plan.applied && plan.changed());
        let can_revert_preview = !snapshot.sync_profile.trim().is_empty()
            && !snapshot.sync_dir.trim().is_empty();
        let can_revert_apply = snapshot
            .sync_revert_plan
            .as_ref()
            .is_some_and(|plan| !plan.files.is_empty());
        let mut actions = h_flex().gap_2().flex_wrap().items_center();
        actions = actions.child(action_button(
            "identity-sync-preview",
            "预览 plan（不落盘）",
            true,
            |cx| {
                let _ = identity_sync_preview(cx);
            },
        ));
        actions = actions.child(action_button(
            "identity-sync-apply",
            "应用 plan（写入 git config）",
            can_apply,
            |cx| {
                let _ = identity_sync_apply(cx);
            },
        ));
        actions = actions.child(action_button(
            "identity-sync-revert-preview",
            "预览 revert",
            can_revert_preview,
            |cx| {
                let _ = identity_sync_revert_preview(cx);
            },
        ));
        actions = actions.child(action_button(
            "identity-sync-revert-apply",
            "确认 revert（移除 Bosk 块）",
            can_revert_apply,
            |cx| {
                let _ = identity_sync_revert_apply(cx);
            },
        ));
        column = column.child(actions);

        if let Some(plan) = &snapshot.sync_plan {
            let mut plan_box = v_flex()
                .id("identity-sync-plan")
                .test_support()
                .gap_1()
                .w_full()
                .p_1()
                .rounded_sm()
                .border_1()
                .border_color(cx.theme().border)
                .child(
                    div()
                        .id("identity-sync-plan-summary")
                        .test_support()
                        .text_size(px(11.0))
                        .aria_label(plan.summary())
                        .child(SharedString::from(plan.summary())),
                );
            for (ix, file) in plan.files.iter().enumerate() {
                let text = format!("文件：{}", file.display());
                plan_box = plan_box.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "identity-sync-plan-file-{ix}"
                        ))))
                        .test_support()
                        .text_size(px(11.0))
                        .aria_label(text.clone())
                        .child(SharedString::from(text)),
                );
            }
            for (ix, row) in plan.rows.iter().enumerate() {
                let text = row.description();
                plan_box = plan_box.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "identity-sync-plan-row-{ix}"
                        ))))
                        .test_support()
                        .text_size(px(11.0))
                        .aria_label(text.clone())
                        .child(SharedString::from(text)),
                );
            }
            plan_box = plan_box.child(
                div()
                    .id("identity-sync-include-if-block")
                    .test_support()
                    .text_size(px(10.0))
                    .text_color(muted)
                    .aria_label(plan.include_if_block.clone())
                    .child(SharedString::from(plan.include_if_block.clone())),
            );
            plan_box = plan_box.child(
                div()
                    .id("identity-sync-profile-preview")
                    .test_support()
                    .text_size(px(10.0))
                    .text_color(muted)
                    .aria_label(plan.profile_file_contents.clone())
                    .child(SharedString::from(plan.profile_file_contents.clone())),
            );
            column = column.child(plan_box);
        }

        if let Some(plan) = &snapshot.sync_revert_plan {
            let mut revert_box = v_flex()
                .id("identity-sync-revert-plan")
                .test_support()
                .gap_1()
                .w_full()
                .p_1()
                .rounded_sm()
                .border_1()
                .border_color(cx.theme().border)
                .child(
                    div()
                        .id("identity-sync-revert-summary")
                        .test_support()
                        .text_size(px(11.0))
                        .aria_label(plan.summary())
                        .child(SharedString::from(plan.summary())),
                );
            for (ix, file) in plan.files.iter().enumerate() {
                let text = format!("回退文件：{}", file.display());
                revert_box = revert_box.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "identity-sync-revert-file-{ix}"
                        ))))
                        .test_support()
                        .text_size(px(11.0))
                        .aria_label(text.clone())
                        .child(SharedString::from(text)),
                );
            }
            column = column.child(revert_box);
        }

        if let Some(notice) = &snapshot.sync_notice {
            column = column.child(
                div()
                    .id("identity-sync-notice")
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0x2fbf71))
                    .aria_label(notice.clone())
                    .child(SharedString::from(notice.clone())),
            );
        }
        if let Some(error) = &snapshot.sync_error {
            column = column.child(
                div()
                    .id("identity-sync-error")
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .aria_label(error.clone())
                    .child(SharedString::from(error.clone())),
            );
        }
        column.into_any_element()
    })
    .id("identity-sync")
    .keywords(["同步", "git config", "includeIf", "plan", "apply", "revert"])
}

fn identity_notes_item() -> SettingItem {
    SettingItem::render(|_options, _window, cx| {
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_1()
            .w_full()
            .child(
                div()
                    .id("identity-priority-note")
                    .test_support()
                    .text_size(px(11.0))
                    .child("解析优先级（高 → 低）：① 仓库显式绑定（<repo>/.git/bosk-settings.json 的 identity.profile）→ ② 目录规则（glob 匹配仓库路径，支持 ~）→ ③ remote URL 规则（匹配仓库任一 remote URL）→ ④ 默认 profile。"),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("安全：identities.json 只保存 profile 元数据与 SSH key 路径，绝不保存私钥内容 / passphrase；仓库显式绑定合并写入，不破坏 bosk-settings.json 的其它键；未开启「同步到 git config」时不写任何 git config；开启后 apply 只修改 Bosk 自己的 includeIf 标记块 / 生成的 profile gitconfig，revert 可精确恢复。"),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("仓库级身份（生效身份 + 来源 / 显式绑定与解绑 / git config 生效值对照 / repo-local 同步）见 Preferences → Repository 页签的「Identity（仓库身份）」分组。"),
            )
            .into_any_element()
    })
    .id("identity-notes")
    .keywords(["说明", "优先级", "安全"])
}

// ---------------------------------------------------------------------------
// Repository → Identity 项（供 preferences.rs 的 Repository 页签挂载）
// ---------------------------------------------------------------------------

/// Repository 页签的「Identity（仓库身份）」条目：生效身份 + 来源、显式绑定/
/// 解绑、`git config --show-origin` 对照、repo-local `--local` plan/apply/revert。
pub fn repo_identity_item() -> SettingItem {
    SettingItem::render(|_options, _window, cx| {
        let muted = cx.theme().muted_foreground;
        let Some(repo) = current_repo_path(cx) else {
            return v_flex()
                .gap_1()
                .w_full()
                .child(div().text_sm().child("仓库身份（Identity / docs/plan.md §10.16）"))
                .child(
                    div()
                        .id("identity-repo-empty")
                        .test_support()
                        .text_sm()
                        .text_color(muted)
                        .child("未打开仓库：请先在 Workbench 打开/切换到某个仓库标签，再回到 Repository 页签配置仓库级身份。"),
                )
                .into_any_element();
        };
        let snapshot = identity_snapshot(cx);
        let enabled = identity_sync_enabled(cx);
        let Some((view, entries, git_error)) = refresh_repo_panel(cx, &repo) else {
            return v_flex()
                .gap_1()
                .w_full()
                .child(div().text_sm().text_color(rgb(0xf87171)).child("无法读取仓库身份面板"))
                .into_any_element();
        };

        let resolved_label = view.summary();
        let compare_text = view
            .resolved
            .as_ref()
            .map(|resolved| git_config_compare_summary(&entries, resolved))
            .unwrap_or_else(|| "无生效身份：无法与解析身份对照".to_string());
        let compare_ok = compare_text.starts_with("git config 与生效身份一致");

        let mut panel = v_flex()
            .id("identity-repo-panel")
            .test_support()
            .gap_2()
            .w_full()
            .child(div().text_sm().child("仓库身份（Identity / docs/plan.md §10.16）"))
            .child(
                div()
                    .id("identity-repo-path")
                    .test_support()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(SharedString::from(format!(
                        "当前仓库：{} · 显式绑定文件：{}",
                        repo.display(),
                        view.binding_file.display()
                    ))),
            )
            .child(
                div()
                    .id("identity-repo-resolved")
                    .test_support()
                    .text_sm()
                    .aria_label(resolved_label.clone())
                    .child(SharedString::from(resolved_label)),
            );

        let mut source_line = match &view.explicit_binding {
            Some(id) => format!("显式绑定：{id}"),
            None => "显式绑定：无".to_string(),
        };
        if let Some(issue) = &view.binding_issue {
            source_line.push_str(&format!(" · 绑定文件问题：{issue}"));
        }
        if !view.remote_urls.is_empty() {
            source_line.push_str(&format!(" · remote URL：{}", view.remote_urls.join(", ")));
        } else {
            source_line.push_str(" · remote URL：无");
        }
        panel = panel.child(
            div()
                .id("identity-repo-source")
                .test_support()
                .text_size(px(11.0))
                .text_color(muted)
                .aria_label(source_line.clone())
                .child(SharedString::from(source_line)),
        );
        if let Some(resolved) = &view.resolved {
            let details = format!(
                "解析身份详情：{}（{}）· user.name={} · user.email={} · SSH={} · 来源={}（{}）",
                resolved.display_name,
                resolved.profile_id,
                if resolved.user_name.is_empty() {
                    "（未填写）"
                } else {
                    resolved.user_name.as_str()
                },
                if resolved.user_email.is_empty() {
                    "（未填写）"
                } else {
                    resolved.user_email.as_str()
                },
                resolved
                    .ssh_key
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "跟随系统".to_string()),
                resolved.source_label(),
                resolved.source_key(),
            );
            panel = panel.child(
                div()
                    .id("identity-repo-resolved-details")
                    .test_support()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .aria_label(details.clone())
                    .child(SharedString::from(details)),
            );
        }

        // 显式绑定 / 解绑
        panel = panel.child(
            div()
                .text_size(px(11.0))
                .text_color(muted)
                .child("显式绑定覆盖（写入 <repo>/.git/bosk-settings.json 的 identity.profile；合并写入，保留其它键）"),
        );
        let mut bind_row = h_flex().gap_1().flex_wrap().items_center();
        for profile in &snapshot.config.profiles {
            let id = profile.id.clone();
            let active = view.explicit_binding.as_deref() == Some(id.as_str());
            let repo_for_click = repo.clone();
            bind_row = bind_row.child(choice_chip(
                format!("identity-bind-{}", id),
                format!("绑定 {}", profile_display_name(profile)),
                active,
                true,
                cx,
                move |cx| identity_bind_repo(cx, &repo_for_click, &id),
            ));
        }
        if snapshot.config.profiles.is_empty() {
            bind_row = bind_row.child(
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child("（请先在 Preferences → Identities 创建 profile）"),
            );
        }
        let repo_for_unbind = repo.clone();
        bind_row = bind_row.child(action_button(
            "identity-unbind",
            "解除绑定",
            view.explicit_binding.is_some(),
            move |cx| identity_unbind_repo(cx, &repo_for_unbind),
        ));
        let repo_for_refresh = repo.clone();
        bind_row = bind_row.child(action_button(
            "identity-repo-refresh",
            "刷新",
            true,
            move |cx| {
                let _ = &repo_for_refresh;
                identity_invalidate_repo_panel(cx)
            },
        ));
        panel = panel.child(bind_row);

        if let Some(notice) = &snapshot.repo_notice {
            panel = panel.child(
                div()
                    .id("identity-repo-notice")
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0x2fbf71))
                    .aria_label(notice.clone())
                    .child(SharedString::from(notice.clone())),
            );
        }
        if let Some(error) = &snapshot.repo_error {
            panel = panel.child(
                div()
                    .id("identity-repo-error")
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .aria_label(error.clone())
                    .child(SharedString::from(error.clone())),
            );
        }

        // git config --show-origin 生效值对照
        let mut git_box = v_flex()
            .id("identity-gitconfig-panel")
            .test_support()
            .gap_1()
            .w_full()
            .p_1()
            .rounded_sm()
            .border_1()
            .border_color(cx.theme().border)
            .child(div().text_sm().child("git config 生效值对照（git config --show-origin）"));
        let summary_text = if let Some(err) = &git_error {
            format!("读取 git config 失败：{err}")
        } else if entries.is_empty() {
            "git config 未设置 user.name / user.email / core.sshCommand / includeIf".to_string()
        } else {
            format!("git config 生效值（--show-origin）：{} 项", entries.len())
        };
        git_box = git_box.child(
            div()
                .id("identity-gitconfig-summary")
                .test_support()
                .text_size(px(11.0))
                .text_color(if git_error.is_some() {
                    rgb(0xf87171).into()
                } else {
                    muted
                })
                .aria_label(summary_text.clone())
                .child(SharedString::from(summary_text)),
        );
        git_box = git_box.child(
            div()
                .id("identity-gitconfig-compare")
                .test_support()
                .text_size(px(11.0))
                .text_color(if compare_ok {
                    rgb(0x2fbf71)
                } else {
                    rgb(0xe5b445)
                })
                .aria_label(compare_text.clone())
                .child(SharedString::from(compare_text)),
        );
        for (ix, entry) in entries.iter().enumerate() {
            let text = entry.display_line();
            git_box = git_box.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "identity-gitconfig-row-{ix}"
                    ))))
                    .test_support()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .aria_label(text.clone())
                    .child(SharedString::from(text)),
            );
        }
        panel = panel.child(git_box);

        // repo-local（git config --local）同步
        panel = panel.child(
            div()
                .text_size(px(11.0))
                .text_color(muted)
                .child(format!(
                    "仓库本地 git config（git config --local）同步：把当前生效身份写入 .git/config（user.name / \
                     user.email / core.sshCommand）；同步开关：{}。先预览 plan 再显式 apply，revert 可恢复到写入前值。",
                    if enabled { "已开启" } else { "默认关闭（apply 不可用）" }
                )),
        );
        let repo_preview = repo.clone();
        let repo_apply = repo.clone();
        let repo_revert = repo.clone();
        let can_local_apply = enabled
            && snapshot
                .local_plan
                .as_ref()
                .is_some_and(|plan| !plan.applied && plan.changed());
        let can_local_revert = snapshot
            .local_plan
            .as_ref()
            .is_some_and(|plan| !plan.settings.is_empty());
        let mut local_actions = h_flex().gap_2().flex_wrap().items_center();
        local_actions = local_actions.child(action_button(
            "identity-local-preview",
            "预览 --local plan",
            true,
            move |cx| {
                let _ = identity_local_preview(cx, &repo_preview);
            },
        ));
        local_actions = local_actions.child(action_button(
            "identity-local-apply",
            "应用 --local plan",
            can_local_apply,
            move |cx| {
                let _ = identity_local_apply(cx, &repo_apply);
            },
        ));
        local_actions = local_actions.child(action_button(
            "identity-local-revert",
            "revert --local",
            can_local_revert,
            move |cx| {
                let _ = identity_local_revert(cx, &repo_revert);
            },
        ));
        panel = panel.child(local_actions);

        if let Some(plan) = &snapshot.local_plan {
            let mut plan_box = v_flex()
                .id("identity-local-plan")
                .test_support()
                .gap_1()
                .w_full()
                .p_1()
                .rounded_sm()
                .border_1()
                .border_color(cx.theme().border)
                .child(
                    div()
                        .id("identity-local-plan-summary")
                        .test_support()
                        .text_size(px(11.0))
                        .aria_label(plan.summary())
                        .child(SharedString::from(plan.summary())),
                );
            for (ix, setting) in plan.settings.iter().enumerate() {
                let text = setting.description();
                plan_box = plan_box.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "identity-local-plan-row-{ix}"
                        ))))
                        .test_support()
                        .text_size(px(11.0))
                        .aria_label(text.clone())
                        .child(SharedString::from(text)),
                );
            }
            panel = panel.child(plan_box);
        }
        if let Some(notice) = &snapshot.local_notice {
            panel = panel.child(
                div()
                    .id("identity-local-notice")
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0x2fbf71))
                    .aria_label(notice.clone())
                    .child(SharedString::from(notice.clone())),
            );
        }
        if let Some(error) = &snapshot.local_error {
            panel = panel.child(
                div()
                    .id("identity-local-error")
                    .test_support()
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .aria_label(error.clone())
                    .child(SharedString::from(error.clone())),
            );
        }
        panel.into_any_element()
    })
    .id("identity-repo-panel-item")
    .keywords(["identity", "身份", "仓库", "git config", "show-origin", "绑定"])
}

/// 供 Workbench 状态栏复用（当前活动标签身份已由 [`active_identity_display`] 计算）。
pub fn active_identity_label(view: &RepoIdentityView) -> String {
    match &view.resolved {
        Some(resolved) => format!(
            "Identity: {}（{}）",
            resolved.display_name,
            resolved.source_label()
        ),
        None => "Identity: 未配置".to_string(),
    }
}

/// 当前仓库身份摘要（调试/测试辅助）。
pub fn debug_active_identity(cx: &mut App, repo: &Path) -> Option<super::ActiveIdentityDisplay> {
    let config = super::current_identity_config(cx);
    let home = current_home_dir(cx);
    Some(active_identity_display(&config, repo, home.as_deref()))
}
