use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use crash_reporting::{
    CrashConfig, CrashReport, Redactor, capture_crash_report, default_crash_dir,
    install_panic_hook, write_crash_report,
};

fn temp_dir(tag: &str) -> PathBuf {
    let mut dir = std::env::temp_dir();
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    dir.push(format!(
        "bosk-crash-reporting-crash-{tag}-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn crash_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("crash-") && name.ends_with(".txt"))
        })
        .collect();
    files.sort();
    files
}

fn run_helper(test_name: &str, dir: &Path, extra_env: &[(&str, &Path)]) -> Output {
    let exe = std::env::current_exe().unwrap();
    let mut command = Command::new(exe);
    command
        .arg("--ignored")
        .arg("--exact")
        .arg(test_name)
        .arg("--nocapture")
        .env("BOSK_CRASH_HELPER_DIR", dir);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.output().expect("spawn crash helper subprocess")
}

fn assert_redacted_report(content: &str) {
    for secret in [
        "hunter2",
        "s3cr3t",
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "eyJhbGciOiJIUzI1NiJ9.payload.sig",
        "MIIEowIBAAKCAQEAsecretkeymaterial",
        "BEGIN RSA PRIVATE KEY",
        "END RSA PRIVATE KEY",
    ] {
        assert!(
            !content.contains(secret),
            "secret leaked in crash report: {secret}\n{content}"
        );
    }
    for context in [
        "Bosk crash report",
        "app_version: hook-test-1.0.0",
        "os: ",
        "arch: ",
        "thread: ",
        "location: ",
        "crash_report.rs",
        "password=<redacted>",
        "token=<redacted>",
        "https://***@example.com/repo.git",
        "Authorization: Bearer <redacted>",
        "backtrace:\n",
        "   0: ",
    ] {
        assert!(
            content.contains(context),
            "report missing {context}\n{content}"
        );
    }
    assert!(!content.contains("thread: <unnamed>"));
}

#[test]
fn default_crash_dir_is_state_dir_crashes() {
    let state = temp_dir("default-dir");
    assert_eq!(default_crash_dir(&state), state.join("crashes"));
    fs::remove_dir_all(&state).unwrap();
}

#[test]
fn manual_capture_writes_redacted_report_with_metadata_and_backtrace() {
    let dir = temp_dir("manual");
    let config = CrashConfig::new(&dir).with_app_version("1.2.3");
    let message = concat!(
        "manual failure password=hunter2 ",
        "token=ghp_abcdefghijklmnopqrstuvwxyz0123456789 ",
        "url=https://alice:s3cr3t@example.com/repo.git ",
        "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig"
    );
    let path = capture_crash_report(&config, message, Some("src/main.rs:42:7")).unwrap();
    assert_eq!(path.parent().unwrap(), dir);
    let name = path.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("crash-") && name.ends_with(".txt"),
        "name: {name}"
    );
    assert_eq!(crash_files(&dir), vec![path.clone()]);
    let content = fs::read_to_string(&path).unwrap();
    assert!(content.contains("app_version: 1.2.3"));
    assert!(content.contains("location: src/main.rs:42:7"));
    assert!(content.contains(&format!("os: {}", std::env::consts::OS)));
    assert!(content.contains(&format!("arch: {}", std::env::consts::ARCH)));
    assert!(content.contains("backtrace:\n"));
    assert!(content.contains("   0: "));
    assert!(content.contains("password=<redacted>"));
    assert!(content.contains("token=<redacted>"));
    assert!(content.contains("https://***@example.com/repo.git"));
    assert!(content.contains("Authorization: Bearer <redacted>"));
    assert!(content.contains("manual failure"));
    for secret in [
        "hunter2",
        "s3cr3t",
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "eyJhbGciOiJIUzI1NiJ9.payload.sig",
    ] {
        assert!(!content.contains(secret), "secret leaked: {secret}");
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn manual_capture_can_disable_backtrace_and_uses_custom_redactor() {
    let dir = temp_dir("manual-no-bt");
    let redactor = Redactor::new().with_extra_token_prefixes(["bosktok_"]);
    let config = CrashConfig::new(&dir)
        .with_app_version("9.9.9")
        .with_capture_backtrace(false)
        .with_redactor(redactor);
    let path = capture_crash_report(
        &config,
        "failed with bosktok_abcdef123456 and password=hunter2",
        None,
    )
    .unwrap();
    let content = fs::read_to_string(&path).unwrap();
    assert!(content.contains("backtrace: <disabled>"));
    assert!(!content.contains("backtrace:\n"));
    assert!(!content.contains("   0: "));
    assert!(content.contains("failed with <redacted> and password=<redacted>"));
    assert!(!content.contains("bosktok_abcdef123456"));
    assert!(!content.contains("hunter2"));
    assert!(content.contains("location: unknown"));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn write_crash_report_redacts_manual_report_and_avoids_name_collisions() {
    let dir = temp_dir("manual-write");
    let config = CrashConfig::new(&dir).with_app_version("0.9.0");
    let mut report = CrashReport::build(
        &config,
        "manual report token=ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        Some("tools/report.rs:1:1"),
        Some("manual-thread"),
        Some("frame 0: secret sk-abcdef123456".to_string()),
    );
    report.timestamp = UNIX_EPOCH;
    let first = write_crash_report(&config, &report).unwrap();
    let second = write_crash_report(&config, &report).unwrap();
    assert_eq!(first.file_name().unwrap(), "crash-19700101-000000-000.txt");
    assert_eq!(
        second.file_name().unwrap(),
        "crash-19700101-000000-000-1.txt"
    );
    let content = fs::read_to_string(&first).unwrap();
    assert!(content.contains("thread: manual-thread"));
    assert!(content.contains("location: tools/report.rs:1:1"));
    assert!(content.contains("token=<redacted>"));
    assert!(content.contains("secret <redacted>"));
    assert!(!content.contains("ghp_"));
    assert!(!content.contains("sk-abcdef123456"));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn panic_hook_writes_redacted_report_and_preserves_default_hook_output() {
    let dir = temp_dir("hook-default");
    let output = run_helper("helper_hook_default", &dir, &[]);
    assert!(
        !output.status.success(),
        "helper panic must fail the subprocess"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("panicked at"),
        "default hook output missing:\n{stderr}"
    );
    assert!(
        stderr.contains("boom"),
        "panic message missing from default hook:\n{stderr}"
    );

    let files = crash_files(&dir);
    assert_eq!(
        files.len(),
        1,
        "expected exactly one crash report: {files:?}"
    );
    let content = fs::read_to_string(&files[0]).unwrap();
    assert_redacted_report(&content);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn panic_hook_can_disable_chaining_to_previous_hook() {
    let dir = temp_dir("hook-chain-off");
    let output = run_helper("helper_hook_chain_disabled", &dir, &[]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "previous hook should not run when chaining is disabled:\n{stderr}"
    );
    let files = crash_files(&dir);
    assert_eq!(
        files.len(),
        1,
        "expected exactly one crash report: {files:?}"
    );
    let content = fs::read_to_string(&files[0]).unwrap();
    assert!(content.contains("app_version: hook-test-1.0.0"));
    assert!(content.contains("message: boom-suppressed password=<redacted>"));
    assert!(!content.contains("hunter2"));
    assert!(content.contains("backtrace:\n"));
    assert!(content.contains("   0: "));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn panic_hook_chains_to_preexisting_custom_hook() {
    let dir = temp_dir("hook-custom");
    let marker = dir.join("custom-hook.marker");
    let output = run_helper(
        "helper_hook_custom_previous",
        &dir,
        &[("BOSK_CRASH_HELPER_MARKER", marker.as_path())],
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("CUSTOM_HOOK_FIRED"),
        "pre-existing hook was not chained:\n{stderr}"
    );
    assert_eq!(fs::read_to_string(&marker).unwrap(), "called\n");
    let files = crash_files(&dir);
    assert_eq!(
        files.len(),
        1,
        "expected exactly one crash report: {files:?}"
    );
    let content = fs::read_to_string(&files[0]).unwrap();
    assert!(content.contains("message: boom-custom"));
    assert!(!content.contains("hunter2"));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn panic_hook_repeated_install_is_safe_and_updates_config_once() {
    let dir = temp_dir("hook-double");
    let marker = dir.join("custom-hook.marker");
    let output = run_helper(
        "helper_hook_double_install",
        &dir,
        &[("BOSK_CRASH_HELPER_MARKER", marker.as_path())],
    );
    assert!(!output.status.success());
    // 重复安装不会重复包装 hook：原 hook 恰好被调用一次。
    assert_eq!(fs::read_to_string(&marker).unwrap(), "called\n");
    let files = crash_files(&dir);
    assert_eq!(
        files.len(),
        1,
        "repeated install must write one report: {files:?}"
    );
    let content = fs::read_to_string(&files[0]).unwrap();
    assert!(content.contains("app_version: v2"));
    assert!(content.contains("message: boom-double"));
    fs::remove_dir_all(&dir).unwrap();
}

// --- 子进程 helper：只有被父测试通过环境变量唤醒时才执行 ---

#[test]
#[ignore = "subprocess helper for panic hook tests"]
fn helper_hook_default() {
    let Some(dir) = std::env::var_os("BOSK_CRASH_HELPER_DIR") else {
        return;
    };
    install_panic_hook(CrashConfig::new(PathBuf::from(dir)).with_app_version("hook-test-1.0.0"));
    panic!(
        "boom password=hunter2 token=ghp_abcdefghijklmnopqrstuvwxyz0123456789 \
         url=https://alice:s3cr3t@example.com/repo.git \
         Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig \
         key=-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAsecretkeymaterial\n-----END RSA PRIVATE KEY-----"
    );
}

#[test]
#[ignore = "subprocess helper for panic hook tests"]
fn helper_hook_chain_disabled() {
    let Some(dir) = std::env::var_os("BOSK_CRASH_HELPER_DIR") else {
        return;
    };
    install_panic_hook(
        CrashConfig::new(PathBuf::from(dir))
            .with_app_version("hook-test-1.0.0")
            .with_chain_previous_hook(false),
    );
    panic!("boom-suppressed password=hunter2");
}

#[test]
#[ignore = "subprocess helper for panic hook tests"]
fn helper_hook_custom_previous() {
    let Some(dir) = std::env::var_os("BOSK_CRASH_HELPER_DIR") else {
        return;
    };
    let marker = PathBuf::from(std::env::var_os("BOSK_CRASH_HELPER_MARKER").unwrap());
    std::panic::set_hook(Box::new(move |_| {
        fs::write(&marker, "called\n").unwrap();
        eprintln!("CUSTOM_HOOK_FIRED");
    }));
    install_panic_hook(CrashConfig::new(PathBuf::from(dir)).with_app_version("hook-test-1.0.0"));
    panic!("boom-custom password=hunter2");
}

#[test]
#[ignore = "subprocess helper for panic hook tests"]
fn helper_hook_double_install() {
    let Some(dir) = std::env::var_os("BOSK_CRASH_HELPER_DIR") else {
        return;
    };
    let marker = PathBuf::from(std::env::var_os("BOSK_CRASH_HELPER_MARKER").unwrap());
    std::panic::set_hook(Box::new(move |_| {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&marker)
            .unwrap();
        file.write_all(b"called\n").unwrap();
    }));
    let dir = PathBuf::from(dir);
    install_panic_hook(CrashConfig::new(&dir).with_app_version("v1"));
    install_panic_hook(CrashConfig::new(&dir).with_app_version("v2"));
    panic!("boom-double password=hunter2");
}
