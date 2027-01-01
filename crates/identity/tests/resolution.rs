mod common;

use std::fs;
use std::path::PathBuf;

use common::{GitEnv, TempRoot, git_ok, git_output, init_git_repo, slash_path};
use identity::{
    DirRule, IdentityConfig, IdentityProfile, RemoteRule, ResolveContext, ResolveSource,
    collect_remote_urls, write_repo_binding,
};

fn profile(id: &str, label: &str, email: &str) -> IdentityProfile {
    IdentityProfile::new(id, label).with_user(format!("{label} User"), email)
}

fn priority_config() -> IdentityConfig {
    IdentityConfig {
        profiles: vec![
            profile("work", "Work", "work@example.com"),
            profile("org", "Org", "org@example.com"),
            profile("personal", "Personal", "personal@example.com"),
            profile("override", "Override", "override@example.com"),
        ],
        default_profile: Some("personal".to_string()),
        dir_rules: vec![DirRule {
            pattern: "~/work/**".to_string(),
            profile: "work".to_string(),
        }],
        remote_rules: vec![RemoteRule {
            pattern: "git@github.com:work-org/**".to_string(),
            profile: "org".to_string(),
        }],
        ..IdentityConfig::default()
    }
}

#[test]
fn resolution_priority_explicit_over_dir_over_remote_over_default() {
    let root = TempRoot::new("resolve-priority");
    let home = root.join("home");
    let work_repo = home.join("work").join("team").join("project");
    let outside_repo = root.join("elsewhere").join("clone");
    let config = priority_config();

    // 目录规则（~/work/** 命中嵌套仓库）胜过 remote 规则与默认。
    let ctx = ResolveContext::new(&work_repo)
        .with_home_dir(&home)
        .with_remote_urls(["git@github.com:work-org/app.git"]);
    let resolved = config.resolve(&ctx).expect("dir rule matches");
    assert_eq!(resolved.profile.id, "work");
    assert_eq!(resolved.source, ResolveSource::DirRule);

    // remote 规则对任意路径生效，胜过默认。
    let ctx = ResolveContext::new(&outside_repo)
        .with_home_dir(&home)
        .with_remote_urls(["git@github.com:work-org/app.git"]);
    let resolved = config.resolve(&ctx).expect("remote rule matches");
    assert_eq!(resolved.profile.id, "org");
    assert_eq!(resolved.source, ResolveSource::RemoteRule);

    // 无规则命中 → 默认 profile。
    let ctx = ResolveContext::new(&outside_repo)
        .with_home_dir(&home)
        .with_remote_urls(["git@github.com:personal-org/app.git"]);
    let resolved = config.resolve(&ctx).expect("default profile");
    assert_eq!(resolved.profile.id, "personal");
    assert_eq!(resolved.source, ResolveSource::Default);

    // 显式绑定覆盖目录规则、remote 规则与默认。
    let ctx = ResolveContext::new(&work_repo)
        .with_home_dir(&home)
        .with_remote_urls(["git@github.com:work-org/app.git"])
        .with_explicit_profile("override");
    let resolved = config.resolve(&ctx).expect("explicit binding");
    assert_eq!(resolved.profile.id, "override");
    assert_eq!(resolved.source, ResolveSource::RepoExplicit);

    // ~/work/** 不匹配 ~/workspace/**（段边界）：回落到远程规则 / 默认。
    let sibling = home.join("workspace").join("project");
    let ctx = ResolveContext::new(&sibling)
        .with_home_dir(&home)
        .with_remote_urls(["git@github.com:personal-org/app.git"]);
    let resolved = config.resolve(&ctx).expect("default fallback");
    assert_eq!(resolved.profile.id, "personal");
    assert_eq!(resolved.source, ResolveSource::Default);
    let ctx = ResolveContext::new(&sibling)
        .with_home_dir(&home)
        .with_remote_urls(["git@github.com:work-org/app.git"]);
    let resolved = config.resolve(&ctx).expect("remote fallback");
    assert_eq!(resolved.profile.id, "org");
    assert_eq!(resolved.source, ResolveSource::RemoteRule);
}

#[test]
fn multiple_dir_rules_choose_most_specific_deterministically() {
    let root = TempRoot::new("resolve-specific");
    let home = root.join("home");
    let config = IdentityConfig {
        profiles: vec![
            profile("generic", "Generic", "generic@example.com"),
            profile("team", "Team", "team@example.com"),
            profile("shallow", "Shallow", "shallow@example.com"),
            profile("special", "Special", "special@example.com"),
            profile("first", "First", "first@example.com"),
            profile("second", "Second", "second@example.com"),
        ],
        default_profile: None,
        dir_rules: vec![
            DirRule {
                pattern: "~/work/**".to_string(),
                profile: "generic".to_string(),
            },
            DirRule {
                pattern: "~/work/team/**".to_string(),
                profile: "team".to_string(),
            },
            DirRule {
                pattern: "~/work/team/secret-*/**".to_string(),
                profile: "special".to_string(),
            },
            DirRule {
                pattern: "~/work/*".to_string(),
                profile: "shallow".to_string(),
            },
            DirRule {
                pattern: "~/dup/**".to_string(),
                profile: "first".to_string(),
            },
            DirRule {
                pattern: "~/dup/**".to_string(),
                profile: "second".to_string(),
            },
        ],
        remote_rules: Vec::new(),
        ..IdentityConfig::default()
    };

    let resolve_id = |path: PathBuf| -> Option<String> {
        let ctx = ResolveContext::new(path).with_home_dir(&home);
        config.resolve(&ctx).map(|resolved| resolved.profile.id)
    };

    // 深层字面前缀（secret-*）最具体。
    assert_eq!(
        resolve_id(home.join("work/team/secret-prod/repo")),
        Some("special".to_string())
    );
    // 更深目录前缀 ~/work/team/** 胜过 ~/work/**。
    assert_eq!(
        resolve_id(home.join("work/team/misc/repo")),
        Some("team".to_string())
    );
    // 通用 ~/work/** 匹配任意深度。
    assert_eq!(
        resolve_id(home.join("work/misc/deep/repo")),
        Some("generic".to_string())
    );
    // 同前缀/同字面字符：*（1 个通配符）比 **（2 个通配符）更具体。
    assert_eq!(
        resolve_id(home.join("work/repo")),
        Some("shallow".to_string())
    );
    // 完全相同的规则：配置中靠前者胜出（确定性）。
    assert_eq!(resolve_id(home.join("dup/repo")), Some("first".to_string()));
    // 未命中任何规则 → None。
    assert_eq!(resolve_id(home.join("outside/repo")), None);
}

#[test]
fn no_matching_rules_and_no_default_returns_none() {
    let root = TempRoot::new("resolve-none");
    let home = root.join("home");
    let config = IdentityConfig {
        profiles: vec![profile("work", "Work", "work@example.com")],
        default_profile: None,
        dir_rules: vec![DirRule {
            pattern: "~/work/**".to_string(),
            profile: "work".to_string(),
        }],
        ..IdentityConfig::default()
    };
    let outside = root.join("elsewhere").join("repo");
    let ctx = ResolveContext::new(&outside)
        .with_home_dir(&home)
        .with_remote_urls(["git@github.com:personal-org/repo.git"]);
    assert_eq!(config.resolve(&ctx), None);

    // 未配置任何 profile 的空配置也返回 None。
    let empty = IdentityConfig::default();
    assert_eq!(empty.resolve(&ctx), None);

    // 默认 profile 指向不存在的 profile 同样返回 None。
    let dangling = IdentityConfig {
        profiles: vec![profile("work", "Work", "work@example.com")],
        default_profile: Some("ghost".to_string()),
        ..IdentityConfig::default()
    };
    assert_eq!(dangling.resolve(&ctx), None);

    // 规则指向不存在的 profile 被忽略，继续向下匹配（回落到默认）。
    let ignored_rule = IdentityConfig {
        profiles: vec![profile("personal", "Personal", "personal@example.com")],
        default_profile: Some("personal".to_string()),
        dir_rules: vec![DirRule {
            pattern: "~/work/**".to_string(),
            profile: "ghost".to_string(),
        }],
        ..IdentityConfig::default()
    };
    let work_repo = home.join("work").join("repo");
    let resolved = ignored_rule
        .resolve(&ResolveContext::new(&work_repo).with_home_dir(&home))
        .expect("falls through to default");
    assert_eq!(resolved.profile.id, "personal");
    assert_eq!(resolved.source, ResolveSource::Default);
}

#[test]
fn remote_rules_match_scp_and_https_urls_for_any_repo_path() {
    let root = TempRoot::new("resolve-remote");
    let arbitrary = root.join("random").join("place").join("repo");
    let config = IdentityConfig {
        profiles: vec![
            profile("work-ssh", "Work SSH", "work-ssh@example.com"),
            profile("work-https", "Work HTTPS", "work-https@example.com"),
            profile("personal", "Personal", "personal@example.com"),
        ],
        default_profile: Some("personal".to_string()),
        dir_rules: Vec::new(),
        remote_rules: vec![
            RemoteRule {
                pattern: "git@github.com:work-org/**".to_string(),
                profile: "work-ssh".to_string(),
            },
            RemoteRule {
                pattern: "https://github.com/work-org/**".to_string(),
                profile: "work-https".to_string(),
            },
        ],
        ..IdentityConfig::default()
    };

    let resolve_for = |urls: &[&str]| -> Option<(String, ResolveSource)> {
        let ctx = ResolveContext::new(&arbitrary)
            .with_remote_urls(urls.iter().copied())
            .with_home_dir(root.join("unrelated-home"));
        config
            .resolve(&ctx)
            .map(|resolved| (resolved.profile.id, resolved.source))
    };

    // SCP 风格 URL（含嵌套路径）对任意克隆路径生效。
    assert_eq!(
        resolve_for(&["git@github.com:work-org/repo.git"]),
        Some(("work-ssh".to_string(), ResolveSource::RemoteRule))
    );
    assert_eq!(
        resolve_for(&["git@github.com:work-org/team/repo.git"]),
        Some(("work-ssh".to_string(), ResolveSource::RemoteRule))
    );
    // HTTPS 规则。
    assert_eq!(
        resolve_for(&["https://github.com/work-org/repo.git"]),
        Some(("work-https".to_string(), ResolveSource::RemoteRule))
    );
    // 与 git hasconfig 一致：大小写敏感、不同前缀不匹配。
    assert_eq!(
        resolve_for(&["GIT@GITHUB.COM:WORK-ORG/repo.git"]),
        Some(("personal".to_string(), ResolveSource::Default))
    );
    assert_eq!(
        resolve_for(&["ssh://git@github.com/work-org/repo.git"]),
        Some(("personal".to_string(), ResolveSource::Default))
    );
    assert_eq!(
        resolve_for(&["git@github.com:personal-org/repo.git"]),
        Some(("personal".to_string(), ResolveSource::Default))
    );
    // 多个 remote 中任意一个命中即可。
    assert_eq!(
        resolve_for(&[
            "https://example.invalid/upstream.git",
            "git@github.com:work-org/repo.git",
        ]),
        Some(("work-ssh".to_string(), ResolveSource::RemoteRule))
    );
}

#[test]
fn remote_rule_works_for_real_clone_at_arbitrary_path_and_explicit_repo_binding_wins() {
    let root = TempRoot::new("resolve-real-clone");
    let home = root.join("home");
    let global_config = root.join("global.gitconfig");
    fs::create_dir_all(&home).unwrap();
    fs::write(&global_config, "").unwrap();
    let env = GitEnv::new(&home, &global_config);

    // 真实 bare + seed + clone 到任意路径。
    let bare = root.join("origin.git");
    fs::create_dir_all(&bare).unwrap();
    git_ok(
        &root.path,
        &env,
        &["init", "--bare", "-q", bare.to_str().unwrap()],
    );
    let seed = root.join("seed");
    init_git_repo(&seed, &env);
    fs::write(seed.join("README.md"), "hello\n").unwrap();
    git_ok(&seed, &env, &["add", "-A"]);
    git_ok(&seed, &env, &["config", "user.name", "Seed"]);
    git_ok(&seed, &env, &["config", "user.email", "seed@example.com"]);
    git_ok(&seed, &env, &["commit", "-q", "-m", "initial"]);
    git_ok(
        &seed,
        &env,
        &["remote", "add", "origin", bare.to_str().unwrap()],
    );
    git_ok(&seed, &env, &["push", "-q", "-u", "origin", "main"]);

    let clone_parent = root.join("random").join("deep");
    fs::create_dir_all(&clone_parent).unwrap();
    let clone = clone_parent.join("clone");
    git_ok(
        &root.path,
        &env,
        &[
            "clone",
            "-q",
            "--no-hardlinks",
            bare.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    // clone 后把 origin 改成 GitHub SCP 风格 URL（不联网）。
    git_ok(
        &clone,
        &env,
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:work-org/repo.git",
        ],
    );
    assert_eq!(
        collect_remote_urls(&clone).unwrap(),
        vec!["git@github.com:work-org/repo.git".to_string()]
    );

    let work_dir = home.join("work");
    let config = IdentityConfig {
        profiles: vec![
            profile("work", "Work", "work@example.com"),
            profile("org", "Org", "org@example.com"),
            profile("personal", "Personal", "personal@example.com"),
        ],
        default_profile: Some("personal".to_string()),
        dir_rules: vec![DirRule {
            pattern: format!("{}/**", slash_path(&work_dir)),
            profile: "work".to_string(),
        }],
        remote_rules: vec![RemoteRule {
            pattern: "git@github.com:work-org/**".to_string(),
            profile: "org".to_string(),
        }],
        ..IdentityConfig::default()
    };

    // 任意路径克隆仓：remote 规则生效。
    let resolved = config
        .resolve_for_repo(&clone)
        .unwrap()
        .expect("remote rule");
    assert_eq!(resolved.profile.id, "org");
    assert_eq!(resolved.source, ResolveSource::RemoteRule);

    // 仓库显式绑定（.git/bosk-settings.json）覆盖目录与 remote 规则。
    let repo_in_work = home.join("work").join("app");
    init_git_repo(&repo_in_work, &env);
    git_ok(
        &repo_in_work,
        &env,
        &["remote", "add", "origin", "git@github.com:work-org/app.git"],
    );
    write_repo_binding(&repo_in_work, Some("personal")).unwrap();
    let resolved = config
        .resolve_for_repo(&repo_in_work)
        .unwrap()
        .expect("explicit binding");
    assert_eq!(resolved.profile.id, "personal");
    assert_eq!(resolved.source, ResolveSource::RepoExplicit);

    // 清除显式绑定后回落到目录规则（高于 remote 规则）。
    write_repo_binding(&repo_in_work, None).unwrap();
    let resolved = config
        .resolve_for_repo(&repo_in_work)
        .unwrap()
        .expect("dir rule");
    assert_eq!(resolved.profile.id, "work");
    assert_eq!(resolved.source, ResolveSource::DirRule);

    // 确保测试仓库的 local config 未被污染（隔离 HOME/GIT_CONFIG_GLOBAL 生效）。
    let probe = git_output(&clone, &env, &["config", "--local", "--get", "user.email"]);
    assert!(!probe.status.success(), "local user.email must stay unset");
}
