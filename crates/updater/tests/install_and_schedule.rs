//! 安装预检/同步替换/健康检查失败自动回滚/手动回滚/`.app` 布局与 task-scheduler 定时检查集成测试。

mod common;

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use common::{
    MockResponse, MockServer, TempDir, compile_stub_app, make_zip, run_version, stub_exe_name,
    wait_for_file,
};
use serde_json::json;
use task_scheduler::{Outcome, Priority, Scheduler};
use updater::{
    ApplyReport, InstallOptions, InstallStatus, TargetKind, UpdateEvent, Updater, UpdaterConfig,
    hash::sha256_bytes,
};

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

fn build_bundle_zip(stub_exe: &Path, version: &str) -> (Vec<u8>, String) {
    let folder = format!(
        "bosk-{version}-{}-{}",
        updater::UpdaterConfig::default().platform_name(),
        updater::UpdaterConfig::default().arch_name()
    );
    let entries = vec![
        (
            format!("{folder}/{}", stub_exe_name()),
            fs::read(stub_exe).unwrap(),
        ),
        (
            format!("{folder}/version.json"),
            format!("{{\"version\":\"{version}\"}}\n").into_bytes(),
        ),
        (
            format!("{folder}/payload.txt"),
            format!("payload-{version}\n").into_bytes(),
        ),
    ];
    let zip = make_zip(&entries, true);
    let name = format!("{folder}.zip");
    (zip, name)
}

fn serve_manifest_and_zip(zip: Vec<u8>, asset_name: String) -> MockServer {
    let sha = sha256_bytes(&zip);
    let len = zip.len() as u64;
    MockServer::start(move |req| match req.path() {
        "/version.json" => MockResponse::json(
            200,
            json!({
                "version": "0.2.0",
                "notes": "install test release",
                "artifacts": [{
                    "name": asset_name,
                    "bytes": len,
                    "sha256": sha,
                    "kind": "zip-portable"
                }]
            })
            .to_string(),
        ),
        p if p == format!("/{asset_name}") => {
            MockResponse::bytes(200, "application/zip", zip.clone())
        }
        _ => MockResponse::not_found(),
    })
}

fn download_020(
    updater_cfg_base: UpdaterConfig,
    server: &MockServer,
) -> (Updater, updater::DownloadedUpdate) {
    let cfg = UpdaterConfig {
        endpoint: server.url("/version.json"),
        current_version: Some("0.1.0".to_string()),
        ..updater_cfg_base
    };
    let up = Updater::new(cfg).unwrap();
    let u = match up.check().unwrap() {
        updater::CheckOutcome::UpdateAvailable(u) => u,
        _ => panic!("expected update"),
    };
    let dl = up.download(&u).unwrap();
    (up, dl)
}

#[test]
fn apply_now_swaps_directory_preserves_backup_and_manual_rollback() {
    let tmp = TempDir::new("apply-swap");
    let old_stub = compile_stub_app(&tmp.join("build-old"), "0.1.0", true);
    let new_stub = compile_stub_app(&tmp.join("build-new"), "0.2.0", true);

    let install_dir = tmp.join("install/Bosk");
    write_installed_tree(&install_dir, &old_stub, "0.1.0");
    assert_eq!(
        run_version(&install_dir.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );

    let (zip, asset_name) = build_bundle_zip(&new_stub, "0.2.0");
    let server = serve_manifest_and_zip(zip, asset_name);
    let (up, dl) = download_020(
        UpdaterConfig {
            staging_dir: Some(tmp.join("staging")),
            ..UpdaterConfig::default()
        },
        &server,
    );

    // 尚未调用安装前，正式安装目录保持 0.1.0。
    assert_eq!(
        run_version(&install_dir.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );
    assert_eq!(
        up.state().last_install.as_ref().map(|i| i.status),
        None,
        "download alone must not schedule/install"
    );

    let opts = InstallOptions {
        target: install_dir.clone(),
        previous_version: Some("0.1.0".to_string()),
        verify_args: Some(vec!["--self-check".to_string()]),
        verify_expect_substring: Some("version=0.2.0".to_string()),
        ..InstallOptions::default()
    };
    let report: ApplyReport = up.apply_now(&dl, &opts).unwrap();
    assert_eq!(
        report.status,
        InstallStatus::Succeeded,
        "{}",
        report.message
    );
    assert_eq!(
        run_version(&install_dir.join(stub_exe_name())),
        "bosk-stub 0.2.0"
    );
    assert_eq!(
        fs::read_to_string(install_dir.join("payload.txt")).unwrap(),
        "payload-0.2.0\n"
    );

    // 备份目录保留旧版本且二进制仍是真实可运行的 0.1.0。
    let backup = report.backup_path.clone().expect("backup kept");
    assert!(backup.is_dir());
    assert_eq!(
        run_version(&backup.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );

    let st = up.state();
    let rec = st.last_install.clone().unwrap();
    assert_eq!(rec.status, InstallStatus::Succeeded);
    assert_eq!(rec.target_version, "0.2.0");
    assert_eq!(st.current_version.as_deref(), Some("0.2.0"));

    // 结果 JSON 落盘可读。
    let disk_report: ApplyReport =
        serde_json::from_str(&fs::read_to_string(&report.result_file).unwrap()).unwrap();
    assert_eq!(disk_report.status, InstallStatus::Succeeded);

    // 显式手动回滚到保留的备份，并拉起旧版本自报版本号到 proof 文件。
    let rollback_proof = tmp.join("manual-rollback-proof.json");
    let rollback_report = up
        .rollback(
            &backup,
            &install_dir,
            Some(&install_dir.join(stub_exe_name())),
            &[
                "--report-version".to_string(),
                rollback_proof.to_string_lossy().into_owned(),
            ],
        )
        .unwrap();
    assert_eq!(rollback_report.status, InstallStatus::Succeeded);
    wait_for_file(&rollback_proof, Duration::from_secs(10));
    assert_eq!(
        common::read_report_version(&rollback_proof),
        "0.1.0",
        "rolled-back relaunched binary must self-report 0.1.0"
    );
    assert_eq!(
        run_version(&install_dir.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );
}

#[test]
fn preflight_and_healthcheck_failure_auto_rollback_and_wait_timeout() {
    let tmp = TempDir::new("rollback-tests");
    let old_stub = compile_stub_app(&tmp.join("build-old"), "0.1.0", true);
    let broken_stub = compile_stub_app(&tmp.join("build-broken"), "0.2.0", false);

    // A) 预检失败：包内无主程序 → 不动现有安装。
    let install_dir_a = tmp.join("install-a/Bosk");
    write_installed_tree(&install_dir_a, &old_stub, "0.1.0");
    let bad_zip = make_zip(&[("readme-only.txt".into(), b"no exe".to_vec())], false);
    let bad_sha = sha256_bytes(&bad_zip);
    let bad_len = bad_zip.len() as u64;
    let srv_bad = MockServer::start(move |req| {
        match req.path() {
        "/v.json" => MockResponse::json(
            200,
            json!({"version":"0.2.0","platform": updater::UpdaterConfig::default().platform_name(),"url":"/bad.zip","sha256":bad_sha,"size":bad_len})
                .to_string(),
        ),
        "/bad.zip" => MockResponse::bytes(200, "application/zip", bad_zip.clone()),
        _ => MockResponse::not_found(),
    }
    });
    let up_a = Updater::new(UpdaterConfig {
        endpoint: srv_bad.url("/v.json"),
        staging_dir: Some(tmp.join("staging-a")),
        ..UpdaterConfig::default()
    })
    .unwrap();
    let dl_a = up_a.check_and_download().unwrap().unwrap();
    assert!(
        up_a.prepare_install(
            &dl_a,
            &InstallOptions {
                target: install_dir_a.clone(),
                ..InstallOptions::default()
            }
        )
        .is_err()
    );
    assert_eq!(
        run_version(&install_dir_a.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );

    // B) 健康检查失败（0.2.0 自检查返回 42）→ 自动从备份恢复 0.1.0，并拉起旧版本自报 0.1.0。
    let install_dir_b = tmp.join("install-b/Bosk");
    write_installed_tree(&install_dir_b, &old_stub, "0.1.0");
    let (zip_b, name_b) = build_bundle_zip(&broken_stub, "0.2.0");
    let srv_b = serve_manifest_and_zip(zip_b, name_b);
    let (up_b, dl_b) = download_020(
        UpdaterConfig {
            staging_dir: Some(tmp.join("staging-b")),
            ..UpdaterConfig::default()
        },
        &srv_b,
    );

    let proof_b = tmp.join("rollback-restarted-proof.json");
    let opts_b = InstallOptions {
        target: install_dir_b.clone(),
        previous_version: Some("0.1.0".to_string()),
        restart_args: vec![
            "--report-version".to_string(),
            proof_b.to_string_lossy().into_owned(),
        ],
        verify_args: Some(vec!["--self-check".to_string()]),
        verify_expect_substring: Some("version=0.2.0".to_string()),
        verify_timeout: Duration::from_secs(10),
        ..InstallOptions::default()
    };
    // 在独立进程运行应用以覆盖「非当前测试进程拉起」路径（这里同步调用 apply_now 在测试线程完成替换与回滚）。
    let report_b = up_b.apply_now(&dl_b, &opts_b).unwrap();
    assert_eq!(
        report_b.status,
        InstallStatus::RolledBack,
        "{}",
        report_b.message
    );
    assert_eq!(
        run_version(&install_dir_b.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );
    assert_eq!(
        fs::read_to_string(install_dir_b.join("payload.txt")).unwrap(),
        "payload-0.1.0\n"
    );
    wait_for_file(&proof_b, Duration::from_secs(10));
    assert_eq!(common::read_report_version(&proof_b), "0.1.0");
    assert_eq!(
        up_b.state().last_install.unwrap().status,
        InstallStatus::RolledBack
    );

    // C) 旧进程不退出（存活超过 wait_timeout）→ ProcessExitTimeout / 未替换任何文件。
    let install_dir_c = tmp.join("install-c/Bosk");
    write_installed_tree(&install_dir_c, &old_stub, "0.1.0");
    let stub_c2 = compile_stub_app(&tmp.join("build-c2"), "0.2.0", true);
    let (zip_c2, name_c2) = build_bundle_zip(&stub_c2, "0.2.0");
    let srv_c = serve_manifest_and_zip(zip_c2, name_c2);
    let (up_c, dl_c) = download_020(
        UpdaterConfig {
            staging_dir: Some(tmp.join("staging-c")),
            ..UpdaterConfig::default()
        },
        &srv_c,
    );

    let signal_file = tmp.join("never-exits.signal");
    let mut running_child = Command::new(&old_stub)
        .arg("--serve-until-file")
        .arg(&signal_file)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn long-running child");
    wait_for_file(
        Path::new(&format!("{}.started", signal_file.display())),
        Duration::from_secs(10),
    );

    let opts_c = InstallOptions {
        target: install_dir_c.clone(),
        wait_pid: Some(running_child.id()),
        wait_timeout: Duration::from_secs(1),
        no_restart: true,
        ..InstallOptions::default()
    };
    let report_c = up_c.apply_now(&dl_c, &opts_c).unwrap();
    assert_eq!(report_c.status, InstallStatus::Failed);
    assert!(
        report_c.message.contains("等待旧进程退出"),
        "{}",
        report_c.message
    );
    // 正式安装目录未被触碰（仍是 0.1.0）。
    assert_eq!(
        run_version(&install_dir_c.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );

    // 释放子进程。
    fs::write(&signal_file, b"exit now").unwrap();
    let _ = running_child.wait();
}

#[test]
fn binary_file_target_and_macos_app_bundle_layout() {
    let tmp = TempDir::new("bin-and-app");
    let old_stub = compile_stub_app(&tmp.join("old-bin"), "0.1.0", true);
    let new_stub = compile_stub_app(&tmp.join("new-bin"), "0.2.0", true);

    // 1) 单文件 Binary 目标（原始二进制未打包 zip，模拟 AppImage/单 exe 替换）。
    let target_bin = tmp.join("single/bosk.AppImage");
    fs::create_dir_all(target_bin.parent().unwrap()).unwrap();
    fs::copy(&old_stub, &target_bin).unwrap();
    let raw_new_bytes = fs::read(&new_stub).unwrap();
    let raw_sha = sha256_bytes(&raw_new_bytes);
    let raw_len = raw_new_bytes.len() as u64;
    let srv = MockServer::start(move |req| match req.path() {
        "/v.json" => MockResponse::json(
            200,
            json!({"version":"0.2.0","url":"/bosk.AppImage","sha256":raw_sha,"size":raw_len})
                .to_string(),
        ),
        "/bosk.AppImage" => {
            MockResponse::bytes(200, "application/octet-stream", raw_new_bytes.clone())
        }
        _ => MockResponse::not_found(),
    });
    let up = Updater::new(UpdaterConfig {
        endpoint: srv.url("/v.json"),
        staging_dir: Some(tmp.join("st-bin")),
        ..UpdaterConfig::default()
    })
    .unwrap();
    let dl = up.check_and_download().unwrap().unwrap();
    let rep = up
        .apply_now(
            &dl,
            &InstallOptions {
                target: target_bin.clone(),
                kind: TargetKind::Binary,
                previous_version: Some("0.1.0".to_string()),
                no_restart: true,
                ..InstallOptions::default()
            },
        )
        .unwrap();
    assert_eq!(rep.status, InstallStatus::Succeeded, "{}", rep.message);
    assert_eq!(run_version(&target_bin), "bosk-stub 0.2.0");
    let backup_bin = rep.backup_path.unwrap();
    assert_eq!(run_version(&backup_bin), "bosk-stub 0.1.0");

    // 2) macOS `.app` bundle 布局替换（跨平台验证路径解析与目录 swap 逻辑）。
    let app_target = tmp.join("Applications/Bosk.app");
    let macos_bin_dir = app_target.join("Contents/MacOS");
    fs::create_dir_all(&macos_bin_dir).unwrap();
    fs::copy(&old_stub, macos_bin_dir.join(stub_exe_name())).unwrap();
    fs::write(app_target.join("Contents/Info.plist"), b"old-plist").unwrap();
    assert_eq!(
        run_version(&macos_bin_dir.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );

    let app_zip = make_zip(
        &[
            (
                format!("Bosk.app/Contents/MacOS/{}", stub_exe_name()),
                fs::read(&new_stub).unwrap(),
            ),
            (
                "Bosk.app/Contents/Info.plist".to_string(),
                b"new-plist".to_vec(),
            ),
        ],
        true,
    );
    let app_sha = sha256_bytes(&app_zip);
    let app_len = app_zip.len() as u64;
    let srv_app = MockServer::start(move |req| match req.path() {
        "/v.json" => MockResponse::json(
            200,
            json!({"version":"0.2.0","url":"/Bosk.zip","sha256":app_sha,"size":app_len})
                .to_string(),
        ),
        "/Bosk.zip" => MockResponse::bytes(200, "application/zip", app_zip.clone()),
        _ => MockResponse::not_found(),
    });
    let up_app = Updater::new(UpdaterConfig {
        endpoint: srv_app.url("/v.json"),
        staging_dir: Some(tmp.join("st-app")),
        ..UpdaterConfig::default()
    })
    .unwrap();
    let dl_app = up_app.check_and_download().unwrap().unwrap();
    let rep_app = up_app
        .apply_now(
            &dl_app,
            &InstallOptions {
                target: app_target.clone(),
                kind: TargetKind::Directory,
                binary_name: Some(stub_exe_name()),
                no_restart: true,
                ..InstallOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        rep_app.status,
        InstallStatus::Succeeded,
        "{}",
        rep_app.message
    );
    assert_eq!(
        run_version(&app_target.join("Contents/MacOS").join(stub_exe_name())),
        "bosk-stub 0.2.0"
    );
    assert_eq!(
        fs::read_to_string(app_target.join("Contents/Info.plist")).unwrap(),
        "new-plist"
    );
    // 回滚恢复 .app。
    up_app
        .rollback(&rep_app.backup_path.unwrap(), &app_target, None, &[])
        .unwrap();
    assert_eq!(
        fs::read_to_string(app_target.join("Contents/Info.plist")).unwrap(),
        "old-plist"
    );
}

#[test]
fn task_scheduler_once_and_periodic_check_never_installs() {
    let tmp = TempDir::new("sched");
    let install_dir = tmp.join("install/Bosk");
    let stub_old = compile_stub_app(&tmp.join("build-sched-old"), "0.1.0", true);
    write_installed_tree(&install_dir, &stub_old, "0.1.0");

    let sha = "ab".repeat(32);
    let server = MockServer::start(move |_req| {
        MockResponse::json(
            200,
            json!({
                "version": "0.2.0",
                "platform": updater::UpdaterConfig::default().platform_name(),
                "url": "/never-downloaded.zip",
                "sha256": sha,
                "size": 12345
            })
            .to_string(),
        )
    });

    let cfg = UpdaterConfig {
        endpoint: server.url("/version.json"),
        current_version: Some("0.1.0".to_string()),
        staging_dir: Some(tmp.join("staging-sched")),
        auto_check: true,
        ..UpdaterConfig::default()
    };
    let up = Updater::new(cfg.clone()).unwrap();

    // 1) 一次性任务提交到 task-scheduler 池。
    let pool = Scheduler::builder().workers(2).build().unwrap();
    let handle = up.schedule_check_once(&pool, Priority::Background);
    match handle.join() {
        Outcome::Completed(Ok(updater::CheckOutcome::UpdateAvailable(u))) => {
            assert_eq!(u.latest, "0.2.0");
        }
        other => panic!("unexpected scheduled outcome: {other:?}"),
    }
    pool.shutdown();

    // 2) 定时检查：收到 CheckStarted 和 UpdateAvailable 提示，但绝不下载或安装。
    let checker = up
        .start_periodic_checks(Duration::from_millis(250), Duration::from_millis(50))
        .unwrap();
    assert!(checker.is_running());
    let mut saw_started = false;
    let mut saw_available = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && saw_available < 2 {
        match checker.recv_timeout(Duration::from_millis(200)) {
            Ok(UpdateEvent::CheckStarted) => saw_started = true,
            Ok(UpdateEvent::UpdateAvailable(u)) => {
                assert_eq!(u.latest, "0.2.0");
                saw_available += 1;
            }
            Ok(other) => panic!("unexpected periodic event: {other:?}"),
            Err(_) => {}
        }
    }
    assert!(saw_started);
    assert!(saw_available >= 1, "expected periodic update hint");
    checker.stop();

    // 验证 staging 未下载任何产物、正式目录未被替换、HTTP 只请求过清单。
    assert!(!tmp.join("staging-sched/downloads").exists());
    assert_eq!(
        run_version(&install_dir.join(stub_exe_name())),
        "bosk-stub 0.1.0"
    );
    assert_eq!(server.count_path("/never-downloaded.zip"), 0);

    // 3) auto_check=false：定时器不启动、不发请求。
    let before = server.total_requests();
    let cfg_off = UpdaterConfig {
        auto_check: false,
        ..cfg.clone()
    };
    let up_off = Updater::new(cfg_off).unwrap();
    let checker_off = up_off
        .start_periodic_checks(Duration::from_millis(100), Duration::from_millis(10))
        .unwrap();
    assert!(!checker_off.is_running());
    thread::sleep(Duration::from_millis(300));
    assert_eq!(server.total_requests(), before);

    // 4) task-scheduler 取消语义：慢响应下 handle.cancel() 取消任务。
    let slow_srv = MockServer::start(|_| {
        MockResponse::json(200, r#"{"version":"0.2.0"}"#).with_delay_ms(3000)
    });
    let cfg_slow = UpdaterConfig {
        endpoint: slow_srv.url("/slow.json"),
        staging_dir: Some(tmp.join("st-slow")),
        request_timeout: Duration::from_secs(10),
        ..UpdaterConfig::default()
    };
    let up_slow = Updater::new(cfg_slow).unwrap();
    let pool2 = Scheduler::builder().workers(1).build().unwrap();
    let h2 = up_slow.schedule_check_once(&pool2, Priority::Normal);
    thread::sleep(Duration::from_millis(150));
    h2.cancel();
    let outcome = h2
        .join_timeout(Duration::from_secs(3))
        .expect("join within timeout");
    assert!(
        matches!(outcome, Outcome::Cancelled),
        "expected Cancelled, got {outcome:?}"
    );
    pool2.shutdown();
}
