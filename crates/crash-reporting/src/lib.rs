//! crash-reporting：Bosk 崩溃上报与日志脱敏核心（`docs/plan.md` §7 Phase 3、
//! §10.9 红线 7、GitHub issue #42 核心部分）。
//!
//! 纯逻辑、零第三方依赖（仅 `std`），不包含 UI 或上传后端；应用入口接线与
//! 界面留待后续 issue。
//!
//! # 模块
//! - [`redact`]：文本脱敏 [`redact`] / [`Redactor`]。覆盖 URL 凭据
//!   （`scheme://user:pass@host` → `scheme://***@host`）、`Authorization:
//!   Bearer/Basic/Token` 头、常见 token 前缀（`ghp_` / `gho_` / `ghu_` /
//!   `ghs_` / `ghr_` / `github_pat_` / `sk-` / `AKIA` 等，可配置）、敏感
//!   键值（`password=` / `token=` / `secret=` / `api_key=` / `credential=`
//!   等，支持引号与 JSON 风格）以及 PEM 私钥块（`-----BEGIN ... PRIVATE
//!   KEY-----` 至 `-----END ... PRIVATE KEY-----`）。
//! - [`log`]：日志级别 [`LogLevel`]、日志记录 [`LogRecord`]、按大小轮转的
//!   文件 sink 与 [`Logger`]，以及全局 [`init`] + 便捷函数。日志在写入前
//!   统一过 [`Redactor`]（sink 兜底），即使调用方忘记显式脱敏也不会把
//!   token / 密码 / 私钥写进文件。
//! - [`crash`]：panic hook [`install_panic_hook`] 与崩溃报告
//!   [`capture_crash_report`]。报告写入 `<crash_dir>/crash-<timestamp>.txt`，
//!   写入前整体脱敏；默认链式调用原 panic hook（保留默认打印行为），可配置
//!   关闭；重复安装安全且只安装一次 hook。
//!
//! # 路径 helper
//! 调用方传入应用 state 目录：
//! - 默认日志目录：[`default_log_dir`]（`<state-dir>/logs/`）
//! - 默认崩溃目录：[`default_crash_dir`]（`<state-dir>/crashes/`）
//!
//! # 示例
//! ```no_run
//! use crash_reporting::{
//!     CrashConfig, LogConfig, default_log_dir, init, install_panic_hook,
//! };
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let state_dir = std::path::Path::new("state");
//! init(LogConfig::new(default_log_dir(state_dir)))?;
//! crash_reporting::info("bosk::app", "started");
//! install_panic_hook(CrashConfig::new(crash_reporting::default_crash_dir(state_dir)).with_app_version("0.1.0"));
//! # Ok(())
//! # }
//! ```

pub mod crash;
pub mod log;
pub mod redact;
mod time;

pub use crash::{
    CrashConfig, CrashError, CrashReport, capture_crash_report, default_crash_dir,
    install_panic_hook, write_crash_report,
};
pub use log::{
    LogConfig, LogError, LogLevel, LogLevelParseError, LogRecord, Logger, debug, default_log_dir,
    error, global_logger, info, init, log, trace, warn,
};
pub use redact::{Redactor, redact};
