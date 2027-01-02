mod common;

use std::path::Path;
use std::sync::Arc;

use ai_resolver::{
    AI_KEYCHAIN_SERVICE, AiError, AiResolver, ConsentStore, ContextOptions, MemoryCredentialStore,
    ProviderConfig, ProviderKind, ResolveOutcome, apply_accepted_suggestions, build_request,
};
use common::{MockServer, TempDir, TestRepo, openai_envelope};
use conflict::{
    HunkChoice, OperationKind, abort_operation, analyze_three_way, continue_operation,
    detect_conflict_state, list_conflicts, read_three_way_file, stage_resolved,
};

const MERGE_BASE: &str = "line01\nline02\nline03\nline04\nline05\nline06\nline07\nline08\nline09\nline10\nline11\nline12\n";
const MERGE_MAIN: &str = "line01\nmain 02\nline03\nline04\nline05\nline06\nline07\nmain 08\nline09\nline10\nline11\nmain 12\n";
const MERGE_FEATURE: &str = "line01\nfeature 02\nline03\nline04\nline05\nline06\nline07\nfeature 08\nline09\nline10\nline11\nline12\n";
const REBASE_BASE: &str = "header\nvalue = base\nfooter\n";
const REBASE_MAIN: &str = "header\nvalue = main\nfooter\n";
const REBASE_FEATURE: &str = "header\nvalue = feature\nfooter\n";
const E2E_SECRET: &str = "sk-e2e-secret-key-123456789";

fn build_resolver(server: &MockServer, consent_path: &Path) -> AiResolver {
    let config = ProviderConfig::new(ProviderKind::OpenAiCompatible, "mock-model")
        .with_base_url(format!("{}/v1", server.base_url()))
        .with_api_key_ref("e2e-ref");
    let credentials = Arc::new(MemoryCredentialStore::with_secret(
        AI_KEYCHAIN_SERVICE,
        "e2e-ref",
        E2E_SECRET,
    ));
    let mut consent = ConsentStore::open(consent_path).unwrap();
    consent
        .grant_consent("repo-e2e", &config.provider_id())
        .unwrap();
    AiResolver::new()
        .with_config(config)
        .with_credentials(credentials)
        .with_consent(consent)
}

fn merge_envelope() -> String {
    let content = r#"{"resolutions":[
        {"hunk_id":0,"resolution":"ours","reason":"保留 main 的 line02","confidence":0.9},
        {"hunk_id":1,"resolution":"manual","resolved_text":"manual 08\n","reason":"合并两侧为手改","confidence":0.6}
    ]}"#;
    openai_envelope("mock-model", content)
}

fn rebase_envelope() -> String {
    let content = r#"{"resolutions":[
        {"hunk_id":0,"resolution":"theirs","reason":"采用被重放提交","confidence":0.8}
    ]}"#;
    openai_envelope("mock-model", content)
}

fn setup_merge_conflict() -> (TestRepo, String) {
    let repo = TestRepo::init();
    repo.write_file("shared.txt", MERGE_BASE);
    repo.commit_all("base");
    repo.git_ok(&["switch", "-c", "feature"]);
    repo.write_file("shared.txt", MERGE_FEATURE);
    repo.commit_all("feature changes");
    repo.git_ok(&["switch", "main"]);
    repo.write_file("shared.txt", MERGE_MAIN);
    repo.commit_all("main changes");
    let main_head = repo.head();
    let output = repo.git_fail(&["merge", "feature"]);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("CONFLICT"),
        "expected merge conflict, got:\n{combined}"
    );
    (repo, main_head)
}

fn setup_rebase_conflict() -> (TestRepo, String, String) {
    let repo = TestRepo::init();
    repo.write_file("story.txt", REBASE_BASE);
    repo.commit_all("base");
    repo.git_ok(&["switch", "-c", "feature"]);
    repo.write_file("story.txt", REBASE_FEATURE);
    let feature_head = repo.commit_all("feature change");
    repo.git_ok(&["switch", "main"]);
    repo.write_file("story.txt", REBASE_MAIN);
    let main_head = repo.commit_all("main change");
    repo.git_ok(&["switch", "feature"]);
    let output = repo.git_fail(&["rebase", "main"]);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("CONFLICT") || combined.contains("could not apply"),
        "expected rebase conflict, got:\n{combined}"
    );
    (repo, main_head, feature_head)
}

#[test]
fn merge_conflict_ai_suggestions_require_explicit_accept_stage_continue() {
    let (repo, main_head) = setup_merge_conflict();
    let dir = TempDir::new("e2e-merge");
    let server = MockServer::start_json(merge_envelope());
    let resolver = build_resolver(&server, &dir.join("consent.json"));

    // 真实冲突状态与三方内容由 conflict crate 读取。
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );
    assert_eq!(list_conflicts(repo.path()).unwrap().len(), 1);
    let three_way = read_three_way_file(repo.path(), "shared.txt").unwrap();
    let analysis = analyze_three_way(&three_way);
    assert_eq!(analysis.hunks.len(), 2);
    let before_worktree = repo.read_file("shared.txt");
    assert!(before_worktree.contains("<<<<<<<"));
    let before_unmerged = repo.unmerged();
    assert!(!before_unmerged.trim().is_empty());

    // AI 只产生建议：不得写文件 / add / continue。
    let outcome = resolver
        .resolve_conflicts("repo-e2e", &three_way, &analysis.hunks)
        .unwrap();
    assert_eq!(server.request_count(), 1);
    let suggestions = match &outcome {
        ResolveOutcome::Suggested {
            suggestions,
            summary,
            sent_lines,
            path,
        } => {
            assert_eq!(path, "shared.txt");
            assert_eq!(suggestions.len(), 2);
            assert_eq!(suggestions[0].hunk_id, 0);
            assert_eq!(suggestions[0].choice, HunkChoice::Ours);
            assert_eq!(suggestions[0].reason, "保留 main 的 line02");
            assert_eq!(suggestions[1].hunk_id, 1);
            assert_eq!(
                suggestions[1].choice,
                HunkChoice::Manual("manual 08\n".to_string())
            );
            assert_eq!(suggestions[1].reason, "合并两侧为手改");
            let prepared =
                build_request(&three_way, &analysis.hunks, &ContextOptions::default()).unwrap();
            assert_eq!(prepared.sent_lines, *sent_lines);
            assert_eq!(
                summary,
                &format!("将发送约 {} 行到 OpenAI-compatible", sent_lines)
            );
            assert_eq!(summary, &prepared.summary("OpenAI-compatible"));
            suggestions.clone()
        }
        other => panic!("expected suggestions, got {other:?}"),
    };
    // 请求体携带真实三方上下文与温度 0，但不含 API key 与秘密。
    let recorded = &server.requests()[0];
    let body = recorded.body_json();
    assert_eq!(body["temperature"].as_f64(), Some(0.0));
    let prompt = body["messages"][1]["content"].as_str().unwrap();
    assert!(prompt.contains("shared.txt"));
    assert!(prompt.contains("main 02"));
    assert!(prompt.contains("feature 02"));
    assert!(prompt.contains("line01"));
    assert!(!recorded.body_text().contains(E2E_SECRET));
    assert_eq!(
        recorded.header("authorization"),
        Some(format!("Bearer {E2E_SECRET}").as_str())
    );

    // 关键安全断言：AI 建议后工作区 / index / HEAD 完全不变，状态仍 UU。
    assert_eq!(repo.read_file("shared.txt"), before_worktree);
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert_eq!(repo.unmerged(), before_unmerged);
    assert_eq!(repo.head(), main_head);
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );
    assert_eq!(server.request_count(), 1);

    // 只接受部分 hunk：拒绝写入半成品。
    let err = apply_accepted_suggestions(repo.path(), &three_way, &suggestions[..1]).unwrap_err();
    assert_eq!(
        err,
        AiError::IncompleteResolution {
            missing_hunks: vec![1]
        }
    );
    assert_eq!(repo.read_file("shared.txt"), before_worktree);
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");

    // 模拟用户 Accept 全部建议 → 只写工作区，仍不 stage / 不 continue。
    let resolved = apply_accepted_suggestions(repo.path(), &three_way, &suggestions).unwrap();
    assert!(resolved.complete);
    assert!(!resolved.deleted);
    let expected = "line01\nmain 02\nline03\nline04\nline05\nline06\nline07\nmanual 08\nline09\nline10\nline11\nmain 12\n";
    assert_eq!(resolved.content, expected);
    assert_eq!(repo.read_file("shared.txt"), expected);
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert_eq!(repo.unmerged(), before_unmerged);
    assert_eq!(repo.head(), main_head);
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );
    assert_eq!(server.request_count(), 1, "apply must not call AI again");

    // 用户显式 stage 后才解除未合并状态，但操作仍未 continue。
    let staged = stage_resolved(repo.path(), "shared.txt").unwrap();
    assert_eq!(staged.argv, vec!["add", "--", "shared.txt"]);
    assert!(repo.unmerged().trim().is_empty());
    assert_eq!(repo.status_for("shared.txt"), "M  shared.txt\n");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );
    assert_eq!(repo.head(), main_head);

    // 用户显式 continue 后才生成 merge commit。
    let continued = continue_operation(repo.path(), OperationKind::Merge).unwrap();
    assert_eq!(continued.argv, vec!["merge", "--continue"]);
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("shared.txt"), expected);
    assert_eq!(repo.git_ok(&["show", "HEAD:shared.txt"]), expected);
    let parents = repo.git_ok(&["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(parents.split_whitespace().count(), 3);
    assert_eq!(server.request_count(), 1);
}

#[test]
fn rebase_conflict_ai_suggestions_accept_stage_continue_linear_history() {
    let (repo, main_head, feature_head) = setup_rebase_conflict();
    let dir = TempDir::new("e2e-rebase");
    let server = MockServer::start_json(rebase_envelope());
    let resolver = build_resolver(&server, &dir.join("consent.json"));

    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Rebase)
    );
    let three_way = read_three_way_file(repo.path(), "story.txt").unwrap();
    // rebase 语义：stage 2 ours = 当前 HEAD/upstream，stage 3 theirs = 被重放提交。
    assert_eq!(three_way.ours.as_deref(), Some(REBASE_MAIN));
    assert_eq!(three_way.theirs.as_deref(), Some(REBASE_FEATURE));
    let analysis = analyze_three_way(&three_way);
    assert_eq!(analysis.hunks.len(), 1);
    let before_worktree = repo.read_file("story.txt");

    let outcome = resolver
        .resolve_conflicts("repo-e2e", &three_way, &analysis.hunks)
        .unwrap();
    assert_eq!(server.request_count(), 1);
    let suggestions = outcome.suggestions().to_vec();
    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].choice, HunkChoice::Theirs);
    let prepared = build_request(&three_way, &analysis.hunks, &ContextOptions::default()).unwrap();
    assert_eq!(prepared.sent_lines, outcome.sent_lines());
    assert_eq!(
        outcome.summary(),
        prepared.summary("OpenAI-compatible").as_str()
    );

    // 仅建议阶段：文件未改、状态仍 UU、HEAD 未动。
    assert_eq!(repo.read_file("story.txt"), before_worktree);
    assert_eq!(repo.status_for("story.txt"), "UU story.txt\n");
    assert_eq!(repo.head(), main_head);
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Rebase)
    );

    // 用户 Accept → 只写工作区。
    let resolved = apply_accepted_suggestions(repo.path(), &three_way, &suggestions).unwrap();
    assert_eq!(resolved.content, REBASE_FEATURE);
    assert_eq!(repo.read_file("story.txt"), REBASE_FEATURE);
    assert_eq!(repo.status_for("story.txt"), "UU story.txt\n");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Rebase)
    );
    assert_eq!(repo.head(), main_head);

    // 显式 stage，仍不自动 continue。
    let staged = stage_resolved(repo.path(), "story.txt").unwrap();
    assert_eq!(staged.argv, vec!["add", "--", "story.txt"]);
    assert_eq!(repo.status_for("story.txt"), "M  story.txt\n");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Rebase)
    );
    assert_eq!(repo.head(), main_head);

    // 显式 continue 完成 rebase。
    let continued = continue_operation(repo.path(), OperationKind::Rebase).unwrap();
    assert_eq!(continued.argv, vec!["rebase", "--continue"]);
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.branch(), "feature");
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("story.txt"), REBASE_FEATURE);
    assert_eq!(repo.git_ok(&["show", "HEAD:story.txt"]), REBASE_FEATURE);
    assert_ne!(repo.head(), feature_head);
    let subjects = repo.git_ok(&["log", "--format=%s"]);
    let subjects: Vec<&str> = subjects.lines().collect();
    assert_eq!(&subjects[..2], &["feature change", "main change"]);
    let parents = repo.git_ok(&["rev-list", "--parents", "-n", "1", "HEAD"]);
    let parts: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[1], main_head);
    assert_eq!(server.request_count(), 1);
}

#[test]
fn abort_path_remains_available_after_ai_suggestions_and_apply() {
    let (repo, main_head) = setup_merge_conflict();
    let dir = TempDir::new("e2e-abort");
    let server = MockServer::start_json(merge_envelope());
    let resolver = build_resolver(&server, &dir.join("consent.json"));
    let three_way = read_three_way_file(repo.path(), "shared.txt").unwrap();
    let analysis = analyze_three_way(&three_way);
    let outcome = resolver
        .resolve_conflicts("repo-e2e", &three_way, &analysis.hunks)
        .unwrap();
    let suggestions = outcome.suggestions();
    assert_eq!(suggestions.len(), 2);

    // 应用建议但尚未 stage：工作区已被改写，操作仍进行中。
    let resolved = apply_accepted_suggestions(repo.path(), &three_way, suggestions).unwrap();
    assert!(resolved.complete);
    assert_eq!(repo.read_file("shared.txt"), resolved.content);
    assert_eq!(repo.status_for("shared.txt"), "UU shared.txt\n");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    // Abort 仍可用：恢复合并前状态。
    let aborted = abort_operation(repo.path(), OperationKind::Merge).unwrap();
    assert_eq!(aborted.argv, vec!["merge", "--abort"]);
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert!(list_conflicts(repo.path()).unwrap().is_empty());
    assert_eq!(repo.head(), main_head);
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("shared.txt"), MERGE_MAIN);
    assert_eq!(server.request_count(), 1);
}
