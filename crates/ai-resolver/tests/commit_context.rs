mod common;

use std::fs;
use std::sync::Arc;

use ai_resolver::{
    AI_KEYCHAIN_SERVICE, AiError, AiResolver, CommitMessageOptions, CommitMode, ConsentStore,
    DisabledReason, ExcludeReason, MemoryCredentialStore, PURPOSE_COMMIT_MESSAGE, ProviderConfig,
    ProviderKind, build_commit_request, collect_commit_context, untracked_files,
};
use common::{MockServer, TempDir, TestRepo, openai_envelope};

const VALID_DRAFT: &str = r#"{"subject":"feat: update staged content","body":"Generated from diff.","type":"feat","confidence":0.9}"#;

fn stage_file(repo: &TestRepo, path: &str, content: &str) {
    repo.write_file(path, content);
    repo.git_ok(&["add", "--", path]);
}

fn commit_file(repo: &TestRepo, path: &str, content: &str, message: &str) {
    stage_file(repo, path, content);
    repo.git_ok(&["commit", "-m", message]);
}

fn mock_config(server: &MockServer) -> ProviderConfig {
    ProviderConfig::new(ProviderKind::OpenAiCompatible, "mock-model")
        .with_base_url(format!("{}/v1", server.base_url()))
        .with_api_key_ref("mock-ref")
}

fn resolver_with_commit_consent(server: &MockServer, repo_key: &str) -> AiResolver {
    let config = mock_config(server);
    let credentials = Arc::new(MemoryCredentialStore::with_secret(
        AI_KEYCHAIN_SERVICE,
        "mock-ref",
        "sk-commit-context-secret",
    ));
    let mut consent = ConsentStore::in_memory();
    consent
        .grant_consent_for(repo_key, &config.provider_id(), PURPOSE_COMMIT_MESSAGE)
        .unwrap();
    AiResolver::new()
        .with_config(config)
        .with_credentials(credentials)
        .with_consent(consent)
}

fn valid_server() -> MockServer {
    MockServer::start_json(openai_envelope("mock-model", VALID_DRAFT))
}

#[test]
fn normal_mode_uses_only_staged_diff_and_never_leaks_unstaged_workspace() {
    let repo = TestRepo::init();
    commit_file(&repo, "a.txt", "a-base\n", "chore: init");
    commit_file(&repo, "b.txt", "b-base\n", "chore: add b");

    // 暂存 a.txt 的修改；b.txt 只在工作区改动、不暂存（含唯一标记）。
    stage_file(&repo, "a.txt", "a-base\nSTAGED_LINE_VISIBLE\n");
    repo.write_file("b.txt", "b-base\nUNSTAGED_DIRTY_SECRET_MUST_NOT_BE_SENT\n");

    let prepared = build_commit_request(
        repo.path(),
        CommitMode::Normal,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert_eq!(prepared.context.mode, CommitMode::Normal);
    assert_eq!(prepared.context.diff_base, None);
    assert_eq!(prepared.context.stats.files_changed, 1);
    assert!(prepared.user_prompt.contains("git diff --cached"));
    assert!(prepared.user_prompt.contains("STAGED_LINE_VISIBLE"));
    assert!(
        !prepared
            .user_prompt
            .contains("UNSTAGED_DIRTY_SECRET_MUST_NOT_BE_SENT"),
        "unstaged dirty content must never enter the prompt:\n{}",
        prepared.user_prompt
    );
    assert!(!prepared.context.diff_text.contains("b.txt"));

    // 同一文件同时有暂存与未暂存修改：只发送暂存版本。
    repo.write_file(
        "a.txt",
        "a-base\nSTAGED_LINE_VISIBLE\nUNSTAGED_SAME_FILE_SECRET\n",
    );
    let prepared_same = build_commit_request(
        repo.path(),
        CommitMode::Normal,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert!(prepared_same.user_prompt.contains("STAGED_LINE_VISIBLE"));
    assert!(
        !prepared_same
            .user_prompt
            .contains("UNSTAGED_SAME_FILE_SECRET")
    );
    assert_eq!(prepared_same.context.stats.files_changed, 1);

    let server = valid_server();
    let resolver = resolver_with_commit_consent(&server, "repo-normal");
    let draft = resolver
        .generate_commit_message(repo.path(), "repo-normal", CommitMode::Normal)
        .unwrap();
    assert_eq!(server.request_count(), 1);
    let requests = server.requests();
    let body = requests[0].body_text();
    assert!(!body.contains("UNSTAGED_DIRTY_SECRET_MUST_NOT_BE_SENT"));
    assert!(!body.contains("UNSTAGED_SAME_FILE_SECRET"));
    assert!(body.contains("STAGED_LINE_VISIBLE"));
    assert_eq!(requests[0].body_json()["temperature"].as_f64(), Some(0.0));
    assert_eq!(draft.tree_hash, prepared.tree_hash);
}

#[test]
fn dirty_workspace_without_staged_changes_disables_and_sends_no_request() {
    let repo = TestRepo::init();
    commit_file(&repo, "a.txt", "a-base\n", "chore: init");
    // 只有未暂存修改，没有暂存区内容。
    repo.write_file("a.txt", "a-base\nUNSTAGED_ONLY_SECRET\n");

    let context = collect_commit_context(
        repo.path(),
        CommitMode::Normal,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert!(context.is_empty_diff());
    assert!(!context.diff_text.contains("UNSTAGED_ONLY_SECRET"));

    let server = valid_server();
    let resolver = resolver_with_commit_consent(&server, "repo-dirty");
    let err = resolver
        .generate_commit_message(repo.path(), "repo-dirty", CommitMode::Normal)
        .unwrap_err();
    assert_eq!(err, AiError::Disabled(DisabledReason::EmptyDiff));
    assert_eq!(
        server.request_count(),
        0,
        "empty computed diff must not send any request"
    );
}

#[test]
fn untracked_files_are_listed_as_names_and_never_sent_as_diff() {
    let repo = TestRepo::init();
    commit_file(&repo, "a.txt", "a-base\n", "chore: init");
    stage_file(&repo, "a.txt", "a-base\nstaged-change\n");
    repo.write_file("notes/new-file.txt", "UNTRACKED_FILE_SECRET_CONTENT\n");

    let prepared = build_commit_request(
        repo.path(),
        CommitMode::Normal,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert_eq!(prepared.context.stats.files_changed, 1);
    assert_eq!(prepared.context.untracked_files, vec!["notes/new-file.txt"]);
    assert!(prepared.user_prompt.contains("先暂存再生成"));
    assert!(prepared.user_prompt.contains("notes/new-file.txt"));
    assert!(
        !prepared
            .user_prompt
            .contains("UNTRACKED_FILE_SECRET_CONTENT")
    );
    assert!(
        !prepared
            .context
            .diff_text
            .contains("UNTRACKED_FILE_SECRET_CONTENT")
    );

    // 仅未跟踪文件、无暂存 diff：禁用且不发请求。
    let repo2 = TestRepo::init();
    commit_file(&repo2, "a.txt", "a-base\n", "chore: init");
    repo2.write_file("only-untracked.txt", "ONLY_UNTRACKED_SECRET\n");
    assert_eq!(
        untracked_files(repo2.path()).unwrap(),
        vec!["only-untracked.txt"]
    );
    let server = valid_server();
    let resolver = resolver_with_commit_consent(&server, "repo-untracked");
    let err = resolver
        .generate_commit_message(repo2.path(), "repo-untracked", CommitMode::Normal)
        .unwrap_err();
    assert_eq!(err, AiError::Disabled(DisabledReason::EmptyDiff));
    assert_eq!(server.request_count(), 0);
}

#[test]
fn amend_mode_diffs_staged_index_against_head_parent_and_includes_original_message() {
    let repo = TestRepo::init();
    commit_file(&repo, "a.txt", "a1\n", "feat: first");
    commit_file(
        &repo,
        "b.txt",
        "b1-unique\n",
        "fix: second\n\n原提交正文 original-body",
    );
    stage_file(&repo, "c.txt", "c1-staged\n");

    let prepared = build_commit_request(
        repo.path(),
        CommitMode::Amend,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert_eq!(prepared.context.mode, CommitMode::Amend);
    assert_eq!(prepared.context.diff_base.as_deref(), Some("HEAD~1"));
    assert_eq!(prepared.context.stats.files_changed, 2);
    assert!(prepared.user_prompt.contains("b1-unique"));
    assert!(prepared.user_prompt.contains("c1-staged"));
    assert!(
        !prepared.user_prompt.contains("diff --git a/a.txt"),
        "unchanged commit-1 file must not appear"
    );
    assert!(prepared.user_prompt.contains("原提交信息（amend）"));
    assert!(prepared.user_prompt.contains("fix: second"));
    assert!(prepared.user_prompt.contains("原提交正文 original-body"));

    // amend 只包含已暂存内容，工作区里对已跟踪文件的未暂存修改不得进入上下文。
    repo.write_file("a.txt", "UNSTAGED_AMEND_SECRET\n");
    let prepared2 = build_commit_request(
        repo.path(),
        CommitMode::Amend,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert!(!prepared2.user_prompt.contains("UNSTAGED_AMEND_SECRET"));
}

#[test]
fn amend_root_commit_compares_against_empty_tree() {
    let repo = TestRepo::init();
    commit_file(&repo, "a.txt", "root-v1\n", "feat: root commit");
    stage_file(&repo, "a.txt", "root-v2\n");

    let prepared = build_commit_request(
        repo.path(),
        CommitMode::Amend,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert_eq!(
        prepared.context.diff_base.as_deref(),
        Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904"),
        "root amend must compare index against the empty tree"
    );
    assert_eq!(prepared.context.stats.files_changed, 1);
    assert!(prepared.user_prompt.contains("+root-v2"));
    assert!(
        !prepared.user_prompt.contains("-root-v1"),
        "empty-tree comparison should show the whole file as new"
    );
    assert!(prepared.user_prompt.contains("feat: root commit"));
}

#[test]
fn amend_merge_commit_uses_first_parent_head_caret_1() {
    let repo = TestRepo::init();
    commit_file(&repo, "a.txt", "a-base\n", "chore: base");
    repo.git_ok(&["checkout", "-b", "feature"]);
    commit_file(
        &repo,
        "f.txt",
        "feature-only-content\n",
        "feat: feature file",
    );
    repo.git_ok(&["checkout", "main"]);
    commit_file(&repo, "m.txt", "main-only-content\n", "feat: main file");
    let merge_output = repo.run_git(&["merge", "--no-ff", "-m", "merge: feature", "feature"]);
    assert!(
        merge_output.status.success(),
        "merge failed: {}",
        String::from_utf8_lossy(&merge_output.stderr)
    );
    // merge commit 有两个父提交。
    let parents = repo.git_ok(&["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(parents.split_whitespace().count(), 3);

    let prepared = build_commit_request(
        repo.path(),
        CommitMode::Amend,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert_eq!(prepared.context.diff_base.as_deref(), Some("HEAD^1"));
    assert!(prepared.user_prompt.contains("feature-only-content"));
    assert!(!prepared.user_prompt.contains("diff --git a/m.txt"));
    assert!(prepared.user_prompt.contains("merge: feature"));
    assert_eq!(prepared.context.stats.files_changed, 1);
}

#[test]
fn commit_all_mode_uses_git_diff_head_and_normal_is_disabled_for_unstaged_only() {
    let repo = TestRepo::init();
    commit_file(&repo, "a.txt", "a1\n", "chore: init");
    // 已跟踪文件未暂存修改 + 未跟踪文件。
    repo.write_file("a.txt", "a1\nTRACKED_UNSTAGED_VISIBLE\n");
    repo.write_file("u.txt", "UNTRACKED_NOT_IN_DIFF\n");

    // 普通提交：算出的 diff 为空 → 禁用且 0 请求。
    let server = valid_server();
    let resolver = resolver_with_commit_consent(&server, "repo-all");
    let err = resolver
        .generate_commit_message(repo.path(), "repo-all", CommitMode::Normal)
        .unwrap_err();
    assert_eq!(err, AiError::Disabled(DisabledReason::EmptyDiff));
    assert_eq!(server.request_count(), 0);

    // commit -a 等价：git diff HEAD 包含已跟踪未暂存修改，不含未跟踪文件内容。
    let prepared = build_commit_request(
        repo.path(),
        CommitMode::All,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert_eq!(prepared.context.mode, CommitMode::All);
    assert_eq!(prepared.context.diff_base.as_deref(), Some("HEAD"));
    assert!(prepared.user_prompt.contains("git diff HEAD"));
    assert!(prepared.user_prompt.contains("TRACKED_UNSTAGED_VISIBLE"));
    assert!(!prepared.user_prompt.contains("UNTRACKED_NOT_IN_DIFF"));
    assert!(prepared.user_prompt.contains("u.txt"));
    assert_eq!(prepared.context.stats.files_changed, 1);

    let outcome = resolver
        .generate_commit_message(repo.path(), "repo-all", CommitMode::All)
        .unwrap();
    assert_eq!(server.request_count(), 1);
    assert_eq!(outcome.tree_hash, prepared.tree_hash);
}

#[test]
fn pure_message_amend_of_empty_commit_has_empty_computed_diff_and_is_disabled() {
    let repo = TestRepo::init();
    commit_file(&repo, "a.txt", "a1\n", "chore: root");
    repo.git_ok(&["commit", "--allow-empty", "-m", "chore: empty commit"]);
    // 空提交的树与父提交相同：amend 消息时 git diff --cached HEAD~1 为空。
    let context = collect_commit_context(
        repo.path(),
        CommitMode::Amend,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert!(context.is_empty_diff());
    assert_eq!(
        context.original_message.as_deref(),
        Some("chore: empty commit")
    );

    let server = valid_server();
    let resolver = resolver_with_commit_consent(&server, "repo-empty-amend");
    let err = resolver
        .generate_commit_message(repo.path(), "repo-empty-amend", CommitMode::Amend)
        .unwrap_err();
    assert_eq!(err, AiError::Disabled(DisabledReason::EmptyDiff));
    assert_eq!(server.request_count(), 0);
}

#[test]
fn lockfile_binary_and_generated_files_are_excluded_but_counted_in_stats() {
    let repo = TestRepo::init();
    commit_file(
        &repo,
        "src/ok.rs",
        "pub fn v() -> i32 { 1 }\n",
        "chore: init",
    );
    repo.write_file("Cargo.lock", "LOCKFILE_SECRET_CONTENT\n");
    stage_file(&repo, "src/ok.rs", "pub fn v() -> i32 { 2 }\n");
    stage_file(
        &repo,
        "dist/bundle.min.js",
        "console.log('GENERATED_SECRET');\n",
    );
    stage_file(&repo, "web/app.min.js", "GENERATED_JS_SECRET\n");
    stage_file(&repo, "api/schema.generated.ts", "GENERATED_TS_SECRET\n");
    fs::write(
        repo.path().join("logo.png"),
        b"\x89PNG\r\n\x1a\nBINARY_PNG_SECRET",
    )
    .unwrap();
    repo.git_ok(&["add", "--", "logo.png"]);
    fs::create_dir_all(repo.path().join("assets")).unwrap();
    fs::write(
        repo.path().join("assets/blob.dat"),
        b"\x00\x01BINARY_NUL_SECRET\x00",
    )
    .unwrap();
    repo.git_ok(&["add", "--", "assets/blob.dat"]);
    repo.git_ok(&["add", "--", "Cargo.lock"]);

    let prepared = build_commit_request(
        repo.path(),
        CommitMode::Normal,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert_eq!(
        prepared.context.stats.files_changed, 7,
        "stats must still count excluded files"
    );
    let excluded: Vec<(&str, ExcludeReason)> = prepared
        .context
        .excluded_files
        .iter()
        .map(|file| (file.path.as_str(), file.reason))
        .collect();
    assert!(excluded.contains(&("Cargo.lock", ExcludeReason::Lockfile)));
    assert!(excluded.contains(&("logo.png", ExcludeReason::Binary)));
    assert!(excluded.contains(&("assets/blob.dat", ExcludeReason::Binary)));
    assert!(excluded.contains(&("dist/bundle.min.js", ExcludeReason::Generated)));
    assert!(excluded.contains(&("web/app.min.js", ExcludeReason::Generated)));
    assert!(excluded.contains(&("api/schema.generated.ts", ExcludeReason::Generated)));
    assert_eq!(prepared.context.stats.files_changed, 1 + excluded.len());

    let prompt = &prepared.user_prompt;
    assert!(prompt.contains("pub fn v() -> i32 { 2 }"));
    for secret in [
        "LOCKFILE_SECRET_CONTENT",
        "BINARY_PNG_SECRET",
        "BINARY_NUL_SECRET",
        "GENERATED_SECRET",
        "GENERATED_JS_SECRET",
        "GENERATED_TS_SECRET",
    ] {
        assert!(
            !prompt.contains(secret),
            "excluded file content leaked: {secret}"
        );
    }
    assert!(prompt.contains("已排除文件"));
    assert!(prompt.contains("Cargo.lock"));
}

#[test]
fn oversized_diff_is_truncated_with_explicit_declaration_and_hard_budget() {
    let repo = TestRepo::init();
    commit_file(&repo, "big.txt", "seed\n", "chore: init");
    let mut big = String::new();
    for index in 0..6000 {
        big.push_str(&format!(
            "line-{index:05}-abcdefghijklmnopqrstuvwxyz-0123456789\n"
        ));
    }
    assert!(big.len() > 200 * 1024, "fixture must exceed 200KB");
    stage_file(&repo, "big.txt", &big);

    let options = CommitMessageOptions::default();
    let prepared = build_commit_request(repo.path(), CommitMode::Normal, &options).unwrap();
    assert!(prepared.context.truncated);
    assert!(
        prepared.user_prompt.contains("已截断"),
        "prompt must explicitly declare truncation"
    );
    assert!(
        prepared.context.diff_text.len() + prepared.context.stat_text.len() <= 200 * 1024,
        "stat + diff must stay within 200KB"
    );
    assert!(
        prepared.user_prompt.len() <= 200 * 1024,
        "full user prompt must stay within 200KB, got {}",
        prepared.user_prompt.len()
    );
    assert!(prepared.byte_len <= 200 * 1024);
    assert!(prepared.user_prompt.contains("line-00000"));
    assert!(!prepared.user_prompt.contains("line-05999"));

    // 更小的可配置上限同样生效。
    let tiny = CommitMessageOptions::default().with_max_context_bytes(4096);
    let prepared_tiny = build_commit_request(repo.path(), CommitMode::Normal, &tiny).unwrap();
    assert!(prepared_tiny.context.truncated);
    assert!(prepared_tiny.user_prompt.len() <= 4096);
    assert!(prepared_tiny.user_prompt.contains("已截断"));
}

#[test]
fn style_detection_learns_conventional_and_chinese_histories_into_prompt() {
    // conventional 英文历史
    let repo = TestRepo::init();
    for (index, message) in [
        "feat: add parser",
        "fix: handle empty input",
        "docs: update readme",
        "refactor: split module",
        "test: cover parser",
        "chore: bump version",
    ]
    .iter()
    .enumerate()
    {
        stage_file(&repo, &format!("src/file{index}.rs"), "content\n");
        repo.git_ok(&["commit", "-m", message]);
    }
    stage_file(&repo, "src/staged.rs", "staged\n");
    let prepared = build_commit_request(
        repo.path(),
        CommitMode::Normal,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert!(prepared.context.style.uses_conventional_commits);
    assert_eq!(prepared.context.style.subject_limit, 50);
    assert_eq!(prepared.context.style.recent_subjects.len(), 6);
    assert!(prepared.user_prompt.contains("conventional commits: 是"));
    assert!(prepared.user_prompt.contains("语言：英文"));
    assert!(prepared.user_prompt.contains("subject 长度上限：50 字符"));
    assert!(prepared.user_prompt.contains("1. chore: bump version"));
    assert!(prepared.user_prompt.contains("feat: add parser"));
    assert!(prepared.system_prompt.contains("不得编造 issue"));

    // 中文历史
    let repo_cn = TestRepo::init();
    for (index, message) in [
        "修复登录问题",
        "更新配置文档",
        "优化启动速度",
        "调整日志格式",
        "补充单元测试",
        "重构配置加载",
    ]
    .iter()
    .enumerate()
    {
        stage_file(&repo_cn, &format!("src/cn{index}.rs"), "content\n");
        repo_cn.git_ok(&["commit", "-m", message]);
    }
    stage_file(&repo_cn, "src/staged.rs", "staged\n");
    let prepared_cn = build_commit_request(
        repo_cn.path(),
        CommitMode::Normal,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert!(!prepared_cn.context.style.uses_conventional_commits);
    assert_eq!(
        prepared_cn.context.style.language,
        ai_resolver::CommitLanguage::Chinese
    );
    assert_eq!(prepared_cn.context.style.subject_limit, 50);
    assert!(prepared_cn.user_prompt.contains("conventional commits: 否"));
    assert!(prepared_cn.user_prompt.contains("语言：中文"));
    assert!(prepared_cn.user_prompt.contains("修复登录问题"));

    // 历史主题普遍 >50 字符 → 72 上限；最近提交条数夹在 5–10。
    let long_subjects: Vec<String> = (0..12)
        .map(|index| {
            format!(
                "feat: append a deliberately long commit subject number {index} exceeding fifty chars"
            )
        })
        .collect();
    let style = ai_resolver::detect_repo_style(&long_subjects);
    assert_eq!(style.subject_limit, 72);
    assert_eq!(style.recent_subjects.len(), 10);
    let options = CommitMessageOptions::default().with_recent_commits(5);
    assert_eq!(options.recent_commits, 5);
    let options = CommitMessageOptions::default().with_recent_commits(99);
    assert_eq!(options.recent_commits, 10);
}

#[test]
fn commit_context_is_redacted_before_sending() {
    let repo = TestRepo::init();
    commit_file(&repo, "config.env", "base\n", "chore: init");
    stage_file(
        &repo,
        "config.env",
        concat!(
            "db_url = \"https://alice:hunter2@db.internal/app\"\n",
            "header = \"Authorization: Bearer ghp_secretToken1234567890abcdef\"\n",
            "api_key = \"sk-proj-secret123456789xyz\"\n",
        ),
    );
    let prepared = build_commit_request(
        repo.path(),
        CommitMode::Normal,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert!(prepared.context.redaction_applied);
    for secret in [
        "hunter2",
        "ghp_secretToken1234567890abcdef",
        "sk-proj-secret123456789xyz",
    ] {
        assert!(
            !prepared.user_prompt.contains(secret),
            "secret leaked: {secret}"
        );
    }
    assert!(prepared.user_prompt.contains("<redacted>"));

    // 临时目录仅用于验证 TestRepo 清理不依赖它。
    let _ = TempDir::new("commit-context-noop");
}

#[test]
fn tree_hash_changes_when_index_changes() {
    let repo = TestRepo::init();
    commit_file(&repo, "a.txt", "a1\n", "chore: init");
    stage_file(&repo, "a.txt", "a2\n");
    let first = ai_resolver::current_index_tree_hash(repo.path()).unwrap();
    let context = collect_commit_context(
        repo.path(),
        CommitMode::Normal,
        &CommitMessageOptions::default(),
    )
    .unwrap();
    assert_eq!(context.tree_hash, first);
    assert!(!context.tree_hash.is_empty());
    // 再暂存一个新文件后树哈希变化。
    stage_file(&repo, "b.txt", "b1\n");
    let second = ai_resolver::current_index_tree_hash(repo.path()).unwrap();
    assert_ne!(first, second);
    // 未暂存的工作区修改不改变暂存区树哈希。
    repo.write_file("a.txt", "unstaged\n");
    let third = ai_resolver::current_index_tree_hash(repo.path()).unwrap();
    assert_eq!(second, third);
    // 临时文件内容可正常读取（确认 fixture 未被意外清理）。
    assert_eq!(
        fs::read_to_string(repo.path().join("b.txt")).unwrap(),
        "b1\n"
    );
}

#[test]
fn amend_root_commit_on_sha256_repo_uses_sha256_empty_tree() {
    let dir = TempDir::new("sha256");
    let path = dir.path();
    let output = std::process::Command::new("git")
        .current_dir(path)
        .args(["init", "-b", "main", "--object-format=sha256"])
        .output()
        .unwrap();
    // 旧 git 不支持 --object-format=sha256 时跳过该分支验证。
    if !output.status.success() {
        return;
    }
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(path)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["config", "user.name", "Bosk Test"]);
    run(&["config", "user.email", "bosk@example.test"]);
    run(&["config", "commit.gpgsign", "false"]);
    fs::write(path.join("a.txt"), "sha256-root\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-m", "feat: sha256 root"]);
    fs::write(path.join("a.txt"), "sha256-root-v2\n").unwrap();
    run(&["add", "-A"]);
    let prepared =
        build_commit_request(path, CommitMode::Amend, &CommitMessageOptions::default()).unwrap();
    assert_eq!(
        prepared.context.diff_base.as_deref(),
        Some("6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321")
    );
    assert!(prepared.user_prompt.contains("+sha256-root-v2"));
}
