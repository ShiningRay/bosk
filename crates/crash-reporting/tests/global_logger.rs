use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crash_reporting::{
    LogConfig, LogError, LogLevel, debug, default_log_dir, error, global_logger, info, init, trace,
    warn,
};

fn temp_dir() -> PathBuf {
    let mut dir = std::env::temp_dir();
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    dir.push(format!(
        "bosk-crash-reporting-global-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn global_init_logs_redacts_and_rejects_second_init() {
    let state_dir = temp_dir();
    let log_dir = default_log_dir(&state_dir);
    init(LogConfig::new(&log_dir).with_level(LogLevel::Debug)).unwrap();
    assert!(global_logger().is_some());
    assert_eq!(
        global_logger().unwrap().log_path(),
        log_dir.join("bosk.log")
    );

    error("global::test", "error-line password=hunter2");
    warn("global::test", "warn-line token=ghp_abcdef123456");
    info(
        "global::test",
        "info-line https://alice:s3cr3t@example.com/x",
    );
    debug("global::test", "debug-line visible");
    trace("global::test", "trace-line hidden");

    let second = init(LogConfig::new(&log_dir));
    assert!(matches!(second, Err(LogError::AlreadyInitialized)));
    assert!(
        second
            .unwrap_err()
            .to_string()
            .contains("already initialized")
    );

    let content = fs::read_to_string(log_dir.join("bosk.log")).unwrap();
    assert!(content.contains("ERROR global::test: error-line password=<redacted>"));
    assert!(content.contains("WARN global::test: warn-line token=<redacted>"));
    assert!(content.contains("INFO global::test: info-line https://***@example.com/x"));
    assert!(content.contains("DEBUG global::test: debug-line visible"));
    assert!(!content.contains("trace-line"));
    for secret in ["hunter2", "ghp_abcdef123456", "s3cr3t"] {
        assert!(!content.contains(secret), "secret leaked: {secret}");
    }
    fs::remove_dir_all(&state_dir).unwrap();
}
