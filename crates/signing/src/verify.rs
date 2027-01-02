//! Local signature verification: `%G?`, `git verify-commit` and
//! `git verify-tag` parsing.

use std::path::{Path, PathBuf};

use crate::config::{GitConfig, KEY_GPG_FORMAT, KEY_GPG_SSH_ALLOWED_SIGNERS_FILE};
use crate::error::SigningError;
use crate::model::{SignatureInfo, SigningStatus};
use crate::process::{self, command_failed, run_git};

const LOG_SIGNATURE_FORMAT: &str = "%G?%x1f%GS%x1f%GK%x1f%GP%x1f%GF";

/// Optional overrides for verification commands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VerifyOptions {
    /// Override `gpg.ssh.allowedSignersFile` via `git -c`.
    pub allowed_signers_file: Option<PathBuf>,
    /// Override `gpg.program` via `git -c`.
    pub gpg_program: Option<String>,
    /// Override `gpg.ssh.program` via `git -c`.
    pub ssh_program: Option<String>,
}

impl VerifyOptions {
    fn override_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(path) = &self.allowed_signers_file {
            args.push("-c".to_owned());
            args.push(format!(
                "{KEY_GPG_SSH_ALLOWED_SIGNERS_FILE}={}",
                path.to_string_lossy()
            ));
        }
        if let Some(program) = &self.gpg_program {
            args.push("-c".to_owned());
            args.push(format!("gpg.program={program}"));
        }
        if let Some(program) = &self.ssh_program {
            args.push("-c".to_owned());
            args.push(format!("gpg.ssh.program={program}"));
        }
        args
    }
}

/// Parse a single `%G?` goodness code (`G/B/U/X/Y/R/E/N`).
pub fn parse_git_goodness(code: &str) -> SigningStatus {
    SigningStatus::from_git_code(code)
}

/// Parse the output of
/// `git log -1 --format=%G?%x1f%GS%x1f%GK%x1f%GP%x1f%GF <rev>`.
pub fn parse_git_log_signature(stdout: &str) -> Result<SignatureInfo, SigningError> {
    let line = stdout.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return Err(SigningError::Parse {
            context: "git log %G? signature",
            message: "empty output from git log signature format".to_owned(),
        });
    }
    let fields: Vec<&str> = line.split('\x1f').collect();
    let code = fields.first().copied().unwrap_or("").trim();
    if code.len() != 1 {
        return Err(SigningError::Parse {
            context: "git log %G? signature",
            message: format!("expected a single %G? code, got {code:?} in {line:?}"),
        });
    }
    let status = SigningStatus::from_git_code(code);
    let field = |index: usize| -> Option<String> {
        fields
            .get(index)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let signer = field(1);
    let key_id = field(2);
    let primary = field(3);
    let used = field(4);
    let fingerprint = used.or(primary);
    Ok(SignatureInfo {
        status,
        signer,
        key_id,
        fingerprint,
        hint: None,
        output: stdout.to_owned(),
    })
}

/// Parse human-readable `git verify-commit` / `git verify-tag` output.
pub fn parse_verify_output(output: &str) -> SignatureInfo {
    let lower = output.to_ascii_lowercase();
    let status = if lower.contains("no signature found")
        || lower.contains("cannot verify a non-tag object")
        || lower.contains("cannot verify a lightweight")
    {
        SigningStatus::Unsigned
    } else if lower.contains("bad signature")
        || lower.contains("badsig")
        || lower.contains("bad \"git\" signature")
    {
        SigningStatus::Bad
    } else if lower.contains("no principal matched")
        || lower.contains("unable to open allowed keys file")
        || lower.contains("allowed keys file")
        || lower.contains("allowed signers file")
    {
        SigningStatus::Unknown
    } else if lower.contains("no public key")
        || lower.contains("can't check signature")
        || lower.contains("cannot check signature")
        || lower.contains("missing public key")
        || lower.contains("public key not found")
        || lower.contains("unknown key")
        || lower.contains("no secret key")
    {
        SigningStatus::MissingKey
    } else if lower.contains("signature expired")
        || lower.contains("expired signature")
        || lower.contains("expired at")
    {
        SigningStatus::ExpiredSignature
    } else if lower.contains("key has expired")
        || lower.contains("key expired")
        || lower.contains("expired key")
        || lower.contains("using expired")
    {
        SigningStatus::ExpiredKey
    } else if lower.contains("revoked") {
        SigningStatus::RevokedKey
    } else if lower.contains("good \"git\" signature")
        || lower.contains("good signature from")
        || lower.contains("gpg: good signature")
        || lower.contains("good signature")
    {
        SigningStatus::Good
    } else {
        SigningStatus::Unknown
    };

    let signer = extract_signer(output);
    let fingerprint = extract_fingerprint(output);
    let key_id = derive_key_id(fingerprint.as_deref());
    SignatureInfo {
        status,
        signer,
        key_id,
        fingerprint,
        hint: None,
        output: output.to_owned(),
    }
}

fn extract_signer(output: &str) -> Option<String> {
    for line in output.lines() {
        if let Some(index) = line.find("signature from \"") {
            let rest = &line[index + "signature from \"".len()..];
            if let Some(end) = rest.find('"') {
                let signer = rest[..end].trim();
                if !signer.is_empty() {
                    return Some(signer.to_owned());
                }
            }
        }
        if let Some(index) = line.find("signature for ") {
            let rest = &line[index + "signature for ".len()..];
            let signer = rest.split(" with ").next().unwrap_or(rest).trim();
            if !signer.is_empty() {
                return Some(signer.to_owned());
            }
        }
    }
    None
}

fn extract_fingerprint(output: &str) -> Option<String> {
    for line in output.lines() {
        if let Some(index) = line.find("signature for ")
            && let Some(key_index) = line[index..].find(" key ")
        {
            let rest = &line[index + key_index + " key ".len()..];
            if let Some(token) = rest.split_whitespace().next()
                && !token.is_empty()
            {
                return Some(token.to_owned());
            }
        }
        if let Some(index) = line.find(" key ") {
            let rest = &line[index + " key ".len()..];
            if let Some(token) = rest.split_whitespace().next()
                && (token.starts_with("SHA256:") || token.chars().all(|ch| ch.is_ascii_hexdigit()))
                && !token.is_empty()
            {
                return Some(token.to_owned());
            }
        }
        if let Some(index) = line.find("Primary key fingerprint:") {
            let rest = line[index + "Primary key fingerprint:".len()..].trim();
            let joined: String = rest
                .chars()
                .filter(|ch| ch.is_ascii_hexdigit())
                .collect::<String>()
                .to_ascii_uppercase();
            if joined.len() >= 16 {
                return Some(joined);
            }
        }
    }
    None
}

fn derive_key_id(fingerprint: Option<&str>) -> Option<String> {
    let fingerprint = fingerprint?;
    if fingerprint.starts_with("SHA256:") || fingerprint.starts_with("MD5:") {
        return Some(fingerprint.to_owned());
    }
    if fingerprint.len() >= 16 && fingerprint.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Some(fingerprint[fingerprint.len() - 16..].to_ascii_uppercase());
    }
    None
}

fn validate_revision(context: &'static str, rev: &str) -> Result<(), SigningError> {
    if rev.is_empty() {
        return Err(SigningError::InvalidInput {
            context,
            message: "revision must not be empty".to_owned(),
        });
    }
    if rev.starts_with('-') {
        return Err(SigningError::InvalidInput {
            context,
            message: format!("revision must not start with '-': {rev:?}"),
        });
    }
    if rev
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '\0')
    {
        return Err(SigningError::InvalidInput {
            context,
            message: format!("revision must not contain whitespace or control characters: {rev:?}"),
        });
    }
    Ok(())
}

fn log_signature(
    repo: &Path,
    rev: &str,
    options: &VerifyOptions,
) -> Result<SignatureInfo, SigningError> {
    let args = vec![
        "log".to_owned(),
        "--no-show-signature".to_owned(),
        "-1".to_owned(),
        format!("--format={LOG_SIGNATURE_FORMAT}"),
        rev.to_owned(),
    ];
    let output = run_git(
        Some(repo),
        &options.override_args(),
        &args,
        "git log signature",
    )?;
    if !output.success {
        let lower = output.combined().to_ascii_lowercase();
        if lower.contains("unknown revision")
            || lower.contains("bad revision")
            || lower.contains("ambiguous argument")
            || lower.contains("does not have any commits yet")
        {
            return Err(SigningError::NotFound {
                context: "verify commit",
                target: rev.to_owned(),
            });
        }
        return Err(command_failed("git log signature", "git", &args, &output));
    }
    parse_git_log_signature(&output.stdout)
}

/// Verify a commit locally (`git log -1 --format=%G? ...` plus
/// `git verify-commit <rev>` for details).
pub fn verify_commit(repo: &Path, rev: &str) -> Result<SignatureInfo, SigningError> {
    verify_commit_with(repo, rev, &VerifyOptions::default())
}

/// Verify a commit with explicit program / allowed signers overrides.
pub fn verify_commit_with(
    repo: &Path,
    rev: &str,
    options: &VerifyOptions,
) -> Result<SignatureInfo, SigningError> {
    validate_revision("verify commit", rev)?;
    let mut info = log_signature(repo, rev, options)?;
    if info.status != SigningStatus::Unsigned {
        let args = vec!["verify-commit".to_owned(), rev.to_owned()];
        let output = run_git(
            Some(repo),
            &options.override_args(),
            &args,
            "git verify-commit",
        )?;
        let combined = output.combined();
        let parsed = parse_verify_output(&combined);
        if info.signer.is_none() {
            info.signer = parsed.signer;
        }
        if info.key_id.is_none() {
            info.key_id = parsed.key_id;
        }
        if info.fingerprint.is_none() {
            info.fingerprint = parsed.fingerprint;
        }
        info.output = combined;
    } else {
        info.signer = None;
        info.key_id = None;
        info.fingerprint = None;
        info.output = String::new();
    }
    info.hint = allowed_signers_hint(repo, options, &info);
    Ok(info)
}

/// Verify a tag locally with `git verify-tag <tag>`.
pub fn verify_tag(repo: &Path, tag: &str) -> Result<SignatureInfo, SigningError> {
    verify_tag_with(repo, tag, &VerifyOptions::default())
}

/// Verify a tag with explicit program / allowed signers overrides.
pub fn verify_tag_with(
    repo: &Path,
    tag: &str,
    options: &VerifyOptions,
) -> Result<SignatureInfo, SigningError> {
    validate_revision("verify tag", tag)?;
    let args = vec!["verify-tag".to_owned(), tag.to_owned()];
    let output = run_git(
        Some(repo),
        &options.override_args(),
        &args,
        "git verify-tag",
    )?;
    let combined = output.combined();
    let lower = combined.to_ascii_lowercase();
    if !output.success && lower.contains("not found") && lower.contains("tag") {
        return Err(SigningError::NotFound {
            context: "verify tag",
            target: tag.to_owned(),
        });
    }
    let mut info = parse_verify_output(&combined);
    if output.success {
        if info.status == SigningStatus::Unknown
            && (lower.contains("good \"git\" signature") || lower.contains("good signature from"))
        {
            info.status = SigningStatus::Good;
        }
    } else if info.status == SigningStatus::Good {
        info.status = SigningStatus::Unknown;
    }
    info.output = combined;
    info.hint = allowed_signers_hint(repo, options, &info);
    Ok(info)
}

fn allowed_signers_hint(
    repo: &Path,
    options: &VerifyOptions,
    info: &SignatureInfo,
) -> Option<String> {
    let git = GitConfig::new(repo);
    let format = git
        .get(KEY_GPG_FORMAT, None)
        .ok()
        .flatten()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let output_lower = info.output.to_ascii_lowercase();
    let is_ssh = format == "ssh"
        || output_lower.contains("\"git\" signature")
        || output_lower.contains("allowed keys file")
        || output_lower.contains("no principal matched")
        || output_lower.contains("sshsig");
    if !is_ssh {
        return None;
    }
    let configured_path = match &options.allowed_signers_file {
        Some(path) => Some(path.clone()),
        None => git
            .get(KEY_GPG_SSH_ALLOWED_SIGNERS_FILE, None)
            .ok()
            .flatten()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(|value| expand_tilde(Path::new(&value))),
    };
    let Some(path) = configured_path else {
        return Some(
            "SSH signature verification requires gpg.ssh.allowedSignersFile to be configured; create an allowed signers file with `<email> namespaces=\"git\" <pubkey>` entries"
                .to_owned(),
        );
    };
    if !path.is_file() {
        return Some(format!(
            "SSH signature verification requires gpg.ssh.allowedSignersFile but `{}` does not exist; generate an allowed signers entry with `<email> namespaces=\"git\" <pubkey>`",
            path.display()
        ));
    }
    if info.status != SigningStatus::Good
        && (output_lower.contains("no principal matched")
            || output_lower.contains("allowed keys file")
            || output_lower.contains("no such file or directory"))
    {
        return Some(format!(
            "SSH allowed_signers file `{}` did not verify the signature (no matching principal or unreadable file); check the signer email and public key",
            path.display()
        ));
    }
    None
}

fn expand_tilde(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|value| !value.is_empty());
        if let Some(home) = home {
            return PathBuf::from(home).join(rest);
        }
    }
    path.to_path_buf()
}

/// Combine stdout / stderr (re-exported for tests or callers that capture both).
pub fn combine_verify_output(stdout: &str, stderr: &str) -> String {
    process::combine_output(stdout, stderr)
}

/// First non-empty line helper (used by callers displaying short summaries).
pub fn first_output_line(output: &str) -> Option<&str> {
    process::first_nonempty_line(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_git_goodness_codes() {
        assert_eq!(parse_git_goodness("G"), SigningStatus::Good);
        assert_eq!(parse_git_goodness("B"), SigningStatus::Bad);
        assert_eq!(parse_git_goodness("U"), SigningStatus::Unknown);
        assert_eq!(parse_git_goodness("X"), SigningStatus::ExpiredSignature);
        assert_eq!(parse_git_goodness("Y"), SigningStatus::ExpiredKey);
        assert_eq!(parse_git_goodness("R"), SigningStatus::RevokedKey);
        assert_eq!(parse_git_goodness("E"), SigningStatus::MissingKey);
        assert_eq!(parse_git_goodness("N"), SigningStatus::Unsigned);
        assert_eq!(parse_git_goodness("Z"), SigningStatus::Other('Z'));
        assert_eq!(parse_git_goodness(""), SigningStatus::Unknown);
        assert_eq!(SigningStatus::Good.git_code(), 'G');
        assert_eq!(SigningStatus::Unsigned.label(), "Unsigned");
        assert!(SigningStatus::Good.is_good());
        assert!(!SigningStatus::Unsigned.is_signed());
        assert!(SigningStatus::Bad.is_signed());
    }

    #[test]
    fn parses_git_log_signature_fields_for_gpg_and_ssh() {
        let gpg = "G\x1fBosk Gpg Tester <gpg-tester@example.com>\x1f9DC6B398BC89DDC4\x1fCF7C82970DA1B18E036F0DF19DC6B398BC89DDC4\x1fCF7C82970DA1B18E036F0DF19DC6B398BC89DDC4\n";
        let info = parse_git_log_signature(gpg).expect("parse gpg");
        assert_eq!(info.status, SigningStatus::Good);
        assert_eq!(
            info.signer.as_deref(),
            Some("Bosk Gpg Tester <gpg-tester@example.com>")
        );
        assert_eq!(info.key_id.as_deref(), Some("9DC6B398BC89DDC4"));
        assert_eq!(
            info.fingerprint.as_deref(),
            Some("CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4")
        );

        let ssh = "G\x1ftester@example.com\x1fSHA256:abc/def\x1f\x1fSHA256:abc/def\n";
        let info = parse_git_log_signature(ssh).expect("parse ssh");
        assert_eq!(info.status, SigningStatus::Good);
        assert_eq!(info.signer.as_deref(), Some("tester@example.com"));
        assert_eq!(info.key_id.as_deref(), Some("SHA256:abc/def"));
        assert_eq!(info.fingerprint.as_deref(), Some("SHA256:abc/def"));

        let unsigned = parse_git_log_signature("N\x1f\x1f\x1f\x1f\n").expect("parse unsigned");
        assert_eq!(unsigned.status, SigningStatus::Unsigned);
        assert_eq!(unsigned.signer, None);
        assert_eq!(unsigned.key_id, None);
        assert_eq!(unsigned.fingerprint, None);

        assert!(parse_git_log_signature("").is_err());
        assert!(parse_git_log_signature("NN\x1f").is_err());
        assert!(parse_git_log_signature("G without separator").is_err());
    }

    #[test]
    fn parses_verify_output_for_ssh_and_gpg_variants() {
        let ssh_good = "Good \"git\" signature for tester@example.com with ED25519 key SHA256:q9Pyjd3ceAlM5RUDhbH8rVZJbYLWj8FNk8D0/E6pZhA\n";
        let info = parse_verify_output(ssh_good);
        assert_eq!(info.status, SigningStatus::Good);
        assert_eq!(info.signer.as_deref(), Some("tester@example.com"));
        assert_eq!(
            info.fingerprint.as_deref(),
            Some("SHA256:q9Pyjd3ceAlM5RUDhbH8rVZJbYLWj8FNk8D0/E6pZhA")
        );
        assert_eq!(info.key_id.as_deref(), info.fingerprint.as_deref());

        let gpg_good = concat!(
            "gpg: Signature made Sat Jan  2 08:39:22 2027\n",
            "gpg:                using EDDSA key CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4\n",
            "gpg: Good signature from \"Bosk Gpg Tester <gpg-tester@example.com>\" [ultimate]\n",
        );
        let info = parse_verify_output(gpg_good);
        assert_eq!(info.status, SigningStatus::Good);
        assert_eq!(
            info.signer.as_deref(),
            Some("Bosk Gpg Tester <gpg-tester@example.com>")
        );
        assert_eq!(
            info.fingerprint.as_deref(),
            Some("CF7C82970DA1B18E036F0DF19DC6B398BC89DDC4")
        );
        assert_eq!(info.key_id.as_deref(), Some("9DC6B398BC89DDC4"));

        assert_eq!(
            parse_verify_output("gpg: BAD signature from \"Bad <b@example.com>\"").status,
            SigningStatus::Bad
        );
        assert_eq!(
            parse_verify_output("error: no signature found").status,
            SigningStatus::Unsigned
        );
        assert_eq!(
            parse_verify_output("error: v: cannot verify a non-tag object of type commit.").status,
            SigningStatus::Unsigned
        );
        assert_eq!(
            parse_verify_output("gpg: Can't check signature: No public key").status,
            SigningStatus::MissingKey
        );
        assert_eq!(
            parse_verify_output("gpg: Note: This key has expired!").status,
            SigningStatus::ExpiredKey
        );
        assert_eq!(
            parse_verify_output("Good \"git\" signature for a@example.com\nNo principal matched.")
                .status,
            SigningStatus::Unknown
        );
        assert_eq!(
            parse_verify_output("gpg: key has been revoked").status,
            SigningStatus::RevokedKey
        );
    }

    #[test]
    fn rejects_option_like_or_whitespace_revisions() {
        assert!(validate_revision("verify commit", "").is_err());
        assert!(validate_revision("verify commit", "--all").is_err());
        assert!(validate_revision("verify commit", "HEAD --foo").is_err());
        assert!(validate_revision("verify commit", "HEAD\n").is_err());
        assert!(validate_revision("verify commit", "HEAD~1").is_ok());
    }
}
