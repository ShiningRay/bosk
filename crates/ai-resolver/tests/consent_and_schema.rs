mod common;

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ai_resolver::{
    AI_KEYCHAIN_SERVICE, AiError, AiProvider, AiResolver, Availability, ConsentStore,
    ContextOptions, MemoryCredentialStore, ModelResolution, ModelResolutionKind,
    PURPOSE_COMMIT_MESSAGE, ProviderConfig, ProviderKind, ResolutionRequest, ResolutionResponse,
    ResolveOutcome, build_request, parse_and_validate,
};
use common::{MockResponse, MockServer, TempDir, anthropic_envelope, openai_envelope};
use conflict::{ConflictHunk, HunkChoice, ThreeWayFile, analyze_three_way};

use crate::common::RecordedRequest;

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

fn two_hunk_conflict() -> (ThreeWayFile, Vec<ConflictHunk>) {
    let (file, hunks) = analyze_conflict(
        "src/two.rs",
        "a\nb\nc\nd\ne\n",
        "A\nb\nc\nd\nE\n",
        "X\nb\nc\nd\nY\n",
    );
    assert_eq!(hunks.len(), 2, "fixture must have two conflict hunks");
    assert_eq!(hunks[0].id, 0);
    assert_eq!(hunks[1].id, 1);
    (file, hunks)
}

fn mock_config(server: &MockServer) -> ProviderConfig {
    ProviderConfig::new(ProviderKind::OpenAiCompatible, "mock-model")
        .with_base_url(format!("{}/v1", server.base_url()))
        .with_api_key_ref("mock-ref")
}

fn mock_credentials(secret: &str) -> Arc<MemoryCredentialStore> {
    Arc::new(MemoryCredentialStore::with_secret(
        AI_KEYCHAIN_SERVICE,
        "mock-ref",
        secret,
    ))
}

#[test]
fn consent_is_required_per_repo_and_provider_before_any_request() {
    let content = r#"{"resolutions":[{"hunk_id":0,"resolution":"ours","reason":"保留当前实现","confidence":0.9}]}"#;
    let envelope = openai_envelope("mock-model", content);
    let server = MockServer::start_json(envelope);
    let config = mock_config(&server);
    let secret = "sk-consent-secret-123456789";
    let credentials = mock_credentials(secret);
    let dir = TempDir::new("consent");
    let consent_path = dir.join("ai-consent.json");
    let (file, hunks) = analyze_conflict("src/conflict.txt", "base\n", "ours\n", "theirs\n");

    let mut resolver = AiResolver::new()
        .with_config(config.clone())
        .with_credentials(credentials.clone())
        .with_consent(ConsentStore::open(&consent_path).unwrap());

    assert_eq!(
        resolver.availability(),
        Availability::Available {
            provider: "OpenAI-compatible".to_string()
        }
    );
    assert!(
        resolver
            .consent()
            .requires_consent("repo-a", &config.provider_id())
    );
    assert!(!consent_path.exists());

    // 未同意：拒绝发送，且不发任何 HTTP 请求。
    let err = resolver
        .resolve_conflicts("repo-a", &file, &hunks)
        .unwrap_err();
    assert_eq!(
        err,
        AiError::ConsentRequired {
            repo_key: "repo-a".to_string(),
            provider: config.provider_id(),
        }
    );
    assert_eq!(server.request_count(), 0);
    assert!(!consent_path.exists());

    // 同意按 repo + provider 维度记录：repo-b 的同意不覆盖 repo-a。
    resolver
        .consent_mut()
        .grant_consent("repo-b", &config.provider_id())
        .unwrap();
    assert!(consent_path.exists());
    assert!(
        resolver
            .consent()
            .requires_consent("repo-a", &config.provider_id())
    );
    // 同意记录文件不含 API key 明文。
    let consent_json = fs::read_to_string(&consent_path).unwrap();
    assert!(!consent_json.contains(secret));
    assert!(consent_json.contains("repo-b"));
    assert!(consent_json.contains("conflict_resolution"));

    resolver
        .consent_mut()
        .grant_consent("repo-a", &config.provider_id())
        .unwrap();
    assert!(
        !resolver
            .consent()
            .requires_consent("repo-a", &config.provider_id())
    );

    // 同意后请求发出，结果映射为建议。
    let outcome = resolver.resolve_conflicts("repo-a", &file, &hunks).unwrap();
    assert_eq!(server.request_count(), 1);
    match &outcome {
        ResolveOutcome::Suggested {
            suggestions,
            summary,
            sent_lines,
            path,
        } => {
            assert_eq!(path.as_str(), "src/conflict.txt");
            assert_eq!(suggestions.len(), 1);
            assert_eq!(suggestions[0].hunk_id, 0);
            assert_eq!(suggestions[0].choice, HunkChoice::Ours);
            assert_eq!(suggestions[0].reason, "保留当前实现");
            assert!((suggestions[0].confidence - 0.9).abs() < 1e-6);
            assert_eq!(
                summary,
                &format!("将发送约 {sent_lines} 行到 {}", config.provider_label())
            );
            assert!(summary.starts_with("将发送约 "));
            assert!(summary.ends_with("到 OpenAI-compatible"));
        }
        other => panic!("expected suggestions, got {other:?}"),
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {secret}").as_str())
    );
    let request_body = requests[0].body_text();
    assert!(
        !request_body.contains(secret),
        "API key must only appear in Authorization header, not in payload"
    );
    let body_json = requests[0].body_json();
    assert_eq!(body_json["temperature"].as_f64(), Some(0.0));
    let user_prompt = body_json["messages"][1]["content"].as_str().unwrap();
    assert!(user_prompt.contains("src/conflict.txt"));
    assert!(user_prompt.contains("ours"));
    assert!(user_prompt.contains("theirs"));
    assert!(user_prompt.contains(&format!("上下文统计：共约 {} 行", outcome.sent_lines())));

    // 重新打开本地 JSON：同意持久化。
    let reopened = ConsentStore::open(&consent_path).unwrap();
    assert!(!reopened.requires_consent("repo-a", &config.provider_id()));
    assert!(reopened.requires_consent("repo-c", &config.provider_id()));

    // 用途显式区分：commit_message 同意不覆盖冲突合并，且持久化。
    let mut separation = ConsentStore::open(&consent_path).unwrap();
    separation
        .grant_consent_for("repo-x", &config.provider_id(), PURPOSE_COMMIT_MESSAGE)
        .unwrap();
    assert!(separation.requires_consent("repo-x", &config.provider_id()));
    assert!(separation.has_consent("repo-x", &config.provider_id(), PURPOSE_COMMIT_MESSAGE));
    let reopened = ConsentStore::open(&consent_path).unwrap();
    assert!(reopened.requires_consent("repo-x", &config.provider_id()));

    // revoke 后再次拒绝发送（不再增加请求计数）。
    let mut resolver2 = AiResolver::new()
        .with_config(config.clone())
        .with_credentials(credentials.clone())
        .with_consent(reopened);
    assert!(
        !resolver2
            .resolve_conflicts("repo-a", &file, &hunks)
            .unwrap()
            .is_fallback()
    );
    assert_eq!(server.request_count(), 2);
    assert!(
        resolver2
            .consent_mut()
            .revoke("repo-a", &config.provider_id())
            .unwrap()
    );
    assert!(
        resolver2
            .consent()
            .requires_consent("repo-a", &config.provider_id())
    );
    let err = resolver2
        .resolve_conflicts("repo-a", &file, &hunks)
        .unwrap_err();
    assert!(matches!(err, AiError::ConsentRequired { .. }));
    assert_eq!(server.request_count(), 2);
    let reopened = ConsentStore::open(&consent_path).unwrap();
    assert!(reopened.requires_consent("repo-a", &config.provider_id()));
    // revoke 不存在的记录返回 false 且不报错。
    let mut reopened = reopened;
    assert!(
        !reopened
            .revoke("repo-missing", &config.provider_id())
            .unwrap()
    );
    // 已有输出 JSON 仍是合法对象。
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&consent_path).unwrap()).unwrap();
    assert_eq!(raw["version"], 1);
    assert!(raw["entries"].is_array());
}

#[test]
fn consent_file_corruption_and_version_are_rejected_without_overwrite() {
    let dir = TempDir::new("consent-corrupt");
    let corrupt = dir.join("corrupt.json");
    fs::write(&corrupt, "not valid json").unwrap();
    assert!(matches!(
        ConsentStore::open(&corrupt),
        Err(AiError::ConsentStore(_))
    ));
    assert_eq!(fs::read_to_string(&corrupt).unwrap(), "not valid json");

    let future = dir.join("future.json");
    fs::write(&future, r#"{"version":2,"entries":[]}"#).unwrap();
    assert!(matches!(
        ConsentStore::open(&future),
        Err(AiError::ConsentStore(_))
    ));

    let empty = dir.join("empty.json");
    fs::write(&empty, r#"{"version":1,"entries":[]}"#).unwrap();
    let store = ConsentStore::open(&empty).unwrap();
    assert!(store.requires_consent("repo", "provider"));
    // 空值输入拒绝。
    let mut memory = ConsentStore::in_memory();
    assert!(matches!(
        memory.grant_consent("", "provider"),
        Err(AiError::Config(_))
    ));
}

fn resolver_for_content(
    content: &str,
    with_consent: bool,
) -> (MockServer, AiResolver, ThreeWayFile, Vec<ConflictHunk>) {
    let envelope = openai_envelope("mock-model", content);
    let server = MockServer::start_json(envelope);
    let config = mock_config(&server);
    let credentials = mock_credentials("sk-schema-secret-987654321");
    let mut consent = ConsentStore::in_memory();
    if with_consent {
        consent
            .grant_consent("repo-schema", &config.provider_id())
            .unwrap();
    }
    let resolver = AiResolver::new()
        .with_config(config)
        .with_credentials(credentials)
        .with_consent(consent);
    let (file, hunks) = two_hunk_conflict();
    (server, resolver, file, hunks)
}

#[test]
fn valid_model_json_maps_to_hunk_choices() {
    let content = r#"{"resolutions":[
        {"hunk_id":1,"resolution":"manual","resolved_text":"merged tail\n","reason":"需要手改","confidence":0.55},
        {"hunk_id":0,"resolution":"both","reason":"两侧都要","confidence":1.0}
    ]}"#;
    let (server, resolver, file, hunks) = resolver_for_content(content, true);
    let outcome = resolver
        .resolve_conflicts("repo-schema", &file, &hunks)
        .unwrap();
    assert_eq!(server.request_count(), 1);
    let suggestions = outcome.suggestions();
    assert_eq!(suggestions.len(), 2);
    // 按 hunk_id 升序映射。
    assert_eq!(suggestions[0].hunk_id, 0);
    assert_eq!(suggestions[0].choice, HunkChoice::BothOursThenTheirs);
    assert_eq!(suggestions[0].reason, "两侧都要");
    assert!((suggestions[0].confidence - 1.0).abs() < 1e-6);
    assert_eq!(suggestions[1].hunk_id, 1);
    assert_eq!(
        suggestions[1].choice,
        HunkChoice::Manual("merged tail\n".to_string())
    );
    assert_eq!(suggestions[1].reason, "需要手改");
    assert!((suggestions[1].confidence - 0.55).abs() < 1e-5);
    assert!(!outcome.is_fallback());
    assert!(outcome.summary().starts_with("将发送约 "));
    assert!(outcome.summary().ends_with("到 OpenAI-compatible"));
    assert_eq!(
        outcome.summary(),
        format!("将发送约 {} 行到 OpenAI-compatible", outcome.sent_lines())
    );

    // theirs / ours 映射。
    let content = r#"{"resolutions":[
        {"hunk_id":0,"resolution":"theirs","reason":"采用传入","confidence":0.6},
        {"hunk_id":1,"resolution":"ours","reason":"保留当前","confidence":0.7}
    ]}"#;
    let (_server, resolver, file, hunks) = resolver_for_content(content, true);
    let outcome = resolver
        .resolve_conflicts("repo-schema", &file, &hunks)
        .unwrap();
    assert_eq!(outcome.suggestions()[0].choice, HunkChoice::Theirs);
    assert_eq!(outcome.suggestions()[1].choice, HunkChoice::Ours);
}

#[test]
fn schema_violations_and_invalid_json_fall_back_without_crashing() {
    let bad_contents: Vec<(&str, &str)> = vec![
        (
            "unknown hunk id",
            r#"{"resolutions":[{"hunk_id":0,"resolution":"ours","reason":"a","confidence":0.5},{"hunk_id":1,"resolution":"theirs","reason":"b","confidence":0.5},{"hunk_id":99,"resolution":"ours","reason":"c","confidence":0.5}]}"#,
        ),
        (
            "missing hunk",
            r#"{"resolutions":[{"hunk_id":0,"resolution":"ours","reason":"a","confidence":0.5}]}"#,
        ),
        (
            "duplicate hunk",
            r#"{"resolutions":[{"hunk_id":0,"resolution":"ours","reason":"a","confidence":0.5},{"hunk_id":0,"resolution":"theirs","reason":"b","confidence":0.5},{"hunk_id":1,"resolution":"ours","reason":"c","confidence":0.5}]}"#,
        ),
        (
            "confidence above 1",
            r#"{"resolutions":[{"hunk_id":0,"resolution":"ours","reason":"a","confidence":1.5},{"hunk_id":1,"resolution":"theirs","reason":"b","confidence":0.5}]}"#,
        ),
        (
            "confidence below 0",
            r#"{"resolutions":[{"hunk_id":0,"resolution":"ours","reason":"a","confidence":-0.1},{"hunk_id":1,"resolution":"theirs","reason":"b","confidence":0.5}]}"#,
        ),
        (
            "invalid resolution value",
            r#"{"resolutions":[{"hunk_id":0,"resolution":"both-ours-then-theirs","reason":"a","confidence":0.5},{"hunk_id":1,"resolution":"theirs","reason":"b","confidence":0.5}]}"#,
        ),
        (
            "manual without resolved_text",
            r#"{"resolutions":[{"hunk_id":0,"resolution":"manual","reason":"a","confidence":0.5},{"hunk_id":1,"resolution":"theirs","reason":"b","confidence":0.5}]}"#,
        ),
        (
            "unknown field",
            r#"{"resolutions":[{"hunk_id":0,"resolution":"ours","reason":"a","confidence":0.5,"extra":true},{"hunk_id":1,"resolution":"theirs","reason":"b","confidence":0.5}]}"#,
        ),
        (
            "empty reason",
            r#"{"resolutions":[{"hunk_id":0,"resolution":"ours","reason":"   ","confidence":0.5},{"hunk_id":1,"resolution":"theirs","reason":"b","confidence":0.5}]}"#,
        ),
        (
            "shape mismatch",
            r#"{"resolutions":{"hunk_id":0,"resolution":"ours","reason":"a","confidence":0.5}}"#,
        ),
        ("top-level array", "[]"),
        ("missing resolutions key", "{}"),
    ];

    for (label, content) in bad_contents {
        let (server, resolver, file, hunks) = resolver_for_content(content, true);
        let outcome = resolver
            .resolve_conflicts("repo-schema", &file, &hunks)
            .unwrap_or_else(|err| panic!("[{label}] should fall back, got error {err:?}"));
        match &outcome {
            ResolveOutcome::Fallback {
                reason,
                summary,
                sent_lines,
                path,
            } => {
                assert!(!reason.is_empty(), "[{label}] fallback reason empty");
                assert!(outcome.suggestions().is_empty());
                assert_eq!(path.as_str(), "src/two.rs");
                assert_eq!(
                    summary,
                    &format!("将发送约 {sent_lines} 行到 OpenAI-compatible")
                );
                assert!(summary.starts_with("将发送约 "));
            }
            other => panic!("[{label}] expected Fallback, got {other:?}"),
        }
        assert_eq!(server.request_count(), 1, "[{label}] request count");
        // 直接 schema 校验：JSON 合法但结构不合规 → SchemaValidation。
        let (file, hunks) = two_hunk_conflict();
        let prepared = build_request(&file, &hunks, &ContextOptions::default()).unwrap();
        let request = prepared.resolution_request();
        let err = parse_and_validate(content, &request).unwrap_err();
        assert!(
            matches!(err, AiError::SchemaValidation(_)),
            "[{label}] expected SchemaValidation, got {err:?}"
        );
    }

    // 模型输出不是合法 JSON → InvalidResponse；编排层同样回退 Fallback。
    let (server, resolver, file, hunks) = resolver_for_content("not json at all", true);
    let outcome = resolver
        .resolve_conflicts("repo-schema", &file, &hunks)
        .unwrap();
    assert!(outcome.is_fallback());
    assert!(outcome.suggestions().is_empty());
    assert_eq!(server.request_count(), 1);
    let (file, hunks) = two_hunk_conflict();
    let request = build_request(&file, &hunks, &ContextOptions::default())
        .unwrap()
        .resolution_request();
    assert!(matches!(
        parse_and_validate("not json at all", &request),
        Err(AiError::InvalidResponse(_))
    ));

    // 200 但响应体不是 JSON → InvalidResponse；编排层回退 Fallback。
    let server = MockServer::start(|_req: &RecordedRequest, _ix| {
        MockResponse::text(200, "definitely-not-json")
    });
    let config = mock_config(&server);
    let mut consent = ConsentStore::in_memory();
    consent
        .grant_consent("repo-schema", &config.provider_id())
        .unwrap();
    let resolver = AiResolver::new()
        .with_config(config)
        .with_credentials(mock_credentials("sk-raw-body-secret-111111"))
        .with_consent(consent);
    let (file, hunks) = two_hunk_conflict();
    let outcome = resolver
        .resolve_conflicts("repo-schema", &file, &hunks)
        .unwrap();
    assert!(outcome.is_fallback());
    assert!(outcome.suggestions().is_empty());
    assert_eq!(server.request_count(), 1);

    // 200 JSON 但缺少 choices → InvalidResponse → Fallback。
    let server = MockServer::start_json(r#"{"id":"x","choices":[]}"#);
    let config = mock_config(&server);
    let mut consent = ConsentStore::in_memory();
    consent
        .grant_consent("repo-schema", &config.provider_id())
        .unwrap();
    let resolver = AiResolver::new()
        .with_config(config)
        .with_credentials(mock_credentials("sk-no-choices-secret-222222"))
        .with_consent(consent);
    let outcome = resolver
        .resolve_conflicts("repo-schema", &file, &hunks)
        .unwrap();
    assert!(outcome.is_fallback());
    assert!(outcome.suggestions().is_empty());
}

#[test]
fn anthropic_envelope_and_direct_parse_work() {
    // 借用 Anthropic 包络函数确保其结构与解析器测试数据一致。
    let envelope = anthropic_envelope(
        "claude-test",
        r#"{"resolutions":[{"hunk_id":0,"resolution":"ours","reason":"a","confidence":0.5},{"hunk_id":1,"resolution":"theirs","reason":"b","confidence":0.5}]}"#,
    );
    let parsed: serde_json::Value = serde_json::from_str(&envelope).unwrap();
    assert_eq!(parsed["content"][0]["type"], "text");

    let (file, hunks) = two_hunk_conflict();
    let request = build_request(&file, &hunks, &ContextOptions::default())
        .unwrap()
        .resolution_request();
    let valid = r#"{"resolutions":[{"hunk_id":0,"resolution":"ours","reason":"a","confidence":0.5},{"hunk_id":1,"resolution":"theirs","reason":"b","confidence":0.5}]}"#;
    let parsed = parse_and_validate(valid, &request).unwrap();
    assert_eq!(parsed.resolutions.len(), 2);
    assert_eq!(parsed.resolutions[0].resolution, ModelResolutionKind::Ours);
    assert_eq!(
        parsed.resolutions[1].resolution,
        ModelResolutionKind::Theirs
    );
    assert_eq!(parsed.model, None);
    let manual = parse_and_validate(
        r#"{"resolutions":[{"hunk_id":0,"resolution":"manual","resolved_text":"x\n","reason":"a","confidence":0.5},{"hunk_id":1,"resolution":"theirs","reason":"b","confidence":0.5}]}"#,
        &request,
    )
    .unwrap();
    assert_eq!(manual.resolutions[0].resolved_text.as_deref(), Some("x\n"));
}

struct FakeProvider {
    label: String,
    calls: AtomicUsize,
    response: Result<ResolutionResponse, AiError>,
}

impl AiProvider for FakeProvider {
    fn provider_label(&self) -> String {
        self.label.clone()
    }

    fn resolve(&self, request: &ResolutionRequest) -> Result<ResolutionResponse, AiError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(request.temperature, 0.0);
        self.response.clone()
    }
}

#[test]
fn pluggable_provider_trait_and_override_path() {
    let response = ResolutionResponse {
        resolutions: vec![ModelResolution {
            hunk_id: 0,
            resolution: ModelResolutionKind::Both,
            resolved_text: None,
            reason: "fake".to_string(),
            confidence: 0.8,
        }],
        model: Some("fake-model".to_string()),
    };
    let provider = Arc::new(FakeProvider {
        label: "FakeProvider".to_string(),
        calls: AtomicUsize::new(0),
        response: Ok(response),
    });
    let mut resolver = AiResolver::new().with_provider_override(provider.clone());
    resolver
        .consent_mut()
        .grant_consent("repo-fake", "override:FakeProvider")
        .unwrap();
    assert_eq!(
        resolver.availability(),
        Availability::Available {
            provider: "FakeProvider".to_string()
        }
    );
    let (file, hunks) = analyze_conflict("fake.txt", "base\n", "ours\n", "theirs\n");
    let outcome = resolver
        .resolve_conflicts("repo-fake", &file, &hunks)
        .unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.suggestions().len(), 1);
    assert_eq!(
        outcome.suggestions()[0].choice,
        HunkChoice::BothOursThenTheirs
    );

    // 显式 provider 实例 + provider_id：schema 失败回退 Fallback。
    let failing = FakeProvider {
        label: "FakeProvider".to_string(),
        calls: AtomicUsize::new(0),
        response: Err(AiError::SchemaValidation("unknown hunk".to_string())),
    };
    let mut resolver = AiResolver::new().with_consent(ConsentStore::in_memory());
    resolver
        .consent_mut()
        .grant_consent("repo-fake", "fake-id")
        .unwrap();
    let outcome = resolver
        .resolve_with_provider(&failing, "fake-id", "repo-fake", &file, &hunks)
        .unwrap();
    assert_eq!(failing.calls.load(Ordering::SeqCst), 1);
    assert!(outcome.is_fallback());
    assert!(
        format!("{outcome:?}").contains("unknown hunk"),
        "fallback reason must be preserved"
    );

    // 未同意时显式 provider 同样不发请求。
    let outcome =
        resolver.resolve_with_provider(&failing, "other-provider", "repo-fake", &file, &hunks);
    assert!(matches!(outcome, Err(AiError::ConsentRequired { .. })));
    assert_eq!(failing.calls.load(Ordering::SeqCst), 1);
}
