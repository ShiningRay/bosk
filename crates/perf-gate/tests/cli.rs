//! CLI 集成测试：帮助、配置错误退出码、缺夹具跳过 + bench-gen 提示 + 报告落盘。

use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "bosk-perf-gate-cli-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_perf-gate")
}

#[test]
fn help_and_version_exit_zero() {
    let help = Command::new(bin())
        .arg("--help")
        .output()
        .expect("run help");
    assert!(help.status.success());
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("perf-gate — Bosk §6.4 性能门禁"));
    assert!(text.contains("--generate-small"));
    assert!(text.contains("--warn-only"));
    assert!(text.contains("--idle-sample"));
    assert!(text.contains("--refresh-hz"));

    let version = Command::new(bin())
        .arg("--version")
        .output()
        .expect("run version");
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains("perf-gate 0.1.0"));
}

#[test]
fn unknown_argument_and_bad_set_exit_code_two() {
    let bad_arg = Command::new(bin())
        .arg("--no-such-flag")
        .output()
        .expect("run");
    assert_eq!(bad_arg.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_arg.stderr).contains("未知参数"));

    let bad_set = Command::new(bin())
        .args(["--set", "no_such_key=1"])
        .output()
        .expect("run");
    assert_eq!(bad_set.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_set.stderr).contains("未知配置键"));
}

#[test]
fn missing_fixtures_skip_with_hint_and_write_reports() {
    let temp = unique_temp_dir("missing");
    let fixtures = temp.join("no-fixtures");
    let report_dir = temp.join("report");
    let output = Command::new(bin())
        .args([
            "--fixtures",
            fixtures.to_str().unwrap(),
            "--report-dir",
            report_dir.to_str().unwrap(),
            "--suites",
            "graph,status,watcher,uigraph",
        ])
        .output()
        .expect("run perf-gate");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "all skipped must exit 0\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("# Bosk 性能门禁报告"));
    assert!(stdout.contains("跳过"));
    assert!(stdout.contains("gen-repo --commits 1000000"));
    assert!(stdout.contains("不会自动长时间生成"));
    assert!(stdout.contains("status=skipped"));

    let md = std::fs::read_to_string(report_dir.join("perf-report.md")).expect("md report");
    let json = std::fs::read_to_string(report_dir.join("perf-report.json")).expect("json report");
    assert!(md.contains("| 指标 | 目标 | 实测 | 结果 | 来源 | 备注 |"));
    assert!(json.contains("\"schema_version\": 1"));
    assert!(json.contains("\"status\": \"skipped\""));
    assert!(json.contains("\"repo_exists\": false"));
    assert!(json.contains("\"dirty_exists\": false"));
    assert!(json.contains("\"key\": \"cold_start_ms\""));
    assert!(json.contains("\"key\": \"watcher_min_refresh_gap_ms\""));
    // skipped 行不产生 fail exit。
    assert!(json.contains("\"failed\": 0"));
    let _ = std::fs::remove_dir_all(&temp);
}

#[test]
fn idle_sample_alias_and_refresh_hz_are_accepted() {
    let temp = unique_temp_dir("idle-alias");
    let fixtures = temp.join("no-fixtures");
    let report_dir = temp.join("report");
    // 夹具缺失时 soak suite 跳过原因为「repo-1m 夹具缺失」，证明 --idle-sample 确实启用了静置秒数。
    let output = Command::new(bin())
        .args([
            "--fixtures",
            fixtures.to_str().unwrap(),
            "--report-dir",
            report_dir.to_str().unwrap(),
            "--suites",
            "soak",
            "--idle-sample",
            "600",
            "--refresh-hz",
            "60",
        ])
        .output()
        .expect("run perf-gate with idle-sample");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "stdout:\n{stdout}");
    assert!(stdout.contains("repo-1m 夹具缺失"), "stdout:\n{stdout}");
    assert!(
        !stdout.contains("未启用（--soak-seconds 600"),
        "不应报未启用"
    );

    let bad = Command::new(bin())
        .args(["--refresh-hz", "abc"])
        .output()
        .expect("run bad refresh-hz");
    assert_eq!(bad.status.code(), Some(2));
    let _ = std::fs::remove_dir_all(&temp);
}
