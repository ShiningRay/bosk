mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use common::{MockResponse, MockServer};
use github::{
    GhCli, GitHubClient, GitHubError, MemoryTokenStore, SecretToken, TokenStore,
    connect_with_gh_cli, connect_with_pat, load_host_token, validate_token,
};
use serde_json::Value;

// Serialize tests that write and spawn fake executable scripts: a concurrent
// fork in this process can inherit a writable script fd and make the immediate
// exec fail with ETXTBSY on Linux.
static SCRIPT_SPAWN_LOCK: Mutex<()> = Mutex::new(());

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("bosk-gh-test-{tag}-{}-{nanos}", std::process::id()))
}

fn write_fake_gh(tag: &str, windows_body: &str, unix_body: &str) -> (PathBuf, PathBuf) {
    let dir = temp_dir(tag);
    fs::create_dir_all(&dir).expect("create fake gh dir");
    let (path, temp_path, body) = if cfg!(windows) {
        (
            dir.join("fake-gh.cmd"),
            dir.join("fake-gh.cmd.tmp"),
            windows_body.replace('\n', "\r\n"),
        )
    } else {
        (
            dir.join("fake-gh.sh"),
            dir.join("fake-gh.sh.tmp"),
            unix_body.to_owned(),
        )
    };
    // Write to a private temp file, then rename: an executable that is spawned
    // concurrently by another test thread must never be open for writing
    // (Linux ETXTBSY).
    fs::write(&temp_path, body).expect("write fake gh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o755)).expect("chmod fake gh");
    }
    fs::rename(&temp_path, &path).expect("rename fake gh");
    (dir, path)
}

fn cleanup(dir: &Path) {
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn pat_validation_saves_only_to_token_store_and_never_logs() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("GET", "/user") => {
            if req.header("authorization") == Some("Bearer ghp_pat_secret_123") {
                MockResponse::json(200, r#"{"id":42,"login":"octocat","name":"The Octocat"}"#)
            } else {
                MockResponse::json(401, r#"{"message":"Bad credentials"}"#)
            }
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let host = server.host();
    let store = MemoryTokenStore::new();
    let token = SecretToken::new("ghp_pat_secret_123");

    let user = connect_with_pat(&store, &host, token.clone()).unwrap();
    assert_eq!(user.login, "octocat");
    assert_eq!(user.id, 42);
    assert_eq!(
        load_host_token(&store, &host).unwrap().unwrap().expose(),
        "ghp_pat_secret_123"
    );
    let store_debug = format!("{store:?}");
    assert!(!store_debug.contains("ghp_pat_secret_123"), "{store_debug}");
    assert!(store_debug.contains("entries: 1"), "{store_debug}");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer ghp_pat_secret_123")
    );
    assert!(!requests[0].target.contains("ghp_pat_secret_123"));

    // 无效 PAT：401 → AuthExpired；不覆盖已保存 token，错误不含 token。
    let bad = SecretToken::new("ghp_pat_bad_token_999");
    let err = connect_with_pat(&store, &host, bad).unwrap_err();
    assert_eq!(err, GitHubError::AuthExpired);
    assert!(!format!("{err} {err:?}").contains("ghp_pat_bad_token_999"));
    assert_eq!(
        load_host_token(&store, &host).unwrap().unwrap().expose(),
        "ghp_pat_secret_123"
    );
    // validate_token 也可单独使用。
    let validated = validate_token(&host, SecretToken::new("ghp_pat_secret_123")).unwrap();
    assert_eq!(validated.login, "octocat");
}

#[test]
fn gh_cli_token_import_and_connect() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("GET", "/user") => {
            if req.header("authorization") == Some("Bearer ghp_gh_cli_secret") {
                MockResponse::json(200, r#"{"id":7,"login":"gh-user"}"#)
            } else {
                MockResponse::json(401, r#"{"message":"Bad credentials"}"#)
            }
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let (dir, script) = write_fake_gh(
        "ok",
        "@echo off\nif \"%1\"==\"auth\" if \"%2\"==\"token\" echo ghp_gh_cli_secret\nif \"%1\"==\"auth\" if \"%2\"==\"token\" exit /b 0\nexit /b 1\n",
        "#!/bin/sh\nif [ \"$1\" = \"auth\" ] && [ \"$2\" = \"token\" ]; then\n  printf '%s\\n' 'ghp_gh_cli_secret'\n  exit 0\nfi\nexit 1\n",
    );
    let gh = GhCli::with_program(&script);
    let token = gh.auth_token().unwrap();
    assert_eq!(token.expose(), "ghp_gh_cli_secret");
    let gh_debug = format!("{gh:?}");
    assert!(!gh_debug.contains("ghp_gh_cli_secret"), "{gh_debug}");
    let token_debug = format!("{token:?}");
    assert!(!token_debug.contains("ghp_gh_cli_secret"), "{token_debug}");

    let host = server.host();
    let store = MemoryTokenStore::new();
    let user = connect_with_gh_cli(&store, &host, &gh).unwrap();
    assert_eq!(user.login, "gh-user");
    assert_eq!(
        load_host_token(&store, &host).unwrap().unwrap().expose(),
        "ghp_gh_cli_secret"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer ghp_gh_cli_secret")
    );
    cleanup(&dir);
}

#[test]
fn gh_cli_failures_do_not_echo_output() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // 失败脚本故意把“secret”写到 stdout 与 stderr：错误里不得出现。
    let (dir, failing) = write_fake_gh(
        "fail",
        "@echo off\necho ghp_should_not_leak_stdout\necho ghp_should_not_leak_stderr 1>&2\nexit /b 1\n",
        "#!/bin/sh\necho ghp_should_not_leak_stdout\necho ghp_should_not_leak_stderr 1>&2\nexit 1\n",
    );
    let err = GhCli::with_program(&failing).auth_token().unwrap_err();
    assert!(matches!(err, GitHubError::GhCli(_)), "{err:?}");
    let rendered = format!("{err} {err:?}");
    assert!(!rendered.contains("ghp_should_not_leak"), "{rendered}");
    cleanup(&dir);

    // 空输出（退出码 0）。
    let (dir, empty) = write_fake_gh("empty", "@echo off\nexit /b 0\n", "#!/bin/sh\nexit 0\n");
    let err = GhCli::with_program(&empty).auth_token().unwrap_err();
    assert!(matches!(err, GitHubError::GhCli(_)), "{err:?}");
    assert!(err.to_string().contains("为空"), "{err}");
    cleanup(&dir);

    // 不存在的程序。
    let err = GhCli::with_program("bosk-definitely-missing-gh-binary")
        .auth_token()
        .unwrap_err();
    assert!(matches!(err, GitHubError::GhCli(_)), "{err:?}");
}

#[test]
fn token_redaction_across_debug_display_and_errors() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let secret = "ghp_echo_token_abc";
    let token = SecretToken::new(secret);
    assert_eq!(format!("{token:?}"), "SecretToken(<redacted>)");
    assert_eq!(format!("{token}"), "<redacted>");
    assert!(!format!("{token:?} {token}").contains(secret));

    let server = MockServer::start(|req, _ix| match (req.method.as_str(), req.path()) {
        ("GET", "/user") => MockResponse::json(
            500,
            r#"{"message":"upstream rejected token ghp_echo_token_abc"}"#,
        ),
        ("POST", "/graphql") => MockResponse::json(
            200,
            r#"{"data":null,"errors":[{"message":"invalid header Bearer ghp_echo_token_abc"}]}"#,
        ),
        ("GET", "/echo-403") => {
            MockResponse::json(403, r#"{"message":"forbidden for ghp_echo_token_abc"}"#)
        }
        (method, path) => panic!("unexpected request {method} {path}"),
    });
    let client = GitHubClient::with_token(server.host(), SecretToken::new(secret)).unwrap();
    let client_debug = format!("{client:?}");
    assert!(!client_debug.contains(secret), "{client_debug}");
    assert!(client_debug.contains("<redacted>"), "{client_debug}");

    let err = client.get_json::<Value>("/user").unwrap_err();
    match &err {
        GitHubError::Http { status, message } => {
            assert_eq!(*status, 500);
            assert!(!message.contains(secret), "{message}");
            assert!(message.contains("<redacted>"), "{message}");
        }
        other => panic!("expected Http 500, got {other:?}"),
    }
    let rendered = format!("{err} {err:?}");
    assert!(!rendered.contains(secret), "{rendered}");

    let err = client
        .graphql::<Value>("query { viewer { login } }", serde_json::json!({}))
        .unwrap_err();
    match &err {
        GitHubError::GraphQl { message } => {
            assert!(!message.contains(secret), "{message}");
            assert!(message.contains("<redacted>"), "{message}");
        }
        other => panic!("expected GraphQl error, got {other:?}"),
    }
    assert!(!format!("{err} {err:?}").contains(secret));

    let err = client.get_json::<Value>("/echo-403").unwrap_err();
    match &err {
        GitHubError::Http { status, message } => {
            assert_eq!(*status, 403);
            assert!(!message.contains(secret), "{message}");
            assert!(message.contains("<redacted>"), "{message}");
        }
        other => panic!("expected Http 403, got {other:?}"),
    }
    assert!(!format!("{err} {err:?}").contains(secret));

    // 网络错误也不得包含 token。
    let bad_host = github::GitHubHost::from_base_url("http://127.0.0.1:1").unwrap();
    let bad_client = GitHubClient::with_token(bad_host, SecretToken::new(secret)).unwrap();
    let err = bad_client.get_json::<Value>("/user").unwrap_err();
    assert!(matches!(err, GitHubError::Network(_)), "{err:?}");
    assert!(!format!("{err} {err:?}").contains(secret));

    // MemoryTokenStore 的 Debug 不含已存 token。
    let store = MemoryTokenStore::new();
    store
        .save("bosk.github", "github.com", &SecretToken::new(secret))
        .unwrap();
    assert!(!format!("{store:?}").contains(secret));
}

#[test]
#[ignore = "manual smoke: requires local gh CLI logged in; reads `gh auth token` (local config, no API call)"]
fn real_gh_cli_auth_token_smoke() {
    // 只断言拿到非空 token；绝不打印 token 明文。
    let token = GhCli::new()
        .auth_token()
        .expect("local gh CLI must be installed and logged in for this manual smoke test");
    assert!(!token.expose().trim().is_empty());
}
