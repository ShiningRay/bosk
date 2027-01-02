mod common;

use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use ai_resolver::{
    AI_KEYCHAIN_SERVICE, AiError, AiProvider, AiResolver, AnthropicProvider, Availability,
    ConsentStore, ContextOptions, CredentialStore, MemoryCredentialStore, OpenAiCompatibleProvider,
    ProviderConfig, ProviderKind, ResolutionRequest, SecretString, build_request, delete_api_key,
    save_api_key,
};
use common::{MockResponse, MockServer, anthropic_envelope, openai_envelope};
use conflict::{ConflictHunk, HunkChoice, ThreeWayFile, analyze_three_way};

const OPENAI_SECRET: &str = "sk-live-secret-abcdef123456";
const ANTHROPIC_SECRET: &str = "sk-ant-secret-123456789";

fn analyze_conflict(
    path: &str,
    base: &str,
    ours: &str,
    theirs: &str,
) -> (ThreeWayFile, Vec<ConflictHunk>) {
    let file = ThreeWayFile::new(
        path,
        Some(base.to_string()),
        Some(ours.to_string()),
        Some(theirs.to_string()),
    );
    let analysis = analyze_three_way(&file);
    (file, analysis.hunks)
}

fn one_hunk_conflict() -> (ThreeWayFile, Vec<ConflictHunk>) {
    analyze_conflict("src/app.rs", "line\n", "ours line\n", "theirs line\n")
}

fn valid_content() -> &'static str {
    r#"{"resolutions":[{"hunk_id":0,"resolution":"ours","reason":"保留当前","confidence":0.85}]}"#
}

fn request_for(file: &ThreeWayFile, hunks: &[ConflictHunk]) -> ResolutionRequest {
    build_request(file, hunks, &ContextOptions::default())
        .unwrap()
        .resolution_request()
}

fn openai_provider(
    base_url: String,
    secret: &str,
) -> (OpenAiCompatibleProvider, Arc<MemoryCredentialStore>) {
    let config = ProviderConfig::new(ProviderKind::OpenAiCompatible, "test-model")
        .with_base_url(base_url)
        .with_api_key_ref("openai-ref");
    let store = Arc::new(MemoryCredentialStore::with_secret(
        AI_KEYCHAIN_SERVICE,
        "openai-ref",
        secret,
    ));
    let provider = OpenAiCompatibleProvider::new(config, store.clone());
    (provider, store)
}

#[test]
fn openai_compatible_request_shape_and_auth_header() {
    let (file, hunks) = one_hunk_conflict();
    let request = request_for(&file, &hunks);
    let asked_path = Arc::new(std::sync::Mutex::new(String::new()));
    let asked_path_clone = asked_path.clone();
    let envelope = openai_envelope("test-model", valid_content());
    let server = MockServer::start(move |req, _ix| {
        *asked_path_clone.lock().unwrap() = req.path().to_string();
        MockResponse::json(200, envelope.clone())
    });
    let (provider, store) = openai_provider(format!("{}/v1", server.base_url()), OPENAI_SECRET);
    assert_eq!(provider.provider_label(), "OpenAI-compatible");
    assert_eq!(provider.config().model, "test-model");

    let response = provider.resolve(&request).unwrap();
    assert_eq!(response.model.as_deref(), Some("test-model"));
    assert_eq!(response.resolutions.len(), 1);
    assert_eq!(response.resolutions[0].hunk_id, 0);

    assert_eq!(*asked_path.lock().unwrap(), "/v1/chat/completions");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let recorded = &requests[0];
    assert_eq!(recorded.method, "POST");
    assert_eq!(recorded.path(), "/v1/chat/completions");
    assert_eq!(
        recorded.header("authorization"),
        Some(format!("Bearer {OPENAI_SECRET}").as_str())
    );
    let body = recorded.body_json();
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["temperature"].as_f64(), Some(0.0));
    assert_eq!(body["stream"], false);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "system");
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("\"resolutions\"")
    );
    assert_eq!(messages[1]["role"], "user");
    let user_prompt = messages[1]["content"].as_str().unwrap();
    assert!(user_prompt.contains("src/app.rs"));
    assert!(user_prompt.contains("ours line"));
    assert!(user_prompt.contains("theirs line"));
    assert!(!recorded.body_text().contains(OPENAI_SECRET));
    // 经 AiResolver 路径同样工作并映射建议。
    let config = provider.config().clone();
    let mut consent = ConsentStore::in_memory();
    consent
        .grant_consent("repo", &config.provider_id())
        .unwrap();
    let resolver = AiResolver::new()
        .with_config(config)
        .with_credentials(store)
        .with_consent(consent);
    let outcome = resolver.resolve_conflicts("repo", &file, &hunks).unwrap();
    assert_eq!(server.request_count(), 2);
    assert_eq!(outcome.suggestions().len(), 1);
    assert_eq!(outcome.suggestions()[0].choice, HunkChoice::Ours);
    assert_eq!(
        outcome.summary(),
        format!("将发送约 {} 行到 OpenAI-compatible", outcome.sent_lines())
    );
}

#[test]
fn ollama_local_needs_no_key_and_default_endpoints_are_correct() {
    // 默认 base URL / endpoint 计算。
    let ollama = ProviderConfig::new(ProviderKind::Ollama, "llama3.2");
    assert_eq!(ollama.base_url, "http://localhost:11434/v1");
    assert_eq!(
        ollama.endpoint_url(),
        "http://localhost:11434/v1/chat/completions"
    );
    let openai = ProviderConfig::new(ProviderKind::OpenAi, "gpt-test");
    assert_eq!(openai.base_url, "https://api.openai.com/v1");
    assert_eq!(
        openai.endpoint_url(),
        "https://api.openai.com/v1/chat/completions"
    );
    let deepseek = ProviderConfig::new(ProviderKind::DeepSeek, "deepseek-chat");
    assert_eq!(deepseek.base_url, "https://api.deepseek.com/v1");
    assert_eq!(
        deepseek.endpoint_url(),
        "https://api.deepseek.com/v1/chat/completions"
    );
    let anthropic = ProviderConfig::new(ProviderKind::Anthropic, "claude-test");
    assert_eq!(anthropic.base_url, "https://api.anthropic.com/v1");
    assert_eq!(
        anthropic.endpoint_url(),
        "https://api.anthropic.com/v1/messages"
    );
    // 已带端点后缀时不重复拼接。
    let explicit_endpoint = ProviderConfig::new(ProviderKind::OpenAiCompatible, "m")
        .with_base_url("http://127.0.0.1:9/v1/chat/completions/");
    assert_eq!(
        explicit_endpoint.endpoint_url(),
        "http://127.0.0.1:9/v1/chat/completions"
    );
    // OpenAiCompatible 默认 base_url 为空 → validate 明确报 Config。
    let compatible = ProviderConfig::new(ProviderKind::OpenAiCompatible, "m");
    assert!(matches!(compatible.validate(), Err(AiError::Config(_))));
    assert!(matches!(
        ProviderConfig::new(ProviderKind::OpenAi, " ").validate(),
        Err(AiError::Config(_))
    ));
    // 自定义端点进入 provider_id，切换端点需重新同意。
    assert_eq!(
        openai.provider_id(),
        "openai",
        "default base url yields stable id"
    );
    let custom = openai.clone().with_base_url("http://127.0.0.1:1234/v1");
    assert!(custom.provider_id().starts_with("openai@"));
    assert_ne!(custom.provider_id(), openai.provider_id());

    // Ollama 本地：无 key、无 Authorization 头，正常工作。
    let envelope = openai_envelope("llama3.2", valid_content());
    let server = MockServer::start_json(envelope);
    let config = ollama
        .clone()
        .with_base_url(format!("{}/v1", server.base_url()));
    assert!(config.api_key_ref.is_none());
    let store = Arc::new(MemoryCredentialStore::new());
    let mut consent = ConsentStore::in_memory();
    consent
        .grant_consent("repo-local", &config.provider_id())
        .unwrap();
    let resolver = AiResolver::new()
        .with_config(config)
        .with_credentials(store)
        .with_consent(consent);
    assert_eq!(
        resolver.availability(),
        Availability::Available {
            provider: "Ollama (本地)".to_string()
        }
    );
    let (file, hunks) = one_hunk_conflict();
    let outcome = resolver
        .resolve_conflicts("repo-local", &file, &hunks)
        .unwrap();
    assert_eq!(server.request_count(), 1);
    let recorded = &server.requests()[0];
    assert_eq!(recorded.path(), "/v1/chat/completions");
    assert_eq!(recorded.header("authorization"), None);
    let body = recorded.body_json();
    assert_eq!(body["model"], "llama3.2");
    assert_eq!(body["temperature"].as_f64(), Some(0.0));
    assert_eq!(outcome.suggestions()[0].choice, HunkChoice::Ours);
    assert!(outcome.summary().ends_with("到 Ollama (本地)"));
}

#[test]
fn anthropic_messages_adapter_request_shape_and_success() {
    let envelope = anthropic_envelope("claude-test", valid_content());
    let asked_path = Arc::new(std::sync::Mutex::new(String::new()));
    let asked_path_clone = asked_path.clone();
    let server = MockServer::start(move |req, _ix| {
        *asked_path_clone.lock().unwrap() = req.path().to_string();
        MockResponse::json(200, envelope.clone())
    });
    let config = ProviderConfig::new(ProviderKind::Anthropic, "claude-test")
        .with_base_url(format!("{}/v1", server.base_url()))
        .with_api_key_ref("anthropic-ref");
    let store = Arc::new(MemoryCredentialStore::with_secret(
        AI_KEYCHAIN_SERVICE,
        "anthropic-ref",
        ANTHROPIC_SECRET,
    ));
    let provider = AnthropicProvider::new(config.clone(), store.clone());
    let (file, hunks) = one_hunk_conflict();
    let request = request_for(&file, &hunks);

    let response = provider.resolve(&request).unwrap();
    assert_eq!(response.model.as_deref(), Some("claude-test"));
    assert_eq!(response.resolutions[0].hunk_id, 0);
    assert_eq!(*asked_path.lock().unwrap(), "/v1/messages");
    let recorded = &server.requests()[0];
    assert_eq!(recorded.method, "POST");
    assert_eq!(recorded.path(), "/v1/messages");
    assert_eq!(recorded.header("x-api-key"), Some(ANTHROPIC_SECRET));
    assert_eq!(recorded.header("anthropic-version"), Some("2023-06-01"));
    let body = recorded.body_json();
    assert_eq!(body["model"], "claude-test");
    assert_eq!(body["temperature"].as_f64(), Some(0.0));
    assert!(body["max_tokens"].as_u64().unwrap() > 0);
    assert!(body["system"].as_str().unwrap().contains("resolutions"));
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("src/app.rs")
    );
    assert!(!recorded.body_text().contains(ANTHROPIC_SECRET));

    // 经 AiResolver + Anthropic provider 路径映射建议。
    let mut consent = ConsentStore::in_memory();
    consent
        .grant_consent("repo-ant", &config.provider_id())
        .unwrap();
    let resolver = AiResolver::new()
        .with_config(config.clone())
        .with_credentials(store)
        .with_consent(consent);
    let outcome = resolver
        .resolve_conflicts("repo-ant", &file, &hunks)
        .unwrap();
    assert_eq!(outcome.suggestions().len(), 1);
    assert_eq!(outcome.suggestions()[0].choice, HunkChoice::Ours);
    assert!(outcome.summary().ends_with("到 Anthropic"));
    assert_eq!(server.request_count(), 2);

    // Anthropic 缺少 key：不发送请求，返回 NotConfigured。
    let missing_server = MockServer::start_json(anthropic_envelope("claude-test", valid_content()));
    let missing_config = ProviderConfig::new(ProviderKind::Anthropic, "claude-test")
        .with_base_url(format!("{}/v1", missing_server.base_url()))
        .with_api_key_ref("missing-ant-ref");
    let mut missing_consent = ConsentStore::in_memory();
    missing_consent
        .grant_consent("repo-ant", &missing_config.provider_id())
        .unwrap();
    let resolver = AiResolver::new()
        .with_config(missing_config)
        .with_credentials(Arc::new(MemoryCredentialStore::new()))
        .with_consent(missing_consent);
    assert!(matches!(
        resolver.availability(),
        Availability::Unavailable { .. }
    ));
    let err = resolver
        .resolve_conflicts("repo-ant", &file, &hunks)
        .unwrap_err();
    assert!(matches!(err, AiError::NotConfigured(_)), "{err:?}");
    assert_eq!(missing_server.request_count(), 0);
}

#[test]
fn http_and_network_errors_are_classified_and_redacted() {
    let (file, hunks) = one_hunk_conflict();
    let request = request_for(&file, &hunks);

    // 401：错误消息回显 API key 时必须脱敏。
    let echo_body = format!(r#"{{"error":"bad key {OPENAI_SECRET}"}}"#);
    let server = MockServer::start(move |_req, _ix| MockResponse::json(401, echo_body.clone()));
    let (provider, _store) = openai_provider(format!("{}/v1", server.base_url()), OPENAI_SECRET);
    let err = provider.resolve(&request).unwrap_err();
    match &err {
        AiError::Http { status, message } => {
            assert_eq!(*status, 401);
            assert!(
                !message.contains(OPENAI_SECRET),
                "message leaked key: {message}"
            );
            assert!(
                message.contains("<redacted>"),
                "message should be redacted: {message}"
            );
        }
        other => panic!("expected Http 401, got {other:?}"),
    }
    let rendered = format!("{err} {err:?}");
    assert!(
        !rendered.contains(OPENAI_SECRET),
        "error leaked key: {rendered}"
    );

    // 429 + Retry-After。
    let server = MockServer::start(|_req, _ix| {
        MockResponse::json(429, r#"{"error":"rate limited"}"#).with_header("Retry-After", "42")
    });
    let (provider, _store) = openai_provider(format!("{}/v1", server.base_url()), OPENAI_SECRET);
    assert_eq!(
        provider.resolve(&request).unwrap_err(),
        AiError::RateLimited {
            retry_after: Some(42)
        }
    );

    // 429 无 Retry-After。
    let server =
        MockServer::start(move |_req, _ix| MockResponse::json(429, r#"{"error":"rate limited"}"#));
    let (provider, _store) = openai_provider(format!("{}/v1", server.base_url()), OPENAI_SECRET);
    assert_eq!(
        provider.resolve(&request).unwrap_err(),
        AiError::RateLimited { retry_after: None }
    );

    // 500 → Http{500}。
    let server = MockServer::start(|_req, _ix| MockResponse::text(500, "server down"));
    let (provider, _store) = openai_provider(format!("{}/v1", server.base_url()), OPENAI_SECRET);
    let err = provider.resolve(&request).unwrap_err();
    assert_eq!(
        err,
        AiError::Http {
            status: 500,
            message: "server down".to_string(),
        }
    );

    // 200 但响应体不是 JSON → InvalidResponse。
    let server = MockServer::start(|_req, _ix| MockResponse::text(200, "definitely-not-json"));
    let (provider, _store) = openai_provider(format!("{}/v1", server.base_url()), OPENAI_SECRET);
    let err = provider.resolve(&request).unwrap_err();
    assert!(matches!(err, AiError::InvalidResponse(_)), "{err:?}");

    // 200 JSON 但模型 content 不是合法 JSON → InvalidResponse。
    let server = MockServer::start_json(openai_envelope("test-model", "not json"));
    let (provider, _store) = openai_provider(format!("{}/v1", server.base_url()), OPENAI_SECRET);
    let err = provider.resolve(&request).unwrap_err();
    assert!(matches!(err, AiError::InvalidResponse(_)), "{err:?}");

    // 200 JSON 但模型 JSON 不符合 schema → SchemaValidation。
    let server = MockServer::start_json(openai_envelope(
        "test-model",
        r#"{"resolutions":[{"hunk_id":99,"resolution":"ours","reason":"x","confidence":0.5}]}"#,
    ));
    let (provider, _store) = openai_provider(format!("{}/v1", server.base_url()), OPENAI_SECRET);
    let err = provider.resolve(&request).unwrap_err();
    assert!(matches!(err, AiError::SchemaValidation(_)), "{err:?}");

    // 超时 → Timeout。
    let envelope = openai_envelope("test-model", valid_content());
    let server = MockServer::start(move |_req, _ix| {
        MockResponse::json(200, envelope.clone()).with_delay_ms(400)
    });
    let (provider, _store) = openai_provider(format!("{}/v1", server.base_url()), OPENAI_SECRET);
    let provider = provider.with_timeouts(Duration::from_millis(100), Duration::from_millis(150));
    let err = provider.resolve(&request).unwrap_err();
    assert!(matches!(err, AiError::Timeout(_)), "{err:?}");

    // 连接被对端立即关闭 → Network（用真实本地 listener 模拟，不依赖被拒绝端口的平台差异）。
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let handle = thread::spawn(move || {
        while !stop_thread.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => drop(stream),
                Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    let (provider, _store) = openai_provider(format!("http://127.0.0.1:{port}/v1"), OPENAI_SECRET);
    let provider = provider.with_timeouts(Duration::from_millis(500), Duration::from_secs(1));
    let err = provider.resolve(&request).unwrap_err();
    stop.store(true, Ordering::Release);
    handle.join().unwrap();
    assert!(matches!(err, AiError::Network(_)), "{err:?}");
    assert!(!format!("{err} {err:?}").contains(OPENAI_SECRET));
}

#[test]
fn unconfigured_provider_and_missing_key_are_explicitly_unavailable() {
    let (file, hunks) = one_hunk_conflict();
    let empty_store = Arc::new(MemoryCredentialStore::new());
    let resolver = AiResolver::new()
        .with_credentials(empty_store.clone())
        .with_consent(ConsentStore::in_memory());
    match resolver.availability() {
        Availability::Unavailable { reason } => {
            assert!(reason.contains("未配置"), "reason: {reason}");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    assert!(matches!(
        resolver.resolve_conflicts("repo", &file, &hunks),
        Err(AiError::NotConfigured(_))
    ));

    // 配置了 provider 但 keychain 缺少 key（且未配置 api_key_ref）。
    let server = MockServer::start_json(openai_envelope("test-model", valid_content()));
    let config = ProviderConfig::new(ProviderKind::OpenAi, "gpt-test")
        .with_base_url(format!("{}/v1", server.base_url()));
    let mut consent = ConsentStore::in_memory();
    consent
        .grant_consent("repo", &config.provider_id())
        .unwrap();
    let resolver = AiResolver::new()
        .with_config(config.clone())
        .with_credentials(empty_store.clone())
        .with_consent(consent.clone());
    assert!(matches!(
        resolver.availability(),
        Availability::Unavailable { .. }
    ));
    let err = resolver
        .resolve_conflicts("repo", &file, &hunks)
        .unwrap_err();
    assert!(matches!(err, AiError::NotConfigured(_)), "{err:?}");
    assert_eq!(server.request_count(), 0);

    // 有 api_key_ref 但 keychain 中无条目。
    let config_with_ref = config.clone().with_api_key_ref("missing-ref");
    let mut consent = ConsentStore::in_memory();
    consent
        .grant_consent("repo", &config_with_ref.provider_id())
        .unwrap();
    let resolver = AiResolver::new()
        .with_config(config_with_ref)
        .with_credentials(empty_store)
        .with_consent(consent);
    assert!(matches!(
        resolver.availability(),
        Availability::Unavailable { .. }
    ));
    let err = resolver
        .resolve_conflicts("repo", &file, &hunks)
        .unwrap_err();
    assert!(matches!(err, AiError::NotConfigured(_)), "{err:?}");
    assert_eq!(server.request_count(), 0);

    // OpenAiCompatible 未配置 base_url → 明确 Config 错误（非 panic）。
    let bad_config =
        ProviderConfig::new(ProviderKind::OpenAiCompatible, "m").with_api_key_ref("openai-ref");
    let mut consent = ConsentStore::in_memory();
    consent
        .grant_consent("repo", &bad_config.provider_id())
        .unwrap();
    let store = Arc::new(MemoryCredentialStore::with_secret(
        AI_KEYCHAIN_SERVICE,
        "openai-ref",
        OPENAI_SECRET,
    ));
    let resolver = AiResolver::new()
        .with_config(bad_config)
        .with_credentials(store)
        .with_consent(consent);
    assert!(matches!(
        resolver.availability(),
        Availability::Unavailable { .. }
    ));
    assert!(matches!(
        resolver.resolve_conflicts("repo", &file, &hunks),
        Err(AiError::Config(_))
    ));
}

#[test]
fn provider_config_and_secret_wrapper_never_expose_plaintext() {
    let secret = "sk-plaintext-should-never-appear";
    let config = ProviderConfig::new(ProviderKind::OpenAi, "gpt-test").with_api_key_ref("my-ref");
    let debug = format!("{config:?}");
    assert!(debug.contains("my-ref"));
    assert!(!debug.contains(secret));
    assert_eq!(config.api_key_ref.as_deref(), Some("my-ref"));
    // 只有四个配置字段：kind / base_url / model / api_key_ref（无 token 字段）。
    let ProviderConfig {
        kind,
        base_url,
        model,
        api_key_ref,
    } = config.clone();
    assert_eq!(kind, ProviderKind::OpenAi);
    assert_eq!(base_url, "https://api.openai.com/v1");
    assert_eq!(model, "gpt-test");
    assert_eq!(api_key_ref.as_deref(), Some("my-ref"));

    let wrapped = SecretString::new(secret);
    assert_eq!(format!("{wrapped:?}"), "SecretString(<redacted>)");
    assert_eq!(format!("{wrapped}"), "<redacted>");
    assert!(!format!("{wrapped:?} {wrapped}").contains(secret));
    assert_eq!(wrapped.expose(), secret);

    // keychain 辅助读写（内存实现）。
    let store = MemoryCredentialStore::new();
    assert_eq!(store.load(AI_KEYCHAIN_SERVICE, "ref-a").unwrap(), None);
    save_api_key(&store, "ref-a", secret).unwrap();
    assert_eq!(
        store.load(AI_KEYCHAIN_SERVICE, "ref-a").unwrap().as_deref(),
        Some(secret)
    );
    delete_api_key(&store, "ref-a").unwrap();
    delete_api_key(&store, "ref-a").unwrap();
    assert_eq!(store.load(AI_KEYCHAIN_SERVICE, "ref-a").unwrap(), None);
}
