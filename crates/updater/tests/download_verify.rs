//! 下载、SHA-256、大小/超时/取消与签名校验矩阵集成测试（真实 reqwest + 本地 mock HTTP）。

mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use common::{MockResponse, MockServer, TempDir, make_zip};
use serde_json::json;
use task_scheduler::CancelToken;
use updater::{
    Channel, CheckOutcome, SignatureStatus, Updater, UpdaterConfig, UpdaterError,
    hash::{sha256_bytes, sha256_file},
    signature::{minisign_public_key_text, sign_minisign_with_seed, sign_with_seed},
};

fn platform() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

fn sample_zip_bytes() -> Vec<u8> {
    let exe_name = if cfg!(windows) {
        "ui-workbench.exe"
    } else {
        "ui-workbench"
    };
    make_zip(
        &[
            (
                format!("bosk-0.2.0-{}/{}", platform(), exe_name),
                b"fake binary payload bytes for verification".to_vec(),
            ),
            (
                format!("bosk-0.2.0-{}/version.json", platform()),
                br#"{"version":"0.2.0"}"#.to_vec(),
            ),
        ],
        true,
    )
}

#[test]
fn download_sha_ok_progress_state_and_unsigned_recorded() {
    let tmp = TempDir::new("dl-ok");
    let zip = sample_zip_bytes();
    let sha = sha256_bytes(&zip);
    let sha_srv = sha.clone();
    let len = zip.len();

    let server = MockServer::start(move |req| match req.path() {
        "/version.json" => MockResponse::json(
            200,
            json!({
                "version": "0.2.0",
                "platform": platform(),
                "artifacts": [{
                    "name": "artifact.zip",
                    "url": "artifact.zip",
                    "bytes": len,
                    "sha256": sha_srv,
                    "kind": "zip-portable"
                }]
            })
            .to_string(),
        ),
        "/artifact.zip" => MockResponse::bytes(200, "application/zip", zip.clone()),
        _ => MockResponse::not_found(),
    });

    let cfg = UpdaterConfig {
        endpoint: server.url("/version.json"),
        current_version: Some("0.1.0".to_string()),
        staging_dir: Some(tmp.join("staging")),
        ..UpdaterConfig::default()
    };
    let up = Updater::new(cfg.clone()).unwrap();
    let u = match up.check().unwrap() {
        CheckOutcome::UpdateAvailable(u) => u,
        _ => panic!("expected update"),
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = calls.clone();
    let dl = up
        .download_with_options(
            &u,
            Some(&move |done, total| {
                calls_c.fetch_add(1, Ordering::Relaxed);
                if done > 0 {
                    assert_eq!(total, Some(len as u64));
                }
            }),
            None,
        )
        .unwrap();

    assert_eq!(dl.version, "0.2.0");
    assert_eq!(dl.sha256, sha);
    assert_eq!(dl.size, len as u64);
    assert_eq!(dl.signature_status, SignatureStatus::Unsigned);
    assert!(dl.signature_note.is_some());
    assert!(dl.artifact_path.is_file());
    assert_eq!(sha256_file(&dl.artifact_path).unwrap(), sha);
    // 无残留 .part 文件。
    assert!(!dl.artifact_path.with_extension("zip.part").exists());
    let part_sibling = dl.artifact_path.parent().unwrap().join(format!(
        "{}.part",
        dl.artifact_path.file_name().unwrap().to_string_lossy()
    ));
    assert!(!part_sibling.exists());
    assert!(calls.load(Ordering::Relaxed) >= 1);

    let st = up.state();
    let last_dl = st.last_download.unwrap();
    assert_eq!(last_dl.version, "0.2.0");
    assert_eq!(last_dl.signature_status, "unsigned");
    assert_eq!(last_dl.sha256, sha);
}

#[test]
fn sha_mismatch_and_size_mismatch_and_limits_cleanup_part() {
    let tmp = TempDir::new("dl-neg");
    let zip = sample_zip_bytes();
    let sha = sha256_bytes(&zip);
    let len = zip.len();

    let server = MockServer::start(move |req| match req.path() {
        "/bad-sha.zip" => MockResponse::bytes(200, "application/zip", zip.clone()),
        "/bad-size.zip" => MockResponse::bytes(200, "application/zip", zip.clone()),
        "/http-500.zip" => MockResponse::server_error(),
        "/slow-stream.zip" => {
            MockResponse::bytes(200, "application/octet-stream", vec![7u8; 256 * 1024])
                .with_streaming(8192, 15)
        }
        _ => MockResponse::not_found(),
    });

    // A) sha256 不匹配 → Sha256Mismatch + .part 与最终文件都清理 + 状态 last_error。
    let cfg_a = UpdaterConfig {
        endpoint: server.url("/version.json"),
        staging_dir: Some(tmp.join("a")),
        ..UpdaterConfig::default()
    };
    let up_a = Updater::new(cfg_a.clone()).unwrap();
    let ua = updater::UpdateAvailable {
        current: "0.1.0".into(),
        latest: "0.2.0".into(),
        notes: None,
        url: server.url("/bad-sha.zip"),
        sha256: "00".repeat(32),
        size: len as u64,
        channel: Channel::Stable,
        signature: None,
        signature_url: None,
        asset_name: Some("bad-sha.zip".into()),
        prerelease: false,
        rollout: None,
        min_supported_version: None,
        freeze_reason: None,
        yanked_versions: Vec::new(),
        rollback_to: None,
    };
    let err = up_a.download(&ua).unwrap_err();
    assert!(matches!(err, UpdaterError::Sha256Mismatch { .. }));
    let dl_dir_a = tmp.join("a/downloads/0.2.0");
    let entries_a: Vec<_> = std::fs::read_dir(&dl_dir_a)
        .map(|it| it.filter_map(|e| e.ok()).collect())
        .unwrap_or_default();
    assert!(
        entries_a.is_empty(),
        "staging must be clean after sha mismatch: {entries_a:?}"
    );
    assert!(up_a.state().last_download.is_none());
    assert!(up_a.state().last_error.is_some());

    // B) 大小声明不符 → SizeMismatch + 清理。
    let up_b = Updater::new(UpdaterConfig {
        staging_dir: Some(tmp.join("b")),
        ..cfg_a.clone()
    })
    .unwrap();
    let mut ub = ua.clone();
    ub.url = server.url("/bad-size.zip");
    ub.sha256 = sha.clone();
    ub.size = (len + 10) as u64;
    assert!(matches!(
        up_b.download(&ub).unwrap_err(),
        UpdaterError::SizeMismatch { .. }
    ));
    assert!(
        std::fs::read_dir(tmp.join("b/downloads/0.2.0"))
            .map(|mut it| it.next().is_none())
            .unwrap_or(true)
    );

    // C) 下载 HTTP 404 与 500 → HttpStatus 且无残留。
    let up_c = Updater::new(UpdaterConfig {
        staging_dir: Some(tmp.join("c")),
        ..cfg_a.clone()
    })
    .unwrap();
    let mut uc = ua.clone();
    uc.sha256 = sha.clone();
    uc.size = 0;
    for (path, want_status) in [("/http-500.zip", 500u16), ("/missing.zip", 404u16)] {
        uc.url = server.url(path);
        let err = up_c.download(&uc).unwrap_err();
        assert!(matches!(err, UpdaterError::HttpStatus { status, .. } if status == want_status));
    }
    assert!(
        std::fs::read_dir(tmp.join("c/downloads/0.2.0"))
            .map(|mut it| it.next().is_none())
            .unwrap_or(true)
    );

    // D) 超过 max_download_bytes（分别测有 Content-Length 与无 Content-Length 流式截断）。
    for omit_cl in [false, true] {
        let dir = if omit_cl {
            tmp.join("d2")
        } else {
            tmp.join("d1")
        };
        let up_d = Updater::new(UpdaterConfig {
            max_download_bytes: 64 * 1024,
            staging_dir: Some(dir.clone()),
            ..cfg_a.clone()
        })
        .unwrap();
        let mut ud = ua.clone();
        ud.url = server.url("/slow-stream.zip");
        ud.size = 0;
        ud.sha256 = sha.clone();
        // 无 Content-Length 时让服务端不带 Content-Length（另起一个 handler 或用请求参数区分）。
        let err = if omit_cl {
            // 使用不带 Content-Length 的专用路由地址（加 query 使路径不同也可识别，MockServer path() 忽略 query）。
            // 直接给 reqwest 发一个流式无长度请求：改走自定义 server。
            let s_nolen = MockServer::start(|_| {
                MockResponse::bytes(200, "application/octet-stream", vec![9u8; 300_000])
                    .without_content_length()
                    .with_streaming(16_384, 1)
            });
            ud.url = s_nolen.url("/stream");
            let e = up_d.download(&ud).unwrap_err();
            drop(s_nolen);
            e
        } else {
            up_d.download(&ud).unwrap_err()
        };
        assert!(
            matches!(err, UpdaterError::DownloadTooLarge { limit: 65536 }),
            "omit_cl={omit_cl}: {err}"
        );
        assert!(
            std::fs::read_dir(dir.join("downloads/0.2.0"))
                .map(|mut it| it.next().is_none())
                .unwrap_or(true)
        );
    }

    // E) 流式下载中途取消（progress 回调首次触发时取消 CancelToken）→ Cancelled + 清理。
    let up_e = Updater::new(UpdaterConfig {
        staging_dir: Some(tmp.join("e")),
        ..cfg_a
    })
    .unwrap();
    let mut ue = ua;
    ue.url = server.url("/slow-stream.zip");
    ue.size = 0;
    let token = CancelToken::new();
    let token_in_cb = token.clone();
    let cancel_cb = move |_done: u64, _total: Option<u64>| {
        token_in_cb.cancel();
    };
    let err = up_e
        .download_with_options(&ue, Some(&cancel_cb), Some(&token))
        .unwrap_err();
    assert!(matches!(err, UpdaterError::Cancelled));
    assert!(
        std::fs::read_dir(tmp.join("e/downloads/0.2.0"))
            .map(|mut it| it.next().is_none())
            .unwrap_or(true)
    );
    assert!(up_e.state().last_download.is_none());
}

#[test]
fn signature_policy_matrix_with_real_signatures() {
    let tmp = TempDir::new("sig-matrix");
    let zip = sample_zip_bytes();
    let zip_sha = sha256_bytes(&zip);
    let zip_len = zip.len() as u64;

    let seed = [77u8; 32];
    let key_id = [0xDE, 0xAD, 0xBE, 0xEF, 1, 2, 3, 4];
    let (raw_sig_b64, raw_pk_b64) = sign_with_seed(&seed, &zip);
    let sig_bytes =
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &raw_sig_b64).unwrap();
    let raw_sig_hex: String = sig_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let minisig_ed = sign_minisign_with_seed(&seed, key_id, &zip, true);
    let minisig_legacy = sign_minisign_with_seed(&seed, key_id, &zip, false);
    let minisign_pk_text = minisign_public_key_text(&seed, key_id);

    let seed_arr = [88u8; 32]; // 另一把不匹配的私钥
    let (wrong_sig_b64, _) = sign_with_seed(&seed_arr, &zip);

    let server = MockServer::start(move |req| {
        let p = req.path();
        if p == "/artifact.zip" {
            return MockResponse::bytes(200, "application/zip", zip.clone());
        }
        if p == "/artifact.zip.minisig" {
            // 测试动态内容：默认 404，由专用路径 `/implicit-minisig.zip.minisig` 提供。
            return MockResponse::not_found();
        }
        if p == "/implicit-minisig.zip" {
            return MockResponse::bytes(200, "application/zip", zip.clone());
        }
        if p == "/implicit-minisig.zip.minisig" {
            return MockResponse::text(200, minisig_ed.clone());
        }
        if p == "/implicit-sig.zip" {
            return MockResponse::bytes(200, "application/zip", zip.clone());
        }
        if p == "/implicit-sig.zip.sig" {
            return MockResponse::text(200, raw_sig_b64.clone());
        }
        if p == "/sidecar.minisig" {
            return MockResponse::text(200, minisig_legacy.clone());
        }
        if p.starts_with("/manifest/") {
            let variant = p.trim_start_matches("/manifest/");
            let mut art = json!({
                "name": format!("{variant}.zip"),
                "url": if variant.starts_with("implicit-minisig") {
                    "/implicit-minisig.zip".to_string()
                } else if variant.starts_with("implicit-sig") {
                    "/implicit-sig.zip".to_string()
                } else {
                    "/artifact.zip".to_string()
                },
                "bytes": zip_len,
                "sha256": zip_sha,
                "kind": "zip-portable"
            });
            match variant {
                "inline-b64" => art["signature"] = json!(raw_sig_b64),
                "inline-hex" => art["signature"] = json!(raw_sig_hex),
                "minisig-ed" => art["signature"] = json!(minisig_ed),
                "minisig-legacy-url" => art["signature_url"] = json!("/sidecar.minisig"),
                "minisig-url-relative" => {
                    art["signature"] = json!("sidecar.minisig");
                    // 相对 URL 相对 manifest 目录解析 → /manifest/sidecar.minisig
                }
                "wrong-sig" => art["signature"] = json!(wrong_sig_b64),
                "tampered-global" => {
                    let tampered = minisig_ed.replace("file:bosk-test", "file:evil.zip");
                    art["signature"] = json!(tampered);
                }
                "unsigned-with-sig" => art["signature"] = json!(raw_sig_b64),
                _ => {}
            }
            return MockResponse::json(
                200,
                json!({
                    "version": "0.2.0",
                    "platform": platform(),
                    "artifacts": [art]
                })
                .to_string(),
            );
        }
        MockResponse::not_found()
    });

    let run_variant = |variant: &str, require_sig: bool, pk: Option<String>| {
        let cfg = UpdaterConfig {
            endpoint: server.url(&format!("/manifest/{variant}")),
            current_version: Some("0.1.0".to_string()),
            staging_dir: Some(tmp.join(format!("{variant}-{require_sig}-{}", pk.is_some()))),
            require_signature: require_sig,
            public_key: pk,
            ..UpdaterConfig::default()
        };
        let up = Updater::new(cfg).unwrap();
        let u = match up.check().unwrap() {
            CheckOutcome::UpdateAvailable(u) => u,
            _ => panic!("expected update for {variant}"),
        };
        let result = up.download(&u);
        (up, result)
    };

    let raw_pk = Some(raw_pk_b64.clone());
    let ms_pk = Some(minisign_pk_text.clone());

    // 1) 公钥 + 正确内联 base64/hex/minisig → Verified。
    for v in ["inline-b64", "inline-hex", "minisig-ed"] {
        let (up, res) = run_variant(
            v,
            true,
            if v == "minisig-ed" {
                ms_pk.clone()
            } else {
                raw_pk.clone()
            },
        );
        let dl = res.unwrap_or_else(|e| panic!("{v} should verify: {e}"));
        assert_eq!(dl.signature_status, SignatureStatus::Verified, "{v}");
        assert!(dl.signature_info.is_some());
        assert_eq!(
            up.state().last_download.unwrap().signature_status,
            "verified"
        );
    }

    // 2) signature_url sidecar 下载 → Verified；manifest signature 为相对 .minisig 路径 → 自动转 URL → Verified。
    for v in ["minisig-legacy-url", "minisig-url-relative"] {
        let (up, res) = run_variant(v, true, ms_pk.clone());
        let dl = res.unwrap_or_else(|e| panic!("{v} should verify via URL: {e}"));
        assert_eq!(dl.signature_status, SignatureStatus::Verified, "{v}");
        assert_eq!(
            dl.signature_info.as_ref().unwrap().algorithm,
            "minisign-ed25519-legacy"
        );
        let _ = up;
    }

    // 3) 隐式 `<artifact>.minisig` / `.sig` sidecar 探测（未配置公钥时不会发探测请求）。
    {
        let (_up, res) = run_variant("implicit-minisig", true, ms_pk.clone());
        assert_eq!(res.unwrap().signature_status, SignatureStatus::Verified);
        let (_up, res2) = run_variant("implicit-sig", true, raw_pk.clone());
        assert_eq!(res2.unwrap().signature_status, SignatureStatus::Verified);
        // 未配置公钥：只请求 artifact 与 manifest，不探测 sidecar。
        let (_, res3) = run_variant("implicit-minisig", false, None);
        assert_eq!(res3.unwrap().signature_status, SignatureStatus::Unsigned);
    }

    // 4) 签名不匹配 / 全局签名篡改 → SignatureInvalid（即便 require_signature=false 也拒绝）并清理。
    for v in ["wrong-sig", "tampered-global"] {
        for req_sig in [false, true] {
            let (up, res) = run_variant(v, req_sig, raw_pk.clone());
            let err = res.unwrap_err();
            assert!(
                matches!(err, UpdaterError::SignatureInvalid(_)),
                "{v}: {err}"
            );
            assert!(up.state().last_download.is_none());
            let dir = up.config().staging_dir().join("downloads/0.2.0");
            assert!(
                std::fs::read_dir(&dir)
                    .map(|mut i| i.next().is_none())
                    .unwrap_or(true)
            );
        }
    }

    // 5) require_signature=true 但完全无签名 → SignatureMissing 并清理。
    {
        let (up, res) = run_variant("plain-unsigned", true, raw_pk.clone());
        assert!(matches!(res.unwrap_err(), UpdaterError::SignatureMissing));
        assert!(up.state().last_download.is_none());
        let dir = up.config().staging_dir().join("downloads/0.2.0");
        assert!(
            std::fs::read_dir(&dir)
                .map(|mut i| i.next().is_none())
                .unwrap_or(true)
        );
    }

    // 6) require_signature=true 且无公钥 → 在发任何 HTTP 请求前就拒绝。
    {
        let before = server.total_requests();
        let cfg = UpdaterConfig {
            endpoint: server.url("/manifest/plain-unsigned"),
            require_signature: true,
            public_key: None,
            staging_dir: Some(tmp.join("no-pk")),
            ..UpdaterConfig::default()
        };
        assert!(matches!(
            Updater::new(cfg),
            Err(UpdaterError::InvalidConfig(_))
        ));
        assert_eq!(server.total_requests(), before);
    }

    // 7) 产物附签名但未配置公钥（require_signature=false）→ UnverifiedNoKey 放行并如实记录。
    {
        let (up, res) = run_variant("unsigned-with-sig", false, None);
        let dl = res.unwrap();
        assert_eq!(dl.signature_status, SignatureStatus::UnverifiedNoKey);
        assert_eq!(
            up.state().last_download.unwrap().signature_status,
            "unverified_no_key"
        );
    }

    // 8) 下载前安装阶段会复核 sha256：修改磁盘上已下载文件后 prepare_install 拒绝。
    {
        let (_up, res) = run_variant("inline-b64", true, raw_pk);
        let dl = res.unwrap();
        std::fs::write(&dl.artifact_path, b"tampered on disk after download").unwrap();
        // 取一个存在的目标目录即可测试 prepare_install 的哈希预检。
        let target_dir = tmp.join("target-preflight-check");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::write(
            target_dir.join(if cfg!(windows) {
                "ui-workbench.exe"
            } else {
                "ui-workbench"
            }),
            b"old",
        )
        .unwrap();
        let up2 = Updater::new(UpdaterConfig {
            staging_dir: Some(tmp.join("up2-staging")),
            ..UpdaterConfig::default()
        })
        .unwrap();
        let opts = updater::InstallOptions {
            target: target_dir,
            ..updater::InstallOptions::default()
        };
        assert!(matches!(
            up2.prepare_install(&dl, &opts),
            Err(UpdaterError::Sha256Mismatch { .. })
        ));
    }
}

#[test]
fn download_timeout_on_stalled_body() {
    let tmp = TempDir::new("dl-timeout");
    let server = MockServer::start(|_| {
        // 声明 100KB，但先发 100B 后长时间不继续发送（timeout 覆盖整个请求读取）。
        MockResponse::bytes(200, "application/octet-stream", vec![1u8; 100]).with_delay_ms(1500)
    });
    let cfg = UpdaterConfig {
        endpoint: server.url("/v.json"),
        download_timeout: Duration::from_millis(300),
        request_timeout: Duration::from_millis(300),
        staging_dir: Some(tmp.join("s")),
        ..UpdaterConfig::default()
    };
    let up = Updater::new(cfg).unwrap();
    let u = updater::UpdateAvailable {
        current: "0.1.0".into(),
        latest: "0.2.0".into(),
        notes: None,
        url: server.url("/big.bin"),
        sha256: "ab".repeat(32),
        size: 0,
        channel: Channel::Stable,
        signature: None,
        signature_url: None,
        asset_name: Some("big.bin".into()),
        prerelease: false,
        rollout: None,
        min_supported_version: None,
        freeze_reason: None,
        yanked_versions: Vec::new(),
        rollback_to: None,
    };
    let err = up.download(&u).unwrap_err();
    assert!(
        matches!(err, UpdaterError::Timeout { .. }),
        "expected timeout, got {err}"
    );
    assert!(
        std::fs::read_dir(tmp.join("s/downloads/0.2.0"))
            .map(|mut i| i.next().is_none())
            .unwrap_or(true)
    );
}
