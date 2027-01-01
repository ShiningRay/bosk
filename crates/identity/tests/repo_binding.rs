mod common;

use std::fs;

use common::{GitEnv, TempRoot, init_git_repo};
use identity::{
    REPO_IDENTITY_KEY, REPO_SETTINGS_FILE_NAME, RepoBindingError, RepoBindingIssue,
    clear_repo_binding, load_repo_binding, plan_repo_binding, read_repo_binding,
    repo_settings_file, write_repo_binding,
};
use serde_json::{Value, json};

fn repo_fixture(tag: &str) -> (TempRoot, GitEnv, std::path::PathBuf) {
    let root = TempRoot::new(tag);
    let home = root.join("home");
    let global_config = root.join("global.gitconfig");
    fs::create_dir_all(&home).unwrap();
    fs::write(&global_config, "").unwrap();
    let env = GitEnv::new(&home, &global_config);
    let repo = root.join("repo");
    init_git_repo(&repo, &env);
    (root, env, repo)
}

#[test]
fn merge_write_preserves_other_settings_and_roundtrips_binding() {
    let (_root, _env, repo) = repo_fixture("repo-binding-merge");
    let settings_path = repo_settings_file(&repo);
    assert_eq!(
        settings_path,
        repo.join(".git").join(REPO_SETTINGS_FILE_NAME)
    );

    let initial = json!({
        "git.user_name": "Existing Name",
        "git.user_email": "existing@example.com",
        "general.auto_fetch_interval_minutes": 30,
        "nested": { "keep": [1, 2, 3] }
    });
    let initial_text = format!("{}\n", serde_json::to_string_pretty(&initial).unwrap());
    fs::write(&settings_path, &initial_text).unwrap();

    // plan 只读：不修改文件。
    let plan = plan_repo_binding(&repo, Some("work")).expect("plan binding");
    assert_eq!(plan.path, settings_path);
    assert_eq!(plan.key, REPO_IDENTITY_KEY);
    assert_eq!(plan.profile_id.as_deref(), Some("work"));
    assert_eq!(plan.previous, None);
    assert!(plan.changed);
    assert!(!plan.file_created);
    assert_eq!(
        plan.preserved_keys,
        vec![
            "general.auto_fetch_interval_minutes".to_string(),
            "git.user_email".to_string(),
            "git.user_name".to_string(),
            "nested".to_string(),
        ]
    );
    assert_eq!(fs::read_to_string(&settings_path).unwrap(), initial_text);

    // apply 合并写入：新键加入，其它键原样保留。
    let written = write_repo_binding(&repo, Some("work")).expect("write binding");
    assert!(written.changed);
    let raw = fs::read_to_string(&settings_path).unwrap();
    assert!(!raw.contains("BEGIN OPENSSH PRIVATE KEY"));
    let value: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(value[REPO_IDENTITY_KEY], json!("work"));
    for (key, expected) in initial.as_object().unwrap() {
        assert_eq!(&value[key], expected, "key {key} must be preserved");
    }

    // roundtrip 读取。
    let loaded = load_repo_binding(&repo);
    assert!(!loaded.recovered());
    assert_eq!(loaded.issue, None);
    assert_eq!(loaded.profile_id.as_deref(), Some("work"));
    assert_eq!(read_repo_binding(&repo).as_deref(), Some("work"));

    // 重复写相同值：无改动。
    let again = write_repo_binding(&repo, Some("work")).unwrap();
    assert!(!again.changed);
    assert_eq!(fs::read_to_string(&settings_path).unwrap(), raw);

    // 改绑另一个 profile：仍保留其它键。
    let rebound = write_repo_binding(&repo, Some("personal")).unwrap();
    assert!(rebound.changed);
    assert_eq!(rebound.previous.as_deref(), Some("work"));
    assert_eq!(read_repo_binding(&repo).as_deref(), Some("personal"));
    let value: Value = serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    for (key, expected) in initial.as_object().unwrap() {
        assert_eq!(&value[key], expected, "key {key} must survive rebind");
    }

    // 清除绑定：只删 identity.profile，其它键不动。
    let cleared = clear_repo_binding(&repo).unwrap();
    assert!(cleared.changed);
    assert_eq!(cleared.previous.as_deref(), Some("personal"));
    assert_eq!(cleared.profile_id, None);
    let value: Value = serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(value.get(REPO_IDENTITY_KEY).is_none());
    for (key, expected) in initial.as_object().unwrap() {
        assert_eq!(&value[key], expected, "key {key} must survive clear");
    }
    assert_eq!(read_repo_binding(&repo), None);
    assert!(!clear_repo_binding(&repo).unwrap().changed);
}

#[test]
fn corrupt_repo_settings_is_reported_and_never_overwritten() {
    let (_root, _env, repo) = repo_fixture("repo-binding-corrupt");
    let settings_path = repo_settings_file(&repo);
    let broken = r#"{ "git.user_name": "keep me", broken"#;
    fs::write(&settings_path, broken).unwrap();

    let loaded = load_repo_binding(&repo);
    assert!(loaded.recovered());
    assert_eq!(loaded.profile_id, None);
    assert!(matches!(loaded.issue, Some(RepoBindingIssue::Corrupt(_))));
    assert_eq!(read_repo_binding(&repo), None);

    let error = write_repo_binding(&repo, Some("work")).expect_err("must refuse corrupt JSON");
    assert!(matches!(error, RepoBindingError::InvalidJson { .. }));
    assert_eq!(
        fs::read_to_string(&settings_path).unwrap(),
        broken,
        "corrupt user file must not be clobbered"
    );

    // 非字符串 identity.profile 报告 InvalidValue。
    fs::write(&settings_path, r#"{"identity.profile": 42, "keep": true}"#).unwrap();
    let loaded = load_repo_binding(&repo);
    assert!(matches!(
        loaded.issue,
        Some(RepoBindingIssue::InvalidValue(_))
    ));
    assert_eq!(loaded.profile_id, None);
}

#[test]
fn invalid_profile_id_or_missing_git_dir_is_rejected() {
    let (_root, _env, repo) = repo_fixture("repo-binding-invalid");
    let settings_path = repo_settings_file(&repo);
    let error = plan_repo_binding(&repo, Some("bad/id")).expect_err("slash id invalid");
    assert!(matches!(error, RepoBindingError::InvalidProfileId(_)));
    assert!(!settings_path.exists());

    let empty = plan_repo_binding(&repo, Some("")).expect_err("empty id invalid");
    assert!(matches!(empty, RepoBindingError::InvalidProfileId(_)));

    let root = TempRoot::new("repo-binding-not-repo");
    let not_repo = root.join("plain-dir");
    fs::create_dir_all(&not_repo).unwrap();
    let error = write_repo_binding(&not_repo, Some("work")).expect_err("not a repo");
    assert!(matches!(error, RepoBindingError::NotARepository(_)));
}
