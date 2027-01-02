//! SSH public key discovery and `allowed_signers` maintenance.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::SigningError;
use crate::process::{command_failed, find_in_path, first_nonempty_line, run_command};

const NAMESPACE_OPTION: &str = "namespaces=\"git\"";

/// A parsed SSH public key (`*.pub`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshPublicKey {
    /// Path of the `.pub` file.
    pub path: PathBuf,
    /// Key type, e.g. `ssh-ed25519`.
    pub key_type: String,
    /// Base64 key blob.
    pub key_data: String,
    /// Optional comment (often `Name <email>`).
    pub comment: Option<String>,
    /// Optional fingerprint from `ssh-keygen -lf`.
    pub fingerprint: Option<String>,
}

impl SshPublicKey {
    /// `<key-type> <base64>` portion used in `allowed_signers`.
    pub fn allowed_signers_pubkey(&self) -> String {
        format!("{} {}", self.key_type, self.key_data)
    }

    /// Original one-line public key (with comment if present).
    pub fn raw_line(&self) -> String {
        match &self.comment {
            Some(comment) if !comment.is_empty() => {
                format!("{} {} {}", self.key_type, self.key_data, comment)
            }
            _ => format!("{} {}", self.key_type, self.key_data),
        }
    }
}

/// Result of an idempotent `allowed_signers` update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedSignersUpdate {
    /// File path written.
    pub path: PathBuf,
    /// Desired signer line (without trailing newline).
    pub line: String,
    /// True when the file content changed.
    pub changed: bool,
    /// Number of non-empty, non-comment signer lines after the update.
    pub entry_count: usize,
}

/// Detect an `ssh-keygen` executable on `PATH`, or Git for Windows' bundled
/// copy on Windows.
pub fn detect_ssh_keygen_program() -> Option<PathBuf> {
    if let Some(found) = find_in_path("ssh-keygen") {
        return Some(found);
    }
    #[cfg(windows)]
    {
        if let Some(program_files) = std::env::var_os("ProgramFiles") {
            let git_copy = PathBuf::from(program_files)
                .join("Git")
                .join("usr")
                .join("bin")
                .join("ssh-keygen.exe");
            if git_copy.is_file() {
                return Some(git_copy);
            }
        }
        let fallback = PathBuf::from(r"C:\Windows\System32\OpenSSH\ssh-keygen.exe");
        if fallback.is_file() {
            return Some(fallback);
        }
    }
    None
}

/// Parse a `.pub` file's text into an [`SshPublicKey`].
pub fn parse_ssh_public_key(path: &Path, text: &str) -> Result<SshPublicKey, SigningError> {
    let line = text
        .lines()
        .map(|line| line.trim_start_matches('\u{feff}').trim())
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .ok_or_else(|| SigningError::Parse {
            context: "ssh public key",
            message: format!("{} contains no public key line", path.display()),
        })?;
    let mut parts = line.split_whitespace();
    let key_type = parts.next().unwrap_or("").to_owned();
    let key_data = parts.next().unwrap_or("").to_owned();
    if key_type.is_empty() || key_data.is_empty() {
        return Err(SigningError::Parse {
            context: "ssh public key",
            message: format!(
                "{} is not a valid public key line (expected `<type> <base64> [comment]`): {line:?}",
                path.display()
            ),
        });
    }
    if key_type.contains('\0') || key_data.contains('\0') {
        return Err(SigningError::Parse {
            context: "ssh public key",
            message: format!("{} contains NUL characters", path.display()),
        });
    }
    let comment_parts: Vec<&str> = parts.collect();
    let comment = if comment_parts.is_empty() {
        None
    } else {
        Some(comment_parts.join(" "))
    };
    Ok(SshPublicKey {
        path: path.to_path_buf(),
        key_type,
        key_data,
        comment,
        fingerprint: None,
    })
}

/// List `*.pub` files in `ssh_dir` (usually `~/.ssh`), sorted by file name.
///
/// A missing directory yields an empty list. Fingerprints are not queried
/// here; use [`list_ssh_public_keys_with_fingerprints`] or
/// [`ssh_key_fingerprint`].
pub fn list_ssh_public_keys(ssh_dir: &Path) -> Result<Vec<SshPublicKey>, SigningError> {
    if !ssh_dir.exists() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(ssh_dir).map_err(|error| SigningError::Io {
        context: "list ssh public keys",
        path: Some(ssh_dir.to_path_buf()),
        message: error.to_string(),
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| SigningError::Io {
            context: "list ssh public keys",
            path: Some(ssh_dir.to_path_buf()),
            message: error.to_string(),
        })?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("pub") && path.is_file() {
            paths.push(path);
        }
    }
    paths.sort();
    let mut keys = Vec::with_capacity(paths.len());
    for path in paths {
        let bytes = fs::read(&path).map_err(|error| SigningError::Io {
            context: "read ssh public key",
            path: Some(path.clone()),
            message: error.to_string(),
        })?;
        let text = String::from_utf8_lossy(&bytes);
        keys.push(parse_ssh_public_key(&path, &text)?);
    }
    Ok(keys)
}

/// Return the fingerprint of an SSH key file via `ssh-keygen -lf <path>`.
pub fn ssh_key_fingerprint(
    key_path: &Path,
    ssh_keygen_program: &str,
) -> Result<String, SigningError> {
    let args = vec!["-lf".to_owned(), key_path.to_string_lossy().into_owned()];
    let output = run_command(
        ssh_keygen_program,
        &args,
        "ssh-keygen fingerprint",
        None,
        &[],
        None,
    )?;
    if !output.success {
        return Err(command_failed(
            "ssh-keygen fingerprint",
            ssh_keygen_program,
            &args,
            &output,
        ));
    }
    let line = first_nonempty_line(&output.stdout).ok_or_else(|| SigningError::Parse {
        context: "ssh-keygen fingerprint",
        message: "ssh-keygen -lf returned empty output".to_owned(),
    })?;
    let mut fields = line.split_whitespace();
    let _bits = fields.next();
    let fingerprint = fields.next().ok_or_else(|| SigningError::Parse {
        context: "ssh-keygen fingerprint",
        message: format!("unexpected ssh-keygen -lf output: {line:?}"),
    })?;
    Ok(fingerprint.to_owned())
}

/// List `*.pub` keys and enrich each with its `ssh-keygen -lf` fingerprint.
pub fn list_ssh_public_keys_with_fingerprints(
    ssh_dir: &Path,
    ssh_keygen_program: &str,
) -> Result<Vec<SshPublicKey>, SigningError> {
    let mut keys = list_ssh_public_keys(ssh_dir)?;
    for key in &mut keys {
        key.fingerprint = Some(ssh_key_fingerprint(&key.path, ssh_keygen_program)?);
    }
    Ok(keys)
}

/// Format one `allowed_signers` line:
/// `<email> namespaces="git" <key-type> <base64>` (without trailing newline).
pub fn allowed_signers_line(email: &str, key: &SshPublicKey) -> Result<String, SigningError> {
    let email = email.trim();
    if email.is_empty() {
        return Err(SigningError::InvalidInput {
            context: "allowed_signers",
            message: "email must not be empty".to_owned(),
        });
    }
    if email
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, ',' | '"'))
    {
        return Err(SigningError::InvalidInput {
            context: "allowed_signers",
            message: format!(
                "email must be a single principal without whitespace, commas or quotes: {email:?}"
            ),
        });
    }
    validate_key_token("key_type", &key.key_type)?;
    validate_key_token("key_data", &key.key_data)?;
    Ok(format!(
        "{email} {NAMESPACE_OPTION} {} {}",
        key.key_type, key.key_data
    ))
}

fn validate_key_token(field: &str, value: &str) -> Result<(), SigningError> {
    if value.is_empty()
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '\0')
    {
        return Err(SigningError::InvalidInput {
            context: "allowed_signers",
            message: format!("SSH public key {field} is not a single non-empty token"),
        });
    }
    Ok(())
}

/// Idempotently add or update an `allowed_signers` entry for `email`.
///
/// - If an exact desired line already exists, the file is left byte-for-byte
///   untouched (`changed = false`).
/// - Otherwise the first entry for `email` is replaced (or the line is
///   appended), and duplicate entries for the same email are removed.
/// - Other lines and comments are preserved.
pub fn upsert_allowed_signer(
    path: &Path,
    email: &str,
    key: &SshPublicKey,
) -> Result<AllowedSignersUpdate, SigningError> {
    let desired = allowed_signers_line(email, key)?;
    let normalized_email = email.trim();
    let existing = match fs::read(path) {
        Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(SigningError::Io {
                context: "read allowed_signers",
                path: Some(path.to_path_buf()),
                message: error.to_string(),
            });
        }
    };
    let existing_text = existing.as_deref().unwrap_or("");
    let lines: Vec<&str> = existing_text.lines().collect();
    let matching_lines = lines
        .iter()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && principal_matches(trimmed, normalized_email)
        })
        .count();
    let exact_present = lines.iter().any(|line| line.trim() == desired);

    if exact_present && matching_lines == 1 {
        let entry_count = count_entries(&lines);
        return Ok(AllowedSignersUpdate {
            path: path.to_path_buf(),
            line: desired,
            changed: false,
            entry_count,
        });
    }

    let mut output: Vec<String> = Vec::with_capacity(lines.len() + 1);
    let mut inserted = false;
    for line in &lines {
        let trimmed = line.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && principal_matches(trimmed, normalized_email)
        {
            if !inserted {
                output.push(desired.clone());
                inserted = true;
            }
            continue;
        }
        output.push((*line).to_owned());
    }
    if !inserted {
        output.push(desired.clone());
    }
    let mut next = output.join("\n");
    if !next.is_empty() {
        next.push('\n');
    }
    let changed = existing.as_deref() != Some(next.as_str());
    if changed {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|error| SigningError::Io {
                context: "create allowed_signers directory",
                path: Some(parent.to_path_buf()),
                message: error.to_string(),
            })?;
        }
        fs::write(path, next.as_bytes()).map_err(|error| SigningError::Io {
            context: "write allowed_signers",
            path: Some(path.to_path_buf()),
            message: error.to_string(),
        })?;
    }
    let entry_count = count_entries(&output.iter().map(String::as_str).collect::<Vec<_>>());
    Ok(AllowedSignersUpdate {
        path: path.to_path_buf(),
        line: desired,
        changed,
        entry_count,
    })
}

fn principal_matches(line: &str, email: &str) -> bool {
    let Some(principal_field) = line.split_whitespace().next() else {
        return false;
    };
    principal_field
        .split(',')
        .any(|principal| principal == email)
}

fn count_entries(lines: &[&str]) -> usize {
    lines
        .iter()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        })
        .count()
}

/// Remove all `allowed_signers` entries for `email`; returns true if changed.
pub fn remove_allowed_signer(path: &Path, email: &str) -> Result<bool, SigningError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(SigningError::Io {
                context: "read allowed_signers",
                path: Some(path.to_path_buf()),
                message: error.to_string(),
            });
        }
    };
    let existing = String::from_utf8_lossy(&bytes).into_owned();
    let email = email.trim();
    let mut kept: Vec<&str> = Vec::new();
    let mut removed = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') && principal_matches(trimmed, email) {
            removed = true;
            continue;
        }
        kept.push(line);
    }
    if !removed {
        return Ok(false);
    }
    let mut next = kept.join("\n");
    if !next.is_empty() {
        next.push('\n');
    }
    fs::write(path, next.as_bytes()).map_err(|error| SigningError::Io {
        context: "write allowed_signers",
        path: Some(path.to_path_buf()),
        message: error.to_string(),
    })?;
    Ok(true)
}

/// Deduplicate a list of e-mails while preserving order (helper for UI lists).
pub fn unique_emails(emails: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for email in emails {
        let key = email.to_ascii_lowercase();
        if seen.insert(key) {
            result.push(email.clone());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "bosk-signing-ssh-test-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn sample_key(path: &Path) -> SshPublicKey {
        parse_ssh_public_key(
            path,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKeyData Bosk Tester <tester@example.com>\n",
        )
        .expect("parse sample key")
    }

    #[test]
    fn parses_public_key_type_data_and_comment() {
        let path = Path::new("/home/user/.ssh/id_ed25519.pub");
        let key = parse_ssh_public_key(
            path,
            "\u{feff}# comment\n\nssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample Alice <alice@example.com>\n",
        )
        .expect("parse");
        assert_eq!(key.key_type, "ssh-ed25519");
        assert_eq!(key.key_data, "AAAAC3NzaC1lZDI1NTE5AAAAIExample");
        assert_eq!(key.comment.as_deref(), Some("Alice <alice@example.com>"));
        assert_eq!(
            key.raw_line(),
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample Alice <alice@example.com>"
        );
        assert_eq!(
            key.allowed_signers_pubkey(),
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample"
        );
    }

    #[test]
    fn rejects_invalid_public_key_text() {
        assert!(parse_ssh_public_key(Path::new("bad.pub"), "").is_err());
        assert!(parse_ssh_public_key(Path::new("bad.pub"), "only-one-token\n").is_err());
        assert!(parse_ssh_public_key(Path::new("bad.pub"), "# only comment\n").is_err());
    }

    #[test]
    fn allowed_signers_line_exact_format_and_validation() {
        let key = sample_key(Path::new("id_ed25519.pub"));
        let line = allowed_signers_line("tester@example.com", &key).expect("line");
        assert_eq!(
            line,
            "tester@example.com namespaces=\"git\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKeyData"
        );
        assert!(allowed_signers_line("", &key).is_err());
        assert!(allowed_signers_line("bad email@example.com", &key).is_err());
        assert!(allowed_signers_line("a@example.com,b@example.com", &key).is_err());
        assert!(allowed_signers_line("line\nbreak@example.com", &key).is_err());
        assert!(allowed_signers_line("a\"b@example.com", &key).is_err());
    }

    #[test]
    fn allowed_signers_upsert_is_idempotent_and_updates_same_email() {
        let dir = temp_dir("allowed");
        let path = dir.join("allowed_signers");
        let key_a = parse_ssh_public_key(
            Path::new("a.pub"),
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyA a@example.com\n",
        )
        .unwrap();
        let key_b = parse_ssh_public_key(
            Path::new("b.pub"),
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyB b@example.com\n",
        )
        .unwrap();

        let first = upsert_allowed_signer(&path, "a@example.com", &key_a).expect("first");
        assert!(first.changed);
        assert_eq!(first.entry_count, 1);
        let content_after_first = fs::read_to_string(&path).expect("read");
        assert_eq!(
            content_after_first,
            "a@example.com namespaces=\"git\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyA\n"
        );

        let second = upsert_allowed_signer(&path, "a@example.com", &key_a).expect("second");
        assert!(!second.changed, "second identical upsert must be a no-op");
        assert_eq!(second.entry_count, 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), content_after_first);

        // Add another email, preserving the first entry.
        let other = upsert_allowed_signer(&path, "b@example.com", &key_b).expect("other");
        assert!(other.changed);
        assert_eq!(other.entry_count, 2);
        let content_with_both = fs::read_to_string(&path).unwrap();
        assert!(content_with_both.contains("a@example.com namespaces=\"git\" ssh-ed25519"));
        assert!(content_with_both.contains("b@example.com namespaces=\"git\" ssh-ed25519"));

        // Update email a to a new key: old entry replaced, no duplicate.
        let updated = upsert_allowed_signer(&path, "a@example.com", &key_b).expect("update");
        assert!(updated.changed);
        assert_eq!(updated.entry_count, 2);
        let content_updated = fs::read_to_string(&path).unwrap();
        assert_eq!(
            content_updated
                .lines()
                .filter(|line| line.starts_with("a@example.com "))
                .count(),
            1
        );
        assert!(content_updated.contains(
            "a@example.com namespaces=\"git\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyB"
        ));

        // Third identical upsert is still a no-op.
        let third = upsert_allowed_signer(&path, "a@example.com", &key_b).expect("third");
        assert!(!third.changed);
        assert_eq!(fs::read_to_string(&path).unwrap(), content_updated);

        // Remove entry and clean up.
        assert!(remove_allowed_signer(&path, "a@example.com").expect("remove"));
        assert!(!remove_allowed_signer(&path, "a@example.com").expect("remove again"));
        let content_removed = fs::read_to_string(&path).unwrap();
        assert_eq!(
            content_removed,
            "b@example.com namespaces=\"git\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyB\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn allowed_signers_preserves_comments_and_duplicate_email_cleanup() {
        let dir = temp_dir("comments");
        let path = dir.join("allowed_signers");
        fs::write(
            &path,
            "# header\nalice@example.com namespaces=\"git\" ssh-ed25519 AAAADup\nalice@example.com namespaces=\"git\" ssh-ed25519 AAAADup2\n\nbob@example.com namespaces=\"git\" ssh-rsa AAAABob\n",
        )
        .unwrap();
        let key = parse_ssh_public_key(
            Path::new("a.pub"),
            "ssh-ed25519 AAAAAlice alice@example.com\n",
        )
        .unwrap();
        let update = upsert_allowed_signer(&path, "alice@example.com", &key).unwrap();
        assert!(update.changed);
        assert_eq!(update.entry_count, 2);
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("# header\n"));
        assert!(content.contains("bob@example.com namespaces=\"git\" ssh-rsa AAAABob\n"));
        assert_eq!(
            content
                .lines()
                .filter(|line| line.starts_with("alice@example.com "))
                .count(),
            1
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lists_pub_files_only_in_sorted_order() {
        let dir = temp_dir("list");
        fs::write(
            dir.join("b_ed25519.pub"),
            "ssh-ed25519 AAAAB bb@example.com\n",
        )
        .unwrap();
        fs::write(dir.join("a_rsa.pub"), "ssh-rsa AAAAC aa@example.com\n").unwrap();
        fs::write(dir.join("config"), "Host example.com\n").unwrap();
        fs::create_dir_all(dir.join("nested.pub")).unwrap();
        let keys = list_ssh_public_keys(&dir).expect("list");
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].path.file_name().unwrap(), "a_rsa.pub");
        assert_eq!(keys[1].path.file_name().unwrap(), "b_ed25519.pub");
        assert_eq!(keys[0].key_type, "ssh-rsa");
        assert_eq!(keys[1].comment.as_deref(), Some("bb@example.com"));
        let missing = list_ssh_public_keys(&dir.join("does-not-exist")).expect("missing dir");
        assert!(missing.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_emails_dedups_case_insensitively() {
        let emails = vec![
            "A@example.com".to_owned(),
            "a@example.com".to_owned(),
            "b@example.com".to_owned(),
        ];
        assert_eq!(
            unique_emails(&emails),
            vec!["A@example.com".to_owned(), "b@example.com".to_owned()]
        );
    }
}
