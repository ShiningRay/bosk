#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use git_engine::{AskpassRequest, CredentialProvider};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct TempRoot {
    pub path: PathBuf,
}

impl TempRoot {
    pub fn new(tag: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "bosk-batch-{tag}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp root");
        Self { path }
    }

    pub fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn git_output(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git")
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_output(dir, args);
    assert!(
        out.status.success(),
        "git {:?} in {} failed: {}\n{}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn git_ok(dir: &Path, args: &[&str]) -> bool {
    git_output(dir, args).status.success()
}

pub fn write_file(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, content).unwrap();
}

pub fn read_file(dir: &Path, rel: &str) -> String {
    std::fs::read_to_string(dir.join(rel)).unwrap()
}

/// 本地路径 → file:// URL（走 git transport 子进程路径，产出 --progress 进度）。
pub fn file_url(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

pub fn commit_all(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"]).trim().to_string()
}

pub fn init_repo_with_commit(root: &TempRoot, name: &str) -> PathBuf {
    let repo = root.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Bosk Test"]);
    git(&repo, &["config", "core.autocrlf", "false"]);
    write_file(&repo, "README.md", "seed\n");
    commit_all(&repo, "initial");
    repo
}

/// 一套真实 bare 远端 + seed 工作仓；可克隆多个本地仓库。
pub struct TestRemote {
    pub root: TempRoot,
    pub bare: PathBuf,
    pub seed: PathBuf,
}

impl TestRemote {
    pub fn new(tag: &str) -> Self {
        let root = TempRoot::new(tag);
        let bare = root.join("remote.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare", "-q", "-b", "main"]);
        let seed = root.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "main"]);
        git(&seed, &["config", "user.email", "seed@example.com"]);
        git(&seed, &["config", "user.name", "Seed"]);
        git(&seed, &["config", "core.autocrlf", "false"]);
        write_file(&seed, "shared.txt", "base\n");
        commit_all(&seed, "base");
        git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&seed, &["push", "-q", "-u", "origin", "main"]);
        Self { root, bare, seed }
    }

    /// 从 bare 克隆一个本地仓库（origin 为 file:// URL，跟踪 origin/main）。
    pub fn clone_repo(&self, name: &str) -> PathBuf {
        let local = self.root.join(name);
        git(
            &self.root.path,
            &[
                "-c",
                "core.autocrlf=false",
                "clone",
                "-q",
                "--no-hardlinks",
                self.bare.to_str().unwrap(),
                local.to_str().unwrap(),
            ],
        );
        git(&local, &["config", "user.email", "local@example.com"]);
        git(&local, &["config", "user.name", "Local"]);
        git(&local, &["config", "core.autocrlf", "false"]);
        git(
            &local,
            &["remote", "set-url", "origin", &file_url(&self.bare)],
        );
        local
    }

    /// 模拟别人在 seed 上提交并推到 bare；返回新提交 oid。
    pub fn upstream_commit(&self, file: &str, content: &str, message: &str) -> String {
        write_file(&self.seed, file, content);
        let oid = commit_all(&self.seed, message);
        git(&self.seed, &["push", "-q", "origin", "main"]);
        oid
    }

    pub fn bare_oid(&self, branch: &str) -> String {
        git(&self.bare, &["rev-parse", &format!("refs/heads/{branch}")])
            .trim()
            .to_string()
    }
}

pub fn local_commit(repo: &Path, file: &str, content: &str, message: &str) -> String {
    write_file(repo, file, content);
    commit_all(repo, message)
}

// ---------------------------------------------------------------------------
// 回环 HTTP 认证服务（dumb protocol；Basic 认证）
// ---------------------------------------------------------------------------

pub const AUTH_USER: &str = "bosk-user";
pub const AUTH_PASS: &str = "s3cr3t-token-XYZ";

fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b[2] & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub struct AuthHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl AuthHttpServer {
    pub fn start(bare: &Path, user: &str, pass: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind auth server");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let root = bare.to_path_buf();
        let want = format!("Basic {}", base64(format!("{user}:{pass}").as_bytes()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_thread = seen.clone();
        let thread = thread::spawn(move || {
            while !stop_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        handle_auth_conn(stream, &root, &want, &seen_thread);
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self {
            addr,
            stop,
            thread: Some(thread),
            seen,
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    pub fn requests(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for AuthHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_auth_conn(
    mut stream: TcpStream,
    root: &Path,
    want_auth: &str,
    seen: &Mutex<Vec<(String, String)>>,
) {
    // Winsock：非阻塞 listener accept 出的 socket 继承非阻塞，须切回阻塞。
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end;
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
                if buf.len() > 64 * 1024 {
                    return;
                }
            }
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");
    let mut auth = String::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("authorization")
        {
            auth = value.trim().to_string();
        }
    }
    seen.lock().unwrap().push((path.to_string(), auth.clone()));
    if auth != want_auth {
        let body = "Unauthorized";
        let resp = format!(
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"bosk-test\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }
    let rel = path.trim_start_matches('/');
    let safe = !rel.is_empty()
        && !rel
            .split('/')
            .any(|seg| seg.is_empty() || seg == ".." || seg == ".")
        && !rel.contains('\\');
    let file = root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    if safe && file.is_file() {
        let bytes = std::fs::read(&file).unwrap_or_default();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        let _ = stream.write_all(head.as_bytes());
        if method != "HEAD" {
            let _ = stream.write_all(&bytes);
        }
    } else {
        let body = "not found";
        let resp = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------------------
// 挂起 TCP 黑洞服务（真实 git-remote-http 连接会卡住；统计并发连接数）
// ---------------------------------------------------------------------------

pub struct StallServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
}

impl StallServer {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stall server");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let active = Arc::new(AtomicUsize::new(0));
        let active_thread = active.clone();
        let max_active = Arc::new(AtomicUsize::new(0));
        let max_thread = max_active.clone();
        let thread = thread::spawn(move || {
            let mut held: Vec<TcpStream> = Vec::new();
            while !stop_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let now = active_thread.fetch_add(1, Ordering::SeqCst) + 1;
                        max_thread.fetch_max(now, Ordering::SeqCst);
                        held.push(stream);
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
            drop(held);
        });
        Self {
            addr,
            stop,
            thread: Some(thread),
            active,
            max_active,
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}/repo.git", self.addr)
    }

    pub fn active_connections(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    pub fn max_connections(&self) -> usize {
        self.max_active.load(Ordering::SeqCst)
    }

    pub fn wait_until_active(&self, target: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.active_connections() >= target {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.active_connections() >= target
    }
}

impl Drop for StallServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// ---------------------------------------------------------------------------
// fake credential provider（计数 + 记录请求；真实 askpass 桥走 git 进程）
// ---------------------------------------------------------------------------

pub struct FakeProvider {
    username: Option<String>,
    password: Option<String>,
    delay: Duration,
    seen: Mutex<Vec<AskpassRequest>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
}

impl FakeProvider {
    pub fn new(username: Option<&str>, password: Option<&str>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            username: username.map(str::to_string),
            password: password.map(str::to_string),
            delay,
            seen: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        })
    }

    pub fn prompts(&self) -> Vec<AskpassRequest> {
        self.seen.lock().unwrap().clone()
    }

    pub fn max_active(&self) -> usize {
        self.max_active.load(Ordering::SeqCst)
    }
}

impl CredentialProvider for FakeProvider {
    fn answer(&self, request: &AskpassRequest) -> Option<String> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        self.seen.lock().unwrap().push(request.clone());
        if !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        let answer = if request.is_secret {
            self.password.clone()
        } else {
            self.username.clone()
        };
        self.active.fetch_sub(1, Ordering::SeqCst);
        answer
    }
}
