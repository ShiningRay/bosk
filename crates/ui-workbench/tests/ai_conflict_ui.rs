//! AI 冲突合并 UI 集成与 GPUI 测试（issue #133 / docs/plan.md §10.6）。
//!
//! 覆盖验收矩阵：
//! - 真实 git merge 冲突 → 冲突面板 AI 解决（fake `AiProvider`）→ 展示 resolution /
//!   reason / confidence → **未 Accept 前不写不 add（status 仍 `UU`）** → Accept 映射
//!   `HunkChoice`（仅内存选择）→ 显式 apply / stage → 显式 Continue 完成合并；Reject 保持原状；
//!   手改路径（AI Manual 打底 + 真实键盘输入 + 显式写入）。
//! - 首次使用同意对话框显示「将发送约 N 行到 <provider>」（精确行数与本地 `build_request`
//!   统计一致）→ 取消不发请求不记录同意 → 同意后写 `ConsentStore` JSON 才发请求；
//!   未配置 provider / 缺 keychain key 时 AI 按钮全部隐藏、不弹同意框；上下文排除 lockfile。
//! - schema 失败回退（`Fallback` → 仅展示冲突，不产生建议、保留冲突标记与 UU）与请求失败
//!   错误态；真实 HTTP 客户端（`create_provider` → `OpenAiCompatibleProvider`）打本地
//!   127.0.0.1 mock HTTP server：验证 key 只进请求头 Authorization、不进 body、temperature=0。
//! - 平凡冲突启发式队列（真实 whitespace-only / import-order 冲突）：列表展示、应用（仅选择）、
//!   跳过、暂停/恢复，绝不自动写文件或 `git add`。
//! - Preferences → AI 页：provider 类型/base_url/model 读写、API key 只写内存 fake keychain
//!   store（`MemoryCredentialStore`）且界面/JSON 不显示明文、保存即清空输入框、脱敏开关与自定义
//!   patterns、每仓库同意查看与撤销（保留 commit_message 用途隔离）。
//! - 多标签 Workbench：AI 状态跟随活动标签、切标签不串建议/同意框、`SettingsGlobal.repo_path`
//!   跟随活动仓库、每仓库同意隔离；同面板切文件后迟到的 AI 响应被丢弃。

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
    AI_KEYCHAIN_SERVICE, AiError, AiProvider, ConsentStore, CredentialStore, MemoryCredentialStore,
    ModelResolution, ModelResolutionKind, PURPOSE_COMMIT_MESSAGE, PURPOSE_CONFLICT_RESOLUTION,
    QueueState, ResolutionRequest, ResolutionResponse, build_request,
};
use conflict::{
    DEFAULT_MAX_BLOB_BYTES, HunkChoice, OperationKind, analyze_three_way, detect_conflict_state,
    list_conflicts, read_three_way_file_from_entry,
};
use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::setting::{SelectIndex, SettingPage, Settings, SettingsState};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, ElementId, Entity, IntoElement, ParentElement as _,
    Render, ScrollDelta, SharedString, Styled as _, TestAppContext, VisualContext as _,
    VisualTestContext, div, point, px,
};
use serde_json::json;
use ui_workbench::commit_graph::CommitGraphSession;
use ui_workbench::conflict_panel::ConflictView;
use ui_workbench::panels::{ConflictPanel, activate_conflict_panel};
use ui_workbench::settings::keys;
use ui_workbench::{
    AI_PREFERENCES_PAGE_INDEX, AiReviewDecision, AiTestOverrides, ConflictPanelRegistry,
    LayoutStore, SettingsGlobal, SettingsStore, WorkbenchView, ai_api_key_input_entity,
    ai_runtime_state, ai_text_input_entity, build_redactor, configure_ai_test_overrides,
    context_options_from_ai_settings, evaluate_provider_status, grant_conflict_ai_consent,
    preferences_pages, register_workbench_panels, set_ai_model, set_ai_provider_kind,
};

// ---------------------------------------------------------------------------
// 真实 git 仓库夹具
// ---------------------------------------------------------------------------

const BASE: &str = "line01\nline02\nline03\nline04\nline05\nline06\nline07\nline08\nline09\nline10\nline11\nline12\n";
const MAIN: &str = "line01\nmain 02\nline03\nline04\nline05\nline06\nline07\nmain 08\nline09\nline10\nline11\nmain 12\n";
const FEATURE: &str = "line01\nfeature 02\nline03\nline04\nline05\nline06\nline07\nfeature 08\nline09\nline10\nline11\nline12\n";

struct TestRepo {
    path: PathBuf,
}

impl TestRepo {
    fn init(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-ai-ui-it-{name}-{}-{}",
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
        repo.git_ok(&["config", "user.email", "ai-ui@bosk.local"]);
        repo.git_ok(&["config", "user.name", "Bosk AI UI Test"]);
        repo.git_ok(&["config", "core.autocrlf", "false"]);
        repo.git_ok(&["config", "core.eol", "lf"]);
        repo.git_ok(&["config", "commit.gpgsign", "false"]);
        repo.git_ok(&["config", "tag.gpgsign", "false"]);
        repo.git_ok(&["config", "merge.conflictStyle", "merge"]);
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

    fn git_fail(&self, args: &[&str]) -> Output {
        let out = self.run_git(args);
        assert!(!out.status.success(), "git {args:?} unexpectedly succeeded");
        out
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

    fn head(&self) -> String {
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_string()
    }

    fn status_for(&self, path: &str) -> String {
        self.git_ok(&["status", "--porcelain", "--", path])
    }

    fn status_porcelain(&self) -> String {
        self.git_ok(&["status", "--porcelain"])
    }

    fn unmerged(&self) -> String {
        self.git_ok(&["ls-files", "-u"])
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

fn setup_merge_conflict(name: &str) -> (TestRepo, String) {
    let repo = TestRepo::init(name);
    repo.write_file("shared.txt", BASE);
    repo.commit_all("base");
    repo.git_ok(&["switch", "-q", "-c", "feature"]);
    repo.write_file("shared.txt", FEATURE);
    repo.commit_all("feature changes");
    repo.git_ok(&["switch", "-q", "main"]);
    repo.write_file("shared.txt", MAIN);
    let main_head = repo.commit_all("main changes");
    repo.git_fail(&["merge", "feature"]);
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    (repo, main_head)
}

/// 单文件三类 hunk：hunk 0 逻辑冲突（非平凡），hunk 1 纯空白冲突，hunk 2 import 顺序冲突。
fn setup_trivial_and_logic_conflict(name: &str) -> TestRepo {
    let repo = TestRepo::init(name);
    let base = "// header\n\
fn mode() -> &'static str {\n    \"base\"\n}\n\
// sa1\n// sa2\n// sa3\n// sa4\n// sa5\n// sa6\n\
    let total = base_value(1);\n\
// sb1\n// sb2\n// sb3\n// sb4\n// sb5\n// sb6\n\
// import-placeholder-1\n// import-placeholder-2\n// import-placeholder-3\n\
// tail\n";
    let ours = "// header\n\
fn mode() -> &'static str {\n    \"main_fast\"\n}\n\
// sa1\n// sa2\n// sa3\n// sa4\n// sa5\n// sa6\n\
let total  =  base_value(1);\n\
// sb1\n// sb2\n// sb3\n// sb4\n// sb5\n// sb6\n\
use crate::alpha;\nuse crate::beta;\nuse crate::gamma;\n\
// tail\n";
    let theirs = "// header\n\
fn mode() -> &'static str {\n    \"feature_new\"\n}\n\
// sa1\n// sa2\n// sa3\n// sa4\n// sa5\n// sa6\n\
    let   total = base_value(1);\n\
// sb1\n// sb2\n// sb3\n// sb4\n// sb5\n// sb6\n\
use crate::gamma;\nuse crate::beta;\nuse crate::alpha;\n\
// tail\n";
    repo.write_file("src/demo.rs", base);
    repo.commit_all("base");
    repo.git_ok(&["switch", "-q", "-c", "feature"]);
    repo.write_file("src/demo.rs", theirs);
    repo.commit_all("feature");
    repo.git_ok(&["switch", "-q", "main"]);
    repo.write_file("src/demo.rs", ours);
    repo.commit_all("main");
    repo.git_fail(&["merge", "feature"]);
    assert_eq!(repo.status_for("src/demo.rs"), "UU src/demo.rs\n");
    repo
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bosk-ai-ui-state-{tag}-{}-{}",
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
// Fake AiProvider（明确测试用途；记录请求、可切换 schema/HTTP 失败、可加延时）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum FakeMode {
    Normal,
    SchemaError,
    InvalidManualSuggestion,
    HttpFail(u16),
}

struct FakeState {
    requests: Vec<ResolutionRequest>,
    mode: FakeMode,
    delay: Duration,
}

struct FakeProvider {
    label: String,
    state: Mutex<FakeState>,
}

impl FakeProvider {
    fn new(label: &str) -> Self {
        Self {
            label: label.to_string(),
            state: Mutex::new(FakeState {
                requests: Vec::new(),
                mode: FakeMode::Normal,
                delay: Duration::ZERO,
            }),
        }
    }

    fn set_behavior(&self, mode: FakeMode, delay: Duration) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.mode = mode;
        guard.delay = delay;
    }

    fn call_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests
            .len()
    }

    fn requests(&self) -> Vec<ResolutionRequest> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests
            .clone()
    }
}

impl AiProvider for FakeProvider {
    fn provider_label(&self) -> String {
        self.label.clone()
    }

    fn resolve(&self, request: &ResolutionRequest) -> Result<ResolutionResponse, AiError> {
        let (mode, delay) = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.requests.push(request.clone());
            (guard.mode.clone(), guard.delay)
        };
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        match mode {
            FakeMode::Normal => {
                let resolutions = request
                    .hunk_ids
                    .iter()
                    .map(|id| {
                        if id % 2 == 0 {
                            ModelResolution {
                                hunk_id: *id,
                                resolution: ModelResolutionKind::Theirs,
                                resolved_text: None,
                                reason: format!(
                                    "fake 理由 hunk {id}：采用传入侧实现以保留新增逻辑"
                                ),
                                confidence: 0.87,
                            }
                        } else {
                            ModelResolution {
                                hunk_id: *id,
                                resolution: ModelResolutionKind::Manual,
                                resolved_text: Some(format!("ai-manual-{id}\n")),
                                reason: format!("fake 理由 hunk {id}：手动合并两侧片段"),
                                confidence: 0.72,
                            }
                        }
                    })
                    .collect();
                Ok(ResolutionResponse {
                    resolutions,
                    model: Some("fake-model-v1".to_string()),
                })
            }
            FakeMode::SchemaError => Err(AiError::SchemaValidation(
                "模拟 schema 校验失败：未知字段 extra_field".to_string(),
            )),
            FakeMode::InvalidManualSuggestion => Ok(ResolutionResponse {
                resolutions: request
                    .hunk_ids
                    .iter()
                    .map(|id| ModelResolution {
                        hunk_id: *id,
                        resolution: ModelResolutionKind::Manual,
                        // manual 缺 resolved_text → suggestions_from_response 校验失败 → Fallback
                        resolved_text: None,
                        reason: "manual 缺 resolved_text".to_string(),
                        confidence: 0.5,
                    })
                    .collect(),
                model: Some("fake-model-v1".to_string()),
            }),
            FakeMode::HttpFail(status) => Err(AiError::Http {
                status,
                message: "fake provider upstream failure".to_string(),
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// 本地真实 HTTP mock server（std TcpListener，供 create_provider 真 HTTP 路径测试）
// ---------------------------------------------------------------------------

struct HttpPlan {
    status: u16,
    content: String,
}

type RecordedHttpRequest = (String, HashMap<String, String>, String);

struct LocalHttpServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    plan: Arc<Mutex<HttpPlan>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LocalHttpServer {
    fn start(initial_status: u16, initial_content: impl Into<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local http server");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let base_url = format!("http://{}/v1", listener.local_addr().expect("local addr"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let plan = Arc::new(Mutex::new(HttpPlan {
            status: initial_status,
            content: initial_content.into(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let reqs = requests.clone();
        let plan_thread = plan.clone();
        let stop_thread = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let req = read_http_request(&mut stream);
                        let (status, content) = {
                            let guard = plan_thread.lock().unwrap_or_else(|p| p.into_inner());
                            (guard.status, guard.content.clone())
                        };
                        reqs.lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push((req.0, req.1, req.2));
                        let body = format!(
                            "{{\"model\":\"mock-llm\",\"choices\":[{{\"message\":{{\"role\":\"assistant\",\"content\":{}}}}}]}}",
                            serde_json::to_string(&content).unwrap_or_else(|_| "\"\"".to_string())
                        );
                        let status_line = match status {
                            200 => "200 OK",
                            401 => "401 Unauthorized",
                            500 => "500 Internal Server Error",
                            _ => "200 OK",
                        };
                        let _ = write!(
                            stream,
                            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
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

    fn request_count(&self) -> usize {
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
            break pos;
        }
        let mut chunk = [0u8; 2048];
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break buffer.len(),
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
        if buffer.len() > 4 * 1024 * 1024 {
            break buffer.len();
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let method = lines.next().unwrap_or("").to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_len {
        let mut chunk = [0u8; 2048];
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    }
    let body =
        String::from_utf8_lossy(&buffer[body_start..(body_start + content_len).min(buffer.len())])
            .into_owned();
    (method, headers, body)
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

fn install_ai_test_overrides(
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

fn poll_panel(panel: &Entity<ConflictPanel>, cx: &mut VisualTestContext) {
    cx.update_window_entity(panel, |panel, window, cx| {
        if let Some(view) = panel.conflict_view_mut() {
            view.poll_background(window, cx);
        }
    });
}

fn wait_view(
    panel: &Entity<ConflictPanel>,
    cx: &mut VisualTestContext,
    what: &str,
    mut pred: impl FnMut(&ConflictView) -> bool,
) {
    let start = Instant::now();
    loop {
        poll_panel(panel, cx);
        cx.run_until_parked();
        let ready = cx.read(|cx| panel.read(cx).conflict_view().is_some_and(&mut pred));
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

fn type_into_entity(
    cx: &mut VisualTestContext,
    handle: AnyWindowHandle,
    input: &Entity<InputState>,
    text: &str,
) {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, cx| {
        input.update(cx, |state, cx| state.focus(window, cx));
    })
    .expect("focus input");
    cx.update_window(handle, |_view, window, cx| {
        window.input(text, cx);
    })
    .expect("type into input");
    render_frame(cx, handle);
}

fn type_into_textarea(
    cx: &mut VisualTestContext,
    handle: AnyWindowHandle,
    input: &Entity<TextareaState>,
    text: &str,
) {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, cx| {
        input.update(cx, |state, cx| state.focus(window, cx));
    })
    .expect("focus input");
    cx.update_window(handle, |_view, window, cx| {
        window.input(text, cx);
    })
    .expect("type into input");
    render_frame(cx, handle);
}

fn scroll_hunks(cx: &mut VisualTestContext, handle: AnyWindowHandle, dy: f32) {
    render_frame(cx, handle);
    cx.update_window(handle, |_view, window, cx| {
        window.scroll(
            ElementId::Name(SharedString::from("conflict-hunks")),
            ScrollDelta::Pixels(point(px(0.0), px(dy))),
            cx,
        );
    })
    .expect("scroll conflict-hunks");
}

fn open_panel<'a>(
    cx: &'a mut TestAppContext,
    repo: &TestRepo,
) -> (
    Entity<ConflictPanel>,
    AnyWindowHandle,
    &'a mut VisualTestContext,
) {
    let session = repo.session();
    let mut handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        ConflictPanel::with_session(window, cx, session)
    });
    (panel, handle.expect("window handle"), cx)
}

fn override_provider_id(label: &str) -> String {
    format!("override:{label}")
}

// ---------------------------------------------------------------------------
// 1. 完整链路：真实 merge 冲突 → 同意对话框（N 行）→ fake AI 建议 →
//    未 Accept 前 UU/冲突标记 → Accept / Reject / 手改 → 显式 apply / stage / Continue
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn merge_ai_consent_suggestions_accept_reject_manual_apply_stage_continue(cx: &mut TestAppContext) {
    init_app(cx);
    let (repo, main_head) = setup_merge_conflict("ai-e2e");
    let state_dir = temp_dir("e2e");
    let consent_path = state_dir.join("ai-consent.json");
    let fake = Arc::new(FakeProvider::new("FakeDeepSeek"));
    let creds: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());
    install_ai_test_overrides(
        cx,
        &state_dir,
        Some(repo.path()),
        AiTestOverrides {
            credentials: Some(creds),
            provider: Some(fake.clone()),
            consent_path: Some(consent_path.clone()),
            consent_in_memory: false,
        },
    );

    let (panel, handle, cx) = open_panel(cx, &repo);
    wait_view(&panel, cx, "merge conflict loaded", |view| {
        view.operation_kind() == Some(OperationKind::Merge)
            && view.selected_path() == Some("shared.txt")
            && view.hunk_count() == 2
            && view.ai_buttons_visible()
    });

    assert_visible(cx, handle, "conflict-ai-resolve-all");
    assert_visible(cx, handle, "conflict-hunk-0-ai");
    assert_visible(cx, handle, "conflict-abort");
    assert_not_in_tree(cx, handle, "conflict-ai-consent-dialog");

    // 1) 单 hunk「AI 解决」首次触发同意对话框：精确行数来自 ai-resolver build_request。
    click(cx, handle, "conflict-hunk-0-ai");
    let prompt = cx.read(|cx| {
        panel
            .read(cx)
            .conflict_view()
            .unwrap()
            .ai()
            .consent_prompt()
            .cloned()
            .expect("consent prompt shown")
    });
    assert_eq!(prompt.repo_key, repo.repo_key());
    assert_eq!(prompt.hunk_ids, vec![0]);
    assert!(prompt.summary.contains("将发送约"));
    assert!(prompt.summary.contains("FakeDeepSeek"));
    // 与直接调用 ai-resolver build_request 得到的 sent_lines 完全一致。
    let entry = list_conflicts(repo.path()).unwrap().remove(0);
    let three_way =
        read_three_way_file_from_entry(repo.path(), &entry, DEFAULT_MAX_BLOB_BYTES).unwrap();
    let analysis = analyze_three_way(&three_way);
    let expected_prepared = build_request(
        &three_way,
        &analysis.hunks[..1],
        &context_options_from_ai_settings(&ui_workbench::settings::AiSettings::default()),
    )
    .unwrap();
    assert_eq!(prompt.sent_lines, expected_prepared.sent_lines);
    assert_eq!(prompt.summary, expected_prepared.summary("FakeDeepSeek"));

    assert_visible(cx, handle, "conflict-ai-consent-dialog");
    assert_eq!(
        element_label(cx, handle, "conflict-ai-consent-lines"),
        expected_prepared.summary("FakeDeepSeek")
    );
    assert_visible(cx, handle, "conflict-ai-consent-accept");
    assert_visible(cx, handle, "conflict-ai-consent-cancel");
    assert_visible(cx, handle, "conflict-abort");
    // 未同意绝不发请求！
    assert_eq!(fake.call_count(), 0, "未同意前绝不调用 provider");
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");

    // 2) 先点取消：不记录同意、不发请求。
    click(cx, handle, "conflict-ai-consent-cancel");
    assert_not_in_tree(cx, handle, "conflict-ai-consent-dialog");
    assert_eq!(fake.call_count(), 0);
    assert!(
        ConsentStore::open(&consent_path)
            .unwrap()
            .requires_consent(&repo.repo_key(), &override_provider_id("FakeDeepSeek")),
        "取消后仍应为未同意状态"
    );

    // 3) 再点单 hunk AI → 同意后记录 JSON 才发请求。
    click(cx, handle, "conflict-hunk-0-ai");
    click(cx, handle, "conflict-ai-consent-accept");
    wait_view(&panel, cx, "hunk 0 suggestion returned", |view| {
        !view.ai().is_loading() && view.ai().suggestion_for(0).is_some()
    });
    assert_eq!(fake.call_count(), 1, "同意后恰好发出一次请求");
    assert_eq!(fake.requests()[0].hunk_ids, vec![0]);
    assert_eq!(fake.requests()[0].temperature, 0.0, "temperature 固定 0");
    assert!(
        ConsentStore::open(&consent_path).unwrap().has_consent(
            &repo.repo_key(),
            &override_provider_id("FakeDeepSeek"),
            PURPOSE_CONFLICT_RESOLUTION
        ),
        "同意已持久化到本地 JSON"
    );

    assert_not_in_tree(cx, handle, "conflict-ai-consent-dialog");
    assert_visible(cx, handle, "conflict-ai-suggestion-0");
    let sug_label = element_label(cx, handle, "conflict-ai-suggestion-0");
    assert!(sug_label.contains("AI 建议："), "{sug_label}");
    assert!(sug_label.contains("87%"), "置信度显示：{sug_label}");
    assert!(
        sug_label.contains("fake 理由 hunk 0"),
        "理由显示：{sug_label}"
    );
    assert!(element_label(cx, handle, "conflict-ai-summary").contains("将发送约"));

    // 安全红线：AI 返回后、未 Accept 前，不写文件、不 add、不自动选择 hunk！
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert!(!repo.unmerged().is_empty());
    assert!(repo.read_file("shared.txt").contains("<<<<<<<"));
    assert!(cx.read(|cx| {
        panel
            .read(cx)
            .conflict_view()
            .unwrap()
            .hunk_choices()
            .iter()
            .all(|c| c.is_none())
    }));

    // 4) 「AI 解决全部」：已同意，不再弹同意框，返回全部 2 个 hunk 的建议。
    click(cx, handle, "conflict-ai-resolve-all");
    assert!(
        cx.read(|cx| panel
            .read(cx)
            .conflict_view()
            .unwrap()
            .ai()
            .consent_prompt()
            .is_none()),
        "已同意后不再弹同意对话框"
    );
    wait_view(&panel, cx, "both hunk suggestions returned", |view| {
        !view.ai().is_loading()
            && view.ai().suggestion_for(0).is_some()
            && view.ai().suggestion_for(1).is_some()
    });
    assert_eq!(fake.call_count(), 2);
    let summary_label = element_label(cx, handle, "conflict-ai-suggestion-1");
    assert!(summary_label.contains("72%"), "{summary_label}");
    assert!(
        summary_label.contains("手动合并两侧片段"),
        "{summary_label}"
    );
    // 仍未 Accept：工作区与 index 未动。
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert!(repo.read_file("shared.txt").contains("<<<<<<<"));

    // 5) Accept hunk 0（Theirs）→ 仅填入 HunkChoice，磁盘仍 UU、冲突标记仍在！
    click(cx, handle, "conflict-ai-accept-0");
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().unwrap();
        assert_eq!(view.hunk_choices()[0], Some(HunkChoice::Theirs));
        assert_eq!(view.hunk_choices()[1], None, "hunk 1 尚未处理");
        assert_eq!(
            view.ai().suggestion_for(0).unwrap().decision,
            AiReviewDecision::Accepted
        );
    });
    assert_eq!(
        repo.status_for("shared.txt"),
        "UU shared.txt\n",
        "Accept 本身绝不写盘或 stage"
    );
    assert!(repo.read_file("shared.txt").contains("<<<<<<<"));
    assert!(element_label(cx, handle, "conflict-ai-suggestion-0").contains("已 Accept"));

    // 6) hunk 1 先设一个用户原有选择，再 Reject 建议 → 原有选择保持原状，绝不写盘。
    scroll_hunks(cx, handle, -260.0);
    cx.update_window_entity(&panel, |panel, window, cx| {
        let view = panel.conflict_view_mut().unwrap();
        view.choose_hunk(1, ui_workbench::HunkAction::BothOursThenTheirs, window, cx);
    });
    assert_eq!(
        cx.read(|cx| panel.read(cx).conflict_view().unwrap().hunk_choices()[1].clone()),
        Some(HunkChoice::BothOursThenTheirs)
    );
    assert_visible(cx, handle, "conflict-ai-reject-1");
    click(cx, handle, "conflict-ai-reject-1");
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().unwrap();
        assert_eq!(
            view.hunk_choices()[1],
            Some(HunkChoice::BothOursThenTheirs),
            "Reject 必须保留用户原选择不变"
        );
        assert_eq!(
            view.ai().suggestion_for(1).unwrap().decision,
            AiReviewDecision::Rejected
        );
    });
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert!(repo.read_file("shared.txt").contains("<<<<<<<"));

    // 7) hunk 1 手改路径：AI Manual 文本打底 → 手动编辑框打开并真实输入 → 精确手改文本。
    click(cx, handle, "conflict-ai-edit-1");
    assert_visible(cx, handle, "conflict-manual-input");
    assert_eq!(
        cx.read(|cx| panel.read(cx).conflict_view().unwrap().manual_hunk()),
        Some(1)
    );
    assert!(matches!(
        &cx.read(|cx| panel.read(cx).conflict_view().unwrap().hunk_choices()[1].clone()),
        Some(HunkChoice::Manual(t)) if t.contains("ai-manual-1")
    ));
    let manual_input = cx.read(|cx| {
        panel
            .read(cx)
            .conflict_view()
            .unwrap()
            .manual_input()
            .clone()
    });
    type_into_textarea(cx, handle, &manual_input, "typed-manual-edit");
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().unwrap();
        match &view.hunk_choices()[1] {
            Some(HunkChoice::Manual(text)) => assert!(text.contains("typed-manual-edit"), "{text}"),
            other => panic!("expected Manual after typing, got {other:?}"),
        }
        assert_eq!(
            view.ai().suggestion_for(1).unwrap().decision,
            AiReviewDecision::ManualEdited
        );
    });
    cx.update_window_entity(&panel, |panel, window, cx| {
        panel
            .conflict_view_mut()
            .unwrap()
            .set_manual_text("exact manual resolution\n", window, cx);
    });
    let expected_content = conflict::resolve_file(
        &three_way,
        &[
            HunkChoice::Theirs,
            HunkChoice::Manual("exact manual resolution\n".to_string()),
        ],
    )
    .content;
    // 手改文本设置后仍未落盘。
    assert!(repo.read_file("shared.txt").contains("<<<<<<<"));
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");

    // 8) 用户显式点击「写入工作区（不暂存）」：磁盘更新但仍 UU（不自动 git add）。
    click(cx, handle, "conflict-apply");
    wait_view(&panel, cx, "apply only done", |view| {
        !view.is_acting()
            && view
                .notice()
                .is_some_and(|notice| notice.contains("已写入工作区（未暂存）"))
    });
    assert_eq!(repo.read_file("shared.txt"), expected_content);
    assert_eq!(
        repo.status_for("shared.txt"),
        "UU shared.txt\n",
        "写入工作区绝不自动 stage"
    );
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    // 9) 用户显式点击「标记已解决（git add）」：stage 但仍不自动 Continue / commit。
    click(cx, handle, "conflict-stage");
    wait_view(&panel, cx, "stage done", |view| {
        !view.is_acting() && view.entries().is_empty()
    });
    assert!(repo.unmerged().is_empty());
    assert_eq!(repo.status_for("shared.txt"), "M  shared.txt\n");
    assert_eq!(repo.head(), main_head, "stage 后绝不自动产生 merge commit");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );
    assert_visible(cx, handle, "conflict-abort");
    assert_visible(cx, handle, "conflict-continue");

    // 10) 用户显式点击 Continue → merge 完成。
    click(cx, handle, "conflict-continue");
    wait_view(&panel, cx, "continue done", |view| {
        !view.is_acting()
            && view.operation_kind().is_none()
            && view.notice().is_some_and(|n| n.contains("已完成"))
    });
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("shared.txt"), expected_content);
    assert_eq!(repo.git_ok(&["show", "HEAD:shared.txt"]), expected_content);
    assert_eq!(
        repo.git_ok(&["rev-list", "--parents", "-n", "1", "HEAD"])
            .split_whitespace()
            .count(),
        3,
        "merge commit 有两个父提交"
    );
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 2. 未配置 provider / 缺 key → AI 按钮隐藏；lockfile 上下文排除不发请求
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn unconfigured_provider_hides_ai_buttons_and_excluded_lockfile_never_sent(
    cx: &mut TestAppContext,
) {
    init_app(cx);
    let (repo, _) = setup_merge_conflict("ai-hidden");

    // A) 完全未配置 provider（默认 provider_kind 为空）。
    let state_dir = temp_dir("hidden");
    install_ai_test_overrides(
        cx,
        &state_dir,
        Some(repo.path()),
        AiTestOverrides {
            consent_in_memory: true,
            ..AiTestOverrides::default()
        },
    );
    let (panel, handle, cx) = open_panel(cx, &repo);
    wait_view(
        &panel,
        cx,
        "conflict loaded while provider unconfigured",
        |view| view.selected_path() == Some("shared.txt") && view.hunk_count() == 2,
    );
    assert!(!cx.read(|cx| panel.read(cx).conflict_view().unwrap().ai_buttons_visible()));
    assert_not_in_tree(cx, handle, "conflict-ai-resolve-all");
    assert_not_in_tree(cx, handle, "conflict-hunk-0-ai");
    assert_not_in_tree(cx, handle, "conflict-hunk-1-ai");
    assert_not_in_tree(cx, handle, "conflict-ai-consent-dialog");
    assert_visible(cx, handle, "conflict-ai-unconfigured-hint");
    assert!(
        element_label(cx, handle, "conflict-ai-unconfigured-hint").contains("Preferences → AI")
    );
    assert_visible(cx, handle, "conflict-abort");

    // 即使直接调用程序化入口也拒绝发送（防御深度）。
    let returned = cx.update_window_entity(&panel, |panel, _window, cx| {
        panel.conflict_view_mut().unwrap().request_ai_hunk(0, cx)
    });
    assert!(!returned, "未配置 provider 时 request_ai_hunk 返回 false");

    // B) 配置了 kind/model 但 keychain 缺必需 key → 仍隐藏。
    cx.update(|_, cx| {
        set_ai_provider_kind("deepseek", cx);
        set_ai_model("deepseek-chat", cx);
    });
    poll_panel(&panel, cx);
    assert!(cx.read(|cx| !panel.read(cx).conflict_view().unwrap().ai_buttons_visible()));
    assert_not_in_tree(cx, handle, "conflict-ai-resolve-all");
    assert_not_in_tree(cx, handle, "conflict-hunk-0-ai");

    // C) 上下文安全排除：lockfile（Cargo.lock）冲突即使 provider 可用也拒绝发送。
    let state_dir_c = temp_dir("lockfile");
    let lock_repo = TestRepo::init("lockfile-conflict");
    lock_repo.write_file("Cargo.lock", "version = 3\npkg = \"base\"\n");
    lock_repo.commit_all("base");
    lock_repo.git_ok(&["switch", "-q", "-c", "feature"]);
    lock_repo.write_file("Cargo.lock", "version = 3\npkg = \"feature\"\n");
    lock_repo.commit_all("feature");
    lock_repo.git_ok(&["switch", "-q", "main"]);
    lock_repo.write_file("Cargo.lock", "version = 3\npkg = \"main\"\n");
    lock_repo.commit_all("main");
    lock_repo.git_fail(&["merge", "feature"]);

    let fake = Arc::new(FakeProvider::new("FakeForLock"));
    let fake_creds: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());
    let fake_for_setup = fake.clone();
    cx.update(|_, cx| {
        configure_ai_test_overrides(
            cx,
            AiTestOverrides {
                credentials: Some(fake_creds),
                provider: Some(fake_for_setup),
                consent_path: None,
                consent_in_memory: true,
            },
        );
        grant_conflict_ai_consent(
            &lock_repo.repo_key(),
            &override_provider_id("FakeForLock"),
            cx,
        )
        .unwrap();
    });
    let (lock_panel, lock_handle, cx) = open_panel(cx, &lock_repo);
    wait_view(&lock_panel, cx, "Cargo.lock conflict loaded", |view| {
        view.selected_path() == Some("Cargo.lock") && view.hunk_count() >= 1
    });
    assert_visible(cx, lock_handle, "conflict-hunk-0-ai");
    click(cx, lock_handle, "conflict-hunk-0-ai");
    cx.read(|cx| {
        let view = lock_panel.read(cx).conflict_view().unwrap();
        let err = view.ai().error().expect("lockfile exclusion error shown");
        assert!(err.contains("lockfile"), "排除原因说明：{err}");
    });
    assert_visible(cx, lock_handle, "conflict-ai-error");
    assert_eq!(
        fake.call_count(),
        0,
        "lockfile 被上下文安全排除，绝不发送请求"
    );
    assert_eq!(lock_repo.status_for("Cargo.lock"), "UU Cargo.lock\n");
    let _ = state_dir_c;
}

// ---------------------------------------------------------------------------
// 3. schema 失败回退（仅展示冲突）与 provider 失败错误态
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn ai_schema_fallback_and_request_error_show_conflict_only(cx: &mut TestAppContext) {
    init_app(cx);
    let (repo, _) = setup_merge_conflict("ai-fallback");
    let state_dir = temp_dir("fallback");
    let fake = Arc::new(FakeProvider::new("FakeFallback"));
    fake.set_behavior(FakeMode::HttpFail(503), Duration::ZERO);
    let creds: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());
    install_ai_test_overrides(
        cx,
        &state_dir,
        Some(repo.path()),
        AiTestOverrides {
            credentials: Some(creds),
            provider: Some(fake.clone()),
            consent_in_memory: true,
            ..AiTestOverrides::default()
        },
    );
    // 预先授予同意（直接调 ConsentStore API）。
    cx.update(|cx| {
        grant_conflict_ai_consent(&repo.repo_key(), &override_provider_id("FakeFallback"), cx)
            .unwrap();
    });

    let (panel, handle, cx) = open_panel(cx, &repo);
    wait_view(&panel, cx, "loaded", |view| view.hunk_count() == 2);

    // 3a) provider 网络/HTTP 失败 → 错误态展示，未 Accept 建议为空，UU 不变。
    click(cx, handle, "conflict-hunk-0-ai");
    wait_view(&panel, cx, "http error surfaced", |view| {
        view.ai().error().is_some()
    });
    assert!(element_label(cx, handle, "conflict-ai-error").contains("503"));
    assert!(cx.read(|cx| {
        panel
            .read(cx)
            .conflict_view()
            .unwrap()
            .ai()
            .suggestions()
            .is_empty()
    }));
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert!(repo.read_file("shared.txt").contains("<<<<<<<"));

    // 3b) provider 返回 schema 校验失败 → Fallback（仅展示冲突）。
    fake.set_behavior(FakeMode::SchemaError, Duration::ZERO);
    click(cx, handle, "conflict-hunk-0-ai");
    wait_view(&panel, cx, "schema fallback surfaced", |view| {
        view.ai().fallback().is_some()
    });
    let fb_label = element_label(cx, handle, "conflict-ai-fallback");
    assert!(fb_label.contains("仅展示冲突"), "{fb_label}");
    assert!(fb_label.contains("模拟 schema 校验失败"), "{fb_label}");
    assert!(cx.read(|cx| {
        let view = panel.read(cx).conflict_view().unwrap();
        view.ai().suggestions().is_empty()
            && view.ai().error().is_none()
            && view.hunk_choices().iter().all(|c| c.is_none())
    }));
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert!(repo.read_file("shared.txt").contains("<<<<<<<"));

    // 3c) 结构有效但 manual 缺 resolved_text（suggestions_from_response 校验失败）→ 同样 Fallback。
    fake.set_behavior(FakeMode::InvalidManualSuggestion, Duration::ZERO);
    click(cx, handle, "conflict-hunk-0-ai");
    wait_view(&panel, cx, "invalid manual fallback", |view| {
        view.ai().fallback().is_some() && fake.call_count() >= 3 && !view.ai().is_loading()
    });
    assert!(cx.read(|cx| {
        panel
            .read(cx)
            .conflict_view()
            .unwrap()
            .ai()
            .suggestions()
            .is_empty()
    }));
    assert!(repo.read_file("shared.txt").contains("<<<<<<<"));
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
}

// ---------------------------------------------------------------------------
// 4. 真实 HTTP 客户端路径（create_provider → OpenAiCompatibleProvider）：
//    keychain key 只进请求头、temperature=0、schema 失败 HTTP 200 回退、HTTP 401 错误
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn real_http_provider_keychain_header_and_schema_fallback_over_http(cx: &mut TestAppContext) {
    init_app(cx);
    let (repo, _) = setup_merge_conflict("ai-http");
    let server = LocalHttpServer::start(
        200,
        "{\"resolutions\":[{\"hunk_id\":0,\"resolution\":\"theirs\",\"reason\":\"HTTP 模型理由：采用传入侧\",\"confidence\":0.95}]}",
    );
    let state_dir = temp_dir("http");
    let mem_creds = Arc::new(MemoryCredentialStore::new());
    let creds_trait: Arc<dyn CredentialStore> = mem_creds.clone();
    ai_resolver::save_api_key(
        creds_trait.as_ref(),
        "http-test-ref",
        "sk-http-keychain-secret-42",
    )
    .expect("save key in memory keychain");

    install_ai_test_overrides(
        cx,
        &state_dir,
        Some(repo.path()),
        AiTestOverrides {
            credentials: Some(creds_trait),
            provider: None, // 不注入 fake AiProvider，走真实 create_provider HTTP 路径
            consent_path: Some(state_dir.join("ai-consent.json")),
            consent_in_memory: false,
        },
    );
    cx.update(|cx| {
        set_ai_provider_kind("openai-compatible", cx);
        // 设置完整 endpoint base（local server base_url 已是 http://127.0.0.1:port/v1）
        cx.global_mut::<SettingsGlobal>()
            .store
            .set_user(keys::AI_BASE_URL, json!(server.base_url))
            .unwrap();
        cx.global_mut::<SettingsGlobal>()
            .store
            .set_user(keys::AI_KEY_REF, json!("http-test-ref"))
            .unwrap();
        cx.global_mut::<SettingsGlobal>()
            .store
            .set_user(keys::AI_MODEL, json!("mock-llm-model"))
            .unwrap();
    });

    let (panel, handle, cx) = open_panel(cx, &repo);
    wait_view(&panel, cx, "real http provider available", |view| {
        view.hunk_count() == 2 && view.ai_buttons_visible()
    });

    // 首次触发 → 同意框（provider label 为 OpenAI-compatible）→ 同意后发真实 HTTP。
    click(cx, handle, "conflict-hunk-0-ai");
    assert_eq!(server.request_count(), 0, "未同意不发 HTTP");
    let consent_summary = element_label(cx, handle, "conflict-ai-consent-lines");
    assert!(
        consent_summary.contains("OpenAI-compatible"),
        "{consent_summary}"
    );
    click(cx, handle, "conflict-ai-consent-accept");
    wait_view(&panel, cx, "http suggestion received", |view| {
        !view.ai().is_loading() && view.ai().suggestion_for(0).is_some()
    });

    assert_eq!(server.request_count(), 1, "真实 HTTP 请求已到达本地 server");
    let (method, headers, body) = server.last_request().expect("recorded request");
    assert!(method.starts_with("POST "), "{method}");
    assert!(
        method.contains("/chat/completions"),
        "endpoint 路径正确：{method}"
    );
    assert_eq!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer sk-http-keychain-secret-42"),
        "API key 从 CredentialStore 读取后放入 Authorization 请求头"
    );
    assert!(
        !body.contains("sk-http-keychain-secret-42"),
        "API key 绝不进入请求 body"
    );
    let body_json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body_json["model"], json!("mock-llm-model"));
    assert_eq!(
        body_json["temperature"].as_f64(),
        Some(0.0),
        "HTTP 请求 temperature 固定 0"
    );

    assert_visible(cx, handle, "conflict-ai-suggestion-0");
    let label = element_label(cx, handle, "conflict-ai-suggestion-0");
    assert!(label.contains("95%"), "{label}");
    assert!(label.contains("HTTP 模型理由"), "{label}");
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");

    // schema 失败的 HTTP 200（模型输出非 JSON）→ 真实 parse_and_validate 失败 → Fallback 仅展示冲突。
    server.set_response(200, "抱歉，我无法输出 JSON");
    click(cx, handle, "conflict-hunk-0-ai");
    wait_view(&panel, cx, "http 200 non-json fallback", |view| {
        !view.ai().is_loading() && view.ai().fallback().is_some()
    });
    assert_visible(cx, handle, "conflict-ai-fallback");
    assert!(cx.read(|cx| {
        panel
            .read(cx)
            .conflict_view()
            .unwrap()
            .ai()
            .suggestions()
            .is_empty()
    }));
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert!(repo.read_file("shared.txt").contains("<<<<<<<"));

    // HTTP 401 → 错误态展示。
    server.set_response(401, "{\"error\":\"invalid api key\"}");
    click(cx, handle, "conflict-hunk-0-ai");
    wait_view(&panel, cx, "http 401 error", |view| {
        !view.ai().is_loading() && view.ai().error().is_some()
    });
    assert!(element_label(cx, handle, "conflict-ai-error").contains("401"));
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
}

// ---------------------------------------------------------------------------
// 5. 平凡冲突队列 UI：列表展示、暂停/恢复、应用（仅选择不自动落盘）、跳过
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn trivial_conflict_queue_review_pause_skip_accept_without_auto_apply(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = setup_trivial_and_logic_conflict("trivial-queue");
    let state_dir = temp_dir("trivial");

    // provider 未配置也能用本地平凡冲突启发式队列；AI 按钮隐藏。
    install_ai_test_overrides(
        cx,
        &state_dir,
        Some(repo.path()),
        AiTestOverrides {
            consent_in_memory: true,
            ..AiTestOverrides::default()
        },
    );
    let (panel, handle, cx) = open_panel(cx, &repo);
    wait_view(&panel, cx, "trivial conflict file loaded", |view| {
        view.selected_path() == Some("src/demo.rs") && view.hunk_count() == 3
    });
    assert_not_in_tree(cx, handle, "conflict-ai-resolve-all");
    assert_visible(cx, handle, "conflict-trivial-open");
    let trivial_btn_label = element_label(cx, handle, "conflict-trivial-open");
    assert!(
        trivial_btn_label.contains("2"),
        "trivial button label={trivial_btn_label:?}"
    );

    click(cx, handle, "conflict-trivial-open");
    assert_visible(cx, handle, "conflict-trivial-panel");
    assert_visible(cx, handle, "conflict-trivial-current");
    assert_visible(cx, handle, "conflict-trivial-item-0");
    assert_visible(cx, handle, "conflict-trivial-item-1");
    assert!(element_label(cx, handle, "conflict-trivial-item-0").contains("whitespace-only"));
    assert!(element_label(cx, handle, "conflict-trivial-item-1").contains("import-order"));
    assert!(cx.read(|cx| {
        panel
            .read(cx)
            .conflict_view()
            .unwrap()
            .ai()
            .trivial_queue()
            .is_some_and(|q| q.state() == QueueState::Running && q.remaining() == 2)
    }));

    // 暂停：accept/skip 不允许（队列状态机拒绝），状态保持 Paused。
    click(cx, handle, "conflict-trivial-pause");
    assert_visible(cx, handle, "conflict-trivial-resume");
    assert!(cx.read(|cx| {
        panel
            .read(cx)
            .conflict_view()
            .unwrap()
            .ai()
            .trivial_queue()
            .is_some_and(|q| q.state() == QueueState::Paused)
    }));
    let accepted_while_paused = cx.update_window_entity(&panel, |panel, _window, cx| {
        panel
            .conflict_view_mut()
            .unwrap()
            .trivial_accept_current(cx)
    });
    assert!(!accepted_while_paused, "暂停时不能应用队列项");
    assert_eq!(
        cx.read(|cx| panel
            .read(cx)
            .conflict_view()
            .unwrap()
            .ai()
            .trivial_queue()
            .unwrap()
            .cursor()),
        0,
        "暂停时游标不变"
    );

    // 继续 → 应用第 1 项（whitespace-only → Ours）：只填 HunkChoice，不写文件不 add！
    click(cx, handle, "conflict-trivial-resume");
    click(cx, handle, "conflict-trivial-accept");
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().unwrap();
        let q = view.ai().trivial_queue().unwrap();
        assert_eq!(q.cursor(), 1);
        assert_eq!(q.state(), QueueState::Running);
        assert_eq!(view.hunk_choices()[1], Some(HunkChoice::Ours));
        assert_eq!(view.hunk_choices()[0], None, "其它 hunk 不受影响");
        assert_eq!(view.hunk_choices()[2], None);
    });
    assert_eq!(repo.status_for("src/demo.rs"), "UU src/demo.rs\n");
    assert!(repo.read_file("src/demo.rs").contains("<<<<<<<"));

    // 跳过第 2 项（import-order）：游标到末尾 Completed，choice[2] 保持 None。
    click(cx, handle, "conflict-trivial-skip");
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().unwrap();
        let q = view.ai().trivial_queue().unwrap();
        assert_eq!(q.state(), QueueState::Completed);
        assert_eq!(q.remaining(), 0);
        assert_eq!(view.hunk_choices()[2], None, "跳过后该 hunk 保持未选择原状");
        assert_eq!(view.ai().non_trivial_hunks(view.conflict_hunks()), vec![0]);
    });
    assert_eq!(repo.status_for("src/demo.rs"), "UU src/demo.rs\n");
    assert!(repo.read_file("src/demo.rs").contains("<<<<<<<"));

    // 再跑一遍：跳过第 1 项、应用 import-order 第 2 项 → 建议为排序后的 Manual 文本，仍不写盘。
    cx.update_window_entity(&panel, |panel, _window, cx| {
        let view = panel.conflict_view_mut().unwrap();
        view.start_trivial_queue(cx);
        view.trivial_skip_current(cx);
        assert!(view.trivial_accept_current(cx));
    });
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().unwrap();
        match &view.hunk_choices()[2] {
            Some(HunkChoice::Manual(text)) => {
                assert_eq!(
                    text, "use crate::alpha;\nuse crate::beta;\nuse crate::gamma;\n",
                    "import 排序启发式给出字典序合并"
                );
            }
            other => panic!("expected Manual import merge, got {other:?}"),
        }
    });
    assert_eq!(repo.status_for("src/demo.rs"), "UU src/demo.rs\n");
    assert!(repo.read_file("src/demo.rs").contains("<<<<<<<"));
    let _ = std::fs::remove_dir_all(&state_dir);
}

// ---------------------------------------------------------------------------
// 6. Preferences → AI 页：provider / keychain / 脱敏规则 / 每仓库同意管理 GPUI 往返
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
            Settings::new("bosk-ai-prefs-test")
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

fn store_value(cx: &VisualTestContext, key: &str) -> serde_json::Value {
    cx.read(|cx| {
        cx.global::<SettingsGlobal>()
            .store
            .resolve_value(key)
            .unwrap_or(serde_json::Value::Null)
    })
}

#[gpui_kit::test]
fn preferences_ai_provider_keychain_redaction_and_consent_management(cx: &mut TestAppContext) {
    init_app(cx);
    assert_eq!(
        preferences_pages().len(),
        10,
        "Preferences 含新增 AI 页共 10 页"
    );
    assert_eq!(AI_PREFERENCES_PAGE_INDEX, 9);

    let repo_a = TestRepo::init("prefs-repo-a");
    let state_dir = temp_dir("prefs-ai");
    let consent_path = state_dir.join("ai-consent.json");
    let mem_creds = Arc::new(MemoryCredentialStore::new());
    let creds_trait: Arc<dyn CredentialStore> = mem_creds.clone();

    install_ai_test_overrides(
        cx,
        &state_dir,
        Some(repo_a.path()),
        AiTestOverrides {
            credentials: Some(creds_trait.clone()),
            provider: None,
            consent_path: Some(consent_path.clone()),
            consent_in_memory: false,
        },
    );

    let mut handle = None;
    let (host, cx) = cx.add_window_view(|window, cx| {
        handle = Some(window.window_handle());
        AiPreferencesHost::new(window, cx, AI_PREFERENCES_PAGE_INDEX)
    });
    let handle = handle.unwrap();

    // 6a) provider 类型切换自动填默认 base_url；文本输入真实写 settings.json。
    reveal_item(&host, cx, "ai-provider-kind-item");
    click(cx, handle, "ai-kind-deepseek");
    assert_eq!(store_value(cx, "ai.provider_kind"), json!("deepseek"));
    assert_eq!(
        store_value(cx, "ai.base_url"),
        json!("https://api.deepseek.com/v1")
    );
    assert_eq!(store_value(cx, "ai.key_ref"), json!("bosk-ai-deepseek"));
    assert_eq!(
        element_label(cx, handle, "ai-base-url-input"),
        "https://api.deepseek.com/v1"
    );

    click(cx, handle, "ai-kind-ollama");
    assert_eq!(store_value(cx, "ai.provider_kind"), json!("ollama"));
    assert_eq!(
        store_value(cx, "ai.base_url"),
        json!("http://localhost:11434/v1")
    );
    click(cx, handle, "ai-kind-anthropic");
    assert_eq!(store_value(cx, "ai.provider_kind"), json!("anthropic"));
    click(cx, handle, "ai-kind-openai-compatible");
    assert_eq!(
        store_value(cx, "ai.provider_kind"),
        json!("openai-compatible")
    );

    // 自定义 OpenAI-compatible base_url 用真实键盘输入写入。
    reveal_item(&host, cx, "ai-base-url-item");
    let base_input = ai_text_input_entity("ai-base-url-input").expect("base url input entity");
    type_into_entity(cx, handle, &base_input, "https://llm.internal.example/v1");
    assert_eq!(
        store_value(cx, "ai.base_url"),
        json!("https://llm.internal.example/v1")
    );
    // 切回 deepseek（自定义 base_url 保留；改 model）。
    click(cx, handle, "ai-kind-deepseek");
    reveal_item(&host, cx, "ai-model-item");
    let model_input = ai_text_input_entity("ai-model-input").expect("model input entity");
    type_into_entity(cx, handle, &model_input, "deepseek-chat");
    assert_eq!(store_value(cx, "ai.model"), json!("deepseek-chat"));
    assert_eq!(
        cx.update(|_, cx| cx.global::<SettingsGlobal>().store.resolve().ai.base_url),
        "https://llm.internal.example/v1",
        "base_url 编辑保留在 user 层"
    );

    // 6b) API key 只进 keychain（MemoryCredentialStore），UI 不显示明文、settings.json 无明文、输入框清空。
    reveal_item(&host, cx, "ai-api-key-item");
    assert!(element_label(cx, handle, "ai-key-status").contains("未配置"));
    let secret = "sk-live-key-only-in-keychain-778899";
    let key_input = ai_api_key_input_entity().expect("api key password input");
    type_into_entity(cx, handle, &key_input, secret);
    assert_eq!(cx.read(|cx| key_input.read(cx).value().to_string()), secret);
    assert!(cx.read(|cx| {
        cx.global::<SettingsGlobal>()
            .store
            .user_layer()
            .iter()
            .all(|(k, v)| !v.to_string().contains(secret) && !k.contains("password"))
    }));
    click(cx, handle, "ai-key-save");

    // 前面 openai-compatible 时已生成 bosk-ai-openai-compatible 并保留 → 从 store 读真实 key_ref。
    let effective_ref = store_value(cx, "ai.key_ref").as_str().unwrap().to_string();
    assert_eq!(
        mem_creds
            .load(AI_KEYCHAIN_SERVICE, &effective_ref)
            .unwrap()
            .as_deref(),
        Some(secret),
        "API key 必须写入 CredentialStore（keychain）"
    );
    assert_eq!(
        cx.read(|cx| key_input.read(cx).value().to_string()),
        "",
        "保存后输入框立即清空"
    );
    assert!(element_label(cx, handle, "ai-key-status").contains("已配置"));
    assert!(!element_label(cx, handle, "ai-key-status").contains(secret));
    assert!(!element_label(cx, handle, "ai-key-input-wrap").contains(secret));
    let settings_json_text =
        std::fs::read_to_string(SettingsStore::new(&state_dir, None).user_file()).unwrap();
    assert!(
        !settings_json_text.contains(secret),
        "settings.json 绝不含 API key 明文：{settings_json_text}"
    );

    // 验证 ai-resolver 的 availability() 确实从同一 CredentialStore 读取并判定可用。
    let ai_cfg_now = cx.update(|_, cx| cx.global::<SettingsGlobal>().store.resolve().ai);
    let pc = ui_workbench::provider_config_from_ai_settings(&ai_cfg_now).unwrap();
    // base_url 是自定义 https://llm.internal.example/v1，不影响 check_ready 的 key 检查。
    assert!(evaluate_provider_status(Some(&pc), &creds_trait, None).configured);

    click(cx, handle, "ai-key-delete");
    assert_eq!(
        mem_creds.load(AI_KEYCHAIN_SERVICE, &effective_ref).unwrap(),
        None
    );
    assert!(element_label(cx, handle, "ai-key-status").contains("未配置"));
    assert!(!evaluate_provider_status(Some(&pc), &creds_trait, None).configured);

    // 6c) 脱敏规则开关与自定义 patterns 真实写入 settings 并改变 ContextOptions 的 Redactor。
    reveal_item(&host, cx, "ai-redact-toggles-item");
    click(cx, handle, "ai-toggle-builtin-prefixes");
    click(cx, handle, "ai-toggle-builtin-keys");
    assert_eq!(store_value(cx, "ai.redact_builtin_prefixes"), json!(false));
    assert_eq!(store_value(cx, "ai.redact_builtin_keys"), json!(false));

    reveal_item(&host, cx, "ai-redact-custom-prefixes-item");
    let prefix_input = ai_text_input_entity("ai-redact-custom-prefixes").unwrap();
    type_into_entity(cx, handle, &prefix_input, "corpsk_");
    assert_eq!(
        store_value(cx, "ai.redact_custom_prefixes"),
        json!("corpsk_")
    );

    reveal_item(&host, cx, "ai-redact-custom-keys-item");
    let keys_input = ai_text_input_entity("ai-redact-custom-keys").unwrap();
    type_into_entity(cx, handle, &keys_input, "internal_pin");
    assert_eq!(
        store_value(cx, "ai.redact_custom_keys"),
        json!("internal_pin")
    );

    let ai_after_rules = cx.update(|_, cx| cx.global::<SettingsGlobal>().store.resolve().ai);
    let redactor = build_redactor(&ai_after_rules);
    assert_eq!(
        redactor.redact("sk-abcdefghijkl"),
        "sk-abcdefghijkl",
        "关闭默认前缀开关后默认 sk- 不再脱敏"
    );
    let redacted_custom = redactor.redact("token=corpsk_topsecret123 internal_pin = abc999");
    assert!(
        !redacted_custom.contains("topsecret123"),
        "{redacted_custom}"
    );
    assert!(!redacted_custom.contains("abc999"), "{redacted_custom}");
    assert!(redacted_custom.contains("<redacted>"), "{redacted_custom}");

    // 6d) 每仓库同意管理：查看当前仓库 + 撤销（只撤 conflict_resolution，保留 commit_message）。
    let provider_id = cx.update(|_, cx| {
        let ai_s = cx.global::<SettingsGlobal>().store.resolve().ai;
        let state = ai_runtime_state(cx);
        let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
        guard.provider_status(&ai_s).provider_id
    });
    assert!(!provider_id.is_empty(), "provider_id 非空：{provider_id}");

    let other_repo_dir = temp_dir("other-repo-consent");
    let other_key = other_repo_dir.to_string_lossy().into_owned();
    let current_repo_key = repo_a.repo_key();

    let shared = cx.update(|_, cx| ai_runtime_state(cx));
    {
        let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .consent
            .grant_consent_for(&current_repo_key, &provider_id, PURPOSE_CONFLICT_RESOLUTION)
            .unwrap();
        guard
            .consent
            .grant_consent_for(&current_repo_key, &provider_id, PURPOSE_COMMIT_MESSAGE)
            .unwrap();
        guard
            .consent
            .grant_consent_for(&other_key, &provider_id, PURPOSE_CONFLICT_RESOLUTION)
            .unwrap();
        guard.bump_generation();
    }

    reveal_item(&host, cx, "ai-consent-management-item");
    assert_visible(cx, handle, "ai-consent-entry-0");
    assert_visible(cx, handle, "ai-consent-entry-1");
    let current_label = element_label(cx, handle, "ai-consent-current-repo");
    assert!(current_label.contains("已同意"), "{current_label}");
    assert!(
        current_label.contains(&repo_a.path().display().to_string()),
        "{current_label}"
    );

    click(cx, handle, "ai-consent-revoke-current");
    {
        let on_disk = ConsentStore::open(&consent_path).unwrap();
        assert!(
            !on_disk.has_consent(&current_repo_key, &provider_id, PURPOSE_CONFLICT_RESOLUTION),
            "当前仓库冲突合并同意已撤销并落盘"
        );
        assert!(
            on_disk.has_consent(&current_repo_key, &provider_id, PURPOSE_COMMIT_MESSAGE),
            "commit_message 用途同意保留（用途隔离）"
        );
        assert!(
            on_disk.has_consent(&other_key, &provider_id, PURPOSE_CONFLICT_RESOLUTION),
            "其它仓库同意不受影响"
        );
    }
    reveal_item(&host, cx, "ai-consent-management-item");
    assert!(element_label(cx, handle, "ai-consent-current-repo").contains("未同意"));

    // 按行撤销另一仓库的同意。
    let other_ix = cx.update(|_, cx| {
        let state = ai_runtime_state(cx);
        let guard = state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .consent_entries()
            .iter()
            .position(|entry| entry.repo_key == other_key)
            .expect("other repo consent entry visible")
    });
    click(cx, handle, &format!("ai-consent-revoke-{other_ix}"));
    let on_disk = ConsentStore::open(&consent_path).unwrap();
    assert!(!on_disk.has_consent(&other_key, &provider_id, PURPOSE_CONFLICT_RESOLUTION));
    assert!(on_disk.has_consent(&current_repo_key, &provider_id, PURPOSE_COMMIT_MESSAGE));

    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&other_repo_dir);
}

// ---------------------------------------------------------------------------
// 7. 多标签 Workbench：AI 状态与同意跟随活动标签仓库、切标签不串状态、每仓库同意隔离
// ---------------------------------------------------------------------------

fn active_repo_path(cx: &VisualTestContext) -> Option<PathBuf> {
    cx.read(|cx| {
        cx.global::<SettingsGlobal>()
            .store
            .repo_path()
            .map(Path::to_path_buf)
    })
}

fn wait_active_repo(
    view: &Entity<WorkbenchView>,
    handle: AnyWindowHandle,
    cx: &mut VisualTestContext,
    expected: &Path,
) {
    let start = Instant::now();
    loop {
        cx.run_until_parked();
        cx.update_window(handle, |_view, window, cx| {
            window.render_frame(cx);
            view.update(cx, |view, cx| {
                view.poll_background(cx);
            });
        })
        .expect("poll workbench");
        if active_repo_path(cx).as_deref() == Some(expected) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "等待活动仓库切换为 {} 超时",
            expected.display()
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

#[gpui_kit::test]
fn workbench_multi_tab_ai_and_consent_follow_active_tab_isolated(cx: &mut TestAppContext) {
    init_app(cx);
    let (repo_a, _) = setup_merge_conflict("mt-repo-a");
    let (repo_b, _) = setup_merge_conflict("mt-repo-b");
    let state_dir = temp_dir("multi-tab-ai");
    let layout_dir = temp_dir("multi-tab-layout");
    let consent_path = state_dir.join("ai-consent.json");
    let fake = Arc::new(FakeProvider::new("FakeMultiTab"));
    install_ai_test_overrides(
        cx,
        &state_dir,
        None,
        AiTestOverrides {
            provider: Some(fake.clone()),
            consent_path: Some(consent_path.clone()),
            consent_in_memory: false,
            ..AiTestOverrides::default()
        },
    );
    // 复用 ConflictDemoRun 让两个标签的底 dock 都默认展开并选中 ConflictPanel。
    cx.update(|cx| {
        cx.set_global(ui_workbench::ConflictDemoRun { hold_ms: 60_000 });
    });

    let repos = vec![repo_a.path().to_path_buf(), repo_b.path().to_path_buf()];
    let mut handle_out = None;
    let (view, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        WorkbenchView::new(LayoutStore::new(&layout_dir), repos, None, window, cx)
    });
    let handle = handle_out.unwrap();

    let (area_a, area_b) = cx.read(|cx| {
        (
            view.read(cx).tab_area(0).expect("tab 0 area").clone(),
            view.read(cx).tab_area(1).expect("tab 1 area").clone(),
        )
    });
    cx.update(|window, cx| {
        activate_conflict_panel(Some(&area_a.downgrade()), window, cx);
        activate_conflict_panel(Some(&area_b.downgrade()), window, cx);
    });
    render_frame(cx, handle);

    let panel_a = cx.read(|cx| {
        ConflictPanelRegistry::entity(cx, view.read(cx).tab_area(0).unwrap().entity_id())
            .expect("panel A registered")
    });
    let panel_b = cx.read(|cx| {
        ConflictPanelRegistry::entity(cx, view.read(cx).tab_area(1).unwrap().entity_id())
            .expect("panel B registered")
    });
    poll_panel(&panel_a, cx);
    poll_panel(&panel_b, cx);
    wait_view(&panel_a, cx, "tab A conflict loaded", |view| {
        view.repo_path() == repo_a.path() && view.selected_path() == Some("shared.txt")
    });

    // 初始活动标签为 tab 0（repo A）。
    assert_eq!(active_repo_path(cx).as_deref(), Some(repo_a.path()));

    // 在 tab A 触发 AI 单 hunk → A 的同意框出现在窗口中；同意并返回建议。
    click(cx, handle, "conflict-hunk-0-ai");
    assert_visible(cx, handle, "conflict-ai-consent-dialog");
    click(cx, handle, "conflict-ai-consent-accept");
    wait_view(&panel_a, cx, "tab A AI suggestion returned", |view| {
        !view.ai().is_loading() && view.ai().suggestion_for(0).is_some()
    });
    assert_eq!(fake.call_count(), 1);
    assert_visible(cx, handle, "conflict-ai-suggestion-0");
    assert!(element_label(cx, handle, "conflict-ai-suggestion-0").contains("fake 理由 hunk 0"));

    // 切到 tab B（Ctrl+2）：活动仓库跟随为 B；A 的建议卡不出现在 B 的渲染树；B 自己的 AI 状态为空。
    cx.simulate_keystrokes("ctrl-2");
    wait_active_repo(&view, handle, cx, repo_b.path());
    cx.update(|window, cx| {
        activate_conflict_panel(Some(&area_b.downgrade()), window, cx);
    });
    wait_view(&panel_b, cx, "tab B conflict loaded", |view| {
        view.repo_path() == repo_b.path() && view.selected_path() == Some("shared.txt")
    });
    assert_not_in_tree(cx, handle, "conflict-ai-suggestion-0");
    assert_not_in_tree(cx, handle, "conflict-ai-consent-dialog");
    cx.read(|cx| {
        let view_b = panel_b.read(cx).conflict_view().unwrap();
        assert_eq!(view_b.repo_path(), repo_b.path());
        assert!(
            view_b.ai().suggestions().is_empty(),
            "切标签不带入其它仓库建议"
        );
        assert!(view_b.ai().consent_prompt().is_none());
        // 原标签 A 的面板独立保留其状态。
        assert!(
            panel_a
                .read(cx)
                .conflict_view()
                .unwrap()
                .ai()
                .suggestion_for(0)
                .is_some()
        );
    });

    // 即使 A 已同意同一 provider，B 仓库首次使用仍需自己的同意（每仓库同意隔离）！
    click(cx, handle, "conflict-hunk-0-ai");
    assert_visible(cx, handle, "conflict-ai-consent-dialog");
    let prompt_b = cx.read(|cx| {
        panel_b
            .read(cx)
            .conflict_view()
            .unwrap()
            .ai()
            .consent_prompt()
            .cloned()
            .expect("repo B has its own consent prompt")
    });
    assert_eq!(prompt_b.repo_key, repo_b.repo_key());
    assert_eq!(fake.call_count(), 1, "B 未同意前未发请求");
    click(cx, handle, "conflict-ai-consent-cancel");
    assert_eq!(fake.call_count(), 1);

    // 切回 tab A（Ctrl+1）：A 的建议仍在且窗口重新显示 A 的 AI 卡片。
    cx.simulate_keystrokes("ctrl-1");
    wait_active_repo(&view, handle, cx, repo_a.path());
    cx.update(|window, cx| {
        activate_conflict_panel(Some(&area_a.downgrade()), window, cx);
    });
    assert_visible(cx, handle, "conflict-ai-suggestion-0");
    assert!(cx.read(|cx| {
        panel_a
            .read(cx)
            .conflict_view()
            .unwrap()
            .ai()
            .suggestion_for(0)
            .is_some()
    }));
    assert_eq!(fake.call_count(), 1);

    let _ = std::fs::remove_dir_all(&state_dir);
    let _ = std::fs::remove_dir_all(&layout_dir);
}

// ---------------------------------------------------------------------------
// 8. 同面板切文件竞态：迟到 AI 响应绝不写入新选中文件的选择或建议
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn late_ai_response_after_file_switch_is_discarded_safely(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::init("ai-late-response");
    for name in ["alpha.txt", "beta.txt"] {
        repo.write_file(name, BASE);
    }
    repo.commit_all("base");
    repo.git_ok(&["switch", "-q", "-c", "feature"]);
    for name in ["alpha.txt", "beta.txt"] {
        repo.write_file(name, FEATURE);
    }
    repo.commit_all("feature");
    repo.git_ok(&["switch", "-q", "main"]);
    for name in ["alpha.txt", "beta.txt"] {
        repo.write_file(name, MAIN);
    }
    repo.commit_all("main");
    repo.git_fail(&["merge", "feature"]);
    assert_eq!(list_conflicts(repo.path()).unwrap().len(), 2);

    let state_dir = temp_dir("late-ai");
    let fake = Arc::new(FakeProvider::new("FakeSlow"));
    fake.set_behavior(FakeMode::Normal, Duration::from_millis(200));
    install_ai_test_overrides(
        cx,
        &state_dir,
        Some(repo.path()),
        AiTestOverrides {
            provider: Some(fake.clone()),
            consent_in_memory: true,
            ..AiTestOverrides::default()
        },
    );
    cx.update(|cx| {
        grant_conflict_ai_consent(&repo.repo_key(), &override_provider_id("FakeSlow"), cx).unwrap();
    });

    let (panel, handle, cx) = open_panel(cx, &repo);
    wait_view(&panel, cx, "first conflict file loaded", |view| {
        view.selected_path() == Some("alpha.txt") && view.ai_buttons_visible()
    });

    click(cx, handle, "conflict-hunk-0-ai");
    assert!(cx.read(|cx| panel.read(cx).conflict_view().unwrap().ai().is_loading()));
    // 请求仍在后台时立刻切到 beta.txt。
    cx.update_window_entity(&panel, |panel, window, cx| {
        let view = panel.conflict_view_mut().unwrap();
        view.select_file(Some(1), window, cx);
    });
    assert_eq!(
        cx.read(|cx| panel
            .read(cx)
            .conflict_view()
            .unwrap()
            .selected_path()
            .map(str::to_string))
            .as_deref(),
        Some("beta.txt")
    );

    // 等待慢请求完成并被轮询回收。
    let start = Instant::now();
    loop {
        poll_panel(&panel, cx);
        cx.run_until_parked();
        let loading = cx.read(|cx| panel.read(cx).conflict_view().unwrap().ai().is_loading());
        if !loading {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "等待迟到 AI 请求结束超时"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    assert_eq!(fake.call_count(), 1, "仅发出过一次针对 alpha.txt 的请求");
    assert_eq!(fake.requests()[0].hunk_ids, vec![0]);
    cx.read(|cx| {
        let view = panel.read(cx).conflict_view().unwrap();
        assert_eq!(view.selected_path(), Some("beta.txt"));
        assert!(
            view.ai().suggestions().is_empty(),
            "alpha 的迟到建议不得挂到 beta"
        );
        assert!(view.ai().error().is_none(), "旧请求的迟到结果被静默丢弃");
        assert!(view.hunk_choices().iter().all(|c| c.is_none()));
    });
    assert_eq!(repo.status_for("alpha.txt"), "UU alpha.txt\n");
    assert_eq!(repo.status_for("beta.txt"), "UU beta.txt\n");
    assert!(repo.read_file("alpha.txt").contains("<<<<<<<"));
    assert!(repo.read_file("beta.txt").contains("<<<<<<<"));
    let _ = std::fs::remove_dir_all(&state_dir);
}
