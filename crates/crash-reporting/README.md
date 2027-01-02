# crash-reporting — Bosk 崩溃上报与日志脱敏核心（issue #42 核心部分）

对应 `docs/plan.md` §7 Phase 3「崩溃上报与日志脱敏上线」、§10.9 红线 7
（凭据永不写日志 / 崩溃报告）与 GitHub issue #42 核心部分。本 crate 只交付
纯逻辑核心（日志、脱敏、panic hook / 崩溃报告）；应用入口接线
（`crates/app`）、UI、上传后端与开关设置留待后续 issue。不修改
`crates/ui-workbench`、`crates/github`、`crates/git-write`、根 `Cargo.toml`、
`docs/`、`LICENSE` 或任何既有 crate。

依赖：**零第三方依赖**（仅 `std`；回退栈使用 `std::backtrace::Backtrace`）。

## 能力与 API

| 能力 | API |
|---|---|
| 日志级别 | `LogLevel { Error, Warn, Info, Debug, Trace }`，`Error < Warn < Info < Debug < Trace`；`.as_str()`、`Display`、`FromStr`（大小写不敏感，`warning` 兼容 `warn`） |
| 日志记录 | `LogRecord { timestamp: SystemTime, level, target, message }`：`new` / `now` / `format_text()` / `format_redacted(&Redactor)` |
| 日志配置 | `LogConfig { dir, file_name（默认 `bosk.log`）, level（默认 `Info`）, max_bytes（默认 1 MiB）, keep_files（默认 3）, redactor }` + builder 方法 `with_*` |
| 文件 logger | `Logger::new(LogConfig) -> Result<Logger, LogError>`：`log` / `try_log` / `log_record` / `try_log_record` / `log_path` / `config` / `is_enabled`；`Clone` 共享同一 sink，线程安全 |
| 全局 logger | `init(LogConfig) -> Result<(), LogError>`（进程内一次）、`global_logger()`、`log(level, target, message)` 与 `error/warn/info/debug/trace(target, message)` 便捷函数；未初始化时静默忽略 |
| 默认目录 helper | `default_log_dir(state_dir) -> <state-dir>/logs`、`default_crash_dir(state_dir) -> <state-dir>/crashes`（路径由调用方传入） |
| 脱敏 | `redact(text) -> String`（默认规则）、`Redactor`（`new` / `with_token_prefixes` / `with_extra_token_prefixes` / `with_sensitive_keys` / `with_extra_sensitive_keys` / `redact`） |
| 崩溃配置 | `CrashConfig { crash_dir, app_version, chain_previous_hook（默认 true）, capture_backtrace（默认 true）, redactor }` + builder 方法 `with_*` |
| panic hook | `install_panic_hook(CrashConfig)`：可重复安装安全，首次安装捕获原 hook（默认系统 hook）并按配置链式调用 |
| 崩溃报告 | `CrashReport`（`build` / `format_text` / `format_redacted`）、`write_crash_report(&CrashConfig, &CrashReport) -> Result<PathBuf, CrashError>`、`capture_crash_report(&CrashConfig, message, location) -> Result<PathBuf, CrashError>` |
| 错误 | `LogError { Io, AlreadyInitialized }`、`CrashError { Io }`、`LogLevelParseError`，均实现 `Display + Error` |

## 用法

### 日志

```rust
use crash_reporting::{LogConfig, LogLevel, Logger, default_log_dir};

let config = LogConfig::new(default_log_dir("path/to/state"))
    .with_level(LogLevel::Debug)
    .with_max_bytes(2 * 1024 * 1024)
    .with_keep_files(5);
let logger = Logger::new(config)?;
logger.log(LogLevel::Info, "bosk::sync", "fetch started");
// 即使调用方没有显式 redact，sink 也会在写入前统一脱敏：
logger.log(
    LogLevel::Error,
    "bosk::github",
    "GET https://user:pass@example.com/repo failed (token=ghp_...)",
);
# Ok::<(), crash_reporting::LogError>(())
```

全局 logger：

```rust
use crash_reporting::{LogConfig, LogLevel, init};

init(LogConfig::new(crash_reporting::default_log_dir("path/to/state"))
    .with_level(LogLevel::Info))?;
crash_reporting::info("bosk::app", "started");
crash_reporting::warn("bosk::git", "remote slow");
# Ok::<(), crash_reporting::LogError>(())
```

### panic hook 与崩溃报告

```rust
use crash_reporting::{CrashConfig, capture_crash_report, default_crash_dir, install_panic_hook};

let crash_dir = default_crash_dir("path/to/state");
let config = CrashConfig::new(&crash_dir).with_app_version("0.1.0");
install_panic_hook(config.clone());
// 非 panic 的致命错误可手动落一份脱敏报告：
let report_path = capture_crash_report(&config, "fatal: index locked", Some("src/app.rs:88:13"))?;
# Ok::<(), crash_reporting::CrashError>(())
```

### 日志格式与轮转语义

- 单行格式：`<RFC3339 UTC> <LEVEL> <target>: <message>\n`，例如
  `2024-02-29T12:34:56.789Z INFO bosk::sync: fetch started`。
- 时间统一格式化为 UTC（纯 `std` 实现，不依赖系统时区）。
- **级别过滤**：配置的 `level` 是允许写入的最详细级别；`Info` 写入
  `Error/Warn/Info`，丢弃 `Debug/Trace`。被过滤的记录不落盘。
- **追加写**：`Logger::new` 以追加模式打开已有日志文件，并读取当前大小用于
  轮转判断；重启后继续追加而不是截断。
- **按大小轮转**：`max_bytes > 0` 时，写入某行会超过上限且当前文件非空时，
  先轮转再写入该行。轮转把 `bosk.log` 依次重命名为 `bosk.log.1`…
  `bosk.log.<keep_files>`，删除最旧文件；当前文件重新创建。
  `keep_files = 0` 表示不保留旧文件（轮转即删除旧当前文件后新建）。
  `max_bytes = 0` 关闭按大小轮转，文件无限追加。
- 单行长度本身超过 `max_bytes` 时仍会完整写入新文件（避免截断日志）；
  此时该文件会短暂超过 `max_bytes`，下一行写入前触发轮转。
- 轮转在 sink 互斥锁内完成，多线程并发写不会交错行；Windows 下先关闭文件
  句柄再重命名。

## 脱敏规则

脱敏在写入日志 / 崩溃报告**之前**强制应用（sink 内部兜底 + 显式
`redact` / `Redactor::redact`）。占位符统一为 `<redacted>`，URL 凭据沿用
`crates/git-engine` 的 `***@host` 风格。

固定执行顺序（纯字符串扫描，无正则依赖）：

1. **PEM 私钥块**：`-----BEGIN ... PRIVATE KEY-----` 至对应
   `-----END ... PRIVATE KEY-----` 整段替换为 `<redacted>`；覆盖 RSA / EC /
   OPENSSH / PKCS#8（`PRIVATE KEY`）/ `ENCRYPTED PRIVATE KEY`。未闭合块从
   BEGIN 行替换到文本末尾（防止只打码一半泄漏密钥体）。非私钥 PEM（如
   `BEGIN CERTIFICATE`）保留。
2. **URL 凭据**：`scheme://user:pass@host/...` → `scheme://***@host/...`，
   掩码整个 userinfo（含 user）。无 userinfo 的 URL 与正文里的邮箱
   `a@b.com` 不受影响。
3. **`Authorization` 头**：头名大小写不敏感（含 `Proxy-Authorization`），
   保留头名、冒号、空白与 scheme（`Bearer` / `Basic` / `Token`），凭据值
   替换为 `<redacted>`；支持引号包裹的值。
4. **常见 token 前缀**（可配置，匹配前缀后的 `[A-Za-z0-9_-]+` token 体，
   前缀须位于非 ASCII 字母数字边界，避免误伤 `task-runner` 这类单词）：
   默认前缀列表：`github_pat_`、`ghp_`、`gho_`、`ghu_`、`ghs_`、`ghr_`、
   `sk-`、`AKIA`、`ASIA`、`glpat-`、`xoxb-`、`xoxp-`、`npm_`、`pypi-`、
   `AIza`。可用 `Redactor::with_token_prefixes` 整体替换或
   `with_extra_token_prefixes` 追加。
5. **敏感键值**（键名大小写不敏感，可配置）：默认键名：`private_key`、
   `passphrase`、`credentials`、`credential`、`api_key`、`api-key`、
   `apikey`、`password`、`passwd`、`secret`、`token`。匹配形式：
   - `key=value` / `key: value`（分隔符两侧允许空白）；
   - 引号值：`key="value"`、`key='value'`、JSON `"key": "value"`（保留
     键名、引号与上下文，值替换为 `<redacted>`；未闭合引号打码到行尾）；
   - 带前缀键名：`DB_PASSWORD=...`、`ACCESS_TOKEN=...`（键名从非字母数字
     边界起匹配，前缀原样保留）；
   - 非引号值截至空白、`& , ; ) ] } " ' < > #`。
   - 空值（`password=`）不产生替换；未跟 `=` / `:` 的普通文本
     （`password reset required`）不误伤。

示例：

```text
输入：fetch https://alice:hunter2@github.com/org/repo.git
输出：fetch https://***@github.com/org/repo.git

输入：Authorization: Bearer ghp_abcdefghijklmnopqrstuvwxyz0123456789
输出：Authorization: Bearer <redacted>

输入：password=hunter2 api_key=key-123 credential=cred-456 code=ok
输出：password=<redacted> api_key=<redacted> credential=<redacted> code=ok
```

日志 sink 与崩溃报告写入都会对**整行/整份报告**再过一遍 `Redactor`；即使
`LogRecord::format_text()` 或 `CrashReport::format_text()` 被直接用于外部
输出，也请改用对应的 `format_redacted` / `redact`。测试断言
token / 密码 / 私钥不出现在日志文件与崩溃报告中。

## 崩溃报告格式与行为

- 文件：`<crash_dir>/crash-<timestamp>.txt`，`<timestamp>` 为 UTC
  `YYYYMMDD-HHMMSS-mmm`（例如 `crash-20240229-123456-789.txt`）。同一毫秒
  已存在时依次使用 `-1`、`-2` 后缀，不覆盖旧报告。
- 内容字段（按行）：

```text
Bosk crash report
timestamp: 2027-01-02T05:26:17.271Z
app_version: hook-test-1.0.0
os: windows
arch: x86_64
thread: helper_hook_default
location: crates/crash-reporting/tests/crash_report.rs:271:5
message: boom password=<redacted> ...
backtrace:
   0: std::backtrace_rs::backtrace::win64::trace
   ...
```

  - `message` 来自 panic payload（`&str` / `String`；其他 payload 记为
    `<non-string panic payload>`）或手动 `capture_crash_report` 消息；
    `location` 来自 `PanicHookInfo::location()`（`file:line:column`）；
    `thread` 来自 `std::thread::current().name()`（未命名线程显示
    `<unnamed>`）；`backtrace` 来自
    `std::backtrace::Backtrace::force_capture()`（可用
    `with_capture_backtrace(false)` 关闭，报告显示 `<disabled>`）。
  - `app_version` 由调用方通过 `CrashConfig::with_app_version` 传入，未知时
    显示 `unknown`；`os` / `arch` 来自 `std::env::consts::OS/ARCH`。
  - 报告写入前整体应用 `CrashConfig.redactor` 脱敏；`write_crash_report`
    同样兜底脱敏手动构造的 `CrashReport`。
- **panic hook 链**：
  - `install_panic_hook` 首次调用用 `panic::take_hook()` 捕获当前 hook 作为
    `previous`，安装本 crate 的 hook。panic 时先写报告，再在
    `chain_previous_hook = true`（默认）时调用 `previous`，因此系统默认 hook
    的 stderr 打印、`RUST_BACKTRACE` 行为或用户自定义 hook 均保留；设为
    `false` 时不调用 `previous`（静默写报告）。
  - 重复调用 `install_panic_hook` 安全：只更新内部配置，不重复包装 hook，
    一次 panic 只写一份报告、`previous` 只被调用一次。
  - hook 内部用 `catch_unwind` 包裹报告生成/写入并忽略写入失败，避免在
    panic 处理路径上二次 panic。

## 已知限制

- **仅捕获 Rust unwind panic**：不捕获段错误、abort、栈溢出、OOM 或进程被
  外部杀死；真正的进程级崩溃采集需要后续平台原生 minidump/信号处理接线。
- **不做上传**：仅落本地文件；上报后端、同意开关、保留期限清理、压缩与
  队列重试未实现。
- **应用入口与 UI 未接线**：`crates/app` 尚未调用 `init` /
  `install_panic_hook`，也未提供设置项或崩溃查看器。
- **脱敏是规则启发式，不是秘密扫描器**：未知格式的 token、无前缀密钥、
  非 `=`/`:` 键值写法（如 `password is hunter2`）、自然语言中的秘密、或
  base64/二进制载荷内的秘密不会被识别；应对未知来源日志调用方显式
  `redact` 或配置自定义前缀/键名。默认前缀列表可通过 `Redactor` 替换。
- **`Authorization` 头仅覆盖 Bearer / Basic / Token**；Digest 等带参数的
  认证头按无 scheme 情形只打码首个 token，后续参数可能保留，需自行扩展。
- **PEM 块匹配要求大写 `-----BEGIN` / `PRIVATE KEY-----`**；非标准大小写
  或畸形头可能漏检。
- **脱敏与格式假设**：URL userinfo 按 `://` 到首个 `/ ? #`、空白或引号/
  括号为止解析（最后一个 `@` 之前全掩码）；单行日志中嵌套多行消息不做
  转义，多行消息会占多行，但整段文本仍经脱敏。
- **轮转只保证单进程内互斥**：同一日志目录被多个进程同时写入时不做跨进程
  文件锁或轮转协调，可能互相覆盖/争用重命名；Windows 上跨进程重命名会
  失败（错误返回调用方或被 `log` 静默忽略）。
- **时间固定 UTC**：日志与崩溃报告时间戳均为 UTC，本地时区显示由 UI 负
  责；早于 Unix epoch 的时间钳到 `1970-01-01T00:00:00.000Z`。
- **backtrace 质量依赖构建符号**：release 剥离调试符号时只显示地址/
  符号缺省；`Backtrace` 文本为 `std` 默认格式（当前 Rust 版本不含
  `stack backtrace:` 标题行，直接为 `   0: ...` 帧列表），并非跨平台稳定
  ABI，测试只断言关键帧与字段存在。
- **级别过滤与轮转是同步文件 I/O**：每次写入直接 `write_all` + `flush`，
  未做异步队列或批量缓冲；极高频日志场景的开销由调用方评估。
- **平台覆盖**：本机 Windows 实测；macOS / Linux 由 PR CI 三平台测试覆盖。

## 测试

纯 `std` 测试（临时目录 + 子进程 panic，不 mock 文件系统与 panic 行为）：

- `src/redact.rs` 单元测试（12 项）：URL 凭据与普通 URL/邮箱、Authorization
  Bearer/Basic/Token/引号值、全部默认 token 前缀与边界/多 token、敏感键值
  （=`/`:`、JSON、单引号、环境变量前缀、空值/普通文本不误伤）、PEM
  私钥块（RSA/EC/CRLF/OPENSSH/ENCRYPTED/PKCS#8、未闭合、非私钥证书）、
  混合文本、幂等性、自定义前缀/键名、Unicode 上下文、空文本。
- `tests/crash_report.rs`（8 项 + 4 个 `#[ignore]` 子进程 helper）：
  - 手动 `capture_crash_report` 生成报告：元数据、位置、backtrace 帧、
    脱敏；关闭 backtrace 与自定义 redactor；
  - `write_crash_report` 兜底脱敏与同时间戳文件名冲突 `-1`；
  - 子进程 panic（`std::env::current_exe()` 运行 helper）→ 生成报告文件、
    内容含 panic 信息/位置/线程/backtrace 帧且已脱敏；
  - 默认链式保留原 panic hook 输出（stderr 含 `panicked at` 与消息）；
    `chain_previous_hook = false` 时不调用原 hook（stderr 无 `panicked at`）；
  - 预先安装的自定义 hook 被链式调用；重复安装只写一份报告、配置更新为
    最新、原 hook 只调用一次。
- `tests/global_logger.rs`（1 项）：`init` 全局日志、脱敏、级别过滤、二次
  `init` 返回 `AlreadyInitialized`。
- `tests/logging.rs`（9 项）：默认目录 helper；追加写与行格式；level 过滤；
  日志文件脱敏（含自定义 redactor 规则）；按大小轮转 + `keep_files` 淘汰；
  `keep_files = 0`；已有超限文件先轮转；8 线程 × 50 条并发写入完整、无
  交错、无秘密泄漏。
- `src/log.rs` / `src/crash.rs` / `src/time.rs` 单元测试（10 项）：级别
  顺序/解析、记录格式与 UTC 精确时间、崩溃报告格式与未知字段、目录 helper。
- doc-test（1 项）：库文档示例编译。

## 验证命令

```sh
cargo +1.99.1 fmt -p crash-reporting -- --check
cargo clippy -p crash-reporting --all-targets -- -D warnings
cargo test -p crash-reporting
cargo build --release -p crash-reporting
```

## 修改记录

- 2027-01：Bosk issue #42 核心落地（`crates/crash-reporting`，零新依赖；
  不触碰 UI、`crates/github`、`crates/git-write` 或既有 crate）。
