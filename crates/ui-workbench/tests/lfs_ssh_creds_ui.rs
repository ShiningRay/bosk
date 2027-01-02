//! issue #126 集成与 GPUI 测试：LFS 提示 / SSH key + agent / GPG 检查 / 多账号凭据。
//!
//! - 真实临时 git 仓库（真实 `git init` / `commit`、`.gitattributes filter=lfs`、真实 LFS 指针文本），
//!   git-lfs 缺失用 git 包装脚本 + `LfsOptions` PATH 隔离注入模拟（绝不运行 `git lfs install`）。
//! - 真实 `~/.ssh` 目录 fixture：真实 `ssh-keygen` 生成 ed25519 密钥对、真实 `ssh-keygen -lf` 指纹；
//!   agent 用注入的 fake `ssh-add` 脚本（允许 fake agent），不触碰用户真实 agent / ssh config。
//! - GPG 检查用真实子进程跑脚本 shim（确定性版本）+ 真实 `gpg`（本机探测到时）+ 缺失路径。
//! - 多账号用 `MemoryTokenStore` / SpyTokenStore 包装注入（不触碰真实 OS keychain），
//!   索引落真实 `github-accounts.json`；在线「检查连接」打本地 `MockServer`（`127.0.0.1`）。
//! - GPUI `TestAppContext` 真实渲染 Preferences / Workbench，真实鼠标点击按钮、聚焦输入框
//!   键入文本；逐元素可访问性快照（label / value / description / placeholder）断言无 token 明文。

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::{MockResponse, MockServer};
use github::{
    GITHUB_KEYCHAIN_SERVICE, MemoryTokenStore, SecretToken, StoreError, TokenStore,
    multi_account_keychain_account,
};
use gpui_kit::component::input::InputState;
use gpui_kit::component::setting::{SelectIndex, Settings, SettingsState};
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, Entity, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, TestAppContext, VisualTestContext, div, px, size,
};
use lfs::LfsOptions;
use serde_json::{Value, json};
use signing::{SshAgentState, ssh_key_fingerprint};
use ui_workbench::preferences::{
    ACCOUNTS_PREFERENCES_PAGE_INDEX, COMMIT_SIGNING_PREFERENCES_PAGE_INDEX,
    REPOSITORY_PREFERENCES_PAGE_INDEX,
};
use ui_workbench::settings_keys;
use ui_workbench::{
    AccountConnectionStatus, AccountCredentialsTestOverrides, AccountCredentialsUi, LayoutStore,
    SETTINGS_FILE_NAME, SettingsGlobal, SettingsStore, SshManagerTestOverrides, WorkbenchView,
    account_check_button_id, account_connection_status_dom_id, account_remove_button_id,
    account_row_dom_id, account_token_status_dom_id, configure_lfs_test_overrides,
    configure_ssh_manager_test_overrides, lfs_summary_for_repo, multi_account_input_entity,
    multi_account_snapshot, preferences_pages, register_workbench_panels, ssh_manager_snapshot,
    tab_action_bindings,
};
use ui_workbench::{INPUT_FIELD_HOST, INPUT_FIELD_LOGIN, INPUT_FIELD_TOKEN};

const SECRET_ONE: &str = "ghp_ui_secret_ONE_7f3a91c4d6e84b2a9c00112233445566";
const SECRET_TWO: &str = "ghp_ui_secret_TWO_8b4c02d5e7f95a3c8d11223344556677";
const SECRET_THREE: &str = "github_pat_11_UI_SECRET_THREE_99aa88bb77cc66dd55ee";
const SECRET_BAD: &str = "ghp_ui_secret_BAD_0000ffff1111aaaa2222bbbb3333";

// ---------------------------------------------------------------------------
// 基础夹具与 GPUI 辅助
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-126-it-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn join(&self, child: &str) -> PathBuf {
        self.path.join(child)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct TestRepo {
    path: PathBuf,
    _root: TempDir,
    global_config: PathBuf,
}

impl TestRepo {
    fn new(tag: &str) -> Self {
        let root = TempDir::new(tag);
        let path = root.join("repo");
        let global_config = root.join("isolated.gitconfig");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(&global_config, b"").unwrap();
        let repo = Self {
            path,
            _root: root,
            global_config,
        };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.email", "lfs-it@bosk.local"]);
        repo.git(&["config", "user.name", "Bosk LFS IT"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        repo.git(&["config", "tag.gpgsign", "false"]);
        // 本机/CI runner 的全局 .gitconfig 通常启用了 git-lfs filter-process；局部显式置空
        // clean/smudge/process，保证后续 Workbench `git status` 不会意外拉起真实 git-lfs
        // 进程改写 `.git/config`（LFS 使用判定只依赖 .gitattributes 与指针文件文本扫描）。
        repo.git(&["config", "filter.lfs.clean", ""]);
        repo.git(&["config", "filter.lfs.smudge", ""]);
        repo.git(&["config", "filter.lfs.process", ""]);
        repo
    }

    fn git(&self, args: &[&str]) {
        run_git_in(&self.path, &self.global_config, args);
    }

    fn commit_all(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--no-gpg-sign", "-m", message]);
    }

    fn config_bytes(&self) -> Vec<u8> {
        std::fs::read(self.path.join(".git/config")).unwrap()
    }

    fn head(&self) -> String {
        let out = Command::new(common::real_git_program())
            .args(["rev-parse", "HEAD"])
            .current_dir(&self.path)
            .output()
            .expect("git rev-parse");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
}

fn run_git_in(cwd: &Path, global_config: &Path, args: &[&str]) {
    let out = Command::new(common::real_git_program())
        .args(["-c", "filter.lfs.clean=", "-c", "filter.lfs.smudge="])
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", global_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn real git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn make_lfs_repo(tag: &str) -> TestRepo {
    let repo = TestRepo::new(tag);
    std::fs::write(
        repo.path.join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\nassets/*.psd filter=lfs -text\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo.path.join("assets")).unwrap();
    std::fs::write(
        repo.path.join("assets/model.bin"),
        format!(
            "{}\noid sha256:{}\nsize 5242880\n",
            lfs::LFS_POINTER_HEADER,
            "1".repeat(64)
        ),
    )
    .unwrap();
    std::fs::write(
        repo.path.join("assets/scene.psd"),
        format!(
            "{}\noid sha256:{}\nsize 8192\n",
            lfs::LFS_POINTER_HEADER,
            "2".repeat(64)
        ),
    )
    .unwrap();
    std::fs::write(repo.path.join("README.md"), "lfs fixture\n").unwrap();
    repo.commit_all("add lfs attributes and pointer files");
    repo
}

fn make_plain_repo(tag: &str) -> TestRepo {
    let repo = TestRepo::new(tag);
    std::fs::write(repo.path.join("README.md"), format!("plain repo {tag}\n")).unwrap();
    repo.commit_all("plain initial commit");
    repo
}

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
    });
}

fn init_workbench_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        register_workbench_panels(cx);
        cx.bind_keys(tab_action_bindings());
    });
}

struct PreferencesHost {
    state: Entity<SettingsState>,
    pages: Vec<gpui_kit::component::setting::SettingPage>,
}

impl PreferencesHost {
    fn new(
        page_ix: usize,
        window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Self {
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
        Self {
            state,
            pages: preferences_pages(),
        }
    }
}

impl Render for PreferencesHost {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        _cx: &mut gpui_kit::Context<Self>,
    ) -> impl IntoElement {
        div().size_full().child(
            Settings::new("prefs-126-test")
                .searchable(false)
                .pages(self.pages.clone())
                .state(&self.state),
        )
    }
}

fn open_preferences_window(
    cx: &mut TestAppContext,
    state_dir: &Path,
    repo: Option<&Path>,
    page_ix: usize,
) -> (Entity<PreferencesHost>, AnyWindowHandle, VisualTestContext) {
    let base = cx.clone();
    let state_dir = state_dir.to_path_buf();
    let repo = repo.map(Path::to_path_buf);
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::open(&state_dir, repo).expect("open SettingsStore"),
        });
    });
    let mut handle = None;
    let (host, _) = cx.add_window_view(|window, cx| {
        window.resize(size(px(1280.0), px(960.0)));
        handle = Some(window.window_handle());
        PreferencesHost::new(page_ix, window, cx)
    });
    let handle = handle.expect("window handle");
    let mut vcx = VisualTestContext::from_window(handle, &base);
    vcx.update(|window, _cx| {
        window.resize(size(px(1280.0), px(960.0)));
    });
    render_frame(&mut vcx, handle);
    (host, handle, vcx)
}

fn render_frame(cx: &mut VisualTestContext, handle: AnyWindowHandle) {
    cx.update_window(handle, |_view, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .expect("render frame");
}

fn click(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, cx| {
        window.click(ElementId::Name(SharedString::from(id.to_string())), cx);
    })
    .unwrap_or_else(|_| panic!("click {id}"));
}

fn element_info(
    cx: &mut VisualTestContext,
    handle: AnyWindowHandle,
    id: &str,
) -> Option<(bool, String)> {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        window
            .try_find(ElementId::Name(SharedString::from(id.to_string())))
            .map(|s| (s.visible(), s.label().unwrap_or_default().to_string()))
    })
    .ok()
    .flatten()
}

fn element_label(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) -> String {
    element_info(cx, handle, id)
        .unwrap_or_else(|| panic!("element {id} not found in window"))
        .1
}

fn all_labels(cx: &mut VisualTestContext, handle: AnyWindowHandle) -> Vec<String> {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        window
            .elements()
            .into_iter()
            .filter_map(|e| e.label().map(str::to_string))
            .collect()
    })
    .unwrap_or_default()
}

fn assert_no_token_in_window(
    cx: &mut VisualTestContext,
    handle: AnyWindowHandle,
    secrets: &[&str],
) {
    render_frame(cx, handle);
    let leaks: Vec<String> = cx
        .update_window(handle, |_view, window, _cx| {
            let mut found = Vec::new();
            for element in window.elements() {
                let fields = [
                    ("label", element.label()),
                    ("value", element.value()),
                    ("description", element.description()),
                    ("placeholder", element.placeholder()),
                ];
                for (kind, text) in fields.into_iter().filter_map(|(k, t)| t.map(|s| (k, s))) {
                    for secret in secrets {
                        if !secret.is_empty() && text.contains(secret) {
                            found.push(format!("{kind} contains {secret}: {text}"));
                        }
                    }
                }
            }
            found
        })
        .unwrap_or_default();
    assert!(leaks.is_empty(), "界面泄露 token 明文：{leaks:?}");
}

fn type_into_input(
    cx: &mut VisualTestContext,
    handle: AnyWindowHandle,
    input: &Entity<InputState>,
    text: &str,
) {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, cx| {
        input.update(cx, |state, cx| {
            state.set_value(SharedString::default(), window, cx);
            state.focus(window, cx);
        });
    })
    .expect("focus input");
    cx.update_window(handle, |_view, window, cx| {
        window.input(text, cx);
    })
    .expect("input text");
    render_frame(cx, handle);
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

fn wait_until(vcx: &mut VisualTestContext, what: &str, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    loop {
        vcx.run_until_parked();
        if pred() {
            vcx.run_until_parked();
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "等待超时：{what}（>20s）"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// LFS：真实仓库 + git-lfs 缺失注入 → InstallHint 横幅 + 状态栏 + 多标签切换 + 不自动安装
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn lfs_missing_shows_install_hint_follows_active_tab_and_never_auto_installs(
    cx: &mut TestAppContext,
) {
    init_app(cx);
    init_workbench_app(cx);
    let repo_a = make_lfs_repo("lfs-a");
    let repo_b = make_plain_repo("lfs-plain-b");
    let repo_c = make_plain_repo("lfs-attr-c");
    // repo C 只有 .gitattributes filter=lfs 规则（无指针文件）也必须提示。
    std::fs::write(
        repo_c.path.join(".gitattributes"),
        "*.psd filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    repo_c.commit_all("add psd lfs rule only");
    // repo D 只有 LFS 指针文件（无 .gitattributes filter=lfs 规则）也必须提示。
    let repo_d = make_plain_repo("lfs-pointer-only-d");
    std::fs::write(
        repo_d.path.join("pointer-only.dat"),
        format!(
            "{}\noid sha256:{}\nsize 100\n",
            lfs::LFS_POINTER_HEADER,
            "3".repeat(64)
        ),
    )
    .unwrap();
    repo_d.commit_all("pointer only without attributes rule");

    let before_a = repo_a.config_bytes();
    let before_c = repo_c.config_bytes();
    let head_a = repo_a.head();

    let shims = TempDir::new("lfs-missing-shim");
    let empty_path_dir = shims.join("empty-path");
    std::fs::create_dir_all(&empty_path_dir).unwrap();
    // 1) PATH 隔离 + 不存在的 git 程序注入 → NotInstalled
    let isolated_options = LfsOptions::new()
        .with_git_program(shims.join("definitely-missing-git"))
        .with_env("PATH", &empty_path_dir);
    assert!(!lfs::lfs_available_with(&isolated_options));
    // 2) 主 UI 测试用「git 存在但 git lfs 缺失」包装脚本 + PATH 隔离 env。
    let git_no_lfs = common::write_git_without_lfs_shim(&shims.join("bin"));
    let lfs_options = LfsOptions::new()
        .with_git_program(&git_no_lfs)
        .with_env("PATH", &empty_path_dir);
    assert!(!lfs::lfs_available_with(&lfs_options));

    let state_root = TempDir::new("lfs-workbench-state");
    let state_dir = state_root.join("state");
    let layout_dir = state_root.join("layout");
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::open(&state_dir, Some(repo_a.path.clone())).unwrap(),
        });
        configure_lfs_test_overrides(cx, lfs_options);
    });

    let mut handle = None;
    let (view, _) = cx.add_window_view(|window, cx| {
        window.resize(size(px(1400.0), px(900.0)));
        handle = Some(window.window_handle());
        WorkbenchView::new(
            LayoutStore::new(&layout_dir),
            vec![
                repo_a.path.clone(),
                repo_b.path.clone(),
                repo_c.path.clone(),
            ],
            None,
            window,
            cx,
        )
    });
    let handle = handle.unwrap();
    let app = cx.clone();
    let mut vcx = VisualTestContext::from_window(handle, &app);
    vcx.update(|window, _| window.resize(size(px(1400.0), px(900.0))));
    vcx.run_until_parked();

    let hint = lfs::install_hint().to_string();
    // 初始活动仓库 A：横幅 + 底部状态栏显示完整 InstallHint 文案。
    wait_until(&mut vcx, "repo A initial lfs scan", || {
        app.read(|cx| {
            lfs_summary_for_repo(cx, &repo_a.path).is_some_and(|s| !s.loading && s.seq >= 1)
        })
    });
    let summary_a = app
        .read(|cx| lfs_summary_for_repo(cx, &repo_a.path))
        .unwrap();
    assert!(summary_a.uses_lfs && !summary_a.lfs_installed);
    assert_eq!(summary_a.hint_text.as_deref(), Some(hint.as_str()));
    assert_eq!(summary_a.rule_count, 2);
    assert_eq!(summary_a.pointer_count, 2);

    let (visible, banner_label) = element_info(&mut vcx, handle, "workbench-lfs-banner")
        .expect("workbench LFS banner rendered");
    assert!(visible, "LFS 横幅必须在窗口内可见");
    assert_eq!(
        banner_label, hint,
        "横幅 aria 为完整 InstallHint Display 文案"
    );
    assert!(banner_label.contains("https://git-lfs.com"));
    assert!(banner_label.contains("git lfs install"));
    assert!(banner_label.contains("Bosk will not install it automatically"));
    assert_eq!(
        element_label(&mut vcx, handle, "workbench-lfs-hint-text"),
        hint
    );
    let (status_visible, status_aria) =
        element_info(&mut vcx, handle, "workbench-status-lfs").expect("status bar lfs chip");
    assert!(status_visible);
    assert_eq!(status_aria, hint);
    assert_eq!(
        element_label(&mut vcx, handle, "workbench-lfs-refresh"),
        "重新检测 LFS"
    );

    // 显式点击横幅刷新按钮 → 重新扫描且提示仍在。
    let seq_before = summary_a.seq;
    click(&mut vcx, handle, "workbench-lfs-refresh");
    wait_until(&mut vcx, "repo A manual lfs refresh", || {
        app.read(|cx| {
            lfs_summary_for_repo(cx, &repo_a.path).is_some_and(|s| !s.loading && s.seq > seq_before)
        })
    });
    assert!(element_info(&mut vcx, handle, "workbench-lfs-banner").is_some());

    // 切到非 LFS 仓库 B：横幅消失，状态栏更新，不再残留 A 的提示。
    vcx.simulate_keystrokes("ctrl-2");
    assert_eq!(app.read(|cx| view.read(cx).active_tab()), 1);
    assert_eq!(
        app.read(|cx| cx
            .global::<SettingsGlobal>()
            .store
            .repo_path()
            .map(Path::to_path_buf)),
        Some(repo_b.path.clone())
    );
    wait_until(&mut vcx, "repo B lfs scan", || {
        app.read(|cx| {
            lfs_summary_for_repo(cx, &repo_b.path).is_some_and(|s| !s.loading && s.seq >= 1)
        })
    });
    assert_eq!(
        element_info(&mut vcx, handle, "workbench-lfs-banner"),
        None,
        "非 LFS 仓库不得显示 LFS InstallHint 横幅"
    );
    let status_b = element_label(&mut vcx, handle, "workbench-status-lfs");
    assert!(status_b.contains("LFS：仓库未使用"), "{status_b}");
    assert!(!status_b.contains("git-lfs.com"), "{status_b}");

    // 切到只有 .gitattributes 规则的仓库 C → 重新出现提示。
    vcx.simulate_keystrokes("ctrl-3");
    assert_eq!(app.read(|cx| view.read(cx).active_tab()), 2);
    wait_until(&mut vcx, "repo C lfs scan", || {
        app.read(|cx| {
            lfs_summary_for_repo(cx, &repo_c.path).is_some_and(|s| !s.loading && s.seq >= 1)
        })
    });
    let summary_c = app
        .read(|cx| lfs_summary_for_repo(cx, &repo_c.path))
        .unwrap();
    assert_eq!(summary_c.rule_count, 1);
    assert_eq!(summary_c.pointer_count, 0);
    assert!(summary_c.uses_lfs);
    assert_eq!(
        element_info(&mut vcx, handle, "workbench-lfs-banner").map(|(_, l)| l),
        Some(hint.clone())
    );

    // 切回 A：缓存立即给出 A 的提示，同时后台按活动仓库再次刷新。
    let seq_a_before_return = app
        .read(|cx| lfs_summary_for_repo(cx, &repo_a.path))
        .unwrap()
        .seq;
    vcx.simulate_keystrokes("ctrl-1");
    assert_eq!(app.read(|cx| view.read(cx).active_tab()), 0);
    assert_eq!(
        element_label(&mut vcx, handle, "workbench-lfs-banner"),
        hint,
        "切回 A 立即恢复 A 的提示"
    );
    wait_until(&mut vcx, "repo A refresh on tab activation", || {
        app.read(|cx| {
            lfs_summary_for_repo(cx, &repo_a.path)
                .is_some_and(|s| !s.loading && s.seq > seq_a_before_return)
        })
    });

    // 动态打开仅含指针文件的新标签 D → 活动仓库切到 D，提示更新为 D。
    let seq_d_before = app.read(|cx| lfs_summary_for_repo(cx, &repo_d.path).map_or(0, |s| s.seq));
    vcx.update_window(handle, |_view, window, cx| {
        view.update(cx, |view, cx| {
            let ix = view.open_repo_tab(repo_d.path.clone(), window, cx);
            assert_eq!(ix, 3);
        });
    })
    .unwrap();
    assert_eq!(app.read(|cx| view.read(cx).active_tab()), 3);
    wait_until(&mut vcx, "repo D pointer-only scan", || {
        app.read(|cx| {
            lfs_summary_for_repo(cx, &repo_d.path)
                .is_some_and(|s| !s.loading && s.seq > seq_d_before)
        })
    });
    let summary_d = app
        .read(|cx| lfs_summary_for_repo(cx, &repo_d.path))
        .unwrap();
    assert_eq!(summary_d.rule_count, 0);
    assert_eq!(summary_d.pointer_count, 1);
    assert_eq!(summary_d.hint_text.as_deref(), Some(hint.as_str()));
    assert_eq!(
        element_label(&mut vcx, handle, "workbench-lfs-banner"),
        hint
    );

    // 显式断言：没有自动安装 git lfs（git config 未变、无 git-lfs 安装过滤器、无 pre-push 钩子、HEAD 未变）。
    assert_eq!(
        repo_a.config_bytes(),
        before_a,
        "repo A .git/config 未被改动"
    );
    assert_eq!(
        repo_c.config_bytes(),
        before_c,
        "repo C .git/config 未被改动"
    );
    assert!(!repo_a.path.join(".git/hooks/pre-push").exists());
    assert_eq!(repo_a.head(), head_a.trim());

    // 不关 Workbench，再开一个 Preferences → Repository 窗口，验证其 LFS 详情随活动标签更新。
    let prefs_state_outer = TempDir::new("lfs-live-prefs-state");
    let (live_host, live_handle, mut live_vcx) = open_preferences_window(
        cx,
        &prefs_state_outer.join("state"),
        Some(&repo_d.path),
        REPOSITORY_PREFERENCES_PAGE_INDEX,
    );
    app.update(|cx| {
        cx.global_mut::<SettingsGlobal>()
            .store
            .set_repo_path(Some(repo_d.path.clone()))
            .unwrap();
    });
    reveal_item(&live_host, &mut live_vcx, "repository-lfs-item");
    render_frame(&mut live_vcx, live_handle);
    assert!(
        element_label(&mut live_vcx, live_handle, "prefs-lfs-summary")
            .contains(&repo_d.path.display().to_string())
    );
    assert!(element_info(&mut live_vcx, live_handle, "prefs-lfs-hint").is_some());

    // 通过 Workbench 切标签到非 LFS 的 B（同步 SettingsGlobal.repo_path）→ prefs 详情切到 B 且无 hint。
    vcx.simulate_keystrokes("ctrl-2");
    assert_eq!(app.read(|cx| view.read(cx).active_tab()), 1);
    assert_eq!(
        app.read(|cx| cx
            .global::<SettingsGlobal>()
            .store
            .repo_path()
            .map(Path::to_path_buf)),
        Some(repo_b.path.clone())
    );
    render_frame(&mut live_vcx, live_handle);
    let live_summary_b = element_label(&mut live_vcx, live_handle, "prefs-lfs-summary");
    assert!(live_summary_b.contains(&repo_b.path.display().to_string()));
    assert_eq!(
        element_info(&mut live_vcx, live_handle, "prefs-lfs-hint"),
        None
    );

    // 再切回 LFS 仓库 A → prefs 详情重新显示 A 的 hint。
    vcx.simulate_keystrokes("ctrl-1");
    assert_eq!(app.read(|cx| view.read(cx).active_tab()), 0);
    render_frame(&mut live_vcx, live_handle);
    assert!(
        element_label(&mut live_vcx, live_handle, "prefs-lfs-summary")
            .contains(&repo_a.path.display().to_string())
    );
    assert_eq!(
        element_label(&mut live_vcx, live_handle, "prefs-lfs-hint"),
        hint
    );
    live_vcx.update(|window, _| window.remove_window());
    drop(live_vcx);

    // 关闭 Workbench，重新打开干净 Preferences → Repository 的 LFS 详情项验证刷新按钮。
    vcx.update(|window, _| window.remove_window());
    drop(vcx);
    let prefs_state = TempDir::new("lfs-prefs-state");
    let prefs_state_dir = prefs_state.join("state");
    let (prefs_host, prefs_handle, mut prefs_vcx) = open_preferences_window(
        cx,
        &prefs_state_dir,
        Some(&repo_a.path),
        REPOSITORY_PREFERENCES_PAGE_INDEX,
    );
    reveal_item(&prefs_host, &mut prefs_vcx, "repository-lfs-item");
    wait_until(&mut prefs_vcx, "prefs LFS repo A cached summary", || {
        app.read(|cx| {
            lfs_summary_for_repo(cx, &repo_a.path).is_some_and(|s| !s.loading && s.seq >= 1)
        })
    });
    render_frame(&mut prefs_vcx, prefs_handle);
    let prefs_hint = element_info(&mut prefs_vcx, prefs_handle, "prefs-lfs-hint")
        .expect("prefs repository lfs hint visible");
    assert!(prefs_hint.0, "prefs-lfs-hint 应可见");
    assert_eq!(prefs_hint.1, hint);
    let summary_label = element_label(&mut prefs_vcx, prefs_handle, "prefs-lfs-summary");
    assert!(summary_label.contains("未安装"), "{summary_label}");
    assert!(summary_label.contains(&repo_a.path.display().to_string()));
    let prefs_seq_before = app
        .read(|cx| lfs_summary_for_repo(cx, &repo_a.path))
        .unwrap()
        .seq;
    click(&mut prefs_vcx, prefs_handle, "prefs-lfs-refresh");
    wait_until(&mut prefs_vcx, "prefs LFS refresh click", || {
        app.read(|cx| {
            lfs_summary_for_repo(cx, &repo_a.path)
                .is_some_and(|s| !s.loading && s.seq > prefs_seq_before)
        })
    });
    prefs_vcx.update(|window, _| window.remove_window());
}

#[gpui_kit::test]
fn lfs_installed_shows_tracked_details_version_and_no_install_hint(cx: &mut TestAppContext) {
    init_app(cx);
    init_workbench_app(cx);
    let repo = TestRepo::new("lfs-installed");
    std::fs::write(
        repo.path.join(".gitattributes"),
        "*.dat filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    std::fs::write(
        repo.path.join("tracked.dat"),
        format!(
            "{}\noid sha256:{}\nsize 12\n",
            lfs::LFS_POINTER_HEADER,
            "4".repeat(64)
        ),
    )
    .unwrap();
    repo.commit_all("lfs installed fixture");

    let shims = TempDir::new("lfs-installed-shim");
    let git_with_lfs = common::write_git_with_fake_lfs_shim(
        &shims.join("bin"),
        "git-lfs/3.7.1 (GitHub; test amd64; go 1.25)",
        &["2cf24dba5f * tracked.dat"],
    );
    let options = LfsOptions::new().with_git_program(&git_with_lfs);
    // 先验证 lfs crate 本身在注入下判定为已安装并列出 tracked 文件。
    let direct = lfs::repo_lfs_usage_with(&repo.path, &options).unwrap();
    assert!(direct.lfs_installed);
    assert_eq!(direct.tracked_files.as_ref().map(Vec::len), Some(1));
    assert!(direct.install_hint.is_none());

    let root = TempDir::new("lfs-installed-state");
    let state_dir = root.join("state");
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::open(&state_dir, Some(repo.path.clone())).unwrap(),
        });
        configure_lfs_test_overrides(cx, options);
    });
    let mut handle = None;
    let (view, _) = cx.add_window_view(|window, cx| {
        window.resize(size(px(1300.0), px(900.0)));
        handle = Some(window.window_handle());
        WorkbenchView::new(
            LayoutStore::new(root.join("layout")),
            vec![repo.path.clone()],
            None,
            window,
            cx,
        )
    });
    let _ = view;
    let handle = handle.unwrap();
    let app = cx.clone();
    let mut vcx = VisualTestContext::from_window(handle, &app);
    wait_until(&mut vcx, "installed lfs scan", || {
        app.read(|cx| {
            lfs_summary_for_repo(cx, &repo.path).is_some_and(|s| !s.loading && s.seq >= 1)
        })
    });
    let summary = app.read(|cx| lfs_summary_for_repo(cx, &repo.path)).unwrap();
    assert!(summary.lfs_installed);
    assert_eq!(summary.version.as_deref(), Some("3.7.1"));
    assert_eq!(summary.tracked_count, Some(1));
    assert!(summary.hint_text.is_none());
    assert_eq!(
        element_info(&mut vcx, handle, "workbench-lfs-banner"),
        None,
        "git lfs 已安装时不显示未安装 InstallHint 横幅"
    );
    let status_label = element_label(&mut vcx, handle, "workbench-status-lfs");
    assert!(status_label.contains("LFS 已安装"), "{status_label}");
    assert!(status_label.contains("1 个文件"), "{status_label}");

    vcx.update(|window, _| window.remove_window());
    drop(vcx);
    let prefs_root = TempDir::new("lfs-installed-prefs");
    let (prefs_host, prefs_handle, mut prefs_vcx) = open_preferences_window(
        cx,
        &prefs_root.join("state"),
        Some(&repo.path),
        REPOSITORY_PREFERENCES_PAGE_INDEX,
    );
    reveal_item(&prefs_host, &mut prefs_vcx, "repository-lfs-item");
    let summary_text = element_label(&mut prefs_vcx, prefs_handle, "prefs-lfs-summary");
    assert!(summary_text.contains("已安装") && summary_text.contains("3.7.1"));
    let labels = all_labels(&mut prefs_vcx, prefs_handle);
    assert!(
        labels
            .iter()
            .any(|l| l.contains("LFS 跟踪文件") && l.contains("tracked.dat")),
        "详情里应展示 LFS 文件标记行：{labels:?}"
    );
    prefs_vcx.update(|window, _| window.remove_window());
}

// ---------------------------------------------------------------------------
// SSH key / agent / GPG：真实 .ssh 目录 + 真实 ssh-keygen 指纹 + fake agent + GPG 检查
// ---------------------------------------------------------------------------

fn ssh_keygen_program() -> PathBuf {
    signing::detect_ssh_keygen_program().unwrap_or_else(|| PathBuf::from("ssh-keygen"))
}

fn generate_ssh_keypair(home: &Path, stem: &str, comment: &str) -> (PathBuf, String) {
    let ssh_dir = home.join(".ssh");
    std::fs::create_dir_all(&ssh_dir).unwrap();
    let private_path = ssh_dir.join(stem);
    let keygen = ssh_keygen_program();
    let out = Command::new(&keygen)
        .args(["-q", "-t", "ed25519", "-N", "", "-C", comment])
        .arg("-f")
        .arg(&private_path)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::null())
        .output()
        .expect("spawn real ssh-keygen");
    assert!(
        out.status.success(),
        "ssh-keygen for {stem} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pub_path = ssh_dir.join(format!("{stem}.pub"));
    assert!(pub_path.is_file(), "真实 .pub 文件已生成");
    let fingerprint = ssh_key_fingerprint(&pub_path, &keygen.to_string_lossy())
        .expect("ssh-keygen -lf real fingerprint");
    (pub_path, fingerprint)
}

fn isolated_git_config_global(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let file = dir.join("global.gitconfig");
    std::fs::write(&file, b"").unwrap();
    file
}

fn git_global_config_set(config: &Path, key: &str, value: &str) {
    let out = Command::new(common::real_git_program())
        .args(["config", "--global", key, value])
        .env("GIT_CONFIG_GLOBAL", config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git config --global");
    assert!(out.status.success(), "git config {key} failed");
}

fn set_isolated_signing_overrides(cx: &mut TestAppContext, global_config: &Path) {
    cx.update(|cx| {
        cx.set_global(ui_workbench::SigningTestOverrides {
            git_config_global: Some(global_config.to_path_buf()),
            gpg_keys: Some(Vec::new()),
            ssh_keys: Some(Vec::new()),
            ..ui_workbench::SigningTestOverrides::default()
        });
    });
}

#[gpui_kit::test]
fn ssh_keys_agent_in_agent_gpg_available_and_explicit_refresh(cx: &mut TestAppContext) {
    init_app(cx);
    let root = TempDir::new("ssh-agent-loaded");
    let home = root.join("fake-home");
    let (pub1, fp1) = generate_ssh_keypair(&home, "id_ed25519", "alice-personal@example.com");
    let (pub2, fp2) = generate_ssh_keypair(&home, "work_ed25519", "work-team@example.com");
    assert_ne!(fp1, fp2);
    let ssh_config = home.join(".ssh/config");
    let ssh_config_sentinel =
        "# sentinel: Bosk must never edit ~/.ssh/config\nHost sentinel\n  HostName 127.0.0.1\n";
    std::fs::write(&ssh_config, ssh_config_sentinel).unwrap();

    // fake ssh-add：第一个 key 用真实指纹（注释故意与 .pub 不同以验证按指纹匹配），外加一个 agent-only 身份。
    let agent_sock = home.join("fixture-agent.sock");
    let ssh_add = common::write_fake_ssh_add(
        &root.join("agent-bin"),
        "ssh-add-fixture",
        &[
            format!("256 {fp1} different-agent-comment@example.com (ED25519)"),
            "256 SHA256:AgentOnlyFixtureFingerprint111111111111111 agent-only@example.com (ED25519)"
                .to_string(),
        ],
        &[],
        0,
    );
    let fake_gpg = common::write_fake_gpg_version(
        &root.join("gpg-bin"),
        "gpg-shim",
        "gpg (GnuPG) 2.4.9\nlibgcrypt 1.10.3\n",
    );
    let global_config = isolated_git_config_global(&root.join("gitconfig"));
    git_global_config_set(&global_config, "gpg.program", "/opt/fixture/gpg-custom");

    let overrides = SshManagerTestOverrides {
        home_dir: Some(home.clone()),
        ssh_keygen_program: Some(ssh_keygen_program()),
        ssh_add_program: Some(ssh_add.clone()),
        auth_sock: Some(agent_sock.clone()),
        gpg_program: Some(fake_gpg.to_string_lossy().into_owned()),
        git_config_global: Some(global_config.clone()),
        ssh_dir: None,
    };
    assert_eq!(
        ui_workbench::effective_ssh_dir(Some(&overrides)),
        Some(home.join(".ssh")),
        "HOME 注入应解析到 <HOME>/.ssh"
    );
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::open(root.join("state"), None).unwrap(),
        });
        configure_ssh_manager_test_overrides(cx, overrides);
    });
    set_isolated_signing_overrides(cx, &global_config);

    let (prefs_host, handle, mut vcx) = open_preferences_window(
        cx,
        &root.join("state"),
        None,
        COMMIT_SIGNING_PREFERENCES_PAGE_INDEX,
    );
    reveal_item(&prefs_host, &mut vcx, "ssh-agent-manager-item");
    let app = cx.clone();
    wait_until(&mut vcx, "ssh manager initial load", || {
        app.read(|cx| {
            let s = ssh_manager_snapshot(cx);
            s.loaded && !s.loading && s.refresh_seq >= 1
        })
    });

    let snap = app.read(ssh_manager_snapshot);
    let listing = snap.listing.as_ref().expect("listing present");
    assert_eq!(listing.agent.state, SshAgentState::IdentitiesLoaded);
    assert_eq!(
        listing.agent.auth_sock.as_deref(),
        Some(agent_sock.as_path())
    );

    let idx1 = listing
        .keys
        .iter()
        .position(|k| k.path.as_ref() == Some(&pub1))
        .expect("id_ed25519 row");
    let idx2 = listing
        .keys
        .iter()
        .position(|k| k.path.as_ref() == Some(&pub2))
        .expect("work_ed25519 row");
    let idx_only = listing
        .keys
        .iter()
        .position(|k| k.path.is_none())
        .expect("agent-only row");
    assert!(
        listing.keys[idx1].in_agent,
        "真实指纹匹配的 key 应 in_agent=true"
    );
    assert!(!listing.keys[idx2].in_agent, "未加载 key 应 in_agent=false");
    assert!(listing.keys[idx_only].in_agent);

    let key1_aria = &listing.keys[idx1];
    assert_eq!(key1_aria.key_type, "ssh-ed25519");
    assert_eq!(key1_aria.fingerprint.as_deref(), Some(fp1.as_str()));
    assert_eq!(
        key1_aria.comment.as_deref(),
        Some("alice-personal@example.com")
    );
    assert_eq!(
        listing.keys[idx_only].comment.as_deref(),
        Some("agent-only@example.com")
    );

    // 结构化快照断言 + DOM 可见性/文本双重断言。
    let (v1, row1_text) =
        element_info(&mut vcx, handle, &format!("ssh-key-row-{idx1}")).expect("row 1 rendered");
    assert!(v1, "SSH key row 1 应可见");
    for needle in [
        "id_ed25519.pub",
        "ssh-ed25519",
        fp1.as_str(),
        "alice-personal@example.com",
        "in_agent: true",
    ] {
        assert!(
            row1_text.contains(needle),
            "row1 缺少 {needle}：{row1_text}"
        );
    }
    let row2_text = element_label(&mut vcx, handle, &format!("ssh-key-row-{idx2}"));
    assert!(row2_text.contains(&fp2) && row2_text.contains("in_agent: false"));
    let row_only_text = element_label(&mut vcx, handle, &format!("ssh-key-row-{idx_only}"));
    assert!(row_only_text.contains("agent-only") && row_only_text.contains("in_agent: true"));
    assert_eq!(
        element_label(&mut vcx, handle, &format!("ssh-key-in-agent-{idx1}")),
        "in_agent: true（已加载）"
    );
    assert_eq!(
        element_label(&mut vcx, handle, &format!("ssh-key-in-agent-{idx2}")),
        "in_agent: false（未加载）"
    );
    assert_eq!(
        element_info(&mut vcx, handle, "ssh-agent-unavailable"),
        None,
        "agent 可用时不显示不可用警告"
    );
    let agent_summary = element_label(&mut vcx, handle, "ssh-agent-summary");
    assert!(agent_summary.contains("SSH agent 可用") && agent_summary.contains("2 个身份"));

    // GPG 可用检查（脚本 shim 确定性 2.4.9 + 隔离 git config gpg.program 显示）。
    reveal_item(&prefs_host, &mut vcx, "gpg-environment-item");
    let (gv, gpg_status) = element_info(&mut vcx, handle, "gpg-env-status").expect("gpg status");
    assert!(gv);
    assert!(
        gpg_status.contains("GPG 可用") && gpg_status.contains("2.4.9"),
        "{gpg_status}"
    );
    assert!(element_info(&mut vcx, handle, "gpg-env-program").unwrap().0);
    let gpg_path_line = element_label(&mut vcx, handle, "gpg-env-program");
    assert!(gpg_path_line.contains(&fake_gpg.display().to_string()));
    let gpg_version_line = element_label(&mut vcx, handle, "gpg-env-version");
    assert!(gpg_version_line.contains("2.4.9") && gpg_version_line.contains("gpg (GnuPG) 2.4.9"));
    let gpg_git_line = element_label(&mut vcx, handle, "gpg-env-git-config");
    assert!(
        gpg_git_line.contains("/opt/fixture/gpg-custom"),
        "{gpg_git_line}"
    );

    // 显式刷新：新增真实 .pub + 改变 agent 加载集合后，未点刷新前快照不变，点击刷新后更新。
    reveal_item(&prefs_host, &mut vcx, "ssh-agent-manager-item");
    let seq_before = snap.refresh_seq;
    let keys_before = snap.listing.as_ref().unwrap().keys.len();
    let (_pub3, _fp3) = generate_ssh_keypair(&home, "extra_ed25519", "extra@example.com");
    assert_eq!(
        app.read(ssh_manager_snapshot)
            .listing
            .as_ref()
            .unwrap()
            .keys
            .len(),
        keys_before,
        "新增磁盘文件后未经显式刷新不得自动重扫改变快照"
    );
    // 覆盖写 fake ssh-add：不再加载 fp1（保持 agent 可达但无身份），验证 in_agent 刷新后翻转。
    let ssh_add_no_keys = common::write_fake_ssh_add(
        &root.join("agent-bin"),
        "ssh-add-fixture",
        &["The agent has no identities.".to_string()],
        &[],
        1,
    );
    assert_eq!(ssh_add_no_keys, ssh_add);

    click(&mut vcx, handle, "ssh-manager-refresh");
    wait_until(&mut vcx, "ssh manager explicit refresh", || {
        app.read(|cx| {
            let s = ssh_manager_snapshot(cx);
            !s.loading && s.refresh_seq > seq_before
        })
    });
    let after = app.read(ssh_manager_snapshot);
    let after_listing = after.listing.as_ref().unwrap();
    let disk_before = snap
        .listing
        .as_ref()
        .unwrap()
        .keys
        .iter()
        .filter(|k| k.path.is_some())
        .count();
    let disk_after = after_listing
        .keys
        .iter()
        .filter(|k| k.path.is_some())
        .count();
    let agent_only_after = after_listing
        .keys
        .iter()
        .filter(|k| k.path.is_none())
        .count();
    assert_eq!(
        disk_after,
        disk_before + 1,
        "显式刷新后磁盘 .pub 数量应从 {disk_before} 增至 {}（agent-only 同时消失）",
        disk_before + 1
    );
    assert_eq!(agent_only_after, 0, "agent 无身份后 agent-only 行也应移除");
    assert_eq!(after_listing.agent.state, SshAgentState::NoIdentities);
    let idx1_after = after_listing
        .keys
        .iter()
        .position(|k| k.path.as_ref() == Some(&pub1))
        .expect("refreshed row for pub1");
    assert!(
        !after_listing.keys[idx1_after].in_agent,
        "刷新后 in_agent 应反映 fake agent 最新状态"
    );
    assert!(
        after_listing
            .keys
            .iter()
            .any(|k| k.path.as_ref() == Some(&home.join(".ssh").join("extra_ed25519.pub")))
    );
    reveal_item(&prefs_host, &mut vcx, "ssh-agent-manager-item");
    assert!(
        element_label(&mut vcx, handle, &format!("ssh-key-in-agent-{idx1_after}"))
            .contains("in_agent: false")
    );
    let extra_idx = after_listing
        .keys
        .iter()
        .position(|k| k.path.as_ref() == Some(&home.join(".ssh").join("extra_ed25519.pub")))
        .unwrap();
    assert!(
        element_label(&mut vcx, handle, &format!("ssh-key-row-{extra_idx}"))
            .contains("extra_ed25519.pub")
    );
    assert_eq!(
        std::fs::read_to_string(&ssh_config).unwrap(),
        ssh_config_sentinel,
        "SSH key/agent 扫描与刷新绝不能修改 ~/.ssh/config"
    );
    assert!(
        !home.join(".ssh/authorized_keys").exists(),
        "扫描/刷新不得写入 authorized_keys"
    );
    vcx.update(|window, _| window.remove_window());
}

#[test]
fn real_local_gpg_when_installed_is_probed_via_signing_crate() {
    let ssh_tmp = TempDir::new("gpg-real-probe-ssh");
    let git_tmp = TempDir::new("gpg-real-probe-git");
    let global = isolated_git_config_global(&git_tmp.path);
    let git_cfg = signing::GitConfig::global()
        .with_env("GIT_CONFIG_GLOBAL", global.to_string_lossy().into_owned())
        .with_env("GIT_CONFIG_NOSYSTEM", "1");
    if let Some(real_gpg) = signing::detect_gpg_program() {
        let program = real_gpg.to_string_lossy().into_owned();
        let (_listing, gpg) = ui_workbench::probe_ssh_and_gpg_blocking(
            &ssh_tmp.path,
            &signing::SshKeyListOptions::new(),
            &program,
            &git_cfg,
        );
        assert!(
            gpg.available,
            "本机探测到的真实 gpg 应 --version 可用：{gpg:?}"
        );
        assert!(gpg.version.is_some() && gpg.version_raw.is_some());
        assert!(gpg.summary_label().contains("GPG 可用"));
        assert!(
            gpg.summary_label()
                .contains(gpg.version.as_deref().unwrap())
        );
    }
}

#[gpui_kit::test]
fn ssh_agent_unavailable_no_identities_and_gpg_missing_to_available(cx: &mut TestAppContext) {
    init_app(cx);
    let root = TempDir::new("ssh-agent-missing");
    let home = root.join("fake-home");
    let (pub1, _fp1) = generate_ssh_keypair(&home, "real_key", "dev@example.com");

    // Case A：agent 连接失败（exit 2，Error connecting to agent）+ GPG 缺失。
    let agent_dir = root.join("agent-bin");
    let ssh_add_fail = common::write_fake_ssh_add(
        &agent_dir,
        "ssh-add-conn-fail",
        &[],
        &["Error connecting to agent: No such file or directory".to_string()],
        2,
    );
    let gpg_dir = root.join("gpg-bin");
    let gpg_stem = "recoverable-gpg";
    let gpg_initial_path =
        common::write_fake_gpg_version(&gpg_dir, gpg_stem, "gpg (GnuPG) 2.4.0\n");
    std::fs::remove_file(&gpg_initial_path).unwrap();
    assert!(!gpg_initial_path.exists());

    let global_config = isolated_git_config_global(&root.join("gitconfig"));
    let make_overrides = |ssh_add: PathBuf| SshManagerTestOverrides {
        home_dir: Some(home.clone()),
        ssh_add_program: Some(ssh_add),
        ssh_keygen_program: Some(ssh_keygen_program()),
        gpg_program: Some(gpg_initial_path.to_string_lossy().into_owned()),
        git_config_global: Some(global_config.clone()),
        auth_sock: Some(home.join("missing.sock")),
        ssh_dir: None,
    };
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::open(root.join("state"), None).unwrap(),
        });
        configure_ssh_manager_test_overrides(cx, make_overrides(ssh_add_fail.clone()));
    });
    set_isolated_signing_overrides(cx, &global_config);

    let (prefs_host, handle, mut vcx) = open_preferences_window(
        cx,
        &root.join("state"),
        None,
        COMMIT_SIGNING_PREFERENCES_PAGE_INDEX,
    );
    let app = cx.clone();
    reveal_item(&prefs_host, &mut vcx, "ssh-agent-manager-item");
    wait_until(&mut vcx, "no_agent state loaded", || {
        app.read(|cx| {
            let s = ssh_manager_snapshot(cx);
            s.loaded && !s.loading && s.refresh_seq >= 1
        })
    });
    let snap_a = app.read(ssh_manager_snapshot);
    assert_eq!(
        snap_a.listing.as_ref().unwrap().agent.state,
        SshAgentState::NoAgent
    );
    let (unavail_visible, unavail_label) = element_info(&mut vcx, handle, "ssh-agent-unavailable")
        .expect("agent 不可用提示元素应渲染");
    assert!(unavail_visible, "agent 不可用提示文案必须可见");
    assert!(
        unavail_label.contains("SSH agent 不可用") && unavail_label.contains("no_agent"),
        "{unavail_label}"
    );
    let key_row_text = element_label(&mut vcx, handle, "ssh-key-row-0");
    assert!(key_row_text.contains("real_key.pub") && key_row_text.contains("in_agent: false"));

    // GPG 缺失展示（路径 / 不可用状态 / 错误详情）。
    reveal_item(&prefs_host, &mut vcx, "gpg-environment-item");
    let (gpg_bad_visible, gpg_bad_label) =
        element_info(&mut vcx, handle, "gpg-env-status").expect("gpg status missing");
    assert!(gpg_bad_visible);
    assert!(gpg_bad_label.contains("GPG 不可用"), "{gpg_bad_label}");
    assert!(
        element_label(&mut vcx, handle, "gpg-env-program")
            .contains(&gpg_initial_path.display().to_string())
    );
    assert!(element_info(&mut vcx, handle, "gpg-env-error").unwrap().0);

    // 在相同路径放置可用 gpg 脚本 → 显式点击「刷新 GPG 检查」后恢复为可用。
    let recreated =
        common::write_fake_gpg_version(&gpg_dir, gpg_stem, "gpg (GnuPG) 2.4.7\nlibgcrypt 1.10.0\n");
    assert_eq!(recreated, gpg_initial_path);
    let gpg_seq_before = app.read(|cx| ssh_manager_snapshot(cx).refresh_seq);
    click(&mut vcx, handle, "gpg-env-refresh");
    wait_until(&mut vcx, "gpg recovery after explicit refresh", || {
        app.read(|cx| {
            let s = ssh_manager_snapshot(cx);
            !s.loading
                && s.refresh_seq > gpg_seq_before
                && s.gpg.as_ref().is_some_and(|g| g.available)
        })
    });
    assert_eq!(
        app.read(ssh_manager_snapshot)
            .gpg
            .unwrap()
            .version
            .as_deref(),
        Some("2.4.7")
    );
    assert!(element_label(&mut vcx, handle, "gpg-env-status").contains("GPG 可用"));
    assert_eq!(element_info(&mut vcx, handle, "gpg-env-error"), None);

    // Case B：ssh-add 二进制不存在 → SshAgentState::Unavailable + 非致命 warning + 不可用提示。
    let ssh_add_missing = root.join("no-such-ssh-add");
    cx.update(|cx| {
        configure_ssh_manager_test_overrides(cx, make_overrides(ssh_add_missing));
    });
    reveal_item(&prefs_host, &mut vcx, "ssh-agent-manager-item");
    render_frame(&mut vcx, handle);
    let gen_b = app.read(|cx| ssh_manager_snapshot(cx).generation);
    wait_until(&mut vcx, "ssh-add missing Unavailable state", || {
        app.read(|cx| {
            let s = ssh_manager_snapshot(cx);
            s.generation == gen_b && s.loaded && !s.loading
        })
    });
    let snap_b = app.read(ssh_manager_snapshot);
    let listing_b = snap_b.listing.as_ref().unwrap();
    assert_eq!(listing_b.agent.state, SshAgentState::Unavailable);
    assert!(
        listing_b
            .warnings
            .iter()
            .any(|w| w.contains("SSH agent unavailable")),
        "{:?}",
        listing_b.warnings
    );
    assert!(
        element_info(&mut vcx, handle, "ssh-agent-unavailable")
            .is_some_and(|(vis, label)| vis && label.contains("SSH agent 不可用"))
    );
    assert!(element_info(&mut vcx, handle, "ssh-manager-warnings").is_some());
    assert!(element_label(&mut vcx, handle, "ssh-key-row-0").contains("real_key.pub"));
    assert!(pub1.is_file(), "扫描不会删除真实 .pub 文件");

    // Case C：agent 可达但无身份（exit 1 "The agent has no identities."）→ 不算不可用。
    let ssh_add_empty = common::write_fake_ssh_add(
        &agent_dir,
        "ssh-add-empty",
        &[],
        &["The agent has no identities.".to_string()],
        1,
    );
    cx.update(|cx| {
        configure_ssh_manager_test_overrides(cx, make_overrides(ssh_add_empty));
    });
    reveal_item(&prefs_host, &mut vcx, "ssh-agent-manager-item");
    render_frame(&mut vcx, handle);
    let gen_c = app.read(|cx| ssh_manager_snapshot(cx).generation);
    wait_until(&mut vcx, "NoIdentities loaded", || {
        app.read(|cx| {
            let s = ssh_manager_snapshot(cx);
            s.generation == gen_c && s.loaded && !s.loading
        })
    });
    assert_eq!(
        app.read(ssh_manager_snapshot).listing.unwrap().agent.state,
        SshAgentState::NoIdentities
    );
    assert_eq!(
        element_info(&mut vcx, handle, "ssh-agent-unavailable"),
        None
    );
    assert!(element_label(&mut vcx, handle, "ssh-agent-summary").contains("未加载任何 key"));
    vcx.update(|window, _| window.remove_window());
}

// ---------------------------------------------------------------------------
// 多账号凭据：keychain-only token、添加/移除/forget all、错误态、在线检查、持久化
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StoreCallCounts {
    saves: usize,
    loads: usize,
    deletes: usize,
}

struct SpyTokenStore {
    inner: MemoryTokenStore,
    calls: Mutex<StoreCallCounts>,
    fail_saves: AtomicBool,
}

impl SpyTokenStore {
    fn new() -> Self {
        Self {
            inner: MemoryTokenStore::new(),
            calls: Mutex::new(StoreCallCounts::default()),
            fail_saves: AtomicBool::new(false),
        }
    }

    fn secret_for(&self, host: &str, login: &str) -> Option<String> {
        self.inner
            .load(
                GITHUB_KEYCHAIN_SERVICE,
                &multi_account_keychain_account(host, login),
            )
            .ok()
            .flatten()
            .map(|t| t.expose().to_string())
    }

    fn has_secret(&self, host: &str, login: &str) -> bool {
        self.secret_for(host, login).is_some()
    }

    fn counts(&self) -> (usize, usize, usize) {
        let c = self.calls.lock().unwrap();
        (c.saves, c.loads, c.deletes)
    }
}

impl TokenStore for SpyTokenStore {
    fn save(&self, service: &str, account: &str, token: &SecretToken) -> Result<(), StoreError> {
        self.calls.lock().unwrap().saves += 1;
        if self.fail_saves.load(Ordering::SeqCst) {
            return Err(StoreError {
                backend: "injected keychain save failure".to_string(),
            });
        }
        self.inner.save(service, account, token)
    }

    fn load(&self, service: &str, account: &str) -> Result<Option<SecretToken>, StoreError> {
        self.calls.lock().unwrap().loads += 1;
        self.inner.load(service, account)
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), StoreError> {
        self.calls.lock().unwrap().deletes += 1;
        self.inner.delete(service, account)
    }
}

fn fill_account_inputs(
    vcx: &mut VisualTestContext,
    handle: AnyWindowHandle,
    host: &str,
    login: &str,
    token: &str,
) -> Entity<InputState> {
    let host_input = multi_account_input_entity(INPUT_FIELD_HOST).expect("host input entity");
    let login_input = multi_account_input_entity(INPUT_FIELD_LOGIN).expect("login input entity");
    let token_input = multi_account_input_entity(INPUT_FIELD_TOKEN).expect("token input entity");
    type_into_input(vcx, handle, &host_input, host);
    type_into_input(vcx, handle, &login_input, login);
    type_into_input(vcx, handle, &token_input, token);
    token_input
}

fn input_text(vcx: &mut VisualTestContext, input: &Entity<InputState>) -> String {
    vcx.update(|_window, cx| input.read(cx).value().to_string())
}

fn input_is_masked(vcx: &mut VisualTestContext, input: &Entity<InputState>) -> bool {
    vcx.update(|_window, cx| input.read(cx).presentation().is_masked())
}

fn read_text_file(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {} failed: {e}", path.display()))
}

fn assert_index_has_no_secrets(path: &Path, secrets: &[&str]) {
    let raw = read_text_file(path);
    for secret in secrets {
        assert!(
            !raw.contains(secret),
            "索引 JSON 泄露 token {secret}：{raw}"
        );
    }
    let parsed: Value = serde_json::from_str(&raw).expect("index is valid JSON");
    assert_eq!(parsed["version"], json!(1));
    for account in parsed["accounts"].as_array().unwrap() {
        for key in account.as_object().unwrap().keys() {
            assert!(
                matches!(key.as_str(), "host" | "login" | "account_id"),
                "索引含非预期字段 {key}"
            );
        }
    }
}

fn account_row_summary(
    vcx: &mut VisualTestContext,
    handle: AnyWindowHandle,
    host: &str,
    login: &str,
) -> Option<(bool, String)> {
    element_info(vcx, handle, &account_row_dom_id(host, login))
}

#[gpui_kit::test]
fn multi_account_add_remove_forget_all_keychain_only_and_error_states(cx: &mut TestAppContext) {
    init_app(cx);
    let root = TempDir::new("multi-acc-basic");
    let state_dir = root.join("state");
    let spy = Arc::new(SpyTokenStore::new());
    cx.update(|cx| {
        cx.set_global(AccountCredentialsTestOverrides {
            token_store: Some(spy.clone()),
            index_path: None,
            connection_host: None,
        });
    });

    let (prefs_host, handle, mut vcx) =
        open_preferences_window(cx, &state_dir, None, ACCOUNTS_PREFERENCES_PAGE_INDEX);
    // 写入一个正常非密设置确保 settings.json 落盘存在。
    cx.update(|cx| {
        cx.global_mut::<SettingsGlobal>()
            .store
            .set_user(settings_keys::GIT_USER_NAME, json!("NonSecret User"))
            .unwrap();
    });
    reveal_item(&prefs_host, &mut vcx, "multi-account-add-item");
    reveal_item(&prefs_host, &mut vcx, "multi-account-overview-item");
    assert!(element_info(&mut vcx, handle, "multi-account-empty").is_some());

    // 1) 同一 host 添加两个不同 login + 另一 GHE host 一个 login。
    reveal_item(&prefs_host, &mut vcx, "multi-account-add-item");
    let token_input = fill_account_inputs(&mut vcx, handle, "github.com", "alice-work", SECRET_ONE);
    assert!(
        input_is_masked(&mut vcx, &token_input),
        "token 输入框必须 masked(true)"
    );
    // 输入过程中（尚未点击添加）也不向可访问树暴露明文。
    assert_no_token_in_window(&mut vcx, handle, &[SECRET_ONE]);

    click(&mut vcx, handle, "multi-account-add");
    assert_eq!(
        input_text(&mut vcx, &token_input),
        "",
        "点击添加后 token 输入框立即清空"
    );
    assert_eq!(
        spy.secret_for("github.com", "alice-work").as_deref(),
        Some(SECRET_ONE),
        "token 必须原样进入 keychain store"
    );
    let index_path = state_dir.join("github-accounts.json");
    assert!(index_path.is_file(), "AccountManager 索引 JSON 已落盘");
    assert_index_has_no_secrets(&index_path, &[SECRET_ONE]);

    fill_account_inputs(&mut vcx, handle, "github.com", "alice-personal", SECRET_TWO);
    click(&mut vcx, handle, "multi-account-add");
    fill_account_inputs(&mut vcx, handle, "ghe.example.com", "ghe-bot", SECRET_THREE);
    click(&mut vcx, handle, "multi-account-add");
    assert_eq!(input_text(&mut vcx, &token_input), "");

    let snap = multi_account_snapshot_in(cx);
    assert_eq!(
        snap.rows.len(),
        3,
        "同一 host 两个 login + GHE 一个 login 共 3 行"
    );
    assert_eq!(snap.rows[0].host, "ghe.example.com");
    assert_eq!(snap.rows[1].login, "alice-personal");
    assert_eq!(snap.rows[2].login, "alice-work");

    reveal_item(&prefs_host, &mut vcx, "multi-account-overview-item");
    for (host, login, expect_token) in [
        ("github.com", "alice-work", true),
        ("github.com", "alice-personal", true),
        ("ghe.example.com", "ghe-bot", true),
    ] {
        let (visible, text) = account_row_summary(&mut vcx, handle, host, login)
            .unwrap_or_else(|| panic!("row {host}/{login} rendered"));
        assert!(visible);
        assert!(text.contains(host) && text.contains(login), "{text}");
        assert!(
            text.contains(if expect_token {
                "Token：已配置"
            } else {
                "Token：未配置"
            }),
            "{text}"
        );
        assert!(text.contains("未连接"), "未在线验证前应显示未连接：{text}");
        assert_eq!(
            element_label(&mut vcx, handle, &account_token_status_dom_id(host, login)),
            if expect_token {
                "Token：已配置"
            } else {
                "Token：未配置"
            }
        );
    }
    assert_no_token_in_window(&mut vcx, handle, &[SECRET_ONE, SECRET_TWO, SECRET_THREE]);

    // settings.json 不含任何 token，也不含多账号 login 元数据。
    let settings_text = read_text_file(&state_dir.join(SETTINGS_FILE_NAME));
    for secret in [SECRET_ONE, SECRET_TWO, SECRET_THREE] {
        assert!(!settings_text.contains(secret));
    }
    for login in ["alice-work", "alice-personal", "ghe-bot"] {
        assert!(
            !settings_text.contains(login),
            "多账号 login 不应写入 settings.json：{settings_text}"
        );
    }
    assert!(settings_text.contains("NonSecret User"));

    // 2) 外部从 keychain 删除一个 token → 显式刷新后显示「未配置 / 未连接」。
    spy.delete(
        GITHUB_KEYCHAIN_SERVICE,
        &multi_account_keychain_account("github.com", "alice-personal"),
    )
    .unwrap();
    let seq_before_refresh = multi_account_snapshot_in(cx).seq;
    click(&mut vcx, handle, "multi-account-refresh");
    let app = cx.clone();
    wait_until(
        &mut vcx,
        "multi account manual refresh after external delete",
        || {
            let s = multi_account_snapshot_in(&app);
            s.seq > seq_before_refresh
        },
    );
    assert_eq!(
        element_label(
            &mut vcx,
            handle,
            &account_token_status_dom_id("github.com", "alice-personal")
        ),
        "Token：未配置"
    );
    assert_eq!(
        element_label(
            &mut vcx,
            handle,
            &account_token_status_dom_id("github.com", "alice-work")
        ),
        "Token：已配置"
    );
    // 对无 token 账号显式点击「检查连接」→ 显示未连接 + 错误提示（不发网络请求）。
    click(
        &mut vcx,
        handle,
        &account_check_button_id("github.com", "alice-personal"),
    );
    reveal_item(&prefs_host, &mut vcx, "multi-account-overview-item");
    let err_text = element_label(&mut vcx, handle, "multi-account-error");
    assert!(err_text.contains("未连接"), "{err_text}");
    assert!(
        element_label(
            &mut vcx,
            handle,
            &account_connection_status_dom_id("github.com", "alice-personal")
        )
        .contains("未连接")
    );
    assert_no_token_in_window(&mut vcx, handle, &[SECRET_ONE, SECRET_THREE]);

    // 3) 移除指定账号（幂等删除 keychain + 删索引记录）。
    click(
        &mut vcx,
        handle,
        &account_remove_button_id("github.com", "alice-personal"),
    );
    reveal_item(&prefs_host, &mut vcx, "multi-account-overview-item");
    assert_eq!(
        account_row_summary(&mut vcx, handle, "github.com", "alice-personal"),
        None
    );
    assert_eq!(multi_account_snapshot_in(cx).rows.len(), 2);
    assert!(!spy.has_secret("github.com", "alice-personal"));
    assert_index_has_no_secrets(&index_path, &[SECRET_ONE, SECRET_TWO, SECRET_THREE]);

    // 4) Forget all → 清空所有 keychain token 与索引。
    click(&mut vcx, handle, "multi-account-forget-all");
    reveal_item(&prefs_host, &mut vcx, "multi-account-overview-item");
    assert!(multi_account_snapshot_in(cx).rows.is_empty());
    assert!(element_info(&mut vcx, handle, "multi-account-empty").is_some());
    assert!(!spy.has_secret("github.com", "alice-work"));
    assert!(!spy.has_secret("ghe.example.com", "ghe-bot"));
    let (_, _, deletes) = spy.counts();
    assert!(
        deletes >= 3,
        "remove / forget all 应显式调用 TokenStore::delete"
    );
    let after_forget: Value = serde_json::from_str(&read_text_file(&index_path)).unwrap();
    assert_eq!(after_forget["accounts"], json!([]));

    // 5) 故障 keychain store → 添加失败显示错误、索引不落坏记录、token 输入框仍清空、不泄露明文。
    spy.fail_saves.store(true, Ordering::SeqCst);
    reveal_item(&prefs_host, &mut vcx, "multi-account-add-item");
    let fail_token_input =
        fill_account_inputs(&mut vcx, handle, "github.com", "fail-login", SECRET_BAD);
    click(&mut vcx, handle, "multi-account-add");
    assert_eq!(input_text(&mut vcx, &fail_token_input), "");
    reveal_item(&prefs_host, &mut vcx, "multi-account-overview-item");
    let fail_error =
        element_info(&mut vcx, handle, "multi-account-error").expect("keychain 保存失败应显示错误");
    assert!(fail_error.0);
    assert!(
        fail_error.1.contains("injected keychain save failure")
            || fail_error.1.contains("凭据存储"),
        "{fail_error:?}"
    );
    assert!(!fail_error.1.contains(SECRET_BAD));
    assert!(multi_account_snapshot_in(cx).rows.is_empty());
    assert!(!spy.has_secret("github.com", "fail-login"));
    assert_no_token_in_window(&mut vcx, handle, &[SECRET_BAD]);
    spy.fail_saves.store(false, Ordering::SeqCst);

    vcx.update(|window, _| window.remove_window());
}

fn multi_account_snapshot_in(app: &TestAppContext) -> ui_workbench::AccountCredentialsSnapshot {
    app.read(multi_account_snapshot)
}

#[gpui_kit::test]
fn multi_account_corrupt_index_error_and_recovery_never_overwrites_corrupt_file(
    cx: &mut TestAppContext,
) {
    init_app(cx);
    let root = TempDir::new("multi-acc-corrupt");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let index_path = state_dir.join("github-accounts.json");
    let corrupt_text = "{ broken json, not valid";
    std::fs::write(&index_path, corrupt_text).unwrap();

    let store = Arc::new(MemoryTokenStore::new());
    cx.update(|cx| {
        cx.set_global(AccountCredentialsTestOverrides {
            token_store: Some(store.clone()),
            index_path: None,
            connection_host: None,
        });
    });
    let (_host, handle, mut vcx) =
        open_preferences_window(cx, &state_dir, None, ACCOUNTS_PREFERENCES_PAGE_INDEX);
    reveal_item(&_host, &mut vcx, "multi-account-overview-item");
    let (vis, err_text) = element_info(&mut vcx, handle, "multi-account-list-error")
        .expect("corrupt index error shown");
    assert!(vis);
    assert!(err_text.contains("未覆盖原文件"), "{err_text}");
    assert_eq!(read_text_file(&index_path), corrupt_text);

    // Forget all 在损坏索引上也不覆盖原文件，显示错误而不是 panic。
    click(&mut vcx, handle, "multi-account-forget-all");
    assert!(element_info(&mut vcx, handle, "multi-account-error").is_some());
    assert_eq!(read_text_file(&index_path), corrupt_text);

    // 用户手动修复索引后显式刷新恢复。
    std::fs::write(&index_path, "{\"version\":1,\"accounts\":[]}\n").unwrap();
    click(&mut vcx, handle, "multi-account-refresh");
    assert_eq!(
        element_info(&mut vcx, handle, "multi-account-list-error"),
        None
    );
    assert!(element_info(&mut vcx, handle, "multi-account-empty").is_some());
    vcx.update(|window, _| window.remove_window());
}

#[gpui_kit::test]
fn multi_account_online_check_connected_and_error_states_via_local_mock_server(
    cx: &mut TestAppContext,
) {
    init_app(cx);
    let server = MockServer::start(|req| {
        if req.path() != "/user" {
            return MockResponse::json(404, "{\"message\":\"not found\"}");
        }
        let auth = req.header("authorization").unwrap_or("").to_string();
        if auth == format!("Bearer {SECRET_ONE}") {
            MockResponse::json(200, "{\"login\":\"octocat\",\"id\":7}")
        } else if auth == format!("Bearer {SECRET_BAD}") {
            // 故意在非 401 HTTP 错误 body 里回显 token：验证 github client <redacted> 脱敏兜底。
            MockResponse::json(
                422,
                format!("{{\"message\":\"Bad credentials {SECRET_BAD}\"}}"),
            )
        } else {
            MockResponse::json(401, "{\"message\":\"unauthorized\"}")
        }
    });

    let root = TempDir::new("multi-acc-online");
    let state_dir = root.join("state");
    let store = Arc::new(MemoryTokenStore::new());
    cx.update(|cx| {
        cx.set_global(AccountCredentialsTestOverrides {
            token_store: Some(store.clone()),
            index_path: None,
            connection_host: Some(server.host()),
        });
    });
    let (prefs_host, handle, mut vcx) =
        open_preferences_window(cx, &state_dir, None, ACCOUNTS_PREFERENCES_PAGE_INDEX);
    reveal_item(&prefs_host, &mut vcx, "multi-account-add-item");

    for (login, token) in [("octocat", SECRET_ONE), ("bad-bot", SECRET_BAD)] {
        fill_account_inputs(&mut vcx, handle, "github.com", login, token);
        click(&mut vcx, handle, "multi-account-add");
    }
    assert_eq!(
        server.request_count(),
        0,
        "添加账号绝不自动发起在线验证请求"
    );

    // 在线检查成功 → 已连接。
    reveal_item(&prefs_host, &mut vcx, "multi-account-overview-item");
    click(
        &mut vcx,
        handle,
        &account_check_button_id("github.com", "octocat"),
    );
    let app = cx.clone();
    wait_until(&mut vcx, "octocat online connected", || {
        multi_account_snapshot_in(&app)
            .rows
            .iter()
            .find(|r| r.login == "octocat")
            .is_some_and(|r| r.connection.is_connected())
    });
    let octo_conn = element_label(
        &mut vcx,
        handle,
        &account_connection_status_dom_id("github.com", "octocat"),
    );
    assert!(octo_conn.contains("已连接：octocat") && octo_conn.contains("GET /user"));
    assert!(octo_conn.contains("已验证"));

    // 在线检查 401 且服务端回显 token → 错误状态且 token 已被脱敏。
    click(
        &mut vcx,
        handle,
        &account_check_button_id("github.com", "bad-bot"),
    );
    wait_until(&mut vcx, "bad-bot online error", || {
        multi_account_snapshot_in(&app)
            .rows
            .iter()
            .find(|r| r.login == "bad-bot")
            .is_some_and(|r| matches!(r.connection, AccountConnectionStatus::Error { .. }))
    });
    let bad_conn_label = element_label(
        &mut vcx,
        handle,
        &account_connection_status_dom_id("github.com", "bad-bot"),
    );
    assert!(bad_conn_label.contains("连接错误"), "{bad_conn_label}");
    assert!(
        !bad_conn_label.contains(SECRET_BAD),
        "错误信息不得含 token：{bad_conn_label}"
    );
    assert!(
        bad_conn_label.contains("<redacted>"),
        "回显 token 应被脱敏：{bad_conn_label}"
    );
    assert_no_token_in_window(&mut vcx, handle, &[SECRET_ONE, SECRET_BAD]);
    assert!(
        element_info(&mut vcx, handle, "multi-account-error")
            .is_none_or(|(_, l)| !l.contains(SECRET_BAD))
    );

    // 网络请求本身确实发出了（打到本地 127.0.0.1 MockServer），token 只在 Authorization 头。
    assert_eq!(server.request_count(), 2);
    for req in server.requests() {
        assert_eq!(req.path(), "/user");
        assert!(!req.target.contains(SECRET_ONE) && !req.target.contains(SECRET_BAD));
        assert!(!req.body_text().contains(SECRET_ONE) && !req.body_text().contains(SECRET_BAD));
    }
    vcx.update(|window, _| window.remove_window());
}

#[gpui_kit::test]
fn multi_account_persists_from_scratch_across_reopened_preferences_and_runtime_reset(
    cx: &mut TestAppContext,
) {
    init_app(cx);
    let root = TempDir::new("multi-acc-persist");
    let state_dir = root.join("state");
    let keychain = Arc::new(MemoryTokenStore::new());

    // --- 窗口 1：从零添加两个账号并关闭 ---
    cx.update(|cx| {
        cx.set_global(AccountCredentialsTestOverrides {
            token_store: Some(keychain.clone()),
            index_path: None,
            connection_host: None,
        });
    });
    let (host1, h1, mut v1) =
        open_preferences_window(cx, &state_dir, None, ACCOUNTS_PREFERENCES_PAGE_INDEX);
    reveal_item(&host1, &mut v1, "multi-account-add-item");
    for (host, login, token) in [
        ("ghe.example.com", "dev-one", SECRET_ONE),
        ("github.com", "octocat", SECRET_TWO),
    ] {
        fill_account_inputs(&mut v1, h1, host, login, token);
        click(&mut v1, h1, "multi-account-add");
        assert_eq!(
            input_text(
                &mut v1,
                &multi_account_input_entity(INPUT_FIELD_TOKEN).unwrap()
            ),
            ""
        );
    }
    assert_eq!(multi_account_snapshot_in(cx).rows.len(), 2);
    v1.update(|window, _| window.remove_window());
    drop(v1);

    // --- 模拟「进程级运行时重置 + 重新打开 Preferences」：清掉 App 内 UI 状态全局，重开窗口 ---
    cx.update(|cx| {
        drop(cx.remove_global::<AccountCredentialsUi>());
        // SettingsGlobal 重新从同一 state_dir 打开（等价重启加载 settings.json）。
        cx.set_global(SettingsGlobal {
            store: SettingsStore::open(&state_dir, None).unwrap(),
        });
    });
    let (host2, h2, mut v2) =
        open_preferences_window(cx, &state_dir, None, ACCOUNTS_PREFERENCES_PAGE_INDEX);
    reveal_item(&host2, &mut v2, "multi-account-overview-item");
    let snap2 = multi_account_snapshot_in(cx);
    assert!(snap2.loaded);
    assert_eq!(
        snap2.rows.len(),
        2,
        "重新打开 Preferences 后应从索引恢复 2 个账号"
    );
    assert_eq!(snap2.rows[0].host, "ghe.example.com");
    assert_eq!(snap2.rows[0].login, "dev-one");
    assert_eq!(snap2.rows[1].host, "github.com");
    assert_eq!(snap2.rows[1].login, "octocat");

    // 界面逐行显示已配置（token 仍在同一 fake keychain 中），且 token 明文完全不出现。
    for (host, login) in [("ghe.example.com", "dev-one"), ("github.com", "octocat")] {
        assert_eq!(
            element_label(&mut v2, h2, &account_token_status_dom_id(host, login)),
            "Token：已配置"
        );
        let (vis, summary) = account_row_summary(&mut v2, h2, host, login).unwrap();
        assert!(vis);
        assert!(summary.contains("已配置"));
    }
    assert_no_token_in_window(&mut v2, h2, &[SECRET_ONE, SECRET_TWO]);
    let token_input2 = multi_account_input_entity(INPUT_FIELD_TOKEN).unwrap();
    assert_eq!(
        input_text(&mut v2, &token_input2),
        "",
        "新窗口 token 输入框从空白开始"
    );
    assert_index_has_no_secrets(
        &state_dir.join("github-accounts.json"),
        &[SECRET_ONE, SECRET_TWO],
    );

    // 在窗口 2 再添加第 3 个账号并移除第 2 个，验证变更同样持久化到重开后的窗口 3。
    reveal_item(&host2, &mut v2, "multi-account-add-item");
    fill_account_inputs(&mut v2, h2, "github.com", "third-user", SECRET_THREE);
    click(&mut v2, h2, "multi-account-add");
    reveal_item(&host2, &mut v2, "multi-account-overview-item");
    click(
        &mut v2,
        h2,
        &account_remove_button_id("github.com", "octocat"),
    );
    assert_eq!(multi_account_snapshot_in(cx).rows.len(), 2);
    v2.update(|window, _| window.remove_window());
    drop(v2);

    cx.update(|cx| {
        drop(cx.remove_global::<AccountCredentialsUi>());
    });
    let (host3, h3, mut v3) =
        open_preferences_window(cx, &state_dir, None, ACCOUNTS_PREFERENCES_PAGE_INDEX);
    reveal_item(&host3, &mut v3, "multi-account-overview-item");
    let snap3 = multi_account_snapshot_in(cx);
    assert_eq!(snap3.rows.len(), 2);
    assert!(
        snap3
            .rows
            .iter()
            .any(|r| r.host == "ghe.example.com" && r.login == "dev-one" && r.token_configured)
            && snap3
                .rows
                .iter()
                .any(|r| r.host == "github.com" && r.login == "third-user" && r.token_configured)
            && !snap3.rows.iter().any(|r| r.login == "octocat")
    );
    assert!(!keychain_has_login(&keychain, "github.com", "octocat"));
    assert!(keychain_has_login(&keychain, "github.com", "third-user"));
    assert_no_token_in_window(&mut v3, h3, &[SECRET_ONE, SECRET_THREE]);

    // 磁盘 settings.json 仍然没有多账号 token。
    let settings_file = state_dir.join(SETTINGS_FILE_NAME);
    if settings_file.exists() {
        let s = read_text_file(&settings_file);
        for secret in [SECRET_ONE, SECRET_TWO, SECRET_THREE] {
            assert!(!s.contains(secret));
        }
        for login in ["dev-one", "octocat", "third-user"] {
            assert!(!s.contains(login));
        }
    }
    v3.update(|window, _| window.remove_window());
}

fn keychain_has_login(store: &MemoryTokenStore, host: &str, login: &str) -> bool {
    store
        .load(
            GITHUB_KEYCHAIN_SERVICE,
            &multi_account_keychain_account(host, login),
        )
        .ok()
        .flatten()
        .is_some_and(|t| !t.is_empty())
}
