//! 集成测试公共工具：
//! - 本地 `127.0.0.1` 真实 TCP HTTP mock server（接受连接后显式 `set_nonblocking(false)`，
//!   避免 Windows Winsock 继承非阻塞标志导致 Connection aborted）；
//! - 标准 ZIP 构建器（Stored / Deflate，带 CRC32）；
//! - 真实 rustc 编译带内置版本号的桩可执行文件（用于 0.1.0 -> 0.2.0 真进程替换实测）。

#![allow(dead_code)]

use std::{
    fs,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// 自清理临时目录（Drop 重试删除，兼容 Windows 文件句柄延迟释放）。
pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "bosk-updater-it-{tag}-{}-{id}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.path.join(rel.as_ref())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        for _ in 0..20 {
            if !self.path.exists() {
                return;
            }
            if fs::remove_dir_all(&self.path).is_ok() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| *k == lower)
            .map(|(_, v)| v.as_str())
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or(&self.target)
    }
}

#[derive(Debug, Clone)]
pub struct MockResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// 写响应前先睡毫秒数（模拟慢服务端触发客户端超时）。
    pub delay_before_ms: u64,
    /// 分块写 body 时每块之间的间隔毫秒数（配合 `chunk_size` 模拟慢流下载）。
    pub chunk_size: usize,
    pub chunk_delay_ms: u64,
    /// 是否省略 Content-Length（close-delimited 响应，用于测试无 Content-Length 流式上限）。
    pub omit_content_length: bool,
}

impl MockResponse {
    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.into().into_bytes(),
            delay_before_ms: 0,
            chunk_size: 0,
            chunk_delay_ms: 0,
            omit_content_length: false,
        }
    }

    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_string(), content_type.to_string())],
            body,
            delay_before_ms: 0,
            chunk_size: 0,
            chunk_delay_ms: 0,
            omit_content_length: false,
        }
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self::bytes(
            status,
            "text/plain; charset=utf-8",
            body.into().into_bytes(),
        )
    }

    pub fn not_found() -> Self {
        Self::text(404, "not found")
    }

    pub fn server_error() -> Self {
        Self::text(500, "internal server error (mock)")
    }

    pub fn with_delay_ms(mut self, ms: u64) -> Self {
        self.delay_before_ms = ms;
        self
    }

    pub fn with_streaming(mut self, chunk_size: usize, chunk_delay_ms: u64) -> Self {
        self.chunk_size = chunk_size;
        self.chunk_delay_ms = chunk_delay_ms;
        self
    }

    pub fn without_content_length(mut self) -> Self {
        self.omit_content_length = true;
        self
    }
}

pub struct MockServer {
    addr: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    pub fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        Self::start_with_addr("127.0.0.1:0", handler)
    }

    pub fn start_with_addr<A: std::net::ToSocketAddrs, F>(bind_addr: A, handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(bind_addr).expect("bind local mock server");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let addr = listener.local_addr().expect("local addr").to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(handler);
        let reqs_clone = requests.clone();
        let stop_clone = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_clone.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Windows 下非阻塞 listener 接出的 socket 会继承非阻塞属性，必须改回阻塞。
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
                        let handler = handler.clone();
                        let reqs = reqs_clone.clone();
                        thread::spawn(move || {
                            serve_one(&mut stream, handler.as_ref(), &reqs);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn port(&self) -> u16 {
        self.addr.rsplit(':').next().unwrap().parse().unwrap()
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url(), path)
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn count_path(&self, path: &str) -> usize {
        self.requests().iter().filter(|r| r.path() == path).count()
    }

    pub fn total_requests(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(&self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_one(
    stream: &mut TcpStream,
    handler: &(dyn Fn(&RecordedRequest) -> MockResponse + Send + Sync),
    reqs: &Mutex<Vec<RecordedRequest>>,
) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 128 * 1024 {
            return;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let recorded = RecordedRequest {
        method,
        target,
        headers,
    };
    reqs.lock().unwrap().push(recorded.clone());

    let resp = handler(&recorded);
    if resp.delay_before_ms > 0 {
        thread::sleep(Duration::from_millis(resp.delay_before_ms));
    }
    let reason = match resp.status {
        200 => "OK",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let mut head_out = format!("HTTP/1.1 {} {}\r\n", resp.status, reason);
    let has_ct = resp
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
    if !has_ct {
        head_out.push_str("Content-Type: application/octet-stream\r\n");
    }
    for (k, v) in &resp.headers {
        head_out.push_str(&format!("{k}: {v}\r\n"));
    }
    if !resp.omit_content_length {
        head_out.push_str(&format!("Content-Length: {}\r\n", resp.body.len()));
    }
    head_out.push_str("Connection: close\r\n\r\n");
    if stream.write_all(head_out.as_bytes()).is_err() {
        return;
    }
    if resp.chunk_size > 0 && resp.body.len() > resp.chunk_size {
        for part in resp.body.chunks(resp.chunk_size) {
            if stream.write_all(part).is_err() || stream.flush().is_err() {
                break;
            }
            if resp.chunk_delay_ms > 0 {
                thread::sleep(Duration::from_millis(resp.chunk_delay_ms));
            }
        }
    } else if stream.write_all(&resp.body).is_err() {
        return;
    }
    let _ = stream.flush();
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------------- ZIP writer (Stored + Deflate, valid CRC32) ----------------

fn crc32_bytes(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
        }
    }
    crc ^ 0xFFFF_FFFF
}

/// 构造标准 ZIP 字节（可被我们的提取器及系统解压工具读取）。
pub fn make_zip(entries: &[(String, Vec<u8>)], deflate: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let method: u16 = if deflate { 8 } else { 0 };

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32_bytes(data);
        let compressed: Vec<u8> = if deflate {
            use flate2::{Compression, write::DeflateEncoder};
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).unwrap();
            enc.finish().unwrap()
        } else {
            data.clone()
        };

        let local_offset = out.len() as u32;
        // Local File Header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        // Central Directory Header
        let base_name = name.rsplit('/').next().unwrap_or(name);
        let unix_mode: u32 =
            if base_name.ends_with(".exe") || name.contains("MacOS/") || !base_name.contains('.') {
                0o755
            } else {
                0o644
            };
        let external_attrs: u32 = (unix_mode | 0o100000) << 16;
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&0x0314u16.to_le_bytes()); // version made by (unix)
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&external_attrs.to_le_bytes());
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);

    // EOCD
    let count = entries.len() as u16;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

// ---------------- 真实 rustc 桩程序编译 ----------------

/// 主二进制文件名（跟随当前目标平台可执行后缀，但基础名可用 `ui-workbench` 以贴近 Bosk 布局）。
pub fn stub_exe_name() -> String {
    if cfg!(windows) {
        "ui-workbench.exe".to_string()
    } else {
        "ui-workbench".to_string()
    }
}

/// 通过真实 `rustc` 编译一个带编译期内置 `APP_VERSION` 的原生可执行文件：
/// - `--version`：打印 `bosk-stub <version>` 后退出 0；
/// - `--self-check`：打印 `version=<version>`；若 `healthy == false` 以退出码 42 失败；
/// - `--report-version <file>`：把自身编译版本、`current_exe()` 与 PID 写入 JSON 文件并打印版本；
/// - `--serve-until-file <signal_file>`：模拟常驻 GUI 进程（先写 `<signal>.started` 再轮询等文件）；
/// - `--update-and-exit <updater_bin> <endpoint> <install_dir> <staging_dir> <cli_out> <restart_report> <expected_substr>`：
///   调用真实 `bosk-updater install-and-restart ...` CLI 派生更新助手后自身退出（模拟用户点击「安装并重启」）。
pub fn compile_stub_app(dir: &Path, version: &str, healthy: bool) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let out_exe = dir.join(stub_exe_name());
    let src_path = dir.join(format!("stub-{version}-{healthy}.rs"));
    let code = r#"
use std::env;
use std::fs;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

const APP_VERSION: &str = "__VERSION__";
const HEALTHY: bool = __HEALTHY__;

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("bosk-stub {}: missing mode arg", APP_VERSION);
        std::process::exit(2);
    }
    match args[1].as_str() {
        "--version" | "-V" => {
            println!("bosk-stub {}", APP_VERSION);
        }
        "--self-check" => {
            println!("version={}", APP_VERSION);
            if !HEALTHY {
                eprintln!("stub self-check FAILED for {}", APP_VERSION);
                std::process::exit(42);
            }
        }
        "--report-version" => {
            let out = args.get(2).expect("--report-version needs output path");
            let exe = env::current_exe().unwrap();
            let body = format!(
                "{{\"version\":\"{}\",\"exe\":\"{}\",\"pid\":{}}}\n",
                APP_VERSION,
                json_escape(&exe.display().to_string()),
                std::process::id()
            );
            if let Some(parent) = std::path::Path::new(out).parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(out, body).unwrap();
            println!("reported version={}", APP_VERSION);
        }
        "--serve-until-file" => {
            let sig = args.get(2).expect("need signal file");
            fs::write(format!("{}.started", sig), APP_VERSION).unwrap();
            for _ in 0..1200 {
                if std::path::Path::new(sig).exists() {
                    println!("old {} exiting cleanly", APP_VERSION);
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            std::process::exit(5);
        }
        "--update-and-exit" => {
            // args: 2 updater_bin, 3 endpoint, 4 install_dir, 5 staging_dir,
            //       6 cli_out, 7 restart_report, 8 verify_expect (optional)
            let updater_bin = &args[2];
            let endpoint = &args[3];
            let install_dir = &args[4];
            let staging_dir = &args[5];
            let cli_out = &args[6];
            let restart_report = &args[7];
            let verify_expect = args.get(8).map(String::as_str).unwrap_or("version=");
            let exe_name = std::path::Path::new(&args[0])
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let mut cmd = Command::new(updater_bin);
            cmd
                .arg("install-and-restart")
                .arg("--endpoint").arg(endpoint)
                .arg("--current-version").arg(APP_VERSION)
                .arg("--install-dir").arg(install_dir)
                .arg("--binary-name").arg(&exe_name)
                .arg("--staging-dir").arg(staging_dir)
                .arg("--wait-pid").arg(std::process::id().to_string())
                .arg("--wait-timeout-secs").arg("60")
                .arg("--restart-arg").arg("--report-version")
                .arg("--restart-arg").arg(restart_report)
                .arg("--verify-arg").arg("--self-check")
                .arg("--verify-expect").arg(verify_expect);
            // 追加调用方透传的额外 CLI 参数（如 `-- --public-key ... --require-signature`）。
            let extra_start = if args.get(9).map(String::as_str) == Some("--") { 10 } else { 9 };
            if args.len() > extra_start {
                cmd.args(&args[extra_start..]);
            }
            fs::create_dir_all(std::path::Path::new(cli_out).parent().unwrap()).unwrap();
            // 用文件重定向 + .status()（而非 .output() 管道）等待 bosk-updater CLI 自身退出：
            // CLI 只负责派生脱离进程树的 --apply-update 助手后立即退出；助手随后等待本进程退出。
            // 若用 .output() 管道，Windows 下孙进程继承管道写句柄会让 .output() 等 EOF 形成互等。
            let out_f = fs::File::create(cli_out).unwrap();
            let err_f = out_f.try_clone().unwrap();
            let status = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::from(out_f))
                .stderr(Stdio::from(err_f))
                .status()
                .expect("spawn bosk-updater CLI");
            println!("old {} spawned updater (cli exit {:?}) and now exits", APP_VERSION, status.code());
            if !status.success() {
                std::process::exit(9);
            }
        }
        other => {
            eprintln!("unknown stub arg: {}", other);
            std::process::exit(3);
        }
    }
}
"#
    .replace("__VERSION__", version)
    .replace("__HEALTHY__", if healthy { "true" } else { "false" });
    fs::write(&src_path, code).unwrap();

    let rustc = real_rustc_path();
    let status = Command::new(&rustc)
        .arg("--edition=2021")
        .arg("--crate-name=bosk_stub_app")
        .arg("-C")
        .arg("debuginfo=0")
        .arg("-o")
        .arg(&out_exe)
        .arg(&src_path)
        .status()
        .expect("invoke rustc for stub app");
    assert!(
        status.success(),
        "rustc failed to compile stub app {version}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&out_exe, fs::Permissions::from_mode(0o755)).unwrap();
    }
    out_exe
}

/// 解析真正的 rustc 二进制（绕过 `~/.cargo/bin` 0 字节/wrapper 代理，直接找 sysroot/bin/rustc）。
pub fn real_rustc_path() -> PathBuf {
    if let Ok(r) = std::env::var("RUSTC")
        && !r.trim().is_empty()
    {
        let p = PathBuf::from(&r);
        if p.is_file() && p.metadata().map(|m| m.len() > 1024).unwrap_or(false) {
            return p;
        }
    }
    let out = Command::new("rustc")
        .arg("--print")
        .arg("sysroot")
        .output()
        .expect("run rustc --print sysroot");
    let sysroot = String::from_utf8(out.stdout).unwrap().trim().to_string();
    let candidate = if cfg!(windows) {
        Path::new(&sysroot).join("bin").join("rustc.exe")
    } else {
        Path::new(&sysroot).join("bin").join("rustc")
    };
    assert!(
        candidate.is_file(),
        "sysroot rustc not found at {}",
        candidate.display()
    );
    candidate
}

/// 运行指定可执行文件 `--version` 并返回 stdout。
pub fn run_version(exe: &Path) -> String {
    let out = Command::new(exe)
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(
        out.status.success(),
        "stub --version failed: {:?}",
        out.status
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// 读取版本报告 JSON 的 `version` 字段。
pub fn read_report_version(path: &Path) -> String {
    let text = fs::read_to_string(path).expect("read report json");
    let v: serde_json::Value = serde_json::from_str(&text).expect("parse report json");
    v["version"].as_str().unwrap().to_string()
}

/// 等待路径文件出现（超时 panic）。
pub fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if path.is_file() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!(
        "timed out waiting for file {} after {:?}",
        path.display(),
        timeout
    );
}

/// 包内主可执行文件相对路径名。
pub fn bundle_binary_name() -> &'static str {
    if cfg!(windows) {
        "ui-workbench.exe"
    } else {
        "ui-workbench"
    }
}

pub fn platform_label() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

pub fn arch_label() -> String {
    updater::UpdaterConfig::default().arch_name()
}

pub fn asset_name_for_current_target(version: &str) -> String {
    format!("bosk-{version}-{}-{}.zip", platform_label(), arch_label())
}
