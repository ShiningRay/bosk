//! 通知 / My Work / checks rerun mock API 集成测试（issue #68）：
//! 本地 mock HTTP server（不联网）断言 GraphQL 查询与 REST rerun 请求的
//! method / path / body，并验证解析结果。

mod common;

use common::{MockResponse, MockServer};
use github::{
    CheckRun, CheckStatus, GitHubClient, MyWorkCategory, MyWorkFilter, NotificationDetector,
    NotificationKind, RerunMode, SecretToken, filter_my_work, plan_check_rerun,
};
use serde_json::{Value, json};

fn parse_body(request: &common::RecordedRequest) -> Value {
    serde_json::from_slice(&request.body).expect("json request body")
}

#[test]
fn watched_pr_graphql_parses_reviewers_reviews_and_checks() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("POST", "/graphql") => {
            let body = parse_body(req);
            let query = body["query"].as_str().unwrap_or_default();
            assert!(
                query.contains("reviewRequests") && query.contains("statusCheckRollup"),
                "watch query must request reviewers / checks: {query}"
            );
            assert_eq!(body["variables"]["owner"], "o");
            assert_eq!(body["variables"]["name"], "r");
            assert_eq!(body["variables"]["first"], 100);
            MockResponse::json(
                200,
                json!({
                    "data": {
                        "repository": {
                            "pullRequests": {
                                "pageInfo": {"hasNextPage": false, "endCursor": null},
                                "nodes": [
                                    {
                                        "number": 7,
                                        "title": "Add notifications",
                                        "url": "https://github.com/o/r/pull/7",
                                        "state": "OPEN",
                                        "isDraft": false,
                                        "merged": false,
                                        "updatedAt": "2027-01-02T03:04:05Z",
                                        "headRefName": "feature/notify",
                                        "author": {"login": "alice"},
                                        "reviewRequests": {
                                            "nodes": [
                                                {"requestedReviewer": {"login": "me"}},
                                                {"requestedReviewer": {"name": "Core Team", "slug": "core"}}
                                            ]
                                        },
                                        "reviews": {
                                            "nodes": [
                                                {"author": {"login": "bob"}, "state": "APPROVED"},
                                                {"author": {"login": "carol"}, "state": "CHANGES_REQUESTED"}
                                            ]
                                        },
                                        "commits": {
                                            "nodes": [
                                                {
                                                    "commit": {
                                                        "oid": "headsha7",
                                                        "statusCheckRollup": {"state": "FAILURE"}
                                                    }
                                                }
                                            ]
                                        }
                                    }
                                ]
                            }
                        }
                    }
                })
                .to_string(),
            )
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client =
        GitHubClient::with_token(server.host(), SecretToken::new("ghp_mock_token")).unwrap();
    let states = client.get_watched_pull_requests("o", "r").unwrap();
    assert_eq!(states.len(), 1);
    let pr = &states[0];
    assert_eq!(pr.number, 7);
    assert!(pr.is_open());
    assert_eq!(pr.author.as_deref(), Some("alice"));
    assert_eq!(pr.head_ref.as_deref(), Some("feature/notify"));
    assert_eq!(pr.head_sha.as_deref(), Some("headsha7"));
    assert_eq!(pr.requested_reviewers, vec!["me", "core"]);
    assert_eq!(pr.latest_verdicts().len(), 2);
    assert!(pr.checks_failed());
    assert_eq!(pr.checks_state, Some(github::CheckState::Failure));

    // 通知检测：四类高信号信号均可从解析结果分类出来（PR 作者 alice，
    // 当前账号 me 被请求 review，因此 approved / changes_requested 也算相关）。
    let mut detector = NotificationDetector::new();
    let events = detector.detect("github.com", "o/r", "me", &states);
    let kinds: Vec<NotificationKind> = events.iter().map(|event| event.kind).collect();
    assert!(kinds.contains(&NotificationKind::ReviewRequested));
    assert!(kinds.contains(&NotificationKind::Approved));
    assert!(kinds.contains(&NotificationKind::ChangesRequested));
    assert!(kinds.contains(&NotificationKind::ChecksFailed));
    assert_eq!(events[0].repo, "o/r");
    assert_eq!(events[0].branch.as_deref(), Some("feature/notify"));
    // 第二次相同快照不重复通知。
    assert!(
        detector
            .detect("github.com", "o/r", "me", &states)
            .is_empty()
    );
}

#[test]
fn my_work_single_graphql_query_parses_and_filters_categories() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("POST", "/graphql") => {
            let body = parse_body(req);
            let query = body["query"].as_str().unwrap_or_default();
            assert!(query.contains("authored: search"));
            assert!(query.contains("reviewRequested: search"));
            assert!(query.contains("assigned: search"));
            assert_eq!(body["variables"]["authored"], "is:pr is:open author:@me");
            assert_eq!(
                body["variables"]["reviewRequested"],
                "is:pr is:open review-requested:@me"
            );
            assert_eq!(body["variables"]["assigned"], "is:pr is:open assignee:@me");
            assert_eq!(body["variables"]["first"], 50);
            let pr = |repo: &str,
                      number: u64,
                      title: &str,
                      updated: &str,
                      state: &str,
                      draft: bool,
                      rollup: &str| {
                json!({
                    "number": number,
                    "title": title,
                    "state": state,
                    "isDraft": draft,
                    "merged": false,
                    "url": format!("https://github.com/{repo}/pull/{number}"),
                    "updatedAt": updated,
                    "headRefName": format!("feature/{number}"),
                    "baseRefName": "main",
                    "reviewDecision": "REVIEW_REQUIRED",
                    "author": {"login": "me"},
                    "repository": {"nameWithOwner": repo},
                    "commits": {
                        "nodes": [
                            {"commit": {"statusCheckRollup": {"state": rollup}}}
                        ]
                    }
                })
            };
            MockResponse::json(
                200,
                json!({
                    "data": {
                        "authored": {
                            "nodes": [
                                pr("o/a", 1, "Authored PR", "2027-01-02T00:00:00Z", "OPEN", false, "SUCCESS"),
                                // 非 PullRequest node（inline fragment 为空对象）应被忽略。
                                {}
                            ]
                        },
                        "reviewRequested": {
                            "nodes": [
                                pr("o/b", 2, "Review PR", "2027-01-03T00:00:00Z", "OPEN", true, "FAILURE"),
                                pr("o/a", 1, "Authored PR", "2027-01-02T00:00:00Z", "OPEN", false, "SUCCESS")
                            ]
                        },
                        "assigned": {
                            "nodes": [
                                pr("o/c", 3, "Assigned PR", "2027-01-01T00:00:00Z", "OPEN", false, "PENDING")
                            ]
                        }
                    }
                })
                .to_string(),
            )
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client =
        GitHubClient::with_token(server.host(), SecretToken::new("ghp_mock_token")).unwrap();
    let items = client.get_my_work().unwrap();
    assert_eq!(items.len(), 3);
    // 按 updatedAt 倒序。
    assert_eq!(
        items.iter().map(|item| item.number).collect::<Vec<_>>(),
        vec![2, 1, 3]
    );
    let pr1 = items.iter().find(|item| item.number == 1).unwrap();
    assert_eq!(pr1.repo, "o/a");
    assert_eq!(
        pr1.categories,
        vec![MyWorkCategory::Authored, MyWorkCategory::ReviewRequested]
    );
    assert_eq!(pr1.checks_state, Some(github::CheckState::Success));
    assert_eq!(pr1.display_state(), "Open");
    let pr2 = items.iter().find(|item| item.number == 2).unwrap();
    assert_eq!(pr2.display_state(), "Draft");
    assert_eq!(pr2.checks_state, Some(github::CheckState::Failure));

    // 客户端筛选。
    assert_eq!(
        filter_my_work(&items, MyWorkFilter::Authored)
            .iter()
            .map(|item| item.number)
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(
        filter_my_work(&items, MyWorkFilter::ReviewRequested)
            .iter()
            .map(|item| item.number)
            .collect::<Vec<_>>(),
        vec![2, 1]
    );
    assert_eq!(
        filter_my_work(&items, MyWorkFilter::Assigned)
            .iter()
            .map(|item| item.number)
            .collect::<Vec<_>>(),
        vec![3]
    );
    assert_eq!(filter_my_work(&items, MyWorkFilter::All).len(), 3);
}

#[test]
fn rerun_requests_use_expected_rest_method_path_and_empty_body() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        (
            "POST",
            "/repos/o/r/actions/runs/500/rerun-failed-jobs"
            | "/repos/o/r/actions/runs/500/rerun"
            | "/repos/o/r/check-runs/21/rerequest"
            | "/repos/o/r/actions/runs/700/rerun",
        ) => MockResponse::empty(201),
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client =
        GitHubClient::with_token(server.host(), SecretToken::new("ghp_mock_token")).unwrap();
    let checks = CheckStatus::from_check_runs(vec![
        CheckRun {
            id: Some(10),
            name: "build".into(),
            status: "completed".into(),
            conclusion: Some("success".into()),
            details_url: Some("https://github.com/o/r/actions/runs/500/job/1".into()),
            html_url: None,
            started_at: None,
            completed_at: None,
        },
        CheckRun {
            id: Some(11),
            name: "test-a".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            details_url: Some("https://github.com/o/r/actions/runs/500/job/2".into()),
            html_url: None,
            started_at: None,
            completed_at: None,
        },
        CheckRun {
            id: Some(12),
            name: "test-b".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            details_url: Some("https://github.com/o/r/actions/runs/500/job/3".into()),
            html_url: None,
            started_at: None,
            completed_at: None,
        },
        CheckRun {
            id: Some(21),
            name: "lint".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            details_url: None,
            html_url: None,
            started_at: None,
            completed_at: None,
        },
    ]);

    // 失败 checks：workflow run 去重 → rerun-failed-jobs + check-run rerequest。
    let plan = plan_check_rerun(&checks, RerunMode::FailedOnly);
    assert_eq!(plan.len(), 2);
    let sent = client
        .rerun_checks("o", "r", &checks, RerunMode::FailedOnly)
        .unwrap();
    assert_eq!(sent.len(), 2);
    let recorded = server.requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(
        recorded[0].path(),
        "/repos/o/r/actions/runs/500/rerun-failed-jobs"
    );
    assert!(recorded[0].body.is_empty(), "rerun-failed-jobs has no body");
    assert_eq!(recorded[1].method, "POST");
    assert_eq!(recorded[1].path(), "/repos/o/r/check-runs/21/rerequest");
    assert!(
        recorded[1].body.is_empty(),
        "check-run rerequest has no body"
    );
    for request in &recorded {
        assert_eq!(
            request.header("authorization"),
            Some("Bearer ghp_mock_token"),
            "token only in Authorization header"
        );
        assert!(
            !request.target.contains("ghp_"),
            "token must never appear in URL"
        );
    }

    // 全部 checks：workflow run 走 /rerun，check-run 走 rerequest。
    client
        .rerun_checks("o", "r", &checks, RerunMode::All)
        .unwrap();
    let recorded = server.requests();
    assert_eq!(recorded.len(), 4);
    assert_eq!(recorded[2].method, "POST");
    assert_eq!(recorded[2].path(), "/repos/o/r/actions/runs/500/rerun");
    assert!(recorded[2].body.is_empty());
    assert_eq!(recorded[3].path(), "/repos/o/r/check-runs/21/rerequest");
}

#[test]
fn rerun_errors_are_returned_without_leaking_token() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("POST", "/repos/o/r/actions/runs/9/rerun-failed-jobs") => MockResponse::json(
            403,
            json!({"message": "Resource not accessible by integration"}).to_string(),
        ),
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client = GitHubClient::with_token(server.host(), SecretToken::new("ghp_secret")).unwrap();
    let checks = CheckStatus::from_check_runs(vec![CheckRun {
        id: Some(1),
        name: "ci".into(),
        status: "completed".into(),
        conclusion: Some("failure".into()),
        details_url: Some("https://github.com/o/r/actions/runs/9/job/1".into()),
        html_url: None,
        started_at: None,
        completed_at: None,
    }]);
    let err = client
        .rerun_checks("o", "r", &checks, RerunMode::FailedOnly)
        .unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("403") || text.contains("Resource not accessible"),
        "{text}"
    );
    assert!(!text.contains("ghp_secret"), "{text}");
}
