//! 身份管理 UI 集成测试（issue #92 / docs/plan.md §10.16）：
//! - Preferences → Identities：profile 增删改、SSH key 扫描与检查警告、默认
//!   profile、目录规则 / remote URL 规则 roundtrip（临时 state-dir 的
//!   identities.json 落盘）；
//! - Repository → Identity：解析优先级（explicit > dir > remote > default）显示、
//!   显式绑定 / 解绑（合并写 `.git/bosk-settings.json`）、git config 生效值对照、
//!   repo-local `--local` plan / apply / revert；
//! - 同步到 git config：显式开关默认关闭（不改全局配置）→ plan 预览不落盘 →
//!   显式 apply（临时 GIT_CONFIG_GLOBAL 隔离）→ 真 `git config --show-origin`
//!   一致 → revert 精确恢复；
//! - Workbench 多标签：活动标签 resolved identity 显示（状态栏 / getter）、
//!   切标签刷新、新打开仓库命中目录/remote 规则自动套用并提示。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::component::setting::{SelectIndex, Settings, SettingsState};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, Entity, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, TestAppContext, VisualTestContext, div,
};
use identity::{
    DirRule, IdentityConfig, IdentityProfile, IdentityStore, RemoteRule, ResolveSource,
    SigningConfig, SigningFormat,
};
use ui_workbench::identity_ui::{
    IdentityTestOverrides, ProfileField, RuleKind, build_repo_identity_view,
    git_config_compare_summary, identity_bind_repo, identity_editor_set, identity_local_apply,
    identity_local_preview, identity_rule_set_pattern, identity_snapshot, identity_sync_apply,
    identity_sync_enabled, parse_show_origin_output, profile_ssh_key_feedback, scan_ssh_keys,
    ssh_key_check_view,
};
use ui_workbench::{
    LayoutStore, SettingsGlobal, SettingsStore, WorkbenchView, preferences_pages,
    register_workbench_panels, tab_action_bindings,
};

// ---------------------------------------------------------------------------
// 临时目录 / 真实 git 夹具（隔离 HOME + GIT_CONFIG_GLOBAL）
// ---------------------------------------------------------------------------

fn canonicalize_root(path: &Path) -> PathBuf {
    let canonical = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(_) => return path.to_path_buf(),
    };
    #[cfg(windows)]
    {
        let text = canonical.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    canonical
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "bosk-identity-ui-it-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp root");
        Self {
            path: canonicalize_root(&path),
        }
    }

    fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.path.join(rel)
    }

    fn write(&self, rel: impl AsRef<Path>, content: &str) -> PathBuf {
        let path = self.path.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&path, content).expect("write temp file");
        path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn isolated_env(home: &Path, global_config: &Path) -> Vec<(String, String)> {
    let home_text = home.to_string_lossy().into_owned();
    vec![
        ("HOME".to_string(), home_text.clone()),
        ("USERPROFILE".to_string(), home_text),
        (
            "GIT_CONFIG_GLOBAL".to_string(),
            global_config.to_string_lossy().into_owned(),
        ),
        ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
        ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
    ]
}

fn git_output(cwd: &Path, env: &[(String, String)], args: &[&str]) -> Output {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(["-c", "init.defaultBranch=main", "-c", "core.autocrlf=false"])
        .args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("spawn git")
}

fn git_ok(cwd: &Path, env: &[(String, String)], args: &[&str]) -> String {
    let output = git_output(cwd, env, args);
    assert!(
        output.status.success(),
        "git {args:?} in {} failed: {}\n{}",
        cwd.display(),
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn init_git_repo(path: &Path, env: &[(String, String)]) {
    fs::create_dir_all(path).expect("create repo dir");
    git_ok(path, env, &["init", "-q"]);
}

fn seed_commit(path: &Path, env: &[(String, String)]) {
    fs::write(path.join("seed.txt"), "seed\n").expect("write seed file");
    git_ok(path, env, &["add", "seed.txt"]);
    git_ok(
        path,
        env,
        &[
            "-c",
            "user.name=Bosk Seed",
            "-c",
            "user.email=seed@bosk.local",
            "commit",
            "-q",
            "-m",
            "seed commit",
        ],
    );
}

fn show_origin_value(cwd: &Path, env: &[(String, String)], key: &str) -> (String, String) {
    let output = git_ok(cwd, env, &["config", "--show-origin", key]);
    let line = output.trim_end_matches(['\r', '\n']);
    let (origin, value) = line
        .split_once('\t')
        .unwrap_or_else(|| panic!("unexpected --show-origin output: {line:?}"));
    (origin.to_string(), value.to_string())
}

fn local_config_value(cwd: &Path, key: &str) -> Option<String> {
    let output = git_output(cwd, &[], &["config", "--local", "--get", key]);
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// GPUI Preferences 宿主（选中指定页签的完整 Preferences 页集合）
// ---------------------------------------------------------------------------

struct PreferencesHost {
    state: Entity<SettingsState>,
    pages: Vec<gpui_kit::component::setting::SettingPage>,
}

impl PreferencesHost {
    fn new(
        window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::Context<Self>,
        page_ix: usize,
    ) -> Self {
        let pages = preferences_pages();
        let state = cx.new(|cx| {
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
        Self { state, pages }
    }
}

impl Render for PreferencesHost {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        _cx: &mut gpui_kit::Context<Self>,
    ) -> impl IntoElement {
        div().size_full().child(
            Settings::new("bosk-identity-prefs")
                .searchable(false)
                .pages(self.pages.clone())
                .state(&self.state),
        )
    }
}

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
    });
}

fn setup_preferences<'a>(
    cx: &'a mut TestAppContext,
    page_ix: usize,
    state_dir: &Path,
    repo: Option<&Path>,
    overrides: Option<IdentityTestOverrides>,
) -> (
    Entity<PreferencesHost>,
    AnyWindowHandle,
    &'a mut VisualTestContext,
) {
    let state_dir = state_dir.to_path_buf();
    let repo = repo.map(Path::to_path_buf);
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(state_dir, repo),
        });
        if let Some(overrides) = overrides {
            cx.set_global(overrides);
        }
    });
    let mut handle = None;
    let (host, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        PreferencesHost::new(window, cx, page_ix)
    });
    (host, handle.expect("window handle"), cx)
}

fn render_frame(cx: &mut VisualTestContext, handle: AnyWindowHandle) {
    cx.update_window(handle, |_view, window, cx| window.render_frame(cx))
        .expect("render frame");
}

fn click(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, cx| {
        window.click(ElementId::Name(SharedString::from(id.to_string())), cx);
    })
    .unwrap_or_else(|_| panic!("click {id}"));
}

fn type_into(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str, text: &str) {
    render_frame(cx, handle);
    let input = cx
        .update(|_, cx| ui_workbench::identity_ui::page::identity_input_state(cx, id))
        .unwrap_or_else(|| panic!("input {id} registered"));
    cx.update_window(handle, |_view, window, cx| {
        input.update(cx, |state, cx| state.focus(window, cx));
    })
    .expect("focus input");
    cx.update_window(handle, |_view, window, cx| {
        window.input(text, cx);
    })
    .unwrap_or_else(|_| panic!("type into {id}"));
    render_frame(cx, handle);
}

fn element_label(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) -> String {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        let snapshot = window.find(ElementId::Name(SharedString::from(id.to_string())));
        snapshot.label().unwrap_or_default().to_string()
    })
    .unwrap_or_else(|_| panic!("label of {id}"))
}

fn try_element_label(
    cx: &mut VisualTestContext,
    handle: AnyWindowHandle,
    id: &str,
) -> Option<String> {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        window
            .try_find(ElementId::Name(SharedString::from(id.to_string())))
            .map(|snapshot| snapshot.label().unwrap_or_default().to_string())
    })
    .ok()
    .flatten()
}

fn reveal_item(host: &Entity<PreferencesHost>, cx: &mut VisualTestContext, id: &str) {
    let state = cx.update(|_, cx| host.read(cx).state.clone());
    cx.update(|window, cx| {
        state.update(cx, |state, cx| {
            state.reveal_item(SharedString::from(id.to_string()), cx);
        });
        window.render_frame(cx);
        window.render_frame(cx);
    });
    cx.run_until_parked();
}

fn select_page(host: &Entity<PreferencesHost>, cx: &mut VisualTestContext, page_ix: usize) {
    let state = cx.update(|_, cx| host.read(cx).state.clone());
    cx.update(|window, cx| {
        state.update(cx, |state, cx| {
            state.set_selected_index(
                SelectIndex {
                    page_ix,
                    group_ix: None,
                },
                cx,
            );
        });
        window.render_frame(cx);
        window.render_frame(cx);
    });
    cx.run_until_parked();
}

fn snapshot(cx: &mut VisualTestContext) -> ui_workbench::IdentityUiState {
    cx.update(|_, cx| identity_snapshot(cx))
}

fn read_identities_json(state_dir: &Path) -> IdentityConfig {
    let path = state_dir.join("identities.json");
    let text = fs::read_to_string(&path).expect("identities.json exists");
    serde_json::from_str(&text).expect("identities.json parses")
}

fn save_config(state_dir: &Path, config: &IdentityConfig) {
    IdentityStore::new(state_dir)
        .save(config)
        .expect("save identities");
}

fn sample_config() -> IdentityConfig {
    IdentityConfig {
        profiles: vec![
            IdentityProfile::new("work", "Work").with_user("Work User", "work@example.com"),
            IdentityProfile::new("personal", "Personal")
                .with_user("Personal User", "personal@example.com"),
            IdentityProfile::new("oss", "OSS").with_user("OSS User", "oss@example.com"),
        ],
        default_profile: Some("personal".to_string()),
        dir_rules: vec![DirRule {
            pattern: "~/work/**".to_string(),
            profile: "work".to_string(),
        }],
        remote_rules: vec![RemoteRule {
            pattern: "git@example.com:oss-org/**".to_string(),
            profile: "oss".to_string(),
        }],
        ..IdentityConfig::default()
    }
}

// ---------------------------------------------------------------------------
// Preferences → Identities：profile CRUD + 规则 + 默认 profile roundtrip
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn preferences_identities_profiles_rules_and_default_roundtrip(cx: &mut TestAppContext) {
    init_app(cx);
    let root = TempRoot::new("prefs-identities");
    let state_dir = root.join("state");
    let home = root.join("home");
    let ssh_dir = home.join(".ssh");
    fs::create_dir_all(&ssh_dir).expect("create ssh dir");
    root.write("home/.ssh/a_work.pub", "ssh-ed25519 AAAAMockPublicWork\n");
    root.write(
        "home/.ssh/b_personal.pub",
        "ssh-ed25519 AAAAMockPublicPersonal\n",
    );
    let work_key = root.write("home/.ssh/a_work", "synthetic-private-key-placeholder\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&work_key, fs::Permissions::from_mode(0o600)).expect("chmod 600");
    }
    #[cfg(not(unix))]
    let _ = &work_key;
    let overrides = IdentityTestOverrides {
        home_dir: Some(home.clone()),
        git_config_global: Some(root.join("isolated-global.gitconfig")),
        identities_dir: Some(home.join(".config").join("bosk").join("identities")),
        ssh_dir: Some(ssh_dir.clone()),
    };
    let (host, handle, cx) = setup_preferences(cx, 3, &state_dir, None, Some(overrides));

    reveal_item(&host, cx, "identity-profiles");

    // --- 新建 profile work（真实点击 + 输入框键入）---
    click(cx, handle, "identity-new-profile");
    type_into(cx, handle, "identity-input-id", "work");
    type_into(cx, handle, "identity-input-name", "Work");
    type_into(cx, handle, "identity-input-user-name", "Work User");
    type_into(cx, handle, "identity-input-user-email", "work@example.com");
    click(cx, handle, "identity-ssh-scan");
    assert_eq!(
        snapshot(cx).ssh_options.len(),
        2,
        "扫描 ~/.ssh/*.pub 应找到 2 个公钥"
    );
    click(cx, handle, "identity-ssh-option-0");
    let ssh_check_label = element_label(cx, handle, "identity-ssh-check");
    assert!(
        ssh_check_label.contains("SSH key 可用"),
        "选择私钥后应提示可用：{ssh_check_label:?}"
    );
    type_into(cx, handle, "identity-input-host", "github.com");
    type_into(cx, handle, "identity-input-host-login", "work-user");
    click(cx, handle, "identity-signing-gpg");
    type_into(cx, handle, "identity-input-signing-key", "ABC123");
    click(cx, handle, "identity-save-profile");

    let saved = snapshot(cx);
    assert_eq!(saved.config.profiles.len(), 1, "保存 1 个 profile");
    let work = saved
        .config
        .profile_by_id("work")
        .expect("work profile")
        .clone();
    assert_eq!(work.name, "Work");
    assert_eq!(work.user_name, "Work User");
    assert_eq!(work.user_email, "work@example.com");
    assert_eq!(work.ssh_key.as_deref(), Some(work_key.as_path()));
    assert_eq!(
        work.host_account
            .as_ref()
            .map(|a| (a.host.as_str(), a.login.as_str())),
        Some(("github.com", "work-user"))
    );
    assert_eq!(
        work.signing,
        Some(SigningConfig::new(
            SigningFormat::Gpg,
            Some("ABC123".to_string())
        ))
    );
    assert!(saved.editor.is_none(), "保存后关闭编辑器");
    let on_disk = read_identities_json(&state_dir);
    assert_eq!(on_disk, saved.config, "identities.json 与内存状态一致");
    let disk_text = fs::read_to_string(state_dir.join("identities.json")).unwrap();
    assert!(
        !disk_text.contains("synthetic-private-key-placeholder"),
        "identities.json 只存 key 路径，绝不保存私钥内容：{disk_text}"
    );

    // --- 新建 personal / scratch ---
    for (id, name, user_name, email) in [
        (
            "personal",
            "Personal",
            "Personal User",
            "personal@example.com",
        ),
        ("scratch", "Scratch", "Scratch User", "scratch@example.com"),
    ] {
        click(cx, handle, "identity-new-profile");
        type_into(cx, handle, "identity-input-id", id);
        type_into(cx, handle, "identity-input-name", name);
        type_into(cx, handle, "identity-input-user-name", user_name);
        type_into(cx, handle, "identity-input-user-email", email);
        click(cx, handle, "identity-save-profile");
    }
    assert_eq!(snapshot(cx).config.profiles.len(), 3);

    // --- 编辑已有 profile：id 只读，修改字段并保存 ---
    click(cx, handle, "identity-edit-work");
    render_frame(cx, handle);
    let readonly = element_label(cx, handle, "identity-editor-id-readonly");
    assert!(readonly.contains("work"), "编辑时 id 只读：{readonly:?}");
    cx.update(|_, cx| {
        identity_editor_set(cx, ProfileField::Name, "Work Renamed");
    });
    render_frame(cx, handle);
    click(cx, handle, "identity-save-profile");
    let edited = snapshot(cx);
    assert_eq!(
        edited.config.profile_by_id("work").map(|p| p.name.as_str()),
        Some("Work Renamed")
    );
    assert_eq!(read_identities_json(&state_dir), edited.config);

    // --- 删除 profile（scratch）---
    click(cx, handle, "identity-delete-scratch");
    let after_delete = snapshot(cx);
    assert!(
        after_delete.config.profile_by_id("scratch").is_none(),
        "scratch 已删除"
    );
    assert_eq!(after_delete.config.profiles.len(), 2);
    assert_eq!(read_identities_json(&state_dir), after_delete.config);

    // --- 默认 profile ---
    reveal_item(&host, cx, "identity-default");
    click(cx, handle, "identity-default-work");
    let with_default = snapshot(cx);
    assert_eq!(with_default.config.default_profile.as_deref(), Some("work"));
    assert_eq!(
        read_identities_json(&state_dir).default_profile.as_deref(),
        Some("work")
    );
    click(cx, handle, "identity-default-none");
    assert_eq!(snapshot(cx).config.default_profile, None);
    click(cx, handle, "identity-default-work");
    assert_eq!(
        read_identities_json(&state_dir).default_profile.as_deref(),
        Some("work")
    );

    // --- 目录规则：添加 → 编辑 → 持久化 ---
    reveal_item(&host, cx, "identity-dir-rules");
    click(cx, handle, "identity-dir-profile-work");
    type_into(cx, handle, "identity-input-dir-pattern", "~/work/**");
    click(cx, handle, "identity-dir-save");
    let rule_snapshot = snapshot(cx);
    assert_eq!(
        rule_snapshot.config.dir_rules,
        vec![DirRule {
            pattern: "~/work/**".to_string(),
            profile: "work".to_string(),
        }]
    );
    assert_eq!(
        read_identities_json(&state_dir).dir_rules,
        rule_snapshot.config.dir_rules
    );

    click(cx, handle, "identity-dir-rule-edit-0");
    cx.update(|_, cx| {
        identity_rule_set_pattern(cx, RuleKind::Dir, "~/work/projects/**");
    });
    render_frame(cx, handle);
    click(cx, handle, "identity-dir-save");
    let edited_rule = snapshot(cx);
    assert_eq!(
        edited_rule.config.dir_rules[0].pattern,
        "~/work/projects/**"
    );
    assert_eq!(
        read_identities_json(&state_dir).dir_rules[0].pattern,
        "~/work/projects/**"
    );
    let rule_label = element_label(cx, handle, "identity-dir-rule-label-0");
    assert!(
        rule_label.contains("~/work/projects/**") && rule_label.contains("Work Renamed"),
        "规则行展示 pattern → profile：{rule_label:?}"
    );

    // --- remote 规则：添加 → 编辑 → 删除 ---
    reveal_item(&host, cx, "identity-remote-rules");
    click(cx, handle, "identity-remote-profile-personal");
    type_into(
        cx,
        handle,
        "identity-input-remote-pattern",
        "git@github.com:org/**",
    );
    click(cx, handle, "identity-remote-save");
    assert_eq!(
        snapshot(cx).config.remote_rules,
        vec![RemoteRule {
            pattern: "git@github.com:org/**".to_string(),
            profile: "personal".to_string(),
        }]
    );
    assert_eq!(
        read_identities_json(&state_dir).remote_rules,
        snapshot(cx).config.remote_rules
    );
    click(cx, handle, "identity-remote-rule-edit-0");
    cx.update(|_, cx| {
        identity_rule_set_pattern(cx, RuleKind::Remote, "git@github.com:org/repo/**");
    });
    render_frame(cx, handle);
    click(cx, handle, "identity-remote-save");
    assert_eq!(
        read_identities_json(&state_dir).remote_rules[0].pattern,
        "git@github.com:org/repo/**"
    );
    click(cx, handle, "identity-remote-rule-delete-0");
    assert!(snapshot(cx).config.remote_rules.is_empty());
    assert!(read_identities_json(&state_dir).remote_rules.is_empty());

    // --- 删除 profile 同时清理引用它的规则/默认 ---
    // 当前目录规则指向 work 且默认 profile 为 work。
    reveal_item(&host, cx, "identity-profiles");
    click(cx, handle, "identity-delete-work");
    let cleaned = snapshot(cx);
    assert!(cleaned.config.profile_by_id("work").is_none());
    assert!(
        cleaned.config.dir_rules.is_empty(),
        "引用被删 profile 的目录规则应清理"
    );
    assert_eq!(
        cleaned.config.default_profile, None,
        "默认 profile 指向被删项时清空"
    );
    assert_eq!(read_identities_json(&state_dir), cleaned.config);
}

// ---------------------------------------------------------------------------
// SSH key 扫描 / check_ssh_key 警告
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn ssh_key_check_warnings_and_profile_rows(cx: &mut TestAppContext) {
    init_app(cx);
    let root = TempRoot::new("ssh-check");
    let state_dir = root.join("state");
    let home = root.join("home");
    let ssh_dir = home.join(".ssh");
    fs::create_dir_all(&ssh_dir).expect("create ssh dir");
    root.write("home/.ssh/work.pub", "ssh-ed25519 AAAAMockPublicWork\n");
    root.write(
        "home/.ssh/personal.pub",
        "ssh-ed25519 AAAAMockPublicPersonal\n",
    );
    root.write("home/.ssh/config", "Host github.com\n");
    let private_key = root.write("home/.ssh/work", "synthetic-private-key\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&private_key, fs::Permissions::from_mode(0o600)).expect("chmod 600");
    }
    #[cfg(not(unix))]
    let _ = &private_key;

    // 纯逻辑：scan_ssh_keys 只返回 *.pub（按路径排序），并推导同目录私钥路径。
    let options = scan_ssh_keys(&ssh_dir).expect("scan ssh keys");
    let public_names: Vec<String> = options
        .iter()
        .map(|option| {
            option
                .public_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(public_names, vec!["personal.pub", "work.pub"]);
    let work_option = options
        .iter()
        .find(|option| option.public_path.ends_with("work.pub"))
        .expect("work option");
    assert_eq!(work_option.private_path, private_key);
    let missing_dir = root.join("no-such-ssh");
    assert!(scan_ssh_keys(&missing_dir).is_err());

    // 纯逻辑：check_ssh_key 视图（存在性 / 可读 / 权限）。
    assert!(ssh_key_check_view("   ", Some(&home)).is_none());
    let ok_view = ssh_key_check_view("~/.ssh/work", Some(&home)).expect("work key view");
    assert_eq!(ok_view.path, private_key, "~ 展开到 home");
    assert!(ok_view.exists && ok_view.is_file && ok_view.usable);
    assert!(
        ok_view.warning.is_none(),
        "600 key 无警告：{:?}",
        ok_view.warning
    );
    assert_eq!(ok_view.permissions_checked, cfg!(unix));
    #[cfg(not(unix))]
    {
        assert!(
            ok_view
                .info
                .as_deref()
                .is_some_and(|note| note.contains("Windows skips POSIX permission checks")),
            "Windows 应提示跳过 POSIX 权限检查：{:?}",
            ok_view.info
        );
    }
    #[cfg(unix)]
    {
        assert!(ok_view.info.is_none());
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&private_key, fs::Permissions::from_mode(0o644)).expect("chmod 644");
        let insecure = ssh_key_check_view("~/.ssh/work", Some(&home)).expect("insecure view");
        assert_eq!(insecure.permissions_ok, Some(false));
        assert!(!insecure.usable);
        let warning = insecure.warning.clone().unwrap_or_default();
        assert!(warning.contains("too open"), "权限过宽警告：{warning}");
        assert!(insecure.summary().contains("警告"));
        fs::set_permissions(&private_key, fs::Permissions::from_mode(0o600)).expect("chmod 600");
    }
    let missing = ssh_key_check_view("~/.ssh/missing_key", Some(&home)).expect("missing view");
    assert!(!missing.exists && !missing.usable);
    let warning = missing.warning.clone().unwrap_or_default();
    assert!(
        warning.contains("does not exist"),
        "缺失 key 警告：{warning}"
    );
    assert!(missing.summary().contains("警告"));
    let dir_view = ssh_key_check_view(&ssh_dir.to_string_lossy(), Some(&home)).expect("dir view");
    assert!(
        dir_view
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("not a regular file"))
    );

    // 已保存 profile 的 SSH 提示。
    let missing_profile = IdentityProfile::new("broken", "Broken")
        .with_user("Broken", "broken@example.com")
        .with_ssh_key(home.join(".ssh").join("missing_key"));
    let feedback = profile_ssh_key_feedback(&missing_profile, Some(&home)).expect("feedback");
    assert!(feedback.warning.is_some());
    assert!(feedback.summary().contains("警告"));

    // GPUI：编辑器内缺失 key 警告 + 扫描选择后警告消失 + 保存后 profile 行警告。
    let overrides = IdentityTestOverrides {
        home_dir: Some(home.clone()),
        git_config_global: Some(root.join("isolated-global.gitconfig")),
        identities_dir: Some(home.join(".config").join("bosk").join("identities")),
        ssh_dir: Some(ssh_dir.clone()),
    };
    let (host, handle, cx) = setup_preferences(cx, 3, &state_dir, None, Some(overrides));
    reveal_item(&host, cx, "identity-profiles");
    click(cx, handle, "identity-new-profile");
    type_into(cx, handle, "identity-input-id", "warn");
    type_into(cx, handle, "identity-input-name", "Warn");
    type_into(
        cx,
        handle,
        "identity-input-ssh-key",
        &home.join(".ssh").join("missing_key").to_string_lossy(),
    );
    let warning_label = element_label(cx, handle, "identity-ssh-check");
    assert!(
        warning_label.contains("警告") && warning_label.contains("does not exist"),
        "缺失 key 应显示警告：{warning_label:?}"
    );
    // host 只填一个字段 → 校验错误且不落盘。
    type_into(cx, handle, "identity-input-host", "github.com");
    click(cx, handle, "identity-save-profile");
    let error_label = element_label(cx, handle, "identity-editor-error");
    assert!(
        error_label.contains("host 账号需同时填写"),
        "部分 host 账号应报错：{error_label:?}"
    );
    assert!(snapshot(cx).config.profiles.is_empty());
    // 清空 host 后通过扫描选择可用私钥并保存。
    cx.update(|_, cx| {
        identity_editor_set(cx, ProfileField::Host, "");
    });
    render_frame(cx, handle);
    click(cx, handle, "identity-ssh-scan");
    click(cx, handle, "identity-ssh-option-1");
    let ok_label = element_label(cx, handle, "identity-ssh-check");
    assert!(
        ok_label.contains("SSH key 可用"),
        "选择扫描到的私钥后应可用：{ok_label:?}"
    );
    click(cx, handle, "identity-save-profile");
    let row_label = element_label(cx, handle, "identity-profile-ssh-warn");
    assert!(
        row_label.contains("SSH key 可用"),
        "profile 行应复用 check_ssh_key 提示：{row_label:?}"
    );
}

// ---------------------------------------------------------------------------
// Repository → Identity：优先级显示 + 显式绑定/解绑 + git config 对照 + repo-local
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn repository_identity_priority_binding_and_local_sync(cx: &mut TestAppContext) {
    init_app(cx);
    let root = TempRoot::new("repo-identity");
    let state_dir = root.join("state");
    let home = root.join("home");
    let global = root.join("isolated-global.gitconfig");
    fs::create_dir_all(&home).expect("create home");
    fs::write(
        &global,
        "[user]\n\tname = Global User\n\temail = global@example.com\n",
    )
    .expect("write global gitconfig");
    let env = isolated_env(&home, &global);
    let config = sample_config();
    save_config(&state_dir, &config);

    let repo_work = home.join("work").join("repo-work");
    let repo_oss = home.join("oss").join("repo-oss");
    let repo_default = root.join("elsewhere").join("repo-default");
    init_git_repo(&repo_work, &env);
    init_git_repo(&repo_oss, &env);
    init_git_repo(&repo_default, &env);
    git_ok(
        &repo_oss,
        &env,
        &[
            "remote",
            "add",
            "origin",
            "git@example.com:oss-org/repo.git",
        ],
    );

    // 纯逻辑：explicit > dir > remote > default。
    let view_work = build_repo_identity_view(&config, &repo_work, Some(&home));
    let work_resolved = view_work.resolved.as_ref().expect("dir rule resolves");
    assert_eq!(work_resolved.profile_id, "work");
    assert_eq!(work_resolved.source, ResolveSource::DirRule);
    assert!(
        view_work.summary().contains("来源：目录规则"),
        "{}",
        view_work.summary()
    );

    let view_oss = build_repo_identity_view(&config, &repo_oss, Some(&home));
    let oss_resolved = view_oss.resolved.as_ref().expect("remote rule resolves");
    assert_eq!(oss_resolved.profile_id, "oss");
    assert_eq!(oss_resolved.source, ResolveSource::RemoteRule);
    assert!(
        view_oss.summary().contains("来源：remote 规则"),
        "{}",
        view_oss.summary()
    );

    let view_default = build_repo_identity_view(&config, &repo_default, Some(&home));
    let default_resolved = view_default.resolved.as_ref().expect("default resolves");
    assert_eq!(default_resolved.profile_id, "personal");
    assert_eq!(default_resolved.source, ResolveSource::Default);
    assert!(
        view_default.summary().contains("来源：默认 profile"),
        "{}",
        view_default.summary()
    );

    let no_default = IdentityConfig {
        default_profile: None,
        ..config.clone()
    };
    let view_none = build_repo_identity_view(&no_default, &repo_default, Some(&home));
    assert!(
        view_none.resolved.is_none(),
        "无默认且无规则命中 → 无生效身份"
    );
    assert!(
        view_none.summary().contains("生效身份：无"),
        "{}",
        view_none.summary()
    );

    // git config 对照纯逻辑：不一致 vs 一致。
    let entries = parse_show_origin_output(
        "file:C:/fake/.gitconfig\tuser.name Global User\nfile:C:/fake/.gitconfig\tuser.email global@example.com\n",
    );
    let compare = git_config_compare_summary(&entries, work_resolved);
    assert!(compare.contains("不一致"), "{compare}");
    let matching = parse_show_origin_output(
        "file:C:/fake/identities/work.gitconfig\tuser.name Work User\nfile:C:/fake/identities/work.gitconfig\tuser.email work@example.com\n",
    );
    let compare_ok = git_config_compare_summary(&matching, work_resolved);
    assert!(compare_ok.contains("一致"), "{compare_ok}");
    assert!(!compare_ok.contains("不一致"), "{compare_ok}");

    // GPUI Repository 页：生效身份 + 来源、显式绑定/解绑、合并保留其它键、repo-local。
    save_config(&state_dir, &config);
    // 预置 bosk-settings.json 的其它键（验证 identity 绑定合并写入不破坏其它键）。
    let repo_settings = repo_work.join(".git").join("bosk-settings.json");
    fs::write(&repo_settings, "{\n  \"other.key\": \"keep\"\n}\n").expect("seed repo settings");

    let overrides = IdentityTestOverrides {
        home_dir: Some(home.clone()),
        git_config_global: Some(global.clone()),
        identities_dir: Some(home.join(".config").join("bosk").join("identities")),
        ssh_dir: Some(home.join(".ssh")),
    };
    let (host, handle, cx) =
        setup_preferences(cx, 7, &state_dir, Some(&repo_work), Some(overrides));
    reveal_item(&host, cx, "identity-repo-panel-item");

    let resolved = element_label(cx, handle, "identity-repo-resolved");
    assert!(
        resolved.contains("Work") && resolved.contains("来源：目录规则"),
        "来源显示：{resolved:?}"
    );
    let compare_label = element_label(cx, handle, "identity-gitconfig-compare");
    assert!(
        compare_label.contains("不一致"),
        "git config 对照应显示不一致：{compare_label:?}"
    );
    let summary = element_label(cx, handle, "identity-gitconfig-summary");
    assert!(summary.contains("生效值"), "{summary:?}");
    assert!(
        element_label(cx, handle, "identity-gitconfig-row-0").contains("user."),
        "应列出 git config 生效键值"
    );

    // 显式绑定：覆盖目录规则，写 .git/bosk-settings.json 并保留其它键。
    click(cx, handle, "identity-bind-personal");
    let bound_label = element_label(cx, handle, "identity-repo-resolved");
    assert!(
        bound_label.contains("Personal") && bound_label.contains("来源：仓库显式绑定"),
        "显式绑定应覆盖目录规则：{bound_label:?}"
    );
    let settings_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&repo_settings).expect("read repo settings"))
            .expect("parse repo settings");
    assert_eq!(settings_json["identity.profile"], "personal");
    assert_eq!(settings_json["other.key"], "keep", "合并写入不得覆盖其它键");
    let notice = element_label(cx, handle, "identity-repo-notice");
    assert!(notice.contains("已显式绑定"), "绑定提示：{notice:?}");

    // 绑定后 SettingsStore 仓库层通过 reload_repo 保留 identity.profile：
    // 再写仓库级覆盖键不应把绑定键覆盖丢失。
    cx.update(|_, cx| {
        cx.global_mut::<SettingsGlobal>()
            .store
            .set_repo("git.user_name", serde_json::json!("Repo Override"))
            .expect("write repo scoped setting");
    });
    let after_store_write: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&repo_settings).expect("read repo settings"))
            .expect("parse repo settings");
    assert_eq!(after_store_write["identity.profile"], "personal");
    assert_eq!(after_store_write["git.user_name"], "Repo Override");

    // 解除绑定：回到目录规则，其它键保留。
    click(cx, handle, "identity-unbind");
    let unbound_label = element_label(cx, handle, "identity-repo-resolved");
    assert!(
        unbound_label.contains("Work") && unbound_label.contains("来源：目录规则"),
        "解除绑定后回到目录规则：{unbound_label:?}"
    );
    let unbound_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&repo_settings).expect("read repo settings"))
            .expect("parse repo settings");
    assert!(unbound_json.get("identity.profile").is_none());
    assert_eq!(unbound_json["other.key"], "keep");
    assert_eq!(unbound_json["git.user_name"], "Repo Override");

    // --- repo-local（git config --local）同步：默认关闭不写入 ---
    click(cx, handle, "identity-local-preview");
    let local = snapshot(cx);
    let plan = local.local_plan.clone().expect("local plan");
    assert!(
        plan.changed(),
        "plan 应显示 user.name/user.email 将修改：{:?}",
        plan.settings
    );
    assert_eq!(plan.profile_id, "work");
    let plan_label = element_label(cx, handle, "identity-local-plan-summary");
    assert!(plan_label.contains("将写入"), "{plan_label:?}");
    assert!(
        element_label(cx, handle, "identity-local-plan-row-0").contains("→"),
        "plan 行显示 previous → value"
    );
    assert!(
        local_config_value(&repo_work, "user.email").is_none(),
        "预览 plan 不得写 .git/config"
    );

    // 开关未开启：显式 apply 被拒绝且 .git/config 不变。
    let apply_err = cx.update(|_, cx| identity_local_apply(cx, &repo_work));
    assert!(
        apply_err.is_err(),
        "同步开关关闭时不得写 repo-local git config"
    );
    assert!(local_config_value(&repo_work, "user.email").is_none());

    // 打开显式开关后 apply 写入 .git/config。
    cx.update(|_, cx| {
        ui_workbench::identity_ui::set_identity_sync_enabled(cx, true);
    });
    render_frame(cx, handle);
    click(cx, handle, "identity-local-apply");
    assert_eq!(
        local_config_value(&repo_work, "user.name").as_deref(),
        Some("Work User")
    );
    assert_eq!(
        local_config_value(&repo_work, "user.email").as_deref(),
        Some("work@example.com")
    );
    let applied_notice = element_label(cx, handle, "identity-local-notice");
    assert!(
        applied_notice.contains("已写入"),
        "apply 提示：{applied_notice:?}"
    );

    // revert 恢复写入前的值（此前 .git/config 无 user.name/user.email → 移除）。
    click(cx, handle, "identity-local-revert");
    assert!(
        local_config_value(&repo_work, "user.email").is_none(),
        "revert 后 .git/config 不应保留 user.email"
    );
    assert!(local_config_value(&repo_work, "user.name").is_none());
    let revert_notice = element_label(cx, handle, "identity-local-notice");
    assert!(
        revert_notice.contains("已 revert"),
        "revert 提示：{revert_notice:?}"
    );

    // 再验证 revert 恢复已有旧值（previous Some）：先写旧值再预览/apply/revert。
    git_ok(
        &repo_work,
        &[],
        &["config", "--local", "user.name", "Old Local"],
    );
    cx.update(|_, cx| {
        identity_local_preview(cx, &repo_work).expect("preview with previous");
    });
    // 重新渲染让 plan 缓存失效并读取新预览。
    cx.update(|_, cx| {
        ui_workbench::identity_ui::identity_invalidate_repo_panel(cx);
    });
    render_frame(cx, handle);
    click(cx, handle, "identity-local-preview");
    click(cx, handle, "identity-local-apply");
    assert_eq!(
        local_config_value(&repo_work, "user.name").as_deref(),
        Some("Work User")
    );
    click(cx, handle, "identity-local-revert");
    assert_eq!(
        local_config_value(&repo_work, "user.name").as_deref(),
        Some("Old Local"),
        "revert 应恢复 previous 值"
    );
}

// ---------------------------------------------------------------------------
// 同步到 git config：plan 预览不落盘 → apply（GIT_CONFIG_GLOBAL 隔离）→
// 真 git --show-origin → revert 恢复；未开启时全局配置不变
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn git_config_sync_plan_apply_revert_with_isolated_global(cx: &mut TestAppContext) {
    init_app(cx);
    let root = TempRoot::new("gitconfig-sync");
    let state_dir = root.join("state");
    let home = root.join("home");
    let global = root.join("isolated-global.gitconfig");
    fs::create_dir_all(&home).expect("create home");
    let baseline = "[user]\n\tname = Personal User\n\temail = personal@example.com\n[alias]\n\tco = checkout\n";
    fs::write(&global, baseline).expect("write baseline global");
    let env = isolated_env(&home, &global);
    let config = sample_config();
    save_config(&state_dir, &config);
    let repo = home.join("work").join("repo");
    init_git_repo(&repo, &env);
    let repo_local_config = repo.join(".git").join("config");
    let local_before = fs::read_to_string(&repo_local_config).expect("read .git/config");

    // 基线：终端 git（隔离环境）使用 global 身份。
    let (origin_before, email_before) = show_origin_value(&repo, &env, "user.email");
    assert_eq!(email_before, "personal@example.com");
    assert!(
        origin_before.contains("isolated-global.gitconfig"),
        "{origin_before}"
    );

    let overrides = IdentityTestOverrides {
        home_dir: Some(home.clone()),
        git_config_global: Some(global.clone()),
        identities_dir: Some(home.join(".config").join("bosk").join("identities")),
        ssh_dir: Some(home.join(".ssh")),
    };
    let (host, handle, cx) = setup_preferences(cx, 3, &state_dir, Some(&repo), Some(overrides));
    reveal_item(&host, cx, "identity-sync");

    // 默认关闭：开关未开启。
    assert!(
        !cx.update(|_, cx| identity_sync_enabled(cx)),
        "同步到 git config 默认关闭"
    );
    let state_label = element_label(cx, handle, "identity-sync-state");
    assert!(state_label.contains("未开启"), "{state_label:?}");

    // 选择 profile=work、目录=当前仓库，预览 plan（只读，不落盘）。
    click(cx, handle, "identity-sync-profile-work");
    click(cx, handle, "identity-sync-use-repo");
    let snap = snapshot(cx);
    assert_eq!(
        PathBuf::from(&snap.sync_dir),
        repo,
        "使用当前仓库填入同步目录"
    );
    click(cx, handle, "identity-sync-preview");
    let snap = snapshot(cx);
    let plan = snap.sync_plan.clone().expect("sync plan preview");
    assert!(!plan.applied);
    assert!(plan.changed(), "plan 应显示将修改 2 个文件");
    assert_eq!(plan.files.len(), 2);
    assert_eq!(plan.profile_id, "work");
    assert_eq!(
        plan.rows.len(),
        3,
        "user.name / user.email / includeIf path"
    );
    let summary = element_label(cx, handle, "identity-sync-plan-summary");
    assert!(summary.contains("将修改 2 个文件"), "{summary:?}");
    let row0 = element_label(cx, handle, "identity-sync-plan-row-0");
    assert!(row0.contains("user.name = Work User"), "{row0:?}");
    let row1 = element_label(cx, handle, "identity-sync-plan-row-1");
    assert!(row1.contains("user.email = work@example.com"), "{row1:?}");
    let row2 = element_label(cx, handle, "identity-sync-plan-row-2");
    assert!(
        row2.contains("includeIf") && row2.contains("work.gitconfig"),
        "{row2:?}"
    );
    assert_eq!(
        fs::read_to_string(&global).expect("read global"),
        baseline,
        "预览 plan 绝不修改全局 git config"
    );
    let profile_file = home
        .join(".config")
        .join("bosk")
        .join("identities")
        .join("work.gitconfig");
    assert!(
        !profile_file.exists(),
        "预览 plan 不得生成 profile gitconfig"
    );
    assert_eq!(
        fs::read_to_string(&repo_local_config).unwrap(),
        local_before,
        "includeIf 预览不得改 .git/config"
    );

    // 未开启时点击 apply（按钮禁用）+ 直接调用 apply 均不写盘。
    click(cx, handle, "identity-sync-apply");
    assert_eq!(fs::read_to_string(&global).unwrap(), baseline);
    assert!(!profile_file.exists());
    let apply_err = cx.update(|_, cx| identity_sync_apply(cx));
    assert!(apply_err.is_err());
    assert_eq!(fs::read_to_string(&global).unwrap(), baseline);
    assert!(!profile_file.exists());

    // 显式打开开关（持久化到 settings.json）。
    click(cx, handle, "identity-sync-enabled");
    assert!(cx.update(|_, cx| identity_sync_enabled(cx)));
    let persisted = cx.update(|_, cx| {
        cx.global::<SettingsGlobal>()
            .store
            .user_value("identity.sync_enabled")
            .cloned()
    });
    assert_eq!(persisted, Some(serde_json::json!(true)));
    assert_eq!(
        fs::read_to_string(&global).unwrap(),
        baseline,
        "只开开关不写 git config"
    );

    // 显式 apply：写入 profile gitconfig + 全局 includeIf 标记块。
    click(cx, handle, "identity-sync-apply");
    let snap = snapshot(cx);
    let applied = snap.sync_plan.clone().expect("applied plan");
    assert!(applied.applied);
    let notice = element_label(cx, handle, "identity-sync-notice");
    assert!(notice.contains("已应用"), "{notice:?}");
    assert!(profile_file.is_file(), "apply 应生成 profile gitconfig");
    let profile_text = fs::read_to_string(&profile_file).unwrap();
    assert!(profile_text.contains("[user]"));
    assert!(profile_text.contains("name = Work User"));
    assert!(profile_text.contains("email = work@example.com"));
    let global_after = fs::read_to_string(&global).unwrap();
    assert!(
        global_after.starts_with(baseline),
        "保留用户原有 global 配置"
    );
    assert!(global_after.contains("# >>> bosk identity sync profile=work gitdir="));
    assert!(global_after.contains("[includeIf \"gitdir:"));
    assert_eq!(
        fs::read_to_string(&repo_local_config).unwrap(),
        local_before,
        "includeIf apply 不得写 .git/config"
    );

    // 真 git：`git config --show-origin user.email` 正确指向 work profile 文件。
    let (origin_email, email) = show_origin_value(&repo, &env, "user.email");
    assert_eq!(
        email, "work@example.com",
        "git config --show-origin user.email"
    );
    assert!(
        origin_email.contains("identities/work.gitconfig"),
        "origin={origin_email}"
    );
    let (origin_name, name) = show_origin_value(&repo, &env, "user.name");
    assert_eq!(name, "Work User");
    assert!(
        origin_name.contains("identities/work.gitconfig"),
        "origin={origin_name}"
    );

    // Repository 页的生效值对照：刷新后应显示一致。
    select_page(&host, cx, 7);
    reveal_item(&host, cx, "identity-repo-panel-item");
    let compare = element_label(cx, handle, "identity-gitconfig-compare");
    assert!(
        compare.contains("一致") && !compare.contains("不一致"),
        "apply 后 git config 对照应一致：{compare:?}"
    );
    let git_rows: Vec<String> = (0..6)
        .filter_map(|ix| try_element_label(cx, handle, &format!("identity-gitconfig-row-{ix}")))
        .collect();
    assert!(
        git_rows
            .iter()
            .any(|row| row.contains("user.email = work@example.com")
                && row.contains("identities/work.gitconfig")),
        "生效值应来自 work.gitconfig：{git_rows:?}"
    );

    // revert：先预览（不写）再确认 → 精确恢复原全局配置并删除 profile 文件。
    select_page(&host, cx, 3);
    reveal_item(&host, cx, "identity-sync");
    click(cx, handle, "identity-sync-revert-preview");
    let snap = snapshot(cx);
    let revert_plan = snap.sync_revert_plan.clone().expect("revert preview");
    assert!(!revert_plan.files.is_empty(), "revert 预览应列出文件");
    let revert_summary = element_label(cx, handle, "identity-sync-revert-summary");
    assert!(revert_summary.contains("将回退"), "{revert_summary:?}");
    assert_eq!(
        fs::read_to_string(&global).unwrap(),
        global_after,
        "revert 预览不得修改文件"
    );
    click(cx, handle, "identity-sync-revert-apply");
    assert_eq!(
        fs::read_to_string(&global).unwrap(),
        baseline,
        "revert 应精确恢复全局 gitconfig"
    );
    assert!(
        !profile_file.exists(),
        "revert 应删除不再引用的 profile gitconfig"
    );
    let revert_notice = element_label(cx, handle, "identity-sync-notice");
    assert!(revert_notice.contains("已 revert"), "{revert_notice:?}");
    let (origin_after, email_after) = show_origin_value(&repo, &env, "user.email");
    assert_eq!(email_after, "personal@example.com");
    assert!(
        origin_after.contains("isolated-global.gitconfig"),
        "{origin_after}"
    );
}

// ---------------------------------------------------------------------------
// Workbench 多标签：活动标签 identity 显示 + 切标签刷新 + 新开仓库自动套用提示
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn workbench_tabs_show_identity_and_auto_apply_on_open(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        register_workbench_panels(cx);
        cx.bind_keys(tab_action_bindings());
    });
    let root = TempRoot::new("workbench-tabs");
    let state_dir = root.join("state");
    let layout_dir = root.join("layout");
    let home = root.join("home");
    let global = root.join("isolated-global.gitconfig");
    fs::create_dir_all(&home).expect("create home");
    fs::write(
        &global,
        "[user]\n\tname = Personal User\n\temail = personal@example.com\n",
    )
    .expect("write global");
    let env = isolated_env(&home, &global);
    let config = IdentityConfig {
        profiles: vec![
            IdentityProfile::new("work", "Work").with_user("Work User", "work@example.com"),
            IdentityProfile::new("personal", "Personal")
                .with_user("Personal User", "personal@example.com"),
        ],
        default_profile: Some("personal".to_string()),
        dir_rules: vec![DirRule {
            pattern: "~/work/**".to_string(),
            profile: "work".to_string(),
        }],
        ..IdentityConfig::default()
    };
    save_config(&state_dir, &config);

    let repo_a = home.join("work").join("repo-a");
    let repo_b = home.join("personal").join("repo-b");
    let repo_c = home.join("work").join("repo-c");
    for repo in [&repo_a, &repo_b, &repo_c] {
        init_git_repo(repo, &env);
        seed_commit(repo, &env);
    }

    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(&state_dir, None),
        });
        cx.set_global(IdentityTestOverrides {
            home_dir: Some(home.clone()),
            git_config_global: Some(global.clone()),
            identities_dir: Some(home.join(".config").join("bosk").join("identities")),
            ssh_dir: Some(home.join(".ssh")),
        });
    });

    let mut handle = None;
    let (view, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        WorkbenchView::new(
            LayoutStore::new(&layout_dir),
            vec![repo_a.clone(), repo_b.clone()],
            None,
            window,
            cx,
        )
    });
    let handle = handle.expect("window handle");

    // 标签 1（~/work/repo-a）：活动标签命中目录规则 → 自动套用并提示；状态栏显示。
    let active = cx
        .read(|cx| view.read(cx).active_identity().cloned())
        .expect("active identity");
    assert_eq!(active.source, Some(ResolveSource::DirRule));
    assert_eq!(active.display_name.as_deref(), Some("Work"));
    assert_eq!(active.status_label(), "Identity: Work（目录规则）");
    let notice = cx
        .read(|cx| view.read(cx).workspace_notice().map(str::to_string))
        .unwrap_or_default();
    assert!(
        notice.contains("已按目录规则自动套用身份：Work（work）"),
        "新打开仓库应提示自动套用：{notice:?}"
    );
    let status_label = element_label(cx, handle, "workbench-active-identity");
    assert!(
        status_label.contains("Identity: Work") && status_label.contains("目录规则"),
        "状态栏 identity：{status_label:?}"
    );

    // 切到标签 2（~/personal/repo-b）：滚动到默认 profile。
    cx.simulate_keystrokes("ctrl-2");
    let active_b = cx
        .read(|cx| view.read(cx).active_identity().cloned())
        .expect("active identity b");
    assert_eq!(active_b.source, Some(ResolveSource::Default));
    assert_eq!(active_b.display_name.as_deref(), Some("Personal"));
    assert_eq!(
        active_b.status_label(),
        "Identity: Personal（默认 profile）"
    );
    let status_label_b = element_label(cx, handle, "workbench-active-identity");
    assert!(
        status_label_b.contains("Identity: Personal"),
        "切换标签后状态栏刷新：{status_label_b:?}"
    );

    // 显式绑定 repo-b → work：后台泵按 IdentityUi revision 刷新当前活动标签。
    cx.update(|_, cx| identity_bind_repo(cx, &repo_b, "work"));
    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.poll_background(cx);
        });
    });
    let active_bound = cx
        .read(|cx| view.read(cx).active_identity().cloned())
        .expect("active identity bound");
    assert_eq!(active_bound.source, Some(ResolveSource::RepoExplicit));
    assert_eq!(active_bound.display_name.as_deref(), Some("Work"));
    assert_eq!(
        active_bound.status_label(),
        "Identity: Work（仓库显式绑定）"
    );
    let status_label_bound = element_label(cx, handle, "workbench-active-identity");
    assert!(
        status_label_bound.contains("仓库显式绑定"),
        "显式绑定后状态栏刷新：{status_label_bound:?}"
    );

    // 切回标签 1 再切回标签 2：仍各自显示正确来源。
    cx.simulate_keystrokes("ctrl-1");
    let active_a_again = cx
        .read(|cx| view.read(cx).active_identity().cloned())
        .expect("active identity a");
    assert_eq!(active_a_again.source, Some(ResolveSource::DirRule));
    cx.simulate_keystrokes("ctrl-2");
    let active_b_again = cx
        .read(|cx| view.read(cx).active_identity().cloned())
        .expect("active identity b again");
    assert_eq!(active_b_again.source, Some(ResolveSource::RepoExplicit));

    // 打开新仓库标签（~/work/repo-c）→ 命中目录规则，自动套用并提示。
    cx.update_window(handle, |_root, window, cx| {
        view.update(cx, |view, cx| {
            let ix = view.open_repo_tab(repo_c.clone(), window, cx);
            assert_eq!(ix, 2, "打开第 3 个仓库标签");
        });
    })
    .unwrap();
    let active_c = cx
        .read(|cx| view.read(cx).active_identity().cloned())
        .expect("active identity c");
    assert_eq!(active_c.source, Some(ResolveSource::DirRule));
    assert_eq!(active_c.display_name.as_deref(), Some("Work"));
    let notice_c = cx
        .read(|cx| view.read(cx).workspace_notice().map(str::to_string))
        .unwrap_or_default();
    assert!(
        notice_c.contains("已按目录规则自动套用身份：Work（work）"),
        "新开标签应提示自动套用：{notice_c:?}"
    );
}
