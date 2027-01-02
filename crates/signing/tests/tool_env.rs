//! Real ssh-keygen / ssh-add-agent probing plus fake shims for no-agent,
//! no-identities, failure and GPG version paths.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use signing::{
    SigningError, SshAgentOptions, SshAgentState, SshKeyListOptions, detect_gpg_program,
    detect_ssh_keygen_program, gpg_available, gpg_version, gpg_version_with, list_ssh_agent_keys,
    list_ssh_agent_keys_with, list_ssh_keys, list_ssh_keys_with, ssh_auth_sock,
    ssh_key_fingerprint,
};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

// Serialize tests that write and spawn shim scripts: a concurrent fork in this
// process can inherit a writable script fd and make the immediate exec fail
// with ETXTBSY on Linux.
static SCRIPT_SPAWN_LOCK: Mutex<()> = Mutex::new(());

struct TempDir {
    root: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "bosk-signing-toolenv-{tag}-{}-{id}",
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

fn write_shim(dir: &Path, name: &str, unix_body: &str, windows_body: &str) -> PathBuf {
    let (path, temp_path, body) = if cfg!(windows) {
        (
            dir.join(format!("{name}.cmd")),
            dir.join(format!("{name}.cmd.tmp")),
            windows_body.replace('\n', "\r\n"),
        )
    } else {
        (
            dir.join(format!("{name}.sh")),
            dir.join(format!("{name}.sh.tmp")),
            unix_body.to_owned(),
        )
    };
    // Write to a private temp file, then rename: an executable that is spawned
    // concurrently by another test thread must never be open for writing
    // (Linux ETXTBSY).
    fs::write(&temp_path, body).expect("write shim");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o755)).expect("chmod shim");
    }
    fs::rename(&temp_path, &path).expect("rename shim");
    path
}

fn generate_key(ssh_keygen: &Path, ssh_dir: &Path, name: &str, comment: &str) -> PathBuf {
    let key_path = ssh_dir.join(name);
    let output = Command::new(ssh_keygen)
        .args(["-q", "-t", "ed25519", "-N", "", "-C", comment, "-f"])
        .arg(&key_path)
        .output()
        .expect("spawn ssh-keygen");
    assert!(
        output.status.success(),
        "ssh-keygen failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    key_path.with_file_name(format!("{name}.pub"))
}

fn loaded_agent_shim(dir: &Path, lines: &[String]) -> PathBuf {
    let unix_body = format!(
        "#!/bin/sh\ncat <<'EOF'\n{}\nEOF\nexit 0\n",
        lines.join("\n")
    );
    let mut windows_body = String::from("@echo off\n");
    for line in lines {
        windows_body.push_str("echo ");
        windows_body.push_str(line);
        windows_body.push('\n');
    }
    windows_body.push_str("exit /b 0\n");
    write_shim(dir, "fake-ssh-add-loaded", &unix_body, &windows_body)
}

fn no_agent_shim(dir: &Path) -> PathBuf {
    write_shim(
        dir,
        "fake-ssh-add-no-agent",
        "#!/bin/sh\necho \"Could not open a connection to your authentication agent.\" 1>&2\nexit 2\n",
        "@echo off\necho Could not open a connection to your authentication agent. 1>&2\nexit /b 2\n",
    )
}

fn no_identities_shim(dir: &Path) -> PathBuf {
    write_shim(
        dir,
        "fake-ssh-add-no-identities",
        "#!/bin/sh\necho \"The agent has no identities.\" 1>&2\nexit 1\n",
        "@echo off\necho The agent has no identities. 1>&2\nexit /b 1\n",
    )
}

fn broken_agent_shim(dir: &Path) -> PathBuf {
    write_shim(
        dir,
        "fake-ssh-add-broken",
        "#!/bin/sh\necho \"unexpected agent failure\" 1>&2\nexit 42\n",
        "@echo off\necho unexpected agent failure 1>&2\nexit /b 42\n",
    )
}

#[test]
fn merges_real_pub_keys_with_loaded_agent_keys() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let temp = TempDir::new("merge");
    let ssh_dir = temp.root.join(".ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    let Some(ssh_keygen) = detect_ssh_keygen_program() else {
        eprintln!("skip: ssh-keygen not found on this host");
        return;
    };
    let alpha_pub = generate_key(&ssh_keygen, &ssh_dir, "id_alpha", "alpha@example.com");
    let beta_pub = generate_key(&ssh_keygen, &ssh_dir, "id_beta", "beta@example.com");
    let keygen_str = ssh_keygen.to_string_lossy().into_owned();
    let alpha_fp = ssh_key_fingerprint(&alpha_pub, &keygen_str).expect("alpha fingerprint");
    let beta_fp = ssh_key_fingerprint(&beta_pub, &keygen_str).expect("beta fingerprint");
    assert_ne!(alpha_fp, beta_fp);
    assert!(alpha_fp.starts_with("SHA256:"));

    let agent_only_fp = "SHA256:agentOnlyFingerprintNotOnDiskAAAAAAAAAAAAAAAA".to_owned();
    let shim = loaded_agent_shim(
        &temp.root,
        &[
            format!("256 {alpha_fp} alpha@example.com (ED25519)"),
            format!("2048 {agent_only_fp} agentonly@example.com (RSA)"),
        ],
    );
    let sock = temp.root.join("agent.sock");
    let agent_options = SshAgentOptions::new()
        .with_ssh_add_program(&shim)
        .with_auth_sock(&sock);

    let agent = list_ssh_agent_keys_with(&agent_options).expect("probe loaded agent");
    assert_eq!(agent.state, SshAgentState::IdentitiesLoaded);
    assert_eq!(agent.auth_sock.as_deref(), Some(sock.as_path()));
    assert_eq!(agent.keys.len(), 2);
    assert_eq!(agent.keys[0].bits, Some(256));
    assert_eq!(agent.keys[0].fingerprint, alpha_fp);
    assert_eq!(agent.keys[0].comment.as_deref(), Some("alpha@example.com"));
    assert_eq!(agent.keys[0].key_type.as_deref(), Some("ssh-ed25519"));
    assert_eq!(agent.keys[1].bits, Some(2048));
    assert_eq!(agent.keys[1].fingerprint, agent_only_fp);
    assert_eq!(agent.keys[1].key_type.as_deref(), Some("ssh-rsa"));

    let options = SshKeyListOptions::new()
        .with_ssh_keygen_program(&ssh_keygen)
        .with_agent(agent_options);
    let listing = list_ssh_keys_with(&ssh_dir, &options).expect("merge keys");
    assert!(
        listing.warnings.is_empty(),
        "warnings: {:?}",
        listing.warnings
    );
    assert_eq!(listing.agent.state, SshAgentState::IdentitiesLoaded);

    let disk: Vec<_> = listing
        .keys
        .iter()
        .filter(|entry| entry.path.is_some())
        .collect();
    assert_eq!(disk.len(), 2);
    assert_eq!(disk[0].path.as_deref(), Some(alpha_pub.as_path()));
    assert_eq!(disk[0].key_type, "ssh-ed25519");
    assert_eq!(disk[0].comment.as_deref(), Some("alpha@example.com"));
    assert_eq!(disk[0].fingerprint.as_deref(), Some(alpha_fp.as_str()));
    assert!(
        disk[0]
            .key_data
            .as_deref()
            .is_some_and(|data| data.starts_with("AAAA"))
    );
    assert!(disk[0].in_agent);
    assert_eq!(disk[1].path.as_deref(), Some(beta_pub.as_path()));
    assert_eq!(disk[1].fingerprint.as_deref(), Some(beta_fp.as_str()));
    assert!(!disk[1].in_agent);

    let agent_only: Vec<_> = listing
        .keys
        .iter()
        .filter(|entry| entry.path.is_none())
        .collect();
    assert_eq!(agent_only.len(), 1);
    assert_eq!(agent_only[0].key_type, "ssh-rsa");
    assert_eq!(agent_only[0].key_data, None);
    assert_eq!(
        agent_only[0].comment.as_deref(),
        Some("agentonly@example.com")
    );
    assert_eq!(
        agent_only[0].fingerprint.as_deref(),
        Some(agent_only_fp.as_str())
    );
    assert!(agent_only[0].in_agent);
}

#[test]
fn no_agent_and_no_identities_are_tolerated_with_accurate_in_agent_flags() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let temp = TempDir::new("noagent");
    let ssh_dir = temp.root.join(".ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    let Some(ssh_keygen) = detect_ssh_keygen_program() else {
        eprintln!("skip: ssh-keygen not found on this host");
        return;
    };
    generate_key(&ssh_keygen, &ssh_dir, "id_alpha", "alpha@example.com");
    generate_key(&ssh_keygen, &ssh_dir, "id_beta", "beta@example.com");

    let no_agent = no_agent_shim(&temp.root);
    let sock = temp.root.join("no-agent.sock");
    let options = SshKeyListOptions::new()
        .with_ssh_keygen_program(&ssh_keygen)
        .with_agent(
            SshAgentOptions::new()
                .with_ssh_add_program(&no_agent)
                .with_auth_sock(&sock),
        );
    let agent = list_ssh_agent_keys_with(&options.agent).expect("no agent is Ok");
    assert_eq!(agent.state, SshAgentState::NoAgent);
    assert!(agent.keys.is_empty());
    assert!(
        agent
            .message
            .as_deref()
            .unwrap_or("")
            .contains("Could not open")
    );

    let listing = list_ssh_keys_with(&ssh_dir, &options).expect("listing with no agent");
    assert_eq!(listing.agent.state, SshAgentState::NoAgent);
    assert_eq!(listing.agent.auth_sock.as_deref(), Some(sock.as_path()));
    assert!(
        listing.warnings.is_empty(),
        "warnings: {:?}",
        listing.warnings
    );
    assert_eq!(listing.keys.len(), 2);
    assert!(listing.keys.iter().all(|entry| entry.path.is_some()));
    assert!(listing.keys.iter().all(|entry| !entry.in_agent));
    assert!(listing.keys.iter().all(|entry| entry.fingerprint.is_some()));

    let no_identities = no_identities_shim(&temp.root);
    let info =
        list_ssh_agent_keys_with(&SshAgentOptions::new().with_ssh_add_program(&no_identities))
            .expect("no identities is Ok");
    assert_eq!(info.state, SshAgentState::NoIdentities);
    assert!(info.keys.is_empty());
    assert!(
        info.message
            .as_deref()
            .unwrap_or("")
            .contains("no identities")
    );
}

#[test]
fn missing_ssh_dir_malformed_pub_and_broken_agent_are_tolerated() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let temp = TempDir::new("tolerant");
    let Some(ssh_keygen) = detect_ssh_keygen_program() else {
        eprintln!("skip: ssh-keygen not found on this host");
        return;
    };
    let missing_dir = temp.root.join("no-such-ssh-dir");
    let no_agent = no_agent_shim(&temp.root);
    let options = SshKeyListOptions::new()
        .with_ssh_keygen_program(&ssh_keygen)
        .with_agent(SshAgentOptions::new().with_ssh_add_program(&no_agent));
    let empty = list_ssh_keys_with(&missing_dir, &options).expect("missing dir");
    assert!(empty.keys.is_empty());
    assert!(
        empty.warnings.is_empty(),
        "unexpected warnings for missing ssh dir: {:?}",
        empty.warnings
    );
    assert_eq!(empty.agent.state, SshAgentState::NoAgent);

    let ssh_dir = temp.root.join(".ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    generate_key(&ssh_keygen, &ssh_dir, "id_alpha", "alpha@example.com");
    fs::write(ssh_dir.join("broken.pub"), "only-one-token\n").unwrap();
    fs::write(ssh_dir.join("notes.txt"), "ignored\n").unwrap();

    let broken = broken_agent_shim(&temp.root);
    let broken_options = SshKeyListOptions::new()
        .with_ssh_keygen_program(&ssh_keygen)
        .with_agent(SshAgentOptions::new().with_ssh_add_program(&broken));
    let probe = list_ssh_agent_keys_with(&broken_options.agent);
    assert!(
        matches!(probe, Err(SigningError::CommandFailed { .. })),
        "unexpected probe result: {probe:?}"
    );
    let listing = list_ssh_keys_with(&ssh_dir, &broken_options).expect("tolerant listing");
    assert_eq!(listing.agent.state, SshAgentState::Unavailable);
    assert_eq!(listing.keys.len(), 1);
    assert_eq!(
        listing.keys[0].path.as_deref(),
        Some(ssh_dir.join("id_alpha.pub").as_path())
    );
    assert!(!listing.keys[0].in_agent);
    assert!(
        listing
            .warnings
            .iter()
            .any(|warning| warning.contains("SSH agent unavailable")),
        "warnings: {:?}",
        listing.warnings
    );
    assert!(
        listing
            .warnings
            .iter()
            .any(|warning| warning.contains("broken.pub")),
        "warnings: {:?}",
        listing.warnings
    );
}

#[test]
fn real_default_agent_probe_and_key_listing_are_sane() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let temp = TempDir::new("realagent");
    let ssh_dir = temp.root.join(".ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    let Some(ssh_keygen) = detect_ssh_keygen_program() else {
        eprintln!("skip: ssh-keygen not found on this host");
        return;
    };
    generate_key(&ssh_keygen, &ssh_dir, "id_alpha", "alpha@example.com");

    match list_ssh_agent_keys() {
        Ok(info) => {
            assert_eq!(info.auth_sock, ssh_auth_sock());
            match info.state {
                SshAgentState::IdentitiesLoaded => {
                    assert!(!info.keys.is_empty());
                    assert!(info.keys.iter().all(|key| key.fingerprint.contains(':')));
                }
                SshAgentState::NoIdentities | SshAgentState::NoAgent => {
                    assert!(info.keys.is_empty());
                }
                SshAgentState::Unavailable => {
                    panic!("default probe should not report Unavailable");
                }
            }
        }
        Err(SigningError::ToolNotFound { .. }) => {
            eprintln!("skip: ssh-add not found on this host");
        }
        Err(other) => panic!("unexpected real agent probe error: {other}"),
    }

    let listing = list_ssh_keys(&ssh_dir).expect("real default listing");
    assert!(
        listing
            .keys
            .iter()
            .any(|entry| entry.path.as_deref() == Some(ssh_dir.join("id_alpha.pub").as_path()))
    );
    for entry in &listing.keys {
        let matches_agent = entry.fingerprint.as_ref().is_some_and(|fingerprint| {
            listing
                .agent
                .keys
                .iter()
                .any(|agent_key| &agent_key.fingerprint == fingerprint)
        });
        assert_eq!(entry.in_agent, matches_agent);
    }
}

#[test]
fn gpg_version_parses_fake_shim_reports_missing_and_probes_real_gpg() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let temp = TempDir::new("gpgver");
    let shim = write_shim(
        &temp.root,
        "fake-gpg",
        "#!/bin/sh\necho \"gpg (GnuPG) 9.9.9\"\necho \"libgcrypt 1.2.3\"\nexit 0\n",
        "@echo off\necho gpg (GnuPG) 9.9.9\necho libgcrypt 1.2.3\nexit /b 0\n",
    );
    let parsed = gpg_version_with(&shim.to_string_lossy()).expect("fake gpg version");
    assert_eq!(parsed.version, "9.9.9");
    assert!(parsed.raw.contains("GnuPG"));

    let missing = temp.root.join("missing-gpg");
    let error = gpg_version_with(&missing.to_string_lossy()).expect_err("missing gpg");
    assert!(
        matches!(error, SigningError::ToolNotFound { .. }),
        "unexpected error: {error:?}"
    );

    if detect_gpg_program().is_some() {
        let real = gpg_version().expect("real gpg version");
        assert!(!real.version.is_empty());
        assert!(real.raw.contains("GnuPG"));
        assert!(gpg_available());
    } else {
        assert!(!gpg_available());
        eprintln!("skip: gpg not found on this host");
    }
}
