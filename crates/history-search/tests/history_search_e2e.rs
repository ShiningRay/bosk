//! 真实 git 临时仓库端到端测试：
//! 作者/路径/消息/-S/-G、组合条件、regex 错误、limit 截断、取消、空仓库、
//! 错误分类、精确 argv 与 task-scheduler 后台集成。

mod common;

use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::{TempDir, TestRepo};
use history_search::{
    CancelToken, CollectedSearch, Pickaxe, SearchErrorKind, SearchHit, SearchOptions,
    SearchOutcome, SearchQuery, search_argv, search_repo, search_repo_collect,
    search_repo_collect_with, search_repo_with,
};
use task_scheduler::{Outcome, Priority, Scheduler};

struct Fixture {
    repo: TestRepo,
    c1: String,
    c2: String,
    c3: String,
    c4: String,
    c5: String,
    b1: String,
}

const BASE_TS: i64 = 1_700_000_000;

fn build_fixture() -> Fixture {
    let repo = TestRepo::new();
    let c1 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add parser module",
        &[(
            "src/parser.rs",
            Some("pub fn parse_input() {}\nconst TOKEN: &str = \"ALPHA_MARKER\";\n"),
        )],
    );
    let c2 = repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 60,
        "fix: handle empty input",
        &[
            (
                "src/parser.rs",
                Some(
                    "pub fn parse_input() {}\n// guard: EMPTY_INPUT\nconst TOKEN: &str = \"ALPHA_MARKER\";\n",
                ),
            ),
            ("docs/notes.md", Some("parser notes\nEMPTY_INPUT guard\n")),
        ],
    );
    let c3 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS + 120,
        "docs: update readme [draft]",
        &[("README.md", Some("Bosk history search demo\n"))],
    );
    // 从 C3 分叉一个未合入 main 的特性分支提交：用于 --all 断言。
    repo.checkout_new_branch("feature/extra");
    let b1 = repo.commit(
        ("Dana Lee", "dana@example.com"),
        BASE_TS + 180,
        "feat: experimental branch work",
        &[("feature/extra.txt", Some("BRANCH_ONLY_MARKER\n"))],
    );
    repo.checkout("main");
    let c4 = repo.commit(
        ("Carol Diaz", "carol@example.com"),
        BASE_TS + 240,
        "feat: add search ui",
        &[
            (
                "README.md",
                Some("Bosk history search demo\nsearch panel\n"),
            ),
            (
                "src/search.rs",
                Some("pub fn search_history() {\n    let _ = \"pickaxe_target\";\n}\n"),
            ),
            ("docs/with space.md", Some("spaced path content\n")),
        ],
    );
    let c5 = repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 300,
        "refactor: drop legacy token",
        &[
            (
                "src/parser.rs",
                Some("pub fn parse_input() {}\n// guard: EMPTY_INPUT\n"),
            ),
            ("docs/notes.md", Some("parser notes\n")),
        ],
    );
    Fixture {
        repo,
        c1,
        c2,
        c3,
        c4,
        c5,
        b1,
    }
}

fn collect(repo: &Fixture, query: &SearchQuery) -> CollectedSearch {
    let token = CancelToken::new();
    let collected = search_repo_collect(repo.repo.path(), query, &token).expect("search succeeds");
    assert!(
        matches!(collected.outcome, SearchOutcome::Completed(_)),
        "expected Completed, got {:?}",
        collected.outcome
    );
    assert_eq!(
        collected.hits.len(),
        collected.outcome.summary().total_returned
    );
    collected
}

fn hit_oids(hits: &[SearchHit]) -> Vec<&str> {
    hits.iter().map(|hit| hit.oid.as_str()).collect()
}

#[test]
fn author_and_message_conditions_match_expected_commits() {
    let fx = build_fixture();

    let alice = collect(&fx, &SearchQuery::new().author("Alice").limit(50));
    assert_eq!(hit_oids(&alice.hits), vec![fx.c3.as_str(), fx.c1.as_str()]);
    assert!(!alice.outcome.summary().truncated);
    assert_eq!(alice.hits[1].author, "Alice Zhang");
    assert_eq!(alice.hits[1].email, "alice@example.com");
    assert!(
        alice.hits[1].date.starts_with("2023-11-14T22:13:20"),
        "unexpected ISO date: {}",
        alice.hits[1].date
    );
    assert_eq!(alice.hits[1].subject, "feat: add parser module");

    // regex 开关：regex=true 时 ^ 锚点生效；regex=false 按字面量匹配。
    let alice_anchor = collect(
        &fx,
        &SearchQuery::new().author("^Alice").regex(true).limit(50),
    );
    assert_eq!(
        hit_oids(&alice_anchor.hits),
        vec![fx.c3.as_str(), fx.c1.as_str()]
    );
    let alice_anchor_literal = collect(
        &fx,
        &SearchQuery::new().author("^Alice").regex(false).limit(50),
    );
    assert!(alice_anchor_literal.hits.is_empty());

    let feat = collect(&fx, &SearchQuery::new().message("feat").limit(50));
    assert_eq!(hit_oids(&feat.hits), vec![fx.c4.as_str(), fx.c1.as_str()]);

    let feat_regex = collect(
        &fx,
        &SearchQuery::new().message("^feat:").regex(true).limit(50),
    );
    assert_eq!(
        hit_oids(&feat_regex.hits),
        vec![fx.c4.as_str(), fx.c1.as_str()]
    );
    let feat_regex_literal = collect(
        &fx,
        &SearchQuery::new().message("^feat:").regex(false).limit(50),
    );
    assert!(feat_regex_literal.hits.is_empty());

    let empty_input = collect(&fx, &SearchQuery::new().message("empty input").limit(50));
    assert_eq!(hit_oids(&empty_input.hits), vec![fx.c2.as_str()]);
}

#[test]
fn path_filters_match_files_and_combinations() {
    let fx = build_fixture();

    let parser = collect(&fx, &SearchQuery::new().path("src/parser.rs").limit(50));
    assert_eq!(
        hit_oids(&parser.hits),
        vec![fx.c5.as_str(), fx.c2.as_str(), fx.c1.as_str()]
    );

    let multi = collect(
        &fx,
        &SearchQuery::new()
            .paths(["README.md", "docs/notes.md"])
            .limit(50),
    );
    assert_eq!(
        hit_oids(&multi.hits),
        vec![
            fx.c5.as_str(),
            fx.c4.as_str(),
            fx.c3.as_str(),
            fx.c2.as_str()
        ]
    );

    let spaced = collect(
        &fx,
        &SearchQuery::new().path("docs/with space.md").limit(50),
    );
    assert_eq!(hit_oids(&spaced.hits), vec![fx.c4.as_str()]);

    let missing = collect(&fx, &SearchQuery::new().path("no/such/file").limit(50));
    assert!(missing.hits.is_empty());
    assert_eq!(missing.outcome.summary().total_returned, 0);
    assert!(!missing.outcome.summary().truncated);
}

#[test]
fn pickaxe_s_and_g_match_content_changes() {
    let fx = build_fixture();

    // -S 按“出现次数变化”匹配：ALPHA_MARKER 在 C1 加入、C5 删除；
    // C2 改了同一文件但出现次数不变（1 → 1），因此不命中。
    let s_alpha = collect(&fx, &SearchQuery::new().pickaxe_s("ALPHA_MARKER").limit(50));
    assert_eq!(
        hit_oids(&s_alpha.hits),
        vec![fx.c5.as_str(), fx.c1.as_str()]
    );

    let s_empty = collect(&fx, &SearchQuery::new().pickaxe_s("EMPTY_INPUT").limit(50));
    assert_eq!(
        hit_oids(&s_empty.hits),
        vec![fx.c5.as_str(), fx.c2.as_str()]
    );

    let s_fn = collect(
        &fx,
        &SearchQuery::new()
            .pickaxe(Pickaxe::S("fn parse_input() {}".to_owned()))
            .limit(50),
    );
    assert_eq!(hit_oids(&s_fn.hits), vec![fx.c1.as_str()]);

    // -G 匹配 diff 新增/删除行中的正则。
    let g_target = collect(
        &fx,
        &SearchQuery::new().pickaxe_g("pickaxe_target").limit(50),
    );
    assert_eq!(hit_oids(&g_target.hits), vec![fx.c4.as_str()]);

    let g_alpha = collect(&fx, &SearchQuery::new().pickaxe_g("ALPHA_MARKER").limit(50));
    assert_eq!(
        hit_oids(&g_alpha.hits),
        vec![fx.c5.as_str(), fx.c1.as_str()]
    );

    let g_empty = collect(&fx, &SearchQuery::new().pickaxe_g("EMPTY_INPUT").limit(50));
    assert_eq!(
        hit_oids(&g_empty.hits),
        vec![fx.c5.as_str(), fx.c2.as_str()]
    );

    // -G 交替正则；main 只命中 C4，--all 额外命中分支提交 B1。
    let g_main = collect(
        &fx,
        &SearchQuery::new()
            .pickaxe_g("pickaxe_target|BRANCH_ONLY_MARKER")
            .limit(50),
    );
    assert_eq!(hit_oids(&g_main.hits), vec![fx.c4.as_str()]);
    let g_all = collect(
        &fx,
        &SearchQuery::new()
            .pickaxe_g("pickaxe_target|BRANCH_ONLY_MARKER")
            .all_refs(true)
            .limit(50),
    );
    assert_eq!(hit_oids(&g_all.hits), vec![fx.c4.as_str(), fx.b1.as_str()]);
}

#[test]
fn combined_filters_intersect_and_empty_results_are_ok() {
    let fx = build_fixture();

    let bob_parser = collect(
        &fx,
        &SearchQuery::new()
            .author("Bob")
            .path("src/parser.rs")
            .limit(50),
    );
    assert_eq!(
        hit_oids(&bob_parser.hits),
        vec![fx.c5.as_str(), fx.c2.as_str()]
    );

    let alice_parser = collect(
        &fx,
        &SearchQuery::new()
            .author("Alice")
            .path("src/parser.rs")
            .limit(50),
    );
    assert_eq!(hit_oids(&alice_parser.hits), vec![fx.c1.as_str()]);

    let feat_readme = collect(
        &fx,
        &SearchQuery::new()
            .message("feat")
            .path("README.md")
            .limit(50),
    );
    assert_eq!(hit_oids(&feat_readme.hits), vec![fx.c4.as_str()]);

    let pickaxe_author = collect(
        &fx,
        &SearchQuery::new()
            .pickaxe_s("ALPHA_MARKER")
            .author("Bob")
            .limit(50),
    );
    assert_eq!(hit_oids(&pickaxe_author.hits), vec![fx.c5.as_str()]);

    // 组合条件不相交 → 空结果（不是错误）。
    let empty = collect(
        &fx,
        &SearchQuery::new()
            .pickaxe_g("ALPHA_MARKER")
            .path("docs/notes.md")
            .limit(50),
    );
    assert!(empty.hits.is_empty());
    assert!(!empty.outcome.summary().truncated);

    let nobody = collect(&fx, &SearchQuery::new().author("Nobody").limit(50));
    assert!(nobody.hits.is_empty());

    // 流式回调：每条命中调用一次，计数与 summary 一致。
    let seen = AtomicUsize::new(0);
    let token = CancelToken::new();
    let outcome = search_repo(
        fx.repo.path(),
        &SearchQuery::new().message("feat").limit(50),
        &token,
        |_hit| {
            seen.fetch_add(1, Ordering::SeqCst);
        },
    )
    .expect("callback search succeeds");
    assert_eq!(seen.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.summary().total_returned, 2);
}

#[test]
fn all_refs_controls_branch_visibility() {
    let fx = build_fixture();

    let dana_default = collect(&fx, &SearchQuery::new().author("Dana").limit(50));
    assert!(dana_default.hits.is_empty());

    let dana_all = collect(
        &fx,
        &SearchQuery::new().author("Dana").all_refs(true).limit(50),
    );
    assert_eq!(hit_oids(&dana_all.hits), vec![fx.b1.as_str()]);
    assert_eq!(dana_all.hits[0].author, "Dana Lee");
    assert_eq!(dana_all.hits[0].email, "dana@example.com");

    let experimental_all = collect(
        &fx,
        &SearchQuery::new()
            .message("experimental")
            .all_refs(true)
            .limit(50),
    );
    assert_eq!(hit_oids(&experimental_all.hits), vec![fx.b1.as_str()]);

    // 不加 --all 时只看到 main 上 5 个提交；加 --all 看到 6 个。
    let all_paths = SearchQuery::new()
        .paths([
            "src/parser.rs",
            "README.md",
            "docs/notes.md",
            "feature/extra.txt",
        ])
        .limit(50);
    let main_only = collect(&fx, &all_paths);
    assert_eq!(main_only.hits.len(), 5);
    let with_all = collect(&fx, &all_paths.clone().all_refs(true));
    assert_eq!(with_all.hits.len(), 6);
}

#[test]
fn limit_truncates_and_reports_more_results() {
    let fx = build_fixture();
    let base = SearchQuery::new()
        .paths(["src/parser.rs", "README.md", "docs/notes.md"])
        .limit(2);

    let limited = collect(&fx, &base);
    assert_eq!(
        hit_oids(&limited.hits),
        vec![fx.c5.as_str(), fx.c4.as_str()]
    );
    assert_eq!(limited.outcome.summary().total_returned, 2);
    assert!(limited.outcome.summary().truncated);

    let one = collect(
        &fx,
        &SearchQuery::new()
            .paths(["src/parser.rs", "README.md", "docs/notes.md"])
            .limit(1),
    );
    assert_eq!(hit_oids(&one.hits), vec![fx.c5.as_str()]);
    assert!(one.outcome.summary().truncated);

    // 恰好等于 limit：不应误报 truncated（多取一条判定）。
    let exact = collect(
        &fx,
        &SearchQuery::new()
            .paths(["src/parser.rs", "README.md", "docs/notes.md"])
            .limit(5),
    );
    assert_eq!(exact.hits.len(), 5);
    assert!(!exact.outcome.summary().truncated);

    let over = collect(
        &fx,
        &SearchQuery::new()
            .paths(["src/parser.rs", "README.md", "docs/notes.md"])
            .limit(10),
    );
    assert_eq!(over.hits.len(), 5);
    assert!(!over.outcome.summary().truncated);

    // 回调次数不超过 limit。
    let calls = AtomicUsize::new(0);
    let token = CancelToken::new();
    let outcome = search_repo(
        fx.repo.path(),
        &SearchQuery::new()
            .paths(["src/parser.rs", "README.md", "docs/notes.md"])
            .limit(3),
        &token,
        |_hit| {
            calls.fetch_add(1, Ordering::SeqCst);
        },
    )
    .expect("limited callback search succeeds");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(outcome.summary().total_returned, 3);
    assert!(outcome.summary().truncated);
}

#[test]
fn invalid_regex_is_classified_and_literal_brackets_are_safe() {
    let fx = build_fixture();
    let token = CancelToken::new();
    let calls = AtomicUsize::new(0);

    let err = search_repo(
        fx.repo.path(),
        &SearchQuery::new().message("[").regex(true).limit(50),
        &token,
        |_hit| {
            calls.fetch_add(1, Ordering::SeqCst);
        },
    )
    .expect_err("invalid --grep regex must fail");
    assert_eq!(err.kind, SearchErrorKind::InvalidRegex, "{err:?}");
    // 正则错误文案跨平台不同：Linux/glibc `Invalid regular expression`，
    // macOS/BSD `brackets ([ ]) not balanced` 等；只断言携带了正则相关 stderr。
    assert!(
        err.stderr.as_deref().is_some_and(|stderr| {
            let lower = stderr.to_ascii_lowercase();
            lower.contains("invalid regular expression")
                || lower.contains("not balanced")
                || lower.contains("invalid regex")
                || lower.contains("command line")
                || lower.contains("header")
        }),
        "stderr should carry git regex error: {err:?}"
    );

    let err = search_repo_collect(
        fx.repo.path(),
        &SearchQuery::new().author("[").regex(true).limit(50),
        &token,
    )
    .expect_err("invalid --author regex must fail");
    assert_eq!(err.kind, SearchErrorKind::InvalidRegex, "{err:?}");

    let err = search_repo_collect(
        fx.repo.path(),
        &SearchQuery::new().pickaxe_g("[").limit(50),
        &token,
    )
    .expect_err("invalid -G regex must fail");
    assert_eq!(err.kind, SearchErrorKind::InvalidRegex, "{err:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // regex=false 时字面量 "[" 不触发正则错误（C3 标题含 "[draft]"）。
    let literal = collect(&fx, &SearchQuery::new().message("[").regex(false).limit(50));
    assert_eq!(hit_oids(&literal.hits), vec![fx.c3.as_str()]);
    let literal_author = collect(&fx, &SearchQuery::new().author("[").regex(false).limit(50));
    assert!(literal_author.hits.is_empty());
    // 字面量特殊字符 "[draft]" 正常命中。
    let draft = collect(
        &fx,
        &SearchQuery::new().message("[draft]").regex(false).limit(50),
    );
    assert_eq!(hit_oids(&draft.hits), vec![fx.c3.as_str()]);
    let draft_regex = collect(
        &fx,
        &SearchQuery::new()
            .message(r"\[draft\]")
            .regex(true)
            .limit(50),
    );
    assert_eq!(hit_oids(&draft_regex.hits), vec![fx.c3.as_str()]);
}

#[test]
fn invalid_query_is_rejected_before_spawn() {
    let fx = build_fixture();
    let token = CancelToken::new();
    let cases = [
        (SearchQuery::new(), "empty query"),
        (SearchQuery::new().author("Alice").limit(0), "limit 0"),
        (
            SearchQuery::new().author("Alice").limit(usize::MAX),
            "limit usize::MAX",
        ),
        (SearchQuery::new().author(""), "empty author"),
        (SearchQuery::new().message(""), "empty message"),
        (SearchQuery::new().pickaxe_s(""), "empty pickaxe"),
        (SearchQuery::new().path(""), "empty path"),
        (SearchQuery::new().message("a\0b"), "NUL message"),
        (SearchQuery::new().path("a\0b"), "NUL path"),
        (SearchQuery::new().pickaxe_g("a\0b"), "NUL pickaxe"),
    ];
    for (query, label) in cases {
        let err = search_repo_collect(fx.repo.path(), &query, &token)
            .expect_err(&format!("{label} must be rejected"));
        assert_eq!(err.kind, SearchErrorKind::InvalidQuery, "{label}: {err:?}");
        assert!(search_argv(&query).is_err(), "{label}: argv must fail");
    }
}

#[test]
fn repository_and_executable_errors_are_classified() {
    let token = CancelToken::new();

    // 非仓库目录。
    let non_repo = TempDir::new("nonrepo");
    let err = search_repo_collect(non_repo.path(), &SearchQuery::new().author("Alice"), &token)
        .expect_err("non-repo dir must fail");
    assert_eq!(err.kind, SearchErrorKind::NotARepository, "{err:?}");
    assert!(err.stderr.is_some());

    // 不存在的路径。
    let missing = non_repo.path().join("does-not-exist");
    let err = search_repo_collect(&missing, &SearchQuery::new().author("Alice"), &token)
        .expect_err("missing repo path must fail");
    assert_eq!(err.kind, SearchErrorKind::NotARepository, "{err:?}");

    // 空仓库（尚无提交）→ 正常完成、0 条结果。
    let empty_repo = TestRepo::new();
    let collected = search_repo_collect(
        empty_repo.path(),
        &SearchQuery::new().author("Alice"),
        &token,
    )
    .expect("empty repository should yield empty result");
    assert!(collected.hits.is_empty());
    assert!(matches!(collected.outcome, SearchOutcome::Completed(_)));
    assert_eq!(collected.outcome.summary().total_returned, 0);
    assert!(!collected.outcome.summary().truncated);

    // 空仓库 + --all：git 自身 exit 0 无输出。
    let collected = search_repo_collect(
        empty_repo.path(),
        &SearchQuery::new().author("Alice").all_refs(true),
        &token,
    )
    .expect("empty repository --all should yield empty result");
    assert!(collected.hits.is_empty());

    // git 可执行文件不存在。
    let fx = build_fixture();
    let options = SearchOptions {
        git_binary: "bosk-definitely-missing-git-binary".to_owned(),
        ..SearchOptions::default()
    };
    let err = search_repo_collect_with(
        fx.repo.path(),
        &SearchQuery::new().author("Alice"),
        &options,
        &token,
    )
    .expect_err("missing git binary must fail");
    assert_eq!(err.kind, SearchErrorKind::GitNotFound, "{err:?}");

    // git 进程运行失败（真实仓库的提交对象损坏）→ ProcessFailed。
    let broken = TestRepo::new();
    let oid = broken.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: ok",
        &[("a.txt", Some("content\n"))],
    );
    let object_path = broken
        .path()
        .join(".git")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    make_writable(&object_path);
    fs::write(&object_path, b"not a zlib stream").expect("corrupt loose object");
    let err = search_repo_collect(broken.path(), &SearchQuery::new().author("Alice"), &token)
        .expect_err("corrupt object must fail");
    assert_eq!(err.kind, SearchErrorKind::ProcessFailed, "{err:?}");
    assert!(err.stderr.is_some());
}

#[test]
fn pre_cancelled_token_returns_cancelled_without_spawning() {
    let fx = build_fixture();
    let token = CancelToken::new();
    token.cancel();
    let calls = AtomicUsize::new(0);
    // git_binary 不存在：若真的尝试 spawn 会得到 GitNotFound；预先取消则
    // 直接返回 Cancelled，证明没有启动子进程。
    let options = SearchOptions {
        git_binary: "bosk-definitely-missing-git-binary".to_owned(),
        ..SearchOptions::default()
    };
    let outcome = search_repo_with(
        fx.repo.path(),
        &SearchQuery::new().author("Alice"),
        &options,
        &token,
        |_hit| {
            calls.fetch_add(1, Ordering::SeqCst);
        },
    )
    .expect("pre-cancelled search returns outcome");
    match outcome {
        SearchOutcome::Cancelled(summary) => {
            assert_eq!(summary.total_returned, 0);
            assert!(!summary.truncated);
            assert!(summary.duration < Duration::from_secs(1));
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn argv_is_exact_and_never_shell_concatenated() {
    let query = SearchQuery::new()
        .author("Alice Smith")
        .path("src/parser.rs")
        .path("docs/with space.md")
        .message("fix; rm -rf / && $(whoami)")
        .pickaxe(Pickaxe::S("a b\tc".to_owned()))
        .regex(false)
        .all_refs(true)
        .limit(7);
    let argv = search_argv(&query).expect("argv planning succeeds");
    let expected = vec![
        "log".to_owned(),
        "--format=%H%x1f%an%x1f%ae%x1f%aI%x1f%s".to_owned(),
        "-z".to_owned(),
        "--date-order".to_owned(),
        "--max-count=8".to_owned(),
        "--all".to_owned(),
        "--author=Alice Smith".to_owned(),
        "--grep=fix; rm -rf / && $(whoami)".to_owned(),
        "--fixed-strings".to_owned(),
        "-Sa b\tc".to_owned(),
        "--".to_owned(),
        "src/parser.rs".to_owned(),
        "docs/with space.md".to_owned(),
    ];
    assert_eq!(argv, expected);

    // 正则模式 + -G：追加 --extended-regexp，-G 模式是单个 argv 元素。
    let regex_query = SearchQuery::new()
        .message("feat|fix")
        .pickaxe_g("foo|bar")
        .regex(true)
        .limit(1);
    assert_eq!(
        search_argv(&regex_query).expect("regex argv"),
        vec![
            "log".to_owned(),
            "--format=%H%x1f%an%x1f%ae%x1f%aI%x1f%s".to_owned(),
            "-z".to_owned(),
            "--date-order".to_owned(),
            "--max-count=2".to_owned(),
            "--grep=feat|fix".to_owned(),
            "--extended-regexp".to_owned(),
            "-Gfoo|bar".to_owned(),
        ]
    );

    // 只有 -S 时不追加 --fixed-strings/--extended-regexp（-S 恒字面量）。
    let s_only = SearchQuery::new().pickaxe_s("literal").regex(true).limit(3);
    assert_eq!(
        search_argv(&s_only).expect("pickaxe argv"),
        vec![
            "log".to_owned(),
            "--format=%H%x1f%an%x1f%ae%x1f%aI%x1f%s".to_owned(),
            "-z".to_owned(),
            "--date-order".to_owned(),
            "--max-count=4".to_owned(),
            "-Sliteral".to_owned(),
        ]
    );

    // 真实仓库执行：消息与路径含空格/引号/分号仍是单个 argv，命中正确。
    let repo = TestRepo::new();
    let message = "feat: quote \"x\" and ; semicolon";
    let oid = repo.commit(
        ("Spec Author", "spec@example.com"),
        BASE_TS,
        message,
        &[("docs/with space.md", Some("content\n"))],
    );
    let token = CancelToken::new();
    let hits = Arc::new(Mutex::new(Vec::new()));
    let outcome = search_repo(
        repo.path(),
        &SearchQuery::new()
            .message("quote \"x\" and ; semicolon")
            .path("docs/with space.md")
            .limit(10),
        &token,
        |hit| hits.lock().expect("hits lock").push(hit),
    )
    .expect("literal special-char query succeeds");
    assert!(matches!(outcome, SearchOutcome::Completed(_)));
    let hits = hits.lock().expect("hits lock");
    assert_eq!(hit_oids(&hits), vec![oid.as_str()]);
    assert_eq!(hits[0].subject, message);
}

#[test]
fn scheduler_background_search_delivers_hits() {
    let fx = build_fixture();
    let scheduler = Scheduler::builder().workers(1).build().expect("scheduler");
    let hits = Arc::new(Mutex::new(Vec::<SearchHit>::new()));
    let repo_path = fx.repo.path().to_path_buf();
    let query = SearchQuery::new().message("feat").limit(10);
    let sink = Arc::clone(&hits);
    let handle = scheduler.spawn(Priority::Interactive, move |token: CancelToken| {
        search_repo(repo_path.as_path(), &query, &token, |hit| {
            sink.lock().expect("hits lock").push(hit);
        })
    });
    let outcome = match handle.join() {
        Outcome::Completed(Ok(outcome)) => outcome,
        other => panic!("expected completed search result, got {other:?}"),
    };
    let summary = match outcome {
        SearchOutcome::Completed(summary) => summary,
        other => panic!("expected SearchOutcome::Completed, got {other:?}"),
    };
    assert_eq!(summary.total_returned, 2);
    assert!(!summary.truncated);
    let hits = hits.lock().expect("hits lock");
    assert_eq!(hit_oids(&hits), vec![fx.c4.as_str(), fx.c1.as_str()]);
}

#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn make_writable(path: &std::path::Path) {
    // Git 在 Windows 上把 loose object 标为只读；测试需要覆盖它以制造损坏。
    let mut perms = fs::metadata(path).expect("object metadata").permissions();
    perms.set_readonly(false);
    fs::set_permissions(path, perms).expect("make loose object writable");
}

#[cfg(unix)]
fn make_writable(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).expect("object metadata").permissions();
    perms.set_mode(0o644);
    fs::set_permissions(path, perms).expect("make loose object writable");
}

#[cfg(windows)]
fn git_pids_with_marker(marker: &str) -> Vec<u32> {
    let script = format!(
        "Get-CimInstance Win32_Process -Filter \"Name='git.exe'\" | Where-Object {{ $_.CommandLine -like '*{marker}*' }} | ForEach-Object {{ $_.ProcessId }}"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output();
    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[cfg(unix)]
fn git_pids_with_marker(marker: &str) -> Vec<u32> {
    let output = Command::new("pgrep").args(["-f", marker]).output();
    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn cancel_mid_search_returns_quickly_and_kills_git_tree() {
    let repo = TestRepo::new();
    // 足够长的真实历史：-S 不存在的 marker 需要扫描全部提交的 diff，
    // 保证 100ms 时子进程仍在运行。
    repo.seed_fast_history(50_000);
    let marker = format!(
        "bosk_cancel_marker_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let query = SearchQuery::new().pickaxe_s(marker.clone()).limit(50);
    let token = CancelToken::new();
    let cancel_at = Arc::new(Mutex::new(None::<Instant>));
    let slot = Arc::clone(&cancel_at);
    let canceller_token = token.clone();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        let now = Instant::now();
        *slot.lock().expect("cancel slot") = Some(now);
        canceller_token.cancel();
    });
    let started = Instant::now();
    let calls = AtomicUsize::new(0);
    let outcome = search_repo(repo.path(), &query, &token, |_hit| {
        calls.fetch_add(1, Ordering::SeqCst);
    })
    .expect("cancelled search returns outcome");
    let returned_at = Instant::now();
    canceller.join().expect("canceller thread");
    let elapsed = started.elapsed();
    let cancel_at = cancel_at.lock().expect("cancel slot").expect("cancel time");
    let cancel_latency = returned_at.saturating_duration_since(cancel_at);
    let summary = match outcome {
        SearchOutcome::Cancelled(summary) => summary,
        other => panic!("expected Cancelled, got {other:?} (elapsed={elapsed:?})"),
    };
    assert_eq!(summary.total_returned, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        cancel_latency < Duration::from_secs(2),
        "cancel latency too high: {cancel_latency:?} (total elapsed {elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "cancelled search should return promptly, elapsed {elapsed:?}"
    );

    // 子进程树已被终止：按唯一 marker 查询系统进程，不应残留。
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = git_pids_with_marker(&marker);
        if remaining.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "git process(es) still alive after cancel: {remaining:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    eprintln!(
        "cancel test: elapsed={elapsed:?} cancel_latency={cancel_latency:?} returned={}",
        summary.total_returned
    );
}
