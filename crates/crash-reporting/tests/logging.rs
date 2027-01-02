use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use crash_reporting::{LogConfig, LogLevel, LogRecord, Logger, default_log_dir, redact};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let mut dir = std::env::temp_dir();
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    dir.push(format!(
        "bosk-crash-reporting-log-{tag}-{}-{unique}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_file(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn line_count(path: &Path) -> usize {
    read_file(path).lines().count()
}

#[test]
fn default_log_dir_is_state_dir_logs() {
    let state = temp_dir("default-dir");
    assert_eq!(default_log_dir(&state), state.join("logs"));
    fs::remove_dir_all(&state).unwrap();
}

#[test]
fn logger_writes_formatted_lines_and_appends_across_instances() {
    let dir = temp_dir("append");
    let config = LogConfig::new(&dir)
        .with_level(LogLevel::Trace)
        .with_max_bytes(0);
    let logger = Logger::new(config.clone()).unwrap();
    // `try_log` 会读取真实时间；验证格式前缀与级别/目标/消息。
    logger
        .try_log(LogLevel::Info, "bosk::sync", "fetch started")
        .unwrap();
    logger
        .try_log(LogLevel::Error, "bosk::git", "push failed")
        .unwrap();
    drop(logger);

    // 重新打开同一日志文件：追加而不是截断。
    let logger = Logger::new(config).unwrap();
    logger
        .try_log(LogLevel::Warn, "bosk::sync", "retrying")
        .unwrap();

    let path = logger.log_path();
    assert_eq!(path, dir.join("bosk.log"));
    let content = read_file(&path);
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].contains(" INFO bosk::sync: fetch started"));
    assert!(lines[1].contains(" ERROR bosk::git: push failed"));
    assert!(lines[2].contains(" WARN bosk::sync: retrying"));
    for line in &lines {
        assert!(line.starts_with("20"), "timestamp prefix missing: {line}");
        assert!(
            line.ends_with('Z') || line.contains('Z'),
            "utc suffix missing: {line}"
        );
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn level_filtering_drops_more_verbose_records() {
    let dir = temp_dir("levels");
    let logger = Logger::new(
        LogConfig::new(&dir)
            .with_level(LogLevel::Info)
            .with_max_bytes(0),
    )
    .unwrap();
    logger.try_log(LogLevel::Error, "t", "error-kept").unwrap();
    logger.try_log(LogLevel::Warn, "t", "warn-kept").unwrap();
    logger.try_log(LogLevel::Info, "t", "info-kept").unwrap();
    logger
        .try_log(LogLevel::Debug, "t", "debug-dropped")
        .unwrap();
    logger
        .try_log(LogLevel::Trace, "t", "trace-dropped")
        .unwrap();
    assert!(logger.is_enabled(LogLevel::Error));
    assert!(logger.is_enabled(LogLevel::Info));
    assert!(!logger.is_enabled(LogLevel::Debug));
    assert!(!logger.is_enabled(LogLevel::Trace));

    let content = read_file(&logger.log_path());
    assert!(content.contains("error-kept"));
    assert!(content.contains("warn-kept"));
    assert!(content.contains("info-kept"));
    assert!(!content.contains("debug-dropped"));
    assert!(!content.contains("trace-dropped"));
    assert_eq!(content.lines().count(), 3);

    let error_dir = temp_dir("levels-error");
    let error_logger = Logger::new(
        LogConfig::new(&error_dir)
            .with_level(LogLevel::Error)
            .with_max_bytes(0),
    )
    .unwrap();
    error_logger
        .try_log(LogLevel::Error, "t", "only-error")
        .unwrap();
    error_logger
        .try_log(LogLevel::Warn, "t", "warn-dropped")
        .unwrap();
    let content = read_file(&error_logger.log_path());
    assert!(content.contains("only-error"));
    assert!(!content.contains("warn-dropped"));
    assert_eq!(content.lines().count(), 1);

    fs::remove_dir_all(&dir).unwrap();
    fs::remove_dir_all(&error_dir).unwrap();
}

#[test]
fn log_file_sink_redacts_all_secret_kinds() {
    let dir = temp_dir("redact-log");
    let logger = Logger::new(
        LogConfig::new(&dir)
            .with_level(LogLevel::Trace)
            .with_max_bytes(0),
    )
    .unwrap();
    let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAsecretkeymaterial\n-----END RSA PRIVATE KEY-----";
    // 显式调用方未脱敏，sink 必须兜底。
    logger
        .try_log(
            LogLevel::Error,
            "bosk::github",
            "connect https://alice:hunter2@example.com/repo.git failed",
        )
        .unwrap();
    logger
        .try_log(
            LogLevel::Error,
            "bosk::github",
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig",
        )
        .unwrap();
    logger.try_log(
        LogLevel::Warn,
        "bosk::auth",
        "password=hunter2 token=ghp_abcdefghijklmnopqrstuvwxyz0123456789 api_key=key-123 credential=cred-456",
    ).unwrap();
    logger
        .try_log(
            LogLevel::Error,
            "bosk::tls",
            &format!("loaded key {pem} done"),
        )
        .unwrap();
    logger
        .try_log(
            LogLevel::Info,
            "bosk::vendor",
            "custom-prefix bosktok_abcdef123456",
        )
        .unwrap();

    let content = read_file(&logger.log_path());
    for secret in [
        "hunter2",
        "alice:hunter2",
        "eyJhbGciOiJIUzI1NiJ9.payload.sig",
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "key-123",
        "cred-456",
        "MIIEowIBAAKCAQEAsecretkeymaterial",
        "BEGIN RSA PRIVATE KEY",
        "END RSA PRIVATE KEY",
    ] {
        assert!(
            !content.contains(secret),
            "secret leaked into log file: {secret}"
        );
    }
    for context in [
        "connect https://***@example.com/repo.git failed",
        "Authorization: Bearer <redacted>",
        "password=<redacted>",
        "token=<redacted>",
        "api_key=<redacted>",
        "credential=<redacted>",
        "loaded key <redacted> done",
    ] {
        assert!(
            content.contains(context),
            "missing redacted context: {context}\n{content}"
        );
    }
    // 未配置规则的前缀不命中，但显式 redact 配合自定义规则可覆盖。
    assert!(content.contains("custom-prefix bosktok_abcdef123456"));
    let explicit = redact("password=hunter2 token=ghp_abcdefghijklmnopqrstuvwxyz0123456789");
    assert_eq!(explicit, "password=<redacted> token=<redacted>");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn log_file_sink_redacts_custom_redactor_rules() {
    let dir = temp_dir("custom-redact");
    let redactor = crash_reporting::Redactor::new().with_extra_token_prefixes(["bosktok_"]);
    let logger = Logger::new(
        LogConfig::new(&dir)
            .with_level(LogLevel::Trace)
            .with_max_bytes(0)
            .with_redactor(redactor),
    )
    .unwrap();
    logger
        .try_log(LogLevel::Info, "bosk::vendor", "using bosktok_abcdef123456")
        .unwrap();
    let content = read_file(&logger.log_path());
    assert!(content.contains("using <redacted>"));
    assert!(!content.contains("bosktok_abcdef123456"));
    fs::remove_dir_all(&dir).unwrap();
}

fn fixed_record(level: LogLevel, target: &str, message: &str) -> LogRecord {
    LogRecord::new(level, target, message, UNIX_EPOCH)
}

#[test]
fn rotation_respects_max_bytes_and_keep_files() {
    let dir = temp_dir("rotation");
    // 规格行：24 字节时间 + 空格 + "INFO" + 空格 + "rot" + ": " + 30 字节消息 + "\n"
    // = 64 字节；max_bytes=150 时每 2 行触发一次轮转。
    let logger = Logger::new(
        LogConfig::new(&dir)
            .with_level(LogLevel::Info)
            .with_max_bytes(150)
            .with_keep_files(2),
    )
    .unwrap();
    for index in 0..8 {
        let message = format!("msg-{index:03}-{}", "x".repeat(22));
        assert_eq!(message.len(), 30);
        let line = fixed_record(LogLevel::Info, "rot", &message);
        logger.try_log_record(&line).unwrap();
    }

    let base = dir.join("bosk.log");
    let first = dir.join("bosk.log.1");
    let second = dir.join("bosk.log.2");
    let third = dir.join("bosk.log.3");
    assert!(base.exists());
    assert!(first.exists());
    assert!(second.exists());
    assert!(!third.exists(), "keep_files=2 must not retain bosk.log.3");

    for path in [&base, &first, &second] {
        let bytes = fs::metadata(path).unwrap().len();
        assert!(
            bytes <= 150,
            "{} exceeded max_bytes: {bytes}",
            path.display()
        );
    }

    let base_content = read_file(&base);
    assert!(base_content.contains("msg-006"));
    assert!(base_content.contains("msg-007"));
    assert!(!base_content.contains("msg-004"));
    let first_content = read_file(&first);
    assert!(first_content.contains("msg-004"));
    assert!(first_content.contains("msg-005"));
    let second_content = read_file(&second);
    assert!(second_content.contains("msg-002"));
    assert!(second_content.contains("msg-003"));

    // 旧文件超过 keep_files 后被淘汰。
    let all = format!("{base_content}{first_content}{second_content}");
    assert!(!all.contains("msg-000"));
    assert!(!all.contains("msg-001"));
    assert_eq!(line_count(&base), 2);
    assert_eq!(line_count(&first), 2);
    assert_eq!(line_count(&second), 2);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn rotation_with_keep_files_zero_clears_old_content() {
    let dir = temp_dir("rotation-zero");
    let logger = Logger::new(
        LogConfig::new(&dir)
            .with_level(LogLevel::Info)
            .with_max_bytes(70)
            .with_keep_files(0),
    )
    .unwrap();
    let message_a = format!("first-{}", "a".repeat(24));
    let message_b = format!("second-{}", "b".repeat(23));
    logger
        .try_log_record(&fixed_record(LogLevel::Info, "rot", &message_a))
        .unwrap();
    logger
        .try_log_record(&fixed_record(LogLevel::Info, "rot", &message_b))
        .unwrap();
    let content = read_file(&logger.log_path());
    assert!(content.contains("second-"));
    assert!(!content.contains("first-"));
    assert!(!dir.join("bosk.log.1").exists());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn existing_oversized_file_rotates_before_next_write() {
    let dir = temp_dir("existing-oversized");
    let log_path = dir.join("bosk.log");
    fs::write(&log_path, "old-content-".repeat(20)).unwrap();
    let logger = Logger::new(
        LogConfig::new(&dir)
            .with_level(LogLevel::Info)
            .with_max_bytes(100)
            .with_keep_files(1),
    )
    .unwrap();
    logger
        .try_log_record(&fixed_record(LogLevel::Info, "rot", "fresh-line"))
        .unwrap();
    let base_content = read_file(&log_path);
    assert!(base_content.contains("fresh-line"));
    assert!(!base_content.contains("old-content-"));
    let rotated = read_file(&dir.join("bosk.log.1"));
    assert!(rotated.contains("old-content-"));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn concurrent_writes_are_line_atomic_and_complete() {
    let dir = temp_dir("threads");
    let logger = Logger::new(
        LogConfig::new(&dir)
            .with_level(LogLevel::Info)
            .with_max_bytes(0),
    )
    .unwrap();
    let threads = 8;
    let per_thread = 50;
    let mut handles = Vec::new();
    for thread_id in 0..threads {
        let logger = logger.clone();
        handles.push(thread::spawn(move || {
            for seq in 0..per_thread {
                logger
                    .try_log(
                        LogLevel::Info,
                        "conc",
                        &format!("thread={thread_id} seq={seq} password=secret-{thread_id}-{seq}"),
                    )
                    .unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let file = fs::File::open(logger.log_path()).unwrap();
    let reader = BufReader::new(file);
    let mut seen = HashSet::new();
    let mut count = 0;
    for line in reader.lines() {
        let line = line.unwrap();
        count += 1;
        assert_eq!(
            line.matches(" INFO conc: ").count(),
            1,
            "interleaved line: {line}"
        );
        assert!(!line.contains("secret-"), "secret leaked: {line}");
        let (_, message) = line.split_once(" INFO conc: ").unwrap();
        assert!(
            message.ends_with(" password=<redacted>"),
            "truncated line: {line}"
        );
        assert!(seen.insert(message.to_string()), "duplicate line: {line}");
    }
    assert_eq!(count, threads * per_thread);
    assert_eq!(seen.len(), threads * per_thread);
    for thread_id in 0..threads {
        for seq in 0..per_thread {
            let expected = format!("thread={thread_id} seq={seq} password=<redacted>");
            assert!(seen.contains(&expected), "missing {expected}");
        }
    }
    fs::remove_dir_all(&dir).unwrap();
}
