//! 签名公钥与提交验证 API 测试（issue #105）：
//! - `GET/POST/DELETE /user/gpg_keys`
//! - `GET/POST/DELETE /user/ssh_signing_keys`
//! - `GET /repos/{owner}/{repo}/commits/{ref}` 的 `commit.verification`
//!
//! 全部走本地 mock HTTP server（不联网），断言 method / path / body / 鉴权
//! 请求头、错误映射与 token 不泄漏。

mod common;

use common::{MockResponse, MockServer, RecordedRequest};
use github::{CommitVerification, GitHubClient, GitHubError, SecretToken, ssh_key_blob};
use serde_json::{Value, json};

const TOKEN: &str = "ghp_mock_signing_token_should_not_leak";

fn parse_body(request: &RecordedRequest) -> Value {
    serde_json::from_slice(&request.body).expect("json request body")
}

fn assert_bearer(request: &RecordedRequest) {
    assert_eq!(
        request.header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str()),
        "token 只应出现在 Authorization 请求头"
    );
    assert!(
        !request.target.contains(TOKEN),
        "token 绝不应进入 URL：{}",
        request.target
    );
    assert_eq!(
        request.header("x-github-api-version"),
        Some("2022-11-28"),
        "API 版本头"
    );
    assert_eq!(
        request.header("accept"),
        Some("application/vnd.github+json"),
        "Accept 头"
    );
}

#[test]
fn gpg_keys_list_create_delete_requests_and_parsing() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("GET", "/user/gpg_keys") => {
            assert_bearer(req);
            MockResponse::json(
                200,
                json!([
                    {
                        "id": 3,
                        "key_id": "9DC6B398BC89DDC4",
                        "fingerprint": "CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4",
                        "name": "Bosk Gpg Tester",
                        "emails": [
                            {"email": "gpg-tester@example.com", "verified": true},
                            {"email": "second@example.com", "verified": false}
                        ],
                        "raw_key": "-----BEGIN PGP PUBLIC KEY BLOCK-----\n...\n-----END PGP PUBLIC KEY BLOCK-----",
                        "created_at": "2027-01-02T03:04:05Z",
                        "expires_at": null,
                        "revoked": false,
                        "can_sign": true
                    },
                    {
                        "id": 4,
                        "key_id": "0123456789ABCDEF",
                        "fingerprint": "1111111111111111111111111111111111111111",
                        "name": null,
                        "emails": ["plain@example.com"],
                        "created_at": "2027-01-03T03:04:05Z",
                        "expires_at": "2028-01-03T03:04:05Z",
                        "revoked": true,
                        "can_sign": false
                    }
                ])
                .to_string(),
            )
        }
        ("POST", "/user/gpg_keys") => {
            assert_bearer(req);
            let body = parse_body(req);
            let armored = body["armored_public_key"]
                .as_str()
                .expect("armored_public_key body");
            assert!(armored.starts_with("-----BEGIN PGP PUBLIC KEY BLOCK-----"));
            assert_eq!(body["name"], "Bosk Gpg Tester");
            MockResponse::json(
                201,
                json!({
                    "id": 9,
                    "key_id": "9DC6B398BC89DDC4",
                    "fingerprint": "CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4",
                    "name": "Bosk Gpg Tester",
                    "emails": [{"email": "gpg-tester@example.com", "verified": true}],
                    "raw_key": armored,
                    "created_at": "2027-01-04T00:00:00Z",
                    "expires_at": null,
                    "revoked": false,
                    "can_sign": true
                })
                .to_string(),
            )
        }
        ("DELETE", "/user/gpg_keys/9") => {
            assert_bearer(req);
            MockResponse::empty(204)
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client = GitHubClient::with_token(server.host(), SecretToken::new(TOKEN)).unwrap();

    let keys = client.list_gpg_keys().expect("list gpg keys");
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0].id, 3);
    assert_eq!(keys[0].key_id, "9DC6B398BC89DDC4");
    assert_eq!(
        keys[0].fingerprint,
        "CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4"
    );
    assert_eq!(keys[0].name.as_deref(), Some("Bosk Gpg Tester"));
    assert_eq!(
        keys[0].emails,
        vec!["gpg-tester@example.com", "second@example.com"]
    );
    assert!(
        keys[0]
            .raw_key
            .as_deref()
            .unwrap()
            .contains("BEGIN PGP PUBLIC KEY")
    );
    assert!(keys[0].can_sign);
    assert!(!keys[0].revoked);
    assert_eq!(keys[1].emails, vec!["plain@example.com"]);
    assert!(keys[1].revoked);
    assert!(keys[0].matches_fingerprint_or_id("cf7c82970da1b18e036f0df19dc6b398bc89ddc4"));
    assert!(keys[0].matches_fingerprint_or_id("9dc6b398bc89ddc4"));
    assert!(!keys[0].matches_fingerprint_or_id("0000000000000000"));

    let created = client
        .create_gpg_key(
            "-----BEGIN PGP PUBLIC KEY BLOCK-----\nAAA\n-----END PGP PUBLIC KEY BLOCK-----",
            Some("Bosk Gpg Tester"),
        )
        .expect("create gpg key");
    assert_eq!(created.id, 9);
    assert_eq!(created.emails, vec!["gpg-tester@example.com"]);

    client.delete_gpg_key(9).expect("delete gpg key");
    assert_eq!(server.request_count(), 3);

    // 空公钥在本地就被拒绝，不发出网络请求。
    let empty = client.create_gpg_key("   ", None).expect_err("empty key");
    assert!(matches!(empty, GitHubError::Config(_)), "{empty:?}");
    assert_eq!(server.request_count(), 3);
}

#[test]
fn gpg_key_upload_error_is_classified_and_token_redacted() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("POST", "/user/gpg_keys") => {
            assert_bearer(req);
            let body = parse_body(req);
            assert!(body.get("name").is_none(), "name 缺省时不发送 name 字段");
            MockResponse::json(
                422,
                json!({
                    "message": format!("invalid key: token {TOKEN} echoed"),
                    "errors": [{"field": "armored_public_key", "message": "is invalid"}]
                })
                .to_string(),
            )
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client = GitHubClient::with_token(server.host(), SecretToken::new(TOKEN)).unwrap();
    let error = client
        .create_gpg_key(
            "-----BEGIN PGP PUBLIC KEY BLOCK-----\nBAD\n-----END PGP PUBLIC KEY BLOCK-----",
            None,
        )
        .expect_err("422 must fail");
    assert!(
        matches!(&error, GitHubError::Http { status: 422, .. }),
        "{error:?}"
    );
    let display = error.to_string();
    let debug = format!("{error:?}");
    assert!(
        !display.contains(TOKEN),
        "Display 不得泄漏 token：{display}"
    );
    assert!(!debug.contains(TOKEN), "Debug 不得泄漏 token：{debug}");
    assert!(display.contains("invalid key"), "{display}");
    assert!(!format!("{client:?}").contains(TOKEN), "client Debug 脱敏");
    assert!(format!("{client:?}").contains("<redacted>"));
}

#[test]
fn ssh_signing_keys_list_create_delete_and_auth_errors() {
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("GET", "/user/ssh_signing_keys") => {
            assert_bearer(req);
            MockResponse::json(
                200,
                json!([
                    {
                        "id": 2,
                        "key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyData tester@example.com",
                        "title": "id_ed25519.pub",
                        "created_at": "2027-01-02T03:04:05Z",
                        "expires_at": null
                    }
                ])
                .to_string(),
            )
        }
        ("POST", "/user/ssh_signing_keys") => {
            assert_bearer(req);
            let body = parse_body(req);
            assert_eq!(
                body["key"],
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyData tester@example.com"
            );
            assert_eq!(body["title"], "id_ed25519.pub");
            MockResponse::json(
                201,
                json!({
                    "id": 5,
                    "key": body["key"],
                    "title": body["title"],
                    "created_at": "2027-01-03T00:00:00Z",
                    "expires_at": null
                })
                .to_string(),
            )
        }
        ("DELETE", "/user/ssh_signing_keys/5") => {
            assert_bearer(req);
            MockResponse::empty(204)
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client = GitHubClient::with_token(server.host(), SecretToken::new(TOKEN)).unwrap();

    let keys = client
        .list_ssh_signing_keys()
        .expect("list ssh signing keys");
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].id, 2);
    assert_eq!(keys[0].title.as_deref(), Some("id_ed25519.pub"));
    assert_eq!(
        keys[0].key_blob(),
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyData"
    );
    assert_eq!(
        ssh_key_blob("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyData other comment"),
        keys[0].key_blob()
    );

    let created = client
        .create_ssh_signing_key(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyData tester@example.com",
            Some("id_ed25519.pub"),
        )
        .expect("create ssh signing key");
    assert_eq!(created.id, 5);
    client.delete_ssh_signing_key(5).expect("delete ssh key");
    assert_eq!(server.request_count(), 3);

    let empty = client
        .create_ssh_signing_key(" ", None)
        .expect_err("empty key");
    assert!(matches!(empty, GitHubError::Config(_)), "{empty:?}");

    // 401 → AuthExpired，且响应体 / 错误里不含 token。
    let unauthorized = MockServer::start(|_req, _ix| {
        MockResponse::json(401, json!({"message": "Bad credentials"}).to_string())
    });
    let client = GitHubClient::with_token(unauthorized.host(), SecretToken::new(TOKEN)).unwrap();
    let err = client.list_ssh_signing_keys().expect_err("401");
    assert_eq!(err, GitHubError::AuthExpired);
    assert!(!err.to_string().contains(TOKEN));
}

#[derive(Clone, Copy)]
enum VerificationCase {
    Verified,
    UnverifiedEmail,
    NoUser,
    UnknownKey,
    BadEmail,
    ExpiredKey,
    MissingVerification,
}

fn verification_json(case: VerificationCase) -> Value {
    match case {
        VerificationCase::Verified => json!({
            "sha": "1111111111111111111111111111111111111111",
            "commit": {
                "verification": {
                    "verified": true,
                    "reason": "valid",
                    "signature": "-----BEGIN PGP SIGNATURE-----\n...\n-----END PGP SIGNATURE-----",
                    "payload": "tree ...\n",
                    "verified_at": "2027-01-02T03:04:05Z"
                }
            }
        }),
        VerificationCase::UnverifiedEmail => json!({
            "commit": {
                "verification": {
                    "verified": false,
                    "reason": "unverified_email",
                    "signature": "-----BEGIN PGP SIGNATURE-----",
                    "payload": "tree ...",
                    "verified_at": null
                }
            }
        }),
        VerificationCase::NoUser => unverified("no_user"),
        VerificationCase::UnknownKey => unverified("unknown_key"),
        VerificationCase::BadEmail => unverified("bad_email"),
        VerificationCase::ExpiredKey => unverified("expired_key"),
        VerificationCase::MissingVerification => json!({
            "sha": "1111111111111111111111111111111111111111",
            "commit": {"message": "no verification block"}
        }),
    }
}

fn unverified(reason: &str) -> Value {
    json!({
        "commit": {
            "verification": {
                "verified": false,
                "reason": reason,
                "signature": null,
                "payload": null,
                "verified_at": null
            }
        }
    })
}

#[test]
fn commit_verification_parses_verified_and_unverified_reasons() {
    let cases = [
        ("aaa111", VerificationCase::Verified, true, Some("valid")),
        (
            "bbb222",
            VerificationCase::UnverifiedEmail,
            false,
            Some("unverified_email"),
        ),
        ("ccc333", VerificationCase::NoUser, false, Some("no_user")),
        (
            "ddd444",
            VerificationCase::UnknownKey,
            false,
            Some("unknown_key"),
        ),
        (
            "eee555",
            VerificationCase::BadEmail,
            false,
            Some("bad_email"),
        ),
        (
            "fff666",
            VerificationCase::ExpiredKey,
            false,
            Some("expired_key"),
        ),
        ("ggg777", VerificationCase::MissingVerification, false, None),
    ];
    let server = MockServer::start(move |req, _ix| {
        assert_eq!(req.method, "GET");
        assert_bearer(req);
        let Some(sha) = req.path().strip_prefix("/repos/o/r/commits/") else {
            panic!("unexpected path {}", req.path());
        };
        let case = cases
            .iter()
            .find(|(key, ..)| *key == sha)
            .map(|(_, case, ..)| *case)
            .unwrap_or_else(|| panic!("unexpected sha {sha}"));
        MockResponse::json(200, verification_json(case).to_string())
    });
    let client = GitHubClient::with_token(server.host(), SecretToken::new(TOKEN)).unwrap();

    let verified = client
        .get_commit_verification("o", "r", "aaa111")
        .expect("verified");
    assert!(verified.verified);
    assert_eq!(verified.reason.as_deref(), Some("valid"));
    assert_eq!(
        verified.verified_at.as_deref(),
        Some("2027-01-02T03:04:05Z")
    );
    assert!(
        verified
            .signature
            .as_deref()
            .unwrap()
            .contains("BEGIN PGP SIGNATURE")
    );
    assert!(verified.payload.is_some());

    for (sha, _, expected_verified, expected_reason) in cases.iter().skip(1) {
        let result: CommitVerification = client
            .get_commit_verification("o", "r", sha)
            .unwrap_or_else(|err| panic!("{sha}: {err}"));
        assert_eq!(result.verified, *expected_verified, "{sha}");
        assert_eq!(result.reason.as_deref(), *expected_reason, "{sha}");
        assert_eq!(result.verified_at, None, "{sha}");
    }
    assert_eq!(server.request_count(), cases.len());
}

#[test]
fn commit_verification_requires_arguments_and_http_error_is_safe() {
    let server = MockServer::start(|req, _ix| match req.path() {
        "/repos/o/r/commits/bad" => MockResponse::json(
            404,
            json!({"message": format!("Not Found ({TOKEN})")}).to_string(),
        ),
        path => panic!("unexpected path {path}"),
    });
    let client = GitHubClient::with_token(server.host(), SecretToken::new(TOKEN)).unwrap();

    assert!(matches!(
        client.get_commit_verification("", "r", "sha"),
        Err(GitHubError::Config(_))
    ));
    assert!(matches!(
        client.get_commit_verification("o", "r", "  "),
        Err(GitHubError::Config(_))
    ));
    assert_eq!(server.request_count(), 0);

    let error = client
        .get_commit_verification("o", "r", "bad")
        .expect_err("404");
    assert!(
        matches!(&error, GitHubError::Http { status: 404, .. }),
        "{error:?}"
    );
    assert!(!error.to_string().contains(TOKEN));
    assert!(!format!("{error:?}").contains(TOKEN));
}

#[test]
#[ignore = "manual real GitHub smoke: set BOSK_GITHUB_SMOKE_TOKEN (gh auth token)"]
fn real_github_commit_verification_smoke() {
    let token = std::env::var("BOSK_GITHUB_SMOKE_TOKEN")
        .expect("set BOSK_GITHUB_SMOKE_TOKEN to a GitHub token");
    let client =
        GitHubClient::with_token(github::GitHubHost::github_com(), SecretToken::new(token))
            .expect("client");
    let verification = client
        .get_commit_verification("ShiningRay", "bosk", "13fb8af5")
        .expect("real GitHub commit verification");
    assert!(verification.verified, "{verification:?}");
    assert_eq!(verification.reason.as_deref(), Some("valid"));
    assert!(verification.verified_at.is_some());
    assert!(
        verification
            .signature
            .as_deref()
            .is_some_and(|sig| sig.contains("BEGIN PGP SIGNATURE"))
    );
    assert!(verification.payload.is_some());
    assert!(!format!("{client:?}").contains("ghp_"));
    assert!(!format!("{client:?}").contains("gho_"));
}
