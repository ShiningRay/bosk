//! 灰度/冻结/yanked 回滚的真实跨进程端到端演练：
//! - 用真实 `rustc` 编译 0.1.0 / 0.2.0 桩可执行文件，走真实 CLI 进程与更新助手替换/重启；
//! - 灰度未命中：真实 CLI install-and-restart 不下载不安装，旧进程/旧目录保持 0.1.0；
//! - 灰度命中：真实升级到 0.2.0，新进程自报 0.2.0，计划 JSON 记录 rollout 决策；
//! - 冻结：真实 CLI check / download / install-and-restart 全部拒绝并输出原因，零下载零改动；
//! - yanked：真实升级到 0.2.0 后 manifest 撤版 -> 真实 CLI check 输出 rollback_required +
//!   可用备份；真实 CLI rollback 恢复到 0.1.0 并拉起旧二进制自报 0.1.0，状态历史记录原因。

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use common::{
    MockResponse, MockServer, TempDir, arch_label, compile_stub_app, make_zip, platform_label,
    read_report_version, run_version, stub_exe_name, wait_for_file,
};
use serde_json::json;
use updater::{
    ApplyReport, InstallStatus, UpdateHistoryEvent, UpdaterState, hash::sha256_bytes,
    rollout_bucket,
};

fn helper_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_bosk-updater"))
}

fn make_release_zip(bin_path: &Path, version: &str) -> Vec<u8> {
    let label = format!("bosk-{version}-{}-{}", platform_label(), arch_label());
    let entries = vec![
        (
            format!("{label}/{}", stub_exe_name()),
            fs::read(bin_path).unwrap(),
        ),
        (
            format!("{label}/version.json"),
            format!("{{\"schemaVersion\":1,\"product\":\"bosk\",\"version\":\"{version}\"}}\n")
                .into_bytes(),
        ),
        (
            format!("{label}/payload.txt"),
            format!("payload-{version}\n").into_bytes(),
        ),
    ];
    make_zip(&entries, true)
}

fn write_installed_tree(dir: &Path, stub_exe: &Path, version: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::copy(stub_exe, dir.join(stub_exe_name())).unwrap();
    fs::write(
        dir.join("version.json"),
        format!("{{\"version\":\"{version}\"}}\n"),
    )
    .unwrap();
    fs::write(dir.join("payload.txt"), format!("payload-{version}\n")).unwrap();
}

fn find_install_id(salt: &str, want_hit: bool, percentage: u8) -> String {
    for i in 0..2000 {
        let id = format!("e2e-install-{i}");
        let bucket = rollout_bucket(&id, salt);
        if (bucket < percentage) == want_hit {
            return id;
        }
    }
    panic!("failed to find install id with hit={want_hit}");
}

#[test]
fn e2e_rollout_miss_blocks_and_hit_upgrades_real_process() {
    let tmp = TempDir::new("e2e-rollout");
    let old_exe = compile_stub_app(&tmp.join("build-old"), "0.1.0", true);
    let new_exe = compile_stub_app(&tmp.join("build-new"), "0.2.0", true);
    let zip = make_release_zip(&new_exe, "0.2.0");
    let zip_sha = sha256_bytes(&zip);
    let zip_len = zip.len() as u64;
    let zip_name = format!("bosk-0.2.0-{}-{}.zip", platform_label(), arch_label());
    let salt = "e2e-rollout-salt";
    let pct = 50u8;
    let hit_id = find_install_id(salt, true, pct);
    let miss_id = find_install_id(salt, false, pct);

    let holder = Arc::new(Mutex::new(String::new()));
    let holder_in = holder.clone();
    let zip_name_c = zip_name.clone();
    let zip_sha_c = zip_sha.clone();
    let zip_c = zip.clone();
    let server = MockServer::start(move |req| match req.path() {
        "/dist/version.json" => {
            let base = holder_in.lock().unwrap().clone();
            MockResponse::json(
                200,
                json!({
                    "version": "0.2.0",
                    "notes": "e2e rollout release",
                    "rollout": {"percentage": pct, "salt": salt},
                    "artifacts": [{
                        "name": &zip_name_c,
                        "kind": "zip-portable",
                        "bytes": zip_len,
                        "sha256": zip_sha_c,
                        "url": format!("{base}/dist/{zip_name_c}")
                    }]
                })
                .to_string(),
            )
        }
        p if p == format!("/dist/{zip_name_c}") => {
            MockResponse::bytes(200, "application/zip", zip_c.clone())
        }
        _ => MockResponse::not_found(),
    });
    *holder.lock().unwrap() = server.base_url();

    // ---------- 1) 未命中灰度的真实安装 ID：真实进程调用 CLI install-and-restart ----------
    let install_miss = tmp.join("install-miss/Bosk");
    write_installed_tree(&install_miss, &old_exe, "0.1.0");
    let staging_miss = tmp.join("staging-miss");
    let cli_out_miss = tmp.join("evidence/cli-miss.json");
    let restart_miss = tmp.join("evidence/restart-miss.json");
    let status_miss = Command::new(install_miss.join(stub_exe_name()))
        .arg("--update-and-exit")
        .arg(helper_bin())
        .arg(server.url("/dist/version.json"))
        .arg(&install_miss)
        .arg(&staging_miss)
        .arg(&cli_out_miss)
        .arg(&restart_miss)
        .arg("version=0.2.0")
        .arg("--")
        .arg("--install-id")
        .arg(&miss_id)
        .status()
        .expect("run old stub for rollout miss");
    assert!(
        status_miss.success(),
        "old process should exit cleanly when rollout misses"
    );
    let cli_miss: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cli_out_miss).unwrap()).unwrap();
    let nr = cli_miss
        .get("not_in_rollout")
        .unwrap_or_else(|| panic!("expected not_in_rollout JSON, got {cli_miss}"));
    assert_eq!(nr["current"], "0.1.0");
    assert_eq!(nr["latest"], "0.2.0");
    assert_eq!(
        nr["bucket"].as_u64().unwrap(),
        rollout_bucket(&miss_id, salt) as u64
    );
    assert_eq!(nr["percentage"].as_u64().unwrap(), pct as u64);
    assert!(nr["reason"].as_str().unwrap().contains("未命中灰度比例"));
    thread::sleep(Duration::from_millis(400));
    assert!(
        !restart_miss.exists(),
        "no restart process should be launched on rollout miss"
    );
    assert_eq!(
        run_version(&install_miss.join(stub_exe_name())),
        "bosk-stub 0.1.0",
        "install dir must remain 0.1.0 when rollout misses"
    );
    assert_eq!(
        fs::read_to_string(install_miss.join("payload.txt")).unwrap(),
        "payload-0.1.0\n"
    );
    assert_eq!(server.count_path(&format!("/dist/{zip_name}")), 0);
    let st_miss = UpdaterState::load(&staging_miss.join("updater-state.json")).unwrap();
    assert_eq!(st_miss.last_check_result.as_deref(), Some("not_in_rollout"));
    assert!(st_miss.last_install.is_none());

    // ---------- 2) 命中灰度的真实安装 ID：真实升级到 0.2.0 ----------
    let install_hit = tmp.join("install-hit/Bosk");
    write_installed_tree(&install_hit, &old_exe, "0.1.0");
    let staging_hit = tmp.join("staging-hit");
    let cli_out_hit = tmp.join("evidence/cli-hit.json");
    let restart_hit = tmp.join("evidence/restart-hit.json");
    let status_hit = Command::new(install_hit.join(stub_exe_name()))
        .arg("--update-and-exit")
        .arg(helper_bin())
        .arg(server.url("/dist/version.json"))
        .arg(&install_hit)
        .arg(&staging_hit)
        .arg(&cli_out_hit)
        .arg(&restart_hit)
        .arg("version=0.2.0")
        .arg("--")
        .arg("--install-id")
        .arg(&hit_id)
        .status()
        .expect("run old stub for rollout hit");
    assert!(status_hit.success());
    wait_for_file(&restart_hit, Duration::from_secs(90));
    assert_eq!(read_report_version(&restart_hit), "0.2.0");
    assert_eq!(
        run_version(&install_hit.join(stub_exe_name())),
        "bosk-stub 0.2.0"
    );
    assert_eq!(
        fs::read_to_string(install_hit.join("payload.txt")).unwrap(),
        "payload-0.2.0\n"
    );
    assert_eq!(server.count_path(&format!("/dist/{zip_name}")), 1);
    let cli_hit: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cli_out_hit).unwrap()).unwrap();
    let plan_path = PathBuf::from(cli_hit["plan_path"].as_str().expect("scheduled plan_path"));
    let plan: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&plan_path).unwrap()).unwrap();
    assert_eq!(plan["rollout_install_id"].as_str(), Some(hit_id.as_str()));
    assert_eq!(
        plan["rollout"]["bucket"].as_u64().unwrap(),
        rollout_bucket(&hit_id, salt) as u64
    );
    assert_eq!(
        plan["rollout"]["policy"]["percentage"].as_u64(),
        Some(pct as u64)
    );
    let st_hit = UpdaterState::load(&staging_hit.join("updater-state.json")).unwrap();
    let last = st_hit.last_install.clone().expect("last_install");
    assert_eq!(last.status, InstallStatus::Succeeded);
    let backup = last.backup_path.clone().expect("backup kept");
    assert_eq!(
        run_version(&backup.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );
    assert!(
        st_hit
            .update_history
            .iter()
            .any(|h| h.event == UpdateHistoryEvent::Attempt)
    );
    assert!(
        st_hit
            .update_history
            .iter()
            .any(|h| h.event == UpdateHistoryEvent::Succeeded)
    );

    println!(
        "E2E_ROLLOUT_EVIDENCE {}",
        serde_json::to_string_pretty(&json!({
            "salt": salt,
            "percentage": pct,
            "hit_install_id": hit_id,
            "hit_bucket": rollout_bucket(&hit_id, salt),
            "miss_install_id": miss_id,
            "miss_bucket": rollout_bucket(&miss_id, salt),
            "miss_cli_outcome": nr,
            "miss_install_version_still": "bosk-stub 0.1.0",
            "hit_restarted_self_report": read_report_version(&restart_hit),
            "hit_install_version": run_version(&install_hit.join(stub_exe_name())),
            "plan_rollout_install_id": plan["rollout_install_id"],
            "zip_downloads": server.count_path(&format!("/dist/{zip_name}")),
        }))
        .unwrap()
    );
}

#[test]
fn e2e_freeze_cli_check_download_install_all_rejected() {
    let tmp = TempDir::new("e2e-freeze");
    let zip_name = format!("bosk-0.2.0-{}-{}.zip", platform_label(), arch_label());
    let zip = make_zip(
        &[(
            format!(
                "bosk-0.2.0-{}-{}/{}",
                platform_label(),
                arch_label(),
                stub_exe_name()
            ),
            b"dummy".to_vec(),
        )],
        true,
    );
    let sha = sha256_bytes(&zip);
    let len = zip.len() as u64;
    let zip_for_srv = zip.clone();
    let zip_name_c = zip_name.clone();
    let server = MockServer::start(move |req| {
        match req.path() {
        "/dist/version.json" => MockResponse::json(
            200,
            json!({
                "version": "0.2.0",
                "freeze": {"channels": ["stable"], "versions": [">=0.2.0 <0.3.0"], "reason": "周五发布冻结窗口"},
                "artifacts": [{
                    "name": zip_name_c,
                    "kind": "zip-portable",
                    "bytes": len,
                    "sha256": sha,
                    "url": format!("/dist/{zip_name_c}")
                }]
            })
            .to_string(),
        ),
        p if p == format!("/dist/{zip_name_c}") => {
            MockResponse::bytes(200, "application/zip", zip_for_srv.clone())
        }
        _ => MockResponse::not_found(),
    }
    });

    // check：真实 CLI 进程输出 frozen JSON 与原因。
    let out_check = Command::new(helper_bin())
        .arg("check")
        .arg("--endpoint")
        .arg(server.url("/dist/version.json"))
        .arg("--current-version")
        .arg("0.1.0")
        .arg("--staging-dir")
        .arg(tmp.join("staging-check"))
        .output()
        .unwrap();
    assert!(
        out_check.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_check.stderr)
    );
    let check_json: serde_json::Value = serde_json::from_slice(&out_check.stdout).unwrap();
    let frozen = check_json
        .get("frozen")
        .unwrap_or_else(|| panic!("expected frozen JSON, got {check_json}"));
    assert_eq!(frozen["latest"], "0.2.0");
    assert_eq!(frozen["current"], "0.1.0");
    assert_eq!(frozen["channel"], "stable");
    assert!(
        frozen["reason"]
            .as_str()
            .unwrap()
            .contains("周五发布冻结窗口")
    );
    assert_eq!(frozen["frozen_channels"], json!(["stable"]));
    assert_eq!(frozen["frozen_versions"], json!([">=0.2.0 <0.3.0"]));

    // download：不下载任何产物，输出同一冻结结论。
    let out_dl = Command::new(helper_bin())
        .arg("download")
        .arg("--endpoint")
        .arg(server.url("/dist/version.json"))
        .arg("--current-version")
        .arg("0.1.0")
        .arg("--staging-dir")
        .arg(tmp.join("staging-dl"))
        .output()
        .unwrap();
    assert!(
        out_dl.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_dl.stderr)
    );
    let dl_json: serde_json::Value = serde_json::from_slice(&out_dl.stdout).unwrap();
    assert!(
        dl_json.get("frozen").is_some(),
        "download outcome={dl_json}"
    );
    assert_eq!(server.count_path(&format!("/dist/{zip_name}")), 0);

    // install-and-restart：不下载不安装，安装目录原样保留。
    let install_dir = tmp.join("install/Bosk");
    fs::create_dir_all(&install_dir).unwrap();
    fs::write(install_dir.join("payload.txt"), "old-install\n").unwrap();
    let out_inst = Command::new(helper_bin())
        .arg("install-and-restart")
        .arg("--endpoint")
        .arg(server.url("/dist/version.json"))
        .arg("--current-version")
        .arg("0.1.0")
        .arg("--install-dir")
        .arg(&install_dir)
        .arg("--staging-dir")
        .arg(tmp.join("staging-install"))
        .arg("--no-restart")
        .output()
        .unwrap();
    assert!(
        out_inst.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_inst.stderr)
    );
    let inst_json: serde_json::Value = serde_json::from_slice(&out_inst.stdout).unwrap();
    assert!(
        inst_json.get("frozen").is_some(),
        "install outcome={inst_json}"
    );
    assert_eq!(server.count_path(&format!("/dist/{zip_name}")), 0);
    assert_eq!(
        fs::read_to_string(install_dir.join("payload.txt")).unwrap(),
        "old-install\n"
    );
    assert!(!install_dir.join(stub_exe_name()).exists());
    let st = UpdaterState::load(&tmp.join("staging-install/updater-state.json")).unwrap();
    assert_eq!(st.last_check_result.as_deref(), Some("frozen"));
    assert!(st.last_install.is_none());
}

#[test]
fn e2e_yanked_0_2_0_cli_check_and_rollback_restores_and_relaunches_0_1_0() {
    let tmp = TempDir::new("e2e-yanked");
    let old_exe = compile_stub_app(&tmp.join("build-old"), "0.1.0", true);
    let new_exe = compile_stub_app(&tmp.join("build-new"), "0.2.0", true);
    let zip = make_release_zip(&new_exe, "0.2.0");
    let zip_sha = sha256_bytes(&zip);
    let zip_len = zip.len() as u64;
    let zip_name = format!("bosk-0.2.0-{}-{}.zip", platform_label(), arch_label());

    let holder = Arc::new(Mutex::new(serde_json::Value::Null));
    let holder_in = holder.clone();
    let zip_name_c = zip_name.clone();
    let zip_c = zip.clone();
    let server = MockServer::start(move |req| match req.path() {
        "/dist/version.json" => {
            let body = holder_in.lock().unwrap().to_string();
            MockResponse::json(200, body)
        }
        p if p == format!("/dist/{zip_name_c}") => {
            MockResponse::bytes(200, "application/zip", zip_c.clone())
        }
        _ => MockResponse::not_found(),
    });
    let base = server.base_url();
    let normal_manifest = json!({
        "version": "0.2.0",
        "notes": "normal release",
        "artifacts": [{
            "name": &zip_name,
            "kind": "zip-portable",
            "bytes": zip_len,
            "sha256": zip_sha,
            "url": format!("{base}/dist/{zip_name}")
        }]
    });
    *holder.lock().unwrap() = normal_manifest;

    // ---------- 1) 真实跨进程升级：0.1.0 -> 0.2.0 ----------
    let install_dir = tmp.join("install/Bosk");
    write_installed_tree(&install_dir, &old_exe, "0.1.0");
    assert_eq!(
        run_version(&install_dir.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );
    let staging = tmp.join("staging");
    let cli_out = tmp.join("evidence/cli-upgrade.json");
    let restart_020 = tmp.join("evidence/restart-020.json");
    let status = Command::new(install_dir.join(stub_exe_name()))
        .arg("--update-and-exit")
        .arg(helper_bin())
        .arg(server.url("/dist/version.json"))
        .arg(&install_dir)
        .arg(&staging)
        .arg(&cli_out)
        .arg(&restart_020)
        .arg("version=0.2.0")
        .status()
        .expect("upgrade to 0.2.0");
    assert!(status.success());
    wait_for_file(&restart_020, Duration::from_secs(90));
    assert_eq!(read_report_version(&restart_020), "0.2.0");
    assert_eq!(
        run_version(&install_dir.join(stub_exe_name())),
        "bosk-stub 0.2.0"
    );
    let state_020 = UpdaterState::load(&staging.join("updater-state.json")).unwrap();
    let backup = state_020
        .last_install
        .clone()
        .expect("last_install")
        .backup_path
        .expect("backup kept for 0.1.0");
    assert_eq!(
        run_version(&backup.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );

    // ---------- 2) manifest 撤版 0.2.0（同时存在 0.2.1 也不继续升级）：CLI check 返回 rollback_required ----------
    *holder.lock().unwrap() = json!({
        "version": "0.2.1",
        "notes": "0.2.0 yanked, 0.2.1 published",
        "yanked_versions": ["0.2.0"],
        "rollback_to": "0.1.0",
        "artifacts": [{
            "name": format!("bosk-0.2.1-{}-{}.zip", platform_label(), arch_label()),
            "kind": "zip-portable",
            "bytes": 10,
            "sha256": "44".repeat(32),
            "url": format!("{base}/dist/never-downloaded-0.2.1.zip")
        }]
    });
    let check_out = Command::new(helper_bin())
        .arg("check")
        .arg("--endpoint")
        .arg(server.url("/dist/version.json"))
        .arg("--current-version")
        .arg("0.2.0")
        .arg("--staging-dir")
        .arg(&staging)
        .output()
        .unwrap();
    assert!(
        check_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&check_out.stderr)
    );
    let check_json: serde_json::Value = serde_json::from_slice(&check_out.stdout).unwrap();
    let directive = check_json
        .get("rollback_required")
        .unwrap_or_else(|| panic!("expected rollback_required JSON, got {check_json}"));
    assert_eq!(directive["current"], "0.2.0");
    assert_eq!(directive["rollback_to"], "0.1.0");
    assert_eq!(directive["action"], "backup_available");
    assert_eq!(
        directive["backup_path"].as_str().unwrap(),
        backup.to_string_lossy()
    );
    assert_eq!(directive["backup_version"], "0.1.0");
    assert!(directive["reason"].as_str().unwrap().contains("已被撤回"));
    assert!(directive["message"].as_str().unwrap().contains("回滚"));
    assert_eq!(server.count_path("/dist/never-downloaded-0.2.1.zip"), 0);

    let st_mid = UpdaterState::load(&staging.join("updater-state.json")).unwrap();
    assert_eq!(
        st_mid.last_check_result.as_deref(),
        Some("rollback_required")
    );
    let req_entry = st_mid
        .update_history
        .iter()
        .find(|h| h.event == UpdateHistoryEvent::RollbackRequested)
        .expect("rollback_requested recorded");
    assert_eq!(req_entry.from_version.as_deref(), Some("0.2.0"));
    assert_eq!(req_entry.to_version.as_deref(), Some("0.1.0"));
    assert_eq!(req_entry.backup_path.as_deref(), Some(backup.as_path()));

    // ---------- 3) 真实 CLI rollback（不带 --backup，自动用状态文件备份）恢复到 0.1.0 并重启旧版 ----------
    let restart_010 = tmp.join("evidence/restart-010.json");
    let rb_out = Command::new(helper_bin())
        .arg("rollback")
        .arg("--target")
        .arg(&install_dir)
        .arg("--staging-dir")
        .arg(&staging)
        .arg("--restart-exe")
        .arg(install_dir.join(stub_exe_name()))
        .arg("--restart-arg")
        .arg("--report-version")
        .arg("--restart-arg")
        .arg(&restart_010)
        .arg("--reason")
        .arg("0.2.0 已被撤回(yanked)")
        .output()
        .unwrap();
    assert!(
        rb_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&rb_out.stderr)
    );
    let report: ApplyReport = serde_json::from_slice(&rb_out.stdout).unwrap();
    assert_eq!(
        report.status,
        InstallStatus::Succeeded,
        "{}",
        report.message
    );
    assert_eq!(report.target_version, "0.1.0");
    assert!(report.message.contains("0.2.0 已被撤回(yanked)"));
    wait_for_file(&restart_010, Duration::from_secs(20));
    assert_eq!(
        read_report_version(&restart_010),
        "0.1.0",
        "restored old binary must self-report 0.1.0"
    );
    assert_eq!(
        run_version(&install_dir.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );
    assert_eq!(
        fs::read_to_string(install_dir.join("payload.txt")).unwrap(),
        "payload-0.1.0\n"
    );
    let vj: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(install_dir.join("version.json")).unwrap())
            .unwrap();
    assert_eq!(vj["version"].as_str(), Some("0.1.0"));
    assert!(!backup.exists(), "backup moved back into target");

    let st_final = UpdaterState::load(&staging.join("updater-state.json")).unwrap();
    assert_eq!(st_final.current_version.as_deref(), Some("0.1.0"));
    let manual = st_final
        .update_history
        .iter()
        .find(|h| h.event == UpdateHistoryEvent::ManualRollback)
        .expect("manual_rollback history recorded");
    assert_eq!(manual.from_version.as_deref(), Some("0.2.0"));
    assert_eq!(manual.to_version.as_deref(), Some("0.1.0"));
    assert!(
        manual
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("已被撤回") && r.contains("yanked")),
        "reason={:?}",
        manual.reason
    );
    let last = st_final.last_install.clone().unwrap();
    assert_eq!(last.status, InstallStatus::Succeeded);
    assert_eq!(last.target_version, "0.1.0");

    println!(
        "E2E_YANKED_ROLLBACK_EVIDENCE {}",
        serde_json::to_string_pretty(&json!({
            "upgrade_self_report": read_report_version(&restart_020),
            "yanked_check_outcome": directive,
            "rollback_report": {
                "status": format!("{:?}", report.status),
                "target_version": report.target_version,
                "message": report.message,
            },
            "restored_process_self_report": read_report_version(&restart_010),
            "restored_install_version": run_version(&install_dir.join(stub_exe_name())),
            "state_current_version": st_final.current_version,
            "history_events": st_final.update_history.iter().map(|h| format!("{:?}", h.event)).collect::<Vec<_>>(),
        }))
        .unwrap()
    );
}
