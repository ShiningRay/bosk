//! PR 面板 API 扩展测试（#66）：GraphQL PR 列表/分支查询、REST 详情（fork
//! base/head）、PR 文件分页、checks 汇总——全部走本地 mock HTTP server。

mod common;

use common::{MockResponse, MockServer};
use github::{CheckState, GitHubClient, GitHubHost, PR_FILES_PAGE_SIZE, PrFilter, SecretToken};
use serde_json::{Value, json};

#[allow(clippy::too_many_arguments)]
fn pr_node(
    number: u64,
    title: &str,
    state: &str,
    draft: bool,
    merged: bool,
    branch: &str,
    head_repo: &str,
    comments: u64,
) -> Value {
    json!({
        "number": number,
        "title": title,
        "state": state,
        "isDraft": draft,
        "merged": merged,
        "mergedAt": if merged { Some("2027-01-02T03:04:05Z") } else { None },
        "updatedAt": "2027-01-02T04:05:06Z",
        "url": format!("https://github.com/ShiningRay/bosk/pull/{number}"),
        "body": format!("body of #{number}"),
        "author": {"login": "octocat"},
        "headRefName": branch,
        "headRepository": {
            "nameWithOwner": head_repo,
            "owner": {"login": head_repo.split('/').next().unwrap_or("")},
            "url": format!("https://github.com/{head_repo}"),
            "isFork": head_repo != "ShiningRay/bosk",
        },
        "baseRefName": "main",
        "baseRepository": {
            "nameWithOwner": "ShiningRay/bosk",
            "owner": {"login": "ShiningRay"},
            "url": "https://github.com/ShiningRay/bosk",
            "isFork": false,
        },
        "comments": {"totalCount": comments},
        "labels": {"nodes": [{"name": "area:ui", "color": "1d76db"}]},
        "milestone": {"title": "v1.0"},
    })
}

fn gql_page(nodes: Vec<Value>, has_next: bool, cursor: Option<&str>) -> MockResponse {
    MockResponse::json(
        200,
        json!({
            "data": {
                "repository": {
                    "pullRequests": {
                        "pageInfo": {"hasNextPage": has_next, "endCursor": cursor},
                        "nodes": nodes,
                    }
                }
            }
        })
        .to_string(),
    )
}

fn pr_server() -> MockServer {
    MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("POST", "/graphql") => {
            let body: Value = serde_json::from_slice(&req.body).expect("graphql json body");
            let query = body["query"].as_str().unwrap_or("");
            let vars = &body["variables"];
            if query.contains("headRefName: $branch") {
                assert_eq!(vars["branch"], "feature/fork");
                return gql_page(
                    vec![pr_node(
                        66,
                        "Fork PR for feature branch",
                        "OPEN",
                        false,
                        false,
                        "feature/fork",
                        "contributor/bosk",
                        2,
                    )],
                    false,
                    None,
                );
            }
            let states: Vec<String> = vars["states"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .map(|item| item.as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default();
            match states.first().map(String::as_str) {
                Some("OPEN") => {
                    if vars["after"].as_str() == Some("cursor-1") {
                        gql_page(
                            vec![pr_node(
                                3,
                                "Draft PR page 2",
                                "OPEN",
                                true,
                                false,
                                "feature/draft",
                                "ShiningRay/bosk",
                                0,
                            )],
                            false,
                            None,
                        )
                    } else {
                        gql_page(
                            vec![
                                pr_node(
                                    1,
                                    "Open PR",
                                    "OPEN",
                                    false,
                                    false,
                                    "feature/open",
                                    "ShiningRay/bosk",
                                    5,
                                ),
                                pr_node(
                                    2,
                                    "Draft PR",
                                    "OPEN",
                                    true,
                                    false,
                                    "feature/draft",
                                    "ShiningRay/bosk",
                                    1,
                                ),
                            ],
                            true,
                            Some("cursor-1"),
                        )
                    }
                }
                Some("MERGED") => gql_page(
                    vec![pr_node(
                        10,
                        "Merged PR",
                        "MERGED",
                        false,
                        true,
                        "feature/merged",
                        "ShiningRay/bosk",
                        4,
                    )],
                    false,
                    None,
                ),
                Some("CLOSED") => gql_page(
                    vec![pr_node(
                        11,
                        "Closed PR",
                        "CLOSED",
                        false,
                        false,
                        "feature/closed",
                        "ShiningRay/bosk",
                        0,
                    )],
                    false,
                    None,
                ),
                other => panic!("unexpected graphql states {other:?}"),
            }
        }
        ("GET", "/repos/ShiningRay/bosk/pulls/7") => MockResponse::json(
            200,
            r#"{
                "number": 7,
                "title": "Fork PR detail",
                "state": "open",
                "draft": false,
                "merged": false,
                "merged_at": null,
                "user": {"id": 1, "login": "author"},
                "head": {
                    "ref": "feature/fork",
                    "sha": "headsha",
                    "label": "contributor:feature/fork",
                    "repo": {
                        "id": 99,
                        "name": "bosk",
                        "full_name": "contributor/bosk",
                        "owner": {"login": "contributor"},
                        "html_url": "https://github.com/contributor/bosk",
                        "fork": true
                    }
                },
                "base": {
                    "ref": "main",
                    "sha": "basesha",
                    "label": "ShiningRay:main",
                    "repo": {
                        "id": 100,
                        "name": "bosk",
                        "full_name": "ShiningRay/bosk",
                        "owner": {"login": "ShiningRay"},
                        "html_url": "https://github.com/ShiningRay/bosk",
                        "fork": false
                    }
                },
                "html_url": "https://github.com/ShiningRay/bosk/pull/7",
                "body": "fork pr body",
                "created_at": "2027-01-01T00:00:00Z",
                "updated_at": "2027-01-02T00:00:00Z",
                "labels": [{"name": "bug", "color": "d73a4a"}],
                "comments": 3,
                "review_comments": 2,
                "additions": 20,
                "deletions": 4,
                "changed_files": 2,
                "mergeable": true,
                "mergeable_state": "clean",
                "requested_reviewers": [{"id": 2, "login": "reviewer"}],
                "assignees": [{"id": 3, "login": "assignee"}],
                "milestone": {"id": 4, "number": 2, "title": "v1.0", "state": "open"}
            }"#,
        ),
        ("GET", "/repos/ShiningRay/bosk/pulls/7/files") => {
            let target = req.target.as_str();
            if target.ends_with("page=1") {
                let files: Vec<Value> = (0..PR_FILES_PAGE_SIZE)
                    .map(|i| {
                        json!({
                            "filename": format!("src/file_{i:03}.rs"),
                            "status": "modified",
                            "additions": 1,
                            "deletions": 0,
                            "changes": 1,
                            "patch": "@@ -1,1 +1,2 @@\n line\n+new line\n",
                        })
                    })
                    .collect();
                MockResponse::json(200, Value::Array(files).to_string())
            } else if target.ends_with("page=2") {
                MockResponse::json(
                    200,
                    json!([
                        {
                            "filename": "src/renamed.rs",
                            "previous_filename": "src/old.rs",
                            "status": "renamed",
                            "additions": 2,
                            "deletions": 1,
                            "changes": 3,
                            "patch": "@@ -1,2 +1,3 @@\n-a\n+b\n+c\n"
                        },
                        {
                            "filename": "assets/logo.png",
                            "status": "added",
                            "additions": 0,
                            "deletions": 0,
                            "changes": 0,
                            "patch": null
                        }
                    ])
                    .to_string(),
                )
            } else {
                panic!("unexpected files target {target}")
            }
        }
        ("GET", "/repos/ShiningRay/bosk/commits/headsha/check-runs") => MockResponse::json(
            200,
            r#"{
                "total_count": 3,
                "check_runs": [
                    {"id": 1, "name": "build", "status": "completed", "conclusion": "success", "html_url": "https://github.com/ShiningRay/bosk/runs/1"},
                    {"id": 2, "name": "test", "status": "in_progress", "conclusion": null, "html_url": "https://github.com/ShiningRay/bosk/runs/2"},
                    {"id": 3, "name": "lint", "status": "completed", "conclusion": "failure", "details_url": "https://ci.example/3"}
                ]
            }"#,
        ),
        ("GET", "/repos/ShiningRay/bosk/commits/headsha/status") => MockResponse::json(
            200,
            r#"{
                "state": "success",
                "total_count": 1,
                "statuses": [
                    {"context": "ci/build", "state": "success", "target_url": "https://ci.example/status"}
                ]
            }"#,
        ),
        (method, path) => panic!("unexpected request {method} {path}"),
    })
}

#[test]
fn graphql_pr_list_filters_pagination_and_branch_query() {
    let server = pr_server();
    let client = GitHubClient::with_token(server.host(), SecretToken::new("good-token")).unwrap();

    // Open：两页（cursor 翻页），包含 draft（Draft 过滤在本地区分）。
    let open = client
        .list_pull_requests_graphql("ShiningRay", "bosk", PrFilter::Open)
        .unwrap();
    assert_eq!(
        open.iter().map(|pr| pr.number).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    let first = &open[0];
    assert_eq!(first.title, "Open PR");
    assert!(!first.draft);
    assert!(!first.is_merged());
    assert_eq!(first.comments, 5);
    assert_eq!(first.user.as_ref().unwrap().login, "octocat");
    assert_eq!(first.updated_at.as_deref(), Some("2027-01-02T04:05:06Z"));
    assert_eq!(first.labels[0].name, "area:ui");
    assert_eq!(
        first
            .head
            .as_ref()
            .unwrap()
            .repo
            .as_ref()
            .unwrap()
            .full_name,
        "ShiningRay/bosk"
    );
    assert_eq!(
        first
            .base
            .as_ref()
            .unwrap()
            .repo
            .as_ref()
            .unwrap()
            .full_name,
        "ShiningRay/bosk"
    );
    assert_eq!(first.head.as_ref().unwrap().ref_name, "feature/open");

    // Draft：只保留 draft。
    let drafts = client
        .list_pull_requests_graphql("ShiningRay", "bosk", PrFilter::Draft)
        .unwrap();
    assert_eq!(
        drafts.iter().map(|pr| pr.number).collect::<Vec<_>>(),
        vec![2, 3]
    );
    assert!(drafts.iter().all(|pr| pr.draft));

    // Merged：GraphQL MERGED → state=closed + merged=true。
    let merged = client
        .list_pull_requests_graphql("ShiningRay", "bosk", PrFilter::Merged)
        .unwrap();
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].number, 10);
    assert_eq!(merged[0].state, "closed");
    assert!(merged[0].is_merged());
    assert_eq!(merged[0].comments, 4);

    // Closed：未合并且 closed。
    let closed = client
        .list_pull_requests_graphql("ShiningRay", "bosk", PrFilter::Closed)
        .unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].number, 11);
    assert!(!closed[0].is_merged());

    // 分支查询：fork PR 的 head/base 信息完整。
    let branch = client
        .find_pull_requests_for_branch("ShiningRay", "bosk", "feature/fork")
        .unwrap();
    assert_eq!(branch.len(), 1);
    let pr = &branch[0];
    assert_eq!(pr.number, 66);
    assert_eq!(
        pr.head.as_ref().unwrap().repo.as_ref().unwrap().full_name,
        "contributor/bosk"
    );
    assert!(pr.head.as_ref().unwrap().repo.as_ref().unwrap().fork);
    assert_eq!(
        pr.base.as_ref().unwrap().repo.as_ref().unwrap().full_name,
        "ShiningRay/bosk"
    );

    // 认证：token 只在 Authorization 头，不出现在 URL。
    let requests = server.requests();
    assert!(requests.len() >= 6);
    for request in &requests {
        assert!(
            !request.target.contains("good-token"),
            "token leaked into URL: {}",
            request.target
        );
        assert_eq!(
            request.header("authorization"),
            Some("Bearer good-token"),
            "missing auth header on {}",
            request.target
        );
    }
    // 分页请求携带 after 变量。
    let graphql_requests: Vec<_> = requests
        .iter()
        .filter(|request| request.path() == "/graphql")
        .collect();
    let bodies: Vec<Value> = graphql_requests
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert!(
        bodies
            .iter()
            .any(|body| body["variables"]["after"] == "cursor-1")
    );
    assert!(
        bodies
            .iter()
            .any(|body| body["variables"]["branch"] == "feature/fork")
    );
}

#[test]
fn rest_pr_detail_fork_base_head_files_and_checks() {
    let server = pr_server();
    let client = GitHubClient::with_token(server.host(), SecretToken::new("good-token")).unwrap();

    // PR 详情：fork head / base + assignees / requested_reviewers / mergeability。
    let detail = client.get_pull_request("ShiningRay", "bosk", 7).unwrap();
    assert_eq!(detail.pull.number, 7);
    assert_eq!(detail.pull.comments, 3);
    assert_eq!(detail.pull.review_comments, 2);
    let head = detail.pull.head.as_ref().unwrap();
    assert_eq!(head.ref_name, "feature/fork");
    assert_eq!(head.repo.as_ref().unwrap().full_name, "contributor/bosk");
    assert!(head.repo.as_ref().unwrap().fork);
    assert_eq!(
        head.repo.as_ref().unwrap().owner.as_ref().unwrap().login,
        "contributor"
    );
    let base = detail.pull.base.as_ref().unwrap();
    assert_eq!(base.repo.as_ref().unwrap().full_name, "ShiningRay/bosk");
    assert_eq!(detail.assignees[0].login, "assignee");
    assert_eq!(detail.requested_reviewers[0].login, "reviewer");
    assert_eq!(detail.mergeable, Some(true));
    assert_eq!(detail.mergeable_state.as_deref(), Some("clean"));
    assert_eq!(detail.milestone.as_ref().unwrap().title, "v1.0");
    assert_eq!(detail.additions, Some(20));
    assert_eq!(detail.changed_files, Some(2));

    // 文件列表分页：2 页 = 100 + 2；max_pages=1 时截断标记。
    let all = client
        .get_pull_request_files("ShiningRay", "bosk", 7, 5)
        .unwrap();
    assert_eq!(all.files.len(), PR_FILES_PAGE_SIZE + 2);
    assert!(!all.truncated);
    assert_eq!(all.files[0].filename, "src/file_000.rs");
    let renamed = &all.files[PR_FILES_PAGE_SIZE];
    assert_eq!(renamed.status, "renamed");
    assert_eq!(renamed.previous_filename.as_deref(), Some("src/old.rs"));
    assert!(renamed.patch.is_some());
    let binary = &all.files[PR_FILES_PAGE_SIZE + 1];
    assert_eq!(binary.filename, "assets/logo.png");
    assert!(binary.patch.is_none());

    let capped = client
        .get_pull_request_files("ShiningRay", "bosk", 7, 1)
        .unwrap();
    assert_eq!(capped.files.len(), PR_FILES_PAGE_SIZE);
    assert!(capped.truncated);

    // checks 汇总：check-runs（success/pending/failure）+ combined status（success）。
    let checks = client
        .get_pr_checks("ShiningRay", "bosk", "headsha")
        .unwrap();
    assert_eq!(checks.state, CheckState::Failure);
    assert_eq!(
        (checks.total, checks.passed, checks.failing, checks.pending),
        (4, 2, 1, 1)
    );
    let entries: Vec<_> = checks
        .check_runs
        .iter()
        .map(|run| (run.name.as_str(), run.state()))
        .collect();
    assert!(entries.contains(&("build", CheckState::Success)));
    assert!(entries.contains(&("test", CheckState::Pending)));
    assert!(entries.contains(&("lint", CheckState::Failure)));
    assert!(entries.contains(&("ci/build", CheckState::Success)));
    let lint = checks
        .check_runs
        .iter()
        .find(|run| run.name == "lint")
        .unwrap();
    assert_eq!(lint.details_url.as_deref(), Some("https://ci.example/3"));
    let build = checks
        .check_runs
        .iter()
        .find(|run| run.name == "build")
        .unwrap();
    assert_eq!(
        build.html_url.as_deref(),
        Some("https://github.com/ShiningRay/bosk/runs/1")
    );
}

#[test]
fn host_from_base_url_keeps_mock_endpoints_local() {
    // 防御：mock base URL 只用于测试（真实 GHE 走 GitHubHost::parse）。
    let host = GitHubHost::from_base_url("http://127.0.0.1:9/").unwrap();
    assert_eq!(
        host.rest_url("/repos/o/r/pulls"),
        "http://127.0.0.1:9/repos/o/r/pulls"
    );
    assert_eq!(host.graphql_url, "http://127.0.0.1:9/graphql");
}

/// 真实 GitHub API 冒烟（手工运行；不联网的 CI 默认 ignored）：
/// `BOSK_GITHUB_SMOKE_TOKEN=$(gh auth token) cargo test -p github --test pr_api -- --ignored`
#[test]
#[ignore = "manual real GitHub smoke: set BOSK_GITHUB_SMOKE_TOKEN (gh auth token)"]
fn real_github_smoke_pr_list_detail_files_checks() {
    let token = std::env::var("BOSK_GITHUB_SMOKE_TOKEN")
        .expect("set BOSK_GITHUB_SMOKE_TOKEN to a GitHub token");
    let client =
        GitHubClient::with_token(GitHubHost::github_com(), SecretToken::new(token)).unwrap();
    // 当前仓库历史 PR 均为 merged（GraphQL states=[MERGED]）。
    let merged = client
        .list_pull_requests_graphql("ShiningRay", "bosk", PrFilter::Merged)
        .unwrap();
    assert!(!merged.is_empty(), "real repo should have merged PRs");
    let pr = merged
        .iter()
        .find(|pr| pr.number == 97)
        .unwrap_or(&merged[0]);
    assert!(!pr.title.is_empty());
    assert!(
        pr.html_url
            .starts_with("https://github.com/ShiningRay/bosk/pull/")
    );
    assert!(pr.user.is_some());
    assert!(pr.is_merged());
    let head_repo = pr.head.as_ref().unwrap().repo.as_ref().unwrap();
    assert_eq!(head_repo.full_name, "ShiningRay/bosk");
    let detail = client
        .get_pull_request("ShiningRay", "bosk", pr.number)
        .unwrap();
    assert_eq!(detail.pull.number, pr.number);
    assert!(detail.pull.head.is_some());
    assert!(detail.pull.base.is_some());
    let files = client
        .get_pull_request_files("ShiningRay", "bosk", pr.number, 2)
        .unwrap();
    assert!(!files.files.is_empty());
    assert!(
        files.files.iter().any(|file| file.patch.is_some()),
        "expected at least one text patch in PR files"
    );
    let head_sha = detail
        .pull
        .head
        .as_ref()
        .map(|head| head.sha.clone())
        .unwrap_or_default();
    if !head_sha.is_empty() {
        let checks = client
            .get_pr_checks("ShiningRay", "bosk", &head_sha)
            .unwrap();
        assert_eq!(
            checks.total,
            checks.passed + checks.pending + checks.failing
        );
    }
    let branch = pr.head.as_ref().unwrap().ref_name.clone();
    let branch_prs = client
        .find_pull_requests_for_branch("ShiningRay", "bosk", &branch)
        .unwrap();
    assert!(
        branch_prs.iter().any(|item| item.number == pr.number),
        "branch query should find PR for head branch {branch}"
    );
}
