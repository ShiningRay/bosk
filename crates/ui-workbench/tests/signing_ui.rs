//! Commit Signing 设置页集成测试（issue #105）：
//! - 纯逻辑/真实 git：隔离 GIT_CONFIG_GLOBAL 下 plan 预览不写盘 → 显式 apply
//!   才写入；全局与仓库级（local）两份 git config 互不污染；
//! - GPUI Preferences → Commit Signing 页：格式 / key 选择 / 仓库级覆盖读写、
//!   plan 预览与 apply、GPG 公钥上传 mock（POST /user/gpg_keys）、已上传比对、
//!   两阶段确认删除（DELETE /user/gpg_keys/{id}）、SSH 公钥上传 mock；
//! - 未连接 GitHub 时明确提示（使用 MemoryTokenStore 避免触碰真实 keychain）。

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{MockResponse, MockServer};
use gpui_kit::component::setting::{SelectIndex, Settings, SettingsState};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, Entity, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, TestAppContext, VisualTestContext, div,
};
use serde_json::{Value, json};
use signing::SshPublicKey;
use ui_workbench::signing_ui::{
    GitHubTestConnection, SigningForm, SigningScopeChoice, SigningTestOverrides,
    apply_signing_plan_blocking, preview_signing_plan_blocking,
};
use ui_workbench::{
    SettingsGlobal, SettingsStore, SigningUiState, preferences_pages, signing_snapshot,
};

const TOKEN: &str = "ghp_mock_signing_ui_token_never_in_ui";

fn temp_dir(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "bosk-signing-ui-it-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("create temp dir");
    path
}

struct TestRepo {
    path: PathBuf,
}

impl TestRepo {
    fn new(name: &str) -> Self {
        let path = temp_dir(name);
        let repo = Self { path };
        repo.git(&["init", "-b", "main"]);
        repo.git(&["config", "user.email", "signing-ui@example.com"]);
        repo.git(&["config", "user.name", "Bosk Signing UI"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        repo.git(&["config", "tag.gpgsign", "false"]);
        repo
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

// ---------------------------------------------------------------------------
// 纯逻辑 / 真实 git：plan 预览 → 显式 apply（global + local）
// ---------------------------------------------------------------------------

#[test]
fn plan_preview_never_writes_and_apply_writes_isolated_global_and_local_config() {
    let repo = TestRepo::new("plan-global-local");
    let global_config = temp_dir("plan-global-file").join("gitconfig");
    let overrides = SigningTestOverrides {
        git_config_global: Some(global_config.clone()),
        ..SigningTestOverrides::default()
    };
    let global_form = SigningForm {
        format: signing::SigningFormat::Ssh,
        signing_key: "/home/u/.ssh/id_ed25519.pub".to_string(),
        ssh_program: "ssh-keygen".to_string(),
        allowed_signers_file: "/home/u/.ssh/allowed_signers".to_string(),
        sign_commits: true,
        sign_tags: false,
        ..SigningForm::default()
    };

    // 预览：绝不写任何文件。
    let preview = preview_signing_plan_blocking(
        &global_form,
        SigningScopeChoice::Global,
        None,
        Some(&overrides),
    )
    .expect("global plan");
    assert!(preview.changed_count() >= 5, "{:?}", preview.rows());
    assert!(!global_config.exists(), "plan 预览不得写 global git config");
    let local_config = repo.path.join(".git").join("config");
    let local_before = std::fs::read_to_string(&local_config).unwrap();
    assert!(!local_before.contains("format = ssh"));

    // 显式 apply（global）。
    apply_signing_plan_blocking(&preview, None, Some(&overrides)).expect("apply global");
    let global_text = std::fs::read_to_string(&global_config).expect("global config written");
    assert!(global_text.contains("format = ssh"), "{global_text}");
    assert!(global_text.contains("gpgsign = true"), "{global_text}");
    assert!(
        global_text.contains("allowedSignersFile = /home/u/.ssh/allowed_signers"),
        "{global_text}"
    );
    assert!(
        !std::fs::read_to_string(&local_config)
            .unwrap()
            .contains("format = ssh"),
        "global apply 不得写 local config"
    );

    // 仓库级覆盖（local）使用不同表单：只写 .git/config，不动 global。
    let local_form = SigningForm {
        format: signing::SigningFormat::Ssh,
        signing_key: "/repo/.ssh/repo_key.pub".to_string(),
        ssh_program: "ssh-keygen".to_string(),
        allowed_signers_file: "/repo/.ssh/allowed_signers".to_string(),
        sign_commits: true,
        sign_tags: true,
        ..SigningForm::default()
    };
    let local_preview = preview_signing_plan_blocking(
        &local_form,
        SigningScopeChoice::Local,
        Some(&repo.path),
        Some(&overrides),
    )
    .expect("local plan");
    assert!(!local_preview.is_unchanged());
    apply_signing_plan_blocking(&local_preview, Some(&repo.path), Some(&overrides))
        .expect("apply local");
    let local_text = std::fs::read_to_string(&local_config).unwrap();
    assert!(local_text.contains("format = ssh"), "{local_text}");
    assert!(local_text.contains("repo_key.pub"), "{local_text}");
    assert!(local_text.contains("gpgsign = true"), "{local_text}");
    let global_after = std::fs::read_to_string(&global_config).unwrap();
    assert_eq!(global_after, global_text, "local apply 不得改写 global");

    // 再预览 global：不同字段（signingkey 已变？global 没变）仍无改动（幂等）。
    let again_global = preview_signing_plan_blocking(
        &global_form,
        SigningScopeChoice::Global,
        None,
        Some(&overrides),
    )
    .unwrap();
    assert!(again_global.is_unchanged(), "{:?}", again_global.rows());

    // format = off：plan 为空（空 diff），apply 不写任何键。
    let off_form = SigningForm::default();
    let off_plan = preview_signing_plan_blocking(
        &off_form,
        SigningScopeChoice::Global,
        None,
        Some(&overrides),
    )
    .unwrap();
    assert!(off_plan.rows().is_empty());
    apply_signing_plan_blocking(&off_plan, None, Some(&overrides)).expect("apply off no-op");
    assert_eq!(
        std::fs::read_to_string(&global_config).unwrap(),
        global_text
    );
    // 没打开仓库时 local 预览应报错（不 panic）。
    let missing = preview_signing_plan_blocking(
        &local_form,
        SigningScopeChoice::Local,
        None,
        Some(&overrides),
    );
    assert!(missing.is_err());
}

#[test]
fn discovery_uses_overrides_and_never_invokes_real_keychain() {
    let key = SshPublicKey {
        path: PathBuf::from("/tmp/fake_id_ed25519.pub"),
        key_type: "ssh-ed25519".to_string(),
        key_data: "AAAAC3NzaC1lZDI1NTE5AAAAIMockKey".to_string(),
        comment: Some("mock@example.com".to_string()),
        fingerprint: Some("SHA256:mockfingerprint".to_string()),
    };
    let overrides = SigningTestOverrides {
        ssh_keys: Some(vec![key.clone()]),
        gpg_keys: Some(Vec::new()),
        ..SigningTestOverrides::default()
    };
    let result =
        ui_workbench::signing_ui::discover_signing_keys(&SigningForm::default(), &overrides);
    assert_eq!(result.ssh_keys.len(), 1);
    assert_eq!(
        result.ssh_keys[0].fingerprint.as_deref(),
        Some("SHA256:mockfingerprint")
    );
    assert!(result.gpg_keys.is_empty());
    assert!(result.ssh_error.is_none());
    assert!(result.gpg_error.is_none());
}

// ---------------------------------------------------------------------------
// GPUI Preferences 宿主（实际 Preferences 页集合 + 选中 Commit Signing 页）
// ---------------------------------------------------------------------------

struct PreferencesHost {
    state: Entity<SettingsState>,
    pages: Vec<gpui_kit::component::setting::SettingPage>,
}

impl PreferencesHost {
    fn new(window: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) -> Self {
        let pages = preferences_pages();
        let state = cx.new(|cx| {
            let mut state = SettingsState::new(window, cx);
            // 页签顺序：General(0) / Git(1) / Commit Signing(2) / ...
            state.set_selected_index(
                SelectIndex {
                    page_ix: 2,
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
            Settings::new("bosk-signing-prefs")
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
    state_dir: &Path,
    repo: &Path,
    overrides: SigningTestOverrides,
) -> (
    Entity<PreferencesHost>,
    AnyWindowHandle,
    &'a mut VisualTestContext,
) {
    let state_dir = state_dir.to_path_buf();
    let repo = repo.to_path_buf();
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(state_dir, Some(repo)),
        });
        cx.set_global(overrides);
    });
    let mut handle = None;
    let (host, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        PreferencesHost::new(window, cx)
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

fn element_label(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) -> String {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        let snapshot = window.find(ElementId::Name(SharedString::from(id.to_string())));
        snapshot.label().unwrap_or_default().to_string()
    })
    .unwrap_or_else(|_| panic!("label of {id}"))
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

fn wait_state(
    cx: &mut VisualTestContext,
    what: &str,
    mut pred: impl FnMut(&SigningUiState) -> bool,
) -> SigningUiState {
    let start = Instant::now();
    loop {
        cx.run_until_parked();
        let snapshot = cx.update(|_, cx| signing_snapshot(cx));
        if pred(&snapshot) {
            return snapshot;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "等待超时：{what}；state={snapshot:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn store_value(cx: &mut VisualTestContext, key: &str) -> serde_json::Value {
    cx.update(|_, cx| {
        cx.global::<SettingsGlobal>()
            .store
            .user_value(key)
            .cloned()
            .unwrap_or(Value::Null)
    })
}

fn store_repo_value(cx: &mut VisualTestContext, key: &str) -> Option<Value> {
    cx.update(|_, cx| cx.global::<SettingsGlobal>().store.repo_value(key).cloned())
}

fn mock_ssh_key(path: &str, key_data: &str, fingerprint: &str) -> SshPublicKey {
    SshPublicKey {
        path: PathBuf::from(path),
        key_type: "ssh-ed25519".to_string(),
        key_data: key_data.to_string(),
        comment: Some("Mock <mock@example.com>".to_string()),
        fingerprint: Some(fingerprint.to_string()),
    }
}

fn mock_gpg_key() -> signing::GpgKey {
    signing::GpgKey {
        key_id: "9DC6B398BC89DDC4".to_string(),
        fingerprint: "CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4".to_string(),
        uid: "Bosk Gpg Tester <gpg-tester@example.com>".to_string(),
        emails: vec!["gpg-tester@example.com".to_string()],
        expires: None,
        expired: false,
        uids: vec!["Bosk Gpg Tester <gpg-tester@example.com>".to_string()],
        subkeys: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// GPUI：Preferences Commit Signing 配置读写 + plan 预览 + 显式 apply
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn preferences_commit_signing_config_plan_and_apply(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("prefs-plan");
    let state_dir = temp_dir("prefs-plan-state");
    let global_config = temp_dir("prefs-plan-global").join("gitconfig");
    let key0 = mock_ssh_key(
        "/tmp/bosk_global_id_ed25519.pub",
        "AAAAC3NzaC1lZDI1NTE5AAAAIGlobalKey",
        "SHA256:globalKeyFp",
    );
    let key1 = mock_ssh_key(
        "/tmp/bosk_repo_id_ed25519.pub",
        "AAAAC3NzaC1lZDI1NTE5AAAAIRepoKey",
        "SHA256:repoKeyFp",
    );
    let overrides = SigningTestOverrides {
        git_config_global: Some(global_config.clone()),
        ssh_keys: Some(vec![key0.clone(), key1.clone()]),
        gpg_keys: Some(vec![mock_gpg_key()]),
        gpg_public_key: Some(
            "-----BEGIN PGP PUBLIC KEY BLOCK-----\nMOCK\n-----END PGP PUBLIC KEY BLOCK-----"
                .to_string(),
        ),
        ssh_dir: Some(PathBuf::from("/tmp/bosk-mock-ssh")),
        ssh_keygen_program: Some("ssh-keygen".to_string()),
        ..SigningTestOverrides::default()
    };
    let (host, handle, cx) = setup_preferences(cx, &state_dir, &repo.path, overrides);

    // 页签 2 是 Commit Signing；按 scope 写 Bosk 设置层。
    reveal_item(&host, cx, "signing-format");
    click(cx, handle, "signing-format-ssh");
    assert_eq!(store_value(cx, "signing.format"), json!("ssh"));
    let local_cfg = repo.path.join(".git").join("config");
    assert!(
        !std::fs::read_to_string(&local_cfg)
            .unwrap()
            .contains("format = ssh"),
        "修改设置字段不得静默写 git config"
    );

    // 扫描 SSH 公钥并选择全局 key0。
    reveal_item(&host, cx, "signing-ssh-keys");
    click(cx, handle, "signing-ssh-scan");
    let snap = wait_state(cx, "ssh keys discovered", |state| {
        !state.ssh_loading && state.ssh_keys.len() == 2
    });
    assert!(snap.ssh_error.is_none(), "{:?}", snap.ssh_error);
    click(cx, handle, "signing-ssh-key-0");
    assert_eq!(
        store_value(cx, "signing.signing_key"),
        json!(key0.path.display().to_string())
    );

    // 切到仓库级覆盖（local），选择 key1 → 写入仓库层，用户层保持 key0。
    reveal_item(&host, cx, "signing-scope");
    click(cx, handle, "signing-scope-local");
    assert!(
        cx.update(|_, cx| {
            cx.global::<ui_workbench::SigningUi>()
                .state
                .lock()
                .unwrap()
                .scope
        }) == SigningScopeChoice::Local
    );
    reveal_item(&host, cx, "signing-ssh-keys");
    click(cx, handle, "signing-ssh-key-1");
    assert_eq!(
        store_repo_value(cx, "signing.signing_key"),
        Some(json!(key1.path.display().to_string()))
    );
    assert_eq!(
        store_value(cx, "signing.signing_key"),
        json!(key0.path.display().to_string()),
        "local 覆盖不得改写全局用户层"
    );

    // 预览 local plan：列出将修改的键值，但 git config 仍未写。
    reveal_item(&host, cx, "signing-plan");
    click(cx, handle, "signing-plan-preview");
    let snap = wait_state(cx, "local plan preview", |state| {
        !state.plan_loading && state.plan.is_some()
    });
    let plan = snap.plan.expect("plan");
    assert_eq!(plan.scope, SigningScopeChoice::Local);
    assert!(plan.scope_label.contains("--local"), "{}", plan.scope_label);
    let rows = plan.rows();
    let format_row = rows
        .iter()
        .find(|row| row.key == "gpg.format")
        .expect("gpg.format row");
    assert_eq!(format_row.value, "ssh");
    assert!(format_row.changed);
    let key_row = rows
        .iter()
        .find(|row| row.key == "user.signingkey")
        .expect("user.signingkey row");
    assert_eq!(key_row.value, key1.path.display().to_string());
    assert!(
        !std::fs::read_to_string(&local_cfg)
            .unwrap()
            .contains("format = ssh"),
        "plan 预览不得写 local git config"
    );
    assert!(!global_config.exists(), "plan 预览不得写 global git config");
    let summary = element_label(cx, handle, "signing-plan-summary");
    assert!(summary.contains("将修改"), "plan UI: {summary:?}");
    let row_label = element_label(cx, handle, "signing-plan-row-gpg.format");
    assert!(
        row_label.contains("gpg.format"),
        "plan row UI: {row_label:?}"
    );

    // 显式点击应用才写 local config；global 文件仍不存在。
    click(cx, handle, "signing-plan-apply");
    let snap = wait_state(cx, "local plan applied", |state| {
        !state.plan_loading && state.plan_notice.is_some()
    });
    assert!(snap.plan.as_ref().is_some_and(|p| p.applied));
    let local_text = std::fs::read_to_string(&local_cfg).unwrap();
    assert!(local_text.contains("format = ssh"), "{local_text}");
    assert!(
        local_text.contains("bosk_repo_id_ed25519.pub"),
        "{local_text}"
    );
    assert!(
        !global_config.exists(),
        "local apply 不得创建 global config"
    );
    let notice = element_label(cx, handle, "signing-plan-notice");
    assert!(notice.contains("已应用"), "notice UI: {notice:?}");

    // 全局 plan：从用户层 key0 构建，目标 --global；apply 后只写 global。
    reveal_item(&host, cx, "signing-scope");
    click(cx, handle, "signing-scope-global");
    reveal_item(&host, cx, "signing-plan");
    click(cx, handle, "signing-plan-preview");
    let snap = wait_state(cx, "global plan preview", |state| {
        !state.plan_loading && state.plan.is_some()
    });
    let plan = snap.plan.expect("global plan");
    assert_eq!(plan.scope, SigningScopeChoice::Global);
    assert_eq!(
        plan.rows()
            .iter()
            .find(|row| row.key == "user.signingkey")
            .unwrap()
            .value,
        key0.path.display().to_string()
    );
    click(cx, handle, "signing-plan-apply");
    wait_state(cx, "global plan applied", |state| {
        !state.plan_loading && state.plan_notice.is_some()
    });
    let global_text = std::fs::read_to_string(&global_config).expect("global config written");
    assert!(global_text.contains("format = ssh"), "{global_text}");
    assert!(
        global_text.contains("bosk_global_id_ed25519.pub"),
        "{global_text}"
    );
    let local_after = std::fs::read_to_string(&local_cfg).unwrap();
    assert!(local_after.contains("bosk_repo_id_ed25519.pub"));
}

// ---------------------------------------------------------------------------
// GPUI：GPG / SSH 公钥上传 mock 流程（列表 / 上传 / 比对 / 删除）
// ---------------------------------------------------------------------------

type MockKeyList = Arc<Mutex<Vec<Value>>>;

fn uploaded_key_state_server() -> (MockServer, MockKeyList, MockKeyList) {
    let gpg_keys: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let ssh_keys: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let gpg_for_handler = Arc::clone(&gpg_keys);
    let ssh_for_handler = Arc::clone(&ssh_keys);
    let next_id = Arc::new(AtomicU64::new(1));
    let next_id_for_handler = Arc::clone(&next_id);
    let server = MockServer::start(move |req| match (req.method.as_str(), req.path()) {
        ("GET", "/user/gpg_keys") => {
            let list = gpg_for_handler.lock().unwrap().clone();
            MockResponse::json(200, Value::Array(list).to_string())
        }
        ("POST", "/user/gpg_keys") => {
            let body: Value = serde_json::from_slice(&req.body).expect("gpg json body");
            assert!(
                body["armored_public_key"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("BEGIN PGP PUBLIC KEY BLOCK")
            );
            assert_eq!(body["name"], "Bosk Gpg Tester <gpg-tester@example.com>");
            let id = next_id_for_handler.fetch_add(1, Ordering::SeqCst);
            let created = json!({
                "id": id,
                "key_id": "9DC6B398BC89DDC4",
                "fingerprint": "CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4",
                "name": "Bosk Gpg Tester <gpg-tester@example.com>",
                "emails": [{"email": "gpg-tester@example.com", "verified": true}],
                "raw_key": body["armored_public_key"],
                "created_at": "2027-01-04T00:00:00Z",
                "expires_at": null,
                "revoked": false,
                "can_sign": true
            });
            gpg_for_handler.lock().unwrap().push(created.clone());
            MockResponse::json(201, created.to_string())
        }
        ("DELETE", path) if path.starts_with("/user/gpg_keys/") => {
            let id: u64 = path
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .parse()
                .unwrap_or_default();
            gpg_for_handler
                .lock()
                .unwrap()
                .retain(|key| key["id"].as_u64() != Some(id));
            MockResponse::empty(204)
        }
        ("GET", "/user/ssh_signing_keys") => {
            let list = ssh_for_handler.lock().unwrap().clone();
            MockResponse::json(200, Value::Array(list).to_string())
        }
        ("POST", "/user/ssh_signing_keys") => {
            let body: Value = serde_json::from_slice(&req.body).expect("ssh json body");
            assert!(
                body["key"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("ssh-ed25519 ")
            );
            assert_eq!(body["title"], "id_ed25519.pub");
            let id = next_id_for_handler.fetch_add(1, Ordering::SeqCst);
            let created = json!({
                "id": id,
                "key": body["key"],
                "title": body["title"],
                "created_at": "2027-01-04T00:00:00Z",
                "expires_at": null
            });
            ssh_for_handler.lock().unwrap().push(created.clone());
            MockResponse::json(201, created.to_string())
        }
        ("DELETE", path) if path.starts_with("/user/ssh_signing_keys/") => {
            let id: u64 = path
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .parse()
                .unwrap_or_default();
            ssh_for_handler
                .lock()
                .unwrap()
                .retain(|key| key["id"].as_u64() != Some(id));
            MockResponse::empty(204)
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    (server, gpg_keys, ssh_keys)
}

fn assert_all_requests_authorized(server: &MockServer) {
    let requests = server.requests();
    assert!(!requests.is_empty());
    for request in &requests {
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {TOKEN}").as_str()),
            "{request:?}"
        );
        assert!(
            !request.target.contains(TOKEN),
            "token 不得出现在 URL：{}",
            request.target
        );
    }
}

#[gpui_kit::test]
fn preferences_github_gpg_and_ssh_key_upload_compare_and_delete_mock(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("prefs-github-upload");
    let state_dir = temp_dir("prefs-github-state");
    let (server, gpg_state, ssh_state) = uploaded_key_state_server();
    let ssh_key = mock_ssh_key(
        "/tmp/id_ed25519.pub",
        "AAAAC3NzaC1lZDI1NTE5AAAAIUploadKey",
        "SHA256:uploadKeyFp",
    );
    let overrides = SigningTestOverrides {
        git_config_global: Some(temp_dir("prefs-github-global").join("gitconfig")),
        gpg_keys: Some(vec![mock_gpg_key()]),
        gpg_public_key: Some(
            "-----BEGIN PGP PUBLIC KEY BLOCK-----\nMOCK\n-----END PGP PUBLIC KEY BLOCK-----"
                .to_string(),
        ),
        ssh_keys: Some(vec![ssh_key.clone()]),
        ssh_dir: Some(PathBuf::from("/tmp/bosk-mock-ssh")),
        ssh_keygen_program: Some("ssh-keygen".to_string()),
        github: Some(GitHubTestConnection {
            host: server.host(),
            token: github::SecretToken::new(TOKEN),
        }),
        ..SigningTestOverrides::default()
    };
    let (host, handle, cx) = setup_preferences(cx, &state_dir, &repo.path, overrides);
    cx.update(|_, cx| {
        ui_workbench::signing_ui::set_allowed_signer_email(cx, "gpg-tester@example.com");
    });

    // 扫描并选择 GPG key。
    reveal_item(&host, cx, "signing-gpg-keys");
    click(cx, handle, "signing-gpg-scan");
    wait_state(cx, "gpg keys discovered", |state| {
        !state.gpg_loading && state.gpg_keys.len() == 1
    });
    click(cx, handle, "signing-gpg-key-9DC6B398BC89DDC4");
    assert_eq!(
        store_value(cx, "signing.signing_key"),
        json!("CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4")
    );

    // 刷新 GitHub 已上传列表（初始为空）→ 状态「未上传」。
    reveal_item(&host, cx, "signing-github-upload");
    click(cx, handle, "signing-github-refresh");
    let snap = wait_state(cx, "github lists refreshed", |state| {
        state.github_loaded && !state.github_busy
    });
    assert!(snap.github_error.is_none(), "{:?}", snap.github_error);
    assert!(snap.github_gpg_keys.is_empty());
    let status = element_label(cx, handle, "signing-gpg-upload-status");
    assert!(status.contains("未上传"), "status UI: {status:?}");
    assert!(
        status.contains("CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4"),
        "{status:?}"
    );
    assert_all_requests_authorized(&server);

    // 上传 GPG 公钥 → POST /user/gpg_keys → 列表比对「已上传」。
    click(cx, handle, "signing-gpg-upload");
    let snap = wait_state(cx, "gpg key uploaded", |state| {
        !state.github_busy
            && state.github_gpg_keys.len() == 1
            && state
                .github_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("已上传 GPG 公钥"))
    });
    assert!(snap.github_error.is_none(), "{:?}", snap.github_error);
    assert!(!format!("{snap:?}").contains(TOKEN), "UI 状态不得含 token");
    let status = element_label(cx, handle, "signing-gpg-upload-status");
    assert!(status.contains("已上传"), "status UI: {status:?}");
    let notice = element_label(cx, handle, "signing-github-notice");
    assert!(notice.contains("已上传 GPG 公钥"), "{notice:?}");
    assert!(!notice.contains(TOKEN), "notice 不得含 token");
    let gpg_row = element_label(cx, handle, "signing-github-gpg-1");
    assert!(gpg_row.contains("当前 key"), "{gpg_row:?}");
    assert!(!gpg_row.contains(TOKEN));
    let post = server
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path() == "/user/gpg_keys")
        .expect("POST /user/gpg_keys");
    let body: Value = serde_json::from_slice(&post.body).unwrap();
    assert!(
        body["armored_public_key"]
            .as_str()
            .unwrap()
            .contains("BEGIN PGP PUBLIC KEY BLOCK")
    );
    assert_eq!(body["name"], "Bosk Gpg Tester <gpg-tester@example.com>");
    assert_all_requests_authorized(&server);

    // 两阶段删除：第一次点击只进入确认态，不发 DELETE；确认后才删除。
    let requests_before = server.request_count();
    click(cx, handle, "signing-github-delete-gpg-1");
    let snap = wait_state(cx, "delete confirmation requested", |state| {
        state.confirm_delete.is_some()
    });
    assert_eq!(snap.confirm_delete.as_ref().unwrap().id, 1);
    assert_eq!(
        server.request_count(),
        requests_before,
        "确认前不得发 DELETE"
    );
    assert!(gpg_state.lock().unwrap().len() == 1);
    click(cx, handle, "signing-github-confirm-delete");
    let snap = wait_state(cx, "gpg key deleted", |state| {
        !state.github_busy
            && state.github_gpg_keys.is_empty()
            && state
                .github_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("已从 GitHub 删除"))
    });
    assert!(snap.confirm_delete.is_none());
    assert!(gpg_state.lock().unwrap().is_empty());
    assert!(
        server
            .requests()
            .iter()
            .any(|r| r.method == "DELETE" && r.path() == "/user/gpg_keys/1")
    );
    let status = element_label(cx, handle, "signing-gpg-upload-status");
    assert!(status.contains("未上传"), "删除后 status UI: {status:?}");

    // 扫描并选择 SSH 公钥 → 上传 SSH 公钥（mock POST /user/ssh_signing_keys）。
    reveal_item(&host, cx, "signing-ssh-keys");
    click(cx, handle, "signing-ssh-scan");
    wait_state(cx, "ssh keys discovered", |state| {
        !state.ssh_loading && state.ssh_keys.len() == 1
    });
    click(cx, handle, "signing-ssh-key-0");
    reveal_item(&host, cx, "signing-github-upload");
    let ssh_status = element_label(cx, handle, "signing-ssh-upload-status");
    assert!(ssh_status.contains("未上传"), "{ssh_status:?}");
    assert!(ssh_status.contains("SHA256:uploadKeyFp"), "{ssh_status:?}");
    click(cx, handle, "signing-ssh-upload");
    let snap = wait_state(cx, "ssh key uploaded", |state| {
        !state.github_busy && state.github_ssh_keys.len() == 1
    });
    assert!(snap.github_error.is_none(), "{:?}", snap.github_error);
    let ssh_status = element_label(cx, handle, "signing-ssh-upload-status");
    assert!(ssh_status.contains("已上传"), "{ssh_status:?}");
    assert_eq!(
        ssh_state.lock().unwrap().len(),
        1,
        "mock server holds uploaded SSH key"
    );
    let post = server
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path() == "/user/ssh_signing_keys")
        .expect("POST /user/ssh_signing_keys");
    let body: Value = serde_json::from_slice(&post.body).unwrap();
    assert_eq!(
        body["key"],
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIUploadKey Mock <mock@example.com>"
    );
    assert_eq!(body["title"], "id_ed25519.pub");
    assert_all_requests_authorized(&server);
}

#[gpui_kit::test]
fn preferences_github_not_connected_shows_actionable_prompt(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("prefs-not-connected");
    let state_dir = temp_dir("prefs-not-connected-state");
    let overrides = SigningTestOverrides {
        git_config_global: Some(temp_dir("prefs-nc-global").join("gitconfig")),
        github_token_store: Some(Arc::new(github::MemoryTokenStore::new())),
        ..SigningTestOverrides::default()
    };
    let (host, handle, cx) = setup_preferences(cx, &state_dir, &repo.path, overrides);
    reveal_item(&host, cx, "signing-github-upload");
    click(cx, handle, "signing-github-refresh");
    let snap = wait_state(cx, "not connected error", |state| {
        state.github_error.is_some() && !state.github_busy
    });
    let error = snap.github_error.expect("error");
    assert!(error.contains("未连接 GitHub 账号"), "{error}");
    assert!(error.contains("OS keychain"), "{error}");
    let ui_error = element_label(cx, handle, "signing-github-error");
    assert!(ui_error.contains("未连接 GitHub 账号"), "{ui_error:?}");
}

#[gpui_kit::test]
fn preferences_ssh_allowed_signers_upsert_and_remove_via_ui(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("prefs-allowed-signers");
    let state_dir = temp_dir("prefs-allowed-state");
    let allowed_path = repo.path.join(".git").join("allowed_signers");
    let key = mock_ssh_key(
        "/tmp/id_ed25519.pub",
        "AAAAC3NzaC1lZDI1NTE5AAAAIAllowedKey",
        "SHA256:allowedKeyFp",
    );
    let overrides = SigningTestOverrides {
        git_config_global: Some(temp_dir("prefs-allowed-global").join("gitconfig")),
        ssh_keys: Some(vec![key.clone()]),
        ssh_dir: Some(PathBuf::from("/tmp/bosk-mock-ssh")),
        ssh_keygen_program: Some("ssh-keygen".to_string()),
        ..SigningTestOverrides::default()
    };
    let (host, handle, cx) = setup_preferences(cx, &state_dir, &repo.path, overrides);
    cx.update(|_, cx| {
        let store = &mut cx.global_mut::<SettingsGlobal>().store;
        store
            .set_user("signing.signing_key", json!(key.path.display().to_string()))
            .unwrap();
        store
            .set_user(
                "signing.allowed_signers_file",
                json!(allowed_path.display().to_string()),
            )
            .unwrap();
        ui_workbench::signing_ui::set_allowed_signer_email(cx, "signing-ui@example.com");
    });
    reveal_item(&host, cx, "signing-ssh-keys");
    click(cx, handle, "signing-ssh-scan");
    wait_state(cx, "ssh keys discovered", |state| {
        !state.ssh_loading && state.ssh_keys.len() == 1
    });
    reveal_item(&host, cx, "signing-allowed-signers");
    let preview = element_label(cx, handle, "signing-allowed-preview");
    assert!(
        preview.contains("signing-ui@example.com")
            && preview.contains("namespaces=\"git\"")
            && preview.contains("AAAAC3NzaC1lZDI1NTE5AAAAIAllowedKey"),
        "allowed_signers preview UI: {preview:?}"
    );
    click(cx, handle, "signing-allowed-upsert");
    let snap = wait_state(cx, "allowed_signers upsert done", |state| {
        state.allowed_status.is_some() && state.allowed_error.is_none()
    });
    assert!(snap.allowed_status.as_deref().unwrap().contains("共 1 条"));
    let content = std::fs::read_to_string(&allowed_path).expect("allowed_signers written");
    assert_eq!(
        content,
        "signing-ui@example.com namespaces=\"git\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAllowedKey\n"
    );
    // 幂等再次点击：文件内容不变，状态提示未改动。
    click(cx, handle, "signing-allowed-upsert");
    let snap = wait_state(cx, "allowed_signers second upsert", |state| {
        state
            .allowed_status
            .as_deref()
            .is_some_and(|status| status.contains("未改动"))
    });
    assert!(snap.allowed_status.as_deref().unwrap().contains("未改动"));
    assert_eq!(std::fs::read_to_string(&allowed_path).unwrap(), content);
    // 移除条目。
    click(cx, handle, "signing-allowed-remove");
    let snap = wait_state(cx, "allowed_signers removed", |state| {
        state
            .allowed_status
            .as_deref()
            .is_some_and(|status| status.contains("已从"))
    });
    assert!(snap.allowed_error.is_none(), "{:?}", snap.allowed_error);
    assert_eq!(std::fs::read_to_string(&allowed_path).unwrap(), "");
}
