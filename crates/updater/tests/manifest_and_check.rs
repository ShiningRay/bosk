//! 更新检查与 manifest 解析集成测试：全部使用真实 reqwest 请求 `127.0.0.1` 本地 mock HTTP server。

mod common;

use std::time::Duration;

use common::{MockResponse, MockServer, TempDir};
use serde_json::json;
use updater::{Channel, CheckOutcome, Updater, UpdaterConfig, UpdaterError};

fn current_target_platform() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

#[test]
fn version_json_40_shape_relative_url_and_up_to_date() {
    let tmp = TempDir::new("v40");
    let asset_name = format!(
        "bosk-0.2.0-{}-{}.zip",
        current_target_platform(),
        UpdaterConfig::default().arch_name()
    );
    let expected_sha = "ab".repeat(32);
    let server = MockServer::start({
        let asset_name = asset_name.clone();
        let expected_sha = expected_sha.clone();
        move |req| {
            match req.path() {
            "/dist/version.json" => MockResponse::json(
                200,
                json!({
                    "schemaVersion": 1,
                    "product": "bosk",
                    "packageName": "ui-workbench",
                    "version": "0.2.0",
                    "platform": current_target_platform(),
                    "arch": UpdaterConfig::default().arch_name(),
                    "signed": false,
                    "artifacts": [
                        {"name": asset_name, "kind": "zip-portable", "bytes": 123456, "sha256": expected_sha, "signed": false},
                        {"name": "bosk-0.2.0.msi", "kind": "msi-wix", "bytes": 200000, "sha256": "cd".repeat(32)}
                    ]
                })
                .to_string(),
            ),
            _ => MockResponse::not_found(),
        }
        }
    });

    let cfg = UpdaterConfig {
        endpoint: server.url("/dist/version.json"),
        staging_dir: Some(tmp.join("staging")),
        channel: Channel::Stable,
        ..UpdaterConfig::default()
    };
    let updater = Updater::new(cfg).unwrap();
    let outcome = updater.check().unwrap();
    let u = match outcome {
        CheckOutcome::UpdateAvailable(u) => u,
        CheckOutcome::UpToDate => panic!("expected UpdateAvailable"),
        other => panic!("expected UpdateAvailable, got {other:?}"),
    };
    assert_eq!(u.current, env!("CARGO_PKG_VERSION"));
    assert_eq!(u.latest, "0.2.0");
    assert_eq!(u.sha256, expected_sha);
    assert_eq!(u.size, 123456);
    assert_eq!(u.channel, Channel::Stable);
    assert_eq!(u.asset_name.as_deref(), Some(asset_name.as_str()));
    assert_eq!(u.url, server.url(&format!("/dist/{asset_name}")));

    let st = updater.state();
    assert_eq!(st.last_check_result.as_deref(), Some("update_available"));
    assert_eq!(st.latest_version.as_deref(), Some("0.2.0"));
    assert!(st.last_check_at_unix.is_some());

    // UpToDate：版本相同或更低（且当前版本已最新时不因远端缺本平台产物而报错）。
    for remote_ver in ["0.1.0", "0.0.9"] {
        let srv = MockServer::start(move |_| {
            MockResponse::json(
                200,
                json!({"version": remote_ver, "platform": "unknown-os", "artifacts": []})
                    .to_string(),
            )
        });
        let ucfg = UpdaterConfig {
            endpoint: srv.url("/version.json"),
            staging_dir: Some(tmp.join("staging-uptodate")),
            current_version: Some("0.1.0".to_string()),
            ..UpdaterConfig::default()
        };
        let up = Updater::new(ucfg).unwrap();
        assert_eq!(up.check().unwrap(), CheckOutcome::UpToDate);
        assert_eq!(up.state().last_check_result.as_deref(), Some("up_to_date"));
    }
}

#[test]
fn github_releases_channel_filter_and_sha_sources() {
    let tmp = TempDir::new("gh-rel");
    let sha_020 = "11".repeat(32);
    let sha_beta = "22".repeat(32);
    let target_label = format!(
        "{}-{}",
        current_target_platform(),
        UpdaterConfig::default().arch_name()
    );
    let zip_020_name = format!("bosk-0.2.0-{target_label}.zip");
    let zip_beta_name = format!("bosk-0.3.0-beta.1-{target_label}.zip");

    let holder = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let holder_in = holder.clone();
    let zip_020_c = zip_020_name.clone();
    let zip_beta_c = zip_beta_name.clone();
    let sha_020_c = sha_020.clone();
    let server = MockServer::start(move |req| {
        let base = holder_in.lock().unwrap().clone();
        match req.path() {
            "/repos/ShiningRay/bosk/releases" => MockResponse::json(
                200,
                json!([
                    {
                        "tag_name": "v0.9.0",
                        "draft": true,
                        "prerelease": false,
                        "body": "draft release must be ignored",
                        "assets": [{"name": "draft.zip", "browser_download_url": format!("{base}/draft.zip"), "size": 1, "digest": format!("sha256:{}", "ff".repeat(32))}]
                    },
                    {
                        "tag_name": "v0.3.0-beta.1",
                        "draft": false,
                        "prerelease": true,
                        "body": "beta release notes",
                        "assets": [
                            {"name": zip_beta_c, "browser_download_url": format!("{base}/beta.zip"), "size": 300, "digest": format!("sha256:{}", "22".repeat(32))}
                        ]
                    },
                    {
                        "tag_name": "v0.2.0",
                        "draft": false,
                        "prerelease": false,
                        "body": "stable 0.2.0 notes",
                        "assets": [
                            {"name": format!("{zip_020_c}.msi"), "browser_download_url": format!("{base}/a.msi"), "size": 10, "digest": format!("sha256:{}", "ee".repeat(32))},
                            {"name": zip_020_c, "browser_download_url": format!("{base}/stable.zip"), "size": 4096},
                            {"name": format!("{zip_020_c}.minisig"), "browser_download_url": format!("{base}/stable.zip.minisig"), "size": 200},
                            {"name": "SHA256SUMS", "browser_download_url": format!("{base}/SHA256SUMS"), "size": 200}
                        ]
                    }
                ])
                .to_string(),
            ),
            "/SHA256SUMS" => MockResponse::text(200, format!("{sha_020_c}  {zip_020_name}\n")),
            _ => MockResponse::not_found(),
        }
    });
    *holder.lock().unwrap() = server.base_url();

    // Stable channel：过滤 draft 与 prerelease，选 0.2.0，走 SHA256SUMS 拿 sha256，签名 URL 指向 .minisig 资产。
    let cfg_stable = UpdaterConfig {
        endpoint: server.url("/repos/ShiningRay/bosk/releases"),
        current_version: Some("0.1.0".to_string()),
        channel: Channel::Stable,
        staging_dir: Some(tmp.join("stable")),
        ..UpdaterConfig::default()
    };
    let u = Updater::new(cfg_stable).unwrap();
    let u_stable = match u.check().unwrap() {
        CheckOutcome::UpdateAvailable(u) => u,
        CheckOutcome::UpToDate => panic!("expected stable update"),
        other => panic!("expected stable update, got {other:?}"),
    };
    assert_eq!(u_stable.latest, "0.2.0");
    assert_eq!(u_stable.sha256, sha_020);
    assert_eq!(u_stable.notes.as_deref(), Some("stable 0.2.0 notes"));
    assert!(u_stable.url.ends_with("/stable.zip"));
    assert!(
        u_stable
            .signature_url
            .as_deref()
            .is_some_and(|s| s.ends_with(".minisig"))
    );
    assert!(!u_stable.prerelease);
    assert_eq!(server.count_path("/SHA256SUMS"), 1);
    assert_eq!(server.count_path("/stable.zip"), 0);

    // Beta channel：接受 prerelease，选 0.3.0-beta.1（digest 提供 sha256，不额外请求 SHA256SUMS）。
    let cfg_beta = UpdaterConfig {
        endpoint: server.url("/repos/ShiningRay/bosk/releases"),
        current_version: Some("0.1.0".to_string()),
        channel: Channel::Beta,
        staging_dir: Some(tmp.join("beta")),
        ..UpdaterConfig::default()
    };
    let ub = Updater::new(cfg_beta).unwrap();
    match ub.check().unwrap() {
        CheckOutcome::UpdateAvailable(u) => {
            assert_eq!(u.latest, "0.3.0-beta.1");
            assert_eq!(u.sha256, sha_beta);
            assert!(u.prerelease);
            assert_eq!(u.channel, Channel::Beta);
        }
        CheckOutcome::UpToDate => panic!("beta should offer prerelease"),
        other => panic!("beta should offer prerelease, got {other:?}"),
    }
    assert_eq!(server.count_path("/beta.zip"), 0);
    assert_eq!(server.count_path("/SHA256SUMS"), 1);
}

#[test]
fn settings_json_update_keys_drive_channel_and_endpoint() {
    let tmp = TempDir::new("settings-json");
    let sha = "ab".repeat(32);
    let server = MockServer::start(move |req| match req.path() {
        "/beta-feed/version.json" => MockResponse::json(
            200,
            json!({
                "version": "0.2.0-beta.1",
                "channel": "beta",
                "platform": current_target_platform(),
                "url": "https://example.invalid/bosk-beta.zip",
                "sha256": sha
            })
            .to_string(),
        ),
        _ => MockResponse::not_found(),
    });

    let settings_path = tmp.join("settings.json");
    std::fs::write(
        &settings_path,
        r#"{"general.auto_prune": true, "general.default_branch_name": "main"}"#,
    )
    .unwrap();

    updater::set_update_setting_value(&settings_path, updater::keys::UPDATE_CHANNEL, json!("beta"))
        .unwrap();
    updater::set_update_setting_value(
        &settings_path,
        updater::keys::UPDATE_ENDPOINT,
        json!(server.url("/beta-feed/version.json")),
    )
    .unwrap();

    let mut cfg = UpdaterConfig::from_settings_file(&settings_path).unwrap();
    assert_eq!(cfg.channel, Channel::Beta);
    cfg.current_version = Some("0.1.0".to_string());
    cfg.staging_dir = Some(tmp.join("staging-from-settings"));

    let up = Updater::new(cfg).unwrap();
    match up.check().unwrap() {
        CheckOutcome::UpdateAvailable(u) => {
            assert_eq!(u.latest, "0.2.0-beta.1");
            assert_eq!(u.channel, Channel::Beta);
            assert!(u.prerelease);
        }
        CheckOutcome::UpToDate => panic!("expected beta prerelease from settings channel=beta"),
        other => panic!("expected beta prerelease, got {other:?}"),
    }

    // check 只写 updater-state.json，不改写 settings.json 或其他既有键。
    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(raw["general.auto_prune"], json!(true));
    assert_eq!(raw["general.default_branch_name"], json!("main"));
    assert_eq!(raw["update.channel"], json!("beta"));
}

#[test]
fn github_digest_and_sha256_sidecar_and_missing_sha_rejected() {
    let tmp = TempDir::new("gh-digest");
    let platform = current_target_platform();
    let arch = UpdaterConfig::default().arch_name();
    let zip_name = format!("bosk-0.2.0-{platform}-{arch}.zip");
    let sha = "ab".repeat(32);

    // A) asset digest: sha256:... 直接可用（不需要 sidecar 请求）。
    let sha_in = sha.clone();
    let zip_name_a = zip_name.clone();
    let server = MockServer::start(move |req| match req.path() {
        "/rel" => MockResponse::json(
            200,
            json!({
                "tag_name": "v0.2.0",
                "prerelease": false,
                "draft": false,
                "assets": [{
                    "name": zip_name_a,
                    "browser_download_url": "https://example.invalid/dummy.zip",
                    "size": 50,
                    "digest": format!("sha256:{sha_in}")
                }]
            })
            .to_string(),
        ),
        _ => MockResponse::not_found(),
    });
    let cfg = UpdaterConfig {
        endpoint: server.url("/rel"),
        current_version: Some("0.1.0".to_string()),
        staging_dir: Some(tmp.join("a")),
        ..UpdaterConfig::default()
    };
    let u = Updater::new(cfg).unwrap();
    assert!(matches!(
        u.check().unwrap(),
        CheckOutcome::UpdateAvailable(u) if u.sha256 == sha
    ));
    assert_eq!(server.total_requests(), 1, "digest present: only one GET");

    // B) `<asset>.sha256` 资产提供 sha256。
    let holder_b = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let hb_c = holder_b.clone();
    let zip_name_b = zip_name.clone();
    let srv2 = MockServer::start(move |req| match req.path() {
        "/rel" => {
            let base = hb_c.lock().unwrap().clone();
            MockResponse::json(
                200,
                json!({
                    "tag_name": "v0.2.0",
                    "assets": [
                        {"name": zip_name_b, "browser_download_url": format!("{base}/z.zip"), "size": 10},
                        {"name": format!("{zip_name_b}.sha256"), "browser_download_url": format!("{base}/z.sha256"), "size": 80}
                    ]
                })
                .to_string(),
            )
        }
        "/z.sha256" => MockResponse::text(200, format!("{}  z.zip\n", "cd".repeat(32))),
        _ => MockResponse::not_found(),
    });
    *holder_b.lock().unwrap() = srv2.base_url();
    let cfg2 = UpdaterConfig {
        endpoint: srv2.url("/rel"),
        current_version: Some("0.1.0".to_string()),
        staging_dir: Some(tmp.join("b")),
        ..UpdaterConfig::default()
    };
    let u2 = Updater::new(cfg2).unwrap();
    assert!(
        matches!(u2.check().unwrap(), CheckOutcome::UpdateAvailable(u) if u.sha256 == "cd".repeat(32))
    );

    // C) 完全无 sha256 来源（隐式 .sha256 sidecar 也 404）→ MissingSha256 拒绝。
    let zip_name_c = zip_name.clone();
    let srv_missing = MockServer::start(move |req| match req.path() {
        "/version.json" => MockResponse::json(
            200,
            json!({
                "version": "0.2.0",
                "platform": current_target_platform(),
                "artifacts": [{"name": zip_name_c, "bytes": 100}]
            })
            .to_string(),
        ),
        _ => MockResponse::not_found(),
    });
    let cfg3 = UpdaterConfig {
        endpoint: srv_missing.url("/version.json"),
        current_version: Some("0.1.0".to_string()),
        staging_dir: Some(tmp.join("c")),
        ..UpdaterConfig::default()
    };
    let u3 = Updater::new(cfg3).unwrap();
    assert!(matches!(
        u3.check(),
        Err(UpdaterError::MissingSha256 { .. })
    ));
}

#[test]
fn multi_platform_artifacts_map_and_platform_selection() {
    let sha = "12".repeat(32);
    let manifest = json!({
        "version": "2.0.0",
        "channel": "stable",
        "notes": "multi platform notes",
        "artifacts": {
            "windows-x86_64": {"url": "https://example.com/bosk-win-x64.zip", "sha256": sha, "size": 100},
            "windows-arm64": {"url": "https://example.com/bosk-win-arm64.zip", "sha256": sha, "size": 100},
            "macos-arm64": {"url": "https://example.com/bosk-mac-arm64.zip", "sha256": sha, "size": 100},
            "macos-x86_64": {"url": "https://example.com/bosk-mac-x64.zip", "sha256": sha, "size": 100},
            "linux-x86_64": {"url": "https://example.com/bosk-linux-x64.tar.gz", "sha256": sha, "size": 100}
        }
    });

    let cases = [
        ("windows", "x86_64", "bosk-win-x64.zip"),
        ("windows", "arm64", "bosk-win-arm64.zip"),
        ("macos", "arm64", "bosk-mac-arm64.zip"),
        ("macos", "x86_64", "bosk-mac-x64.zip"),
        ("linux", "x86_64", "bosk-linux-x64.tar.gz"),
    ];
    for (plat, arch, expect_name) in cases {
        let cfg = UpdaterConfig {
            current_version: Some("1.0.0".to_string()),
            platform: Some(plat.to_string()),
            arch: Some(arch.to_string()),
            ..UpdaterConfig::default()
        };
        let outcome = updater::parse_manifest_value_for_check(
            &manifest,
            "https://example.com/manifest/version.json",
            &cfg,
        )
        .unwrap();
        match outcome {
            CheckOutcome::UpdateAvailable(u) => {
                assert!(
                    u.url.ends_with(expect_name),
                    "got {} for {plat}-{arch}",
                    u.url
                );
            }
            CheckOutcome::UpToDate => panic!("expected update for {plat}-{arch}"),
            other => panic!("expected update for {plat}-{arch}, got {other:?}"),
        }
    }

    // 最高版本没有目标平台产物 -> NoCompatibleArtifact（不悄悄退回低版本）。
    let partial = json!({
        "version": "3.0.0",
        "artifacts": [{"name": "bosk-3.0.0-windows-x86_64.zip", "url": "https://example.com/w.zip", "sha256": sha}]
    });
    let cfg_linux = UpdaterConfig {
        current_version: Some("1.0.0".to_string()),
        platform: Some("linux".to_string()),
        arch: Some("x86_64".to_string()),
        ..UpdaterConfig::default()
    };
    assert!(matches!(
        updater::parse_manifest_value_for_check(
            &partial,
            "https://example.com/version.json",
            &cfg_linux
        ),
        Err(UpdaterError::NoCompatibleArtifact { .. })
    ));
}

#[test]
fn http_errors_timeout_size_limit_insecure_and_token_scope() {
    let tmp = TempDir::new("http-errs");

    let server = MockServer::start(|req| match req.path() {
        "/404" => MockResponse::not_found(),
        "/500" => MockResponse::server_error(),
        "/bad-json" => MockResponse::json(200, "{not json"),
        "/no-ver" => MockResponse::json(200, r#"{"foo":"bar"}"#),
        "/slow" => MockResponse::json(200, r#"{"version":"0.2.0"}"#).with_delay_ms(1500),
        "/big" => MockResponse::json(200, " ".repeat(8192)),
        _ => MockResponse::not_found(),
    });

    let check_err = |path: &str, tweak: &dyn Fn(&mut UpdaterConfig)| {
        let mut cfg = UpdaterConfig {
            endpoint: server.url(path),
            current_version: Some("0.1.0".to_string()),
            staging_dir: Some(tmp.join("st")),
            ..UpdaterConfig::default()
        };
        tweak(&mut cfg);
        let up = Updater::new(cfg).unwrap();
        up.check().expect_err("expected error")
    };

    assert!(matches!(
        check_err("/404", &|_| {}),
        UpdaterError::HttpStatus { status: 404, .. }
    ));
    assert!(matches!(
        check_err("/500", &|_| {}),
        UpdaterError::HttpStatus { status: 500, .. }
    ));
    assert!(matches!(
        check_err("/bad-json", &|_| {}),
        UpdaterError::InvalidManifest(_)
    ));
    assert!(matches!(
        check_err("/no-ver", &|_| {}),
        UpdaterError::InvalidManifest(_)
    ));
    assert!(matches!(
        check_err("/slow", &|c| c.request_timeout = Duration::from_millis(250)),
        UpdaterError::Timeout { .. }
    ));
    assert!(matches!(
        check_err("/big", &|c| c.max_manifest_bytes = 512),
        UpdaterError::ResponseTooLarge { limit: 512, .. }
    ));

    // 错误写入状态文件，且错误消息不含 URL query 中的凭据。
    let stateful = UpdaterConfig {
        endpoint: server.url("/500?token=supersecretqueryvalue"),
        current_version: Some("0.1.0".to_string()),
        staging_dir: Some(tmp.join("state-check")),
        ..UpdaterConfig::default()
    };
    let up_s = Updater::new(stateful).unwrap();
    let err = up_s.check().unwrap_err();
    assert!(!err.to_string().contains("supersecretqueryvalue"));
    let st = up_s.state();
    assert_eq!(st.last_check_result.as_deref(), Some("error"));
    assert!(st.last_error.is_some());

    // 非回环明文 HTTP 在 Updater::new 阶段即拒绝（零网络请求）。
    let before = server.total_requests();
    let insecure = UpdaterConfig {
        endpoint: "http://192.0.2.1/version.json".to_string(),
        ..UpdaterConfig::default()
    };
    assert!(matches!(
        Updater::new(insecure),
        Err(UpdaterError::InsecureUrl(_))
    ));
    assert_eq!(server.total_requests(), before);

    // token 只发往与 endpoint 同 host+port 的请求：localhost endpoint 带 token，下载 127.0.0.1 不带。
    let seen_auth_download = std::sync::Arc::new(std::sync::Mutex::new(None::<bool>));
    let seen_dl = seen_auth_download.clone();
    let dl_server = MockServer::start(move |req| {
        *seen_dl.lock().unwrap() = Some(req.header("authorization").is_some());
        MockResponse::bytes(200, "application/octet-stream", vec![1, 2, 3])
    });
    let dl_url = dl_server.url("/artifact.bin");
    let ep_server = MockServer::start(move |_req| {
        MockResponse::json(
            200,
            json!({
                "version": "0.2.0",
                "platform": current_target_platform(),
                "url": dl_url,
                "sha256": updater::hash::sha256_bytes(&[1, 2, 3]),
                "size": 3
            })
            .to_string(),
        )
    });
    let ep_localhost = format!("http://localhost:{}/manifest", ep_server.port());
    let cfg_tok = UpdaterConfig {
        endpoint: ep_localhost,
        current_version: Some("0.1.0".to_string()),
        staging_dir: Some(tmp.join("tok")),
        bearer_token: Some("ghp_testtoken_123".to_string()),
        ..UpdaterConfig::default()
    };
    let up_tok = Updater::new(cfg_tok).unwrap();
    let u_tok = match up_tok.check().unwrap() {
        CheckOutcome::UpdateAvailable(u) => u,
        CheckOutcome::UpToDate => panic!("expected update for token test"),
        other => panic!("expected update for token test, got {other:?}"),
    };
    let dl = up_tok.download(&u_tok).unwrap();
    assert_eq!(dl.size, 3);
    assert_eq!(*seen_auth_download.lock().unwrap(), Some(false));
    let authed = ep_server
        .requests()
        .iter()
        .filter(|r| r.header("authorization") == Some("Bearer ghp_testtoken_123"))
        .count();
    assert_eq!(
        authed, 1,
        "manifest request on localhost should carry bearer token once"
    );

    let dbg = format!("{:?}", up_tok.config());
    assert!(!dbg.contains("ghp_testtoken_123"));
}
