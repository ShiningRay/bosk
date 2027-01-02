//! Real git / git-config / ssh-keygen / gpg integration tests.
//!
//! External tools are detected at runtime; tests that require a tool print an
//! explicit skip line when it is unavailable instead of pretending to pass.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use signing::{
    GitConfig, GitConfigScope, GitSigningSettings, GpgKeygenRequest, GpgOptions, KEY_GPG_FORMAT,
    SigningConfig, SigningFormat, SigningStatus, VerifyOptions, allowed_signers_line,
    detect_gpg_program, detect_ssh_keygen_program, generate_gpg_key_with, list_secret_keys_with,
    list_ssh_public_keys, list_ssh_public_keys_with_fingerprints, parse_colons,
    upsert_allowed_signer, verify_commit, verify_commit_with, verify_tag, verify_tag_with,
};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

// Serialize tests that write and spawn wrapper scripts: a concurrent fork in
// this process can inherit a writable script fd and make the immediate exec
// fail with ETXTBSY on Linux.
static SCRIPT_SPAWN_LOCK: Mutex<()> = Mutex::new(());

struct TempDir {
    root: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        Self::at(std::env::temp_dir(), tag)
    }

    /// Short path under `/tmp` on Unix (macOS `TMPDIR` can be too long for
    /// gpg-agent's unix socket path limit; `/tmp` keeps it short).
    fn short(tag: &str) -> Self {
        #[cfg(unix)]
        {
            let base = PathBuf::from("/tmp");
            if base.is_dir() {
                return Self::at(base, tag);
            }
        }
        Self::new(tag)
    }

    fn at(base: PathBuf, tag: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!(
            "bosk-signing-e2e-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create temp root");
        Self { root }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn isolated_env(root: &Path) -> Vec<(String, String)> {
    vec![
        (
            "GIT_CONFIG_GLOBAL".to_owned(),
            root.join("global.gitconfig").to_string_lossy().into_owned(),
        ),
        ("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned()),
        ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
        ("GIT_EDITOR".to_owned(), "true".to_owned()),
        ("LC_ALL".to_owned(), "C".to_owned()),
    ]
}

fn config_client(repo: Option<&Path>, env: &[(String, String)]) -> GitConfig {
    let mut client = match repo {
        Some(repo) => GitConfig::new(repo),
        None => GitConfig::global(),
    };
    for (key, value) in env {
        client = client.with_env(key.clone(), value.clone());
    }
    client
}

fn run_git_raw(repo: Option<&Path>, args: &[&str], env: &[(String, String)]) -> Output {
    let mut command = Command::new("git");
    if let Some(repo) = repo {
        command.arg("-C").arg(repo);
    }
    command.args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("spawn git")
}

fn git_ok(repo: Option<&Path>, args: &[&str], env: &[(String, String)]) -> String {
    let output = run_git_raw(repo, args, env);
    assert!(
        output.status.success(),
        "git {args:?} failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn init_repo(root: &Path, env: &[(String, String)]) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(&repo).expect("create repo dir");
    git_ok(Some(&repo), &["init", "-q"], env);
    git_ok(Some(&repo), &["config", "user.name", "Bosk Tester"], env);
    git_ok(
        Some(&repo),
        &["config", "user.email", "tester@example.com"],
        env,
    );
    git_ok(Some(&repo), &["config", "core.autocrlf", "false"], env);
    git_ok(Some(&repo), &["config", "commit.gpgsign", "false"], env);
    let hooks = root.join("empty-hooks");
    fs::create_dir_all(&hooks).expect("create hooks dir");
    let hooks_arg = hooks.to_string_lossy().replace('\\', "/");
    git_ok(Some(&repo), &["config", "core.hooksPath", &hooks_arg], env);
    repo
}

fn commit_file(repo: &Path, name: &str, contents: &str, message: &str, env: &[(String, String)]) {
    fs::write(repo.join(name), contents).expect("write file");
    git_ok(Some(repo), &["add", "--", name], env);
    git_ok(Some(repo), &["commit", "-q", "-m", message], env);
}

#[test]
fn git_config_roundtrip_global_local_plan_and_show_origin() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = TempDir::new("config");
    let env = isolated_env(&dir.root);
    let repo = init_repo(&dir.root, &env);
    let global = config_client(None, &env);
    let local = config_client(Some(&repo), &env);
    let global_path = dir.root.join("global.gitconfig");

    // Off changes nothing and does not create the config file.
    let mut off = SigningConfig::new(SigningFormat::Off);
    off.signing_key = Some("IGNORED".to_owned());
    off.sign_commits = true;
    off.sign_tags = true;
    let off_plan = global
        .plan_signing_config(GitConfigScope::Global, &off)
        .expect("off plan");
    assert!(off_plan.settings.is_empty());
    global
        .apply_signing_config_plan(&off_plan)
        .expect("apply empty plan");
    assert!(!global_path.exists(), "off must not create gitconfig");

    // Global plan lists key/values before writing anything.
    let global_config = SigningConfig::new(SigningFormat::Ssh)
        .with_signing_key("~/.ssh/id_ed25519")
        .with_ssh_program("ssh-keygen")
        .with_allowed_signers_file("/tmp/allowed_signers")
        .with_defaults(true, true);
    let plan = global
        .plan_signing_config(GitConfigScope::Global, &global_config)
        .expect("global plan");
    assert_eq!(plan.scope, GitConfigScope::Global);
    let keys: Vec<&str> = plan.settings.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(
        keys,
        vec![
            "gpg.format",
            "user.signingkey",
            "commit.gpgsign",
            "tag.gpgsign",
            "gpg.ssh.program",
            "gpg.ssh.allowedSignersFile",
        ]
    );
    assert!(
        plan.settings
            .iter()
            .all(|s| s.changed && s.previous.is_none())
    );
    assert_eq!(plan.settings[0].value, "ssh");
    assert_eq!(plan.settings[2].value, "true");
    assert_eq!(plan.settings[3].value, "true");
    assert_eq!(plan.settings[4].value, "ssh-keygen");
    assert_eq!(plan.settings[5].value, "/tmp/allowed_signers");
    assert!(
        !global_path.exists(),
        "planning must not write git config before apply"
    );
    global
        .apply_signing_config_plan(&plan)
        .expect("apply global plan");
    assert!(global_path.exists(), "apply must create global gitconfig");
    assert_eq!(
        global
            .get(KEY_GPG_FORMAT, Some(GitConfigScope::Global))
            .unwrap()
            .as_deref(),
        Some("ssh")
    );
    let settings = global
        .read_signing_settings(Some(GitConfigScope::Global))
        .expect("read global");
    assert_eq!(
        settings,
        GitSigningSettings {
            format: Some(SigningFormat::Ssh),
            format_raw: Some("ssh".to_owned()),
            signing_key: Some("~/.ssh/id_ed25519".to_owned()),
            sign_commits: Some(true),
            sign_tags: Some(true),
            gpg_program: None,
            ssh_program: Some("ssh-keygen".to_owned()),
            allowed_signers_file: Some(PathBuf::from("/tmp/allowed_signers")),
        }
    );

    // Second plan is unchanged; apply is idempotent.
    let plan_again = global
        .plan_signing_config(GitConfigScope::Global, &global_config)
        .expect("second plan");
    assert!(plan_again.is_unchanged());
    assert!(plan_again.changed_settings().is_empty());
    global
        .apply_signing_config_plan(&plan_again)
        .expect("idempotent apply");
    assert_eq!(
        fs::read_to_string(&global_path)
            .unwrap()
            .matches("[gpg]")
            .count(),
        1
    );

    // --show-origin reports the isolated global gitconfig path.
    let with_origin = global
        .get_with_origin(KEY_GPG_FORMAT, Some(GitConfigScope::Global))
        .expect("get with origin")
        .expect("gpg.format present");
    assert_eq!(with_origin.key, "gpg.format");
    assert_eq!(with_origin.value, "ssh");
    assert!(
        with_origin
            .origin
            .as_deref()
            .unwrap_or("")
            .contains("global.gitconfig"),
        "unexpected origin: {:?}",
        with_origin.origin
    );

    // Local config overrides only the keys it sets.
    let local_config = SigningConfig::new(SigningFormat::OpenPgp)
        .with_signing_key("0123456789ABCDEF")
        .with_gpg_program("gpg")
        .with_defaults(false, true);
    let local_plan = local
        .plan_signing_config(GitConfigScope::Local, &local_config)
        .expect("local plan");
    assert_eq!(local_plan.scope, GitConfigScope::Local);
    for setting in &local_plan.settings {
        if setting.key == "commit.gpgsign" {
            assert_eq!(setting.previous.as_deref(), Some("false"));
            assert_eq!(setting.value, "false");
            assert!(!setting.changed, "existing false value is unchanged");
        } else {
            assert_eq!(setting.previous, None, "key: {}", setting.key);
            assert!(setting.changed, "key: {}", setting.key);
        }
    }
    local
        .apply_signing_config(GitConfigScope::Local, &local_config)
        .expect("apply local");
    let local_settings = local
        .read_signing_settings(Some(GitConfigScope::Local))
        .expect("read local");
    assert_eq!(local_settings.format, Some(SigningFormat::OpenPgp));
    assert_eq!(
        local_settings.signing_key.as_deref(),
        Some("0123456789ABCDEF")
    );
    assert_eq!(local_settings.sign_commits, Some(false));
    assert_eq!(local_settings.sign_tags, Some(true));
    assert_eq!(local_settings.gpg_program.as_deref(), Some("gpg"));
    assert_eq!(local_settings.ssh_program, None);
    assert_eq!(local_settings.allowed_signers_file, None);

    // Effective read merges local over global.
    let effective = local.read_signing_settings(None).expect("read effective");
    assert_eq!(effective.format, Some(SigningFormat::OpenPgp));
    assert_eq!(effective.format_raw.as_deref(), Some("openpgp"));
    assert_eq!(effective.signing_key.as_deref(), Some("0123456789ABCDEF"));
    assert_eq!(effective.sign_commits, Some(false));
    assert_eq!(effective.sign_tags, Some(true));
    assert_eq!(effective.gpg_program.as_deref(), Some("gpg"));
    assert_eq!(effective.ssh_program.as_deref(), Some("ssh-keygen"));
    assert_eq!(
        effective.allowed_signers_file.as_deref(),
        Some(Path::new("/tmp/allowed_signers"))
    );

    // Invalid boolean values are rejected with the key/value in the error.
    local
        .set("commit.gpgsign", "maybe", GitConfigScope::Local)
        .expect("set invalid bool raw");
    let err = local
        .read_signing_settings(Some(GitConfigScope::Local))
        .expect_err("invalid bool must fail");
    assert!(err.to_string().contains("commit.gpgsign"), "{err}");
    local
        .set("commit.gpgsign", "false", GitConfigScope::Local)
        .expect("restore bool");

    // Unset makes local read absent and effective read fall back to global.
    local
        .unset(KEY_GPG_FORMAT, GitConfigScope::Local)
        .expect("unset local format");
    local
        .unset(KEY_GPG_FORMAT, GitConfigScope::Local)
        .expect("unset missing key is a no-op");
    assert_eq!(
        local
            .get(KEY_GPG_FORMAT, Some(GitConfigScope::Local))
            .unwrap(),
        None
    );
    assert_eq!(
        local.get(KEY_GPG_FORMAT, None).unwrap().as_deref(),
        Some("ssh")
    );

    // Local scope without a repo is rejected before spawning git.
    let no_repo = config_client(None, &env);
    let err = no_repo
        .get(KEY_GPG_FORMAT, Some(GitConfigScope::Local))
        .expect_err("local without repo");
    assert!(err.to_string().contains("requires a repository"), "{err}");
}

#[test]
fn ssh_discovery_allowed_signers_config_and_real_signing() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(ssh_keygen) = detect_ssh_keygen_program() else {
        eprintln!("skip: ssh-keygen not found in PATH");
        return;
    };
    let ssh_keygen_str = ssh_keygen.to_string_lossy().into_owned();
    let dir = TempDir::new("ssh-e2e");
    let env = isolated_env(&dir.root);
    let repo = init_repo(&dir.root, &env);

    let ssh_dir = dir.root.join("ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    let private_key = ssh_dir.join("id_ed25519");
    let keygen = Command::new(&ssh_keygen)
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "Bosk Tester <tester@example.com>",
            "-f",
        ])
        .arg(&private_key)
        .output()
        .expect("run ssh-keygen");
    assert!(
        keygen.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&keygen.stderr)
    );
    fs::write(ssh_dir.join("config"), "Host example.com\n").unwrap();

    let keys = list_ssh_public_keys(&ssh_dir).expect("list ssh keys");
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].key_type, "ssh-ed25519");
    assert_eq!(
        keys[0].comment.as_deref(),
        Some("Bosk Tester <tester@example.com>")
    );
    assert_eq!(keys[0].fingerprint, None);
    let with_fp =
        list_ssh_public_keys_with_fingerprints(&ssh_dir, &ssh_keygen_str).expect("fingerprints");
    let fingerprint = with_fp[0]
        .fingerprint
        .as_deref()
        .expect("fingerprint present");
    assert!(
        fingerprint.starts_with("SHA256:"),
        "fingerprint: {fingerprint}"
    );

    let allowed = dir.root.join("config").join("allowed_signers");
    let first = upsert_allowed_signer(&allowed, "tester@example.com", &keys[0]).expect("upsert");
    assert!(first.changed);
    assert_eq!(first.entry_count, 1);
    assert_eq!(
        first.line,
        format!(
            "tester@example.com namespaces=\"git\" {} {}",
            keys[0].key_type, keys[0].key_data
        )
    );
    assert_eq!(
        fs::read_to_string(&allowed).unwrap(),
        format!("{}\n", first.line)
    );
    let first_bytes = fs::read(&allowed).unwrap();
    let second =
        upsert_allowed_signer(&allowed, "tester@example.com", &keys[0]).expect("idempotent");
    assert!(!second.changed);
    assert_eq!(fs::read(&allowed).unwrap(), first_bytes);
    assert_eq!(
        allowed_signers_line("tester@example.com", &keys[0]).unwrap(),
        first.line
    );

    // Configure the repo via the signing crate's config planner.
    let local = config_client(Some(&repo), &env);
    let config = SigningConfig::new(SigningFormat::Ssh)
        .with_signing_key(private_key.to_string_lossy())
        .with_ssh_program("ssh-keygen")
        .with_allowed_signers_file(&allowed)
        .with_defaults(true, true);
    let plan = local
        .plan_signing_config(GitConfigScope::Local, &config)
        .expect("plan ssh config");
    assert_eq!(plan.changed_settings().len(), 6);
    local
        .apply_signing_config_plan(&plan)
        .expect("apply ssh config");

    // commit.gpgsign=true makes a plain `git commit` signed.
    commit_file(&repo, "a.txt", "hello\n", "ssh signed", &env);
    let raw = git_ok(Some(&repo), &["cat-file", "commit", "HEAD"], &env);
    assert!(raw.contains("gpgsig"), "commit missing gpgsig: {raw}");
    assert_eq!(
        git_ok(Some(&repo), &["log", "-1", "--format=%G?"], &env).trim(),
        "G"
    );
    let info = verify_commit(&repo, "HEAD").expect("verify signed commit");
    assert_eq!(info.status, SigningStatus::Good);
    assert_eq!(info.signer.as_deref(), Some("tester@example.com"));
    assert_eq!(info.fingerprint.as_deref(), Some(fingerprint));
    assert!(info.hint.is_none(), "unexpected hint: {:?}", info.hint);
    assert!(
        info.output.contains("Good \"git\" signature"),
        "output: {}",
        info.output
    );
    let info2 = verify_commit_with(
        &repo,
        "HEAD",
        &VerifyOptions {
            ssh_program: Some(ssh_keygen_str.clone()),
            ..VerifyOptions::default()
        },
    )
    .expect("verify with options");
    assert_eq!(info2.status, SigningStatus::Good);

    // Signed annotated tag verifies Good; unsigned/lightweight tags are Unsigned.
    git_ok(Some(&repo), &["tag", "-s", "v1", "-m", "signed tag"], &env);
    let tag_info = verify_tag(&repo, "v1").expect("verify signed tag");
    assert_eq!(tag_info.status, SigningStatus::Good);
    assert_eq!(tag_info.signer.as_deref(), Some("tester@example.com"));
    assert_eq!(tag_info.fingerprint.as_deref(), Some(fingerprint));
    assert!(tag_info.hint.is_none());
    git_ok(
        Some(&repo),
        &[
            "-c",
            "tag.gpgsign=false",
            "tag",
            "-a",
            "v-unsigned",
            "-m",
            "unsigned annotated",
        ],
        &env,
    );
    let unsigned_tag = verify_tag(&repo, "v-unsigned").expect("verify unsigned tag");
    assert_eq!(unsigned_tag.status, SigningStatus::Unsigned);
    git_ok(
        Some(&repo),
        &["-c", "tag.gpgsign=false", "tag", "v-light"],
        &env,
    );
    let light_tag = verify_tag(&repo, "v-light").expect("verify lightweight tag");
    assert_eq!(light_tag.status, SigningStatus::Unsigned);
    let missing_tag = verify_tag(&repo, "does-not-exist").expect_err("missing tag");
    assert!(
        missing_tag.to_string().contains("not found"),
        "{missing_tag}"
    );

    // Unsigned commit is detected without invoking a signer.
    fs::write(repo.join("b.txt"), "unsigned\n").unwrap();
    git_ok(Some(&repo), &["add", "--", "b.txt"], &env);
    git_ok(
        Some(&repo),
        &["commit", "-q", "--no-gpg-sign", "-m", "unsigned"],
        &env,
    );
    let unsigned = verify_commit(&repo, "HEAD").expect("verify unsigned commit");
    assert_eq!(unsigned.status, SigningStatus::Unsigned);
    assert_eq!(unsigned.signer, None);
    assert!(unsigned.output.is_empty());

    // Missing allowed_signers file yields an actionable hint.
    let missing_allowed = dir.root.join("missing_allowed_signers");
    local
        .set(
            "gpg.ssh.allowedSignersFile",
            &missing_allowed.to_string_lossy(),
            GitConfigScope::Local,
        )
        .expect("set missing allowed signers");
    let with_missing = verify_commit(&repo, "v1^{commit}").expect("verify with missing file");
    assert_ne!(with_missing.status, SigningStatus::Good);
    let hint = with_missing.hint.expect("missing allowed signers hint");
    assert!(hint.contains("does not exist"), "hint: {hint}");
    assert!(hint.contains("allowedSignersFile"), "hint: {hint}");

    // Allowed signers file with a different key -> no matching principal hint.
    // (Git authorizes by key blob, so only an unknown key triggers this.)
    let wrong_allowed = dir.root.join("wrong_allowed_signers");
    let other_ssh_dir = dir.root.join("ssh-other");
    fs::create_dir_all(&other_ssh_dir).unwrap();
    let other_private = other_ssh_dir.join("id_ed25519");
    let other_keygen = Command::new(&ssh_keygen)
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "other@example.com",
            "-f",
        ])
        .arg(&other_private)
        .output()
        .expect("run ssh-keygen for other key");
    assert!(other_keygen.status.success());
    let other_keys = list_ssh_public_keys(&other_ssh_dir).unwrap();
    assert_eq!(other_keys.len(), 1);
    let wrong_line = allowed_signers_line("other@example.com", &other_keys[0]).unwrap();
    fs::write(&wrong_allowed, format!("{wrong_line}\n")).unwrap();
    let with_wrong = verify_commit_with(
        &repo,
        "v1^{commit}",
        &VerifyOptions {
            allowed_signers_file: Some(wrong_allowed.clone()),
            ..VerifyOptions::default()
        },
    )
    .expect("verify with wrong principal");
    assert_ne!(with_wrong.status, SigningStatus::Good);
    let wrong_hint = with_wrong.hint.expect("wrong principal hint");
    assert!(
        wrong_hint.contains("did not verify") || wrong_hint.contains("No principal"),
        "hint: {wrong_hint}"
    );

    // Verification override with the correct allowed signers file succeeds.
    let override_info = verify_tag_with(
        &repo,
        "v1",
        &VerifyOptions {
            allowed_signers_file: Some(allowed.clone()),
            ..VerifyOptions::default()
        },
    )
    .expect("verify tag with override");
    assert_eq!(override_info.status, SigningStatus::Good);
}

fn write_gpg_wrapper(root: &Path, gpg: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let wrapper = root.join("gpg-wrapper.cmd");
        let temp_wrapper = root.join("gpg-wrapper.cmd.tmp");
        let script = format!(
            "@echo off\r\ncd /d \"{}\"\r\n\"{}\" --homedir gnupg %*\r\n",
            root.display(),
            gpg.display()
        );
        // Temp file + rename: never expose an executable that is still open for
        // writing while another test thread may fork (Linux ETXTBSY).
        fs::write(&temp_wrapper, script).expect("write gpg wrapper");
        fs::rename(&temp_wrapper, &wrapper).expect("rename gpg wrapper");
        wrapper
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let wrapper = root.join("gpg-wrapper.sh");
        let temp_wrapper = root.join("gpg-wrapper.sh.tmp");
        let script = format!(
            "#!/bin/sh\ncd '{}' || exit 1\nexec '{}' --homedir gnupg \"$@\"\n",
            root.display(),
            gpg.display()
        );
        fs::write(&temp_wrapper, script).expect("write gpg wrapper");
        let mut perms = fs::metadata(&temp_wrapper).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&temp_wrapper, perms).unwrap();
        fs::rename(&temp_wrapper, &wrapper).expect("rename gpg wrapper");
        wrapper
    }
}

fn kill_gpg_agent(root: &Path, gpg: &Path) {
    let mut gpgconf = gpg.to_path_buf();
    #[cfg(windows)]
    gpgconf.set_file_name("gpgconf.exe");
    #[cfg(not(windows))]
    gpgconf.set_file_name("gpgconf");
    let _ = Command::new(gpgconf)
        .args(["--homedir", "gnupg", "--kill", "gpg-agent"])
        .current_dir(root)
        .output();
}

#[test]
fn gpg_discovery_generation_and_real_signing() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(gpg) = detect_gpg_program() else {
        eprintln!("skip: gpg not found in PATH or known install locations");
        return;
    };
    let dir = TempDir::short("gpg");
    let env = isolated_env(&dir.root);
    let repo = init_repo(&dir.root, &env);
    let gnupg_dir = dir.root.join("gnupg");
    fs::create_dir_all(&gnupg_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&gnupg_dir).unwrap().permissions();
        perms.set_mode(0o700);
        fs::set_permissions(&gnupg_dir, perms).unwrap();
    }
    let options = GpgOptions::new(gpg.to_string_lossy())
        .with_home_dir("gnupg")
        .with_current_dir(&dir.root);

    let before = list_secret_keys_with(&options).expect("list empty secret keys");
    assert!(before.is_empty());
    let request = GpgKeygenRequest::new("Bosk Gpg Tester", "gpg-tester@example.com")
        .with_comment("Bosk test");
    let generated = match generate_gpg_key_with(&options, &request) {
        Ok(key) => key,
        Err(error) => {
            kill_gpg_agent(&dir.root, &gpg);
            panic!("gpg key generation failed: {error}");
        }
    };
    assert_eq!(generated.key_id.len(), 16, "key id: {}", generated.key_id);
    assert_eq!(generated.fingerprint.len(), 40);
    assert_eq!(
        generated.uid,
        "Bosk Gpg Tester (Bosk test) <gpg-tester@example.com>"
    );
    assert!(
        generated
            .uids
            .iter()
            .any(|uid| uid.contains("gpg-tester@example.com"))
    );
    assert_eq!(generated.emails, vec!["gpg-tester@example.com"]);
    assert_eq!(generated.expires, None);
    assert!(!generated.expired);

    let listed = list_secret_keys_with(&options).expect("list generated key");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0], generated);
    let raw = Command::new(&gpg)
        .args([
            "--homedir",
            "gnupg",
            "--list-secret-keys",
            "--keyid-format=long",
            "--with-colons",
        ])
        .current_dir(&dir.root)
        .output()
        .expect("raw gpg list");
    assert!(raw.status.success());
    let reparsed = parse_colons(&String::from_utf8_lossy(&raw.stdout));
    assert_eq!(reparsed.len(), 1);
    assert_eq!(reparsed[0].fingerprint, generated.fingerprint);

    let wrapper = write_gpg_wrapper(&dir.root, &gpg);
    let local = config_client(Some(&repo), &env);
    let config = SigningConfig::new(SigningFormat::OpenPgp)
        .with_signing_key(generated.fingerprint.clone())
        .with_gpg_program(wrapper.to_string_lossy())
        .with_defaults(true, true);
    local
        .apply_signing_config(GitConfigScope::Local, &config)
        .expect("apply gpg signing config");

    commit_file(&repo, "a.txt", "hello\n", "gpg signed", &env);
    let raw_commit = git_ok(Some(&repo), &["cat-file", "commit", "HEAD"], &env);
    assert!(
        raw_commit.contains("-----BEGIN PGP SIGNATURE-----"),
        "commit missing PGP signature: {raw_commit}"
    );
    assert_eq!(
        git_ok(Some(&repo), &["log", "-1", "--format=%G?"], &env).trim(),
        "G"
    );
    let info = verify_commit(&repo, "HEAD").expect("verify gpg commit");
    assert_eq!(info.status, SigningStatus::Good);
    assert_eq!(info.key_id.as_deref(), Some(generated.key_id.as_str()));
    assert_eq!(
        info.fingerprint.as_deref(),
        Some(generated.fingerprint.as_str())
    );
    assert!(
        info.signer
            .as_deref()
            .unwrap_or("")
            .contains("gpg-tester@example.com"),
        "signer: {:?}",
        info.signer
    );
    assert!(info.hint.is_none());
    assert!(
        info.output.contains("Good signature from"),
        "output: {}",
        info.output
    );

    git_ok(
        Some(&repo),
        &["tag", "-s", "v1", "-m", "gpg signed tag"],
        &env,
    );
    let tag_info = verify_tag(&repo, "v1").expect("verify gpg tag");
    assert_eq!(tag_info.status, SigningStatus::Good);
    assert_eq!(
        tag_info.fingerprint.as_deref(),
        Some(generated.fingerprint.as_str())
    );
    assert!(
        tag_info
            .signer
            .as_deref()
            .unwrap_or("")
            .contains("Bosk Gpg Tester"),
        "signer: {:?}",
        tag_info.signer
    );
    assert_eq!(tag_info.key_id.as_deref(), Some(generated.key_id.as_str()));
    assert!(tag_info.hint.is_none());

    kill_gpg_agent(&dir.root, &gpg);
}
