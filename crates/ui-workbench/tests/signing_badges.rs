//! 签名徽标与提交面板签名路径集成测试（issue #105）：
//! - 真实 SSH 签名（ssh-keygen 生成 key + allowed_signers 条目）→ 本地
//!   `git verify-commit` / `%G?` Good；未签名提交 → Unsigned；
//! - 有 GitHub 远端 + 测试注入连接 → mock `GET /repos/{owner}/{repo}/commits/{ref}`
//!   解析 `commit.verification`（Verified 仅在 API `verified=true` 时出现；
//!   `unverified_email` → Unverified + 原因诊断）；
//! - GPUI：Commit Graph 行签名徽标（Good / Unsigned）、Diff 提交详情徽标
//!   （Good + Unverified + reason）、提交面板单次 `-S` 真实 SSH 签名提交。

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{MockResponse, MockServer};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, SharedString, TestAppContext, VisualContext as _,
    VisualTestContext,
};
use serde_json::json;
use signing::{SigningStatus, SshPublicKey};
use ui_workbench::diff_view::{CommitSelection, DiffBridge};
use ui_workbench::signing_ui::{
    GitHubTestConnection, GitHubVerificationState, SigningTestOverrides,
    verify_commit_details_blocking,
};
use ui_workbench::{
    CommitGraphSession, CommitListPanel, CommitPanel, DiffPanel, SessionEntry, SettingsGlobal,
    SettingsStore,
};

const TOKEN: &str = "ghp_mock_badge_token_never_in_ui";

fn temp_dir(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "bosk-signing-badges-it-{tag}-{}-{}",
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
        let repo = Self {
            path: temp_dir(name),
        };
        repo.git(&["init", "-b", "main"]);
        repo.git(&["config", "user.email", "signing-ui@example.com"]);
        repo.git(&["config", "user.name", "Bosk Signing UI"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        repo.git(&["config", "tag.gpgsign", "false"]);
        repo
    }

    fn git(&self, args: &[&str]) {
        let out = self.git_raw(args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_raw(&self, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(&self.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            .output()
            .expect("spawn git")
    }

    fn git_out(&self, args: &[&str]) -> String {
        let out = self.git_raw(args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .trim_end_matches(['\r', '\n'])
            .to_string()
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.path.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir -p");
        }
        std::fs::write(path, content).expect("write file");
    }

    fn commit_file(&self, rel: &str, content: &str, message: &str) {
        self.write(rel, content);
        self.git(&["add", "."]);
        self.git(&["commit", "-m", message, "-q"]);
    }

    fn commit_signed(&self, rel: &str, content: &str, message: &str) -> String {
        self.write(rel, content);
        self.git(&["add", "."]);
        self.git(&["commit", "-S", "-m", message, "-q"]);
        self.git_out(&["rev-parse", "HEAD"])
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 用真实 ssh-keygen 生成临时 ed25519 key，写入 allowed_signers 并配置仓库。
fn configure_ssh_signing(repo: &TestRepo, dir: &Path) -> (PathBuf, PathBuf, SshPublicKey) {
    let private_path = dir.join("id_ed25519");
    let public_path = dir.join("id_ed25519.pub");
    let program =
        signing::detect_ssh_keygen_program().unwrap_or_else(|| PathBuf::from("ssh-keygen"));
    let out = Command::new(&program)
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&private_path)
        .output()
        .unwrap_or_else(|err| panic!("spawn ssh-keygen {}: {err}", program.display()));
    assert!(
        out.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pub_text = std::fs::read_to_string(&public_path).expect("read ssh pub key");
    let key = signing::parse_ssh_public_key(&public_path, &pub_text).expect("parse ssh pub key");
    let allowed = dir.join("allowed_signers");
    signing::upsert_allowed_signer(&allowed, "signing-ui@example.com", &key).expect("allowed");
    repo.git(&["config", "gpg.format", "ssh"]);
    repo.git(&["config", "user.signingkey", &public_path.to_string_lossy()]);
    repo.git(&[
        "config",
        "gpg.ssh.allowedSignersFile",
        &allowed.to_string_lossy(),
    ]);
    (private_path, public_path, key)
}

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
    });
}

fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < timeout, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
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

fn verification_response(verified: bool, reason: &str, verified_at: Option<&str>) -> String {
    json!({
        "commit": {
            "verification": {
                "verified": verified,
                "reason": reason,
                "signature": "-----BEGIN SSH SIGNATURE-----\nmock\n-----END SSH SIGNATURE-----",
                "payload": "tree mock\n",
                "verified_at": verified_at
            }
        }
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// 纯逻辑 / 真实 git + mock GitHub API
// ---------------------------------------------------------------------------

#[test]
fn real_ssh_signed_commit_is_good_and_github_verification_maps_api_only() {
    let repo = TestRepo::new("ssh-verify");
    let dir = temp_dir("ssh-keys");
    configure_ssh_signing(&repo, &dir);
    let signed_sha = repo.commit_signed("a.txt", "signed\n", "signed root");
    repo.git(&["config", "commit.gpgsign", "false"]);
    let unsigned_sha = {
        repo.commit_file("b.txt", "unsigned\n", "unsigned child");
        repo.git_out(&["rev-parse", "HEAD"])
    };
    assert_ne!(signed_sha, unsigned_sha);

    // 真实本地验证：signed Good / unsigned Unsigned。
    let signed_local = signing::verify_commit(&repo.path, &signed_sha).expect("verify signed");
    assert_eq!(signed_local.status, SigningStatus::Good, "{signed_local:?}");
    assert!(signed_local.output.contains("Good"));
    let unsigned_local =
        signing::verify_commit(&repo.path, &unsigned_sha).expect("verify unsigned");
    assert_eq!(unsigned_local.status, SigningStatus::Unsigned);

    // 无 GitHub 远端：只显示本地验证，GitHub 状态为 Unavailable（绝不伪造 Verified）。
    let no_remote = verify_commit_details_blocking(
        &repo.path,
        &signed_sha,
        "github.com",
        Some(&SigningTestOverrides::default()),
    );
    assert!(no_remote.local.is_ok());
    assert!(!no_remote.github.is_verified());
    match &no_remote.github {
        GitHubVerificationState::Unavailable { message } => {
            assert!(message.contains("没有 GitHub 远端"), "{message}");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    assert_eq!(no_remote.github_remote, None);

    // 添加 GitHub 远端 + mock API。
    repo.git(&["remote", "add", "origin", "https://github.com/o/r.git"]);
    let signed_for_handler = signed_sha.clone();
    let unsigned_for_handler = unsigned_sha.clone();
    let server = MockServer::start(move |req| {
        assert_eq!(
            req.header("authorization"),
            Some(format!("Bearer {TOKEN}").as_str())
        );
        assert!(!req.target.contains(TOKEN));
        let Some(sha) = req.path().strip_prefix("/repos/o/r/commits/") else {
            panic!("unexpected path {}", req.path());
        };
        if sha == signed_for_handler {
            MockResponse::json(
                200,
                verification_response(true, "valid", Some("2027-01-02T03:04:05Z")),
            )
        } else if sha == unsigned_for_handler {
            MockResponse::json(200, verification_response(false, "unverified_email", None))
        } else {
            panic!("unexpected sha {sha}");
        }
    });
    let overrides = SigningTestOverrides {
        github: Some(GitHubTestConnection {
            host: server.host(),
            token: github::SecretToken::new(TOKEN),
        }),
        ..SigningTestOverrides::default()
    };

    let signed_outcome =
        verify_commit_details_blocking(&repo.path, &signed_sha, "github.com", Some(&overrides));
    let local = signed_outcome.local.as_ref().expect("local result");
    assert_eq!(local.status, SigningStatus::Good);
    assert!(
        signed_outcome.github.is_verified(),
        "verified=true from API must map to Verified: {:?}",
        signed_outcome.github
    );
    assert!(signed_outcome.github.detail_text().contains("Verified"));
    assert_eq!(signed_outcome.github_remote.as_deref(), Some("o/r"));
    assert!(!format!("{signed_outcome:?}").contains(TOKEN));

    let unsigned_outcome =
        verify_commit_details_blocking(&repo.path, &unsigned_sha, "github.com", Some(&overrides));
    let local = unsigned_outcome.local.as_ref().expect("local result");
    assert_eq!(local.status, SigningStatus::Unsigned);
    assert!(!unsigned_outcome.github.is_verified());
    match &unsigned_outcome.github {
        GitHubVerificationState::Unverified { reason, detail } => {
            assert_eq!(reason.as_deref(), Some("unverified_email"));
            assert!(detail.contains("已验证邮箱"), "{detail}");
        }
        other => panic!("expected Unverified, got {other:?}"),
    }
    assert_eq!(server.request_count(), 2);
}

// ---------------------------------------------------------------------------
// GPUI：Commit Graph 行签名徽标（Good / Unsigned）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn commit_graph_rows_show_local_signature_badges(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("graph-badges");
    let dir = temp_dir("graph-keys");
    configure_ssh_signing(&repo, &dir);
    let signed_sha = repo.commit_signed("a.txt", "signed\n", "signed root");
    repo.git(&["config", "commit.gpgsign", "false"]);
    repo.commit_file("b.txt", "unsigned\n", "unsigned child");
    let unsigned_sha = repo.git_out(&["rev-parse", "HEAD"]);

    let session = Arc::new(CommitGraphSession::open(&repo.path).expect("open repo"));
    session
        .ensure_stream_started()
        .expect("start commit stream");
    wait_until(
        "repo stream loaded 2 commits",
        Duration::from_secs(10),
        || {
            let snap = session.session().commit_snapshot();
            snap.rows().len() == 2 && snap.is_complete()
        },
    );
    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitListPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");

    cx.update_entity(&panel, |panel, cx| {
        panel.graph_view_mut().expect("graph view").refresh(cx);
    });
    // 等待后台批量 `git log %G?` 完成（签名徽标 map 就绪）。
    let start = Instant::now();
    loop {
        cx.run_until_parked();
        let ready = cx.read(|cx| {
            panel.read(cx).graph_view().is_some_and(|view| {
                !view.signature_loading()
                    && view.signature_status_for_oid(&signed_sha) == Some(SigningStatus::Good)
                    && view.signature_status_for_oid(&unsigned_sha) == Some(SigningStatus::Unsigned)
            })
        });
        if ready {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "等待签名状态超时：{:?}",
            cx.read(|cx| panel.read(cx).graph_view().map(|view| view.signature_map()))
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // 行顺序：row 0 = 最新 unsigned child，row 1 = signed root。
    let row0 = element_label(cx, handle, "commit-row-signature-0");
    assert_eq!(row0, "签名 Unsigned", "unsigned row badge");
    let row1 = element_label(cx, handle, "commit-row-signature-1");
    assert!(
        row1.starts_with("签名 Good") && row1.contains("signing-ui@example.com"),
        "signed row badge: {row1:?}"
    );
}

// ---------------------------------------------------------------------------
// GPUI：Diff 提交详情签名徽标（Good + Unverified + reason）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn diff_commit_detail_shows_good_and_unverified_with_reason(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("detail-badges");
    let dir = temp_dir("detail-keys");
    configure_ssh_signing(&repo, &dir);
    let signed_sha = repo.commit_signed("a.txt", "signed\n", "signed root");
    repo.git(&["remote", "add", "origin", "https://github.com/o/r.git"]);

    let sha_for_handler = signed_sha.clone();
    let server = MockServer::start(move |req| {
        assert_eq!(
            req.header("authorization"),
            Some(format!("Bearer {TOKEN}").as_str())
        );
        let Some(sha) = req.path().strip_prefix("/repos/o/r/commits/") else {
            panic!("unexpected path {}", req.path());
        };
        if sha == sha_for_handler {
            MockResponse::json(200, verification_response(false, "unverified_email", None))
        } else {
            panic!("unexpected sha {sha}");
        }
    });

    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(temp_dir("detail-state"), Some(repo.path.clone())),
        });
        cx.set_global(SigningTestOverrides {
            github: Some(GitHubTestConnection {
                host: server.host(),
                token: github::SecretToken::new(TOKEN),
            }),
            ..SigningTestOverrides::default()
        });
    });

    let session = Arc::new(CommitGraphSession::open(&repo.path).expect("open repo"));
    let bridge = Arc::new(DiffBridge::new(Arc::clone(&session)));
    let entry = SessionEntry {
        session: Some(Arc::clone(&session)),
        error: None,
        diff: Some(bridge),
    };
    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        DiffPanel::with_entry(window, cx, entry)
    });
    let handle = handle.expect("window handle");
    let view_entity = cx.update(|_, cx| {
        panel
            .read(cx)
            .diff_view()
            .cloned()
            .expect("diff view attached")
    });
    let oid = git_engine::Oid::from_hex(&signed_sha).expect("oid");
    cx.update(|_, cx| {
        view_entity.update(cx, |view, cx| {
            view.select_commit(
                CommitSelection {
                    generation: 1,
                    oid,
                    base: None,
                    subject: "signed root".to_string(),
                },
                cx,
            );
        });
    });

    let start = Instant::now();
    loop {
        cx.run_until_parked();
        let ready = cx.update(|_, cx| {
            let view = view_entity.read(cx);
            !view.signature_loading()
                && view.signature().is_some()
                && !matches!(view.github_verification(), GitHubVerificationState::Loading)
        });
        if ready {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "等待提交签名验证超时"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let (local, detail, github) = cx.update(|_, cx| {
        let view = view_entity.read(cx);
        (
            view.signature().cloned().expect("signature info"),
            view.github_verification().clone(),
            view.github_remote().map(str::to_string),
        )
    });
    assert_eq!(local.status, SigningStatus::Good, "{local:?}");
    assert_eq!(github.as_deref(), Some("o/r"));
    assert!(!detail.is_verified());
    assert_eq!(
        detail.badge().map(|(label, _)| label),
        Some("Unverified"),
        "{detail:?}"
    );

    // 让后台文件列表 / patch 任务任意完成，不影响签名 strip。
    let local_badge = element_label(cx, handle, "commit-signature-badge");
    assert!(
        local_badge.starts_with("Good"),
        "local badge: {local_badge:?}"
    );
    let github_badge = element_label(cx, handle, "commit-github-verified-badge");
    assert!(
        github_badge.starts_with("Unverified"),
        "github badge: {github_badge:?}"
    );
    let detail_label = element_label(cx, handle, "commit-signature-detail");
    assert!(
        detail_label.contains("unverified_email"),
        "detail must include reason code: {detail_label:?}"
    );
    assert!(
        detail_label.contains("已验证邮箱"),
        "detail must include actionable diagnosis: {detail_label:?}"
    );
    assert!(!detail_label.contains(TOKEN));
}

// ---------------------------------------------------------------------------
// GPUI：提交面板单次 `-S` 真实 SSH 签名提交（Good）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn commit_panel_sign_override_produces_real_ssh_signed_commit(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("panel-ssh-sign");
    let dir = temp_dir("panel-ssh-keys");
    let (_, public_path, _key) = configure_ssh_signing(&repo, &dir);
    // 默认不签，提交面板单次「是 -S」才会签。
    repo.git(&["config", "commit.gpgsign", "false"]);
    repo.write("staged.txt", "hello ssh signing\n");
    repo.git(&["add", "staged.txt"]);
    let session = Arc::new(CommitGraphSession::open(&repo.path).expect("open repo"));

    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitPanel::with_session(window, cx, Arc::clone(&session))
    });
    let handle = handle.expect("window handle");
    // 等待暂存区状态加载。
    let start = Instant::now();
    loop {
        cx.update_window_entity(&panel, |panel, _window, cx| {
            if let Some(view) = panel.commit_view_mut() {
                view.poll_status(cx);
            }
        });
        let loaded = cx.read(|cx| {
            panel
                .read(cx)
                .commit_view()
                .is_some_and(|view| view.entries().is_some() && !view.staged_rows().is_empty())
        });
        if loaded {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "等待暂存区超时");
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.update_window_entity(&panel, |panel, window, cx| {
        if let Some(view) = panel.commit_view_mut() {
            view.set_message("feat: ssh signed via panel", window, cx);
            view.set_sign(Some(true), cx);
        }
    });
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(view.draft().sign, Some(true));
        assert!(view.can_submit(cx));
    });
    click(cx, handle, "commit-submit");
    let start = Instant::now();
    loop {
        cx.update_window_entity(&panel, |panel, window, cx| {
            if let Some(view) = panel.commit_view_mut() {
                view.poll_status(cx);
                view.poll_job(window, cx);
            }
        });
        let done = cx.read(|cx| {
            panel.read(cx).commit_view().is_some_and(|view| {
                !view.is_submitting()
                    && (view.last_outcome().is_some()
                        || view.failure_kind().is_some()
                        || view.error_message().is_some())
            })
        });
        if done {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "等待提交完成超时"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().expect("view");
        assert_eq!(
            view.failure_kind(),
            None,
            "SSH 签名提交不应失败：{:?}",
            view.error_message()
        );
        assert!(view.last_outcome().is_some());
    });
    let head = repo.git_out(&["rev-parse", "HEAD"]);
    let verified = signing::verify_commit(&repo.path, &head).expect("verify signed commit");
    assert_eq!(verified.status, SigningStatus::Good, "{verified:?}");
    assert!(
        verified.output.contains("Good \"git\" signature"),
        "{}",
        verified.output
    );
    assert!(
        repo.git_out(&["log", "-1", "--pretty=%s"])
            .contains("ssh signed via panel")
    );
    assert!(public_path.is_file());
    let _ = TOKEN;
}
