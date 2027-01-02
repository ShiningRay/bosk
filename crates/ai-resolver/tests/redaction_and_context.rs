mod common;

use ai_resolver::{AiError, ContextOptions, ExcludeReason, build_request};
use conflict::{ConflictHunk, ThreeWayFile, analyze_three_way};
use crash_reporting::Redactor;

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

fn simple_conflict(path: &str) -> (ThreeWayFile, Vec<ConflictHunk>) {
    analyze_conflict(path, "base\n", "ours\n", "theirs\n")
}

fn numbered_lines(prefix: &str, count: usize) -> String {
    let mut out = String::new();
    for index in 0..count {
        out.push_str(&format!("{prefix}{index:03}\n"));
    }
    out
}

#[test]
fn redaction_strips_secrets_from_prompt_and_request() {
    let base = "placeholder\n";
    let ours = concat!(
        "db_url = \"https://alice:hunter2@db.internal/app\"\n",
        "header = \"Authorization: Bearer ghp_secretToken1234567890abcdef\"\n",
        "api_key = \"sk-proj-secret123456789xyz\"\n",
        "token_value = \"api_key=supersecretvalue\"\n",
        "-----BEGIN RSA PRIVATE KEY-----\n",
        "MIIEowIBAAKCAQEAsupersecretkeymaterial\n",
        "-----END RSA PRIVATE KEY-----\n",
    );
    let theirs = "other placeholder\n";
    let (file, hunks) = analyze_conflict("config/secrets.txt", base, ours, theirs);
    assert!(!hunks.is_empty());
    let prepared = build_request(&file, &hunks, &ContextOptions::default()).unwrap();

    let secrets = [
        "hunter2",
        "ghp_secretToken1234567890abcdef",
        "sk-proj-secret123456789xyz",
        "supersecretvalue",
        "MIIEowIBAAKCAQEAsupersecretkeymaterial",
    ];
    assert!(
        prepared.redaction_applied,
        "should detect and redact secrets"
    );
    for secret in secrets {
        assert!(
            !prepared.user_prompt.contains(secret),
            "secret {secret:?} leaked into user prompt:\n{}",
            prepared.user_prompt
        );
        assert!(
            !prepared.system_prompt.contains(secret),
            "secret {secret:?} leaked into system prompt"
        );
    }
    assert!(prepared.user_prompt.contains("<redacted>"));
    assert!(
        prepared.user_prompt.contains("https://***@db.internal/app"),
        "URL credentials should keep host but hide userinfo:\n{}",
        prepared.user_prompt
    );
    // 完整请求（system + user + hunk ids）序列化后同样不含秘密。
    let request = prepared.resolution_request();
    let serialized = serde_json::to_string(&serde_json::json!({
        "system": request.system_prompt,
        "user": request.user_prompt,
    }))
    .unwrap();
    for secret in secrets {
        assert!(
            !serialized.contains(secret),
            "secret {secret:?} leaked in payload"
        );
    }

    // 可配置脱敏：追加自定义 token 前缀。
    let (file, hunks) = analyze_conflict(
        "cfg.env",
        "old\n",
        "BOSK=bosktok_customsecret999\n",
        "other\n",
    );
    let options = ContextOptions::default()
        .with_redactor(Redactor::new().with_extra_token_prefixes(["bosktok_"]));
    let prepared = build_request(&file, &hunks, &options).unwrap();
    assert!(prepared.redaction_applied);
    assert!(!prepared.user_prompt.contains("bosktok_customsecret999"));
    assert!(prepared.user_prompt.contains("<redacted>"));
}

#[test]
fn context_window_is_bounded_to_plus_minus_50_lines() {
    let base = numbered_lines("line", 300);
    let ours = base.replace("line150\n", "ours150\n");
    let theirs = base.replace("line150\n", "theirs150\n");
    let (file, hunks) = analyze_conflict("src/big.rs", &base, &ours, &theirs);
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].id, 0);
    assert_eq!(hunks[0].base_range, 150..151);
    assert_eq!(hunks[0].ours_range, 150..151);
    assert_eq!(hunks[0].theirs_range, 150..151);

    let prepared = build_request(&file, &hunks, &ContextOptions::default()).unwrap();
    assert_eq!(prepared.effective_context_lines, 50);
    assert_eq!(prepared.side_lines, [101, 101, 101]);
    assert_eq!(prepared.sent_lines, 303);
    assert_eq!(prepared.omitted_lines, 3 * (300 - 101));
    assert!(prepared.truncated);
    assert!(!prepared.budget_truncated);
    assert!(prepared.user_prompt.contains("line100\n"));
    assert!(prepared.user_prompt.contains("line200\n"));
    assert!(prepared.user_prompt.contains("ours150\n"));
    assert!(prepared.user_prompt.contains("theirs150\n"));
    assert!(!prepared.user_prompt.contains("line099\n"));
    assert!(!prepared.user_prompt.contains("line201\n"));
    assert!(
        prepared.user_prompt.contains("已截断"),
        "truncation must be explicitly declared:\n{}",
        prepared.user_prompt
    );
    assert!(
        prepared
            .user_prompt
            .contains(&format!("上下文统计：共约 {} 行", prepared.sent_lines))
    );
    assert_eq!(
        prepared.summary("MockProvider"),
        "将发送约 303 行到 MockProvider"
    );
    let request = prepared.resolution_request();
    assert_eq!(request.temperature, 0.0);
    assert_eq!(request.hunk_ids, vec![0]);
    assert!(request.system_prompt.contains("resolutions"));
    assert!(request.system_prompt.contains("hunk_id"));

    // 可配上下文行数：±5 行 → 11 行/侧 → 33 行。
    let prepared = build_request(
        &file,
        &hunks,
        &ContextOptions::default().with_context_lines(5),
    )
    .unwrap();
    assert_eq!(prepared.effective_context_lines, 5);
    assert_eq!(prepared.side_lines, [11, 11, 11]);
    assert_eq!(prepared.sent_lines, 33);
    assert_eq!(
        prepared.summary("MockProvider"),
        "将发送约 33 行到 MockProvider"
    );
    assert!(!prepared.user_prompt.contains("line144\n"));
    assert!(prepared.user_prompt.contains("line145\n"));
    assert!(prepared.user_prompt.contains("line155\n"));
    assert!(!prepared.user_prompt.contains("line156\n"));

    // 小文件整文件都在 ±50 行窗口内：无截断、无截断声明。
    let small_base = numbered_lines("s", 10);
    let small_ours = small_base.replace("s004\n", "ours004\n");
    let small_theirs = small_base.replace("s004\n", "theirs004\n");
    let (file, hunks) = analyze_conflict("small.txt", &small_base, &small_ours, &small_theirs);
    let prepared = build_request(&file, &hunks, &ContextOptions::default()).unwrap();
    assert_eq!(prepared.side_lines, [10, 10, 10]);
    assert_eq!(prepared.sent_lines, 30);
    assert_eq!(prepared.omitted_lines, 0);
    assert!(!prepared.truncated);
    assert!(!prepared.user_prompt.contains("已截断"));
    assert_eq!(
        prepared.summary("Ollama (本地)"),
        "将发送约 30 行到 Ollama (本地)"
    );
}

#[test]
fn lockfiles_and_binary_files_are_excluded() {
    let lockfiles = [
        "Cargo.lock",
        "package-lock.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "go.sum",
        "nested/dir/Gemfile.lock",
    ];
    for path in lockfiles {
        let (file, hunks) = simple_conflict(path);
        let err = build_request(&file, &hunks, &ContextOptions::default()).unwrap_err();
        assert_eq!(
            err,
            AiError::Excluded {
                path: path.to_string(),
                reason: ExcludeReason::Lockfile,
            }
        );
    }

    // 可配置排除列表：替换后默认 lockfile 不再排除，自定义文件被排除。
    let custom = ContextOptions::default().with_excluded_files(["custom.lock"]);
    let (file, hunks) = simple_conflict("Cargo.lock");
    assert!(build_request(&file, &hunks, &custom).is_ok());
    let (file, hunks) = simple_conflict("deps/custom.lock");
    assert_eq!(
        build_request(&file, &hunks, &custom).unwrap_err(),
        AiError::Excluded {
            path: "deps/custom.lock".to_string(),
            reason: ExcludeReason::Lockfile,
        }
    );
    // 显式清空排除列表后 Cargo.lock 允许发送。
    let none = ContextOptions::default().with_excluded_files(Vec::<String>::new());
    let (file, hunks) = simple_conflict("Cargo.lock");
    assert!(build_request(&file, &hunks, &none).is_ok());

    // 二进制扩展名。
    for path in [
        "assets/logo.png",
        "blob.zip",
        "data.bin",
        "fonts/font.woff2",
    ] {
        let (file, hunks) = simple_conflict(path);
        assert_eq!(
            build_request(&file, &hunks, &ContextOptions::default()).unwrap_err(),
            AiError::Excluded {
                path: path.to_string(),
                reason: ExcludeReason::Binary,
            }
        );
    }

    // 文本扩展名但内容含 NUL / 控制字符 → 二进制拒绝。
    let (file, hunks) = analyze_conflict("data.txt", "a\n", "ours\0hidden\n", "theirs\n");
    assert_eq!(
        build_request(&file, &hunks, &ContextOptions::default()).unwrap_err(),
        AiError::Excluded {
            path: "data.txt".to_string(),
            reason: ExcludeReason::Binary,
        }
    );
    let (file, hunks) = analyze_conflict("ctrl.txt", "a\n", "ours\n", "theirs\u{1}bad\n");
    assert_eq!(
        build_request(&file, &hunks, &ContextOptions::default()).unwrap_err(),
        AiError::Excluded {
            path: "ctrl.txt".to_string(),
            reason: ExcludeReason::Binary,
        }
    );
}

#[test]
fn oversized_files_and_request_budget_truncation() {
    // 单 stage 超过 200KB → ContextTooLarge（不发送）。
    let big = "a\n".repeat(110_000);
    assert!(big.len() > 200 * 1024);
    let file = ThreeWayFile::new(
        "big.txt",
        Some("base\n".to_string()),
        Some(big.clone()),
        Some("theirs\n".to_string()),
    );
    let hunks = vec![ConflictHunk {
        id: 0,
        base_range: 0..1,
        ours_range: 0..1,
        theirs_range: 0..1,
    }];
    let err = build_request(&file, &hunks, &ContextOptions::default()).unwrap_err();
    assert_eq!(
        err,
        AiError::ContextTooLarge {
            path: "big.txt".to_string(),
            size: big.len(),
            limit: 200 * 1024,
        }
    );

    // 单请求 200KB 预算：正常 303 行的上下文被自动缩减并显式声明截断。
    let base = numbered_lines("line", 120);
    let ours = base.replace("line060\n", "ours060\n");
    let theirs = base.replace("line060\n", "theirs060\n");
    let (file, hunks) = analyze_conflict("src/mid.rs", &base, &ours, &theirs);
    let full = build_request(&file, &hunks, &ContextOptions::default()).unwrap();
    assert_eq!(full.sent_lines, 303);
    let options = ContextOptions::default().with_max_request_bytes(1200);
    let prepared = build_request(&file, &hunks, &options).unwrap();
    assert!(prepared.budget_truncated);
    assert!(prepared.truncated);
    assert!(prepared.effective_context_lines < 50);
    assert!(prepared.user_prompt.len() <= 1200);
    assert!(prepared.sent_lines < full.sent_lines);
    assert_eq!(
        prepared.sent_lines,
        prepared.side_lines.iter().sum::<usize>()
    );
    assert!(prepared.user_prompt.contains("已截断"));
    assert!(prepared.user_prompt.contains("ours060\n"));
    assert!(prepared.user_prompt.contains("theirs060\n"));
    assert!(
        prepared
            .user_prompt
            .contains(&format!("共约 {} 行", prepared.sent_lines))
    );
    assert_eq!(
        prepared.summary("OpenAI"),
        format!("将发送约 {} 行到 OpenAI", prepared.sent_lines)
    );

    // 即使只保留冲突行也放不下 → ContextTooLarge。
    let (file, hunks) = simple_conflict("tiny.txt");
    let err = build_request(
        &file,
        &hunks,
        &ContextOptions::default().with_max_request_bytes(32),
    )
    .unwrap_err();
    match err {
        AiError::ContextTooLarge { path, size, limit } => {
            assert_eq!(path, "tiny.txt");
            assert_eq!(limit, 32);
            assert!(size > 32);
        }
        other => panic!("expected ContextTooLarge, got {other:?}"),
    }

    // 空 hunk 列表 → Config 错误。
    let (file, _) = simple_conflict("empty.txt");
    assert!(matches!(
        build_request(&file, &[], &ContextOptions::default()).unwrap_err(),
        AiError::Config(_)
    ));
}
