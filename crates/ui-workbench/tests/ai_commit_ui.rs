//! AI 提交信息 UI 集成与 GPUI 测试（issue #135 / docs/plan.md §10.7）。
//!
//! 全部场景使用真实临时 git 仓库（真实 `git add` / `git commit` / 钩子）+ GPUI
//! `TestAppContext` 真实渲染与鼠标/键盘点击；provider 除真实 reqwest HTTP 测试外
//! 均为明确标识的 fake `AiProvider`（`MemoryCredentialStore` 隔离凭据，同意记录落盘
//! 到临时目录 JSON 并用 `ConsentStore::open` 复核）。
//!
//! 覆盖验收矩阵：
//! - 暂存 → 生成 → 草稿待确认（编辑框不变、未自动提交）→ 采用（仍可手改）→ 手动点提交成功；
//! - 已有用户文字不直接替换：对比 / 撤销 / 更简洁 / 更详细 / 换措辞三变体重生成 / 撤销采用；
//! - 未配置 provider（含缺 keychain key）→ 「✨ 生成信息」按钮隐藏；纯本地规则模板按钮随开关显示；
//! - 首次同意（每仓库 + provider + 用途 `commit_message`）：精确「将发送约 N 行」、取消不发不记、
//!   同意落盘后才发；已有 `conflict_resolution` 同意不算 commit_message 同意且互不覆盖；
//! - 空 diff 禁用（含纯改信息 amend 与未跟踪文件未暂存场景）；未暂存脏文件内容绝不进请求；
//! - index 变化 → 草稿 stale 提示「基于旧暂存内容」+ 重新生成恢复；stale 不阻塞强行提交；
//! - 规则模板静默回退（HTTP 503 / 网络错误 / 坏 schema 输出）与关闭开关后的非阻塞失败提示；
//! - 绝不 `--no-verify`（真实 `commit-msg` 钩子拒绝保留草稿与编辑框）；快捷键 `Ctrl+G`；
//! - 多标签 Workbench 隔离与每仓库同意独立；真实 HTTP 客户端打本地 mock server（key 只在请求头）。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ai_resolver::{
    AiError, AiProvider, CompletionRequest, CompletionResponse, ConsentStore,
    MemoryCredentialStore, PURPOSE_COMMIT_MESSAGE, PURPOSE_CONFLICT_RESOLUTION, ResolutionRequest,
    ResolutionResponse, build_commit_request,
};
use gpui_kit::component::setting::{SelectIndex, SettingPage, Settings, SettingsState};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, ElementId, Entity, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, TestAppContext, VisualContext as _, VisualTestContext, div,
};
use serde_json::{Value, json};
use ui_workbench::commit_graph::{CommitGraphSession, SessionRegistry};
use ui_workbench::panels::CommitPanel;
use ui_workbench::settings::keys;
use ui_workbench::{
    AI_PREFERENCES_PAGE_INDEX, AiTestOverrides, CommitFailureKind, LayoutStore, SettingsGlobal,
    SettingsStore, WorkbenchView, ai_runtime_state, commit_message_options_from_ai_settings,
    configure_ai_test_overrides, preferences_pages, register_workbench_panels,
    set_ai_rule_template_fallback,
};

// ---------------------------------------------------------------------------
// 真实 git 仓库夹具
// ---------------------------------------------------------------------------

struct TestRepo {
    path: PathBuf,
}

impl TestRepo {
    fn init(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-ai-commit-ui-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test repo dir");
        let repo = Self { path };
        repo.git_ok(&["init", "-q", "-b", "main"]);
        repo.git_ok(&["config", "user.email", "ai-commit@bosk.local"]);
        repo.git_ok(&["config", "user.name", "Bosk AI Commit Test"]);
        repo.git_ok(&["config", "core.autocrlf", "false"]);
        repo.git_ok(&["config", "core.eol", "lf"]);
        repo.git_ok(&["config", "commit.gpgsign", "false"]);
        repo.git_ok(&["config", "tag.gpgsign", "false"]);
        repo
    }

    fn run_git(&self, args: &[&str]) -> Output {
        Command::new("git")
            .args(args)
            .current_dir(&self.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            .env("GIT_SEQUENCE_EDITOR", "true")
            .stdin(Stdio::null())
            .output()
            .expect("spawn git")
    }

    fn git_ok(&self, args: &[&str]) -> String {
        let out = self.run_git(args);
        assert!(
            out.status.success(),
            "git {args:?} failed (status {:?})\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
    }

    fn write_file(&self, rel: &str, content: &str) {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("mkdir -p");
        }
        std::fs::write(target, content).expect("write file");
    }

    fn read_file(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path.join(rel)).expect("read file")
    }

    fn commit_all(&self, message: &str) -> String {
        self.git_ok(&["add", "-A"]);
        self.git_ok(&["commit", "-q", "-m", message]);
        self.head()
    }

    fn stage(&self, rel: &str) {
        self.git_ok(&["add", rel]);
    }

    fn head(&self) -> String {
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_string()
    }

    fn head_subject(&self) -> String {
        self.git_ok(&["log", "-1", "--pretty=%s"])
            .trim()
            .to_string()
    }

    fn head_message(&self) -> String {
        self.git_ok(&["log", "-1", "--pretty=%B"])
    }

    fn commit_count(&self) -> usize {
        self.git_ok(&["rev-list", "--count", "HEAD"])
            .trim()
            .parse()
            .expect("commit count")
    }

    fn status_porcelain(&self) -> String {
        self.git_ok(&["status", "--porcelain"])
    }

    fn install_hook(&self, name: &str, script: &str) {
        let dir = self.path.join(".git").join("hooks");
        std::fs::create_dir_all(&dir).expect("create hooks dir");
        let hook = dir.join(name);
        std::fs::write(&hook, script.replace("\r\n", "\n")).expect("write hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&hook)
                .expect("hook metadata")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook, perms).expect("chmod hook");
        }
    }

    fn remove_hook(&self, name: &str) {
        let _ = std::fs::remove_file(self.path.join(".git").join("hooks").join(name));
    }

    fn session(&self) -> Arc<CommitGraphSession> {
        Arc::new(CommitGraphSession::open(&self.path).expect("open repo"))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn repo_key(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bosk-ai-commit-state-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp state dir");
    dir
}

// ---------------------------------------------------------------------------
// Fake AiProvider（commit-msg `complete` 路径；记录请求、支持变体感知与故障注入）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum FakeBehavior {
    /// 按变体提示词返回不同 JSON（默认 / 更简洁 / 更详细 / 换措辞）。
    VariantAware,
    /// 固定返回给定 content 字符串（用于纯文本回退、坏 schema 等测试）。
    FixedContent(String),
    /// 返回指定错误（HTTP / Network / SchemaValidation 等）。
    Fail(AiError),
}

struct FakeState {
    behavior: FakeBehavior,
    requests: Vec<CompletionRequest>,
}

struct FakeCommitProvider {
    label: String,
    state: Mutex<FakeState>,
}

impl FakeCommitProvider {
    fn new(label: &str) -> Arc<Self> {
        Arc::new(Self {
            label: label.to_string(),
            state: Mutex::new(FakeState {
                behavior: FakeBehavior::VariantAware,
                requests: Vec::new(),
            }),
        })
    }

    fn set_behavior(&self, behavior: FakeBehavior) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.behavior = behavior;
    }

    fn call_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests
            .len()
    }

    fn last_request(&self) -> Option<CompletionRequest> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests
            .last()
            .cloned()
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests
            .clone()
    }
}

impl AiProvider for FakeCommitProvider {
    fn provider_label(&self) -> String {
        self.label.clone()
    }

    fn resolve(&self, _request: &ResolutionRequest) -> Result<ResolutionResponse, AiError> {
        Err(AiError::InvalidResponse(
            "FakeCommitProvider 只用于 commit-msg 测试".to_string(),
        ))
    }

    fn complete(&self, request: &CompletionRequest) -> Result<CompletionResponse, AiError> {
        let behavior = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.requests.push(request.clone());
            guard.behavior.clone()
        };
        match behavior {
            FakeBehavior::VariantAware => {
                let prompt = &request.user_prompt;
                let payload = if prompt.contains("附加风格要求") && prompt.contains("更简洁")
                {
                    json!({
                        "subject": "feat: 简洁主题",
                        "type": "feat",
                        "confidence": 0.81
                    })
                } else if prompt.contains("附加风格要求") && prompt.contains("更详细") {
                    json!({
                        "subject": "feat: 详细主题：扩展提交面板草稿缓冲区",
                        "body": "- 详细要点一：新增缓冲区结构\n- 详细要点二：接入暂存区 diff 提取\n- 详细要点三：保持手工提交流程不变",
                        "type": "feat",
                        "confidence": 0.93
                    })
                } else if prompt.contains("附加风格要求") && prompt.contains("换措辞") {
                    json!({
                        "subject": "chore: 换措辞版变更说明",
                        "body": "换一种说法描述同一份暂存变更。",
                        "type": "chore",
                        "confidence": 0.77
                    })
                } else {
                    json!({
                        "subject": "feat: 默认 AI 提交主题",
                        "body": "默认 AI 草稿正文：概括暂存区改动。",
                        "type": "feat",
                        "confidence": 0.88
                    })
                };
                Ok(CompletionResponse {
                    content: serde_json::to_string(&payload).unwrap(),
                    model: Some("fake-commit-model".to_string()),
                })
            }
            FakeBehavior::FixedContent(content) => Ok(CompletionResponse {
                content,
                model: Some("fake-commit-model".to_string()),
            }),
            FakeBehavior::Fail(err) => Err(err),
        }
    }
}

// ---------------------------------------------------------------------------
// 本地真实 HTTP mock server（供不注入 fake provider 的真实 reqwest 路径测试）
// ---------------------------------------------------------------------------

struct HttpPlan {
    status: u16,
    content: String,
}

type RecordedHttpRequest = (HashMap<String, String>, String);

struct LocalHttpServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    plan: Arc<Mutex<HttpPlan>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LocalHttpServer {
    fn start(status: u16, content: impl Into<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local http server");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let base_url = format!("http://{}/v1", listener.local_addr().expect("local addr"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let plan = Arc::new(Mutex::new(HttpPlan {
            status,
            content: content.into(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let reqs_thread = requests.clone();
        let plan_thread = plan.clone();
        let stop_thread = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let (headers, body) = read_http_request(&mut stream);
                        let (status, content) = {
                            let guard = plan_thread.lock().unwrap_or_else(|p| p.into_inner());
                            (guard.status, guard.content.clone())
                        };
                        reqs_thread
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push((headers, body));
                        let envelope = if status == 200 {
                            json!({
                                "model": "mock-http-llm",
                                "choices": [{ "message": { "role": "assistant", "content": content } }]
                            })
                            .to_string()
                        } else {
                            "{\"error\":\"mock upstream failure\"}".to_string()
                        };
                        let status_line = match status {
                            200 => "200 OK",
                            401 => "401 Unauthorized",
                            503 => "503 Service Unavailable",
                            _ => "500 Internal Server Error",
                        };
                        let _ = write!(
                            stream,
                            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{envelope}",
                            envelope.len()
                        );
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url,
            requests,
            plan,
            stop,
            handle: Some(handle),
        }
    }

    fn set_response(&self, status: u16, content: impl Into<String>) {
        let mut guard = self.plan.lock().unwrap_or_else(|p| p.into_inner());
        guard.status = status;
        guard.content = content.into();
    }

    fn count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    fn last_request(&self) -> Option<RecordedHttpRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last()
            .cloned()
    }
}

impl Drop for LocalHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(
            self.base_url
                .trim_start_matches("http://")
                .split('/')
                .next()
                .unwrap_or("127.0.0.1:1"),
        );
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> RecordedHttpRequest {
    let mut buffer = Vec::new();
    let header_end = loop {
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break buffer.len(),
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    };
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut headers = HashMap::new();
    for line in header_text.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + content_len {
        let mut chunk = [0u8; 8192];
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    }
    let end = (header_end + content_len).min(buffer.len());
    let body = String::from_utf8_lossy(&buffer[header_end..end]).into_owned();
    (headers, body)
}

// ---------------------------------------------------------------------------
// GPUI 测试辅助
// ---------------------------------------------------------------------------

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        cx.bind_keys(ui_workbench::tab_action_bindings());
        cx.bind_keys(ui_workbench::preferences_key_bindings());
        register_workbench_panels(cx);
    });
}

fn setup_test_app(
    cx: &mut TestAppContext,
    state_dir: &Path,
    repo: Option<&Path>,
    overrides: AiTestOverrides,
) {
    let mut overrides = overrides;
    if overrides.credentials.is_none() {
        overrides.credentials = Some(Arc::new(MemoryCredentialStore::new()));
    }
    cx.update(|cx| {
        cx.set_global(SettingsGlobal {
            store: SettingsStore::new(state_dir, repo.map(Path::to_path_buf)),
        });
        configure_ai_test_overrides(cx, overrides);
    });
}

fn fake_overrides(
    state_dir: &Path,
    fake: Arc<FakeCommitProvider>,
    mem_creds: Option<Arc<MemoryCredentialStore>>,
) -> AiTestOverrides {
    AiTestOverrides {
        credentials: mem_creds.map(|c| c as Arc<dyn ai_resolver::CredentialStore>),
        provider: Some(fake),
        consent_path: Some(state_dir.join("ai-consent.json")),
        consent_in_memory: false,
    }
}

fn consent_file_path(state_dir: &Path) -> PathBuf {
    state_dir.join("ai-consent.json")
}

fn provider_id_for_label(label: &str) -> String {
    format!("override:{label}")
}

fn grant_consent_direct(state_dir: &Path, repo_key: &str, provider_id: &str, purpose: &str) {
    let mut store = ConsentStore::open(consent_file_path(state_dir)).expect("open consent store");
    store
        .grant_consent_for(repo_key, provider_id, purpose)
        .expect("grant consent");
}

fn poll_panel(panel: &Entity<CommitPanel>, cx: &mut VisualTestContext) {
    cx.update_window_entity(panel, |panel, window, cx| {
        if let Some(view) = panel.commit_view_mut() {
            view.poll_status(cx);
            view.poll_job(window, cx);
        }
    });
    cx.run_until_parked();
}

fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < timeout, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_panel_status(panel: &Entity<CommitPanel>, cx: &mut VisualTestContext, what: &str) {
    let start = Instant::now();
    loop {
        poll_panel(panel, cx);
        let ready = cx.read(|cx| {
            panel
                .read(cx)
                .commit_view()
                .is_some_and(|view| view.entries().is_some())
        });
        if ready {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "等待超时：{what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn open_panel(
    cx: &mut TestAppContext,
    session: Arc<CommitGraphSession>,
) -> (Entity<CommitPanel>, AnyWindowHandle, &mut VisualTestContext) {
    let mut handle = None;
    let (panel, vcx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        CommitPanel::with_session(window, cx, session)
    });
    (panel, handle.expect("window handle"), vcx)
}

fn render_frame(cx: &mut VisualTestContext, handle: AnyWindowHandle) {
    cx.update_window(handle, |_view, window, cx| window.render_frame(cx))
        .expect("render frame");
}

fn click(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, cx| {
        window.click(ElementId::Name(SharedString::from(id.to_string())), cx);
    })
    .unwrap_or_else(|_| panic!("click {id}"));
}

fn assert_visible(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        let snapshot = window.find(ElementId::Name(SharedString::from(id.to_string())));
        assert!(snapshot.visible(), "{id} 应可见");
    })
    .unwrap_or_else(|_| panic!("find {id}"));
}

fn assert_not_in_tree(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        assert!(
            window
                .try_find(ElementId::Name(SharedString::from(id.to_string())))
                .is_none(),
            "{id} 不应出现在当前窗口树中"
        );
    })
    .unwrap_or_else(|_| panic!("try_find {id}"));
}

fn element_label(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) -> String {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, _cx| {
        let snapshot = window.find(ElementId::Name(SharedString::from(id.to_string())));
        snapshot.label().unwrap_or_default().to_string()
    })
    .unwrap_or_else(|_| panic!("label of {id}"))
}

fn message_value(panel: &Entity<CommitPanel>, cx: &VisualTestContext) -> String {
    cx.read(|cx| {
        panel
            .read(cx)
            .commit_view()
            .expect("commit view")
            .message_value(cx)
    })
}

fn set_message(panel: &Entity<CommitPanel>, cx: &mut VisualTestContext, text: &str) {
    cx.update_window_entity(panel, |panel, window, cx| {
        panel
            .commit_view_mut()
            .expect("commit view")
            .set_message(text, window, cx);
    });
}

fn focus_message_input(panel: &Entity<CommitPanel>, cx: &mut VisualTestContext) {
    let input = cx.read(|cx| {
        panel
            .read(cx)
            .commit_view()
            .expect("commit view")
            .message_input()
            .clone()
    });
    cx.update_window_entity(panel, |_panel, window, cx| {
        input.update(cx, |state, cx| state.focus(window, cx));
    });
}

fn wait_ai_draft(panel: &Entity<CommitPanel>, cx: &mut VisualTestContext, what: &str) {
    let start = Instant::now();
    loop {
        poll_panel(panel, cx);
        let ready = cx.read(|cx| {
            panel
                .read(cx)
                .commit_view()
                .is_some_and(|view| view.ai_draft().is_some() && !view.ai().is_loading())
        });
        if ready {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "等待超时：{what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_ai_idle(panel: &Entity<CommitPanel>, cx: &mut VisualTestContext, what: &str) {
    let start = Instant::now();
    loop {
        poll_panel(panel, cx);
        let loading = cx.read(|cx| {
            panel
                .read(cx)
                .commit_view()
                .map(|view| view.ai().is_loading())
                .unwrap_or(false)
        });
        if !loading {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "等待超时：{what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_commit_done(panel: &Entity<CommitPanel>, cx: &mut VisualTestContext, what: &str) {
    let start = Instant::now();
    loop {
        poll_panel(panel, cx);
        let done = cx.read(|cx| {
            panel.read(cx).commit_view().is_some_and(|view| {
                !view.is_submitting()
                    && (view.last_outcome().is_some() || view.failure_kind().is_some())
            })
        });
        if done {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(25),
            "等待超时：{what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn setup_basic_staged_repo(tag: &str) -> TestRepo {
    let repo = TestRepo::init(tag);
    repo.write_file("src/main.rs", "fn main() {\n    println!(\"v1\");\n}\n");
    repo.commit_all("feat: initial commit");
    // 暂存改动：带 STAGED_VISIBLE 标记。
    repo.write_file(
        "src/main.rs",
        "fn main() {\n    println!(\"STAGED_VISIBLE_123\");\n}\n\nfn helper() -> u32 { 42 }\n",
    );
    repo.stage("src/main.rs");
    repo
}

// ---------------------------------------------------------------------------
// 1. 主链路：暂存 → 点生成 → 草稿待确认（编辑框不变）→ 采用（可手改）→ 手动点提交成功
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn generate_draft_pending_adopt_then_manual_commit_e2e(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = setup_basic_staged_repo("e2e");
    // 未暂存脏改动（含标记）与未跟踪文件同时存在：不得进入普通提交上下文。
    repo.write_file(
        "src/main.rs",
        "fn main() {\n    println!(\"STAGED_VISIBLE_123\");\n}\n\nfn helper() -> u32 { 42 }\n// UNSTAGED_DIRTY_MARKER_E2E\n",
    );
    repo.write_file("untracked_note.txt", "UNTRACKED_BODY_MARKER_E2E\n");
    let initial_head = repo.head();
    let initial_count = repo.commit_count();

    let state_dir = temp_dir("e2e");
    let fake = FakeCommitProvider::new("FakeCommitE2E");
    setup_test_app(cx, &state_dir, Some(repo.path()), {
        let mut ov = fake_overrides(&state_dir, fake.clone(), None);
        ov.credentials = Some(Arc::new(MemoryCredentialStore::new()));
        ov
    });
    let provider_id = provider_id_for_label("FakeCommitE2E");
    grant_consent_direct(
        &state_dir,
        &repo.repo_key(),
        &provider_id,
        PURPOSE_COMMIT_MESSAGE,
    );

    let session = repo.session();
    let (panel, handle, cx) = open_panel(cx, session);
    wait_panel_status(&panel, cx, "initial status loaded");
    assert_visible(cx, handle, "commit-ai-generate");
    assert_eq!(
        element_label(cx, handle, "commit-ai-generate"),
        "✨ 生成信息"
    );

    // 点击「✨ 生成信息」按钮（真实鼠标点击）。
    click(cx, handle, "commit-ai-generate");
    wait_ai_draft(&panel, cx, "draft pending after generate click");

    // 草稿待确认态：卡片可见、字段可读；编辑框完全未变；HEAD 未变（未自动提交）。
    assert_visible(cx, handle, "commit-ai-draft-card");
    assert_eq!(
        element_label(cx, handle, "commit-ai-draft-subject"),
        "feat: 默认 AI 提交主题"
    );
    assert_eq!(
        element_label(cx, handle, "commit-ai-draft-body"),
        "默认 AI 草稿正文：概括暂存区改动。"
    );
    let meta = element_label(cx, handle, "commit-ai-draft-meta");
    assert!(meta.contains("type=feat"), "{meta}");
    assert!(meta.contains("88%"), "{meta}");
    for btn in [
        "commit-ai-draft-adopt",
        "commit-ai-draft-discard",
        "commit-ai-variant-concise",
        "commit-ai-variant-detailed",
        "commit-ai-variant-rephrase",
    ] {
        assert_visible(cx, handle, btn);
    }
    assert_eq!(message_value(&panel, cx), "", "未采用前编辑框不变");
    assert_eq!(repo.head(), initial_head, "生成草稿绝不自动提交");
    assert_eq!(repo.commit_count(), initial_count);

    // fake provider 只收到 1 次请求：temperature=0，包含暂存 diff，不含未暂存与未跟踪文件内容。
    assert_eq!(fake.call_count(), 1);
    assert_eq!(fake.requests().len(), 1);
    let req = fake.last_request().expect("one request");
    assert_eq!(req.temperature, 0.0);
    assert!(
        req.user_prompt.contains("STAGED_VISIBLE_123"),
        "含暂存 diff"
    );
    assert!(
        !req.user_prompt.contains("UNSTAGED_DIRTY_MARKER_E2E"),
        "普通提交上下文绝不包含未暂存工作区内容"
    );
    assert!(
        !req.user_prompt.contains("UNTRACKED_BODY_MARKER_E2E"),
        "未跟踪文件内容绝不进入上下文"
    );
    assert!(
        req.user_prompt.contains("未跟踪文件"),
        "上下文提示存在未跟踪文件"
    );

    // 点击「采用」→ 编辑框填入草稿文本（仍可手改）；仍然未自动提交。
    click(cx, handle, "commit-ai-draft-adopt");
    let adopted_msg = message_value(&panel, cx);
    assert!(
        adopted_msg.contains("feat: 默认 AI 提交主题") && adopted_msg.contains("默认 AI 草稿正文"),
        "采用后编辑框应填入草稿：{adopted_msg:?}"
    );
    assert_eq!(repo.head(), initial_head, "采用只填编辑框，仍不提交");
    assert_eq!(repo.commit_count(), initial_count);

    // 手动再修改编辑框（追加一行手改备注）→ 手动点击「提交」按钮成功。
    let edited = format!("{}\n\n手改补充说明：已人工核对。", adopted_msg.trim_end());
    set_message(&panel, cx, &edited);
    assert!(cx.read(|cx| panel.read(cx).commit_view().unwrap().can_submit(cx)));
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "manual commit after adopting AI draft");

    cx.read(|cx| {
        let view = panel.read(cx).commit_view().unwrap();
        assert_eq!(
            view.failure_kind(),
            None,
            "提交失败：{:?}",
            view.error_message()
        );
        assert!(view.last_outcome().is_some(), "应有成功提交结果");
        assert!(
            !view
                .last_outcome()
                .unwrap()
                .final_message
                .contains("--no-verify")
        );
    });
    assert_eq!(repo.commit_count(), initial_count + 1);
    assert!(repo.head_subject().starts_with("feat: 默认 AI 提交主题"));
    assert!(repo.head_message().contains("手改补充说明：已人工核对"));
    assert!(repo.head_message().contains("默认 AI 草稿正文"));

    // 手改后「撤销采用」不应再可用（尊重用户手改）。
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().unwrap();
        assert!(!view.ai().can_undo_adopt(&view.message_value(cx)));
    });
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 2. 已有文字不直接替换：对比 / 撤销 / 三变体重生成 / 采用后可撤销采用
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn existing_text_compare_discard_regenerate_variants_and_undo_adopt(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = setup_basic_staged_repo("variants");
    let state_dir = temp_dir("variants");
    let fake = FakeCommitProvider::new("FakeCommitVariants");
    setup_test_app(
        cx,
        &state_dir,
        Some(repo.path()),
        fake_overrides(&state_dir, fake.clone(), None),
    );
    grant_consent_direct(
        &state_dir,
        &repo.repo_key(),
        &provider_id_for_label("FakeCommitVariants"),
        PURPOSE_COMMIT_MESSAGE,
    );

    let session = repo.session();
    let (panel, handle, cx) = open_panel(cx, session);
    wait_panel_status(&panel, cx, "status loaded");

    // 用户先输入自己的文字（真实键盘输入到聚焦的 Textarea）。
    focus_message_input(&panel, cx);
    cx.update_window(handle, |_view, window, cx| {
        window.input("wip: 我自己的手写草稿", cx);
    })
    .expect("type user draft into message");
    poll_panel(&panel, cx);
    let user_text = message_value(&panel, cx);
    assert_eq!(user_text, "wip: 我自己的手写草稿");

    click(cx, handle, "commit-ai-generate");
    wait_ai_draft(&panel, cx, "initial AI draft");
    assert_eq!(
        message_value(&panel, cx),
        user_text,
        "已有文字时生成不直接替换编辑框"
    );

    // 对比区域可读，同时包含当前编辑框与草稿内容。
    let compare = element_label(cx, handle, "commit-ai-draft-compare");
    assert!(compare.contains("wip: 我自己的手写草稿"), "{compare}");
    assert!(compare.contains("feat: 默认 AI 提交主题"), "{compare}");
    // 对比开关可折叠 / 再展开。
    click(cx, handle, "commit-ai-compare-toggle");
    assert_not_in_tree(cx, handle, "commit-ai-draft-compare");
    click(cx, handle, "commit-ai-compare-toggle");
    assert_visible(cx, handle, "commit-ai-draft-compare");

    // 「撤销」丢弃草稿，编辑框原文字不变，0 提交。
    click(cx, handle, "commit-ai-draft-discard");
    assert_not_in_tree(cx, handle, "commit-ai-draft-card");
    assert_eq!(message_value(&panel, cx), user_text);
    assert_eq!(fake.call_count(), 1);

    // 重新生成 → 依次点击「更简洁」「更详细」「换措辞」三个变体按钮。
    click(cx, handle, "commit-ai-generate");
    // 同一树哈希未 force 的默认生成命中缓存：立即返回草稿且 fake 调用次数不增加！
    assert_eq!(
        fake.call_count(),
        1,
        "同一暂存树哈希默认生成命中缓存，不重复计费"
    );
    assert!(cx.read(|cx| panel.read(cx).commit_view().unwrap().ai_draft().is_some()));

    click(cx, handle, "commit-ai-variant-concise");
    wait_ai_draft(&panel, cx, "concise variant draft");
    assert_eq!(fake.call_count(), 2);
    assert_eq!(
        cx.read(|cx| panel
            .read(cx)
            .commit_view()
            .unwrap()
            .ai_draft()
            .unwrap()
            .subject
            .clone()),
        "feat: 简洁主题"
    );
    assert_eq!(
        message_value(&panel, cx),
        user_text,
        "变体重生成也不改编辑框"
    );

    click(cx, handle, "commit-ai-variant-detailed");
    wait_ai_draft(&panel, cx, "detailed variant draft");
    assert_eq!(fake.call_count(), 3);
    {
        let d = cx.read(|cx| {
            panel
                .read(cx)
                .commit_view()
                .unwrap()
                .ai_draft()
                .unwrap()
                .clone()
        });
        assert_eq!(d.subject, "feat: 详细主题：扩展提交面板草稿缓冲区");
        assert!(d.body.as_deref().unwrap_or("").contains("详细要点一"));
        assert!(d.body.as_deref().unwrap_or("").contains("详细要点三"));
    }
    assert_eq!(message_value(&panel, cx), user_text);

    click(cx, handle, "commit-ai-variant-rephrase");
    wait_ai_draft(&panel, cx, "rephrase variant draft");
    assert_eq!(fake.call_count(), 4);
    assert_eq!(
        cx.read(|cx| panel
            .read(cx)
            .commit_view()
            .unwrap()
            .ai_draft()
            .unwrap()
            .subject
            .clone()),
        "chore: 换措辞版变更说明"
    );
    let last_prompt = fake.last_request().unwrap().user_prompt;
    assert!(last_prompt.contains("换措辞") && last_prompt.contains("feat: 详细主题"));
    assert!(
        last_prompt.len() <= 200 * 1024,
        "变体附加指令后 prompt 仍不超过 200KB 上限"
    );
    assert_eq!(
        message_value(&panel, cx),
        user_text,
        "采用前用户文字始终不变"
    );

    // 采用换措辞草稿 → 编辑框填入草稿；点击「撤销采用」→ 恢复用户原文。
    click(cx, handle, "commit-ai-draft-adopt");
    assert!(message_value(&panel, cx).contains("chore: 换措辞版变更说明"));
    assert_ne!(message_value(&panel, cx), user_text);
    assert_visible(cx, handle, "commit-ai-undo-adopt");
    click(cx, handle, "commit-ai-undo-adopt");
    assert_eq!(message_value(&panel, cx), user_text, "撤销采用恢复用户原文");
    assert_eq!(repo.commit_count(), 1, "全程未自动提交");
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 3. 未配置 provider（含缺 keychain key）隐藏按钮；本地规则模板按钮随开关显示
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn unconfigured_provider_hides_ai_button_and_local_rule_template_toggle(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = setup_basic_staged_repo("unconfigured");
    let state_dir = temp_dir("unconfigured");

    // a) 默认未配置 provider（provider_kind 为空），内存 keychain 也为空，无 provider override。
    setup_test_app(
        cx,
        &state_dir,
        Some(repo.path()),
        AiTestOverrides {
            credentials: Some(Arc::new(MemoryCredentialStore::new())),
            provider: None,
            consent_path: Some(consent_file_path(&state_dir)),
            consent_in_memory: false,
        },
    );
    let session = repo.session();
    let (panel, handle, cx) = open_panel(cx, session);
    wait_panel_status(&panel, cx, "status loaded");

    assert_not_in_tree(cx, handle, "commit-ai-generate");
    assert!(!cx.read(|cx| panel.read(cx).commit_view().unwrap().ai_generate_visible()));
    assert_visible(cx, handle, "commit-ai-unconfigured-hint");
    assert_not_in_tree(cx, handle, "commit-ai-consent-dialog");

    // 规则模板默认开启 → 显示纯本地「本地规则模板」按钮；点击后不调用任何 provider、不弹同意框。
    assert!(cx.read(|cx| {
        panel
            .read(cx)
            .commit_view()
            .unwrap()
            .ai()
            .rule_template_fallback_enabled()
    }));
    assert_visible(cx, handle, "commit-rule-template-generate");
    click(cx, handle, "commit-rule-template-generate");
    assert_visible(cx, handle, "commit-ai-draft-card");
    let (source, subject) = cx.read(|cx| {
        let d = panel
            .read(cx)
            .commit_view()
            .unwrap()
            .ai_draft()
            .unwrap()
            .clone();
        (d.source, d.subject)
    });
    assert_eq!(source, ai_resolver::DraftSource::RuleTemplate);
    assert!(
        subject.contains("修改 1 个文件"),
        "规则模板基于变更统计：{subject}"
    );
    assert!(
        subject.contains("新增") && subject.contains("删除"),
        "{subject}"
    );
    assert_eq!(
        message_value(&panel, cx),
        "",
        "本地规则模板也只进草稿待确认，不直接覆盖编辑框"
    );
    assert_not_in_tree(cx, handle, "commit-ai-consent-dialog");
    click(cx, handle, "commit-ai-draft-adopt");
    assert!(message_value(&panel, cx).contains("修改 1 个文件"));

    // b) 关闭规则模板开关 → 未配置 provider 时本地规则模板按钮也隐藏。
    cx.update(|_, cx| set_ai_rule_template_fallback(false, cx));
    cx.update_window_entity(&panel, |panel, _window, cx| {
        panel.commit_view_mut().unwrap().refresh_ai_context(cx);
    });
    assert_not_in_tree(cx, handle, "commit-rule-template-generate");
    assert_not_in_tree(cx, handle, "commit-ai-generate");

    // 聚焦编辑框按 Ctrl+G：开关关闭且未配置 → 不产生草稿、不报错弹窗、不阻塞输入。
    focus_message_input(&panel, cx);
    cx.simulate_keystrokes("ctrl-g");
    poll_panel(&panel, cx);
    assert!(cx.read(|cx| panel.read(cx).commit_view().unwrap().ai_draft().is_none()));
    assert_eq!(repo.commit_count(), 1);

    // c) 配置了 DeepSeek 但 OS keychain（内存 store）缺 API key → 按钮仍隐藏；补 key 后显示。
    cx.update(|_, cx| {
        let store = &mut cx.global_mut::<SettingsGlobal>().store;
        store
            .set_user(keys::AI_PROVIDER_KIND, json!("deepseek"))
            .unwrap();
        store
            .set_user(keys::AI_MODEL, json!("deepseek-chat"))
            .unwrap();
        store
            .set_user(keys::AI_KEY_REF, json!("bosk-ai-deepseek"))
            .unwrap();
        store
            .set_user(keys::AI_RULE_TEMPLATE_FALLBACK, json!(true))
            .unwrap();
    });
    let mem_creds = Arc::new(MemoryCredentialStore::new());
    let pid = cx.update(|_, cx| {
        cx.global::<SettingsGlobal>()
            .store
            .repo_path()
            .map(Path::to_path_buf)
    });
    assert!(pid.is_some());
    cx.update(|_, cx| {
        let state = ai_runtime_state(cx);
        let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
        guard.credentials = mem_creds.clone();
        guard.bump_generation();
    });
    cx.update_window_entity(&panel, |panel, _window, cx| {
        panel.commit_view_mut().unwrap().refresh_ai_context(cx);
    });
    assert_not_in_tree(cx, handle, "commit-ai-generate");

    ai_resolver::save_api_key(
        mem_creds.as_ref(),
        "bosk-ai-deepseek",
        "sk-test-key-123456789",
    )
    .expect("save key into memory keychain");
    cx.update(|_, cx| {
        let state = ai_runtime_state(cx);
        state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .bump_generation();
    });
    cx.update_window_entity(&panel, |panel, _window, cx| {
        panel.commit_view_mut().unwrap().refresh_ai_context(cx);
    });
    assert_visible(cx, handle, "commit-ai-generate");
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 4. 首次同意（N 行精确、commit_message 与 conflict_resolution 隔离、落盘后才发）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn consent_lines_summary_and_commit_message_purpose_isolation(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = setup_basic_staged_repo("consent");
    let state_dir = temp_dir("consent");
    let fake = FakeCommitProvider::new("FakeCommitConsent");
    let label = "FakeCommitConsent";
    let provider_id = provider_id_for_label(label);
    let repo_key = repo.repo_key();

    // 预先授予「冲突合并」用途同意（落盘）——绝不能因此自动同意 commit_message。
    grant_consent_direct(
        &state_dir,
        &repo_key,
        &provider_id,
        PURPOSE_CONFLICT_RESOLUTION,
    );

    setup_test_app(
        cx,
        &state_dir,
        Some(repo.path()),
        fake_overrides(&state_dir, fake.clone(), None),
    );
    let session = repo.session();
    let (panel, handle, cx) = open_panel(cx, session);
    wait_panel_status(&panel, cx, "status loaded");

    // 用与生产完全相同的设置构造本地期望摘要（精确 N 行）。
    let expected_prepared = cx.update(|_, cx| {
        let ai = cx.global::<SettingsGlobal>().store.resolve().ai;
        build_commit_request(
            repo.path(),
            ai_resolver::CommitMode::Normal,
            &commit_message_options_from_ai_settings(&ai),
        )
        .expect("local build_commit_request")
    });
    let expected_summary = expected_prepared.summary(label);

    click(cx, handle, "commit-ai-generate");
    assert_visible(cx, handle, "commit-ai-consent-dialog");
    assert_eq!(
        element_label(cx, handle, "commit-ai-consent-lines"),
        expected_summary
    );
    assert!(expected_summary.starts_with("将发送约 ") && expected_summary.contains(label));
    assert_eq!(
        expected_prepared.sent_lines,
        expected_summary
            .trim_start_matches("将发送约 ")
            .split_whitespace()
            .next()
            .unwrap()
            .parse::<usize>()
            .unwrap()
    );
    let detail = element_label(cx, handle, "commit-ai-consent-detail");
    assert!(detail.contains("commit_message") && detail.contains("conflict_resolution"));
    assert_eq!(fake.call_count(), 0, "未同意前绝不发送任何请求");
    assert_eq!(message_value(&panel, cx), "");

    // 取消：同意框关闭，不记录 commit_message、保留原 conflict_resolution，0 请求。
    click(cx, handle, "commit-ai-consent-cancel");
    assert_not_in_tree(cx, handle, "commit-ai-consent-dialog");
    assert_eq!(fake.call_count(), 0);
    {
        let on_disk = ConsentStore::open(consent_file_path(&state_dir)).unwrap();
        assert!(on_disk.has_consent(&repo_key, &provider_id, PURPOSE_CONFLICT_RESOLUTION));
        assert!(
            !on_disk.has_consent(&repo_key, &provider_id, PURPOSE_COMMIT_MESSAGE),
            "取消不授予 commit_message 同意"
        );
    }

    // 再生成 → 同意框再出现 → 点「同意并生成」→ 落盘后才发请求。
    click(cx, handle, "commit-ai-generate");
    assert_visible(cx, handle, "commit-ai-consent-dialog");
    click(cx, handle, "commit-ai-consent-accept");
    // 同意后落盘检查（同步完成，无需等待后台线程即可查文件）。
    {
        let on_disk = ConsentStore::open(consent_file_path(&state_dir)).unwrap();
        assert!(
            on_disk.has_consent(&repo_key, &provider_id, PURPOSE_COMMIT_MESSAGE),
            "同意后 commit_message 用途立即持久化"
        );
        assert!(
            on_disk.has_consent(&repo_key, &provider_id, PURPOSE_CONFLICT_RESOLUTION),
            "授予 commit_message 同意不抹掉已有 conflict_resolution 用途"
        );
        let json_text = std::fs::read_to_string(consent_file_path(&state_dir)).unwrap();
        assert!(json_text.contains("commit_message") && json_text.contains("conflict_resolution"));
    }
    wait_ai_draft(&panel, cx, "draft after consent accept");
    assert_eq!(fake.call_count(), 1, "同意并持久化后发送 1 次请求");
    assert_eq!(
        message_value(&panel, cx),
        "",
        "同意后也只产草稿，不改编辑框"
    );

    // 撤销「冲突合并」用途同意不应影响 commit_message 同意：再点重生成不再弹同意框。
    {
        let mut store = ConsentStore::open(consent_file_path(&state_dir)).unwrap();
        store
            .revoke_for(&repo_key, &provider_id, PURPOSE_CONFLICT_RESOLUTION)
            .unwrap();
    }
    click(cx, handle, "commit-ai-draft-regenerate");
    wait_ai_idle(&panel, cx, "regenerate without new consent prompt");
    assert_not_in_tree(cx, handle, "commit-ai-consent-dialog");
    assert_eq!(fake.call_count(), 2);
    assert_eq!(repo.commit_count(), 1);
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 5. 空 diff 禁用（普通提交无暂存变更 + 纯改信息 amend + 未跟踪文件提示）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn empty_diff_disables_generate_button_and_shortcut_never_calls_provider(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::init("empty-diff");
    repo.write_file("tracked.txt", "base line\n");
    repo.commit_all("feat: base commit");
    // 纯 amend 路径测试分两步：
    // ① 当前 HEAD 是单提交 root commit（Amend 对空树 diff 非空），先造第二个 commit 再构造纯改信息 amend。
    repo.write_file("tracked.txt", "base line\nsecond line\n");
    repo.commit_all("fix: second commit");
    // 工作区有未暂存脏改动 + 未跟踪文件，但暂存区 diff 为空。
    repo.write_file("tracked.txt", "base line\nsecond line\nUNSTAGED_ONLY\n");
    repo.write_file("new_untracked.rs", "fn untracked() {}\n");

    let state_dir = temp_dir("empty-diff");
    let fake = FakeCommitProvider::new("FakeCommitEmptyDiff");
    setup_test_app(
        cx,
        &state_dir,
        Some(repo.path()),
        fake_overrides(&state_dir, fake.clone(), None),
    );
    grant_consent_direct(
        &state_dir,
        &repo.repo_key(),
        &provider_id_for_label("FakeCommitEmptyDiff"),
        PURPOSE_COMMIT_MESSAGE,
    );

    let session = repo.session();
    let (panel, handle, cx) = open_panel(cx, session);
    wait_panel_status(&panel, cx, "status loaded");

    cx.read(|cx| {
        let view = panel.read(cx).commit_view().unwrap();
        assert!(view.ai_generate_visible(), "provider 已配置 → 按钮显示");
        assert!(view.ai_diff_empty(), "暂存 diff 为空（未暂存/未跟踪不算）");
        assert!(!view.ai_generate_enabled(), "空 diff 按钮禁用");
        assert!(view.ai_generate_disabled_reason().is_some());
    });
    assert_visible(cx, handle, "commit-ai-generate-hint");
    let hint = element_label(cx, handle, "commit-ai-generate-hint");
    assert!(
        hint.contains("diff 为空") && hint.contains("暂存"),
        "提示含先暂存引导：{hint}"
    );

    // 点击禁用按钮：0 请求、0 草稿、0 同意框。
    click(cx, handle, "commit-ai-generate");
    poll_panel(&panel, cx);
    assert_eq!(fake.call_count(), 0);
    assert!(cx.read(|cx| panel.read(cx).commit_view().unwrap().ai_draft().is_none()));
    assert_not_in_tree(cx, handle, "commit-ai-consent-dialog");

    // Ctrl+G 快捷键在空 diff 下同样不发请求。
    focus_message_input(&panel, cx);
    cx.simulate_keystrokes("ctrl-g");
    poll_panel(&panel, cx);
    assert_eq!(fake.call_count(), 0, "空 diff Ctrl+G 也不调用 provider");

    // 纯改信息 amend 场景：不改动文件内容，仅将暂存区置于与 HEAD~1 相同或切换模式验证 diff 基准。
    // 构造真正「纯改信息 amend」：checkout 上一提交的文件内容到暂存区？那会改变 HEAD 内容。
    // 按 ai-resolver 定义 Amend diff 为 `git diff --cached HEAD~1`：对「暂存区树 == HEAD~1 树」
    // 的情况（例如 git reset --soft HEAD~1 后未再改文件？reset --soft 会把 HEAD 移到 HEAD~1 而 index 保持原 HEAD 树）。
    // 用 `git read-tree HEAD~1` 把 index 直接设为 HEAD~1 的树 → HEAD 不动而 `git diff --cached HEAD~1` 严格为空！
    let head_before = repo.head();
    repo.git_ok(&["read-tree", "HEAD~1"]);
    assert_eq!(repo.head(), head_before, "read-tree 只改 index 不改 HEAD");
    // 与 ai-resolver build_commit_request(Amend) 的空 diff 判定交叉验证一致。
    let amend_prepared = build_commit_request(
        repo.path(),
        ai_resolver::CommitMode::Amend,
        &ai_resolver::CommitMessageOptions::default(),
    )
    .unwrap();
    assert!(
        amend_prepared.context.is_empty_diff(),
        "index 与 HEAD~1 相同时算出的 diff 为空"
    );

    // 勾选 Amend（真实点击 `commit-amend`）→ 面板重新探测 → 空 diff 禁用。
    click(cx, handle, "commit-amend");
    cx.update_window_entity(&panel, |panel, _window, cx| {
        let view = panel.commit_view_mut().unwrap();
        view.refresh_ai_context(cx);
    });
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().unwrap();
        assert!(view.draft().amend);
        assert!(view.ai_diff_empty(), "纯改信息 amend 算出的 diff 为空");
        assert!(!view.ai_generate_enabled());
        assert!(
            view.ai_generate_disabled_reason()
                .unwrap_or_default()
                .contains("amend")
                || view
                    .ai_generate_disabled_reason()
                    .unwrap_or_default()
                    .contains("diff 为空")
        );
    });
    click(cx, handle, "commit-ai-generate");
    poll_panel(&panel, cx);
    assert_eq!(fake.call_count(), 0, "纯改信息 amend 也不调用 provider");

    // 恢复 staged 变更（git reset 回 HEAD 再 add 新改动）→ 按钮恢复可用，可正常生成（Amend 上下文含原提交信息）。
    repo.git_ok(&["reset", "--mixed", "HEAD"]);
    repo.write_file("extra.txt", "amend staged extra\n");
    repo.stage("extra.txt");
    cx.update_window_entity(&panel, |panel, _window, cx| {
        let view = panel.commit_view_mut().unwrap();
        view.refresh_now(cx);
        view.refresh_ai_context(cx);
    });
    assert!(cx.read(|cx| !panel.read(cx).commit_view().unwrap().ai_diff_empty()));
    assert!(cx.read(|cx| panel.read(cx).commit_view().unwrap().ai_generate_enabled()));
    click(cx, handle, "commit-ai-generate");
    wait_ai_draft(&panel, cx, "amend mode draft after staging extra");
    assert_eq!(fake.call_count(), 1);
    let req = fake.last_request().unwrap();
    assert!(
        req.user_prompt.contains("Amend"),
        "amend 模式上下文：{}",
        &req.user_prompt[..req.user_prompt.len().min(200)]
    );
    assert!(
        req.user_prompt.contains("原提交信息") && req.user_prompt.contains("fix: second commit")
    );
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 6. 未暂存脏文件绝不进请求；CommitMode::All（commit -a）三支上下文区分验证
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn unstaged_dirty_excluded_in_normal_and_commit_a_branch_uses_head_diff(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = setup_basic_staged_repo("context-modes");
    // 同一文件上再叠加未暂存改动：Normal（git diff --cached）不含它，All（git diff HEAD）含它。
    let staged_content = repo.read_file("src/main.rs");
    let unstaged_marker = "UNSTAGED_UNCOMMITTED_LINE_654321";
    repo.write_file(
        "src/main.rs",
        &format!("{staged_content}\n// {unstaged_marker}\n"),
    );
    assert!(repo.status_porcelain().starts_with("MM "));

    let state_dir = temp_dir("context-modes");
    let fake = FakeCommitProvider::new("FakeCommitModes");
    setup_test_app(
        cx,
        &state_dir,
        Some(repo.path()),
        fake_overrides(&state_dir, fake.clone(), None),
    );
    let provider_id = provider_id_for_label("FakeCommitModes");
    grant_consent_direct(
        &state_dir,
        &repo.repo_key(),
        &provider_id,
        PURPOSE_COMMIT_MESSAGE,
    );

    // 通过面板（Normal）生成：不含 unstaged marker。
    let session = repo.session();
    let (panel, _handle, cx) = open_panel(cx, session);
    wait_panel_status(&panel, cx, "status loaded");
    click(cx, _handle, "commit-ai-generate");
    wait_ai_draft(&panel, cx, "normal mode draft");
    assert_eq!(fake.call_count(), 1);
    let normal_prompt = fake.last_request().unwrap().user_prompt;
    assert!(normal_prompt.contains("STAGED_VISIBLE_123"));
    assert!(
        !normal_prompt.contains(unstaged_marker),
        "未暂存脏内容绝不进 Normal 请求"
    );

    // commit -a 等价分支 CommitMode::All（controller 公开入口，git diff HEAD）：含 unstaged marker。
    cx.update_window_entity(&panel, |panel, _window, cx| {
        let view = panel.commit_view_mut().unwrap();
        let msg = view.message_value(cx);
        assert!(view.ai_mut().request_generate(
            repo.path(),
            ai_resolver::CommitMode::All,
            &msg,
            cx
        ));
    });
    // `commit -a` 因 tree_hash 与 Normal 相同但 mode 不同：缓存键含 mode → 会发新请求！
    wait_ai_idle(&panel, cx, "commit -a mode generation");
    assert_eq!(
        fake.call_count(),
        2,
        "CommitMode 不同缓存键不同，正常发新请求"
    );
    let all_prompt = fake.last_request().unwrap().user_prompt;
    assert!(
        all_prompt.contains(unstaged_marker),
        "commit -a 等价上下文应含工作区已跟踪修改"
    );
    assert_eq!(
        message_value(&panel, cx),
        "",
        "两种模式都只产草稿不改编辑框"
    );
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 7. Stale：index 变化 → 「基于旧暂存内容」提示 → 可重新生成；stale 不阻塞手动提交
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn index_change_marks_draft_stale_regenerate_clears_and_stale_does_not_block_commit(
    cx: &mut TestAppContext,
) {
    init_app(cx);
    let repo = setup_basic_staged_repo("stale");
    let state_dir = temp_dir("stale");
    let fake = FakeCommitProvider::new("FakeCommitStale");
    setup_test_app(
        cx,
        &state_dir,
        Some(repo.path()),
        fake_overrides(&state_dir, fake.clone(), None),
    );
    grant_consent_direct(
        &state_dir,
        &repo.repo_key(),
        &provider_id_for_label("FakeCommitStale"),
        PURPOSE_COMMIT_MESSAGE,
    );

    let session = repo.session();
    let (panel, handle, cx) = open_panel(cx, session);
    wait_panel_status(&panel, cx, "status loaded");

    click(cx, handle, "commit-ai-generate");
    wait_ai_draft(&panel, cx, "initial draft");
    let first_tree = cx.read(|cx| {
        panel
            .read(cx)
            .commit_view()
            .unwrap()
            .ai_draft()
            .unwrap()
            .tree_hash
            .clone()
    });
    assert!(!cx.read(|cx| panel.read(cx).commit_view().unwrap().ai_draft_stale()));
    assert_not_in_tree(cx, handle, "commit-ai-draft-stale");

    // 再次暂存新文件（index 变化）→ 面板收到新 status 快照后 stale 提示出现。
    repo.write_file("second_staged.txt", "second file staged after generation\n");
    repo.stage("second_staged.txt");
    let new_tree = ai_resolver::current_index_tree_hash(repo.path()).unwrap();
    assert_ne!(new_tree, first_tree);
    cx.update_window_entity(&panel, |panel, _window, cx| {
        let view = panel.commit_view_mut().unwrap();
        view.refresh_now(cx);
        view.refresh_ai_context(cx);
    });
    assert!(cx.read(|cx| panel.read(cx).commit_view().unwrap().ai_draft_stale()));
    assert_visible(cx, handle, "commit-ai-draft-stale");
    assert!(element_label(cx, handle, "commit-ai-draft-stale").contains("基于旧暂存内容"));
    assert_visible(cx, handle, "commit-ai-stale-regenerate");

    // 点击 stale 条上的「重新生成」→ 新草稿绑定新树哈希，stale 提示消失，编辑框仍未被改。
    click(cx, handle, "commit-ai-stale-regenerate");
    wait_until("regenerated fresh draft", Duration::from_secs(20), || {
        poll_panel(&panel, cx);
        cx.read(|cx| {
            let view = panel.read(cx).commit_view().unwrap();
            view.ai_draft().is_some_and(|d| d.tree_hash == new_tree) && !view.ai_draft_stale()
        })
    });
    assert_eq!(fake.call_count(), 2, "重新生成调用 provider 一次");
    assert_not_in_tree(cx, handle, "commit-ai-draft-stale");
    assert_eq!(
        message_value(&panel, cx),
        "",
        "stale 重新生成也不直接覆盖编辑框"
    );

    // 再次改动 index 制造 stale，然后不重新生成、直接采用并手动提交 → 提交成功（stale 不阻塞）。
    repo.write_file("third_staged.txt", "third staged content\n");
    repo.stage("third_staged.txt");
    let final_tree = ai_resolver::current_index_tree_hash(repo.path()).unwrap();
    cx.update_window_entity(&panel, |panel, _window, cx| {
        panel.commit_view_mut().unwrap().refresh_ai_context(cx);
    });
    assert!(cx.read(|cx| panel.read(cx).commit_view().unwrap().ai_draft_stale()));
    click(cx, handle, "commit-ai-draft-adopt");
    assert!(cx.read(|cx| panel.read(cx).commit_view().unwrap().can_submit(cx)));
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "manual commit with previously stale message");
    cx.read(|cx| {
        assert!(
            panel
                .read(cx)
                .commit_view()
                .unwrap()
                .last_outcome()
                .is_some()
        );
    });
    let committed = repo.commit_count();
    assert_eq!(committed, 2);
    // 确认提交真的包含第三次暂存的文件（stale 只提示，不强拦用户）。
    let show_stat = repo.git_ok(&["show", "--stat", "--format=%H", "HEAD"]);
    assert!(show_stat.contains("third_staged.txt"), "{show_stat}");
    assert_ne!(final_tree, "");
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 8. 规则模板静默回退（503 / 网络错误 / 坏输出）与关闭开关后的非阻塞失败
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn provider_failure_silent_rule_template_fallback_and_fallback_disabled_never_blocks(
    cx: &mut TestAppContext,
) {
    init_app(cx);
    let repo = setup_basic_staged_repo("fallback");
    let state_dir = temp_dir("fallback");
    let fake = FakeCommitProvider::new("FakeCommitFallback");
    setup_test_app(
        cx,
        &state_dir,
        Some(repo.path()),
        fake_overrides(&state_dir, fake.clone(), None),
    );
    grant_consent_direct(
        &state_dir,
        &repo.repo_key(),
        &provider_id_for_label("FakeCommitFallback"),
        PURPOSE_COMMIT_MESSAGE,
    );

    let session = repo.session();
    let (panel, handle, cx) = open_panel(cx, session);
    wait_panel_status(&panel, cx, "status loaded");

    // a) HTTP 503 → 静默回退规则模板草稿（source == RuleTemplate），编辑框不变，采用后可提交。
    fake.set_behavior(FakeBehavior::Fail(AiError::Http {
        status: 503,
        message: "upstream unavailable".to_string(),
    }));
    click(cx, handle, "commit-ai-generate");
    wait_ai_draft(&panel, cx, "rule template fallback after 503");
    assert_eq!(
        cx.read(|cx| panel
            .read(cx)
            .commit_view()
            .unwrap()
            .ai_draft()
            .unwrap()
            .source),
        ai_resolver::DraftSource::RuleTemplate
    );
    assert!(cx.read(|cx| {
        panel
            .read(cx)
            .commit_view()
            .unwrap()
            .ai_draft()
            .unwrap()
            .subject
            .contains("修改 1 个文件")
    }));
    assert_eq!(message_value(&panel, cx), "");
    assert_not_in_tree(cx, handle, "commit-ai-error");
    assert!(element_label(cx, handle, "commit-ai-notice").contains("规则模板"));
    click(cx, handle, "commit-ai-draft-discard");

    // b) 坏输出（JSON 形态但 schema 校验失败）→ 同样回退规则模板。
    fake.set_behavior(FakeBehavior::FixedContent(
        "{\"wrong\":\"field\",\"extra\":1}".to_string(),
    ));
    click(cx, handle, "commit-ai-generate");
    wait_ai_draft(&panel, cx, "rule template fallback after bad schema output");
    assert_eq!(
        cx.read(|cx| panel
            .read(cx)
            .commit_view()
            .unwrap()
            .ai_draft()
            .unwrap()
            .source),
        ai_resolver::DraftSource::RuleTemplate
    );
    click(cx, handle, "commit-ai-draft-discard");

    // c) 纯文本输出（非 JSON）→ 回退纯文本解析 DraftSource::AiPlainText（confidence 0.5，type 从 conventional 推断）。
    fake.set_behavior(FakeBehavior::FixedContent(
        "fix: 纯文本回退首行\n\n纯文本正文第一行\n".to_string(),
    ));
    click(cx, handle, "commit-ai-generate");
    wait_ai_draft(&panel, cx, "plain text fallback draft");
    {
        let d = cx.read(|cx| {
            panel
                .read(cx)
                .commit_view()
                .unwrap()
                .ai_draft()
                .unwrap()
                .clone()
        });
        assert_eq!(d.source, ai_resolver::DraftSource::AiPlainText);
        assert_eq!(d.subject, "fix: 纯文本回退首行");
        assert_eq!(d.r#type, "fix");
        assert!(d.body.unwrap_or_default().contains("纯文本正文"));
    }
    // 先保留该草稿不撤销，用于验证下面生成失败不会破坏已有草稿。

    // d) 关闭规则模板开关 → 网络错误不再回退模板，只显示非阻塞提示；用户手写/直接提交完全不受影响！
    cx.update(|_, cx| set_ai_rule_template_fallback(false, cx));
    fake.set_behavior(FakeBehavior::Fail(AiError::Network(
        "connection refused (fake)".to_string(),
    )));
    let calls_before = fake.call_count();
    // 点击草稿卡「重新生成」（force 绕过同树哈希缓存，确保真实发起一次 provider 调用）。
    click(cx, handle, "commit-ai-draft-regenerate");
    wait_ai_idle(&panel, cx, "failed generation with fallback disabled");
    assert_eq!(
        fake.call_count(),
        calls_before + 1,
        "重新生成强制发起新请求而非读缓存"
    );
    assert_eq!(
        cx.read(|cx| panel
            .read(cx)
            .commit_view()
            .unwrap()
            .ai_draft()
            .map(|d| d.subject.clone())),
        Some("fix: 纯文本回退首行".to_string()),
        "失败且无回退时保留用户已有草稿，不破坏"
    );
    assert_visible(cx, handle, "commit-ai-error");
    assert!(element_label(cx, handle, "commit-ai-error").contains("不阻塞提交"));

    // 失败不阻塞提交：用户正常输入文字并点击「提交」成功落库。
    focus_message_input(&panel, cx);
    cx.update_window(handle, |_view, window, cx| {
        window.input("fix: 手写提交不受 AI 失败影响", cx);
    })
    .expect("type manual commit message");
    poll_panel(&panel, cx);
    assert_eq!(repo.commit_count(), 1, "AI 失败绝不自动提交");
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "manual commit still works after AI failure");
    assert_eq!(repo.commit_count(), 2);
    assert_eq!(repo.head_subject(), "fix: 手写提交不受 AI 失败影响");
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 9. Preferences → AI 页：规则模板回退开关与 commit_message 同意管理 UI
// ---------------------------------------------------------------------------

struct AiPreferencesHost {
    state: Entity<SettingsState>,
    pages: Vec<SettingPage>,
}

impl AiPreferencesHost {
    fn new(window: &mut gpui_kit::Window, cx: &mut Context<Self>, page_ix: usize) -> Self {
        let pages = preferences_pages();
        let state = cx.new(|cx| {
            let mut state = SettingsState::new(window, cx);
            state.set_selected_index(
                SelectIndex {
                    page_ix,
                    group_ix: None,
                },
                cx,
            );
            state
        });
        Self { state, pages }
    }
}

impl Render for AiPreferencesHost {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        _cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div().size_full().child(
            Settings::new("bosk-ai-commit-prefs-test")
                .searchable(false)
                .pages(self.pages.clone())
                .state(&self.state),
        )
    }
}

fn reveal_item(host: &Entity<AiPreferencesHost>, cx: &mut VisualTestContext, id: &str) {
    let state = cx.update(|_, cx| host.read(cx).state.clone());
    cx.update(|window, cx| {
        state.update(cx, |state, cx| {
            state.reveal_item(SharedString::from(id.to_string()), cx);
        });
        window.render_frame(cx);
        window.render_frame(cx);
    });
    cx.run_until_parked();
}

#[gpui_kit::test]
fn preferences_rule_template_toggle_and_commit_consent_management(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::init("prefs-repo");
    repo.write_file("a.txt", "a\n");
    repo.commit_all("base");

    let state_dir = temp_dir("prefs");
    let fake = FakeCommitProvider::new("FakeCommitPrefs");
    setup_test_app(
        cx,
        &state_dir,
        Some(repo.path()),
        fake_overrides(&state_dir, fake, None),
    );
    let provider_id = provider_id_for_label("FakeCommitPrefs");
    let repo_key = repo.repo_key();
    grant_consent_direct(
        &state_dir,
        &repo_key,
        &provider_id,
        PURPOSE_CONFLICT_RESOLUTION,
    );
    grant_consent_direct(&state_dir, &repo_key, &provider_id, PURPOSE_COMMIT_MESSAGE);

    assert_eq!(
        preferences_pages().len(),
        10,
        "沿用 #133 第 10 页 AI 页（索引 9），不新增页签"
    );

    let mut handle = None;
    let (host, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        AiPreferencesHost::new(window, cx, AI_PREFERENCES_PAGE_INDEX)
    });
    let handle = handle.unwrap();

    // a) 规则模板开关默认开启 → 点击关闭写 settings.json（不触发 is_secret_key）→ 再点击开启。
    reveal_item(&host, cx, "ai-rule-template-fallback-item");
    assert_visible(cx, handle, "ai-toggle-rule-template-fallback");
    assert!(element_label(cx, handle, "ai-toggle-rule-template-fallback").contains("开"));
    click(cx, handle, "ai-toggle-rule-template-fallback");
    assert!(!cx.update(|_, cx| {
        cx.global::<SettingsGlobal>()
            .store
            .resolve()
            .ai
            .rule_template_fallback
    }));
    assert_eq!(
        cx.update(|_, cx| {
            cx.global::<SettingsGlobal>()
                .store
                .resolve_value("ai.rule_template_fallback")
        }),
        Some(json!(false))
    );
    assert!(element_label(cx, handle, "ai-toggle-rule-template-fallback").contains("关"));
    click(cx, handle, "ai-toggle-rule-template-fallback");
    assert!(cx.update(|_, cx| {
        cx.global::<SettingsGlobal>()
            .store
            .resolve()
            .ai
            .rule_template_fallback
    }));
    // 确认磁盘 settings.json 也写入该键。
    let on_disk: Value = serde_json::from_str(
        &std::fs::read_to_string(SettingsStore::new(&state_dir, None).user_file()).unwrap(),
    )
    .unwrap();
    assert_eq!(on_disk.get("ai.rule_template_fallback"), Some(&json!(true)));

    // b) 同意管理：展示 conflict_resolution 与 commit_message 两种用途；独立撤销 commit_message。
    reveal_item(&host, cx, "ai-consent-management-item");
    assert_visible(cx, handle, "ai-consent-entry-0");
    assert!(element_label(cx, handle, "ai-consent-entry-0").contains("commit_message"));
    assert!(element_label(cx, handle, "ai-consent-entry-0").contains("conflict_resolution"));
    let current_label = element_label(cx, handle, "ai-consent-current-repo");
    assert!(
        current_label.contains("冲突合并同意：已同意")
            && current_label.contains("提交信息同意：已同意"),
        "{current_label}"
    );

    click(cx, handle, "ai-consent-revoke-commit-current");
    {
        let on_disk = ConsentStore::open(consent_file_path(&state_dir)).unwrap();
        assert!(!on_disk.has_consent(&repo_key, &provider_id, PURPOSE_COMMIT_MESSAGE));
        assert!(on_disk.has_consent(&repo_key, &provider_id, PURPOSE_CONFLICT_RESOLUTION));
    }
    reveal_item(&host, cx, "ai-consent-management-item");
    assert!(element_label(cx, handle, "ai-consent-current-repo").contains("提交信息同意：未同意"));
    // 按行「撤销冲突合并同意」同样只移除对应用途（原有 #133 按钮语义不变）。
    click(cx, handle, "ai-consent-revoke-0");
    {
        let on_disk = ConsentStore::open(consent_file_path(&state_dir)).unwrap();
        assert!(!on_disk.has_consent(&repo_key, &provider_id, PURPOSE_CONFLICT_RESOLUTION));
    }
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 10. 绝不 --no-verify：真实 commit-msg 钩子拒绝 → 保留草稿与编辑框 → 修复后提交成功
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn commit_msg_hook_rejection_keeps_draft_and_never_uses_no_verify(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = setup_basic_staged_repo("hook");
    repo.install_hook(
        "commit-msg",
        "#!/bin/sh\necho \"ai-commit-test-hook: reject message\" >&2\nexit 1\n",
    );
    let initial_head = repo.head();
    let initial_count = repo.commit_count();

    let state_dir = temp_dir("hook");
    let fake = FakeCommitProvider::new("FakeCommitHook");
    setup_test_app(
        cx,
        &state_dir,
        Some(repo.path()),
        fake_overrides(&state_dir, fake.clone(), None),
    );
    grant_consent_direct(
        &state_dir,
        &repo.repo_key(),
        &provider_id_for_label("FakeCommitHook"),
        PURPOSE_COMMIT_MESSAGE,
    );

    let session = repo.session();
    let (panel, handle, cx) = open_panel(cx, session);
    wait_panel_status(&panel, cx, "status loaded");

    click(cx, handle, "commit-ai-generate");
    wait_ai_draft(&panel, cx, "draft before hook commit");
    click(cx, handle, "commit-ai-draft-adopt");
    let adopted = message_value(&panel, cx);
    assert!(adopted.contains("feat: 默认 AI 提交主题"));

    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "hook reject result");
    cx.read(|cx| {
        let view = panel.read(cx).commit_view().unwrap();
        assert_eq!(view.failure_kind(), Some(CommitFailureKind::HookRejected));
        assert!(
            view.hook_output()
                .unwrap_or("")
                .contains("ai-commit-test-hook: reject message")
        );
        assert!(
            view.message_value(cx).contains("feat: 默认 AI 提交主题"),
            "钩子拒绝保留草稿"
        );
    });
    assert_eq!(
        repo.head(),
        initial_head,
        "钩子拒绝时 HEAD 不变（证明未自动加 --no-verify）"
    );
    assert_eq!(repo.commit_count(), initial_count);
    assert_visible(cx, handle, "commit-hook-output");

    // 移除钩子后直接重试（编辑框草稿仍在）→ 提交成功。
    repo.remove_hook("commit-msg");
    click(cx, handle, "commit-submit");
    wait_commit_done(&panel, cx, "retry after removing hook");
    assert_eq!(repo.commit_count(), initial_count + 1);
    assert!(repo.head_message().contains("feat: 默认 AI 提交主题"));
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 11. 快捷键 Ctrl+G 与多标签 Workbench 隔离（草稿与每仓库同意跟随仓库不串写）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn ctrl_g_shortcut_generates_draft_without_touching_editor_or_commit(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = setup_basic_staged_repo("ctrl-g");
    let state_dir = temp_dir("ctrl-g");
    let fake = FakeCommitProvider::new("FakeCommitCtrlG");
    setup_test_app(
        cx,
        &state_dir,
        Some(repo.path()),
        fake_overrides(&state_dir, fake.clone(), None),
    );
    grant_consent_direct(
        &state_dir,
        &repo.repo_key(),
        &provider_id_for_label("FakeCommitCtrlG"),
        PURPOSE_COMMIT_MESSAGE,
    );

    let session = repo.session();
    let (panel, handle, cx) = open_panel(cx, session);
    wait_panel_status(&panel, cx, "status loaded");
    focus_message_input(&panel, cx);
    render_frame(cx, handle);
    cx.simulate_keystrokes("ctrl-g");
    wait_ai_draft(&panel, cx, "draft generated via ctrl-g shortcut");
    assert_eq!(fake.call_count(), 1, "Ctrl+G 快捷键触发生成请求");
    assert_visible(cx, handle, "commit-ai-draft-card");
    assert_eq!(
        message_value(&panel, cx),
        "",
        "Ctrl+G 只生成草稿，不填编辑框"
    );
    assert_eq!(repo.commit_count(), 1, "Ctrl+G 绝不自动提交");
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[gpui_kit::test]
fn workbench_multi_tab_commit_draft_and_consent_isolated_per_repo(cx: &mut TestAppContext) {
    init_app(cx);
    let repo_a = setup_basic_staged_repo("tabs-a");
    let repo_b = TestRepo::init("tabs-b");
    repo_b.write_file("b.txt", "b base\n");
    repo_b.commit_all("feat: repo b base");
    repo_b.write_file("b.txt", "b changed staged\n");
    repo_b.stage("b.txt");

    let state_dir = temp_dir("tabs");
    let fake = FakeCommitProvider::new("FakeCommitTabs");
    setup_test_app(
        cx,
        &state_dir,
        None,
        AiTestOverrides {
            credentials: Some(Arc::new(MemoryCredentialStore::new())),
            provider: Some(fake.clone()),
            consent_path: Some(consent_file_path(&state_dir)),
            consent_in_memory: false,
        },
    );
    let provider_id = provider_id_for_label("FakeCommitTabs");
    grant_consent_direct(
        &state_dir,
        &repo_a.repo_key(),
        &provider_id,
        PURPOSE_COMMIT_MESSAGE,
    );

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let (view, wcx) = cx.add_window_view(|window, cx| {
        WorkbenchView::new(
            LayoutStore::new(state_dir.join(format!("layout-{stamp}"))),
            vec![repo_a.path.clone(), repo_b.path.clone()],
            None,
            window,
            cx,
        )
    });
    let session_a = wcx
        .update(|_window, cx| view.read(cx).session_at(0).cloned())
        .unwrap();
    let session_b = wcx
        .update(|_window, cx| view.read(cx).session_at(1).cloned())
        .unwrap();
    wait_until(
        "both sessions status loaded",
        Duration::from_secs(10),
        || {
            let a = session_a.status_snapshot();
            let b = session_b.status_snapshot();
            !a.loading && a.entries.is_some() && !b.loading && b.entries.is_some()
        },
    );

    let area_a_id = wcx.update(|_window, cx| view.read(cx).tab_area(0).unwrap().entity_id());
    // 用受限作用域避免同时持有两个 VisualTestContext 可变借用。
    let panel_a = {
        let mut handle = None;
        let (panel, vcx_a) = wcx.add_window_view(|window, cx| {
            handle = Some(window.window_handle());
            CommitPanel::for_area(window, cx, Some(area_a_id))
        });
        let handle_a = handle.unwrap();
        wait_panel_status(&panel, vcx_a, "panel A status");
        click(vcx_a, handle_a, "commit-ai-generate");
        wait_ai_draft(&panel, vcx_a, "draft on tab A panel");
        assert_visible(vcx_a, handle_a, "commit-ai-draft-card");
        panel
    };
    assert_eq!(fake.call_count(), 1);
    assert!(wcx.read(|cx| panel_a.read(cx).commit_view().unwrap().ai_draft().is_some()));

    // Workbench 切到标签 2（Ctrl+2）→ 活动 area / repo_path 切到 B；B 面板无 A 草稿，B 需自己的同意。
    wcx.simulate_keystrokes("ctrl-2");
    let area_b_id = wcx.update(|_window, cx| {
        let b_active = view
            .read(cx)
            .active_area()
            .expect("active area after ctrl-2")
            .clone();
        assert_eq!(
            SessionRegistry::lookup(cx, b_active.entity_id())
                .and_then(|entry| entry.session)
                .map(|s| s.repo_path().to_path_buf()),
            Some(repo_b.path.clone()),
            "Ctrl+2 后活动 area 绑定仓库 B"
        );
        assert_eq!(
            cx.global::<SettingsGlobal>()
                .store
                .repo_path()
                .map(Path::to_path_buf),
            Some(repo_b.path.clone()),
            "SettingsGlobal.repo_path 跟随切到 B"
        );
        b_active.entity_id()
    });
    assert_ne!(area_a_id, area_b_id);

    {
        let mut handle = None;
        let (panel_b, vcx_b) = wcx.add_window_view(|window, cx| {
            handle = Some(window.window_handle());
            CommitPanel::for_area(window, cx, Some(area_b_id))
        });
        let handle_b = handle.unwrap();
        wait_panel_status(&panel_b, vcx_b, "panel B status");
        assert_eq!(
            vcx_b.read(|cx| panel_b
                .read(cx)
                .commit_view()
                .unwrap()
                .repo_path()
                .to_path_buf()),
            repo_b.path
        );
        assert!(vcx_b.read(|cx| panel_b.read(cx).commit_view().unwrap().ai_draft().is_none()));
        assert_not_in_tree(vcx_b, handle_b, "commit-ai-draft-card");

        click(vcx_b, handle_b, "commit-ai-generate");
        assert_visible(vcx_b, handle_b, "commit-ai-consent-dialog");
        assert_eq!(fake.call_count(), 1, "仓库 B 未同意 → 不发送 B 的请求");
        click(vcx_b, handle_b, "commit-ai-consent-cancel");
        assert_eq!(fake.call_count(), 1);
        assert!(vcx_b.read(|cx| panel_b.read(cx).commit_view().unwrap().ai_draft().is_none()));
    }

    {
        let on_disk = ConsentStore::open(consent_file_path(&state_dir)).unwrap();
        assert!(!on_disk.has_consent(&repo_b.repo_key(), &provider_id, PURPOSE_COMMIT_MESSAGE));
        assert!(on_disk.has_consent(&repo_a.repo_key(), &provider_id, PURPOSE_COMMIT_MESSAGE));
    }

    // 切回标签 1（Ctrl+1）：SettingsGlobal.repo_path 回到 A；A 面板草稿仍在且未提交。
    wcx.simulate_keystrokes("ctrl-1");
    wcx.update(|_window, cx| {
        assert_eq!(
            cx.global::<SettingsGlobal>()
                .store
                .repo_path()
                .map(Path::to_path_buf),
            Some(repo_a.path.clone()),
            "Ctrl+1 切回 A 后 repo_path 恢复 A"
        );
    });
    assert!(wcx.read(|cx| panel_a.read(cx).commit_view().unwrap().ai_draft().is_some()));
    assert_eq!(repo_a.commit_count(), 1);
    assert_eq!(repo_b.commit_count(), 1);
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 12. 真实 HTTP provider（不注入 fake AiProvider）→ 本地 127.0.0.1 mock HTTP server：
//     API key 只在 Authorization 请求头、不进 body；temperature=0；200 JSON 与 503 回退
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn real_http_provider_commit_msg_keychain_header_and_http_503_fallback(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = setup_basic_staged_repo("http-real");
    repo.write_file(
        "src/main.rs",
        "fn main() {\n    println!(\"STAGED_VISIBLE_123\");\n}\n\nfn helper() -> u32 { 42 }\n// UNSTAGED_HTTP_MARKER\n",
    );
    let server = LocalHttpServer::start(
        200,
        "{\"subject\":\"feat: HTTP 真实链路主题\",\"body\":\"来自本地 mock HTTP 服务\",\"type\":\"feat\",\"confidence\":0.95}",
    );

    let state_dir = temp_dir("http-real");
    let mem_creds = Arc::new(MemoryCredentialStore::new());
    ai_resolver::save_api_key(
        mem_creds.as_ref(),
        "http-test-key-ref",
        "sk-http-secret-key-135",
    )
    .expect("save key into memory keychain");

    cx.update(|cx| {
        let mut store = SettingsStore::new(&state_dir, Some(repo.path().to_path_buf()));
        store
            .set_user(keys::AI_PROVIDER_KIND, json!("openai-compatible"))
            .unwrap();
        store
            .set_user(keys::AI_BASE_URL, json!(server.base_url.clone()))
            .unwrap();
        store
            .set_user(keys::AI_MODEL, json!("mock-http-model"))
            .unwrap();
        store
            .set_user(keys::AI_KEY_REF, json!("http-test-key-ref"))
            .unwrap();
        cx.set_global(SettingsGlobal { store });
        configure_ai_test_overrides(
            cx,
            AiTestOverrides {
                credentials: Some(mem_creds.clone()),
                provider: None, // 关键：不注入 provider_override，走真实 create_provider / reqwest HTTP！
                consent_path: Some(consent_file_path(&state_dir)),
                consent_in_memory: false,
            },
        );
    });

    let session = repo.session();
    let (panel, handle, cx) = open_panel(cx, session);
    wait_panel_status(&panel, cx, "status loaded");
    assert_visible(cx, handle, "commit-ai-generate");

    click(cx, handle, "commit-ai-generate");
    assert_visible(cx, handle, "commit-ai-consent-dialog");
    let summary = element_label(cx, handle, "commit-ai-consent-lines");
    assert!(
        summary.contains("将发送约") && summary.contains("OpenAI-compatible"),
        "{summary}"
    );
    assert_eq!(server.count(), 0, "未同意前真实 HTTP 也不发请求");

    click(cx, handle, "commit-ai-consent-accept");
    wait_ai_draft(&panel, cx, "HTTP 200 draft");
    assert_eq!(server.count(), 1);
    assert_eq!(
        cx.read(|cx| panel
            .read(cx)
            .commit_view()
            .unwrap()
            .ai_draft()
            .unwrap()
            .subject
            .clone()),
        "feat: HTTP 真实链路主题"
    );
    assert_eq!(
        cx.read(|cx| panel
            .read(cx)
            .commit_view()
            .unwrap()
            .ai_draft()
            .unwrap()
            .source),
        ai_resolver::DraftSource::AiJson
    );
    let (headers, body) = server.last_request().expect("recorded http request");
    assert_eq!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer sk-http-secret-key-135"),
        "API key 从 keychain（内存 store）读取并放入 Authorization 头"
    );
    assert!(
        !body.contains("sk-http-secret-key-135"),
        "API key 绝不出现在请求 body"
    );
    let body_json: Value = serde_json::from_str(&body).expect("request body is JSON");
    assert_eq!(body_json["temperature"], json!(0));
    assert_eq!(body_json["model"], json!("mock-http-model"));
    let user_msg = body_json["messages"][1]["content"].as_str().unwrap_or("");
    assert!(user_msg.contains("STAGED_VISIBLE_123"));
    assert!(
        !user_msg.contains("UNSTAGED_HTTP_MARKER"),
        "HTTP body 也不含未暂存工作区修改"
    );

    // HTTP 503 → 真实 HTTP 状态码错误 → 规则模板静默回退（草稿替换为规则模板）。
    server.set_response(503, "");
    click(cx, handle, "commit-ai-draft-regenerate");
    let start = Instant::now();
    loop {
        poll_panel(&panel, cx);
        let ok = cx.read(|cx| {
            panel
                .read(cx)
                .commit_view()
                .unwrap()
                .ai_draft()
                .is_some_and(|d| d.source == ai_resolver::DraftSource::RuleTemplate)
        });
        if ok {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "等待 HTTP 503 规则模板回退超时"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(server.count(), 2, "重生成发出了第二次真实 HTTP 请求");
    assert_eq!(repo.commit_count(), 1, "真实 HTTP 路径同样只产草稿不提交");
    let _ = std::fs::remove_dir_all(&state_dir);
}
