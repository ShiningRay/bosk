#![allow(dead_code)]

//! 本地 mock HTTP server（std::net::TcpListener；不联网），供签名 UI 集成
//! 测试验证 GitHub 公钥上传 / 列表 / 删除与 commit verification 请求。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use github::GitHubHost;

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn path(&self) -> &str {
        self.target
            .split('?')
            .next()
            .unwrap_or(self.target.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct MockResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl MockResponse {
    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.into().into_bytes(),
        }
    }

    pub fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }
}

pub struct MockServer {
    addr: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

type MockHandler = dyn Fn(&RecordedRequest) -> MockResponse + Send + Sync;

impl MockServer {
    pub fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind local mock server");
        listener
            .set_nonblocking(true)
            .expect("set mock listener nonblocking");
        let addr = listener.local_addr().expect("mock addr").to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler: Arc<MockHandler> = Arc::new(handler);
        let handled_requests = requests.clone();
        let handled_stop = stop.clone();
        let handle = thread::spawn(move || {
            while !handled_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let handler = handler.clone();
                        let requests = handled_requests.clone();
                        thread::spawn(move || {
                            handle_connection(stream, handler.as_ref(), &requests)
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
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

    pub fn host(&self) -> GitHubHost {
        GitHubHost::from_base_url(&format!("http://{}", self.addr)).expect("mock base url")
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .expect("mock requests mutex poisoned")
            .clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests
            .lock()
            .expect("mock requests mutex poisoned")
            .len()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(&self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    handler: &MockHandler,
    requests: &Mutex<Vec<RecordedRequest>>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut buffer = Vec::new();
    loop {
        let header_end = loop {
            if let Some(pos) = find_subslice(&buffer, b"\r\n\r\n") {
                break Some(pos);
            }
            if buffer.len() > 1024 * 1024 || !read_more(&mut stream, &mut buffer) {
                break None;
            }
        };
        let Some(header_end) = header_end else {
            break;
        };
        let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or("");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();
        let version = parts.next().unwrap_or("HTTP/1.1").to_string();
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                let name = name.trim().to_ascii_lowercase();
                let value = value.trim().to_string();
                if name == "content-length" {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.push((name, value));
            }
        }
        let body_start = header_end + 4;
        while buffer.len() < body_start + content_length {
            if !read_more(&mut stream, &mut buffer) {
                break;
            }
        }
        let available = buffer.len().saturating_sub(body_start).min(content_length);
        let body = buffer[body_start..body_start + available].to_vec();
        buffer.drain(..body_start + available);
        let close = headers
            .iter()
            .any(|(name, value)| name == "connection" && value.eq_ignore_ascii_case("close"))
            || version == "HTTP/1.0";
        let request = RecordedRequest {
            method,
            target,
            headers,
            body,
        };
        requests
            .lock()
            .expect("mock requests mutex poisoned")
            .push(request.clone());
        let response = handler(&request);
        write_response(&mut stream, &response, close);
        if close {
            break;
        }
    }
}

fn read_more(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> bool {
    let mut chunk = [0u8; 4096];
    match stream.read(&mut chunk) {
        Ok(0) => false,
        Ok(n) => {
            buffer.extend_from_slice(&chunk[..n]);
            true
        }
        Err(_) => false,
    }
}

fn write_response(stream: &mut TcpStream, response: &MockResponse, close: bool) {
    let reason = match response.status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        422 => "Unprocessable Entity",
        _ => "Status",
    };
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: {}\r\n",
        response.status,
        reason,
        response.body.len(),
        if close { "close" } else { "keep-alive" }
    );
    for (name, value) in &response.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&response.body);
    let _ = stream.flush();
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

// ---------------------------------------------------------------------------
// #126 LFS / SSH / 凭据测试夹具：跨平台可执行脚本 shim 与真实 git 路径解析
// ---------------------------------------------------------------------------

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn cmd_escape(text: &str) -> String {
    text.replace('%', "%%")
}

/// 解析真实 `git` 可执行文件绝对路径（脚本 shim 内直接调用，避免 PATH 注入后找不到 git）。
pub fn real_git_program() -> PathBuf {
    #[cfg(windows)]
    let output = std::process::Command::new("where.exe").arg("git").output();
    #[cfg(not(windows))]
    let output = std::process::Command::new("which").arg("git").output();
    if let Ok(out) = output
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let candidate = PathBuf::from(line);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("git")
}

/// 写出跨平台可执行脚本并返回其路径（Windows `.cmd`；Unix 无扩展名 + `0o755`）。
pub fn write_executable_script(
    dir: &Path,
    stem: &str,
    windows_lines: &[String],
    unix_lines: &[String],
) -> PathBuf {
    std::fs::create_dir_all(dir).expect("create script dir");
    #[cfg(windows)]
    {
        let _ = unix_lines;
        let path = dir.join(format!("{stem}.cmd"));
        let mut content = String::from("@echo off\r\n");
        for line in windows_lines {
            content.push_str(line);
            content.push_str("\r\n");
        }
        std::fs::write(&path, content).expect("write cmd script");
        path
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = windows_lines;
        let path = dir.join(stem);
        let mut content = String::from("#!/bin/sh\n");
        for line in unix_lines {
            content.push_str(line);
            content.push('\n');
        }
        std::fs::write(&path, content).expect("write unix script");
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod script");
        path
    }
}

/// 模拟「已安装 git、但未安装 git-lfs」的 git 包装器：非 lfs 参数转交真实 git，
/// `lfs` 子命令返回真实 git 的典型报错与退出码 1。绝不调用任何安装命令。
pub fn write_git_without_lfs_shim(dir: &Path) -> PathBuf {
    let real_git = real_git_program();
    let git_win = real_git.display().to_string();
    let git_unix = real_git.to_string_lossy().replace('\\', "/");
    write_executable_script(
        dir,
        "git-no-lfs",
        &[
            "setlocal".to_string(),
            "if \"%~1\"==\"lfs\" goto nolfs".to_string(),
            "if \"%~3\"==\"lfs\" goto nolfs".to_string(),
            format!("\"{git_win}\" %*"),
            "exit /b %ERRORLEVEL%".to_string(),
            ":nolfs".to_string(),
            "echo git: 'lfs' is not a git command. See 'git --help'. 1>&2".to_string(),
            "exit /b 1".to_string(),
        ],
        &[
            "for arg in \"$@\"; do".to_string(),
            "  if [ \"$arg\" = \"lfs\" ]; then".to_string(),
            "    echo \"git: 'lfs' is not a git command. See 'git --help'.\" >&2".to_string(),
            "    exit 1".to_string(),
            "  fi".to_string(),
            "done".to_string(),
            format!("exec {} \"$@\"", shell_quote(&git_unix)),
        ],
    )
}

/// 模拟已安装 git-lfs 的 git 包装器（`lfs version` / `lfs ls-files` 由参数给定，其余转交真实 git）。
pub fn write_git_with_fake_lfs_shim(
    dir: &Path,
    version_line: &str,
    ls_files_lines: &[&str],
) -> PathBuf {
    let real_git = real_git_program();
    let git_win = real_git.display().to_string();
    let git_unix = real_git.to_string_lossy().replace('\\', "/");

    let mut win = vec![
        "if \"%~1\"==\"lfs\" if \"%~2\"==\"version\" goto lfsver".to_string(),
        "if \"%~3\"==\"lfs\" if \"%~4\"==\"ls-files\" goto lsfiles".to_string(),
        format!("\"{git_win}\" %*"),
        "exit /b %ERRORLEVEL%".to_string(),
        ":lfsver".to_string(),
        format!("echo {}", cmd_escape(version_line)),
        "exit /b 0".to_string(),
        ":lsfiles".to_string(),
    ];
    for line in ls_files_lines {
        win.push(format!("echo {}", cmd_escape(line)));
    }
    win.push("exit /b 0".to_string());

    let mut unix = vec![
        "prev=\"\"".to_string(),
        "is_ver=0".to_string(),
        "is_ls=0".to_string(),
        "for arg in \"$@\"; do".to_string(),
        "  if [ \"$prev\" = \"lfs\" ] && [ \"$arg\" = \"version\" ]; then is_ver=1; fi".to_string(),
        "  if [ \"$prev\" = \"lfs\" ] && [ \"$arg\" = \"ls-files\" ]; then is_ls=1; fi".to_string(),
        "  prev=\"$arg\"".to_string(),
        "done".to_string(),
        format!(
            "if [ \"$is_ver\" = \"1\" ]; then printf '%s\\n' {}; exit 0; fi",
            shell_quote(version_line)
        ),
        "if [ \"$is_ls\" = \"1\" ]; then".to_string(),
    ];
    for line in ls_files_lines {
        unix.push(format!("  printf '%s\\n' {}", shell_quote(line)));
    }
    unix.push("  exit 0".to_string());
    unix.push("fi".to_string());
    unix.push(format!("exec {} \"$@\"", shell_quote(&git_unix)));
    write_executable_script(dir, "git-with-lfs", &win, &unix)
}

/// 写一个模拟 `ssh-add -l` 的可执行脚本（按指定 stdout/stderr 与退出码响应）。
pub fn write_fake_ssh_add(
    dir: &Path,
    stem: &str,
    stdout_lines: &[String],
    stderr_lines: &[String],
    exit_code: i32,
) -> PathBuf {
    let mut win = Vec::new();
    let mut unix = Vec::new();
    for line in stdout_lines {
        win.push(format!("echo {}", cmd_escape(line)));
        unix.push(format!("printf '%s\\n' {}", shell_quote(line)));
    }
    for line in stderr_lines {
        win.push(format!("echo {} 1>&2", cmd_escape(line)));
        unix.push(format!("printf '%s\\n' {} >&2", shell_quote(line)));
    }
    win.push(format!("exit /b {exit_code}"));
    unix.push(format!("exit {exit_code}"));
    write_executable_script(dir, stem, &win, &unix)
}

/// 写一个模拟 `gpg --version` 的可执行脚本。
pub fn write_fake_gpg_version(dir: &Path, stem: &str, version_output: &str) -> PathBuf {
    let win: Vec<String> = version_output
        .lines()
        .map(|line| format!("echo {}", cmd_escape(line)))
        .chain(std::iter::once("exit /b 0".to_string()))
        .collect();
    let mut unix: Vec<String> = version_output
        .lines()
        .map(|line| format!("printf '%s\\n' {}", shell_quote(line)))
        .collect();
    unix.push("exit 0".to_string());
    write_executable_script(dir, stem, &win, &unix)
}
