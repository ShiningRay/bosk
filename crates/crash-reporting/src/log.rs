//! 分级日志、格式化、按大小轮转的文件 sink 与全局 logger。

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use crate::redact::Redactor;
use crate::time::format_utc;

/// 日志级别（由严重到详细：`Error < Warn < Info < Debug < Trace`）。
///
/// logger 配置的 `level` 是允许输出的最详细级别：例如 `Info` 会写入
/// `Error` / `Warn` / `Info`，丢弃 `Debug` / `Trace`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogLevel {
    /// 错误。
    Error,
    /// 警告。
    Warn,
    /// 信息。
    Info,
    /// 调试。
    Debug,
    /// 跟踪。
    Trace,
}

impl LogLevel {
    /// 大写名称（写入日志行）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
        }
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// [`str::parse`] 解析 [`LogLevel`] 失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLevelParseError {
    input: String,
}

impl fmt::Display for LogLevelParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid log level {:?} (expected error, warn, info, debug or trace)",
            self.input
        )
    }
}

impl std::error::Error for LogLevelParseError {}

impl FromStr for LogLevel {
    type Err = LogLevelParseError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input.trim().to_ascii_lowercase().as_str() {
            "error" => Ok(Self::Error),
            "warn" | "warning" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            "trace" => Ok(Self::Trace),
            _ => Err(LogLevelParseError {
                input: input.to_string(),
            }),
        }
    }
}

/// 默认日志目录：`<state-dir>/logs/`。`state_dir` 由调用方传入。
pub fn default_log_dir(state_dir: impl AsRef<Path>) -> PathBuf {
    state_dir.as_ref().join("logs")
}

/// logger 配置。
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// 日志目录（不存在时自动创建）。
    pub dir: PathBuf,
    /// 当前日志文件名（旧文件轮转为 `<file_name>.1`、`<file_name>.2`…）。
    pub file_name: String,
    /// 允许写入的最详细级别。
    pub level: LogLevel,
    /// 单文件字节上限；`0` 表示关闭按大小轮转（无限追加）。
    pub max_bytes: u64,
    /// 轮转时保留的旧文件数量（`0` 表示不保留旧文件，轮转即清空当前文件）。
    pub keep_files: usize,
    /// 写入前统一应用的脱敏器。
    pub redactor: Redactor,
}

impl LogConfig {
    /// 默认日志文件名。
    pub const DEFAULT_FILE_NAME: &'static str = "bosk.log";
    /// 默认单文件上限：1 MiB。
    pub const DEFAULT_MAX_BYTES: u64 = 1024 * 1024;
    /// 默认保留旧文件数：3。
    pub const DEFAULT_KEEP_FILES: usize = 3;

    /// 以日志目录构造默认配置（`Info` 级别、1 MiB、保留 3 个旧文件）。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            file_name: Self::DEFAULT_FILE_NAME.to_string(),
            level: LogLevel::Info,
            max_bytes: Self::DEFAULT_MAX_BYTES,
            keep_files: Self::DEFAULT_KEEP_FILES,
            redactor: Redactor::default(),
        }
    }

    /// 设置日志文件名。
    pub fn with_file_name(mut self, file_name: impl Into<String>) -> Self {
        self.file_name = file_name.into();
        self
    }

    /// 设置级别过滤阈值。
    pub fn with_level(mut self, level: LogLevel) -> Self {
        self.level = level;
        self
    }

    /// 设置单文件字节上限（`0` 关闭轮转）。
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// 设置保留旧文件数量。
    pub fn with_keep_files(mut self, keep_files: usize) -> Self {
        self.keep_files = keep_files;
        self
    }

    /// 设置脱敏器。
    pub fn with_redactor(mut self, redactor: Redactor) -> Self {
        self.redactor = redactor;
        self
    }
}

/// 一条结构化日志记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    /// 记录时间（UTC 格式化输出）。
    pub timestamp: SystemTime,
    /// 级别。
    pub level: LogLevel,
    /// 模块 / 目标。
    pub target: String,
    /// 消息正文。
    pub message: String,
}

impl LogRecord {
    /// 用显式时间戳构造记录（测试 / 回放）。
    pub fn new(
        level: LogLevel,
        target: impl Into<String>,
        message: impl Into<String>,
        timestamp: SystemTime,
    ) -> Self {
        Self {
            timestamp,
            level,
            target: target.into(),
            message: message.into(),
        }
    }

    /// 用当前时间构造记录。
    pub fn now(level: LogLevel, target: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(level, target, message, SystemTime::now())
    }

    /// 格式化为单行日志文本：`<RFC3339 UTC> <LEVEL> <target>: <message>\n`。
    ///
    /// 本方法**不脱敏**；直接写入外部前请调用 [`LogRecord::format_redacted`]
    /// 或直接用 [`Logger`]（sink 内部强制脱敏）。
    pub fn format_text(&self) -> String {
        format!(
            "{} {} {}: {}\n",
            format_utc(self.timestamp),
            self.level.as_str(),
            self.target,
            self.message
        )
    }

    /// 格式化并应用脱敏器后的日志文本。
    pub fn format_redacted(&self, redactor: &Redactor) -> String {
        redactor.redact(&self.format_text())
    }
}

/// 日志错误。
#[derive(Debug)]
pub enum LogError {
    /// 文件系统操作失败。
    Io(io::Error),
    /// 全局 logger 已经初始化。
    AlreadyInitialized,
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "crash-reporting log io error: {error}"),
            Self::AlreadyInitialized => {
                f.write_str("crash-reporting global logger already initialized")
            }
        }
    }
}

impl std::error::Error for LogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::AlreadyInitialized => None,
        }
    }
}

impl From<io::Error> for LogError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

struct FileSink {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    max_bytes: u64,
    keep_files: usize,
}

impl FileSink {
    fn open(dir: PathBuf, file_name: &str) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let path = dir.join(file_name);
        let (file, size) = open_append(&path)?;
        Ok(Self {
            path,
            file: Some(file),
            size,
            max_bytes: 0,
            keep_files: 0,
        })
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let bytes = line.as_bytes();
        let len = bytes.len() as u64;
        if self.max_bytes > 0 && self.size > 0 && self.size.saturating_add(len) > self.max_bytes {
            self.rotate()?;
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("log file is not open"))?;
        file.write_all(bytes)?;
        file.flush()?;
        self.size = self.size.saturating_add(len);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        let result = self.rotate_inner();
        if result.is_err() {
            // 尽力恢复当前文件句柄，避免后续写入全部失败。
            if let Ok((file, size)) = open_append(&self.path) {
                self.file = Some(file);
                self.size = size;
            }
        }
        result
    }

    fn rotate_inner(&mut self) -> io::Result<()> {
        // Windows 下打开中的文件不能重命名：先关闭当前句柄。
        drop(self.file.take());
        if self.keep_files == 0 {
            remove_file_if_exists(&self.path)?;
        } else {
            let oldest = rotated_path(&self.path, self.keep_files);
            remove_file_if_exists(&oldest)?;
            for index in (1..self.keep_files).rev() {
                let from = rotated_path(&self.path, index);
                let to = rotated_path(&self.path, index + 1);
                if from.exists() {
                    remove_file_if_exists(&to)?;
                    fs::rename(&from, &to)?;
                }
            }
            let first = rotated_path(&self.path, 1);
            remove_file_if_exists(&first)?;
            if self.path.exists() {
                fs::rename(&self.path, &first)?;
            }
        }
        let (file, size) = open_append(&self.path)?;
        self.file = Some(file);
        self.size = size;
        Ok(())
    }
}

fn open_append(path: &Path) -> io::Result<(File, u64)> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let size = file.metadata()?.len();
    Ok((file, size))
}

fn remove_file_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn rotated_path(path: &Path, index: usize) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

struct LoggerInner {
    config: LogConfig,
    sink: Mutex<FileSink>,
}

/// 线程安全的文件 logger（可克隆共享）。
#[derive(Clone)]
pub struct Logger {
    inner: Arc<LoggerInner>,
}

impl Logger {
    /// 按配置创建 logger：自动创建日志目录，并以追加模式打开日志文件
    /// （读取已有文件大小用于轮转判断）。
    pub fn new(config: LogConfig) -> Result<Self, LogError> {
        if config.file_name.is_empty() {
            return Err(LogError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "log file_name must not be empty",
            )));
        }
        let mut sink = FileSink::open(config.dir.clone(), &config.file_name)?;
        sink.max_bytes = config.max_bytes;
        sink.keep_files = config.keep_files;
        Ok(Self {
            inner: Arc::new(LoggerInner {
                config,
                sink: Mutex::new(sink),
            }),
        })
    }

    /// 当前配置。
    pub fn config(&self) -> &LogConfig {
        &self.inner.config
    }

    /// 当前日志文件路径（不含轮转文件）。
    pub fn log_path(&self) -> PathBuf {
        self.inner.config.dir.join(&self.inner.config.file_name)
    }

    /// 该级别是否会被写入（受配置级别过滤）。
    pub fn is_enabled(&self, level: LogLevel) -> bool {
        level <= self.inner.config.level
    }

    /// 写入一条日志（最佳努力：I/O 失败不 panic，也不打断调用方）。
    pub fn log(&self, level: LogLevel, target: &str, message: &str) {
        let record = LogRecord::now(level, target, message);
        let _ = self.try_log_record(&record);
    }

    /// 写入一条日志并返回 I/O 错误（供测试或需要感知写入失败的调用方）。
    pub fn try_log(&self, level: LogLevel, target: &str, message: &str) -> Result<(), LogError> {
        let record = LogRecord::now(level, target, message);
        self.try_log_record(&record)
    }

    /// 写入一条显式 [`LogRecord`]（仍受级别过滤，并在 sink 内脱敏）。
    pub fn log_record(&self, record: &LogRecord) {
        let _ = self.try_log_record(record);
    }

    /// 写入一条显式 [`LogRecord`] 并返回结果。
    pub fn try_log_record(&self, record: &LogRecord) -> Result<(), LogError> {
        if record.level > self.inner.config.level {
            return Ok(());
        }
        // 显式 format_text() 保留原始内容；sink 在此统一兜底脱敏。
        let line = self.inner.config.redactor.redact(&record.format_text());
        let mut sink = self
            .inner
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sink.write_line(&line)?;
        Ok(())
    }
}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logger")
            .field("dir", &self.inner.config.dir)
            .field("file_name", &self.inner.config.file_name)
            .field("level", &self.inner.config.level)
            .field("max_bytes", &self.inner.config.max_bytes)
            .field("keep_files", &self.inner.config.keep_files)
            .finish()
    }
}

static GLOBAL_LOGGER: OnceLock<Logger> = OnceLock::new();

/// 设置全局 logger（进程内只能初始化一次）。
///
/// 重复调用返回 [`LogError::AlreadyInitialized`]。
pub fn init(config: LogConfig) -> Result<(), LogError> {
    if GLOBAL_LOGGER.get().is_some() {
        return Err(LogError::AlreadyInitialized);
    }
    let logger = Logger::new(config)?;
    GLOBAL_LOGGER
        .set(logger)
        .map_err(|_| LogError::AlreadyInitialized)
}

/// 取全局 logger（若尚未 [`init`] 则返回 `None`）。
pub fn global_logger() -> Option<&'static Logger> {
    GLOBAL_LOGGER.get()
}

/// 通过全局 logger 写日志；未初始化时静默忽略。
pub fn log(level: LogLevel, target: &str, message: &str) {
    if let Some(logger) = GLOBAL_LOGGER.get() {
        logger.log(level, target, message);
    }
}

/// 通过全局 logger 写 `ERROR` 日志；未初始化时静默忽略。
pub fn error(target: &str, message: &str) {
    log(LogLevel::Error, target, message);
}

/// 通过全局 logger 写 `WARN` 日志；未初始化时静默忽略。
pub fn warn(target: &str, message: &str) {
    log(LogLevel::Warn, target, message);
}

/// 通过全局 logger 写 `INFO` 日志；未初始化时静默忽略。
pub fn info(target: &str, message: &str) {
    log(LogLevel::Info, target, message);
}

/// 通过全局 logger 写 `DEBUG` 日志；未初始化时静默忽略。
pub fn debug(target: &str, message: &str) {
    log(LogLevel::Debug, target, message);
}

/// 通过全局 logger 写 `TRACE` 日志；未初始化时静默忽略。
pub fn trace(target: &str, message: &str) {
    log(LogLevel::Trace, target, message);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn level_order_and_filtering_semantics() {
        assert!(LogLevel::Error < LogLevel::Warn);
        assert!(LogLevel::Warn < LogLevel::Info);
        assert!(LogLevel::Info < LogLevel::Debug);
        assert!(LogLevel::Debug < LogLevel::Trace);
        assert_eq!(LogLevel::Error.as_str(), "ERROR");
        assert_eq!(LogLevel::Trace.to_string(), "TRACE");
    }

    #[test]
    fn level_parsing_is_case_insensitive() {
        assert_eq!("info".parse::<LogLevel>().unwrap(), LogLevel::Info);
        assert_eq!("WARNING".parse::<LogLevel>().unwrap(), LogLevel::Warn);
        assert_eq!(" error ".parse::<LogLevel>().unwrap(), LogLevel::Error);
        assert!("verbose".parse::<LogLevel>().is_err());
    }

    #[test]
    fn record_formatting_is_exact_and_deterministic() {
        let record = LogRecord::new(
            LogLevel::Warn,
            "bosk::sync",
            "retrying fetch",
            UNIX_EPOCH + Duration::from_millis(1_709_210_096_789),
        );
        assert_eq!(
            record.format_text(),
            "2024-02-29T12:34:56.789Z WARN bosk::sync: retrying fetch\n"
        );
    }

    #[test]
    fn record_format_redacted_masks_secrets() {
        let record = LogRecord::new(
            LogLevel::Error,
            "bosk::github",
            "token=ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            UNIX_EPOCH,
        );
        let line = record.format_redacted(&Redactor::default());
        assert_eq!(
            line,
            "1970-01-01T00:00:00.000Z ERROR bosk::github: token=<redacted>\n"
        );
    }

    #[test]
    fn default_log_dir_appends_logs() {
        assert_eq!(
            default_log_dir("/var/lib/bosk"),
            PathBuf::from("/var/lib/bosk/logs")
        );
        assert_eq!(default_log_dir("state"), PathBuf::from("state/logs"));
    }
}
