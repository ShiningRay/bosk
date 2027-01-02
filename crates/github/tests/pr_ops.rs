//! PR 写操作 API 测试（issue #67）：本地 mock HTTP server 断言所有写操作
//! 的 method / path / body 与错误分类（401/403/404/409/422/rate limit）。

mod common;

use common::{MockResponse, MockServer};
use github::{
    CreatePullRequest, CreateReviewRequest, GitHubClient, GitHubError, GitHubHost,
    InlineCommentRequest, MergeMethod, MergePullRequest, PrErrorKind, ReviewCommentInput,
    ReviewEvent, SecretToken, UpdatePullRequestMetadata, classify_pr_error,
    comment_with_suggestion, describe_pr_error,
};
use serde_json::{Value, json};

fn detail_json(number: u64, state: &str, reviewers: &[&str]) -> String {
    json!({
        "number": number,
        "title": "PR title",
        "state": state,
        "draft": false,
        "merged": false,
        "merged_at": null,
        "user": {"id": 1, "login": "author"},
        "head": {"ref": "feature/x", "sha": "headsha", "label": "author:feature/x",
                 "repo": {"name": "r", "full_name": "o/r", "fork": false}},
        "base": {"ref": "main", "sha": "basesha", "label": "o:main",
                 "repo": {"name": "r", "full_name": "o/r", "fork": false}},
        "html_url": format!("https://github.com/o/r/pull/{number}"),
        "body": "PR body",
        "labels": [],
        "comments": 0,
        "review_comments": 0,
        "requested_reviewers": reviewers.iter().map(|login| json!({"id": 2, "login": login})).collect::<Vec<_>>(),
        "assignees": [],
        "milestone": null
    })
    .to_string()
}

fn parse_body(request: &common::RecordedRequest) -> Value {
    serde_json::from_slice(&request.body).expect("json request body")
}

#[test]
fn create_pr_comment_review_inline_and_suggestion_request_shapes() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("POST", "/repos/o/r/pulls") => {
            let body = parse_body(req);
            assert_eq!(body["title"], "Add feature");
            assert_eq!(body["head"], "contributor:feature/x");
            assert_eq!(body["base"], "main");
            assert_eq!(body["body"], "Implements #1");
            assert_eq!(body["draft"], true);
            MockResponse::json(201, detail_json(9, "open", &[]))
        }
        ("POST", "/repos/o/r/issues/9/comments") => {
            let body = parse_body(req);
            assert_eq!(body["body"], "看起来不错");
            MockResponse::json(201, json!({"id": 11, "body": "看起来不错"}).to_string())
        }
        ("POST", "/repos/o/r/pulls/9/reviews") => {
            let body = parse_body(req);
            match body["event"].as_str().unwrap() {
                "APPROVE" => {
                    assert_eq!(body["body"], "LGTM");
                    assert!(body.get("comments").is_none());
                    MockResponse::json(
                        200,
                        json!({"id": 21, "state": "APPROVED", "body": "LGTM"}).to_string(),
                    )
                }
                "REQUEST_CHANGES" => {
                    assert_eq!(body["body"], "please fix");
                    let comment = &body["comments"][0];
                    assert_eq!(comment["path"], "src/lib.rs");
                    assert_eq!(comment["line"], 12);
                    assert_eq!(comment["side"], "RIGHT");
                    assert_eq!(comment["body"], "rename this");
                    MockResponse::json(
                        200,
                        json!({"id": 22, "state": "CHANGES_REQUESTED"}).to_string(),
                    )
                }
                "COMMENT" => {
                    MockResponse::json(200, json!({"id": 23, "state": "COMMENTED"}).to_string())
                }
                other => panic!("unexpected review event {other}"),
            }
        }
        ("POST", "/repos/o/r/pulls/9/comments") => {
            let body = parse_body(req);
            assert_eq!(body["path"], "src/lib.rs");
            assert_eq!(body["line"], 15);
            assert_eq!(body["side"], "LEFT");
            assert_eq!(body["commit_id"], "headsha");
            assert_eq!(
                body["body"],
                "搜索这里\n\n```suggestion\nlet found = search(&needle);\n```"
            );
            MockResponse::json(
                201,
                json!({"id": 31, "path": "src/lib.rs", "line": 15, "side": "LEFT"}).to_string(),
            )
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let token = SecretToken::new("ghp_pr_ops_secret_token");
    let client = GitHubClient::with_token(server.host(), token).unwrap();

    let created = client
        .create_pull_request(
            "o",
            "r",
            &CreatePullRequest::new("Add feature", "contributor:feature/x", "main")
                .body("Implements #1")
                .draft(true),
        )
        .unwrap();
    assert_eq!(created.pull.number, 9);

    let comment = client
        .create_issue_comment("o", "r", 9, "看起来不错")
        .unwrap();
    assert_eq!(comment.id, Some(11));

    let approve = client
        .create_review(
            "o",
            "r",
            9,
            &CreateReviewRequest::new(ReviewEvent::Approve).body("LGTM"),
        )
        .unwrap();
    assert_eq!(approve.state, "APPROVED");

    let request_changes = client
        .create_review(
            "o",
            "r",
            9,
            &CreateReviewRequest::new(ReviewEvent::RequestChanges)
                .body("please fix")
                .comment(ReviewCommentInput::new(
                    "src/lib.rs",
                    12,
                    github::CommentSide::Right,
                    "rename this",
                )),
        )
        .unwrap();
    assert_eq!(request_changes.state, "CHANGES_REQUESTED");

    let review_comment = client
        .create_review("o", "r", 9, &CreateReviewRequest::new(ReviewEvent::Comment))
        .unwrap();
    assert_eq!(review_comment.state, "COMMENTED");

    let suggestion_body = comment_with_suggestion("搜索这里", "let found = search(&needle);");
    assert_eq!(
        github::suggestion_block("let found = search(&needle);"),
        "```suggestion\nlet found = search(&needle);\n```"
    );
    let inline = client
        .create_review_comment(
            "o",
            "r",
            9,
            &InlineCommentRequest::new(
                "src/lib.rs",
                15,
                github::CommentSide::Left,
                suggestion_body,
            )
            .commit_id("headsha"),
        )
        .unwrap();
    assert_eq!(inline.id, Some(31));
    assert_eq!(inline.line, Some(15));

    // 认证头存在且 token 从不进入 URL / 日志。
    for request in server.requests() {
        assert_eq!(
            request.header("authorization"),
            Some("Bearer ghp_pr_ops_secret_token")
        );
        assert!(!request.target.contains("ghp_pr_ops_secret_token"));
        assert_eq!(request.header("x-github-api-version"), Some("2022-11-28"));
    }
}

#[test]
fn update_metadata_routes_pull_issue_and_requested_reviewers() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("PATCH", "/repos/o/r/pulls/9") => {
            let body = parse_body(req);
            assert_eq!(body["title"], "New title");
            assert_eq!(body["body"], "New body");
            assert_eq!(body["base"], "release");
            assert!(body.get("state").is_none());
            MockResponse::json(200, detail_json(9, "open", &["old-reviewer"]))
        }
        ("PATCH", "/repos/o/r/issues/9") => {
            let body = parse_body(req);
            assert_eq!(body["assignees"], json!(["alice", "bob"]));
            assert_eq!(body["labels"], json!(["bug", "area:ui"]));
            assert_eq!(body["milestone"], 7);
            MockResponse::json(200, json!({"number": 9, "title": "New title"}).to_string())
        }
        ("GET", "/repos/o/r/pulls/9") => {
            MockResponse::json(200, detail_json(9, "open", &["old-reviewer"]))
        }
        ("POST", "/repos/o/r/pulls/9/requested_reviewers") => {
            let body = parse_body(req);
            assert_eq!(body["reviewers"], json!(["new-reviewer"]));
            assert_eq!(body["team_reviewers"], json!([]));
            MockResponse::json(
                201,
                detail_json(9, "open", &["old-reviewer", "new-reviewer"]),
            )
        }
        ("DELETE", "/repos/o/r/pulls/9/requested_reviewers") => {
            let body = parse_body(req);
            assert_eq!(body["reviewers"], json!(["old-reviewer"]));
            assert_eq!(body["team_reviewers"], json!([]));
            MockResponse::json(200, detail_json(9, "open", &["new-reviewer"]))
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client = GitHubClient::with_token(server.host(), SecretToken::new("tok")).unwrap();
    let request = UpdatePullRequestMetadata {
        title: Some("New title".to_string()),
        body: Some("New body".to_string()),
        base: Some("release".to_string()),
        reviewers: Some(vec!["new-reviewer".to_string()]),
        assignees: Some(vec!["alice".to_string(), "bob".to_string()]),
        milestone: Some(7),
        clear_milestone: false,
        labels: Some(vec!["bug".to_string(), "area:ui".to_string()]),
    };
    assert!(!request.is_empty());
    let updated = client
        .update_pull_request_metadata("o", "r", 9, &request)
        .unwrap();
    assert_eq!(updated.pull.number, 9);
    assert_eq!(
        updated
            .requested_reviewers
            .iter()
            .map(|user| user.login.as_str())
            .collect::<Vec<_>>(),
        vec!["old-reviewer"]
    );

    let methods: Vec<(String, String)> = server
        .requests()
        .into_iter()
        .map(|request| (request.method.clone(), request.path().to_string()))
        .collect();
    assert_eq!(
        methods,
        vec![
            ("PATCH".to_string(), "/repos/o/r/pulls/9".to_string()),
            ("PATCH".to_string(), "/repos/o/r/issues/9".to_string()),
            ("GET".to_string(), "/repos/o/r/pulls/9".to_string()),
            (
                "POST".to_string(),
                "/repos/o/r/pulls/9/requested_reviewers".to_string()
            ),
            (
                "DELETE".to_string(),
                "/repos/o/r/pulls/9/requested_reviewers".to_string()
            ),
            ("GET".to_string(), "/repos/o/r/pulls/9".to_string()),
        ]
    );
    assert!(UpdatePullRequestMetadata::default().is_empty());
}

#[test]
fn merge_three_strategies_delete_branch_and_close_requests() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("PUT", "/repos/o/r/pulls/9/merge") => {
            let body = parse_body(req);
            let method = body["merge_method"].as_str().unwrap().to_string();
            assert!(
                matches!(method.as_str(), "merge" | "squash" | "rebase"),
                "unexpected merge method {method}"
            );
            if method == "merge" {
                assert_eq!(body["commit_title"], "Merge PR #9");
                assert_eq!(body["commit_message"], "details");
                assert_eq!(body["sha"], "headsha");
            } else if method == "squash" {
                assert_eq!(body["commit_title"], "Squash PR #9");
                assert!(body.get("commit_message").is_none());
                assert!(body.get("sha").is_none());
            } else {
                assert!(body.get("commit_title").is_none());
                assert!(body.get("commit_message").is_none());
            }
            MockResponse::json(
                200,
                json!({"sha": format!("{method}-sha"), "merged": true, "message": "Pull Request successfully merged"})
                    .to_string(),
            )
        }
        ("DELETE", "/repos/o/r/git/refs/heads/feature%2Fx") => MockResponse::empty(204),
        ("PATCH", "/repos/o/r/pulls/9") => {
            let body = parse_body(req);
            assert_eq!(body["state"], "closed");
            MockResponse::json(200, detail_json(9, "closed", &[]))
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client = GitHubClient::with_token(server.host(), SecretToken::new("tok")).unwrap();

    let merge = client
        .merge_pull_request(
            "o",
            "r",
            9,
            &MergePullRequest {
                merge_method: MergeMethod::Merge,
                commit_title: Some("Merge PR #9".into()),
                commit_message: Some("details".into()),
                sha: Some("headsha".into()),
            },
        )
        .unwrap();
    assert!(merge.merged);
    assert_eq!(merge.sha.as_deref(), Some("merge-sha"));

    let squash = client
        .merge_pull_request(
            "o",
            "r",
            9,
            &MergePullRequest {
                merge_method: MergeMethod::Squash,
                commit_title: Some("Squash PR #9".into()),
                commit_message: None,
                sha: None,
            },
        )
        .unwrap();
    assert_eq!(squash.sha.as_deref(), Some("squash-sha"));

    let rebase = client
        .merge_pull_request("o", "r", 9, &MergePullRequest::new(MergeMethod::Rebase))
        .unwrap();
    assert_eq!(rebase.sha.as_deref(), Some("rebase-sha"));

    client.delete_branch("o", "r", "feature/x").unwrap();
    let closed = client.close_pull_request("o", "r", 9).unwrap();
    assert_eq!(closed.pull.state, "closed");

    let requests = server.requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| (request.method.as_str(), request.path()))
            .collect::<Vec<_>>(),
        vec![
            ("PUT", "/repos/o/r/pulls/9/merge"),
            ("PUT", "/repos/o/r/pulls/9/merge"),
            ("PUT", "/repos/o/r/pulls/9/merge"),
            ("DELETE", "/repos/o/r/git/refs/heads/feature%2Fx"),
            ("PATCH", "/repos/o/r/pulls/9"),
        ]
    );
}

#[test]
fn error_branches_are_classified_and_never_leak_token() {
    let server = MockServer::start(|req, _ix| {
        match (req.method.as_str(), req.path()) {
        ("PUT", "/repos/o/r/pulls/1/merge") => MockResponse::json(
            405,
            json!({"message": "Required status checks must pass before merging"}).to_string(),
        ),
        ("PUT", "/repos/o/r/pulls/2/merge") => MockResponse::json(
            405,
            json!({"message": "At least 1 approving review is required by reviewers with write access."}).to_string(),
        ),
        ("PUT", "/repos/o/r/pulls/3/merge") => MockResponse::json(
            409,
            json!({"message": "Head branch was modified. Review and try the merge again."}).to_string(),
        ),
        ("PUT", "/repos/o/r/pulls/4/merge") => MockResponse::json(
            422,
            json!({"message": "Validation Failed"}).to_string(),
        ),
        ("POST", "/repos/o/r/issues/5/comments") => {
            MockResponse::text(401, r#"{"message":"Bad credentials"}"#)
        }
        ("POST", "/repos/o/r/issues/6/comments") => MockResponse::json(
            403,
            json!({"message": "Resource not accessible by personal access token"}).to_string(),
        ),
        ("POST", "/repos/o/r/issues/7/comments") => MockResponse::json(
            404,
            json!({"message": "Not Found"}).to_string(),
        ),
        ("POST", "/repos/o/r/pulls/8/reviews") => MockResponse::json(
            422,
            json!({
                "message": "Unprocessable Entity",
                "errors": [{
                    "resource": "PullRequestReview",
                    "code": "custom",
                    "field": "pull_request_review",
                    "message": "Can not approve your own pull request"
                }]
            })
            .to_string(),
        ),
        ("PUT", "/repos/o/r/pulls/9/merge") => MockResponse::json(
            403,
            json!({"message": "API rate limit exceeded"}).to_string(),
        )
        .with_header("x-ratelimit-remaining", "0")
        .with_header("x-ratelimit-reset", "2000000000"),
        ("PUT", "/repos/o/r/pulls/10/merge") => MockResponse::json(
            429,
            json!({"message": "Too many requests"}).to_string(),
        )
        .with_header("retry-after", "30"),
        ("PUT", "/repos/o/r/pulls/11/merge") => MockResponse::json(
            422,
            json!({"message": "Pull Request already merged"}).to_string(),
        ),
        (method, path) => panic!("unexpected request {method} {path}"),
    }
    });
    let token = "ghp_never_leak_me";
    let client = GitHubClient::with_token(server.host(), SecretToken::new(token)).unwrap();

    let merge = |number: u64| {
        client.merge_pull_request("o", "r", number, &MergePullRequest::new(MergeMethod::Merge))
    };
    let cases: Vec<(u64, PrErrorKind)> = vec![
        (1, PrErrorKind::RequiredChecks),
        (2, PrErrorKind::BranchProtection),
        (3, PrErrorKind::Conflict),
        (4, PrErrorKind::Validation),
        (9, PrErrorKind::RateLimited),
        (10, PrErrorKind::RateLimited),
        (11, PrErrorKind::AlreadyMerged),
    ];
    for (number, expected) in cases {
        let err = merge(number).expect_err("merge should fail");
        assert_eq!(classify_pr_error(&err), expected, "PR #{number}: {err}");
        let described = describe_pr_error(&err);
        assert!(!described.contains(token), "token leaked: {described}");
        assert!(!described.is_empty());
    }

    let auth_err = client
        .create_issue_comment("o", "r", 5, "hi")
        .expect_err("401");
    assert!(matches!(auth_err, GitHubError::AuthExpired));
    assert_eq!(classify_pr_error(&auth_err), PrErrorKind::AuthExpired);

    let perm_err = client
        .create_issue_comment("o", "r", 6, "hi")
        .expect_err("403");
    assert_eq!(classify_pr_error(&perm_err), PrErrorKind::PermissionDenied);

    let not_found = client
        .create_issue_comment("o", "r", 7, "hi")
        .expect_err("404");
    assert_eq!(classify_pr_error(&not_found), PrErrorKind::NotFound);

    let approve_own = client
        .create_review("o", "r", 8, &CreateReviewRequest::new(ReviewEvent::Approve))
        .expect_err("422");
    assert_eq!(classify_pr_error(&approve_own), PrErrorKind::Validation);
    assert!(describe_pr_error(&approve_own).contains("校验失败"));
    assert!(
        approve_own
            .to_string()
            .contains("Can not approve your own pull request"),
        "422 errors[] detail should be surfaced: {approve_own}"
    );

    let rate = client.merge_pull_request("o", "r", 9, &MergePullRequest::new(MergeMethod::Merge));
    assert!(matches!(rate, Err(GitHubError::RateLimited { .. })));

    for request in server.requests() {
        assert!(!request.target.contains(token));
        assert_eq!(
            request.header("authorization"),
            Some("Bearer ghp_never_leak_me")
        );
    }
}

#[test]
fn write_operations_clear_etag_cache() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let get_count = std::sync::Arc::new(AtomicUsize::new(0));
    let get_count_handler = get_count.clone();
    let server = MockServer::start(move |req, _ix| match (req.method.as_str(), req.path()) {
        ("GET", "/repos/o/r/pulls/9") => {
            let n = get_count_handler.fetch_add(1, Ordering::SeqCst);
            if n > 0 && req.header("if-none-match") == Some("\"v1\"") {
                MockResponse::empty(304)
            } else {
                MockResponse::json(200, detail_json(9, "open", &[])).with_header("etag", "\"v1\"")
            }
        }
        ("POST", "/repos/o/r/issues/9/comments") => {
            MockResponse::json(201, json!({"id": 1, "body": "x"}).to_string())
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client = GitHubClient::with_token(server.host(), SecretToken::new("tok")).unwrap();
    let first = client.get_pull_request("o", "r", 9).unwrap();
    assert_eq!(first.pull.number, 9);
    let second = client.get_pull_request("o", "r", 9).unwrap();
    assert_eq!(second.pull.number, 9);
    assert_eq!(
        get_count.load(Ordering::SeqCst),
        2,
        "second GET is 304 cached"
    );
    assert_eq!(server.requests()[1].header("if-none-match"), Some("\"v1\""));
    // 写操作后缓存清空：下一次 GET 不再带 If-None-Match（重新拉取）。
    client.create_issue_comment("o", "r", 9, "x").unwrap();
    client.get_pull_request("o", "r", 9).unwrap();
    let requests = server.requests();
    assert_eq!(requests[2].method, "POST");
    assert_eq!(get_count.load(Ordering::SeqCst), 3);
    assert!(requests[3].header("if-none-match").is_none());
}

/// 真实 GitHub 写操作冒烟（手工运行；默认 ignored，不联网 CI 不执行）。
///
/// 安全护栏：只允许操作 `shallowseeko/` 下的临时 scratch 仓库，显式拒绝
/// `ShiningRay/bosk`；需要环境变量：
/// - `BOSK_GITHUB_SMOKE_TOKEN`：token（建议 `$(gh auth token)`）；
/// - `BOSK_GITHUB_SMOKE_REPO=shallowseeko/bosk-pr-ops-smoke`；
/// - 预先推送 4 个分支（`smoke-merge` / `smoke-squash` / `smoke-rebase` /
///   `smoke-close`），每个分支在工作区文件上做互不冲突的改动。
///
/// 运行：
/// `cargo test -p github --test pr_ops real_github_pr_ops_smoke -- --ignored --nocapture`
#[test]
#[ignore = "manual real GitHub write smoke: set BOSK_GITHUB_SMOKE_TOKEN + scratch repo"]
fn real_github_pr_ops_smoke() {
    let token = std::env::var("BOSK_GITHUB_SMOKE_TOKEN")
        .expect("set BOSK_GITHUB_SMOKE_TOKEN to a GitHub token");
    let repo_slug = std::env::var("BOSK_GITHUB_SMOKE_REPO")
        .unwrap_or_else(|_| "shallowseeko/bosk-pr-ops-smoke".to_string());
    let (owner, repo) = repo_slug
        .split_once('/')
        .expect("BOSK_GITHUB_SMOKE_REPO must be owner/repo");
    assert_eq!(
        owner, "shallowseeko",
        "refusing to touch repositories outside the scratch account"
    );
    assert_ne!(repo_slug, "ShiningRay/bosk");
    let token_trimmed = token.trim().to_string();
    let client =
        GitHubClient::with_token(GitHubHost::github_com(), SecretToken::new(token_trimmed))
            .unwrap();

    let branches = [
        ("smoke-merge", MergeMethod::Merge),
        ("smoke-squash", MergeMethod::Squash),
        ("smoke-rebase", MergeMethod::Rebase),
    ];
    let mut pr_numbers = Vec::new();
    for (branch, _) in &branches {
        let pr = client
            .create_pull_request(
                owner,
                repo,
                &CreatePullRequest::new(format!("Bosk PR ops smoke: {branch}"), *branch, "main")
                    .body(format!(
                        "Automated smoke test for {branch} (will be merged and cleaned up)."
                    )),
            )
            .expect("real create_pull_request");
        println!(
            "created PR #{} for {branch}: {}",
            pr.pull.number, pr.pull.html_url
        );
        assert!(pr.pull.number > 0);
        pr_numbers.push(pr.pull.number);
    }

    // 普通评论。
    let comment = client
        .create_issue_comment(owner, repo, pr_numbers[0], "real smoke comment ✓")
        .expect("real comment");
    println!("comment: {:?}", comment.html_url);

    // 行内评论 + GitHub suggestion。
    let pr1_detail = client
        .get_pull_request(owner, repo, pr_numbers[0])
        .expect("real PR detail for inline comment");
    let head_sha = pr1_detail
        .pull
        .head
        .as_ref()
        .map(|head| head.sha.clone())
        .expect("PR head sha");
    let inline_body = github::comment_with_suggestion(
        "real smoke suggestion",
        "let smoke = true; // suggested by Bosk smoke test",
    );
    let inline = client
        .create_review_comment(
            owner,
            repo,
            pr_numbers[0],
            &InlineCommentRequest::new(
                "smoke-merge.txt",
                1,
                github::CommentSide::Right,
                inline_body,
            )
            .commit_id(head_sha),
        )
        .expect("real inline comment with suggestion");
    println!(
        "inline suggestion comment: id={:?} path={} line={:?}",
        inline.id, inline.path, inline.line
    );

    // 审核：自己的 PR 不能 APPROVE（GitHub 返回 422），应被分类为 Validation；
    // 同时尝试 COMMENT 审核（若 GitHub 允许则成功）。
    match client.create_review(
        owner,
        repo,
        pr_numbers[0],
        &CreateReviewRequest::new(ReviewEvent::Approve).body("LGTM (smoke)"),
    ) {
        Ok(review) => println!("approve review ok: state={}", review.state),
        Err(err) => {
            let kind = classify_pr_error(&err);
            println!("approve review rejected by GitHub: kind={kind:?} err={err}");
            assert!(
                matches!(err, GitHubError::Http { status: 422, .. })
                    && describe_pr_error(&err).contains("校验失败"),
                "own-PR approve should be 422 Validation, got {err}"
            );
        }
    }
    match client.create_review(
        owner,
        repo,
        pr_numbers[0],
        &CreateReviewRequest::new(ReviewEvent::Comment).body("review comment (smoke)"),
    ) {
        Ok(review) => println!("comment review ok: state={}", review.state),
        Err(err) => println!("comment review rejected: {err}"),
    }

    // 更新元数据。
    let updated = client
        .update_pull_request_metadata(
            owner,
            repo,
            pr_numbers[0],
            &UpdatePullRequestMetadata {
                title: Some("Bosk PR ops smoke: merge (metadata updated)".to_string()),
                body: Some("Updated by real smoke test.".to_string()),
                ..UpdatePullRequestMetadata::default()
            },
        )
        .expect("real metadata update");
    println!("metadata updated: {}", updated.pull.title);

    // 三种合并策略各一次 + 删除分支。
    for ((branch, method), number) in branches.iter().zip(pr_numbers.iter()) {
        let result = client
            .merge_pull_request(owner, repo, *number, &MergePullRequest::new(*method))
            .unwrap_or_else(|err| panic!("real merge {branch} ({method:?}) failed: {err}"));
        assert!(
            result.merged,
            "merge result not merged: {:?}",
            result.message
        );
        println!(
            "merged PR #{number} with {} -> sha {:?}",
            method.as_str(),
            result.sha
        );
        client
            .delete_branch(owner, repo, branch)
            .unwrap_or_else(|err| panic!("delete branch {branch} failed: {err}"));
        println!("deleted remote branch {branch}");
    }

    // 创建并关闭一个 PR。
    let close_pr = client
        .create_pull_request(
            owner,
            repo,
            &CreatePullRequest::new("Bosk PR ops smoke: close me", "smoke-close", "main")
                .body("To be closed by smoke test."),
        )
        .expect("real create close PR");
    let closed = client
        .close_pull_request(owner, repo, close_pr.pull.number)
        .expect("real close PR");
    assert_eq!(closed.pull.state, "closed");
    println!(
        "closed PR #{}: {}",
        close_pr.pull.number, close_pr.pull.html_url
    );
    // 关闭后删除 smoke-close 分支。
    client
        .delete_branch(owner, repo, "smoke-close")
        .expect("delete smoke-close branch");
    println!("real GitHub PR ops smoke completed successfully");
}
