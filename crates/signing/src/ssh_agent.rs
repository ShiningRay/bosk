//! SSH agent probing (`ssh-add -l`) and merged `~/.ssh` + agent key listing.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::SigningError;
use crate::process::{command_failed, find_in_path, first_nonempty_line, run_command};
use crate::ssh::{detect_ssh_keygen_program, parse_ssh_public_key, ssh_key_fingerprint};

/// State of the local SSH agent as reported by `ssh-add -l`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshAgentState {
    /// Agent reachable and at least one identity loaded.
    IdentitiesLoaded,
    /// Agent reachable but has no identities (typically `ssh-add -l` exit 1).
    NoIdentities,
    /// No reachable agent (typically `ssh-add -l` exit 2 / connection errors).
    NoAgent,
    /// `ssh-add` missing or failed unexpectedly (only used by tolerant listing).
    Unavailable,
}

impl SshAgentState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IdentitiesLoaded => "identities_loaded",
            Self::NoIdentities => "no_identities",
            Self::NoAgent => "no_agent",
            Self::Unavailable => "unavailable",
        }
    }
}

/// One identity returned by `ssh-add -l`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshAgentKey {
    /// Key size in bits, when present in the output.
    pub bits: Option<u32>,
    /// Fingerprint, e.g. `SHA256:...`.
    pub fingerprint: String,
    /// Comment (often `user@host` or `Name <email>`), without the trailing
    /// `(KEYTYPE)` suffix.
    pub comment: Option<String>,
    /// Normalized OpenSSH key type (e.g. `ssh-ed25519`, `ssh-rsa`) when the
    /// suffix is recognized.
    pub key_type: Option<String>,
}

/// Result of probing the SSH agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshAgentInfo {
    /// `SSH_AUTH_SOCK` value (from options override or environment).
    pub auth_sock: Option<PathBuf>,
    /// Parsed agent state.
    pub state: SshAgentState,
    /// Loaded identities (empty for `NoIdentities` / `NoAgent`).
    pub keys: Vec<SshAgentKey>,
    /// Captured message for no-agent/no-identity/unavailable states.
    pub message: Option<String>,
}

/// Options for probing the SSH agent (program and `SSH_AUTH_SOCK` injectable
/// for tests).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SshAgentOptions {
    /// Override for `ssh-add`; defaults to [`detect_ssh_add_program`] then
    /// `"ssh-add"`.
    pub ssh_add_program: Option<PathBuf>,
    /// Override for `SSH_AUTH_SOCK` detection.
    pub auth_sock: Option<PathBuf>,
}

impl SshAgentOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_ssh_add_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.ssh_add_program = Some(program.into());
        self
    }

    pub fn with_auth_sock(mut self, path: impl Into<PathBuf>) -> Self {
        self.auth_sock = Some(path.into());
        self
    }

    fn resolved_program(&self) -> PathBuf {
        self.ssh_add_program
            .clone()
            .or_else(detect_ssh_add_program)
            .unwrap_or_else(|| PathBuf::from("ssh-add"))
    }
}

/// One SSH key entry merging `~/.ssh/*.pub` files with agent identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshKeyEntry {
    /// Path of the `.pub` file; `None` for agent-only identities.
    pub path: Option<PathBuf>,
    /// OpenSSH key type (`ssh-ed25519`, `ssh-rsa`, ...).
    pub key_type: String,
    /// Base64 public key blob; `None` for agent-only identities.
    pub key_data: Option<String>,
    /// Comment from the `.pub` file or `ssh-add -l`.
    pub comment: Option<String>,
    /// Fingerprint from `ssh-keygen -lf` or `ssh-add -l`.
    pub fingerprint: Option<String>,
    /// True when a matching identity is loaded in the SSH agent.
    pub in_agent: bool,
}

/// Result of merging `~/.ssh/*.pub` keys with SSH agent identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshKeyListing {
    /// Disk keys (sorted by path) followed by agent-only keys.
    pub keys: Vec<SshKeyEntry>,
    /// Agent probe details, including `SSH_AUTH_SOCK`.
    pub agent: SshAgentInfo,
    /// Non-fatal problems (malformed `.pub`, failed fingerprints, missing
    /// `ssh-add`, ...).
    pub warnings: Vec<String>,
}

/// Options for [`list_ssh_keys_with`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SshKeyListOptions {
    /// Override for `ssh-keygen`; defaults to [`detect_ssh_keygen_program`].
    pub ssh_keygen_program: Option<PathBuf>,
    /// Agent probe options.
    pub agent: SshAgentOptions,
}

impl SshKeyListOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_ssh_keygen_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.ssh_keygen_program = Some(program.into());
        self
    }

    pub fn with_agent(mut self, agent: SshAgentOptions) -> Self {
        self.agent = agent;
        self
    }

    pub fn with_ssh_add_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.agent.ssh_add_program = Some(program.into());
        self
    }
}

/// Detect `ssh-add` on `PATH`, or Windows' bundled OpenSSH / Git copies.
pub fn detect_ssh_add_program() -> Option<PathBuf> {
    if let Some(found) = find_in_path("ssh-add") {
        return Some(found);
    }
    #[cfg(windows)]
    {
        if let Some(program_files) = std::env::var_os("ProgramFiles") {
            let git_copy = PathBuf::from(program_files)
                .join("Git")
                .join("usr")
                .join("bin")
                .join("ssh-add.exe");
            if git_copy.is_file() {
                return Some(git_copy);
            }
        }
        let fallback = PathBuf::from(r"C:\Windows\System32\OpenSSH\ssh-add.exe");
        if fallback.is_file() {
            return Some(fallback);
        }
    }
    #[cfg(not(windows))]
    {
        for candidate in [
            "/usr/bin/ssh-add",
            "/bin/ssh-add",
            "/usr/local/bin/ssh-add",
            "/opt/homebrew/bin/ssh-add",
        ] {
            let path = PathBuf::from(candidate);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

/// Read `SSH_AUTH_SOCK` from the current environment.
pub fn ssh_auth_sock() -> Option<PathBuf> {
    ssh_auth_sock_from(std::env::var_os("SSH_AUTH_SOCK").as_deref())
}

/// Pure helper: treat empty `SSH_AUTH_SOCK` values as absent.
pub fn ssh_auth_sock_from(value: Option<&OsStr>) -> Option<PathBuf> {
    value.filter(|raw| !raw.is_empty()).map(PathBuf::from)
}

/// Parse `ssh-add -l` output into agent keys.
///
/// Expected lines look like `<bits> <fingerprint> [comment...] [(KEYTYPE)]`.
/// Unrecognized or blank lines are ignored.
pub fn parse_ssh_add_list(output: &str) -> Vec<SshAgentKey> {
    let mut keys = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 2 {
            continue;
        }
        let fingerprint = tokens[1];
        let looks_like_fingerprint = fingerprint.starts_with("SHA256:")
            || fingerprint.starts_with("MD5:")
            || fingerprint.starts_with("SHA1:")
            || fingerprint.starts_with("SHA384:")
            || fingerprint.starts_with("SHA512:");
        if !looks_like_fingerprint {
            continue;
        }
        let bits = tokens[0].parse::<u32>().ok();
        let mut rest = &tokens[2..];
        let mut key_type = None;
        if let Some(last) = rest.last()
            && last.starts_with('(')
            && last.ends_with(')')
        {
            let inner = &last[1..last.len() - 1];
            if let Some(normalized) = normalize_agent_key_type(inner, bits) {
                key_type = Some(normalized);
                rest = &rest[..rest.len() - 1];
            }
        }
        let comment_text = rest.join(" ");
        let comment = if comment_text.is_empty() {
            None
        } else {
            Some(comment_text)
        };
        keys.push(SshAgentKey {
            bits,
            fingerprint: fingerprint.to_owned(),
            comment,
            key_type,
        });
    }
    keys
}

/// Map `ssh-add -l` parenthesized type names to OpenSSH key type names.
pub fn normalize_agent_key_type(raw: &str, bits: Option<u32>) -> Option<String> {
    let upper = raw.trim().to_ascii_uppercase();
    let mapped = match upper.as_str() {
        "RSA" => "ssh-rsa".to_owned(),
        "RSA-CERT" => "ssh-rsa-cert-v01@openssh.com".to_owned(),
        "ED25519" => "ssh-ed25519".to_owned(),
        "ED25519-CERT" => "ssh-ed25519-cert-v01@openssh.com".to_owned(),
        "ED25519-SK" => "sk-ssh-ed25519@openssh.com".to_owned(),
        "ED25519-SK-CERT" => "sk-ssh-ed25519-cert-v01@openssh.com".to_owned(),
        "ECDSA" => match bits {
            Some(384) => "ecdsa-sha2-nistp384".to_owned(),
            Some(521) => "ecdsa-sha2-nistp521".to_owned(),
            _ => "ecdsa-sha2-nistp256".to_owned(),
        },
        "ECDSA-CERT" => match bits {
            Some(384) => "ecdsa-sha2-nistp384-cert-v01@openssh.com".to_owned(),
            Some(521) => "ecdsa-sha2-nistp521-cert-v01@openssh.com".to_owned(),
            _ => "ecdsa-sha2-nistp256-cert-v01@openssh.com".to_owned(),
        },
        "ECDSA-SK" => "sk-ecdsa-sha2-nistp256@openssh.com".to_owned(),
        "DSA" => "ssh-dss".to_owned(),
        "DSA-CERT" => "ssh-dss-cert-v01@openssh.com".to_owned(),
        _ => return None,
    };
    Some(mapped)
}

/// Probe the SSH agent using default options.
pub fn list_ssh_agent_keys() -> Result<SshAgentInfo, SigningError> {
    list_ssh_agent_keys_with(&SshAgentOptions::new())
}

/// Probe `ssh-add -l` with injectable program / `SSH_AUTH_SOCK`.
///
/// Exit status 1 (`The agent has no identities.`) yields
/// [`SshAgentState::NoIdentities`] and exit status 2 / connection errors yield
/// [`SshAgentState::NoAgent`]; both are `Ok` with empty keys. A missing
/// `ssh-add` binary returns [`SigningError::ToolNotFound`].
pub fn list_ssh_agent_keys_with(options: &SshAgentOptions) -> Result<SshAgentInfo, SigningError> {
    let program = options.resolved_program();
    let program_str = program.to_string_lossy().into_owned();
    let args = vec!["-l".to_owned()];
    let auth_sock = options.auth_sock.clone().or_else(ssh_auth_sock);
    let output = run_command(
        &program_str,
        &args,
        "ssh-add list agent keys",
        None,
        &[("LC_ALL".to_owned(), "C".to_owned())],
        None,
    )?;
    let message = first_nonempty_line(&output.stderr)
        .or_else(|| first_nonempty_line(&output.stdout))
        .map(str::to_owned);
    if output.success {
        let mut keys = parse_ssh_add_list(&output.stdout);
        if keys.is_empty() {
            keys = parse_ssh_add_list(&output.stderr);
        }
        let state = if keys.is_empty() {
            SshAgentState::NoIdentities
        } else {
            SshAgentState::IdentitiesLoaded
        };
        return Ok(SshAgentInfo {
            auth_sock,
            state,
            keys,
            message,
        });
    }
    let combined = format!("{}\n{}", output.stdout, output.stderr).to_ascii_lowercase();
    if combined.contains("no identities") {
        return Ok(SshAgentInfo {
            auth_sock,
            state: SshAgentState::NoIdentities,
            keys: Vec::new(),
            message,
        });
    }
    let no_agent = combined.contains("could not open a connection")
        || combined.contains("error connecting to agent")
        || combined.contains("unable to open")
        || combined.contains("failed to connect")
        || combined.contains("connection refused")
        || (combined.contains("agent")
            && (combined.contains("no such file")
                || combined.contains("not found")
                || combined.contains("not running")));
    if no_agent || output.exit_code == Some(1) {
        return Ok(SshAgentInfo {
            auth_sock,
            state: SshAgentState::NoAgent,
            keys: Vec::new(),
            message,
        });
    }
    Err(command_failed(
        "ssh-add list agent keys",
        &program_str,
        &args,
        &output,
    ))
}

/// List SSH keys from `ssh_dir` (usually `~/.ssh`) merged with agent keys.
pub fn list_ssh_keys(ssh_dir: &Path) -> Result<SshKeyListing, SigningError> {
    list_ssh_keys_with(ssh_dir, &SshKeyListOptions::new())
}

/// List SSH keys with injectable `ssh-add` / `ssh-keygen` programs.
///
/// Missing `ssh_dir`, malformed `.pub` files, fingerprint failures and an
/// unreachable or missing SSH agent never fail the whole listing; they are
/// recorded in [`SshKeyListing::warnings`] (or in the agent state).
pub fn list_ssh_keys_with(
    ssh_dir: &Path,
    options: &SshKeyListOptions,
) -> Result<SshKeyListing, SigningError> {
    let mut warnings = Vec::new();
    let agent = match list_ssh_agent_keys_with(&options.agent) {
        Ok(info) => info,
        Err(error) => {
            warnings.push(format!("SSH agent unavailable: {error}"));
            SshAgentInfo {
                auth_sock: options.agent.auth_sock.clone().or_else(ssh_auth_sock),
                state: SshAgentState::Unavailable,
                keys: Vec::new(),
                message: Some(error.to_string()),
            }
        }
    };

    let keygen_program = options
        .ssh_keygen_program
        .clone()
        .or_else(detect_ssh_keygen_program);
    let mut entries: Vec<SshKeyEntry> = Vec::new();
    let mut warned_missing_keygen = false;

    if ssh_dir.exists() {
        match fs::read_dir(ssh_dir) {
            Ok(read_dir) => {
                let mut paths: Vec<PathBuf> = read_dir
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.extension().and_then(|ext| ext.to_str()) == Some("pub")
                            && path.is_file()
                    })
                    .collect();
                paths.sort();
                for path in paths {
                    let bytes = match fs::read(&path) {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            warnings.push(format!("cannot read {}: {error}", path.display()));
                            continue;
                        }
                    };
                    let text = String::from_utf8_lossy(&bytes);
                    let key = match parse_ssh_public_key(&path, &text) {
                        Ok(key) => key,
                        Err(error) => {
                            warnings.push(format!("skip {}: {error}", path.display()));
                            continue;
                        }
                    };
                    let fingerprint = match &keygen_program {
                        Some(program) => {
                            let program_str = program.to_string_lossy().into_owned();
                            match ssh_key_fingerprint(&path, &program_str) {
                                Ok(fingerprint) => Some(fingerprint),
                                Err(error) => {
                                    warnings.push(format!(
                                        "fingerprint failed for {}: {error}",
                                        path.display()
                                    ));
                                    None
                                }
                            }
                        }
                        None => {
                            if !warned_missing_keygen {
                                warnings.push(
                                    "ssh-keygen not found; SSH key fingerprints unavailable"
                                        .to_owned(),
                                );
                                warned_missing_keygen = true;
                            }
                            None
                        }
                    };
                    entries.push(SshKeyEntry {
                        path: Some(path),
                        key_type: key.key_type,
                        key_data: Some(key.key_data),
                        comment: key.comment,
                        fingerprint,
                        in_agent: false,
                    });
                }
            }
            Err(error) => {
                warnings.push(format!("cannot list {}: {error}", ssh_dir.display()));
            }
        }
    }

    for entry in &mut entries {
        entry.in_agent = agent
            .keys
            .iter()
            .any(|agent_key| agent_key_matches_entry(agent_key, entry));
    }

    for agent_key in &agent.keys {
        let matched_disk = entries
            .iter()
            .any(|entry| agent_key_matches_entry(agent_key, entry));
        if !matched_disk {
            entries.push(SshKeyEntry {
                path: None,
                key_type: agent_key.key_type.clone().unwrap_or_default(),
                key_data: None,
                comment: agent_key.comment.clone(),
                fingerprint: Some(agent_key.fingerprint.clone()),
                in_agent: true,
            });
        }
    }

    Ok(SshKeyListing {
        keys: entries,
        agent,
        warnings,
    })
}

fn agent_key_matches_entry(agent_key: &SshAgentKey, entry: &SshKeyEntry) -> bool {
    match &entry.fingerprint {
        Some(fingerprint) => fingerprint == &agent_key.fingerprint,
        None => {
            entry.comment.is_some()
                && entry.comment == agent_key.comment
                && !entry.key_type.is_empty()
                && agent_key.key_type.as_deref() == Some(entry.key_type.as_str())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_add_list_lines_with_comments_and_types() {
        let output = "\u{feff}256 SHA256:alphaFingerprint alice@example.com (ED25519)\n\
                      2048 SHA256:rsaFingerprint Work Laptop Key (RSA)\n\
                      256 SHA256:noComment (ECDSA)\n\
                      384 SHA256:ecdsa384 comment (ECDSA)\n\
                      The agent has no identities.\n\
                      \n";
        let keys = parse_ssh_add_list(output);
        assert_eq!(keys.len(), 4);
        assert_eq!(keys[0].bits, Some(256));
        assert_eq!(keys[0].fingerprint, "SHA256:alphaFingerprint");
        assert_eq!(keys[0].comment.as_deref(), Some("alice@example.com"));
        assert_eq!(keys[0].key_type.as_deref(), Some("ssh-ed25519"));
        assert_eq!(keys[1].bits, Some(2048));
        assert_eq!(keys[1].comment.as_deref(), Some("Work Laptop Key"));
        assert_eq!(keys[1].key_type.as_deref(), Some("ssh-rsa"));
        assert_eq!(keys[2].comment, None);
        assert_eq!(keys[2].key_type.as_deref(), Some("ecdsa-sha2-nistp256"));
        assert_eq!(keys[3].key_type.as_deref(), Some("ecdsa-sha2-nistp384"));
    }

    #[test]
    fn normalizes_agent_key_types_and_preserves_parentheses_in_comments() {
        assert_eq!(
            normalize_agent_key_type("ED25519-SK", Some(256)).as_deref(),
            Some("sk-ssh-ed25519@openssh.com")
        );
        assert_eq!(
            normalize_agent_key_type("ED25519-CERT", Some(256)).as_deref(),
            Some("ssh-ed25519-cert-v01@openssh.com")
        );
        assert_eq!(normalize_agent_key_type("UNKNOWN", None), None);
        let keys = parse_ssh_add_list("256 SHA256:fp Alice (work) (ED25519)\n");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].comment.as_deref(), Some("Alice (work)"));
        assert_eq!(keys[0].key_type.as_deref(), Some("ssh-ed25519"));
    }

    #[test]
    fn ssh_auth_sock_from_treats_empty_as_absent() {
        assert_eq!(
            ssh_auth_sock_from(Some(OsStr::new("/tmp/agent.sock"))),
            Some(PathBuf::from("/tmp/agent.sock"))
        );
        assert_eq!(ssh_auth_sock_from(Some(OsStr::new(""))), None);
        assert_eq!(ssh_auth_sock_from(None), None);
    }

    #[test]
    fn options_defaults_hold_injected_values() {
        let options = SshKeyListOptions::new()
            .with_ssh_keygen_program("/fake/ssh-keygen")
            .with_ssh_add_program("/fake/ssh-add")
            .with_agent(
                SshAgentOptions::new()
                    .with_auth_sock("/tmp/sock")
                    .with_ssh_add_program("/fake/ssh-add"),
            );
        assert_eq!(
            options.ssh_keygen_program.as_deref(),
            Some(Path::new("/fake/ssh-keygen"))
        );
        assert_eq!(
            options.agent.ssh_add_program.as_deref(),
            Some(Path::new("/fake/ssh-add"))
        );
        assert_eq!(
            options.agent.auth_sock.as_deref(),
            Some(Path::new("/tmp/sock"))
        );
    }
}
