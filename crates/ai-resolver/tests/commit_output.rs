mod common;

use std::fs;
use std::sync::Arc;

use ai_resolver::{
    AI_KEYCHAIN_SERVICE, AiError, AiProvider, AiResolver, AnthropicProvider, CommitMessageDraft,
    CommitMessageOptions, CommitMode, CompletionRequest, ConsentPurpose, ConsentStore, DraftSource,
    MemoryCredentialStore, OpenAiCompatibleProvider, PURPOSE_COMMIT_MESSAGE,
    PURPOSE_CONFLICT_RESOLUTION, ProviderConfig, ProviderKind, allowed_issue_numbers,
    current_index_tree_hash, parse_commit_message_output, parse_plain_text_commit_message,
    parse_structured_commit_message, sanitize_issue_references,
};
use common::{MockResponse, MockServer, TempDir, TestRepo, anthropic_envelope, openai_envelope};

fn stage_file(repo: &TestRepo, path: &str, content: &str) {
    repo.write_file(path, content);
    repo.git_ok(&["add", "--", path]);
}

/// 仓库：初始提交 + 当前暂存 2 个文件（修改 1 行 + 新增 2 行 = 新增 3 行，删除 0 行）。
fn staged_repo(branch: Option<&str>, history: &[&str]) -> TestRepo {
    let repo = TestRepo::init();
    stage_file(&repo, "src/lib.rs", "pub const V: i32 = 1;\n");
    repo.git_ok(&["commit", "-m", "chore: init"]);
    for (index, message) in history.iter().enumerate() {
        stage_file(&repo, &format!("src/history{index}.rs"), "// history\n");
        repo.git_ok(&["commit", "-m", message]);
    }
    if let Some(branch) = branch {
        repo.git_ok(&["checkout", "-b", branch]);
    }
    stage_file(
        &repo,
        "src/lib.rs",
        "pub const V: i32 = 1;\npub const V2: i32 = 2;\n",
    );
    stage_file(
        &repo,
        "src/new.rs",
        "pub fn new_one() {}\npub fn new_two() {}\n",
    );
    repo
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

fn resolver_with_server(
    server: &MockServer,
    repo_key: &str,
    options: CommitMessageOptions,
) -> AiResolver {
    let config = mock_config(server);
    let mut consent = ConsentStore::in_memory();
    consent
        .grant_consent_for(repo_key, &config.provider_id(), PURPOSE_COMMIT_MESSAGE)
        .unwrap();
    AiResolver::new()
        .with_config(config)
        .with_credentials(mock_credentials("sk-commit-output-secret-123456"))
        .with_consent(consent)
        .with_commit_options(options)
}

fn json_server(content: &str) -> MockServer {
    MockServer::start_json(openai_envelope("mock-model", content))
}

#[test]
fn structured_json_draft_fields_and_request_shape() {
    let repo = staged_repo(Some("feat/55-commit-msg"), &[]);
    let content = r#"{"subject":"feat(commit): add commit message generator","body":"Implements §10.7.\n\nRefs #55","type":"feat","confidence":0.87}"#;
    let server = json_server(content);
    let resolver =
        resolver_with_server(&server, "repo-structured", CommitMessageOptions::default());
    let draft = resolver
        .generate_commit_message(repo.path(), "repo-structured", CommitMode::Normal)
        .unwrap();

    assert_eq!(draft.r#type, "feat");
    assert!(draft.subject.starts_with("feat(commit):"));
    assert_eq!(draft.confidence, 0.87_f32);
    assert_eq!(draft.source, DraftSource::AiJson);
    let body = draft.body.as_deref().expect("body should be parsed");
    assert!(body.contains("Implements §10.7."));
    assert!(body.contains("Refs #55"), "branch issue number may be kept");
    let tree_hash = current_index_tree_hash(repo.path()).unwrap();
    assert_eq!(draft.tree_hash, tree_hash);
    assert!(!draft.is_draft_stale(&tree_hash));
    assert!(draft.message_text().contains("feat(commit):"));
    assert!(draft.message_text().ends_with('\n'));
    let draft_json = serde_json::to_value(&draft).unwrap();
    assert_eq!(draft_json["type"], "feat");
    assert_eq!(draft_json["source"], "ai_json");
    let roundtrip: CommitMessageDraft = serde_json::from_value(draft_json).unwrap();
    assert_eq!(roundtrip, draft);

    assert_eq!(server.request_count(), 1);
    let request = &server.requests()[0];
    let json = request.body_json();
    assert_eq!(json["temperature"].as_f64(), Some(0.0));
    assert_eq!(json["model"], "mock-model");
    let system = json["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("提交信息"));
    assert!(system.contains("不得编造 issue"));
    assert!(system.contains("Co-Authored-By"));
    let user = json["messages"][1]["content"].as_str().unwrap();
    assert!(user.contains("feat/55-commit-msg"));
    assert!(user.contains("pub const V2: i32 = 2;"));
    assert!(user.contains("src/new.rs"));
    assert!(user.contains("unified diff"));
    assert!(user.contains("--stat"));
}

#[test]
fn schema_validation_and_plain_text_fallbacks_work() {
    // 合法（含 Markdown 代码围栏）JSON。
    let fenced = "```json\n{\"subject\":\"fix: fenced\",\"type\":\"fix\",\"confidence\":0.4}\n```";
    let model = parse_structured_commit_message(fenced).unwrap();
    assert_eq!(model.subject, "fix: fenced");
    assert_eq!(model.r#type, "fix");
    assert_eq!(model.body, None);

    // schema 违规（合法 JSON 但结构/取值不合规）→ SchemaValidation。
    let schema_bad: Vec<&str> = vec![
        r#"{"subject":"x","type":"feat","confidence":0.5,"extra":true}"#,
        r#"{"subject":"x","confidence":0.5}"#,
        r#"{"type":"feat","confidence":0.5}"#,
        r#"{"subject":"","type":"feat","confidence":0.5}"#,
        r#"{"subject":"x","type":"","confidence":0.5}"#,
        r#"{"subject":"x","type":"feat","confidence":1.5}"#,
        r#"{"subject":"x","type":"feat","confidence":-0.1}"#,
        r#"{"subject":123,"type":"feat","confidence":0.5}"#,
        r#"[{"subject":"x","type":"feat","confidence":0.5}]"#,
    ];
    for raw in schema_bad {
        let err = parse_structured_commit_message(raw).unwrap_err();
        assert!(
            matches!(err, AiError::SchemaValidation(_)),
            "expected SchemaValidation for {raw}, got {err:?}"
        );
        // 坏 JSON 形态不应被纯文本解析当作提交信息。
        assert!(parse_commit_message_output(raw).is_err());
    }
    let err = parse_structured_commit_message("not json at all").unwrap_err();
    assert!(matches!(err, AiError::InvalidResponse(_)));

    // 纯文本回退解析：首行 subject，其余 body，type 从 conventional 前缀推断。
    let plain = "fix: handle empty diff\n\nBody line one\n\nMore detail";
    let (model, source) = parse_commit_message_output(plain).unwrap();
    assert_eq!(source, DraftSource::AiPlainText);
    assert_eq!(model.subject, "fix: handle empty diff");
    assert_eq!(model.r#type, "fix");
    assert_eq!(model.body.as_deref(), Some("Body line one\n\nMore detail"));
    let plain_cn = parse_plain_text_commit_message("修复空提交提示\n\n补充说明").unwrap();
    assert_eq!(plain_cn.r#type, "other");
    assert_eq!(plain_cn.subject, "修复空提交提示");
    assert_eq!(plain_cn.confidence, 0.5);

    // 集成：模型输出纯文本 → AiPlainText 草稿。
    let repo = staged_repo(None, &[]);
    let server = json_server("fix: handle empty diff\n\nBody from plain text");
    let resolver = resolver_with_server(&server, "repo-plain", CommitMessageOptions::default());
    let draft = resolver
        .generate_commit_message(repo.path(), "repo-plain", CommitMode::Normal)
        .unwrap();
    assert_eq!(draft.source, DraftSource::AiPlainText);
    assert_eq!(draft.subject, "fix: handle empty diff");
    assert_eq!(draft.r#type, "fix");
    assert_eq!(draft.body.as_deref(), Some("Body from plain text"));

    // 集成：模型输出 schema 违规 JSON → 纯文本解析拒绝 → 静默规则模板回退。
    let repo2 = staged_repo(None, &[]);
    let server2 = json_server(r#"{"subject":"x","type":"feat","confidence":9}"#);
    let resolver2 = resolver_with_server(&server2, "repo-schema", CommitMessageOptions::default());
    let draft2 = resolver2
        .generate_commit_message(repo2.path(), "repo-schema", CommitMode::Normal)
        .unwrap();
    assert_eq!(draft2.source, DraftSource::RuleTemplate);
    assert_eq!(draft2.subject, "修改 2 个文件，新增 3 行，删除 0 行");

    // 集成：代码围栏 JSON 正常解析为 AiJson。
    let repo3 = staged_repo(None, &[]);
    let server3 = json_server(
        "```json\n{\"subject\":\"chore: fenced output\",\"type\":\"chore\",\"confidence\":0.6}\n```",
    );
    let resolver3 = resolver_with_server(&server3, "repo-fence", CommitMessageOptions::default());
    let draft3 = resolver3
        .generate_commit_message(repo3.path(), "repo-fence", CommitMode::Normal)
        .unwrap();
    assert_eq!(draft3.source, DraftSource::AiJson);
    assert_eq!(draft3.subject, "chore: fenced output");
}

#[test]
fn provider_failure_silently_falls_back_to_rule_template_with_change_stats() {
    let repo = staged_repo(None, &[]);
    let server = MockServer::start(|_req: &common::RecordedRequest, _ix| {
        MockResponse::json(500, r#"{"error":"boom"}"#)
    });
    let resolver = resolver_with_server(&server, "repo-fallback", CommitMessageOptions::default());
    let draft = resolver
        .generate_commit_message(repo.path(), "repo-fallback", CommitMode::Normal)
        .unwrap();
    assert_eq!(draft.source, DraftSource::RuleTemplate);
    assert_eq!(draft.subject, "修改 2 个文件，新增 3 行，删除 0 行");
    assert_eq!(draft.body, None);
    assert_eq!(draft.r#type, "other");
    assert_eq!(draft.confidence, 0.0);
    assert_eq!(
        draft.tree_hash,
        current_index_tree_hash(repo.path()).unwrap()
    );
    assert_eq!(server.request_count(), 1);

    // 可配置关闭规则模板回退：provider 错误原样返回。
    let server2 = MockServer::start(|_req: &common::RecordedRequest, _ix| {
        MockResponse::json(500, r#"{"error":"boom"}"#)
    });
    let repo2 = staged_repo(None, &[]);
    let options = CommitMessageOptions::default().with_rule_template_fallback(false);
    let resolver2 = resolver_with_server(&server2, "repo-no-fallback", options);
    let err = resolver2
        .generate_commit_message(repo2.path(), "repo-no-fallback", CommitMode::Normal)
        .unwrap_err();
    assert!(
        matches!(err, AiError::Http { status: 500, .. }),
        "got {err:?}"
    );
    assert_eq!(server2.request_count(), 1);

    // 模型输出空内容同样回退规则模板。
    let server3 = json_server("");
    let repo3 = staged_repo(None, &[]);
    let resolver3 = resolver_with_server(&server3, "repo-empty", CommitMessageOptions::default());
    let draft3 = resolver3
        .generate_commit_message(repo3.path(), "repo-empty", CommitMode::Normal)
        .unwrap();
    assert_eq!(draft3.source, DraftSource::RuleTemplate);
}

#[test]
fn security_strips_unverified_issue_refs_links_and_ai_trailers() {
    let repo = staged_repo(Some("feat/55-commit-msg"), &[]);
    let content = concat!(
        r#"{"subject":"feat: fix issue #999 see https://evil.example/x","#,
        r#""body":"Refs #55 and #123\nSee http://example.com/secret\nCo-Authored-By: AI <ai@example.com>\nGenerated-By: Bosk","#,
        r#""type":"feat","confidence":0.8}"#
    );
    let server = json_server(content);
    let resolver = resolver_with_server(&server, "repo-security", CommitMessageOptions::default());
    let draft = resolver
        .generate_commit_message(repo.path(), "repo-security", CommitMode::Normal)
        .unwrap();
    assert!(!draft.subject.contains("#999"), "subject={}", draft.subject);
    assert!(
        !draft.subject.contains("https://"),
        "subject={}",
        draft.subject
    );
    assert!(draft.subject.contains("feat: fix issue"));
    let body = draft.body.as_deref().unwrap_or("");
    assert!(body.contains("#55"), "branch issue number allowed: {body}");
    assert!(!body.contains("#123"), "body={body}");
    assert!(!body.contains("http://"), "body={body}");
    assert!(!body.contains("Co-Authored-By"), "body={body}");
    assert!(!body.contains("Generated-By"), "body={body}");
    assert!(!draft.subject.contains("()"));

    // 分支名编号提取规则：只有独立数字 token 可作为 issue 编号。
    let allowed = allowed_issue_numbers("feat/55-commit-msg");
    assert!(allowed.contains("55"));
    assert!(!allowed.contains("2"));
    assert!(!allowed_issue_numbers("phase2/ai-commit-msg").contains("2"));
    assert!(allowed_issue_numbers("fix/#123").contains("123"));
    assert_eq!(
        sanitize_issue_references("fix: bug (#999)", "feat/55"),
        "fix: bug"
    );
    assert_eq!(
        sanitize_issue_references("fix: bug (#55)", "feat/55"),
        "fix: bug (#55)"
    );
    assert_eq!(
        sanitize_issue_references("see https://example.com/x now", "main"),
        "see now"
    );

    // 显式开启 allow_ai_trailer 才保留 Co-Authored-By，但仍剔除未验证 issue/链接。
    let server2 = json_server(content);
    let repo2 = staged_repo(Some("feat/55-commit-msg"), &[]);
    let options = CommitMessageOptions::default().with_allow_ai_trailer(true);
    let resolver2 = resolver_with_server(&server2, "repo-trailer", options);
    let draft2 = resolver2
        .generate_commit_message(repo2.path(), "repo-trailer", CommitMode::Normal)
        .unwrap();
    let body2 = draft2.body.as_deref().unwrap_or("");
    assert!(body2.contains("Co-Authored-By"), "body={body2}");
    assert!(!body2.contains("#123"));
    assert!(!draft2.subject.contains("#999"));
}

#[test]
fn subject_length_follows_repo_history_limit() {
    // 短历史（<=50）→ 上限 50，超长 subject 被截到 50 字符内。
    let history = [
        "feat: one",
        "fix: two",
        "docs: three",
        "refactor: four",
        "test: five",
    ];
    let repo = staged_repo(None, &history);
    let long_subject =
        "feat: this is an intentionally very long commit subject that exceeds fifty characters";
    assert!(long_subject.chars().count() > 50);
    let content =
        format!(r#"{{"subject":"{long_subject}","body":"body","type":"feat","confidence":0.7}}"#);
    let server = json_server(&content);
    let resolver = resolver_with_server(&server, "repo-subject", CommitMessageOptions::default());
    let draft = resolver
        .generate_commit_message(repo.path(), "repo-subject", CommitMode::Normal)
        .unwrap();
    assert_eq!(draft.subject.chars().count(), 50);
    assert!(!draft.subject.ends_with(' '));

    // 长历史（多数 >50）→ 上限 72。
    let long_history: Vec<String> = (0..5)
        .map(|index| {
            format!("feat: pre-existing long commit subject number {index} over fifty characters")
        })
        .collect();
    let long_refs: Vec<&str> = long_history.iter().map(String::as_str).collect();
    let repo2 = staged_repo(None, &long_refs);
    let very_long = "feat: another intentionally extremely long commit subject used to confirm the seventy two character convention limit applies here";
    assert!(very_long.chars().count() > 72);
    let content2 = format!(r#"{{"subject":"{very_long}","type":"feat","confidence":0.7}}"#);
    let server2 = json_server(&content2);
    let resolver2 =
        resolver_with_server(&server2, "repo-subject72", CommitMessageOptions::default());
    let draft2 = resolver2
        .generate_commit_message(repo2.path(), "repo-subject72", CommitMode::Normal)
        .unwrap();
    assert_eq!(draft2.subject.chars().count(), 72);

    // 中文历史 fixture：纯文本中文输出按 AiPlainText 解析。
    let repo_cn = staged_repo(
        None,
        &["修复问题", "更新文档", "优化速度", "调整配置", "补充测试"],
    );
    let server_cn = json_server("修复提交信息生成\n\n仅生成草稿，不自动提交。");
    let resolver_cn = resolver_with_server(&server_cn, "repo-cn", CommitMessageOptions::default());
    let draft_cn = resolver_cn
        .generate_commit_message(repo_cn.path(), "repo-cn", CommitMode::Normal)
        .unwrap();
    assert_eq!(draft_cn.source, DraftSource::AiPlainText);
    assert_eq!(draft_cn.subject, "修复提交信息生成");
    assert_eq!(draft_cn.r#type, "other");
    assert_eq!(draft_cn.body.as_deref(), Some("仅生成草稿，不自动提交。"));
}

#[test]
fn tree_hash_cache_hit_and_stale_detection() {
    let repo = staged_repo(None, &[]);
    let content =
        r#"{"subject":"feat: cached draft","body":"cached","type":"feat","confidence":0.9}"#;
    let server = json_server(content);
    let resolver = resolver_with_server(&server, "repo-cache", CommitMessageOptions::default());

    let first = resolver
        .generate_commit_message(repo.path(), "repo-cache", CommitMode::Normal)
        .unwrap();
    let second = resolver
        .generate_commit_message(repo.path(), "repo-cache", CommitMode::Normal)
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(
        server.request_count(),
        1,
        "same staged tree hash must reuse cached draft without a second provider call"
    );
    let old_hash = first.tree_hash.clone();
    assert_eq!(old_hash, current_index_tree_hash(repo.path()).unwrap());
    assert!(!first.is_draft_stale(&old_hash));
    assert!(!resolver.is_draft_stale(&first, &old_hash));

    // 再暂存内容 → 树哈希变化 → 草稿过期，重新生成会再次请求 provider。
    stage_file(&repo, "src/extra.rs", "pub fn extra() {}\n");
    let new_hash = current_index_tree_hash(repo.path()).unwrap();
    assert_ne!(old_hash, new_hash);
    assert!(first.is_draft_stale(&new_hash));
    assert!(resolver.is_draft_stale(&first, &new_hash));
    let third = resolver
        .generate_commit_message(repo.path(), "repo-cache", CommitMode::Normal)
        .unwrap();
    assert_eq!(server.request_count(), 2);
    assert_eq!(third.tree_hash, new_hash);
    assert!(!third.is_draft_stale(&new_hash));

    // 清空缓存后同树哈希会重新请求。
    resolver.clear_commit_cache();
    let fourth = resolver
        .generate_commit_message(repo.path(), "repo-cache", CommitMode::Normal)
        .unwrap();
    assert_eq!(server.request_count(), 3);
    assert_eq!(fourth.tree_hash, new_hash);
}

#[test]
fn consent_is_isolated_by_purpose_set_and_persisted() {
    let repo = staged_repo(None, &[]);
    let content = r#"{"subject":"feat: consent scoped","type":"feat","confidence":0.9}"#;
    let server = json_server(content);
    let config = mock_config(&server);
    let provider_id = config.provider_id();

    // 仅授予 conflict_resolution：不覆盖 commit_message，不发请求。
    let mut consent = ConsentStore::in_memory();
    consent.grant_consent("repo-consent", &provider_id).unwrap();
    assert!(!consent.requires_consent("repo-consent", &provider_id));
    assert!(
        consent.requires_consent_for("repo-consent", &provider_id, PURPOSE_COMMIT_MESSAGE),
        "conflict consent must not cover commit_message"
    );
    let resolver = AiResolver::new()
        .with_config(config.clone())
        .with_credentials(mock_credentials("sk-consent-scope-secret"))
        .with_consent(consent.clone());
    let err = resolver
        .generate_commit_message(repo.path(), "repo-consent", CommitMode::Normal)
        .unwrap_err();
    assert_eq!(
        err,
        AiError::ConsentRequired {
            repo_key: "repo-consent".to_string(),
            provider: provider_id.clone(),
        }
    );
    assert_eq!(server.request_count(), 0);

    // 显式授予 commit_message 后才发送请求。
    let mut consent2 = consent.clone();
    consent2
        .grant_consent_for("repo-consent", &provider_id, PURPOSE_COMMIT_MESSAGE)
        .unwrap();
    assert!(consent2.has_consent("repo-consent", &provider_id, PURPOSE_CONFLICT_RESOLUTION));
    assert!(consent2.has_consent("repo-consent", &provider_id, PURPOSE_COMMIT_MESSAGE));
    let resolver2 = AiResolver::new()
        .with_config(config.clone())
        .with_credentials(mock_credentials("sk-consent-scope-secret"))
        .with_consent(consent2);
    let draft = resolver2
        .generate_commit_message(repo.path(), "repo-consent", CommitMode::Normal)
        .unwrap();
    assert_eq!(draft.subject, "feat: consent scoped");
    assert_eq!(server.request_count(), 1);

    // 集合授权 + 持久化为 purposes 集合；只有 commit_message 时 conflict 仍缺同意。
    let dir = TempDir::new("consent-purposes");
    let path = dir.join("ai-consent.json");
    let mut store = ConsentStore::open(&path).unwrap();
    store
        .grant_consents(
            "repo-both",
            &provider_id,
            &[
                ConsentPurpose::ConflictResolution,
                ConsentPurpose::CommitMessage,
            ],
        )
        .unwrap();
    assert!(!store.requires_consent("repo-both", &provider_id));
    assert!(!store.requires_consent_for("repo-both", &provider_id, PURPOSE_COMMIT_MESSAGE));
    assert!(store.has_consents(
        "repo-both",
        &provider_id,
        &[
            ConsentPurpose::ConflictResolution,
            ConsentPurpose::CommitMessage
        ]
    ));
    assert!(!store.requires_consents(
        "repo-both",
        &provider_id,
        &[
            ConsentPurpose::ConflictResolution,
            ConsentPurpose::CommitMessage
        ]
    ));
    let json = fs::read_to_string(&path).unwrap();
    assert!(json.contains("\"purposes\""));
    assert!(json.contains("conflict_resolution"));
    assert!(json.contains("commit_message"));
    let reopened = ConsentStore::open(&path).unwrap();
    assert!(reopened.has_consent("repo-both", &provider_id, PURPOSE_CONFLICT_RESOLUTION));
    assert!(reopened.has_consent("repo-both", &provider_id, PURPOSE_COMMIT_MESSAGE));

    let mut only_commit = ConsentStore::in_memory();
    only_commit
        .grant_consents(
            "repo-commit-only",
            &provider_id,
            &[ConsentPurpose::CommitMessage],
        )
        .unwrap();
    assert!(only_commit.requires_consent("repo-commit-only", &provider_id));
    assert!(!only_commit.requires_consent_for(
        "repo-commit-only",
        &provider_id,
        PURPOSE_COMMIT_MESSAGE
    ));
    assert!(matches!(
        only_commit.grant_consents("repo-empty", &provider_id, &[]),
        Err(AiError::Config(_))
    ));

    // 撤销单个用途不影响其他用途；revoke_all 清空全部。
    assert!(
        only_commit
            .revoke_for("repo-commit-only", &provider_id, PURPOSE_COMMIT_MESSAGE)
            .unwrap()
    );
    assert!(only_commit.requires_consent("repo-commit-only", &provider_id));
    assert!(only_commit.requires_consent_for(
        "repo-commit-only",
        &provider_id,
        PURPOSE_COMMIT_MESSAGE
    ));
    let mut both = ConsentStore::in_memory();
    both.grant_consents(
        "repo-revoke",
        "p",
        &[
            ConsentPurpose::ConflictResolution,
            ConsentPurpose::CommitMessage,
        ],
    )
    .unwrap();
    assert!(both.revoke("repo-revoke", "p").unwrap());
    assert!(both.has_consent("repo-revoke", "p", PURPOSE_COMMIT_MESSAGE));
    assert!(!both.has_consent("repo-revoke", "p", PURPOSE_CONFLICT_RESOLUTION));
    assert!(both.revoke_all("repo-revoke", "p").unwrap());
    assert_eq!(both.entries().count(), 0);

    // 旧版单用途记录读取：只保留原用途，不自动并入 commit_message。
    let legacy = dir.join("legacy.json");
    fs::write(
        &legacy,
        r#"{"version":1,"entries":[{"repo_key":"legacy","provider":"p","purpose":"conflict_resolution","granted_at":1}]}"#,
    )
    .unwrap();
    let mut legacy_store = ConsentStore::open(&legacy).unwrap();
    assert!(!legacy_store.requires_consent("legacy", "p"));
    assert!(legacy_store.requires_consent_for("legacy", "p", PURPOSE_COMMIT_MESSAGE));
    assert!(!legacy_store.has_consent("legacy", "p", PURPOSE_COMMIT_MESSAGE));
    legacy_store
        .grant_consent_for("legacy", "p", PURPOSE_COMMIT_MESSAGE)
        .unwrap();
    let reopened_legacy = ConsentStore::open(&legacy).unwrap();
    assert!(reopened_legacy.has_consent("legacy", "p", PURPOSE_CONFLICT_RESOLUTION));
    assert!(reopened_legacy.has_consent("legacy", "p", PURPOSE_COMMIT_MESSAGE));
}

#[test]
fn builtin_providers_implement_completion_with_temperature_zero_and_auth() {
    // OpenAI-compatible complete 路径。
    let server = MockServer::start_json(openai_envelope("mock-model", "raw completion text"));
    let config = mock_config(&server);
    let provider =
        OpenAiCompatibleProvider::new(config, mock_credentials("sk-openai-complete-secret"));
    let completion = provider
        .complete(&CompletionRequest::new("system prompt", "user prompt"))
        .unwrap();
    assert_eq!(completion.content, "raw completion text");
    assert_eq!(completion.model.as_deref(), Some("mock-model"));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer sk-openai-complete-secret")
    );
    let json = requests[0].body_json();
    assert_eq!(json["temperature"].as_f64(), Some(0.0));
    assert_eq!(json["messages"][0]["content"], "system prompt");
    assert_eq!(json["messages"][1]["content"], "user prompt");
    assert!(
        !requests[0]
            .body_text()
            .contains("sk-openai-complete-secret")
    );

    // Anthropic complete 路径。
    let server_a =
        MockServer::start_json(anthropic_envelope("claude-test", "anthropic completion"));
    let config_a = ProviderConfig::new(ProviderKind::Anthropic, "claude-test")
        .with_base_url(server_a.base_url())
        .with_api_key_ref("mock-ref");
    let provider_a = AnthropicProvider::new(config_a, mock_credentials("sk-ant-complete-secret"));
    let completion_a = provider_a
        .complete(&CompletionRequest::new(
            "anthropic system",
            "anthropic user",
        ))
        .unwrap();
    assert_eq!(completion_a.content, "anthropic completion");
    assert_eq!(completion_a.model.as_deref(), Some("claude-test"));
    let requests_a = server_a.requests();
    assert_eq!(requests_a.len(), 1);
    assert_eq!(
        requests_a[0].header("x-api-key"),
        Some("sk-ant-complete-secret")
    );
    assert_eq!(
        requests_a[0].header("anthropic-version"),
        Some("2023-06-01")
    );
    let json_a = requests_a[0].body_json();
    assert_eq!(json_a["temperature"].as_f64(), Some(0.0));
    assert_eq!(json_a["system"], "anthropic system");
    assert!(!requests_a[0].body_text().contains("sk-ant-complete-secret"));
}

struct NoCompleteProvider;

impl AiProvider for NoCompleteProvider {
    fn provider_label(&self) -> String {
        "NoComplete".to_string()
    }

    fn resolve(
        &self,
        _request: &ai_resolver::ResolutionRequest,
    ) -> Result<ai_resolver::ResolutionResponse, AiError> {
        Err(AiError::InvalidResponse("not used".to_string()))
    }
}

#[test]
fn legacy_provider_without_complete_falls_back_silently() {
    let repo = staged_repo(None, &[]);
    let mut consent = ConsentStore::in_memory();
    consent
        .grant_consent_for(
            "repo-legacy-provider",
            "override:NoComplete",
            PURPOSE_COMMIT_MESSAGE,
        )
        .unwrap();
    let resolver = AiResolver::new().with_consent(consent);
    let draft: CommitMessageDraft = resolver
        .generate_commit_message_with_provider(
            &NoCompleteProvider,
            "override:NoComplete",
            repo.path(),
            "repo-legacy-provider",
            CommitMode::Normal,
        )
        .unwrap();
    assert_eq!(draft.source, DraftSource::RuleTemplate);
    assert_eq!(draft.subject, "修改 2 个文件，新增 3 行，删除 0 行");
}

#[test]
fn generation_only_produces_a_draft_and_never_commits_or_stages() {
    let repo = staged_repo(None, &[]);
    let head_before = repo.head();
    let tree_before = current_index_tree_hash(repo.path()).unwrap();
    let status_before = repo.status_porcelain();

    let server = json_server(
        r#"{"subject":"feat: draft only","body":"never committed","type":"feat","confidence":0.9}"#,
    );
    let resolver =
        resolver_with_server(&server, "repo-draft-only", CommitMessageOptions::default());
    let draft = resolver
        .generate_commit_message(repo.path(), "repo-draft-only", CommitMode::Normal)
        .unwrap();
    assert_eq!(draft.subject, "feat: draft only");
    assert_eq!(server.request_count(), 1);
    assert_eq!(repo.head(), head_before, "HEAD must not move");
    assert_eq!(
        current_index_tree_hash(repo.path()).unwrap(),
        tree_before,
        "index must not be staged"
    );
    assert_eq!(repo.status_porcelain(), status_before);
}
