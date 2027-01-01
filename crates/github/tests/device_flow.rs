mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{MockResponse, MockServer};
use github::{
    AuthMethod, DEFAULT_DEVICE_FLOW_SCOPES, DEVICE_FLOW_DEFAULT_EXPIRES_IN, DeviceFlow,
    DeviceFlowClock, DeviceFlowPoll, DeviceFlowStart, DeviceToken, GitHubError, SecretToken,
    resolve_client_id,
};

struct VirtualClock {
    sleeps: Vec<u64>,
    elapsed: u64,
}

impl VirtualClock {
    fn new() -> Self {
        Self {
            sleeps: Vec::new(),
            elapsed: 0,
        }
    }
}

impl DeviceFlowClock for VirtualClock {
    fn sleep(&mut self, duration: Duration) {
        let secs = duration.as_secs();
        self.sleeps.push(secs);
        self.elapsed += secs;
    }
}

fn device_code_success() -> MockResponse {
    MockResponse::json(
        200,
        r#"{
            "device_code": "dev-code-secret-123",
            "user_code": "ABCD-1234",
            "verification_uri": "https://github.com/login/device",
            "verification_uri_complete": "https://github.com/login/device?user_code=ABCD-1234",
            "expires_in": 900,
            "interval": 5
        }"#,
    )
}

#[test]
fn device_flow_pending_slow_down_then_success_with_interval_growth() {
    let polls = Arc::new(AtomicUsize::new(0));
    let poll_counter = polls.clone();
    let server = MockServer::start(move |req, _ix| match req.path() {
        "/login/device/code" => device_code_success(),
        "/login/oauth/access_token" => {
            let n = poll_counter.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => MockResponse::json(
                    200,
                    r#"{"error":"authorization_pending","error_description":"Authorization request pending"}"#,
                ),
                1 => MockResponse::json(
                    200,
                    r#"{"error":"slow_down","error_description":"Please slow down polling"}"#,
                ),
                _ => MockResponse::json(
                    200,
                    r#"{"access_token":"gho_token_secret_xyz","token_type":"bearer","scope":"repo read:user"}"#,
                ),
            }
        }
        other => panic!("unexpected path {other}"),
    });
    let host = server.host();
    let flow = DeviceFlow::new(host, "client-id-test", DEFAULT_DEVICE_FLOW_SCOPES).unwrap();
    let start = flow.start().unwrap();
    assert_eq!(start.user_code, "ABCD-1234");
    assert_eq!(start.verification_uri, "https://github.com/login/device");
    assert_eq!(
        start.verification_uri_complete.as_deref(),
        Some("https://github.com/login/device?user_code=ABCD-1234")
    );
    assert_eq!(start.expires_in, 900);
    assert_eq!(start.interval, 5);
    // device_code 属于秘密值：Debug 不得输出明文。
    let start_debug = format!("{start:?}");
    assert!(
        !start_debug.contains("dev-code-secret-123"),
        "{start_debug}"
    );
    assert!(start_debug.contains("<redacted>"), "{start_debug}");

    let mut clock = VirtualClock::new();
    let token = flow.wait_with_clock(&start, &mut clock).unwrap();
    assert_eq!(token.access_token.expose(), "gho_token_secret_xyz");
    assert_eq!(token.token_type, "bearer");
    assert_eq!(token.scope.as_deref(), Some("repo read:user"));
    // 初始 interval=5；pending 后仍 5；slow_down 后 +5 → 10；elapsed=20。
    assert_eq!(clock.sleeps, vec![5, 5, 10]);
    assert_eq!(clock.elapsed, 20);
    let token_debug = format!("{token:?}");
    assert!(
        !token_debug.contains("gho_token_secret_xyz"),
        "{token_debug}"
    );
    assert!(token_debug.contains("<redacted>"), "{token_debug}");
    let flow_debug = format!("{flow:?}");
    assert!(!flow_debug.contains("dev-code-secret-123"), "{flow_debug}");

    assert_eq!(polls.load(Ordering::SeqCst), 3);
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path(), "/login/device/code");
    assert_eq!(
        requests[0].header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(requests[0].header("accept"), Some("application/json"));
    let start_body = requests[0].body_text();
    assert!(
        start_body.contains("client_id=client-id-test"),
        "{start_body}"
    );
    assert!(
        start_body.contains("scope=repo+read%3Auser"),
        "{start_body}"
    );
    assert!(requests[0].header("authorization").is_none());

    let poll_req = &requests[1];
    assert_eq!(poll_req.path(), "/login/oauth/access_token");
    let poll_body = poll_req.body_text();
    assert!(
        poll_body.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"),
        "{poll_body}"
    );
    assert!(
        poll_body.contains("device_code=dev-code-secret-123"),
        "{poll_body}"
    );
    assert!(
        poll_body.contains("client_id=client-id-test"),
        "{poll_body}"
    );
    assert!(poll_req.header("authorization").is_none());
}

#[test]
fn device_flow_terminal_oauth_errors() {
    for (error_code, expected) in [
        ("expired_token", "expired"),
        ("access_denied", "denied"),
        ("incorrect_client_credentials", "client_id"),
    ] {
        let server = MockServer::start(move |req, _ix| match req.path() {
            "/login/device/code" => MockResponse::json(
                200,
                r#"{
                    "device_code":"dev-code-err",
                    "user_code":"ERR-0001",
                    "verification_uri":"https://github.com/login/device",
                    "expires_in":900,
                    "interval":1
                }"#,
            ),
            "/login/oauth/access_token" => MockResponse::json(
                200,
                format!(
                    r#"{{"error":"{error_code}","error_description":"device code error {error_code}"}}"#
                ),
            ),
            other => panic!("unexpected path {other}"),
        });
        let flow = DeviceFlow::new(server.host(), "client-id-test", "repo").unwrap();
        let start = flow.start().unwrap();
        let mut clock = VirtualClock::new();
        let error = flow.wait_with_clock(&start, &mut clock).unwrap_err();
        match error_code {
            "expired_token" => assert!(
                matches!(
                    error,
                    GitHubError::DeviceFlow(github::DeviceFlowError::ExpiredToken)
                ),
                "unexpected: {error:?}"
            ),
            "access_denied" => assert!(
                matches!(
                    error,
                    GitHubError::DeviceFlow(github::DeviceFlowError::AccessDenied)
                ),
                "unexpected: {error:?}"
            ),
            "incorrect_client_credentials" => assert!(
                matches!(
                    error,
                    GitHubError::DeviceFlow(github::DeviceFlowError::IncorrectClientCredentials)
                ),
                "unexpected: {error:?}"
            ),
            _ => unreachable!(),
        }
        let rendered = format!("{error} / {error:?}");
        assert!(
            rendered.to_ascii_lowercase().contains(expected),
            "{rendered}"
        );
        assert!(!rendered.contains("dev-code-err"), "{rendered}");
        assert_eq!(clock.sleeps, vec![1]);
        assert_eq!(server.request_count(), 2);
    }
}

#[test]
fn device_flow_start_error_device_flow_disabled_maps_to_client_credentials() {
    let server = MockServer::start(|req, _ix| match req.path() {
        "/login/device/code" => MockResponse::json(
            200,
            r#"{"error":"device_flow_disabled","error_description":"Device flow is disabled for this app"}"#,
        ),
        other => panic!("unexpected path {other}"),
    });
    let flow = DeviceFlow::new(server.host(), "bad-client", "repo").unwrap();
    let err = flow.start().unwrap_err();
    assert!(
        matches!(
            err,
            GitHubError::DeviceFlow(github::DeviceFlowError::IncorrectClientCredentials)
        ),
        "{err:?}"
    );
}

#[test]
fn device_flow_defaults_to_900s_and_times_out_on_expiry() {
    // 响应缺省 expires_in/interval → 900 / 5。
    let server = MockServer::start(|req, _ix| match req.path() {
        "/login/device/code" => MockResponse::json(
            200,
            r#"{"device_code":"dev-defaults","user_code":"DEF-0001","verification_uri":"https://github.com/login/device"}"#,
        ),
        other => panic!("unexpected path {other}"),
    });
    let flow = DeviceFlow::new(server.host(), "client", "repo").unwrap();
    let defaults = flow.start().unwrap();
    assert_eq!(defaults.expires_in, DEVICE_FLOW_DEFAULT_EXPIRES_IN);
    assert_eq!(defaults.interval, 5);
    assert_eq!(DEVICE_FLOW_DEFAULT_EXPIRES_IN, 900);

    // 900s 过期：virtual clock，interval 450 → 两次轮询后到达 900s（不真等）。
    let poll_count = Arc::new(AtomicUsize::new(0));
    let counter = poll_count.clone();
    let pending_server = MockServer::start(move |req, _ix| match req.path() {
        "/login/oauth/access_token" => {
            counter.fetch_add(1, Ordering::SeqCst);
            MockResponse::json(200, r#"{"error":"authorization_pending"}"#)
        }
        other => panic!("unexpected path {other}"),
    });
    let flow = DeviceFlow::new(pending_server.host(), "client", "repo").unwrap();
    let long_wait = DeviceFlowStart {
        device_code: SecretToken::new("dev-timeout"),
        user_code: "TIME-0900".to_string(),
        verification_uri: "https://github.com/login/device".to_string(),
        verification_uri_complete: None,
        expires_in: 900,
        interval: 450,
    };
    let mut clock = VirtualClock::new();
    let err = flow.wait_with_clock(&long_wait, &mut clock).unwrap_err();
    match err {
        GitHubError::DeviceFlow(github::DeviceFlowError::Timeout { waited_secs }) => {
            assert_eq!(waited_secs, 900);
        }
        other => panic!("expected timeout, got {other:?}"),
    }
    assert_eq!(clock.sleeps, vec![450, 450]);
    assert_eq!(clock.elapsed, 900);
    assert_eq!(poll_count.load(Ordering::SeqCst), 2);

    // expires_in 小于 interval 时等待剩余时间后超时，不发起越界轮询。
    let short_server = MockServer::start(move |req, _ix| match req.path() {
        "/login/oauth/access_token" => {
            MockResponse::json(200, r#"{"error":"authorization_pending"}"#)
        }
        other => panic!("unexpected path {other}"),
    });
    let short_flow = DeviceFlow::new(short_server.host(), "client", "repo").unwrap();
    let short = DeviceFlowStart {
        device_code: SecretToken::new("dev-short"),
        user_code: "SHORT-001".to_string(),
        verification_uri: "https://github.com/login/device".to_string(),
        verification_uri_complete: None,
        expires_in: 10,
        interval: 4,
    };
    let mut clock = VirtualClock::new();
    let err = short_flow.wait_with_clock(&short, &mut clock).unwrap_err();
    match err {
        GitHubError::DeviceFlow(github::DeviceFlowError::Timeout { waited_secs }) => {
            assert_eq!(waited_secs, 10);
        }
        other => panic!("expected timeout, got {other:?}"),
    }
    assert_eq!(clock.sleeps, vec![4, 4, 2]);
    assert_eq!(short_server.request_count(), 2);
}

#[test]
fn device_flow_poll_once_returns_pending_and_slow_down() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let server = MockServer::start(move |req, _ix| match req.path() {
        "/login/oauth/access_token" => {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                MockResponse::json(200, r#"{"error":"authorization_pending"}"#)
            } else {
                MockResponse::json(200, r#"{"error":"slow_down"}"#)
            }
        }
        other => panic!("unexpected path {other}"),
    });
    let flow = DeviceFlow::new(server.host(), "client", "repo").unwrap();
    let code = SecretToken::new("dev-poll-code");
    assert_eq!(flow.poll_once(&code).unwrap(), DeviceFlowPoll::Pending);
    assert_eq!(flow.poll_once(&code).unwrap(), DeviceFlowPoll::SlowDown);
}

#[test]
fn client_id_resolution_and_auth_method_labels() {
    assert!(resolve_client_id("", None).is_err());
    assert!(resolve_client_id("   ", Some("  ")).is_err());
    assert_eq!(
        resolve_client_id("", Some("env-client")).unwrap(),
        "env-client"
    );
    assert_eq!(
        resolve_client_id("  configured  ", Some("env")).unwrap(),
        "configured"
    );
    let err = resolve_client_id("", None).unwrap_err();
    assert!(err.to_string().contains("BOSK_GITHUB_CLIENT_ID"), "{err}");
    assert!(DeviceFlow::new(github::GitHubHost::github_com(), "  ", "repo").is_err());

    for method in [
        AuthMethod::DeviceFlow,
        AuthMethod::Pat,
        AuthMethod::GhCli,
        AuthMethod::GitHubAppUser,
    ] {
        assert_eq!(AuthMethod::parse(method.as_str()), Some(method));
        assert!(!method.label().is_empty());
    }
    assert_eq!(AuthMethod::parse("nope"), None);

    // DeviceToken 的 Debug 不暴露 token。
    let token = DeviceToken {
        access_token: SecretToken::new("secret-token-value"),
        token_type: "bearer".to_string(),
        scope: None,
        expires_in: None,
    };
    let rendered = format!("{token:?} {token:?}");
    assert!(!rendered.contains("secret-token-value"), "{rendered}");
}
