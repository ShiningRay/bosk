mod common;

use std::fs;

use common::{GitEnv, TempRoot, git_ok, init_git_repo, show_origin_value, slash_path};
use identity::{
    DirRule, GitSyncPaths, IdentityConfig, IdentityProfile, IdentityStore, ResolveContext,
    ResolveSource, apply_include_if_sync, plan_include_if_sync, render_include_if,
    render_profile_gitconfig, revert_include_if_sync,
};

struct Fixture {
    root: TempRoot,
    home: std::path::PathBuf,
    env: GitEnv,
    paths: GitSyncPaths,
    baseline_global: String,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = TempRoot::new(tag);
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        let global = root.join("isolated-global.gitconfig");
        let baseline_global =
            "[user]\n\tname = Personal User\n\temail = personal@example.com\n[alias]\n\tco = checkout\n"
                .to_string();
        fs::write(&global, &baseline_global).unwrap();
        let env = GitEnv::new(&home, &global);
        let paths = GitSyncPaths::new(&home).with_global_gitconfig(&global);
        Self {
            root,
            home,
            env,
            paths,
            baseline_global,
        }
    }

    fn work_profile(&self) -> IdentityProfile {
        let key_path = self.home.join(".ssh").join("My Keys").join("id_work");
        if let Some(parent) = key_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        if !key_path.exists() {
            fs::write(&key_path, "synthetic key placeholder\n").unwrap();
        }
        IdentityProfile::new("work", "Work")
            .with_user("Work User", "work@example.com")
            .with_ssh_key(key_path)
    }
}

#[test]
fn render_profile_gitconfig_and_include_if_roundtrip_through_git_config() {
    let fixture = Fixture::new("include-render");
    let profile = fixture.work_profile();
    let rendered = render_profile_gitconfig(&profile);
    assert!(rendered.contains("[user]\n"));
    assert!(rendered.contains("\tname = Work User\n"));
    assert!(rendered.contains("\temail = work@example.com\n"));
    assert!(rendered.contains("[core]\n"));
    assert!(rendered.contains("IdentitiesOnly=yes"));
    assert!(rendered.ends_with('\n'));

    let profile_file = fixture.root.write("profile.gitconfig", &rendered);
    let file_arg = profile_file.to_str().expect("utf8 profile file");
    let name = git_ok(
        &fixture.root.path,
        &fixture.env,
        &["config", "--file", file_arg, "--get", "user.name"],
    );
    assert_eq!(name.trim_end_matches(['\r', '\n']), "Work User");
    let email = git_ok(
        &fixture.root.path,
        &fixture.env,
        &["config", "--file", file_arg, "--get", "user.email"],
    );
    assert_eq!(email.trim_end_matches(['\r', '\n']), "work@example.com");
    let ssh = git_ok(
        &fixture.root.path,
        &fixture.env,
        &["config", "--file", file_arg, "--get", "core.sshCommand"],
    );
    let expected_ssh = profile.ssh_command().expect("ssh command with key");
    assert_eq!(ssh.trim_end_matches(['\r', '\n']), expected_ssh);
    assert!(expected_ssh.contains("\""));
    assert!(expected_ssh.ends_with(" -o IdentitiesOnly=yes"));

    let work_dir = fixture.home.join("work");
    let section = render_include_if(&work_dir, &profile_file);
    let expected_gitdir = format!("gitdir:{}/", slash_path(&work_dir));
    assert!(section.starts_with(&format!("[includeIf \"{expected_gitdir}\"]\n")));
    assert!(section.contains("path ="));
    assert!(section.contains(&slash_path(&profile_file)));
    assert!(section.ends_with('\n'));
    assert!(!section.contains("work//\""));

    // 已有末尾 `/` 的目录不会生成双斜杠。
    let with_slash = std::path::PathBuf::from(format!("{}/", work_dir.to_string_lossy()));
    let section_with_slash = render_include_if(&with_slash, &profile_file);
    assert!(section_with_slash.starts_with(&format!("[includeIf \"{expected_gitdir}\"]\n")));
}

#[test]
fn default_resolution_and_plan_never_modify_global_gitconfig() {
    let fixture = Fixture::new("include-no-sync");
    let work_repo = fixture.home.join("work").join("repo");
    init_git_repo(&work_repo, &fixture.env);
    let profile = fixture.work_profile();
    let config = IdentityConfig {
        profiles: vec![profile.clone()],
        default_profile: None,
        dir_rules: vec![DirRule {
            pattern: "~/work/**".to_string(),
            profile: "work".to_string(),
        }],
        ..IdentityConfig::default()
    };
    let store = IdentityStore::new(fixture.root.join("state"));
    store.save(&config).unwrap();
    let loaded = store.load_config();
    let resolved = loaded
        .resolve(&ResolveContext::new(&work_repo).with_home_dir(&fixture.home))
        .expect("dir rule resolves work");
    assert_eq!(resolved.profile.id, "work");
    assert_eq!(resolved.source, ResolveSource::DirRule);

    // 默认流程：不改全局 gitconfig、不生成 profile 文件、终端 git 仍用全局默认。
    assert_eq!(
        fs::read_to_string(&fixture.paths.global_gitconfig).unwrap(),
        fixture.baseline_global
    );
    let profile_file = fixture.paths.profile_gitconfig_path("work").unwrap();
    assert!(!profile_file.exists());
    assert!(!fixture.paths.identities_dir.exists());
    let (origin, email) = show_origin_value(&work_repo, &fixture.env, "user.email");
    assert_eq!(email, "personal@example.com");
    assert!(origin.contains("isolated-global.gitconfig"));
    assert!(!origin.contains("identities"));

    // plan 只读：预览将修改的文件与键值，但不写盘。
    let plan =
        plan_include_if_sync(&profile, &fixture.home.join("work"), &fixture.paths).expect("plan");
    assert!(plan.global_gitconfig_changed);
    assert!(plan.profile_file_changed);
    assert_eq!(plan.profile_file, profile_file);
    assert_eq!(plan.global_gitconfig, fixture.paths.global_gitconfig);
    assert!(
        plan.include_if_block
            .contains("# >>> bosk identity sync profile=work gitdir=")
    );
    assert!(
        plan.include_if_block
            .contains("# <<< bosk identity sync profile=work gitdir=")
    );
    assert!(plan.settings.iter().any(|s| s.file == plan.profile_file
        && s.section == "user"
        && s.key == "name"
        && s.value == "Work User"));
    assert!(
        plan.settings
            .iter()
            .any(|s| s.section == "user" && s.key == "email" && s.value == "work@example.com")
    );
    assert!(plan.settings.iter().any(|s| s.section == "core"
        && s.key == "sshCommand"
        && s.value == profile.ssh_command().unwrap()));
    assert!(plan.settings.iter().any(|s| s.file == plan.global_gitconfig
        && s.section.starts_with("includeIf \"gitdir:")
        && s.key == "path"));
    assert_eq!(plan.files.len(), 2);

    assert_eq!(
        fs::read_to_string(&fixture.paths.global_gitconfig).unwrap(),
        fixture.baseline_global
    );
    assert!(!profile_file.exists());
    assert!(!fixture.paths.identities_dir.exists());
    assert_eq!(
        show_origin_value(&work_repo, &fixture.env, "user.email").1,
        "personal@example.com"
    );
}

#[test]
fn apply_include_if_sync_matches_terminal_git_and_revert_restores() {
    let fixture = Fixture::new("include-apply");
    let work_dir = fixture.home.join("work");
    let work_repo = work_dir.join("repo");
    let personal_repo = fixture.home.join("personal").join("repo");
    init_git_repo(&work_repo, &fixture.env);
    init_git_repo(&personal_repo, &fixture.env);
    let profile = fixture.work_profile();
    let expected_ssh = profile.ssh_command().unwrap();

    assert_eq!(
        show_origin_value(&work_repo, &fixture.env, "user.email").1,
        "personal@example.com"
    );

    let plan = apply_include_if_sync(&profile, &work_dir, &fixture.paths).expect("apply sync");
    assert!(plan.global_gitconfig_changed);
    assert!(plan.profile_file_changed);
    let profile_file = fixture
        .paths
        .profile_gitconfig_path("work")
        .expect("profile path");
    assert!(profile_file.is_file());
    assert_eq!(
        fs::read_to_string(&profile_file).unwrap(),
        render_profile_gitconfig(&profile)
    );

    let global_text = fs::read_to_string(&fixture.paths.global_gitconfig).unwrap();
    assert!(global_text.starts_with(&fixture.baseline_global));
    assert!(global_text.contains("[alias]"));
    let expected_gitdir = format!("gitdir:{}/", slash_path(&work_dir));
    assert!(global_text.contains(&format!("[includeIf \"{expected_gitdir}\"]")));
    assert!(global_text.contains(&slash_path(&profile_file)));
    assert_eq!(
        global_text
            .matches("# >>> bosk identity sync profile=work gitdir=")
            .count(),
        1
    );

    // 真 git 验证：终端 git 与 app 一致（show-origin 指向 work profile 文件）。
    let (origin_email, email) = show_origin_value(&work_repo, &fixture.env, "user.email");
    assert_eq!(email, "work@example.com");
    assert!(
        origin_email.contains("identities/work.gitconfig"),
        "origin={origin_email}"
    );
    let (origin_name, name) = show_origin_value(&work_repo, &fixture.env, "user.name");
    assert_eq!(name, "Work User");
    assert!(origin_name.contains("identities/work.gitconfig"));
    let (origin_ssh, ssh) = show_origin_value(&work_repo, &fixture.env, "core.sshCommand");
    assert_eq!(ssh, expected_ssh);
    assert!(origin_ssh.contains("identities/work.gitconfig"));

    // 真实提交使用 work 身份（includeIf 对终端/提交生效）。
    fs::write(work_repo.join("work.txt"), "work\n").unwrap();
    git_ok(&work_repo, &fixture.env, &["add", "-A"]);
    git_ok(
        &work_repo,
        &fixture.env,
        &["commit", "-q", "-m", "work commit"],
    );
    let author = git_ok(&work_repo, &fixture.env, &["log", "-1", "--format=%an|%ae"]);
    assert_eq!(author.trim(), "Work User|work@example.com");

    // 目录规则外的 personal 仓不受影响。
    let (origin_personal, email_personal) =
        show_origin_value(&personal_repo, &fixture.env, "user.email");
    assert_eq!(email_personal, "personal@example.com");
    assert!(origin_personal.contains("isolated-global.gitconfig"));
    assert!(!origin_personal.contains("identities"));

    // 重复 apply 幂等：不重复插入标记块。
    let second = apply_include_if_sync(&profile, &work_dir, &fixture.paths).unwrap();
    assert!(!second.profile_file_changed);
    assert!(!second.global_gitconfig_changed);
    assert!(second.files.is_empty());
    assert_eq!(
        fs::read_to_string(&fixture.paths.global_gitconfig).unwrap(),
        global_text
    );

    // revert：精确恢复全局配置（含用户原有 alias），删除生成的 profile 文件。
    let revert = revert_include_if_sync("work", &work_dir, &fixture.paths).unwrap();
    assert!(revert.global_gitconfig_changed);
    assert!(revert.profile_file_removed);
    assert_eq!(
        fs::read_to_string(&fixture.paths.global_gitconfig).unwrap(),
        fixture.baseline_global
    );
    assert!(!profile_file.exists());
    let (origin_after, email_after) = show_origin_value(&work_repo, &fixture.env, "user.email");
    assert_eq!(email_after, "personal@example.com");
    assert!(origin_after.contains("isolated-global.gitconfig"));
    assert_eq!(
        show_origin_value(&personal_repo, &fixture.env, "user.email").1,
        "personal@example.com"
    );

    // 再次 revert 幂等。
    let revert_again = revert_include_if_sync("work", &work_dir, &fixture.paths).unwrap();
    assert!(!revert_again.global_gitconfig_changed);
    assert!(!revert_again.profile_file_removed);
    assert!(revert_again.files.is_empty());
}

#[test]
fn sync_blocks_are_scoped_per_directory_and_profile_file_survives_until_last_revert() {
    let fixture = Fixture::new("include-scoped");
    let work_a = fixture.home.join("work").join("alpha");
    let work_b = fixture.home.join("work").join("beta");
    let repo_a = work_a.join("repo");
    let repo_b = work_b.join("repo");
    init_git_repo(&repo_a, &fixture.env);
    init_git_repo(&repo_b, &fixture.env);
    let profile = fixture.work_profile();

    apply_include_if_sync(&profile, &work_a, &fixture.paths).unwrap();
    apply_include_if_sync(&profile, &work_b, &fixture.paths).unwrap();
    let profile_file = fixture.paths.profile_gitconfig_path("work").unwrap();
    assert!(profile_file.is_file());
    assert_eq!(
        show_origin_value(&repo_a, &fixture.env, "user.email").1,
        "work@example.com"
    );
    assert_eq!(
        show_origin_value(&repo_b, &fixture.env, "user.email").1,
        "work@example.com"
    );
    let global_two = fs::read_to_string(&fixture.paths.global_gitconfig).unwrap();
    assert_eq!(
        global_two
            .matches("# >>> bosk identity sync profile=work gitdir=")
            .count(),
        2
    );

    // 回退第一个目录：另一个目录仍生效，profile 文件保留。
    let revert_a = revert_include_if_sync("work", &work_a, &fixture.paths).unwrap();
    assert!(revert_a.global_gitconfig_changed);
    assert!(
        !revert_a.profile_file_removed,
        "profile file is still referenced by beta block"
    );
    assert!(profile_file.is_file());
    assert_eq!(
        show_origin_value(&repo_a, &fixture.env, "user.email").1,
        "personal@example.com"
    );
    assert_eq!(
        show_origin_value(&repo_b, &fixture.env, "user.email").1,
        "work@example.com"
    );

    // 回退第二个目录：现在无引用，profile 文件删除且全局配置恢复原状。
    let revert_b = revert_include_if_sync("work", &work_b, &fixture.paths).unwrap();
    assert!(revert_b.profile_file_removed);
    assert!(!profile_file.exists());
    assert_eq!(
        fs::read_to_string(&fixture.paths.global_gitconfig).unwrap(),
        fixture.baseline_global
    );
    assert_eq!(
        show_origin_value(&repo_b, &fixture.env, "user.email").1,
        "personal@example.com"
    );
}
