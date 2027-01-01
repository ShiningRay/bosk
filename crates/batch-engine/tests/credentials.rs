mod common;

use std::time::{Duration, Instant};

use batch_engine::{BatchEngine, BatchRequest, BatchStatus, Operation};
use git_engine::AskpassRequest;

use common::{AUTH_PASS, AUTH_USER, AuthHttpServer, FakeProvider, TestRemote, git};

#[test]
fn git_terminal_prompt_disabled_fails_fast_without_provider() {
    let env = TestRemote::new("auth-none");
    git(&env.bare, &["update-server-info"]);
    let server = AuthHttpServer::start(&env.bare, AUTH_USER, AUTH_PASS);
    let repo = env.clone_repo("client");
    git(&repo, &["remote", "set-url", "origin", &server.url()]);

    let engine = BatchEngine::builder()
        .extra_git_config("credential.helper", "")
        .timeout(Some(Duration::from_secs(15)))
        .build()
        .unwrap();
    let started = Instant::now();
    let report = engine.run(&BatchRequest::new(Operation::Fetch, vec![&repo]));
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "must not hang on terminal prompt: {elapsed:?}"
    );
    assert!(
        matches!(report.outcomes[0].status, BatchStatus::Failed { .. }),
        "{:?}",
        report.outcomes[0]
    );
    let status = &report.outcomes[0].status;
    let summary = format!("{} {}", status.summary(), report.outcomes[0].log);
    assert!(
        summary.contains("terminal prompts disabled")
            || summary.contains("could not read Username")
            || summary.contains("Authentication failed")
            || summary.contains("auth-failed"),
        "expected non-interactive auth failure, got: {summary}"
    );
    assert!(
        !server.requests().is_empty(),
        "real HTTP request should have reached server"
    );
}

#[test]
fn same_host_credentials_are_asked_once_and_reused_across_repos() {
    let env = TestRemote::new("auth-reuse");
    let repos: Vec<_> = (0..3)
        .map(|i| env.clone_repo(&format!("client-{i}")))
        .collect();
    let upstream = env.upstream_commit("new.txt", "new upstream\n", "upstream update");
    git(&env.bare, &["update-server-info"]);
    let server = AuthHttpServer::start(&env.bare, AUTH_USER, AUTH_PASS);
    for repo in &repos {
        git(repo, &["remote", "set-url", "origin", &server.url()]);
    }
    let provider = FakeProvider::new(Some(AUTH_USER), Some(AUTH_PASS), Duration::from_millis(40));
    let engine = BatchEngine::builder()
        .extra_git_config("credential.helper", "")
        .credential_provider(provider.clone())
        .max_concurrency(3)
        .timeout(Some(Duration::from_secs(30)))
        .build()
        .unwrap();
    let request = BatchRequest::new(Operation::Fetch, repos.clone());
    let report = engine.run(&request);
    assert_eq!(report.outcomes.len(), 3);
    for (outcome, repo) in report.outcomes.iter().zip(&repos) {
        assert!(
            matches!(outcome.status, BatchStatus::Success),
            "{outcome:?}"
        );
        assert_eq!(
            git(repo, &["rev-parse", "refs/remotes/origin/main"]).trim(),
            upstream,
            "fetch over authenticated dumb HTTP should update remote-tracking ref"
        );
        assert!(
            !outcome.log.contains(AUTH_PASS),
            "log must not leak credentials: {}",
            outcome.log
        );
    }

    let prompts = provider.prompts();
    let usernames = prompts
        .iter()
        .filter(|p: &&AskpassRequest| p.prompt.contains("Username"))
        .count();
    let passwords = prompts
        .iter()
        .filter(|p: &&AskpassRequest| p.prompt.contains("Password"))
        .count();
    assert_eq!(
        usernames, 1,
        "Username prompt must be asked once per host for 3 repos: {prompts:?}"
    );
    assert_eq!(
        passwords, 1,
        "Password prompt must be asked once per host for 3 repos: {prompts:?}"
    );
    assert_eq!(prompts.len(), 2);
    assert!(
        provider.max_active() <= 1,
        "same-host provider calls must be serialized by single-flight lock"
    );
    let authed = server
        .requests()
        .into_iter()
        .filter(|(_, auth)| auth.starts_with("Basic "))
        .count();
    assert!(
        authed >= 3,
        "each repo should authenticate after cached credentials: {authed}"
    );
    assert!(!report.to_csv().contains(AUTH_PASS));
}

#[test]
fn provider_decline_is_cached_and_does_not_leak_secret() {
    let env = TestRemote::new("auth-decline");
    git(&env.bare, &["update-server-info"]);
    let server = AuthHttpServer::start(&env.bare, AUTH_USER, AUTH_PASS);
    let repo_a = env.clone_repo("a");
    let repo_b = env.clone_repo("b");
    for repo in [&repo_a, &repo_b] {
        git(repo, &["remote", "set-url", "origin", &server.url()]);
    }
    let provider = FakeProvider::new(Some(AUTH_USER), None, Duration::ZERO);
    let engine = BatchEngine::builder()
        .extra_git_config("credential.helper", "")
        .credential_provider(provider.clone())
        .max_concurrency(2)
        .timeout(Some(Duration::from_secs(15)))
        .build()
        .unwrap();
    let report = engine.run(&BatchRequest::new(Operation::Fetch, vec![&repo_a, &repo_b]));
    assert!(
        report
            .outcomes
            .iter()
            .all(|o| matches!(o.status, BatchStatus::Failed { .. })),
        "{:?}",
        report.outcomes
    );
    for outcome in &report.outcomes {
        assert!(!outcome.log.contains(AUTH_PASS));
        assert!(!outcome.status.summary().contains(AUTH_PASS));
    }
    let prompts = provider.prompts();
    let usernames = prompts
        .iter()
        .filter(|p| p.prompt.contains("Username"))
        .count();
    let passwords = prompts
        .iter()
        .filter(|p| p.prompt.contains("Password"))
        .count();
    assert_eq!(
        usernames, 1,
        "declined username should be cached for host: {prompts:?}"
    );
    assert_eq!(
        passwords, 1,
        "declined password should be cached for host: {prompts:?}"
    );
    assert_eq!(prompts.len(), 2);
}
