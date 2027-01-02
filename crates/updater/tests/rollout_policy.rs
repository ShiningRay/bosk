//! 灰度发布、版本冻结、yanked 回滚策略的集成测试（真实本地 HTTP / 真实文件与状态文件）。

mod common;

use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use common::{MockResponse, MockServer, TempDir, make_zip, stub_exe_name};
use serde_json::json;
use updater::{
    ApplyReport, Channel, CheckOutcome, InstallOptions, InstallStatus, PeriodicUpdateChecker,
    RollbackAction, UpdateEvent, UpdateHistoryEvent, Updater, UpdaterConfig, UpdaterError,
    UpdaterState, hash::sha256_bytes, rollout_bucket,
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

fn arch() -> String {
    UpdaterConfig::default().arch_name()
}

fn asset_name(version: &str) -> String {
    format!("bosk-{version}-{}-{}.zip", platform(), arch())
}

fn dummy_bundle_zip(version: &str) -> Vec<u8> {
    let folder = format!("bosk-{version}-{}-{}", platform(), arch());
    let entries = vec![
        (
            format!("{folder}/{}", stub_exe_name()),
            format!("dummy binary for {version}").into_bytes(),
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
    make_zip(&entries, true)
}

fn manifest_value(
    version: &str,
    asset: &str,
    sha: &str,
    len: u64,
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut obj = json!({
        "version": version,
        "notes": format!("rollout test release {version}"),
        "artifacts": [{
            "name": asset,
            "kind": "zip-portable",
            "bytes": len,
            "sha256": sha,
            "url": format!("/dist/{asset}")
        }]
    });
    if let (Some(dst), Some(src)) = (obj.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    obj
}

/// 启动一个可动态更新 manifest 的本地 mock server（真实 TCP HTTP）。
fn start_dynamic_server(
    zip_name: String,
    zip_bytes: Vec<u8>,
) -> (MockServer, Arc<Mutex<serde_json::Value>>) {
    let holder = Arc::new(Mutex::new(serde_json::Value::Null));
    let holder_in = holder.clone();
    let server = MockServer::start(move |req| match req.path() {
        "/dist/version.json" => {
            let body = holder_in.lock().unwrap().to_string();
            MockResponse::json(200, body)
        }
        p if p == format!("/dist/{zip_name}") => {
            MockResponse::bytes(200, "application/zip", zip_bytes.clone())
        }
        _ => MockResponse::not_found(),
    });
    (server, holder)
}

fn config_for(server: &MockServer, staging: &Path, current: &str) -> UpdaterConfig {
    UpdaterConfig {
        endpoint: server.url("/dist/version.json"),
        current_version: Some(current.to_string()),
        staging_dir: Some(staging.to_path_buf()),
        ..UpdaterConfig::default()
    }
}

fn find_install_id(salt: &str, want_hit: bool, percentage: u8) -> String {
    for i in 0..2000 {
        let id = format!("test-install-{i}");
        let bucket = rollout_bucket(&id, salt);
        if (bucket < percentage) == want_hit {
            return id;
        }
    }
    panic!("failed to find install id with hit={want_hit} for percentage={percentage}");
}

#[test]
fn rollout_percentage_0_100_partial_and_install_id_persistence() {
    let tmp = TempDir::new("rollout-pct");
    let zip_name = asset_name("0.2.0");
    let zip = dummy_bundle_zip("0.2.0");
    let sha = sha256_bytes(&zip);
    let len = zip.len() as u64;
    let (server, manifest_holder) = start_dynamic_server(zip_name.clone(), zip);

    // 1) 0%：任何安装 ID 都不命中，不下载。
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.2.0",
        &zip_name,
        &sha,
        len,
        json!({"rollout": {"percentage": 0, "salt": "salt-v1"}}),
    );
    let staging_zero = tmp.join("staging-zero");
    let mut cfg_zero = config_for(&server, &staging_zero, "0.1.0");
    cfg_zero.install_id = Some("install-a".to_string());
    let up_zero = Updater::new(cfg_zero).unwrap();
    let outcome_zero = up_zero.check().unwrap();
    match &outcome_zero {
        CheckOutcome::NotInRollout(n) => {
            assert_eq!(n.latest, "0.2.0");
            assert_eq!(n.percentage, 0);
            assert_eq!(n.bucket, rollout_bucket("install-a", "salt-v1"));
            assert_eq!(n.salt, "salt-v1");
            assert!(n.reason.contains("未命中灰度比例"), "reason={}", n.reason);
            assert!(n.reason.contains("0%"), "reason={}", n.reason);
        }
        other => panic!("expected NotInRollout, got {other:?}"),
    }
    assert_eq!(up_zero.check_and_download().unwrap(), None);
    assert_eq!(server.count_path(&format!("/dist/{zip_name}")), 0);
    let st_zero = up_zero.state();
    assert_eq!(st_zero.last_check_result.as_deref(), Some("not_in_rollout"));
    assert!(st_zero.last_check_message.is_some());
    assert_eq!(st_zero.latest_version.as_deref(), Some("0.2.0"));

    // 2) 100%：命中并返回 UpdateAvailable，分桶跨检查一致。
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.2.0",
        &zip_name,
        &sha,
        len,
        json!({"rollout": {"percentage": 100, "salt": "salt-v1"}}),
    );
    let staging_full = tmp.join("staging-full");
    let mut cfg_full = config_for(&server, &staging_full, "0.1.0");
    cfg_full.install_id = Some("install-a".to_string());
    let up_full = Updater::new(cfg_full).unwrap();
    let first = up_full.check().unwrap();
    let second = up_full.check().unwrap();
    let (summary_a, summary_b) = match (&first, &second) {
        (CheckOutcome::UpdateAvailable(a), CheckOutcome::UpdateAvailable(b)) => (
            a.rollout.as_ref().expect("rollout summary"),
            b.rollout.as_ref().expect("rollout summary"),
        ),
        other => panic!("expected UpdateAvailable twice, got {other:?}"),
    };
    assert!(summary_a.eligible);
    assert_eq!(summary_a.bucket, rollout_bucket("install-a", "salt-v1"));
    assert_eq!(summary_a.bucket, summary_b.bucket);
    assert_eq!(summary_a.policy.percentage, 100);
    assert_eq!(
        up_full.state().last_check_result.as_deref(),
        Some("update_available")
    );

    // 3) 部分命中（50%）：不同安装 ID 分桶不同 -> 一个命中一个未命中，且同 ID 多次检查稳定。
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.2.0",
        &zip_name,
        &sha,
        len,
        json!({"rollout": {"percentage": 50, "salt": "salt-v1"}}),
    );
    let hit_id = find_install_id("salt-v1", true, 50);
    let miss_id = find_install_id("salt-v1", false, 50);
    assert_ne!(hit_id, miss_id);
    let mut cfg_hit = config_for(&server, &tmp.join("staging-hit"), "0.1.0");
    cfg_hit.install_id = Some(hit_id.clone());
    let up_hit = Updater::new(cfg_hit).unwrap();
    match up_hit.check().unwrap() {
        CheckOutcome::UpdateAvailable(u) => {
            let r = u.rollout.expect("rollout summary");
            assert_eq!(r.bucket, rollout_bucket(&hit_id, "salt-v1"));
            assert!(r.bucket < 50 && r.eligible);
        }
        other => panic!("hit id should get UpdateAvailable, got {other:?}"),
    }
    let mut cfg_miss = config_for(&server, &tmp.join("staging-miss"), "0.1.0");
    cfg_miss.install_id = Some(miss_id.clone());
    let up_miss = Updater::new(cfg_miss).unwrap();
    let m1 = up_miss.check().unwrap();
    let m2 = up_miss.check().unwrap();
    match (&m1, &m2) {
        (CheckOutcome::NotInRollout(a), CheckOutcome::NotInRollout(b)) => {
            assert_eq!(a.bucket, b.bucket);
            assert!(a.bucket >= 50);
            assert_eq!(a.bucket, rollout_bucket(&miss_id, "salt-v1"));
        }
        other => panic!("miss id should get NotInRollout, got {other:?}"),
    }

    // 4) 首次运行自动生成安装 ID 并持久化到状态文件，后续检查沿用同一 ID。
    let staging_persist = tmp.join("staging-persist");
    let cfg_persist = config_for(&server, &staging_persist, "0.1.0");
    let up_p1 = Updater::new(cfg_persist.clone()).unwrap();
    let _ = up_p1.check().unwrap();
    let persisted = up_p1
        .state()
        .install_id
        .clone()
        .expect("install_id must be persisted on first check");
    assert!(persisted.starts_with("inst-"), "install_id={persisted}");
    let up_p2 = Updater::new(cfg_persist).unwrap();
    let outcome_p2 = up_p2.check().unwrap();
    let used_bucket = match outcome_p2 {
        CheckOutcome::UpdateAvailable(u) => u.rollout.expect("rollout summary").bucket,
        CheckOutcome::NotInRollout(n) => n.bucket,
        other => panic!("unexpected outcome: {other:?}"),
    };
    assert_eq!(used_bucket, rollout_bucket(&persisted, "salt-v1"));
    assert_eq!(up_p2.install_id().unwrap(), persisted);

    // 5) 非法比例 -> InvalidManifest。
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.2.0",
        &zip_name,
        &sha,
        len,
        json!({"rollout": {"percentage": 150, "salt": "salt-v1"}}),
    );
    let up_bad = Updater::new(config_for(&server, &tmp.join("staging-bad"), "0.1.0")).unwrap();
    assert!(matches!(
        up_bad.check(),
        Err(UpdaterError::InvalidManifest(_))
    ));
}

#[test]
fn rollout_filters_channels_cohorts_versions_and_freeze() {
    let tmp = TempDir::new("rollout-filters");
    let zip_name = asset_name("0.6.0");
    let zip = dummy_bundle_zip("0.6.0");
    let sha = sha256_bytes(&zip);
    let len = zip.len() as u64;
    let (server, manifest_holder) = start_dynamic_server(zip_name.clone(), zip);

    *manifest_holder.lock().unwrap() = manifest_value(
        "0.6.0",
        &zip_name,
        &sha,
        len,
        json!({
            "rollout": {
                "percentage": 100,
                "salt": "filter-salt",
                "channels": ["beta"],
                "cohorts": ["canary"],
                "min_version": "0.2.0",
                "max_version": "0.4.0"
            }
        }),
    );

    let base = |name: &str, current: &str, channel: Channel, cohort: Option<&str>| {
        let mut cfg = config_for(&server, &tmp.join(name), current);
        cfg.channel = channel;
        cfg.rollout_cohort = cohort.map(str::to_string);
        cfg.install_id = Some("filter-install".to_string());
        cfg
    };

    // 通道过滤。
    match Updater::new(base("c1", "0.3.0", Channel::Stable, Some("canary")))
        .unwrap()
        .check()
        .unwrap()
    {
        CheckOutcome::NotInRollout(n) => {
            assert!(n.reason.contains("通道"), "reason={}", n.reason);
            assert_eq!(n.channel, Channel::Stable);
        }
        other => panic!("expected NotInRollout by channel, got {other:?}"),
    }

    // 分组过滤（未设置 / 不匹配）。
    for (name, cohort, expect) in [
        ("c2", None, "rollout_cohort"),
        ("c3", Some("other"), "灰度分组"),
    ] {
        match Updater::new(base(name, "0.3.0", Channel::Beta, cohort))
            .unwrap()
            .check()
            .unwrap()
        {
            CheckOutcome::NotInRollout(n) => {
                assert!(n.reason.contains(expect), "reason={}", n.reason);
            }
            other => panic!("expected NotInRollout by cohort, got {other:?}"),
        }
    }

    // 版本范围过滤。
    match Updater::new(base("c4", "0.1.0", Channel::Beta, Some("canary")))
        .unwrap()
        .check()
        .unwrap()
    {
        CheckOutcome::NotInRollout(n) => {
            assert!(n.reason.contains("最低版本"), "reason={}", n.reason)
        }
        other => panic!("expected NotInRollout by min_version, got {other:?}"),
    }
    match Updater::new(base("c5", "0.5.0", Channel::Beta, Some("canary")))
        .unwrap()
        .check()
        .unwrap()
    {
        CheckOutcome::NotInRollout(n) => {
            assert!(n.reason.contains("最高版本"), "reason={}", n.reason)
        }
        other => panic!("expected NotInRollout by max_version, got {other:?}"),
    }

    // 全部条件满足 -> 命中。
    match Updater::new(base("c6", "0.3.0", Channel::Beta, Some("canary")))
        .unwrap()
        .check()
        .unwrap()
    {
        CheckOutcome::UpdateAvailable(u) => {
            let r = u.rollout.expect("rollout summary");
            assert!(r.eligible);
            assert_eq!(r.cohort.as_deref(), Some("canary"));
        }
        other => panic!("expected UpdateAvailable, got {other:?}"),
    }

    // rollout.freeze=true 暂停灰度 -> Frozen。
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.6.0",
        &zip_name,
        &sha,
        len,
        json!({
            "rollout": {
                "percentage": 100,
                "salt": "filter-salt",
                "freeze": true,
                "reason": "灰度暂停观察中"
            }
        }),
    );
    let up_frozen = Updater::new(base("c7", "0.3.0", Channel::Stable, None)).unwrap();
    match up_frozen.check().unwrap() {
        CheckOutcome::Frozen(b) => {
            assert!(b.reason.contains("灰度暂停观察中"), "reason={}", b.reason);
            assert_eq!(b.latest.as_deref(), Some("0.6.0"));
        }
        other => panic!("expected Frozen from rollout.freeze, got {other:?}"),
    }
    assert_eq!(
        up_frozen.state().last_check_result.as_deref(),
        Some("frozen")
    );
    assert!(
        up_frozen
            .state()
            .last_check_message
            .unwrap()
            .contains("灰度暂停观察中")
    );
}

#[test]
fn download_and_apply_stage_enforce_rollout_gate() {
    let tmp = TempDir::new("rollout-gate");
    let zip_name = asset_name("0.2.0");
    let zip = dummy_bundle_zip("0.2.0");
    let sha = sha256_bytes(&zip);
    let len = zip.len() as u64;
    let (server, manifest_holder) = start_dynamic_server(zip_name.clone(), zip);
    let salt = "gate-salt";
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.2.0",
        &zip_name,
        &sha,
        len,
        json!({"rollout": {"percentage": 50, "salt": salt}}),
    );
    let hit_id = find_install_id(salt, true, 50);
    let miss_id = find_install_id(salt, false, 50);

    let mut cfg_hit = config_for(&server, &tmp.join("staging-hit"), "0.1.0");
    cfg_hit.install_id = Some(hit_id.clone());
    let up_hit = Updater::new(cfg_hit.clone()).unwrap();
    let u = match up_hit.check().unwrap() {
        CheckOutcome::UpdateAvailable(u) => u,
        other => panic!("expected UpdateAvailable for hit id, got {other:?}"),
    };

    // 1) download 阶段：切换成未命中安装 ID -> 拒绝，且不发起 zip 下载请求。
    let mut cfg_miss = config_for(&server, &tmp.join("staging-hit"), "0.1.0");
    cfg_miss.install_id = Some(miss_id.clone());
    let up_miss = Updater::new(cfg_miss).unwrap();
    let err = up_miss.download(&u).unwrap_err();
    assert!(
        matches!(err, UpdaterError::NotInRollout { .. }),
        "expected NotInRollout at download, got {err}"
    );
    assert_eq!(server.count_path(&format!("/dist/{zip_name}")), 0);
    let miss_state = up_miss.state();
    assert!(
        miss_state
            .update_history
            .iter()
            .any(|h| h.event == UpdateHistoryEvent::Failed
                && h.reason
                    .as_deref()
                    .is_some_and(|r| r.contains("灰度") || r.contains("分桶"))),
        "download rejection must be recorded in update_history: {:?}",
        miss_state.update_history
    );

    // 2) 命中配置下载成功；DownloadedUpdate 携带 rollout 快照。
    let dl = up_hit.download(&u).unwrap();
    assert_eq!(server.count_path(&format!("/dist/{zip_name}")), 1);
    let dl_rollout = dl
        .rollout
        .clone()
        .expect("downloaded update carries rollout");
    assert!(dl_rollout.eligible);
    assert_eq!(dl_rollout.bucket, rollout_bucket(&hit_id, salt));

    // 3) prepare_install 阶段：未命中配置拒绝，不生成计划、不派生助手。
    let install_dir = tmp.join("install/Bosk");
    fs::create_dir_all(&install_dir).unwrap();
    fs::write(install_dir.join("payload.txt"), "payload-old\n").unwrap();
    let opts = InstallOptions {
        target: install_dir.clone(),
        previous_version: Some("0.1.0".to_string()),
        no_restart: true,
        ..InstallOptions::default()
    };
    let prep_err = up_miss.prepare_install(&dl, &opts).unwrap_err();
    assert!(
        matches!(prep_err, UpdaterError::NotInRollout { .. }),
        "expected NotInRollout at prepare_install, got {prep_err}"
    );
    assert!(!tmp.join("staging-hit/plans").exists());

    // 4) 命中的 prepare 生成带 rollout 快照的 ApplyPlan。
    let (mut plan, plan_path) = up_hit.prepare_install(&dl, &opts).unwrap();
    assert!(plan.rollout.is_some());
    assert_eq!(plan.rollout_install_id.as_deref(), Some(hit_id.as_str()));
    assert_eq!(plan.rollout_channel, Some(Channel::Stable));
    assert_eq!(plan.rollout_current_version.as_deref(), Some("0.1.0"));

    // 5) apply 阶段：篡改计划中的安装 ID 为未命中 -> 拒绝安装，目标目录原样保留。
    plan.rollout_install_id = Some(miss_id.clone());
    plan.save(&plan_path).unwrap();
    let tampered = updater::apply_plan_from_file(&plan_path).unwrap();
    assert_eq!(tampered.status, InstallStatus::Failed);
    assert!(
        tampered.message.contains("灰度发布未命中，拒绝安装"),
        "message={}",
        tampered.message
    );
    assert_eq!(
        fs::read_to_string(install_dir.join("payload.txt")).unwrap(),
        "payload-old\n"
    );
    assert!(!install_dir.join(stub_exe_name()).exists());
    let st = up_hit.state();
    let last = st.last_install.clone().unwrap();
    assert_eq!(last.status, InstallStatus::Failed);
    assert_eq!(last.reason.as_deref(), Some(tampered.message.as_str()));
    assert!(st.update_history.iter().any(|h| {
        h.event == UpdateHistoryEvent::Failed
            && h.reason
                .as_deref()
                .is_some_and(|r| r.contains("灰度发布未命中"))
    }));

    // 6) 恢复命中的安装 ID -> apply 成功，新版本就位。
    plan.rollout_install_id = Some(hit_id.clone());
    plan.save(&plan_path).unwrap();
    let ok: ApplyReport = updater::apply_plan_from_file(&plan_path).unwrap();
    assert_eq!(ok.status, InstallStatus::Succeeded, "{}", ok.message);
    assert_eq!(
        fs::read_to_string(install_dir.join("payload.txt")).unwrap(),
        "payload-0.2.0\n"
    );
    assert!(install_dir.join(stub_exe_name()).is_file());
    let st_ok = up_hit.state();
    assert!(
        st_ok
            .update_history
            .iter()
            .any(|h| h.event == UpdateHistoryEvent::Succeeded)
    );
}

#[test]
fn freeze_blocks_with_reason_and_supports_channel_and_version_selectors() {
    let tmp = TempDir::new("freeze");
    let zip_name = asset_name("0.2.5");
    let zip = dummy_bundle_zip("0.2.5");
    let sha = sha256_bytes(&zip);
    let len = zip.len() as u64;
    let (server, manifest_holder) = start_dynamic_server(zip_name.clone(), zip);

    // 1) 全冻结 freeze=true：检查返回 Frozen + 原因，状态记录 frozen。
    *manifest_holder.lock().unwrap() = json!({
        "version": "0.2.5",
        "freeze": true,
        "freeze_reason": "ignored-unknown-field",
        "artifacts": [{"name": zip_name, "kind": "zip-portable", "bytes": len, "sha256": sha, "url": format!("/dist/{zip_name}")}]
    });
    let up_all = Updater::new(config_for(&server, &tmp.join("s-all"), "0.1.0")).unwrap();
    match up_all.check().unwrap() {
        CheckOutcome::Frozen(b) => {
            assert_eq!(b.latest.as_deref(), Some("0.2.5"));
            assert!(b.reason.contains("已冻结"), "reason={}", b.reason);
            assert_eq!(b.frozen_channels, vec!["all".to_string()]);
            assert_eq!(b.frozen_versions, vec!["all".to_string()]);
        }
        other => panic!("expected Frozen, got {other:?}"),
    }
    assert_eq!(up_all.state().last_check_result.as_deref(), Some("frozen"));
    assert_eq!(server.count_path(&format!("/dist/{zip_name}")), 0);

    // 2) 下载阶段拒绝处于冻结期的 UpdateAvailable（不发起下载请求）。
    let frozen_update = updater::UpdateAvailable {
        current: "0.1.0".into(),
        latest: "0.2.5".into(),
        notes: None,
        url: server.url(&format!("/dist/{zip_name}")),
        sha256: sha.clone(),
        size: len,
        channel: Channel::Stable,
        signature: None,
        signature_url: None,
        asset_name: Some(zip_name.clone()),
        prerelease: false,
        rollout: None,
        min_supported_version: None,
        freeze_reason: Some("发布窗口冻结".to_string()),
        yanked_versions: Vec::new(),
        rollback_to: None,
    };
    let up_dl = Updater::new(config_for(&server, &tmp.join("s-dl"), "0.1.0")).unwrap();
    let err = up_dl.download(&frozen_update).unwrap_err();
    assert!(
        matches!(err, UpdaterError::UpdateFrozen { .. }),
        "expected UpdateFrozen, got {err}"
    );
    assert_eq!(server.count_path(&format!("/dist/{zip_name}")), 0);

    // 3) 只冻结 stable 通道的 0.2.x 版本。
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.2.5",
        &zip_name,
        &sha,
        len,
        json!({
            "freeze": {
                "channels": ["stable"],
                "versions": [">=0.2.0 <0.3.0"],
                "reason": "stable 0.2.x 冻结"
            }
        }),
    );
    let up_stable = Updater::new(config_for(&server, &tmp.join("s-stable"), "0.1.0")).unwrap();
    match up_stable.check().unwrap() {
        CheckOutcome::Frozen(b) => {
            assert!(
                b.reason.contains("stable 0.2.x 冻结"),
                "reason={}",
                b.reason
            );
            assert_eq!(b.frozen_channels, vec!["stable".to_string()]);
            assert_eq!(b.frozen_versions, vec![">=0.2.0 <0.3.0".to_string()]);
        }
        other => panic!("expected Frozen for stable, got {other:?}"),
    }
    let mut cfg_beta = config_for(&server, &tmp.join("s-beta"), "0.1.0");
    cfg_beta.channel = Channel::Beta;
    let up_beta = Updater::new(cfg_beta).unwrap();
    match up_beta.check().unwrap() {
        CheckOutcome::UpdateAvailable(u) => assert_eq!(u.latest, "0.2.5"),
        other => panic!("beta channel should not be frozen, got {other:?}"),
    }

    // 4) 版本范围外不冻结（目标 0.3.0 不在 >=0.2.0 <0.3.0）。
    let zip_name_out = asset_name("0.3.0");
    let zip_out = dummy_bundle_zip("0.3.0");
    let sha_out = sha256_bytes(&zip_out);
    let len_out = zip_out.len() as u64;
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.3.0",
        &zip_name_out,
        &sha_out,
        len_out,
        json!({
            "freeze": {
                "channels": ["stable"],
                "versions": [">=0.2.0 <0.3.0"],
                "reason": "only 0.2.x"
            }
        }),
    );
    // 该服务器不提供 0.3.0 zip 下载，但 check 只需要内联 sha256。
    let up_out = Updater::new(config_for(&server, &tmp.join("s-out"), "0.1.0")).unwrap();
    match up_out.check().unwrap() {
        CheckOutcome::UpdateAvailable(u) => assert_eq!(u.latest, "0.3.0"),
        other => panic!("version outside freeze range must be allowed, got {other:?}"),
    }

    // 5) 只按通道冻结：beta 冻结，stable 放行。
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.2.5",
        &zip_name,
        &sha,
        len,
        json!({"freeze": {"channels": ["beta"], "reason": "beta 冻结"}}),
    );
    let up_stable2 = Updater::new(config_for(&server, &tmp.join("s-stable2"), "0.1.0")).unwrap();
    assert!(up_stable2.check().unwrap().is_update_available());
    let mut cfg_beta2 = config_for(&server, &tmp.join("s-beta2"), "0.1.0");
    cfg_beta2.channel = Channel::Beta;
    match Updater::new(cfg_beta2).unwrap().check().unwrap() {
        CheckOutcome::Frozen(b) => assert!(b.reason.contains("beta 冻结"), "reason={}", b.reason),
        other => panic!("expected Frozen for beta, got {other:?}"),
    }
}

#[test]
fn min_supported_version_allows_security_upgrade_through_freeze_but_not_downgrade() {
    let tmp = TempDir::new("min-supported");
    let version_artifact = |v: &str| {
        let name = asset_name(v);
        let zip = dummy_bundle_zip(v);
        let sha = sha256_bytes(&zip);
        let len = zip.len() as u64;
        json!({
            "version": v,
            "notes": format!("release {v}"),
            "artifacts": [{
                "name": name,
                "kind": "zip-portable",
                "bytes": len,
                "sha256": sha,
                "url": format!("/dist/{name}")
            }]
        })
    };
    let releases = json!([
        version_artifact("0.1.5"),
        version_artifact("0.2.0"),
        version_artifact("0.3.0")
    ]);
    let wrapper = |freeze: serde_json::Value, min_supported: &str| -> serde_json::Value {
        json!({
            "releases": releases.clone(),
            "freeze": freeze,
            "min_supported_version": min_supported
        })
    };

    let holder = Arc::new(Mutex::new(wrapper(json!(true), "0.1.5")));
    let holder_in = holder.clone();
    let server = MockServer::start(move |req| match req.path() {
        "/dist/version.json" => {
            let body = holder_in.lock().unwrap().to_string();
            MockResponse::json(200, body)
        }
        _ => MockResponse::not_found(),
    });

    // 1) 当前 0.1.0 < min 0.1.5 且冻结：允许升级到最低安全版本 0.1.5（而非最高的 0.3.0）。
    let up_old = Updater::new(config_for(&server, &tmp.join("s-old"), "0.1.0")).unwrap();
    let u = match up_old.check().unwrap() {
        CheckOutcome::UpdateAvailable(u) => u,
        other => panic!("expected security upgrade through freeze, got {other:?}"),
    };
    assert_eq!(u.latest, "0.1.5");
    assert_eq!(u.min_supported_version.as_deref(), Some("0.1.5"));
    let fr = u.freeze_reason.clone().expect("freeze_reason recorded");
    assert!(fr.contains("安全升级例外"), "freeze_reason={fr}");
    assert_eq!(server.count_path("/dist/version.json"), 1);

    // 该安全升级在 download 阶段被允许（freeze_reason 命中安全例外），但同一 UpdateAvailable 在
    // 当前版本已 >= min 时被 download 阶段拒绝（不降级/不放行普通冻结更新）。
    let mut cfg_dl = config_for(&server, &tmp.join("s-gate"), "0.1.0");
    cfg_dl.install_id = Some("min-supported-id".to_string());
    let up_dl = Updater::new(cfg_dl).unwrap();
    // 服务器不提供 zip 下载文件，这里只验证策略门禁：无需走到实际下载请求即可确认未返回 UpdateFrozen。
    let download_err = up_dl.download(&u).unwrap_err();
    assert!(
        !matches!(download_err, UpdaterError::UpdateFrozen { .. }),
        "security upgrade must pass freeze gate at download, got {download_err}"
    );
    let mut cfg_newer = config_for(&server, &tmp.join("s-gate2"), "0.2.0");
    cfg_newer.install_id = Some("min-supported-id".to_string());
    let up_newer = Updater::new(cfg_newer).unwrap();
    let gate_err = up_newer.download(&u).unwrap_err();
    assert!(
        matches!(gate_err, UpdaterError::UpdateFrozen { .. }),
        "current >= min_supported must not bypass freeze / downgrade, got {gate_err}"
    );

    // 2) 当前 0.2.0 已 >= min 0.1.5：即使 0.1.5 存在也不降级，冻结直接拦截。
    let up_mid = Updater::new(config_for(&server, &tmp.join("s-mid"), "0.2.0")).unwrap();
    match up_mid.check().unwrap() {
        CheckOutcome::Frozen(b) => {
            assert_eq!(b.latest.as_deref(), Some("0.3.0"));
            assert_eq!(b.min_supported_version.as_deref(), Some("0.1.5"));
            assert!(b.reason.contains("0.3.0"), "reason={}", b.reason);
        }
        other => panic!("current >= min_supported must be frozen, got {other:?}"),
    }
    let up_safe = Updater::new(config_for(&server, &tmp.join("s-safe"), "0.1.5")).unwrap();
    assert!(matches!(up_safe.check().unwrap(), CheckOutcome::Frozen(_)));

    // 3) 解冻后正常升级到最新 0.3.0（min_supported 不造成降级）。
    *holder.lock().unwrap() = wrapper(json!(false), "0.1.5");
    let up_open = Updater::new(config_for(&server, &tmp.join("s-open"), "0.1.0")).unwrap();
    match up_open.check().unwrap() {
        CheckOutcome::UpdateAvailable(u) => {
            assert_eq!(u.latest, "0.3.0");
            assert!(u.freeze_reason.is_none());
        }
        other => panic!("expected normal latest update, got {other:?}"),
    }

    // 4) 冻结 + 当前低于 min，但清单里没有 >= min 的可用版本 -> Frozen 并给出原因。
    *holder.lock().unwrap() = wrapper(json!(true), "0.5.0");
    let up_none = Updater::new(config_for(&server, &tmp.join("s-none"), "0.1.0")).unwrap();
    match up_none.check().unwrap() {
        CheckOutcome::Frozen(b) => {
            assert!(
                b.reason.contains("没有可用的安全升级版本"),
                "reason={}",
                b.reason
            );
            assert_eq!(b.min_supported_version.as_deref(), Some("0.5.0"));
        }
        other => panic!("expected Frozen when no safe version exists, got {other:?}"),
    }
}

#[test]
fn yanked_current_returns_rollback_directive_and_manual_fallback() {
    let tmp = TempDir::new("yanked");
    let zip_name = asset_name("0.2.0");
    let zip = dummy_bundle_zip("0.2.0");
    let (server, manifest_holder) = start_dynamic_server(zip_name.clone(), zip);
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.3.0",
        &asset_name("0.3.0"),
        &"11".repeat(32),
        100,
        json!({
            "yanked_versions": ["v0.2.0"],
            "rollback_to": "0.1.0",
            "notes": "0.2.0 yanked"
        }),
    );

    // 准备可用的旧版本备份（含 version.json 便于识别备份版本）。
    let staging = tmp.join("staging-with-backup");
    let backup = tmp.join("backups/.bosk-backup-0.2.0");
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join("version.json"), "{\"version\":\"0.1.0\"}\n").unwrap();
    fs::write(backup.join("payload.txt"), "payload-0.1.0\n").unwrap();
    fs::create_dir_all(&staging).unwrap();
    let state = UpdaterState {
        install_id: Some("yanked-install".to_string()),
        current_version: Some("0.2.0".to_string()),
        last_install: Some(updater::InstallRecord {
            target: tmp.join("install/Bosk"),
            target_version: "0.2.0".to_string(),
            backup_path: Some(backup.clone()),
            status: InstallStatus::Succeeded,
            updated_at_unix: 1,
            message: "installed 0.2.0".to_string(),
            result_file: None,
            previous_version: Some("0.1.0".to_string()),
            reason: None,
        }),
        ..UpdaterState::default()
    };
    state.save(&staging.join(updater::STATE_FILE_NAME)).unwrap();

    let mut cfg = config_for(&server, &staging, "0.2.0");
    cfg.install_id = Some("yanked-install".to_string());
    let up = Updater::new(cfg).unwrap();
    let directive = match up.check().unwrap() {
        CheckOutcome::RollbackRequired(d) => d,
        other => panic!("expected RollbackRequired even when 0.3.0 exists, got {other:?}"),
    };
    assert_eq!(directive.current, "0.2.0");
    assert_eq!(directive.yanked_versions, vec!["0.2.0".to_string()]);
    assert_eq!(directive.rollback_to.as_deref(), Some("0.1.0"));
    assert_eq!(directive.action, RollbackAction::BackupAvailable);
    assert_eq!(directive.backup_path.as_deref(), Some(backup.as_path()));
    assert_eq!(directive.backup_version.as_deref(), Some("0.1.0"));
    assert!(
        directive.reason.contains("已被撤回"),
        "reason={}",
        directive.reason
    );
    assert!(
        directive.message.contains("回滚"),
        "message={}",
        directive.message
    );

    // 状态记录 + 历史去重（连续两次检查只产生一条 rollback_requested）。
    let _ = up.check().unwrap();
    let st = up.state();
    assert_eq!(st.last_check_result.as_deref(), Some("rollback_required"));
    assert!(st.last_check_message.is_some());
    let req_count = st
        .update_history
        .iter()
        .filter(|h| h.event == UpdateHistoryEvent::RollbackRequested)
        .count();
    assert_eq!(req_count, 1, "history={:?}", st.update_history);
    let req = st
        .update_history
        .iter()
        .find(|h| h.event == UpdateHistoryEvent::RollbackRequested)
        .unwrap();
    assert_eq!(req.from_version.as_deref(), Some("0.2.0"));
    assert_eq!(req.to_version.as_deref(), Some("0.1.0"));
    assert_eq!(req.backup_path.as_deref(), Some(backup.as_path()));

    // 按指令回滚：恢复 0.1.0 到目标目录并记录原因/恢复版本。
    let target = tmp.join("install/Bosk");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("version.json"), "{\"version\":\"0.2.0\"}\n").unwrap();
    fs::write(target.join("payload.txt"), "payload-0.2.0\n").unwrap();
    let report = up
        .apply_rollback_directive(&directive, &target, None, &[])
        .unwrap();
    assert_eq!(report.status, InstallStatus::Succeeded);
    assert_eq!(report.target_version, "0.1.0");
    assert!(
        report.message.contains("0.2.0 已被撤回"),
        "message={}",
        report.message
    );
    assert_eq!(
        fs::read_to_string(target.join("payload.txt")).unwrap(),
        "payload-0.1.0\n"
    );
    assert!(!backup.exists(), "backup must be moved into target");
    let st_after = up.state();
    assert_eq!(st_after.current_version.as_deref(), Some("0.1.0"));
    let manual = st_after
        .update_history
        .iter()
        .find(|h| h.event == UpdateHistoryEvent::ManualRollback)
        .expect("manual rollback recorded in history");
    assert_eq!(manual.from_version.as_deref(), Some("0.2.0"));
    assert_eq!(manual.to_version.as_deref(), Some("0.1.0"));
    assert!(
        manual
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("已被撤回") && r.contains("0.1.0")),
        "reason={:?}",
        manual.reason
    );

    // 无备份时的回滚指令：ManualRequired + 手动回滚提示。
    let staging_manual = tmp.join("staging-manual");
    let mut cfg_manual = config_for(&server, &staging_manual, "0.2.0");
    cfg_manual.install_id = Some("manual-install".to_string());
    let up_manual = Updater::new(cfg_manual).unwrap();
    let manual_directive = match up_manual.check().unwrap() {
        CheckOutcome::RollbackRequired(d) => d,
        other => panic!("expected RollbackRequired, got {other:?}"),
    };
    assert_eq!(manual_directive.action, RollbackAction::ManualRequired);
    assert!(manual_directive.backup_path.is_none());
    assert!(
        manual_directive.message.contains("手动回滚") && manual_directive.message.contains("0.1.0"),
        "message={}",
        manual_directive.message
    );
    // 无备份时按指令回滚返回 Preflight 错误并提示手动回滚，不触碰目标。
    let target_manual = tmp.join("install-manual");
    fs::create_dir_all(&target_manual).unwrap();
    fs::write(target_manual.join("payload.txt"), "payload-0.2.0\n").unwrap();
    let err = up_manual
        .apply_rollback_directive(&manual_directive, &target_manual, None, &[])
        .unwrap_err();
    assert!(matches!(err, UpdaterError::Preflight(_)), "err={err}");
    assert!(err.to_string().contains("手动回滚"), "err={err}");
    assert_eq!(
        fs::read_to_string(target_manual.join("payload.txt")).unwrap(),
        "payload-0.2.0\n"
    );
}

#[test]
fn rollback_backup_matches_rollback_to_from_history() {
    let tmp = TempDir::new("yanked-match");
    let (server, manifest_holder) = start_dynamic_server(asset_name("0.2.0"), Vec::new());
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.2.0",
        &asset_name("0.2.0"),
        &"22".repeat(32),
        10,
        json!({"yanked_versions": ["0.2.0"], "rollback_to": "0.1.0"}),
    );
    let staging = tmp.join("staging");
    fs::create_dir_all(&staging).unwrap();
    let backup_015 = tmp.join("backups/backup-0.1.5");
    let backup_010 = tmp.join("backups/backup-0.1.0");
    for (path, ver) in [(&backup_015, "0.1.5"), (&backup_010, "0.1.0")] {
        fs::create_dir_all(path).unwrap();
        fs::write(
            path.join("version.json"),
            format!("{{\"version\":\"{ver}\"}}\n"),
        )
        .unwrap();
    }
    // 最近一次安装的备份是 0.1.5，但历史中保留 0.1.0 备份；rollback_to 指定 0.1.0 时应选 0.1.0。
    let mut state = UpdaterState {
        last_install: Some(updater::InstallRecord {
            target: tmp.join("install"),
            target_version: "0.2.0".to_string(),
            backup_path: Some(backup_015.clone()),
            status: InstallStatus::Succeeded,
            updated_at_unix: 2,
            message: "installed".to_string(),
            result_file: None,
            previous_version: Some("0.1.5".to_string()),
            reason: None,
        }),
        ..UpdaterState::default()
    };
    state.push_history(updater::UpdateHistoryEntry {
        timestamp_unix: 1,
        event: UpdateHistoryEvent::Succeeded,
        from_version: Some("0.1.0".to_string()),
        to_version: Some("0.1.5".to_string()),
        backup_path: Some(backup_010.clone()),
        reason: None,
        message: "installed 0.1.5".to_string(),
    });
    state.save(&staging.join(updater::STATE_FILE_NAME)).unwrap();

    let up = Updater::new(config_for(&server, &staging, "0.2.0")).unwrap();
    let directive = match up.check().unwrap() {
        CheckOutcome::RollbackRequired(d) => d,
        other => panic!("expected RollbackRequired, got {other:?}"),
    };
    assert_eq!(directive.backup_path.as_deref(), Some(backup_010.as_path()));
    assert_eq!(directive.backup_version.as_deref(), Some("0.1.0"));
    assert_eq!(directive.action, RollbackAction::BackupAvailable);
}

#[test]
fn periodic_checker_surfaces_rollout_and_freeze_events() {
    let tmp = TempDir::new("sched");
    let zip_name = asset_name("0.2.0");
    let zip = dummy_bundle_zip("0.2.0");
    let sha = sha256_bytes(&zip);
    let len = zip.len() as u64;
    let (server, manifest_holder) = start_dynamic_server(zip_name.clone(), zip);
    *manifest_holder.lock().unwrap() = manifest_value(
        "0.2.0",
        &zip_name,
        &sha,
        len,
        json!({"rollout": {"percentage": 0, "salt": "sched-salt"}}),
    );
    let mut cfg = config_for(&server, &tmp.join("s1"), "0.1.0");
    cfg.install_id = Some("sched-id".to_string());
    let checker = PeriodicUpdateChecker::start(
        cfg,
        true,
        Duration::from_millis(120),
        Duration::from_millis(5),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut got_not_in_rollout = false;
    while std::time::Instant::now() < deadline {
        match checker.recv_timeout(Duration::from_millis(300)) {
            Ok(UpdateEvent::NotInRollout(n)) => {
                assert_eq!(n.bucket, rollout_bucket("sched-id", "sched-salt"));
                got_not_in_rollout = true;
                break;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    checker.stop();
    assert!(
        got_not_in_rollout,
        "periodic checker must surface NotInRollout event"
    );

    *manifest_holder.lock().unwrap() = manifest_value(
        "0.2.0",
        &zip_name,
        &sha,
        len,
        json!({"freeze": {"reason": "定时检查冻结"}}),
    );
    let mut cfg2 = config_for(&server, &tmp.join("s2"), "0.1.0");
    cfg2.install_id = Some("sched-id-2".to_string());
    let checker2 = PeriodicUpdateChecker::start(
        cfg2,
        true,
        Duration::from_millis(120),
        Duration::from_millis(5),
    )
    .unwrap();
    let deadline2 = std::time::Instant::now() + Duration::from_secs(10);
    let mut got_frozen = false;
    while std::time::Instant::now() < deadline2 {
        match checker2.recv_timeout(Duration::from_millis(300)) {
            Ok(UpdateEvent::Frozen(b)) => {
                assert!(b.reason.contains("定时检查冻结"), "reason={}", b.reason);
                got_frozen = true;
                break;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    checker2.stop();
    assert!(got_frozen, "periodic checker must surface Frozen event");
}
