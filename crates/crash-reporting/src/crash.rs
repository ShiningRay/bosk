//! panic hook 与崩溃报告。

use std::any::Any;
use std::backtrace::Backtrace;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe, PanicHookInfo};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::redact::Redactor;
use crate::time::{format_file_stamp, format_utc};

/// 默认崩溃报告目录：`<state-dir>/crashes/`。`state_dir` 由调用方传入。
pub fn default_crash_dir(state_dir: impl AsRef<Path>) -> PathBuf {
    state_dir.as_ref().join("crashes")
}

/// 崩溃报告与 panic hook 配置。
#[derive(Debug, Clone)]
pub struct CrashConfig {
    /// 崩溃报告输出目录（不存在时自动创建）。
    pub crash_dir: PathBuf,
    /// 应用版本（写入报告；未知时为 `None`，报告显示 `unknown`）。
    pub app_version: Option<String>,
    /// panic hook 写入报告后是否继续调用原 panic hook（默认 `true`，
    /// 保留默认 stderr 打印；设为 `false` 时静默写报告）。
    pub chain_previous_hook: bool,
    /// 是否捕获 backtrace（`std::backtrace::Backtrace::force_capture`）。
    pub capture_backtrace: bool,
    /// 写入报告前整体应用的脱敏器。
    pub redactor: Redactor,
}

impl CrashConfig {
    /// 以崩溃目录构造默认配置：链式保留原 hook、捕获 backtrace、默认脱敏。
    pub fn new(crash_dir: impl Into<PathBuf>) -> Self {
        Self {
            crash_dir: crash_dir.into(),
            app_version: None,
            chain_previous_hook: true,
            capture_backtrace: true,
            redactor: Redactor::default(),
        }
    }

    /// 设置应用版本。
    pub fn with_app_version(mut self, version: impl Into<String>) -> Self {
        self.app_version = Some(version.into());
        self
    }

    /// 设置是否链式调用原 panic hook。
    pub fn with_chain_previous_hook(mut self, chain_previous_hook: bool) -> Self {
        self.chain_previous_hook = chain_previous_hook;
        self
    }

    /// 设置是否捕获 backtrace。
    pub fn with_capture_backtrace(mut self, capture_backtrace: bool) -> Self {
        self.capture_backtrace = capture_backtrace;
        self
    }

    /// 设置脱敏器。
    pub fn with_redactor(mut self, redactor: Redactor) -> Self {
        self.redactor = redactor;
        self
    }
}

/// 崩溃报告错误。
#[derive(Debug)]
pub enum CrashError {
    /// 文件系统操作失败。
    Io(io::Error),
}

impl fmt::Display for CrashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "crash-reporting crash report io error: {error}"),
        }
    }
}

impl std::error::Error for CrashError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
        }
    }
}

impl From<io::Error> for CrashError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// 一次崩溃的结构化报告。
#[derive(Debug, Clone)]
pub struct CrashReport {
    /// 崩溃时间（UTC 格式化并用于文件名）。
    pub timestamp: SystemTime,
    /// 应用版本。
    pub app_version: Option<String>,
    /// 操作系统（`std::env::consts::OS`）。
    pub os: String,
    /// CPU 架构（`std::env::consts::ARCH`）。
    pub arch: String,
    /// 发生 panic 的线程名（未命名线程为 `None`）。
    pub thread_name: Option<String>,
    /// panic message 或手动上报消息。
    pub message: String,
    /// panic 位置（`file:line:column`）或手动传入位置。
    pub location: Option<String>,
    /// backtrace 文本（未捕获时为 `None`）。
    pub backtrace: Option<String>,
}

impl CrashReport {
    /// 按配置与给定字段构造报告（时间戳取当前时间）。
    pub fn build(
        config: &CrashConfig,
        message: impl Into<String>,
        location: Option<&str>,
        thread_name: Option<&str>,
        backtrace: Option<String>,
    ) -> Self {
        Self {
            timestamp: SystemTime::now(),
            app_version: config.app_version.clone(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            thread_name: thread_name.map(str::to_owned),
            message: message.into(),
            location: location.map(str::to_owned),
            backtrace,
        }
    }

    /// 渲染报告文本（**不脱敏**；写入文件前请用 [`CrashReport::format_redacted`]）。
    pub fn format_text(&self) -> String {
        let mut out = String::new();
        out.push_str("Bosk crash report\n");
        out.push_str(&format!("timestamp: {}\n", format_utc(self.timestamp)));
        out.push_str(&format!(
            "app_version: {}\n",
            self.app_version.as_deref().unwrap_or("unknown")
        ));
        out.push_str(&format!("os: {}\n", self.os));
        out.push_str(&format!("arch: {}\n", self.arch));
        out.push_str(&format!(
            "thread: {}\n",
            self.thread_name.as_deref().unwrap_or("<unnamed>")
        ));
        out.push_str(&format!(
            "location: {}\n",
            self.location.as_deref().unwrap_or("unknown")
        ));
        out.push_str(&format!("message: {}\n", self.message));
        match &self.backtrace {
            Some(backtrace) if !backtrace.trim().is_empty() => {
                out.push_str("backtrace:\n");
                out.push_str(backtrace);
                if !backtrace.ends_with('\n') {
                    out.push('\n');
                }
            }
            Some(_) => out.push_str("backtrace: <empty>\n"),
            None => out.push_str("backtrace: <disabled>\n"),
        }
        out
    }

    /// 渲染并整体应用脱敏器。
    pub fn format_redacted(&self, redactor: &Redactor) -> String {
        redactor.redact(&self.format_text())
    }
}

/// 把报告写入 `<crash_dir>/crash-<timestamp>.txt` 并返回路径。
///
/// 写入前整体应用 `config.redactor` 脱敏；同一毫秒内多次写入不会互相覆盖
/// （依次使用 `crash-<timestamp>-1.txt`、`-2`…）。
pub fn write_crash_report(
    config: &CrashConfig,
    report: &CrashReport,
) -> Result<PathBuf, CrashError> {
    fs::create_dir_all(&config.crash_dir)?;
    let stamp = format_file_stamp(report.timestamp);
    let content = report.format_redacted(&config.redactor);
    let mut attempt: u32 = 0;
    loop {
        let file_name = if attempt == 0 {
            format!("crash-{stamp}.txt")
        } else {
            format!("crash-{stamp}-{attempt}.txt")
        };
        let path = config.crash_dir.join(file_name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = file
                    .write_all(content.as_bytes())
                    .and_then(|()| file.flush())
                {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    return Err(CrashError::Io(error));
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                attempt = attempt.saturating_add(1);
                if attempt > 10_000 {
                    return Err(CrashError::Io(error));
                }
            }
            Err(error) => return Err(CrashError::Io(error)),
        }
    }
}

/// 手动捕获一份当前线程的崩溃报告并写入文件，返回报告路径。
///
/// 用于测试、非 panic 的致命错误上报，或应用自行捕获的异常路径。
pub fn capture_crash_report(
    config: &CrashConfig,
    message: &str,
    location: Option<&str>,
) -> Result<PathBuf, CrashError> {
    let report = build_current_report(config, message, location);
    write_crash_report(config, &report)
}

fn build_current_report(
    config: &CrashConfig,
    message: &str,
    location: Option<&str>,
) -> CrashReport {
    let thread_name = std::thread::current().name().map(str::to_owned);
    let backtrace = config
        .capture_backtrace
        .then(|| Backtrace::force_capture().to_string());
    CrashReport::build(config, message, location, thread_name.as_deref(), backtrace)
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

fn build_report_from_panic(config: &CrashConfig, info: &PanicHookInfo<'_>) -> CrashReport {
    let message = panic_message(info.payload());
    let location = info.location().map(|location| {
        format!(
            "{}:{}:{}",
            location.file(),
            location.line(),
            location.column()
        )
    });
    let thread_name = std::thread::current().name().map(str::to_owned);
    let backtrace = config
        .capture_backtrace
        .then(|| Backtrace::force_capture().to_string());
    CrashReport::build(
        config,
        message,
        location.as_deref(),
        thread_name.as_deref(),
        backtrace,
    )
}

type PreviousHook = Arc<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static>;

struct HookState {
    config: CrashConfig,
    previous: Option<PreviousHook>,
}

static HOOK_STATE: Mutex<Option<HookState>> = Mutex::new(None);

/// 安装崩溃报告 panic hook。
///
/// - 首次调用会接管当前 panic hook 作为 `previous`，写入报告后按
///   [`CrashConfig::chain_previous_hook`] 决定是否继续调用它（默认保留系统
///   默认 hook 的 stderr 打印与 `RUST_BACKTRACE` 行为）。
/// - 重复调用是安全的：只更新配置，不会重复包装 hook，也不会重复写报告。
/// - hook 内部捕获所有异常，绝不会在 panic 处理路径上再次 panic。
pub fn install_panic_hook(config: CrashConfig) {
    let mut guard = HOOK_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(state) = guard.as_mut() {
        state.config = config;
        return;
    }
    let previous: PreviousHook = Arc::from(panic::take_hook());
    *guard = Some(HookState {
        config,
        previous: Some(previous),
    });
    drop(guard);
    panic::set_hook(Box::new(handle_panic));
}

fn handle_panic(info: &PanicHookInfo<'_>) {
    let (config, previous) = {
        let guard = HOOK_STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_ref() {
            Some(state) => (Some(state.config.clone()), state.previous.clone()),
            None => (None, None),
        }
    };
    let Some(config) = config else {
        return;
    };
    // hook 必须吞掉自身一切失败/panic，避免二次 panic 覆盖原始崩溃。
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        let report = build_report_from_panic(&config, info);
        let _ = write_crash_report(&config, &report);
    }));
    if config.chain_previous_hook
        && let Some(previous) = previous
    {
        previous(info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn default_crash_dir_appends_crashes() {
        assert_eq!(
            default_crash_dir("/var/lib/bosk"),
            PathBuf::from("/var/lib/bosk/crashes")
        );
        assert_eq!(default_crash_dir("state"), PathBuf::from("state/crashes"));
    }

    #[test]
    fn report_format_contains_metadata_and_redacts() {
        let config = CrashConfig::new("ignored").with_app_version("2.3.4");
        let report = CrashReport {
            timestamp: UNIX_EPOCH + Duration::from_millis(1_709_210_096_789),
            app_version: config.app_version.clone(),
            os: "test-os".to_string(),
            arch: "test-arch".to_string(),
            thread_name: Some("worker".to_string()),
            message: "failed password=hunter2 https://u:p@host/x".to_string(),
            location: Some("src/lib.rs:10:5".to_string()),
            backtrace: Some("   0: frame with token=ghp_abcdef123456".to_string()),
        };
        let text = report.format_text();
        assert!(text.contains("timestamp: 2024-02-29T12:34:56.789Z"));
        assert!(text.contains("app_version: 2.3.4"));
        assert!(text.contains("os: test-os"));
        assert!(text.contains("arch: test-arch"));
        assert!(text.contains("thread: worker"));
        assert!(text.contains("location: src/lib.rs:10:5"));
        assert!(text.contains("password=hunter2"));

        let redacted = report.format_redacted(&Redactor::default());
        assert!(!redacted.contains("hunter2"));
        assert!(!redacted.contains("u:p@host"));
        assert!(!redacted.contains("ghp_abcdef123456"));
        assert!(redacted.contains("https://***@host/x"));
        assert!(redacted.contains("token=<redacted>"));
        assert!(redacted.contains("0: frame with"));
    }

    #[test]
    fn report_marks_unknown_fields() {
        let report = CrashReport {
            timestamp: UNIX_EPOCH,
            app_version: None,
            os: "os".to_string(),
            arch: "arch".to_string(),
            thread_name: None,
            message: "msg".to_string(),
            location: None,
            backtrace: None,
        };
        let text = report.format_text();
        assert!(text.contains("app_version: unknown"));
        assert!(text.contains("thread: <unnamed>"));
        assert!(text.contains("location: unknown"));
        assert!(text.contains("backtrace: <disabled>"));
        assert!(text.contains("message: msg"));
    }
}
