//! 端到端真进程测试（非 mock 替换逻辑）：
//! - 用真实 `rustc` 编译 0.1.0 与 0.2.0 两个原生可执行文件；
//! - 旧版本在目标安装目录真实运行（Windows 下持有 exe 映像锁），通过本地 HTTP mock server
//!   走「检查 → 流式下载 → SHA-256 + minisign 签名验签 → 派生 `bosk-updater --apply-update` 助手
//!   → 旧进程退出 → 同卷 rename 替换 → 拉起新版本 → 新版本自报 0.2.0」；
//! - 负路径覆盖：sha 不匹配拒绝并清理、要求签名但缺失签名拒绝、HTTP 404/500、
//!   新版本健康检查失败自动回滚并重新拉起旧版本（旧版本自报恢复为 0.1.0）。

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use common::{
    MockResponse, MockServer, TempDir, arch_label, compile_stub_app, make_zip, platform_label,
    read_report_version, run_version, stub_exe_name, wait_for_file,
};
use serde_json::json;
use updater::{
    ApplyReport, InstallStatus, UpdaterState,
    hash::sha256_bytes,
    signature::{minisign_public_key_text, sign_minisign_with_seed},
};

fn helper_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_bosk-updater"))
}

fn minisign_pk_single_line(seed: &[u8; 32], key_id: [u8; 8]) -> String {
    let text = minisign_public_key_text(seed, key_id);
    text.lines().nth(1).unwrap().trim().to_string()
}

fn make_release_zip(bin_path: &Path, version: &str) -> Vec<u8> {
    let label = format!("bosk-{version}-{}-{}", platform_label(), arch_label());
    let entries = vec![
        (format!("{label}/{}", stub_exe_name()), fs::read(bin_path).unwrap()),
        (
            format!("{label}/version.json"),
            format!("{{\"schemaVersion\":1,\"product\":\"bosk\",\"version\":\"{version}\",\"binarySha256\":\"\"}}\n")
                .into_bytes(),
        ),
        (
            format!("{label}/README.md"),
            b"# Bosk stub package\n".to_vec(),
        ),
        (
            format!("{label}/payload.txt"),
            format!("payload-{version}\n").into_bytes(),
        ),
    ];
    make_zip(&entries, true)
}

#[test]
fn e2e_old_running_process_upgrades_to_0_2_0_and_new_binary_self_reports() {
    let tmp = TempDir::new("e2e-upgrade");
    let old_build = tmp.join("build/old");
    let new_build = tmp.join("build/new");
    let old_exe = compile_stub_app(&old_build, "0.1.0", true);
    let new_exe = compile_stub_app(&new_build, "0.2.0", true);

    let install_dir = tmp.join("install/Bosk");
    fs::create_dir_all(&install_dir).unwrap();
    fs::copy(&old_exe, install_dir.join(stub_exe_name())).unwrap();
    fs::write(
        install_dir.join("version.json"),
        "{\"schemaVersion\":1,\"product\":\"bosk\",\"version\":\"0.1.0\"}\n",
    )
    .unwrap();
    fs::write(install_dir.join("payload.txt"), "payload-0.1.0\n").unwrap();

    // 升级前真实运行一次确认是 0.1.0。
    let before_out = run_version(&install_dir.join(stub_exe_name()));
    assert_eq!(before_out, "bosk-stub 0.1.0");

    let zip_bytes = make_release_zip(&new_exe, "0.2.0");
    let zip_sha = sha256_bytes(&zip_bytes);
    let zip_len = zip_bytes.len() as u64;
    let zip_name = format!("bosk-0.2.0-{}-{}.zip", platform_label(), arch_label());

    let seed = [0x5Au8; 32];
    let key_id = [9, 8, 7, 6, 5, 4, 3, 2];
    let minisig = sign_minisign_with_seed(&seed, key_id, &zip_bytes, true);
    let pk_single = minisign_pk_single_line(&seed, key_id);

    let holder = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let holder_c = holder.clone();
    let zip_for_srv = zip_bytes.clone();
    let minisig_for_srv = minisig.clone();
    let zip_name_c = zip_name.clone();
    let zip_sha_c = zip_sha.clone();
    let server = MockServer::start(move |req| {
        let base = holder_c.lock().unwrap().clone();
        match req.path() {
            "/dist/version.json" => MockResponse::json(
                200,
                json!({
                    "schemaVersion": 1,
                    "product": "bosk",
                    "version": "0.2.0",
                    "platform": platform_label(),
                    "arch": arch_label(),
                    "notes": "E2E real process upgrade test release",
                    "artifacts": [{
                        "name": zip_name_c,
                        "kind": "zip-portable",
                        "bytes": zip_len,
                        "sha256": zip_sha_c,
                        "url": format!("{base}/dist/{zip_name_c}"),
                        "signature_url": format!("{base}/dist/{zip_name_c}.minisig")
                    }]
                })
                .to_string(),
            ),
            p if p == format!("/dist/{zip_name_c}") => {
                MockResponse::bytes(200, "application/zip", zip_for_srv.clone())
            }
            p if p == format!("/dist/{zip_name_c}.minisig") => {
                MockResponse::text(200, minisig_for_srv.clone())
            }
            _ => MockResponse::not_found(),
        }
    });
    *holder.lock().unwrap() = server.base_url();

    let staging_dir = tmp.join("staging-localappdata-sim");
    let cli_out = tmp.join("evidence/old-cli-output.json");
    let restart_report = tmp.join("evidence/restarted-version-report.json");

    // 真实启动已安装的 0.1.0 进程（运行期间它持有目标目录里的 exe），
    // 由它显式触发 `bosk-updater install-and-restart --wait-pid <自身PID>` 后退出。
    let status = Command::new(install_dir.join(stub_exe_name()))
        .arg("--update-and-exit")
        .arg(helper_bin())
        .arg(server.url("/dist/version.json"))
        .arg(&install_dir)
        .arg(&staging_dir)
        .arg(&cli_out)
        .arg(&restart_report)
        .arg("version=0.2.0")
        .arg("--")
        .arg("--public-key")
        .arg(&pk_single)
        .arg("--require-signature")
        .status()
        .expect("run old installed binary");
    assert!(
        status.success(),
        "old process exited unsuccessfully: {status}"
    );

    // 等待助手完成并拉起新版本自报版本。
    wait_for_file(&restart_report, Duration::from_secs(90));
    let reported_version = read_report_version(&restart_report);
    let cli_json_text = fs::read_to_string(&cli_out).unwrap();
    let cli_json: serde_json::Value = serde_json::from_str(&cli_json_text).unwrap();
    let result_file = PathBuf::from(cli_json["result_file"].as_str().unwrap());
    wait_for_file(&result_file, Duration::from_secs(15));
    let report: ApplyReport =
        serde_json::from_str(&fs::read_to_string(&result_file).unwrap()).unwrap();

    assert_eq!(
        report.status,
        InstallStatus::Succeeded,
        "{}",
        report.message
    );
    assert_eq!(
        reported_version, "0.2.0",
        "restarted process must self-report 0.2.0"
    );

    // 拉起的新进程 current_exe 必须落在正式安装目录，而不是 staging。
    let restart_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&restart_report).unwrap()).unwrap();
    let new_proc_exe = PathBuf::from(restart_json["exe"].as_str().unwrap());
    assert_eq!(
        new_proc_exe.canonicalize().unwrap(),
        install_dir.join(stub_exe_name()).canonicalize().unwrap()
    );

    // 磁盘上的目标 exe 与包内容已是 0.2.0。
    assert_eq!(
        run_version(&install_dir.join(stub_exe_name())),
        "bosk-stub 0.2.0"
    );
    assert_eq!(
        fs::read_to_string(install_dir.join("payload.txt")).unwrap(),
        "payload-0.2.0\n"
    );
    let vj: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(install_dir.join("version.json")).unwrap())
            .unwrap();
    assert_eq!(vj["version"].as_str(), Some("0.2.0"));

    // 状态文件完整记录 last check / downloaded version / signature / install result。
    let state = UpdaterState::load(&staging_dir.join("updater-state.json")).unwrap();
    assert_eq!(state.last_check_result.as_deref(), Some("update_available"));
    assert_eq!(state.latest_version.as_deref(), Some("0.2.0"));
    let last_dl = state.last_download.clone().expect("last_download recorded");
    assert_eq!(last_dl.version, "0.2.0");
    assert_eq!(last_dl.sha256, zip_sha);
    assert_eq!(last_dl.signature_status, "verified");
    let last_inst = state.last_install.clone().unwrap();
    assert_eq!(last_inst.status, InstallStatus::Succeeded);
    let backup = last_inst.backup_path.expect("backup kept for rollback");
    assert_eq!(
        run_version(&backup.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );

    // HTTP 请求确实打到 mock server：manifest + zip + minisig sidecar 都真实下载过。
    assert_eq!(server.count_path("/dist/version.json"), 1);
    assert_eq!(server.count_path(&format!("/dist/{zip_name}")), 1);
    assert_eq!(server.count_path(&format!("/dist/{zip_name}.minisig")), 1);
    for r in server.requests() {
        let ua = r.header("user-agent").unwrap_or("");
        assert!(ua.starts_with("bosk-updater/"), "unexpected UA: {ua}");
    }

    println!(
        "E2E_UPGRADE_EVIDENCE {}",
        serde_json::to_string_pretty(&json!({
            "old_version_before": before_out,
            "new_version_self_reported_by_relaunched_process": reported_version,
            "relaunched_exe_path": new_proc_exe,
            "relaunched_pid": restart_json["pid"],
            "apply_report_status": format!("{:?}", report.status),
            "apply_message": report.message,
            "backup_old_binary_version": run_version(&backup.join(stub_exe_name())),
            "state_last_download_signature": last_dl.signature_status,
            "state_last_install_status": format!("{:?}", last_inst.status),
            "http_requests_paths": server.requests().iter().map(|r| r.target.clone()).collect::<Vec<_>>(),
        }))
        .unwrap()
    );
}

#[test]
fn e2e_cross_process_auto_rollback_recovers_and_relaunches_old_version() {
    let tmp = TempDir::new("e2e-rollback");
    let old_exe = compile_stub_app(&tmp.join("old"), "0.1.0", true);
    let broken_new_exe = compile_stub_app(&tmp.join("broken-new"), "0.2.0", false);

    let install_dir = tmp.join("install/Bosk");
    fs::create_dir_all(&install_dir).unwrap();
    fs::copy(&old_exe, install_dir.join(stub_exe_name())).unwrap();
    fs::write(install_dir.join("payload.txt"), "payload-0.1.0\n").unwrap();

    let zip_bytes = make_release_zip(&broken_new_exe, "0.2.0");
    let zip_sha = sha256_bytes(&zip_bytes);
    let zip_len = zip_bytes.len() as u64;
    let zip_name = format!("bosk-0.2.0-{}-{}.zip", platform_label(), arch_label());

    // 新包 sha256 正确（下载校验全过），但二进制 `--self-check` 退出码 42（坏构建），触发安装后健康检查回滚。
    let zip_for_srv = zip_bytes.clone();
    let server = MockServer::start(move |req| match req.path() {
        "/version.json" => MockResponse::json(
            200,
            json!({
                "version": "0.2.0",
                "platform": platform_label(),
                "url": format!("/{zip_name}"),
                "bytes": zip_len,
                "sha256": zip_sha
            })
            .to_string(),
        ),
        p if p == format!("/{zip_name}") => {
            MockResponse::bytes(200, "application/zip", zip_for_srv.clone())
        }
        _ => MockResponse::not_found(),
    });

    let staging_dir = tmp.join("staging");
    let cli_out = tmp.join("cli-out.json");
    let restart_report = tmp.join("post-rollback-version.json");

    let status = Command::new(install_dir.join(stub_exe_name()))
        .arg("--update-and-exit")
        .arg(helper_bin())
        .arg(server.url("/version.json"))
        .arg(&install_dir)
        .arg(&staging_dir)
        .arg(&cli_out)
        .arg(&restart_report)
        .arg("version=0.2.0")
        .status()
        .unwrap();
    assert!(
        status.success(),
        "old process should exit cleanly after spawning helper"
    );

    wait_for_file(&restart_report, Duration::from_secs(90));
    // 回滚后重新拉起的旧二进制自报 0.1.0（编译期常量，不可能来自文件伪造）。
    assert_eq!(read_report_version(&restart_report), "0.1.0");

    // 正式目录已恢复为旧版本 0.1.0。
    assert_eq!(
        run_version(&install_dir.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );
    assert_eq!(
        fs::read_to_string(install_dir.join("payload.txt")).unwrap(),
        "payload-0.1.0\n"
    );

    let state = UpdaterState::load(&staging_dir.join("updater-state.json")).unwrap();
    let inst = state.last_install.unwrap();
    assert_eq!(inst.status, InstallStatus::RolledBack);
    // 状态文件 update_history 记录尝试与自动回滚原因（健康检查退出码 42）。
    assert!(
        state
            .update_history
            .iter()
            .any(|h| h.event == updater::UpdateHistoryEvent::Attempt),
        "history must record install attempt: {:?}",
        state.update_history
    );
    let rolled_back = state
        .update_history
        .iter()
        .find(|h| h.event == updater::UpdateHistoryEvent::AutoRolledBack)
        .expect("history must record auto rollback");
    let reason = rolled_back.reason.clone().unwrap_or_default();
    assert!(
        reason.contains("健康检查失败") && reason.contains("42"),
        "rollback reason must mention health check exit 42, got: {reason}"
    );
    assert_eq!(rolled_back.from_version.as_deref(), Some("0.1.0"));
    assert_eq!(rolled_back.to_version.as_deref(), Some("0.2.0"));
    let report: ApplyReport =
        serde_json::from_str(&fs::read_to_string(inst.result_file.unwrap()).unwrap()).unwrap();
    assert_eq!(report.status, InstallStatus::RolledBack);

    println!(
        "E2E_ROLLBACK_EVIDENCE {}",
        serde_json::to_string_pretty(&json!({
            "target_version_after_rollback": run_version(&install_dir.join(stub_exe_name())),
            "relaunched_rollback_process_self_report": read_report_version(&restart_report),
            "apply_report_status": format!("{:?}", report.status),
            "apply_message": report.message,
        }))
        .unwrap()
    );
}

#[test]
fn e2e_cli_negative_paths_sha_sig_404_500() {
    let tmp = TempDir::new("e2e-neg-cli");
    let payload = b"negative path payload bytes".to_vec();
    let len = payload.len() as u64;
    let good_sha = sha256_bytes(&payload);

    let server = MockServer::start(move |req| match req.path() {
        "/sha-bad.json" => MockResponse::json(
            200,
            json!({
                "version": "0.2.0",
                "url": "/p.bin",
                "sha256": "00".repeat(32),
                "size": len
            })
            .to_string(),
        ),
        "/sig-missing.json" => MockResponse::json(
            200,
            json!({
                "version": "0.2.0",
                "url": "/p.bin",
                "sha256": good_sha,
                "size": len
            })
            .to_string(),
        ),
        "/p.bin" => MockResponse::bytes(200, "application/octet-stream", payload.clone()),
        "/err500.json" => MockResponse::server_error(),
        _ => MockResponse::not_found(),
    });

    // 只用公钥（require_signature 缺签名分支在验签前拒绝，不涉及任何私钥）。
    let pk_b64 = updater::PublicKey::parse(&updater::signature::minisign_public_key_text(
        &[5u8; 32],
        [1, 2, 3, 4, 5, 6, 7, 8],
    ))
    .unwrap()
    .raw_base64();

    // 1) sha 不匹配：真实 CLI 进程退出码非 0，staging 无残留 .part / 文件。
    let s1 = tmp.join("s-sha");
    let out1 = Command::new(helper_bin())
        .arg("download")
        .arg("--endpoint")
        .arg(server.url("/sha-bad.json"))
        .arg("--staging-dir")
        .arg(&s1)
        .output()
        .unwrap();
    assert!(!out1.status.success(), "sha mismatch must fail CLI");
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(stderr1.contains("SHA-256"), "stderr1={stderr1}");
    assert_no_files_recursive(&s1.join("downloads"));

    // 2) 要求签名但无签名（sidecar 也 404）：拒绝并清理。
    let s2 = tmp.join("s-sig");
    let out2 = Command::new(helper_bin())
        .arg("download")
        .arg("--endpoint")
        .arg(server.url("/sig-missing.json"))
        .arg("--staging-dir")
        .arg(&s2)
        .arg("--require-signature")
        .arg("--public-key")
        .arg(&pk_b64)
        .output()
        .unwrap();
    assert!(!out2.status.success(), "missing signature must fail CLI");
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(stderr2.contains("签名"), "stderr2={stderr2}");
    assert_no_files_recursive(&s2.join("downloads"));

    // 3) HTTP 404 与 500。
    let out404 = Command::new(helper_bin())
        .arg("check")
        .arg("--endpoint")
        .arg(server.url("/nope-404.json"))
        .output()
        .unwrap();
    assert_eq!(out404.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out404.stderr).contains("404"));

    let out500 = Command::new(helper_bin())
        .arg("check")
        .arg("--endpoint")
        .arg(server.url("/err500.json"))
        .output()
        .unwrap();
    assert_eq!(out500.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out500.stderr).contains("500"));
}

fn assert_no_files_recursive(dir: &Path) {
    if !dir.exists() {
        return;
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).unwrap() {
            let p = entry.unwrap().path();
            assert!(
                p.is_dir(),
                "unexpected leftover file after rejection: {}",
                p.display()
            );
            stack.push(p);
        }
    }
}
