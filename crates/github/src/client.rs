//! GitHub REST / GraphQL API 客户端（docs/plan.md §10.14）。
//!
//! - REST：GET（ETag 条件请求缓存：`If-None-Match` → 304 复用 body）/
//!   POST / PATCH；
//! - GraphQL：POST query + variables；
//! - rate limit：解析 `x-ratelimit-*` 与 `Retry-After`，401 → AuthExpired、
//!   403/429 → RateLimited{reset_at}（主/次速率限制分类）；
//! - token 只放在 `Authorization: Bearer` 请求头，绝不进 URL / 日志 /
//!   `Debug` / 错误消息。

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::blocking::{Client, RequestBuilder};
use reqwest::header::{ETAG, HeaderMap, IF_NONE_MATCH};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::GitHubError;
use crate::host::GitHubHost;
use crate::models::{
    AuthenticatedUser, BranchRef, CheckRunsResponse, CheckStatus, CombinedStatusResponse,
    CommitVerification, GpgKey, Label, PrFilter, PrState, PullRequest, PullRequestDetail,
    PullRequestFile, PullRequestFiles, RepositoryRef, SshSigningKey, User,
};
use crate::secret::{SecretToken, redact_text, truncate_chars};

const API_VERSION: &str = "2022-11-28";
const ACCEPT_JSON: &str = "application/vnd.github+json";
const USER_AGENT_VALUE: &str = concat!("bosk-github/", env!("CARGO_PKG_VERSION"));
/// PR 列表 GraphQL 分页大小（每页最多 100）。
pub const PR_LIST_PAGE_SIZE: usize = 100;
/// PR 列表 GraphQL 最多翻页数（上限 300 条，避免一次刷新打满 rate limit）。
pub const PR_LIST_MAX_PAGES: usize = 3;
/// PR 文件列表 REST 每页条数（GitHub 上限 100）。
pub const PR_FILES_PAGE_SIZE: usize = 100;
/// PR 文件列表最多翻页数（上限 500 个文件；超出标记 truncated 降级）。
pub const PR_FILES_MAX_PAGES: usize = 5;

/// 构造带超时与 User-Agent 的 blocking HTTP 客户端。
pub(crate) fn build_http_client() -> Result<Client, GitHubError> {
    Client::builder()
        .user_agent(USER_AGENT_VALUE)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|err| GitHubError::Network(format!("HTTP client 初始化失败：{err}")))
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn json_parse_error(
    err: &serde_json::Error,
    secret: Option<&SecretToken>,
) -> GitHubError {
    GitHubError::Json(truncate_chars(&redact_text(&err.to_string(), secret), 300))
}

/// 展开 reqwest 错误链（底层原因常在 `source()` 里）。
pub(crate) fn describe_reqwest_error(err: &reqwest::Error, secret: Option<&SecretToken>) -> String {
    let mut message = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    redact_text(&message, secret)
}

/// 最近一次响应解析出的 rate limit 状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RateLimit {
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub used: Option<u64>,
    /// `x-ratelimit-reset`（Unix 秒）。
    pub reset_at: Option<u64>,
    pub resource: Option<String>,
    /// `Retry-After`（秒；429 / 次级速率限制）。
    pub retry_after: Option<u64>,
}

impl RateLimit {
    fn from_headers(headers: &HeaderMap) -> Self {
        Self {
            limit: header_u64(headers, "x-ratelimit-limit"),
            remaining: header_u64(headers, "x-ratelimit-remaining"),
            used: header_u64(headers, "x-ratelimit-used"),
            reset_at: header_u64(headers, "x-ratelimit-reset"),
            resource: headers
                .get("x-ratelimit-resource")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
            retry_after: header_u64(headers, "retry-after"),
        }
    }

    fn has_any(&self) -> bool {
        self.limit.is_some()
            || self.remaining.is_some()
            || self.used.is_some()
            || self.reset_at.is_some()
            || self.resource.is_some()
            || self.retry_after.is_some()
    }

    /// 当前是否需要退避；返回应等待的时长。
    pub fn backoff(&self, now_unix: u64) -> Option<Duration> {
        if let Some(secs) = self.retry_after {
            return Some(Duration::from_secs(secs));
        }
        if self.remaining == Some(0) {
            return self
                .reset_at
                .map(|reset| Duration::from_secs(reset.saturating_sub(now_unix)));
        }
        None
    }
}

fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// 带条件请求元信息的 GET 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiResponse<T> {
    pub status: u16,
    pub value: T,
    pub etag: Option<String>,
    /// true = 服务端返回 304，`value` 复用缓存 body 重新解析。
    pub not_modified: bool,
}

#[derive(Debug, Clone)]
struct CacheEntry {
    etag: String,
    body: Vec<u8>,
}

struct RawResponse {
    status: u16,
    etag: Option<String>,
    body: Vec<u8>,
}

/// GitHub REST / GraphQL 客户端（一个实例绑定一个 host + 可选 token）。
pub struct GitHubClient {
    host: GitHubHost,
    http: Client,
    token: Option<SecretToken>,
    cache: Mutex<HashMap<String, CacheEntry>>,
    rate_limit: Mutex<RateLimit>,
}

impl fmt::Debug for GitHubClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubClient")
            .field("host", &self.host)
            .field("authenticated", &self.token.is_some())
            .field("token", &"<redacted>")
            .field("rate_limit", &self.rate_limit())
            .finish()
    }
}

impl GitHubClient {
    /// 未认证客户端（OAuth / 公共端点）。
    pub fn new(host: GitHubHost) -> Result<Self, GitHubError> {
        Self::build(host, None)
    }

    /// 带 token 的客户端（token 只进 Authorization 请求头）。
    pub fn with_token(host: GitHubHost, token: SecretToken) -> Result<Self, GitHubError> {
        Self::build(host, Some(token))
    }

    fn build(host: GitHubHost, token: Option<SecretToken>) -> Result<Self, GitHubError> {
        Ok(Self {
            host,
            http: build_http_client()?,
            token,
            cache: Mutex::new(HashMap::new()),
            rate_limit: Mutex::new(RateLimit::default()),
        })
    }

    pub fn host(&self) -> &GitHubHost {
        &self.host
    }

    /// 最近一次响应解析出的 rate limit（未收到响应时全为 `None`）。
    pub fn rate_limit(&self) -> RateLimit {
        self.rate_limit
            .lock()
            .expect("rate limit mutex poisoned")
            .clone()
    }

    fn apply_api_headers(&self, req: RequestBuilder) -> RequestBuilder {
        let req = req
            .header("Accept", ACCEPT_JSON)
            .header("X-GitHub-Api-Version", API_VERSION);
        match &self.token {
            Some(token) => req.bearer_auth(token.expose()),
            None => req,
        }
    }

    /// 清空 ETag 缓存（任何写操作后调用，避免陈旧读）。
    pub fn clear_cache(&self) {
        self.cache
            .lock()
            .expect("etag cache mutex poisoned")
            .clear();
    }

    fn send_raw(&self, req: RequestBuilder) -> Result<RawResponse, GitHubError> {
        let response = req.send().map_err(|err| {
            GitHubError::Network(describe_reqwest_error(&err, self.token.as_ref()))
        })?;
        let status = response.status().as_u16();
        let rate = RateLimit::from_headers(response.headers());
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = response
            .bytes()
            .map_err(|err| GitHubError::Network(describe_reqwest_error(&err, self.token.as_ref())))?
            .to_vec();
        if rate.has_any() {
            *self.rate_limit.lock().expect("rate limit mutex poisoned") = rate.clone();
        }
        if status >= 400 {
            return Err(classify_http_error(
                status,
                &rate,
                &body,
                self.token.as_ref(),
                unix_now(),
            ));
        }
        if (300..400).contains(&status) && status != StatusCode::NOT_MODIFIED.as_u16() {
            return Err(GitHubError::Http {
                status,
                message: "未预期的重定向响应".to_string(),
            });
        }
        Ok(RawResponse { status, etag, body })
    }

    /// GET JSON，带 ETag 缓存：首次 200 缓存 body + ETag；之后带
    /// `If-None-Match`，若 304 则复用缓存 body（不重新下载）。
    pub fn get_json_with_meta<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<ApiResponse<T>, GitHubError> {
        let url = self.host.rest_url(path);
        let cached_etag = {
            let cache = self.cache.lock().expect("etag cache mutex poisoned");
            cache.get(&url).map(|entry| entry.etag.clone())
        };
        let mut req = self.apply_api_headers(self.http.get(&url));
        if let Some(etag) = &cached_etag {
            req = req.header(IF_NONE_MATCH, etag);
        }
        let raw = self.send_raw(req)?;
        match raw.status {
            status if status == StatusCode::NOT_MODIFIED.as_u16() => {
                let entry = self
                    .cache
                    .lock()
                    .expect("etag cache mutex poisoned")
                    .get(&url)
                    .cloned()
                    .ok_or_else(|| GitHubError::Http {
                        status,
                        message: "收到 304 但没有缓存响应".to_string(),
                    })?;
                let value = serde_json::from_slice(&entry.body)
                    .map_err(|err| json_parse_error(&err, self.token.as_ref()))?;
                Ok(ApiResponse {
                    status,
                    value,
                    etag: Some(entry.etag),
                    not_modified: true,
                })
            }
            status if (200..300).contains(&status) => {
                let RawResponse { etag, body, .. } = raw;
                let value = parse_json_body::<T>(&body, self.token.as_ref())?;
                {
                    let mut cache = self.cache.lock().expect("etag cache mutex poisoned");
                    if let Some(etag) = &etag {
                        cache.insert(
                            url,
                            CacheEntry {
                                etag: etag.clone(),
                                body,
                            },
                        );
                    } else {
                        cache.remove(&url);
                    }
                }
                Ok(ApiResponse {
                    status,
                    value,
                    etag,
                    not_modified: false,
                })
            }
            status => Err(GitHubError::Http {
                status,
                message: "未预期的 HTTP 状态".to_string(),
            }),
        }
    }

    /// GET JSON（自动使用 ETag 缓存）。
    pub fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, GitHubError> {
        self.get_json_with_meta(path).map(|response| response.value)
    }

    fn write_json<B, T>(&self, method: Method, path: &str, body: &B) -> Result<T, GitHubError>
    where
        B: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        let url = self.host.rest_url(path);
        self.clear_cache();
        let payload =
            serde_json::to_vec(body).map_err(|err| json_parse_error(&err, self.token.as_ref()))?;
        let req = self
            .apply_api_headers(self.http.request(method, &url))
            .header("Content-Type", "application/json")
            .body(payload);
        let raw = self.send_raw(req)?;
        parse_json_body::<T>(&raw.body, self.token.as_ref())
    }

    /// REST POST JSON。
    pub fn post_json<B, T>(&self, path: &str, body: &B) -> Result<T, GitHubError>
    where
        B: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        self.write_json(Method::POST, path, body)
    }

    /// REST PATCH JSON。
    pub fn patch_json<B, T>(&self, path: &str, body: &B) -> Result<T, GitHubError>
    where
        B: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        self.write_json(Method::PATCH, path, body)
    }

    /// REST PUT JSON（PR merge 等）。
    pub fn put_json<B, T>(&self, path: &str, body: &B) -> Result<T, GitHubError>
    where
        B: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        self.write_json(Method::PUT, path, body)
    }

    /// REST DELETE（带 JSON 请求体，如移除 requested reviewers）。
    pub fn delete_json<B, T>(&self, path: &str, body: &B) -> Result<T, GitHubError>
    where
        B: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        self.write_json(Method::DELETE, path, body)
    }

    /// 无请求体的 POST（如 check-runs rerun；接受 2xx 空响应）。
    pub fn post_empty(&self, path: &str) -> Result<(), GitHubError> {
        let url = self.host.rest_url(path);
        self.clear_cache();
        let req = self.apply_api_headers(self.http.post(&url));
        let _ = self.send_raw(req)?;
        Ok(())
    }

    /// 无请求体的 DELETE（如删除分支 ref；接受 2xx 空响应）。
    pub fn delete_empty(&self, path: &str) -> Result<(), GitHubError> {
        let url = self.host.rest_url(path);
        self.clear_cache();
        let req = self.apply_api_headers(self.http.delete(&url));
        let _ = self.send_raw(req)?;
        Ok(())
    }

    /// GraphQL POST（query + variables），返回 `data` 反序列化结果。
    pub fn graphql<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<T, GitHubError> {
        let payload = serde_json::json!({
            "query": query,
            "variables": variables,
        });
        let body = serde_json::to_vec(&payload)
            .map_err(|err| json_parse_error(&err, self.token.as_ref()))?;
        let req = self
            .apply_api_headers(self.http.post(&self.host.graphql_url))
            .header("Content-Type", "application/json")
            .body(body);
        let raw = self.send_raw(req)?;
        let envelope: GraphQlEnvelope = serde_json::from_slice(&raw.body)
            .map_err(|err| json_parse_error(&err, self.token.as_ref()))?;
        if let Some(errors) = &envelope.errors
            && !errors.is_empty()
        {
            let mut messages: Vec<String> = errors
                .iter()
                .map(|entry| redact_text(entry.message.trim(), self.token.as_ref()))
                .filter(|message| !message.is_empty())
                .collect();
            if messages.is_empty() {
                messages.push("GraphQL 返回未知错误".to_string());
            }
            return Err(GitHubError::GraphQl {
                message: truncate_chars(&messages.join("; "), 300),
            });
        }
        let data = envelope.data.ok_or_else(|| GitHubError::GraphQl {
            message: "GraphQL 响应缺少 data".to_string(),
        })?;
        serde_json::from_value(data).map_err(|err| json_parse_error(&err, self.token.as_ref()))
    }

    /// `GET /user`（PAT / token 校验；401 → [`GitHubError::AuthExpired`]）。
    pub fn get_authenticated_user(&self) -> Result<AuthenticatedUser, GitHubError> {
        self.get_json("/user")
    }

    // -----------------------------------------------------------------------
    // 签名公钥管理（issue #105 / docs/plan.md §10.15）
    // -----------------------------------------------------------------------

    /// 列出当前账号已上传的 GPG 公钥：`GET /user/gpg_keys`。
    pub fn list_gpg_keys(&self) -> Result<Vec<GpgKey>, GitHubError> {
        self.get_json("/user/gpg_keys")
    }

    /// 上传 GPG 公钥：`POST /user/gpg_keys`（body: `{ armored_public_key, name? }`）。
    pub fn create_gpg_key(
        &self,
        armored_public_key: &str,
        name: Option<&str>,
    ) -> Result<GpgKey, GitHubError> {
        if armored_public_key.trim().is_empty() {
            return Err(GitHubError::Config("GPG 公钥不能为空".to_string()));
        }
        #[derive(Serialize)]
        struct Request<'a> {
            armored_public_key: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            name: Option<&'a str>,
        }
        let request = Request {
            armored_public_key,
            name: name.map(str::trim).filter(|name| !name.is_empty()),
        };
        self.post_json("/user/gpg_keys", &request)
    }

    /// 删除已上传的 GPG 公钥：`DELETE /user/gpg_keys/{id}`。
    pub fn delete_gpg_key(&self, id: u64) -> Result<(), GitHubError> {
        self.delete_empty(&format!("/user/gpg_keys/{id}"))
    }

    /// 列出当前账号已上传的 SSH 签名公钥：`GET /user/ssh_signing_keys`。
    pub fn list_ssh_signing_keys(&self) -> Result<Vec<SshSigningKey>, GitHubError> {
        self.get_json("/user/ssh_signing_keys")
    }

    /// 上传 SSH 签名公钥：`POST /user/ssh_signing_keys`（body: `{ key, title? }`）。
    pub fn create_ssh_signing_key(
        &self,
        key: &str,
        title: Option<&str>,
    ) -> Result<SshSigningKey, GitHubError> {
        if key.trim().is_empty() {
            return Err(GitHubError::Config("SSH 公钥不能为空".to_string()));
        }
        #[derive(Serialize)]
        struct Request<'a> {
            key: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            title: Option<&'a str>,
        }
        let request = Request {
            key: key.trim(),
            title: title.map(str::trim).filter(|title| !title.is_empty()),
        };
        self.post_json("/user/ssh_signing_keys", &request)
    }

    /// 删除已上传的 SSH 签名公钥：`DELETE /user/ssh_signing_keys/{id}`。
    pub fn delete_ssh_signing_key(&self, id: u64) -> Result<(), GitHubError> {
        self.delete_empty(&format!("/user/ssh_signing_keys/{id}"))
    }

    /// 读取某个提交的 GitHub 验证状态：
    /// `GET /repos/{owner}/{repo}/commits/{ref}` → `commit.verification`。
    pub fn get_commit_verification(
        &self,
        owner: &str,
        repo: &str,
        git_ref: &str,
    ) -> Result<CommitVerification, GitHubError> {
        if owner.trim().is_empty() || repo.trim().is_empty() {
            return Err(GitHubError::Config("owner/repo 不能为空".to_string()));
        }
        if git_ref.trim().is_empty() {
            return Err(GitHubError::Config("commit ref 不能为空".to_string()));
        }
        let path = format!("/repos/{owner}/{repo}/commits/{git_ref}");
        let response: CommitResponse = self.get_json(&path)?;
        Ok(response
            .commit
            .and_then(|commit| commit.verification)
            .unwrap_or_default())
    }

    /// PR 列表：`GET /repos/{owner}/{repo}/pulls?state=...`。
    pub fn list_pull_requests(
        &self,
        owner: &str,
        repo: &str,
        state: PrState,
    ) -> Result<Vec<PullRequest>, GitHubError> {
        let path = format!(
            "/repos/{owner}/{repo}/pulls?state={}&per_page=100",
            state.as_str()
        );
        self.get_json(&path)
    }

    /// PR 详情：`GET /repos/{owner}/{repo}/pulls/{number}`。
    pub fn get_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
    ) -> Result<PullRequestDetail, GitHubError> {
        self.get_json(&format!("/repos/{owner}/{repo}/pulls/{number}"))
    }

    /// commit checks：`GET /repos/{owner}/{repo}/commits/{ref}/check-runs`。
    /// `git_ref` 建议传 commit SHA（含 `/` 的分支名需先 URL 编码）。
    pub fn get_check_runs(
        &self,
        owner: &str,
        repo: &str,
        git_ref: &str,
    ) -> Result<CheckStatus, GitHubError> {
        let path = format!("/repos/{owner}/{repo}/commits/{git_ref}/check-runs?per_page=100");
        let response: CheckRunsResponse = self.get_json(&path)?;
        Ok(CheckStatus::from_check_runs_response(response))
    }

    /// commit combined status：`GET /repos/{owner}/{repo}/commits/{ref}/status`。
    pub fn get_combined_status(
        &self,
        owner: &str,
        repo: &str,
        git_ref: &str,
    ) -> Result<CheckStatus, GitHubError> {
        let path = format!("/repos/{owner}/{repo}/commits/{git_ref}/status");
        let response: CombinedStatusResponse = self.get_json(&path)?;
        Ok(CheckStatus::from_combined_status(response))
    }

    /// PR checks 汇总：同时读取 check-runs 与 combined status 并合并
    /// （任一接口失败时用另一接口的结果，两者都失败返回第一个错误）。
    pub fn get_pr_checks(
        &self,
        owner: &str,
        repo: &str,
        git_ref: &str,
    ) -> Result<CheckStatus, GitHubError> {
        let runs = self.get_check_runs(owner, repo, git_ref);
        let statuses = self.get_combined_status(owner, repo, git_ref);
        match (runs, statuses) {
            (Ok(runs), Ok(statuses)) => Ok(runs.combine(statuses)),
            (Ok(runs), Err(_)) | (Err(_), Ok(runs)) => Ok(runs),
            (Err(first), Err(_)) => Err(first),
        }
    }

    /// PR 文件列表（`GET /repos/{owner}/{repo}/pulls/{number}/files`，分页）。
    /// 达到 `max_pages` 上限且最后一页仍满页时 `truncated = true`。
    pub fn get_pull_request_files(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        max_pages: usize,
    ) -> Result<PullRequestFiles, GitHubError> {
        let max_pages = max_pages.max(1);
        let mut files = Vec::new();
        let mut truncated = false;
        for page in 1..=max_pages {
            let path = format!(
                "/repos/{owner}/{repo}/pulls/{number}/files?per_page={PR_FILES_PAGE_SIZE}&page={page}"
            );
            let batch: Vec<PullRequestFile> = self.get_json(&path)?;
            let full_page = batch.len() >= PR_FILES_PAGE_SIZE;
            files.extend(batch);
            if !full_page {
                break;
            }
            if page == max_pages {
                truncated = true;
            }
        }
        Ok(PullRequestFiles { files, truncated })
    }

    /// PR 列表（GraphQL；含评论数 / fork head repo / draft 标记，按更新时间倒序）。
    /// 分页上限 [`PR_LIST_MAX_PAGES`] 页（每页 [`PR_LIST_PAGE_SIZE`]）。
    pub fn list_pull_requests_graphql(
        &self,
        owner: &str,
        repo: &str,
        filter: PrFilter,
    ) -> Result<Vec<PullRequest>, GitHubError> {
        let mut results = Vec::new();
        let mut after: Option<String> = None;
        for _page in 0..PR_LIST_MAX_PAGES {
            let variables = serde_json::json!({
                "owner": owner,
                "name": repo,
                "states": filter.graphql_states(),
                "first": PR_LIST_PAGE_SIZE,
                "after": after,
            });
            let data: GqlPrEnvelope = self.graphql(PR_LIST_QUERY, variables)?;
            let connection = data
                .repository
                .and_then(|repo| repo.pull_requests)
                .unwrap_or_default();
            let received = connection.nodes.len();
            for node in connection.nodes {
                let pr = map_gql_pull_request(node);
                if filter.matches(&pr) {
                    results.push(pr);
                }
            }
            let page_info = connection.page_info.unwrap_or_default();
            if !page_info.has_next_page || received == 0 {
                break;
            }
            let Some(cursor) = page_info.end_cursor else {
                break;
            };
            after = Some(cursor);
        }
        Ok(results)
    }

    /// 按 head 分支名查询 PR（GraphQL `headRefName`，覆盖 OPEN/CLOSED/MERGED，
    /// 包含 fork PR；调用方再按 head repo 精确匹配当前本地仓库）。
    pub fn find_pull_requests_for_branch(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
    ) -> Result<Vec<PullRequest>, GitHubError> {
        let mut results = Vec::new();
        let mut after: Option<String> = None;
        for _page in 0..PR_LIST_MAX_PAGES {
            let variables = serde_json::json!({
                "owner": owner,
                "name": repo,
                "branch": branch,
                "first": 50,
                "after": after,
            });
            let data: GqlPrEnvelope = self.graphql(PR_BRANCH_QUERY, variables)?;
            let connection = data
                .repository
                .and_then(|repo| repo.pull_requests)
                .unwrap_or_default();
            let received = connection.nodes.len();
            for node in connection.nodes {
                results.push(map_gql_pull_request(node));
            }
            let page_info = connection.page_info.unwrap_or_default();
            if !page_info.has_next_page || received == 0 {
                break;
            }
            let Some(cursor) = page_info.end_cursor else {
                break;
            };
            after = Some(cursor);
        }
        Ok(results)
    }
}

#[derive(Debug, Deserialize)]
struct CommitResponse {
    #[serde(default)]
    commit: Option<CommitResponseInner>,
}

#[derive(Debug, Deserialize)]
struct CommitResponseInner {
    #[serde(default)]
    verification: Option<CommitVerification>,
}

const PR_LIST_QUERY: &str = r#"
query($owner: String!, $name: String!, $states: [PullRequestState!], $first: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: $first, states: $states, orderBy: {field: UPDATED_AT, direction: DESC}, after: $after) {
      pageInfo { hasNextPage endCursor }
      nodes {
        number
        title
        state
        isDraft
        merged
        mergedAt
        updatedAt
        url
        body
        author { login }
        headRefName
        headRepository { nameWithOwner owner { login } url isFork }
        baseRefName
        baseRepository { nameWithOwner owner { login } url isFork }
        comments { totalCount }
        labels(first: 20) { nodes { name color } }
      }
    }
  }
}
"#;

const PR_BRANCH_QUERY: &str = r#"
query($owner: String!, $name: String!, $branch: String!, $first: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: $first, headRefName: $branch, states: [OPEN, CLOSED, MERGED], orderBy: {field: UPDATED_AT, direction: DESC}, after: $after) {
      pageInfo { hasNextPage endCursor }
      nodes {
        number
        title
        state
        isDraft
        merged
        mergedAt
        updatedAt
        url
        body
        author { login }
        headRefName
        headRepository { nameWithOwner owner { login } url isFork }
        baseRefName
        baseRepository { nameWithOwner owner { login } url isFork }
        comments { totalCount }
        labels(first: 20) { nodes { name color } }
      }
    }
  }
}
"#;

#[derive(Debug, Deserialize)]
struct GqlPrEnvelope {
    repository: Option<GqlPrRepository>,
}

#[derive(Debug, Deserialize)]
struct GqlPrRepository {
    #[serde(rename = "pullRequests")]
    pull_requests: Option<GqlPrConnection>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlPrConnection {
    #[serde(rename = "pageInfo")]
    page_info: Option<GqlPageInfo>,
    nodes: Vec<GqlPullRequest>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlPageInfo {
    #[serde(rename = "hasNextPage")]
    has_next_page: bool,
    #[serde(rename = "endCursor")]
    end_cursor: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlPullRequest {
    number: u64,
    title: String,
    state: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
    merged: bool,
    #[serde(rename = "mergedAt")]
    merged_at: Option<String>,
    #[serde(rename = "updatedAt")]
    updated_at: Option<String>,
    url: String,
    body: Option<String>,
    author: Option<GqlAuthor>,
    #[serde(rename = "headRefName")]
    head_ref_name: String,
    #[serde(rename = "headRepository")]
    head_repository: Option<GqlRepo>,
    #[serde(rename = "baseRefName")]
    base_ref_name: String,
    #[serde(rename = "baseRepository")]
    base_repository: Option<GqlRepo>,
    comments: Option<GqlTotalCount>,
    labels: Option<GqlLabels>,
}

#[derive(Debug, Deserialize)]
struct GqlAuthor {
    login: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlRepo {
    #[serde(rename = "nameWithOwner")]
    name_with_owner: Option<String>,
    owner: Option<GqlAuthor>,
    url: Option<String>,
    #[serde(rename = "isFork")]
    is_fork: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlTotalCount {
    #[serde(rename = "totalCount")]
    total_count: u64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlLabels {
    nodes: Vec<GqlLabel>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlLabel {
    name: String,
    color: Option<String>,
}

fn map_gql_repo(repo: GqlRepo) -> RepositoryRef {
    let full_name = repo.name_with_owner.unwrap_or_default();
    let mut parts = full_name.splitn(2, '/');
    let owner_from_name = parts.next().unwrap_or("").to_string();
    let name_from_name = parts.next().unwrap_or("").to_string();
    let owner_login = repo
        .owner
        .map(|owner| owner.login)
        .filter(|login| !login.is_empty())
        .unwrap_or(owner_from_name);
    let owner = if owner_login.is_empty() {
        None
    } else {
        Some(User {
            login: owner_login,
            ..User::default()
        })
    };
    RepositoryRef {
        id: None,
        name: if name_from_name.is_empty() {
            full_name.clone()
        } else {
            name_from_name
        },
        full_name,
        owner,
        html_url: repo.url,
        clone_url: None,
        ssh_url: None,
        fork: repo.is_fork,
    }
}

fn make_branch_ref(ref_name: String, repo: Option<RepositoryRef>) -> BranchRef {
    let owner = repo
        .as_ref()
        .and_then(|repo| repo.owner.as_ref())
        .map(|user| user.login.clone())
        .or_else(|| {
            repo.as_ref()
                .and_then(|repo| repo.full_name.split('/').next())
                .map(str::to_string)
        });
    let label = owner.map(|owner| format!("{owner}:{ref_name}"));
    BranchRef {
        ref_name,
        sha: String::new(),
        label,
        repo,
    }
}

fn map_gql_pull_request(node: GqlPullRequest) -> PullRequest {
    let merged = node.merged || node.merged_at.is_some();
    let head_repo = node.head_repository.map(map_gql_repo);
    let base_repo = node.base_repository.map(map_gql_repo);
    let head = Some(make_branch_ref(node.head_ref_name, head_repo));
    let base = Some(make_branch_ref(node.base_ref_name, base_repo));
    let labels = node
        .labels
        .map(|labels| {
            labels
                .nodes
                .into_iter()
                .map(|label| Label {
                    id: None,
                    name: label.name,
                    color: label.color,
                    description: None,
                })
                .collect()
        })
        .unwrap_or_default();
    PullRequest {
        number: node.number,
        title: node.title,
        state: if merged {
            "closed".to_string()
        } else {
            node.state.to_ascii_lowercase()
        },
        draft: node.is_draft,
        merged,
        merged_at: node.merged_at,
        user: node.author.map(|author| User {
            login: author.login,
            ..User::default()
        }),
        head,
        base,
        html_url: node.url,
        body: node.body,
        created_at: None,
        updated_at: node.updated_at,
        labels,
        comments: node
            .comments
            .map(|comments| comments.total_count)
            .unwrap_or(0),
        review_comments: 0,
    }
}

#[derive(Debug, serde::Deserialize)]
struct GraphQlEnvelope {
    #[serde(default)]
    data: Option<serde_json::Value>,
    #[serde(default)]
    errors: Option<Vec<GraphQlErrorEntry>>,
}

#[derive(Debug, serde::Deserialize)]
struct GraphQlErrorEntry {
    #[serde(default)]
    message: String,
}

fn parse_json_body<T: DeserializeOwned>(
    body: &[u8],
    secret: Option<&SecretToken>,
) -> Result<T, GitHubError> {
    let bytes: &[u8] = if body.is_empty() { b"null" } else { body };
    serde_json::from_slice(bytes).map_err(|err| json_parse_error(&err, secret))
}

fn body_error_message(body: &[u8], secret: Option<&SecretToken>, status: u16) -> String {
    let raw = if body.is_empty() {
        format!("HTTP {status}")
    } else if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
        let base = value
            .get("message")
            .and_then(|message| message.as_str())
            .or_else(|| {
                value
                    .get("error_description")
                    .and_then(|value| value.as_str())
            })
            .map(str::to_string)
            .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_string());
        // 422 等校验错误常把具体原因放在 `errors[]`（例如
        // `Can not approve your own pull request`），一并拼进可读消息。
        let details: Vec<String> = value
            .get("errors")
            .and_then(|errors| errors.as_array())
            .map(|errors| {
                errors
                    .iter()
                    .filter_map(|entry| {
                        let message = entry
                            .get("message")
                            .and_then(|message| message.as_str())
                            .map(str::trim)
                            .filter(|message| !message.is_empty());
                        let field = entry.get("field").and_then(|field| field.as_str());
                        let code = entry.get("code").and_then(|code| code.as_str());
                        match (message, field, code) {
                            (Some(message), Some(field), _) => Some(format!("{field}: {message}")),
                            (Some(message), None, _) => Some(message.to_string()),
                            (None, Some(field), Some(code)) => Some(format!("{field}: {code}")),
                            (None, Some(field), None) => Some(field.to_string()),
                            (None, None, Some(code)) => Some(code.to_string()),
                            (None, None, None) => None,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        if details.is_empty() {
            base
        } else {
            format!("{base}: {}", details.join("; "))
        }
    } else {
        String::from_utf8_lossy(body).trim().to_string()
    };
    truncate_chars(&redact_text(&raw, secret), 300)
}

fn reset_at_from(rate: &RateLimit, now_unix: u64) -> Option<u64> {
    rate.retry_after
        .map(|secs| now_unix.saturating_add(secs))
        .or(rate.reset_at)
}

fn classify_http_error(
    status: u16,
    rate: &RateLimit,
    body: &[u8],
    secret: Option<&SecretToken>,
    now_unix: u64,
) -> GitHubError {
    match status {
        401 => GitHubError::AuthExpired,
        429 => GitHubError::RateLimited {
            reset_at: reset_at_from(rate, now_unix),
        },
        403 => {
            let message = body_error_message(body, secret, status);
            let lower = message.to_ascii_lowercase();
            let rate_limited = rate.remaining == Some(0)
                || rate.retry_after.is_some()
                || lower.contains("rate limit");
            if rate_limited {
                GitHubError::RateLimited {
                    reset_at: reset_at_from(rate, now_unix),
                }
            } else {
                GitHubError::Http { status, message }
            }
        }
        _ => GitHubError::Http {
            status,
            message: body_error_message(body, secret, status),
        },
    }
}

/// 给定 `RateLimited` 错误，计算应等待的退避时长（`reset_at` 缺失时为 `None`）。
pub fn rate_limit_backoff(error: &GitHubError, now_unix: u64) -> Option<Duration> {
    match error {
        GitHubError::RateLimited {
            reset_at: Some(reset),
        } => Some(Duration::from_secs(reset.saturating_sub(now_unix))),
        _ => None,
    }
}
