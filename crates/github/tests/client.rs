mod common;

use std::net::TcpListener;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{MockResponse, MockServer};
use github::{
    CheckState, GitHubClient, GitHubError, GitHubHost, PrState, PullRequest, RateLimit,
    SecretToken, rate_limit_backoff,
};
use serde::Deserialize;
use serde_json::{Value, json};

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn main_server() -> MockServer {
    MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("GET", "/user") => {
            if req.header("authorization") != Some("Bearer good-token") {
                return MockResponse::json(401, r#"{"message":"Bad credentials"}"#);
            }
            MockResponse::json(
                200,
                r#"{
                    "id": 1,
                    "login": "octocat",
                    "name": "The Octocat",
                    "avatar_url": "https://avatars.example/octocat.png",
                    "html_url": "https://github.com/octocat"
                }"#,
            )
            .with_header("x-ratelimit-limit", "5000")
            .with_header("x-ratelimit-remaining", "4999")
            .with_header("x-ratelimit-used", "1")
            .with_header("x-ratelimit-reset", "2000000000")
            .with_header("x-ratelimit-resource", "core")
        }
        ("GET", "/repos/octo/repo/pulls") => MockResponse::json(
            200,
            r#"[
                {
                    "number": 1,
                    "title": "Open PR",
                    "state": "open",
                    "draft": false,
                    "merged": false,
                    "merged_at": null,
                    "user": {"id": 1, "login": "octocat"},
                    "head": {"ref": "feature/open", "sha": "aaa111", "label": "octocat:feature/open"},
                    "base": {"ref": "main", "sha": "bbb222", "label": "octo:main"},
                    "html_url": "https://github.com/octo/repo/pull/1",
                    "body": "open body",
                    "created_at": "2027-01-02T03:04:05Z",
                    "updated_at": "2027-01-02T03:05:05Z",
                    "labels": [{"id": 10, "name": "enhancement", "color": "a2eeef"}]
                },
                {
                    "number": 2,
                    "title": "Merged PR",
                    "state": "closed",
                    "draft": false,
                    "merged_at": "2027-01-01T00:00:00Z",
                    "html_url": "https://github.com/octo/repo/pull/2"
                }
            ]"#,
        ),
        ("GET", "/repos/octo/repo/pulls/42") => MockResponse::json(
            200,
            r#"{
                "number": 42,
                "title": "Detail PR",
                "state": "open",
                "draft": true,
                "merged": false,
                "merged_at": null,
                "user": {"id": 1, "login": "octocat"},
                "head": {"ref": "feature/detail", "sha": "headsha"},
                "base": {"ref": "main", "sha": "basesha"},
                "html_url": "https://github.com/octo/repo/pull/42",
                "body": "detail body",
                "created_at": "2027-01-03T00:00:00Z",
                "updated_at": "2027-01-04T00:00:00Z",
                "labels": [{"name": "bug"}],
                "additions": 10,
                "deletions": 3,
                "changed_files": 2,
                "mergeable": true,
                "mergeable_state": "clean",
                "requested_reviewers": [{"id": 2, "login": "reviewer"}],
                "milestone": {"id": 3, "number": 1, "title": "v1.0", "state": "open"}
            }"#,
        ),
        ("PATCH", "/repos/octo/repo/pulls/42") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            assert_eq!(body["title"], "Updated PR");
            MockResponse::json(
                200,
                r#"{"number":42,"title":"Updated PR","state":"open","html_url":"https://github.com/octo/repo/pull/42"}"#,
            )
        }
        ("POST", "/repos/octo/repo/issues/42/comments") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            assert_eq!(body["body"], "looks good");
            MockResponse::json(201, r#"{"id":123,"body":"looks good"}"#)
        }
        ("GET", "/repos/octo/repo/commits/deadbeef/check-runs") => MockResponse::json(
            200,
            r#"{
                "total_count": 3,
                "check_runs": [
                    {"id": 1, "name": "build", "status": "completed", "conclusion": "success", "html_url": "https://github.com/octo/repo/runs/1"},
                    {"id": 2, "name": "test", "status": "in_progress", "conclusion": null},
                    {"id": 3, "name": "lint", "status": "completed", "conclusion": "failure", "details_url": "https://ci.example/3"}
                ]
            }"#,
        ),
        ("GET", "/repos/octo/repo/commits/deadbeef/status") => MockResponse::json(
            200,
            r#"{
                "state": "pending",
                "total_count": 2,
                "statuses": [
                    {"context": "ci/build", "state": "success", "description": "ok"},
                    {"context": "ci/test", "state": "pending", "description": "running"}
                ]
            }"#,
        ),
        ("POST", "/graphql") => MockResponse::json(
            200,
            r#"{"data":{"repository":{"pullRequest":{"number":42,"title":"GraphQL PR"}}}}"#,
        ),
        ("POST", "/repos/octo/repo/check-runs/7/rerun") => MockResponse::empty(201),
        (method, path) => panic!("unexpected request {method} {path}"),
    })
}

#[derive(Debug, Deserialize)]
struct GraphQlRepoData {
    repository: GraphQlRepo,
}

#[derive(Debug, Deserialize)]
struct GraphQlRepo {
    #[serde(rename = "pullRequest")]
    pull_request: GraphQlPullRequest,
}

#[derive(Debug, Deserialize)]
struct GraphQlPullRequest {
    number: u64,
    title: String,
}

#[test]
fn rest_pull_requests_checks_and_graphql_parsing() {
    let server = main_server();
    let client = GitHubClient::with_token(server.host(), SecretToken::new("good-token")).unwrap();

    // GET /user（PAT 校验 + rate limit 头解析）。
    let user = client.get_authenticated_user().unwrap();
    assert_eq!(user.id, 1);
    assert_eq!(user.login, "octocat");
    let rate = client.rate_limit();
    assert_eq!(
        rate,
        RateLimit {
            limit: Some(5000),
            remaining: Some(4999),
            used: Some(1),
            reset_at: Some(2_000_000_000),
            resource: Some("core".to_string()),
            retry_after: None,
        }
    );

    // PR 列表。
    let pulls = client
        .list_pull_requests("octo", "repo", PrState::Open)
        .unwrap();
    assert_eq!(pulls.len(), 2);
    assert_eq!(pulls[0].number, 1);
    assert_eq!(pulls[0].title, "Open PR");
    assert!(!pulls[0].draft);
    assert!(!pulls[0].is_merged());
    assert_eq!(pulls[0].head.as_ref().unwrap().ref_name, "feature/open");
    assert_eq!(pulls[0].base.as_ref().unwrap().ref_name, "main");
    assert_eq!(pulls[0].user.as_ref().unwrap().login, "octocat");
    assert_eq!(pulls[0].labels[0].name, "enhancement");
    assert!(pulls[1].is_merged());
    assert_eq!(pulls[1].state, "closed");

    // PR 详情（flatten + 额外字段）。
    let detail = client.get_pull_request("octo", "repo", 42).unwrap();
    assert_eq!(detail.pull.number, 42);
    assert_eq!(detail.pull.title, "Detail PR");
    assert!(detail.pull.draft);
    assert_eq!(detail.pull.head.as_ref().unwrap().sha, "headsha");
    assert_eq!(detail.additions, Some(10));
    assert_eq!(detail.deletions, Some(3));
    assert_eq!(detail.changed_files, Some(2));
    assert_eq!(detail.mergeable, Some(true));
    assert_eq!(detail.mergeable_state.as_deref(), Some("clean"));
    assert_eq!(detail.requested_reviewers[0].login, "reviewer");
    assert_eq!(detail.milestone.as_ref().unwrap().title, "v1.0");

    // checks（check-runs）。
    let checks = client.get_check_runs("octo", "repo", "deadbeef").unwrap();
    assert_eq!(checks.state, CheckState::Failure);
    assert_eq!(
        (checks.total, checks.passed, checks.failing, checks.pending),
        (3, 1, 1, 1)
    );
    assert_eq!(checks.check_runs[0].name, "build");
    assert_eq!(checks.check_runs[0].state(), CheckState::Success);
    assert_eq!(checks.check_runs[1].state(), CheckState::Pending);
    assert_eq!(checks.check_runs[2].state(), CheckState::Failure);
    assert!(checks.is_failure());

    // checks（combined status）。
    let combined = client
        .get_combined_status("octo", "repo", "deadbeef")
        .unwrap();
    assert_eq!(combined.state, CheckState::Pending);
    assert_eq!(
        (combined.total, combined.passed, combined.pending),
        (2, 1, 1)
    );
    assert_eq!(combined.check_runs[0].name, "ci/build");
    assert_eq!(combined.check_runs[1].name, "ci/test");

    // GraphQL query + variables。
    let query = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){number title}}}";
    let variables = json!({"owner": "octo", "name": "repo", "number": 42});
    let data: GraphQlRepoData = client.graphql(query, variables.clone()).unwrap();
    assert_eq!(data.repository.pull_request.number, 42);
    assert_eq!(data.repository.pull_request.title, "GraphQL PR");

    // REST POST / PATCH / 空响应 POST。
    let comment: Value = client
        .post_json(
            "/repos/octo/repo/issues/42/comments",
            &json!({"body": "looks good"}),
        )
        .unwrap();
    assert_eq!(comment["id"], 123);
    let updated: PullRequest = client
        .patch_json("/repos/octo/repo/pulls/42", &json!({"title": "Updated PR"}))
        .unwrap();
    assert_eq!(updated.title, "Updated PR");
    client
        .post_empty("/repos/octo/repo/check-runs/7/rerun")
        .unwrap();

    // 请求记录：认证头、API 版本、路径查询、GraphQL body、无 token URL。
    let requests = server.requests();
    for request in &requests {
        assert!(
            !request.target.contains("good-token"),
            "token leaked into URL: {}",
            request.target
        );
    }
    let user_req = requests
        .iter()
        .find(|request| request.path() == "/user")
        .expect("user request recorded");
    assert_eq!(user_req.header("authorization"), Some("Bearer good-token"));
    assert_eq!(user_req.header("x-github-api-version"), Some("2022-11-28"));
    assert_eq!(
        user_req.header("accept"),
        Some("application/vnd.github+json")
    );
    let pulls_req = requests
        .iter()
        .find(|request| request.path() == "/repos/octo/repo/pulls")
        .expect("pulls request recorded");
    assert_eq!(
        pulls_req.target,
        "/repos/octo/repo/pulls?state=open&per_page=100"
    );
    let graphql_req = requests
        .iter()
        .find(|request| request.path() == "/graphql")
        .expect("graphql request recorded");
    assert_eq!(graphql_req.method, "POST");
    assert_eq!(
        graphql_req.header("authorization"),
        Some("Bearer good-token")
    );
    let graphql_body: Value = serde_json::from_slice(&graphql_req.body).unwrap();
    assert_eq!(graphql_body["query"], query);
    assert_eq!(graphql_body["variables"], variables);
    let patch_req = requests
        .iter()
        .find(|request| request.method == "PATCH")
        .expect("patch request recorded");
    assert_eq!(patch_req.header("content-type"), Some("application/json"));

    // Debug 输出不含 token。
    let debug = format!("{client:?}");
    assert!(!debug.contains("good-token"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
}

#[test]
fn etag_cache_sends_if_none_match_and_reuses_body_on_304() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("GET", "/repos/octo/repo/pulls/7") => {
            if req.header("if-none-match") == Some("\"etag-v1\"") {
                MockResponse::empty(304).with_header("ETag", "\"etag-v1\"")
            } else {
                MockResponse::json(
                        200,
                        r#"{"number":7,"title":"Cached PR","state":"open","html_url":"https://github.com/octo/repo/pull/7"}"#,
                    )
                    .with_header("ETag", "\"etag-v1\"")
                    .with_header("x-ratelimit-limit", "5000")
                    .with_header("x-ratelimit-remaining", "4998")
            }
        }
        ("POST", "/invalidate") => MockResponse::json(200, r#"{"ok":true}"#),
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client = GitHubClient::with_token(server.host(), SecretToken::new("good-token")).unwrap();

    let first = client
        .get_json_with_meta::<PullRequest>("/repos/octo/repo/pulls/7")
        .unwrap();
    assert_eq!(first.status, 200);
    assert!(!first.not_modified);
    assert_eq!(first.etag.as_deref(), Some("\"etag-v1\""));
    assert_eq!(first.value.number, 7);
    assert_eq!(first.value.title, "Cached PR");

    let second = client
        .get_json_with_meta::<PullRequest>("/repos/octo/repo/pulls/7")
        .unwrap();
    assert_eq!(second.status, 304);
    assert!(second.not_modified);
    assert_eq!(second.etag.as_deref(), Some("\"etag-v1\""));
    // 304 无 body，值来自缓存 body 重新解析。
    assert_eq!(second.value.number, 7);
    assert_eq!(second.value.title, "Cached PR");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].header("if-none-match"), None);
    assert_eq!(requests[1].header("if-none-match"), Some("\"etag-v1\""));
    assert_eq!(requests[1].path(), "/repos/octo/repo/pulls/7");

    // 写操作清空 ETag 缓存：下一次 GET 不再带 If-None-Match。
    let _: Value = client.post_json("/invalidate", &json!({})).unwrap();
    let third = client
        .get_json_with_meta::<PullRequest>("/repos/octo/repo/pulls/7")
        .unwrap();
    assert_eq!(third.status, 200);
    assert!(!third.not_modified);
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3].method, "GET");
    assert_eq!(requests[3].header("if-none-match"), None);
}

#[test]
fn rate_limit_auth_and_http_error_classification() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("GET", "/user") => MockResponse::json(200, r#"{"id":1,"login":"octocat"}"#)
            .with_header("x-ratelimit-limit", "5000")
            .with_header("x-ratelimit-remaining", "4999")
            .with_header("x-ratelimit-used", "1")
            .with_header("x-ratelimit-reset", "2000000000")
            .with_header("x-ratelimit-resource", "core"),
        ("GET", "/bad-credentials") => MockResponse::json(401, r#"{"message":"Bad credentials"}"#),
        ("GET", "/rate-403") => {
            MockResponse::json(403, r#"{"message":"API rate limit exceeded for user"}"#)
                .with_header("x-ratelimit-limit", "5000")
                .with_header("x-ratelimit-remaining", "0")
                .with_header("x-ratelimit-used", "5000")
                .with_header("x-ratelimit-reset", "2000000000")
                .with_header("x-ratelimit-resource", "core")
        }
        ("GET", "/secondary-403") => MockResponse::json(
            403,
            r#"{"message":"You have exceeded a secondary rate limit"}"#,
        )
        .with_header("retry-after", "60"),
        ("GET", "/forbidden-403") => MockResponse::json(
            403,
            r#"{"message":"Resource not accessible by integration"}"#,
        ),
        ("GET", "/too-many-429") => {
            MockResponse::json(429, r#"{"message":"slow down"}"#).with_header("retry-after", "30")
        }
        ("GET", "/server-500") => MockResponse::json(500, r#"{"message":"boom"}"#),
        ("GET", "/bad-json") => MockResponse::json(200, "not json at all"),
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client =
        GitHubClient::with_token(server.host(), SecretToken::new("token-for-errors")).unwrap();

    // 200 + x-ratelimit-* 头解析。
    let _ = client.get_json::<Value>("/user").unwrap();
    let rate = client.rate_limit();
    assert_eq!(rate.limit, Some(5000));
    assert_eq!(rate.remaining, Some(4999));
    assert_eq!(rate.used, Some(1));
    assert_eq!(rate.reset_at, Some(2_000_000_000));
    assert_eq!(rate.resource.as_deref(), Some("core"));
    assert!(rate.backoff(1_999_999_990).is_none());

    // 401 → AuthExpired。
    assert_eq!(
        client.get_json::<Value>("/bad-credentials"),
        Err(GitHubError::AuthExpired)
    );

    // 403 主速率限制（remaining=0 + reset）→ RateLimited{reset_at}。
    let err = client.get_json::<Value>("/rate-403").unwrap_err();
    assert_eq!(
        err,
        GitHubError::RateLimited {
            reset_at: Some(2_000_000_000)
        }
    );
    assert_eq!(
        rate_limit_backoff(&err, 1_999_999_900),
        Some(Duration::from_secs(100))
    );
    let rate = client.rate_limit();
    assert_eq!(rate.remaining, Some(0));
    assert_eq!(rate.backoff(1_999_999_900), Some(Duration::from_secs(100)));

    // 403 次级速率限制（Retry-After）→ RateLimited{reset_at = now + 60}。
    let before = unix_now();
    let err = client.get_json::<Value>("/secondary-403").unwrap_err();
    let after = unix_now();
    match err {
        GitHubError::RateLimited {
            reset_at: Some(reset),
        } => {
            assert!(
                reset >= before + 60 && reset <= after + 60,
                "reset={reset} before={before} after={after}"
            );
            assert_eq!(
                rate_limit_backoff(
                    &GitHubError::RateLimited {
                        reset_at: Some(reset)
                    },
                    reset - 10
                ),
                Some(Duration::from_secs(10))
            );
        }
        other => panic!("expected secondary rate limit, got {other:?}"),
    }
    assert_eq!(client.rate_limit().retry_after, Some(60));

    // 403 普通权限错误 → Http{403}。
    let err = client.get_json::<Value>("/forbidden-403").unwrap_err();
    assert_eq!(
        err,
        GitHubError::Http {
            status: 403,
            message: "Resource not accessible by integration".to_string()
        }
    );
    assert_eq!(rate_limit_backoff(&err, 0), None);

    // 429 + Retry-After → RateLimited{reset_at ≈ now + 30}。
    let before = unix_now();
    let err = client.get_json::<Value>("/too-many-429").unwrap_err();
    let after = unix_now();
    match err {
        GitHubError::RateLimited {
            reset_at: Some(reset),
        } => {
            assert!(
                reset >= before + 30 && reset <= after + 30,
                "reset={reset} before={before} after={after}"
            );
        }
        other => panic!("expected 429 rate limit, got {other:?}"),
    }
    assert_eq!(client.rate_limit().retry_after, Some(30));

    // 500 → Http{500}。
    let err = client.get_json::<Value>("/server-500").unwrap_err();
    assert_eq!(
        err,
        GitHubError::Http {
            status: 500,
            message: "boom".to_string()
        }
    );

    // 200 但 body 不是 JSON → Json。
    let err = client.get_json::<Value>("/bad-json").unwrap_err();
    assert!(matches!(err, GitHubError::Json(_)), "{err:?}");

    // 连接失败 → Network。
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let bad_host = GitHubHost::from_base_url(&format!("http://127.0.0.1:{port}")).unwrap();
    let bad_client =
        GitHubClient::with_token(bad_host, SecretToken::new("token-for-network")).unwrap();
    let err = bad_client.get_json::<Value>("/user").unwrap_err();
    assert!(matches!(err, GitHubError::Network(_)), "{err:?}");
    assert!(!format!("{err} {err:?}").contains("token-for-network"));

    // RateLimit 辅助：退避时长优先 Retry-After，其次 reset_at。
    let exhausted = RateLimit {
        remaining: Some(0),
        reset_at: Some(1_234),
        ..RateLimit::default()
    };
    assert_eq!(exhausted.backoff(1_200), Some(Duration::from_secs(34)));
    let with_retry = RateLimit {
        remaining: Some(2),
        reset_at: Some(1_234),
        retry_after: Some(7),
        ..RateLimit::default()
    };
    assert_eq!(with_retry.backoff(1_200), Some(Duration::from_secs(7)));
    assert_eq!(rate_limit_backoff(&GitHubError::AuthExpired, 0), None);
}

#[test]
fn graphql_error_envelope_is_classified() {
    let server = MockServer::start(|req, _ix| match req.path() {
        "/graphql" => MockResponse::json(
            200,
            r#"{"data":null,"errors":[{"message":"Could not resolve to a Repository with the name 'octo/missing'."},{"message":"second error"}]}"#,
        ),
        other => panic!("unexpected path {other}"),
    });
    let client =
        GitHubClient::with_token(server.host(), SecretToken::new("graphql-token")).unwrap();
    let err = client
        .graphql::<Value>("query { viewer { login } }", json!({}))
        .unwrap_err();
    match err {
        GitHubError::GraphQl { message } => {
            assert!(
                message.contains("Could not resolve to a Repository"),
                "{message}"
            );
            assert!(message.contains("second error"), "{message}");
        }
        other => panic!("expected GraphQl error, got {other:?}"),
    }
}
