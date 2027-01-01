mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use common::{GitEnv, TempRoot, config_get, git_ok, git_output, init_git_repo};
#[cfg(not(unix))]
use identity::WINDOWS_PERMISSION_SKIP_NOTE;
use identity::{
    IdentityProfile, RepoLocalSyncPlan, SshKeyIssue, apply_repo_local_sync, check_ssh_key,
    git_environment, git_override_args, git_overrides, plan_repo_local_sync, ssh_command_for,
};

fn repo_env(tag: &str) -> (TempRoot, GitEnv, std::path::PathBuf) {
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
fn ssh_command_generation_includes_identities_only_and_quotes_spaces() {
    assert_eq!(ssh_command_for(None), None);
    assert_eq!(ssh_command_for(Some(Path::new(""))), None);

    let simple = ssh_command_for(Some(Path::new("/home/me/.ssh/id_work"))).unwrap();
    assert_eq!(simple, "ssh -i /home/me/.ssh/id_work -o IdentitiesOnly=yes");
    assert!(simple.contains("IdentitiesOnly=yes"));

    let spaced = ssh_command_for(Some(Path::new("/home/me/My Keys/id_work"))).unwrap();
    assert_eq!(
        spaced,
        "ssh -i \"/home/me/My Keys/id_work\" -o IdentitiesOnly=yes"
    );
    assert!(spaced.contains("IdentitiesOnly=yes"));

    let windows_style = ssh_command_for(Some(Path::new(r"C:\Users\Me\My Keys\id_work"))).unwrap();
    assert!(windows_style.contains("\"C:\\Users\\Me\\My Keys\\id_work\""));
    assert!(windows_style.ends_with(" -o IdentitiesOnly=yes"));

    let profile = IdentityProfile::new("work", "Work")
        .with_user("Work User", "work@example.com")
        .with_ssh_key("/home/me/My Keys/id_work");
    assert_eq!(profile.ssh_command(), Some(spaced));

    let no_key = IdentityProfile::new("personal", "Personal")
        .with_user("Personal User", "personal@example.com");
    assert_eq!(no_key.ssh_command(), None);
}

#[test]
fn ssh_key_existence_and_non_file_checks() {
    let root = TempRoot::new("ssh-exists");
    let missing = check_ssh_key(&root.join("missing-key"));
    assert!(!missing.exists);
    assert!(!missing.is_file);
    assert!(!missing.usable());
    assert_eq!(missing.issues, vec![SshKeyIssue::Missing]);

    let key_path = root.write("id_work", "synthetic key placeholder\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let existing = check_ssh_key(&key_path);
    assert!(existing.exists);
    assert!(existing.is_file);
    assert!(existing.usable());

    let dir_path = root.join("dir-as-key");
    fs::create_dir_all(&dir_path).unwrap();
    let directory = check_ssh_key(&dir_path);
    assert!(directory.exists);
    assert!(!directory.is_file);
    assert!(!directory.usable());
    assert!(directory.issues.contains(&SshKeyIssue::NotAFile));
}

#[cfg(not(unix))]
#[test]
fn windows_skips_posix_permission_check_with_note() {
    let root = TempRoot::new("ssh-windows-perms");
    let key_path = root.write("id_work", "synthetic key placeholder\n");
    let check = check_ssh_key(&key_path);
    assert!(check.exists && check.is_file && check.usable());
    assert!(!check.permissions_checked, "Windows skips POSIX mode check");
    assert_eq!(check.permissions_ok, None);
    assert!(check.issues.is_empty());
    assert_eq!(check.permission_note(), Some(WINDOWS_PERMISSION_SKIP_NOTE));
    assert!(WINDOWS_PERMISSION_SKIP_NOTE.contains("Windows"));
}

#[cfg(unix)]
#[test]
fn unix_checks_private_key_permissions_600_or_700() {
    use std::os::unix::fs::PermissionsExt;

    let root = TempRoot::new("ssh-unix-perms");
    let key_path = root.write("id_work", "synthetic key placeholder\n");
    fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
    let mode600 = check_ssh_key(&key_path);
    assert!(mode600.permissions_checked);
    assert_eq!(mode600.permissions_ok, Some(true));
    assert!(mode600.usable());
    assert!(mode600.issues.is_empty());

    fs::set_permissions(&key_path, fs::Permissions::from_mode(0o700)).unwrap();
    let mode700 = check_ssh_key(&key_path);
    assert_eq!(mode700.permissions_ok, Some(true));
    assert!(mode700.usable());

    fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
    let mode644 = check_ssh_key(&key_path);
    assert!(mode644.permissions_checked);
    assert_eq!(mode644.permissions_ok, Some(false));
    assert!(!mode644.usable());
    assert!(matches!(
        mode644.issues.as_slice(),
        [SshKeyIssue::InsecurePermissions { mode }] if *mode == 0o644
    ));
}

#[test]
fn git_overrides_and_environment_expose_identity_and_ssh_command() {
    let profile = IdentityProfile::new("work", "Work")
        .with_user("Work User", "work@example.com")
        .with_ssh_key("/home/me/.ssh/id_work");
    let ssh = "ssh -i /home/me/.ssh/id_work -o IdentitiesOnly=yes";
    assert_eq!(
        git_overrides(&profile),
        vec![
            ("user.name".to_string(), "Work User".to_string()),
            ("user.email".to_string(), "work@example.com".to_string()),
            ("core.sshCommand".to_string(), ssh.to_string()),
        ]
    );
    assert_eq!(profile.git_overrides(), git_overrides(&profile));
    assert_eq!(
        git_override_args(&profile),
        vec![
            "-c",
            "user.name=Work User",
            "-c",
            "user.email=work@example.com",
            "-c",
            &format!("core.sshCommand={ssh}"),
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>()
    );
    let env = git_environment(&profile);
    assert_eq!(
        env.get("GIT_AUTHOR_NAME").map(String::as_str),
        Some("Work User")
    );
    assert_eq!(
        env.get("GIT_COMMITTER_NAME").map(String::as_str),
        Some("Work User")
    );
    assert_eq!(
        env.get("GIT_AUTHOR_EMAIL").map(String::as_str),
        Some("work@example.com")
    );
    assert_eq!(
        env.get("GIT_COMMITTER_EMAIL").map(String::as_str),
        Some("work@example.com")
    );
    assert_eq!(env.get("GIT_SSH_COMMAND").map(String::as_str), Some(ssh));
    assert_eq!(env.len(), 5);

    // 未设 key / 空 user 字段时只生成实际存在的覆盖。
    let no_key = IdentityProfile::new("personal", "Personal")
        .with_user("Personal User", "personal@example.com");
    assert_eq!(
        git_overrides(&no_key),
        vec![
            ("user.name".to_string(), "Personal User".to_string()),
            ("user.email".to_string(), "personal@example.com".to_string()),
        ]
    );
    assert!(!git_environment(&no_key).contains_key("GIT_SSH_COMMAND"));

    let key_only = IdentityProfile::new("render", "Render").with_ssh_key("/home/me/.ssh/id_render");
    assert_eq!(
        key_only.git_overrides(),
        vec![(
            "core.sshCommand".to_string(),
            "ssh -i /home/me/.ssh/id_render -o IdentitiesOnly=yes".to_string()
        )]
    );
}

#[test]
fn git_override_args_and_environment_apply_in_real_git_commit() {
    let (_root, env, repo) = repo_env("apply-real-git");
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    git_ok(&repo, &env, &["add", "-A"]);

    let profile = IdentityProfile::new("work", "Work")
        .with_user("Work User", "work@example.com")
        .with_ssh_key("/home/me/.ssh/id_work");
    let mut args = profile.git_override_args();
    args.extend(
        ["commit", "-q", "-m", "commit via -c"]
            .into_iter()
            .map(str::to_string),
    );
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    git_ok(&repo, &env, &arg_refs);
    let author = git_ok(&repo, &env, &["log", "-1", "--format=%an|%ae"]);
    assert_eq!(author.trim(), "Work User|work@example.com");

    fs::write(repo.join("b.txt"), "two\n").unwrap();
    git_ok(&repo, &env, &["add", "-A"]);
    let author_profile = IdentityProfile::new("personal", "Personal")
        .with_user("Personal User", "personal@example.com");
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(&repo)
        .args(["commit", "-q", "-m", "commit via env"])
        .env("HOME", &env.home)
        .env("GIT_CONFIG_GLOBAL", &env.global_config)
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for (key, value) in author_profile.git_environment() {
        command.env(key, value);
    }
    let output = command.output().expect("spawn git commit with env");
    assert!(
        output.status.success(),
        "env commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let author = git_ok(&repo, &env, &["log", "-1", "--format=%an|%ae"]);
    assert_eq!(author.trim(), "Personal User|personal@example.com");
}

#[test]
fn repo_local_sync_plan_is_read_only_then_apply_writes_real_git_config() {
    let (root, env, repo) = repo_env("repo-local-sync");
    let key_path = root.join("My Keys").join("id_work");
    let profile = IdentityProfile::new("work", "Work")
        .with_user("Work User", "work@example.com")
        .with_ssh_key(&key_path);
    let expected_ssh =
        "ssh -i \"".to_string() + &key_path.to_string_lossy() + "\" -o IdentitiesOnly=yes";

    // 预置一个无关 local 键，验证不被破坏。
    git_ok(
        &repo,
        &env,
        &["config", "--local", "custom.keep", "keep-me"],
    );

    let plan: RepoLocalSyncPlan = plan_repo_local_sync(&profile, &repo).expect("plan local sync");
    assert_eq!(plan.repo_root, repo);
    assert!(plan.changed());
    assert_eq!(plan.settings.len(), 3);
    let keys: Vec<&str> = plan.settings.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(keys, vec!["user.name", "user.email", "core.sshCommand"]);
    for setting in &plan.settings {
        assert_eq!(setting.previous, None);
        assert!(setting.changed);
        assert_eq!(setting.argv[0], "git");
        assert_eq!(setting.argv[1], "-C");
        assert_eq!(setting.argv[2], repo.to_string_lossy());
        assert_eq!(setting.argv[3], "config");
        assert_eq!(setting.argv[4], "--local");
        assert_eq!(setting.argv[5], setting.key);
        assert_eq!(setting.argv[6], setting.value);
        assert_eq!(setting.argv.len(), 7);
    }
    assert_eq!(plan.settings[2].value, expected_ssh);

    // 写前 plan 不落盘：local config 仍未设置。
    for key in ["user.name", "user.email", "core.sshCommand"] {
        let probe = git_output(&repo, &env, &["config", "--local", "--get", key]);
        assert!(
            !probe.status.success(),
            "plan must not write local config key {key}"
        );
    }

    let applied = apply_repo_local_sync(&profile, &repo).expect("apply local sync");
    assert_eq!(applied, plan);
    assert_eq!(config_get(&repo, &env, "user.name"), "Work User");
    assert_eq!(config_get(&repo, &env, "user.email"), "work@example.com");
    assert_eq!(config_get(&repo, &env, "core.sshCommand"), expected_ssh);
    assert_eq!(config_get(&repo, &env, "custom.keep"), "keep-me");

    // 第二次 plan：无改动，apply 不重复写。
    let second = plan_repo_local_sync(&profile, &repo).unwrap();
    assert!(!second.changed());
    for setting in &second.settings {
        assert!(!setting.changed);
        assert!(setting.previous.is_some());
    }
    apply_repo_local_sync(&profile, &repo).unwrap();
    assert_eq!(config_get(&repo, &env, "core.sshCommand"), expected_ssh);
}
