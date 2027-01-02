//! Core signing models: format, config, status and failure classification.

use std::path::PathBuf;

/// Signature format supported by Bosk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SigningFormat {
    /// Signing disabled; applying config with this format changes nothing.
    #[default]
    Off,
    /// OpenPGP / GPG signing (`gpg.format = openpgp`).
    OpenPgp,
    /// SSH signing (`gpg.format = ssh`, Git >= 2.34).
    Ssh,
}

impl SigningFormat {
    /// Value written to `gpg.format`, or `None` for [`SigningFormat::Off`].
    pub fn git_config_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::OpenPgp => Some("openpgp"),
            Self::Ssh => Some("ssh"),
        }
    }

    /// Short lower-case name (`off` / `openpgp` / `ssh`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::OpenPgp => "openpgp",
            Self::Ssh => "ssh",
        }
    }

    /// Parse a git `gpg.format` value. `x509` is intentionally unsupported.
    pub fn from_git_config(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openpgp" | "gpg" => Some(Self::OpenPgp),
            "ssh" => Some(Self::Ssh),
            "off" | "none" => Some(Self::Off),
            _ => None,
        }
    }

    /// Parse a short lower-case name.
    pub fn parse(value: &str) -> Option<Self> {
        Self::from_git_config(value)
    }
}

/// Commit / tag signing configuration.
///
/// Security: only key identifiers, public program paths and the allowed signers
/// path are stored. Private keys and passphrases are never stored here.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SigningConfig {
    /// Signing format; [`SigningFormat::Off`] means do not modify git config.
    pub format: SigningFormat,
    /// GPG key id / fingerprint, or SSH key path / key reference.
    pub signing_key: Option<String>,
    /// GPG program path (`gpg.program`).
    pub gpg_program: Option<String>,
    /// SSH signing program path (`gpg.ssh.program`).
    pub ssh_program: Option<String>,
    /// SSH allowed signers file (`gpg.ssh.allowedSignersFile`).
    pub allowed_signers_file: Option<PathBuf>,
    /// Sign commits by default (`commit.gpgsign`).
    pub sign_commits: bool,
    /// Sign tags by default (`tag.gpgsign`).
    pub sign_tags: bool,
}

impl SigningConfig {
    /// Empty/off configuration.
    pub fn new(format: SigningFormat) -> Self {
        Self {
            format,
            ..Self::default()
        }
    }

    /// Set `user.signingkey`.
    pub fn with_signing_key(mut self, key: impl Into<String>) -> Self {
        self.signing_key = Some(key.into());
        self
    }

    /// Set `gpg.program`.
    pub fn with_gpg_program(mut self, program: impl Into<String>) -> Self {
        self.gpg_program = Some(program.into());
        self
    }

    /// Set `gpg.ssh.program`.
    pub fn with_ssh_program(mut self, program: impl Into<String>) -> Self {
        self.ssh_program = Some(program.into());
        self
    }

    /// Set `gpg.ssh.allowedSignersFile`.
    pub fn with_allowed_signers_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.allowed_signers_file = Some(path.into());
        self
    }

    /// Set `commit.gpgsign` / `tag.gpgsign`.
    pub fn with_defaults(mut self, sign_commits: bool, sign_tags: bool) -> Self {
        self.sign_commits = sign_commits;
        self.sign_tags = sign_tags;
        self
    }

    /// Validate config values before reading/writing git config.
    pub fn validate(&self) -> Result<(), crate::error::SigningError> {
        use crate::error::SigningError;
        if self.format == SigningFormat::Off {
            return Ok(());
        }
        validate_config_text("signing config", "signing_key", self.signing_key.as_deref())?;
        validate_config_text("signing config", "gpg_program", self.gpg_program.as_deref())?;
        validate_config_text("signing config", "ssh_program", self.ssh_program.as_deref())?;
        if let Some(path) = &self.allowed_signers_file {
            let text = path.to_string_lossy();
            if text.is_empty() {
                return Err(SigningError::InvalidInput {
                    context: "signing config",
                    message: "allowed_signers_file must not be empty".to_owned(),
                });
            }
            if text.contains('\0') || text.contains('\n') || text.contains('\r') {
                return Err(SigningError::InvalidInput {
                    context: "signing config",
                    message: "allowed_signers_file must not contain NUL or newline characters"
                        .to_owned(),
                });
            }
        }
        Ok(())
    }
}

fn validate_config_text(
    context: &'static str,
    field: &str,
    value: Option<&str>,
) -> Result<(), crate::error::SigningError> {
    use crate::error::SigningError;
    let Some(value) = value else {
        return Ok(());
    };
    if value.trim().is_empty() {
        return Err(SigningError::InvalidInput {
            context,
            message: format!("{field} must not be empty"),
        });
    }
    if value.contains('\0') || value.contains('\n') || value.contains('\r') {
        return Err(SigningError::InvalidInput {
            context,
            message: format!("{field} must not contain NUL or newline characters"),
        });
    }
    Ok(())
}

/// Local verification status parsed from git `%G?` placeholders or
/// `git verify-commit` / `git verify-tag` output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SigningStatus {
    /// `G`: valid signature.
    Good,
    /// `B`: bad / corrupt signature.
    Bad,
    /// `U`: valid signature but trust/principal validity is unknown.
    Unknown,
    /// `N`: no signature (or unsigned/lightweight tag).
    Unsigned,
    /// `X`: signature expired.
    ExpiredSignature,
    /// `Y`: signing key expired.
    ExpiredKey,
    /// `R`: signing key revoked.
    RevokedKey,
    /// `E`: signature made with a missing/unknown key.
    MissingKey,
    /// Any other/unrecognised status code.
    Other(char),
}

/// Alias matching the wording in docs/plan.md §10.15.
pub type SignatureStatus = SigningStatus;

impl SigningStatus {
    /// Map a `git log --format=%G?` code (`G/B/U/X/Y/R/E/N`) to status.
    pub fn from_git_code(code: &str) -> Self {
        let code = code.trim();
        let Some(first) = code.chars().next() else {
            return Self::Unknown;
        };
        match first {
            'G' => Self::Good,
            'B' => Self::Bad,
            'U' => Self::Unknown,
            'N' => Self::Unsigned,
            'X' => Self::ExpiredSignature,
            'Y' => Self::ExpiredKey,
            'R' => Self::RevokedKey,
            'E' => Self::MissingKey,
            other => Self::Other(other),
        }
    }

    /// Single-character git `%G?` code.
    pub fn git_code(self) -> char {
        match self {
            Self::Good => 'G',
            Self::Bad => 'B',
            Self::Unknown => 'U',
            Self::Unsigned => 'N',
            Self::ExpiredSignature => 'X',
            Self::ExpiredKey => 'Y',
            Self::RevokedKey => 'R',
            Self::MissingKey => 'E',
            Self::Other(code) => code,
        }
    }

    /// True only for a fully valid (`G`) signature.
    pub fn is_good(self) -> bool {
        self == Self::Good
    }

    /// True when any signature is present (even if invalid/unknown/expired).
    pub fn is_signed(self) -> bool {
        self != Self::Unsigned
    }

    /// Human-readable label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Good => "Good",
            Self::Bad => "Bad",
            Self::Unknown => "Unknown",
            Self::Unsigned => "Unsigned",
            Self::ExpiredSignature => "Expired signature",
            Self::ExpiredKey => "Expired key",
            Self::RevokedKey => "Revoked key",
            Self::MissingKey => "Missing key",
            Self::Other(_) => "Unknown",
        }
    }
}

/// Parsed signature verification result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureInfo {
    /// Signature status.
    pub status: SigningStatus,
    /// Signer name/email as reported by git (`%GS` or verification output).
    pub signer: Option<String>,
    /// Key id (`%GK`) or derived key id.
    pub key_id: Option<String>,
    /// Key fingerprint (`%GF`/`%GP` or verification output).
    pub fingerprint: Option<String>,
    /// Actionable hint, e.g. missing SSH allowed signers file.
    pub hint: Option<String>,
    /// Combined raw output of `git verify-commit` / `git verify-tag`.
    pub output: String,
}

/// Classified signing failure reason for commit/tag signing errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SigningFailureKind {
    /// The signing program (gpg / ssh-keygen) could not be spawned.
    ToolMissing,
    /// No signing key is configured or the requested secret key is absent.
    NoSigningKey,
    /// The signing key is expired, revoked or otherwise unusable.
    KeyExpired,
    /// Passphrase/pinentry prompt was cancelled or failed.
    PinentryCancelled,
    /// Another signing failure.
    Other,
}

impl SigningFailureKind {
    /// Actionable remediation hint.
    pub fn hint(self) -> &'static str {
        match self {
            Self::ToolMissing => {
                "signing program not found; install GnuPG/OpenSSH or configure gpg.program / gpg.ssh.program"
            }
            Self::NoSigningKey => {
                "no usable signing key configured; check `gpg --list-secret-keys` and set user.signingkey"
            }
            Self::KeyExpired => "signing key is expired, revoked, or unusable",
            Self::PinentryCancelled => {
                "signing was cancelled or the passphrase / pinentry prompt failed"
            }
            Self::Other => "git failed to create the signature; no unsigned fallback is attempted",
        }
    }
}

/// Classify a signing failure from git / gpg / ssh-keygen stderr output.
///
/// Returns `None` when the text does not look like a signing failure at all
/// (so callers can keep mapping hooks/preconditions/locks normally).
pub fn classify_signing_failure(text: &str) -> Option<SigningFailureKind> {
    let lower = text.to_ascii_lowercase();
    let signing_context = [
        "gpg failed to sign",
        "failed to sign the data",
        "failed to sign",
        "signing failed",
        "gpg: signing",
        "either user.signingkey",
        "user.signingkey needs to be set",
        "needs to be set for ssh signing",
        "gpg.ssh.defaultkeycommand",
        "no signing key",
        "no secret key",
        "unusable secret key",
        "gpg: skipped",
        "pinentry",
        "gpg.program",
        "ssh-keygen",
        "cannot sign",
        "unable to sign the tag",
        "couldn't load public key",
        "could not load public key",
        "failed to write tag",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    if !signing_context {
        return None;
    }
    if lower.contains("cannot spawn")
        || lower.contains("cannot run")
        || lower.contains("program not found")
        || (lower.contains("no such file or directory")
            && (lower.contains("gpg") || lower.contains("ssh-keygen")))
    {
        return Some(SigningFailureKind::ToolMissing);
    }
    if lower.contains("either user.signingkey")
        || lower.contains("user.signingkey needs to be set")
        || lower.contains("needs to be set for ssh signing")
        || lower.contains("gpg.ssh.defaultkeycommand")
        || lower.contains("no signing key")
        || lower.contains("no secret key")
        || lower.contains("no gpg key found")
        || lower.contains("could not find the key")
        || lower.contains("cannot find the key")
        || lower.contains("couldn't load public key")
        || lower.contains("could not load public key")
        || lower.contains("skipped")
            && (lower.contains("no secret key") || lower.contains("no key"))
    {
        return Some(SigningFailureKind::NoSigningKey);
    }
    if lower.contains("expired")
        || lower.contains("revoked")
        || lower.contains("unusable secret key")
        || lower.contains("key is not usable")
    {
        return Some(SigningFailureKind::KeyExpired);
    }
    if lower.contains("pinentry")
        || lower.contains("operation cancelled")
        || lower.contains("operation canceled")
        || lower.contains("cancelled")
        || lower.contains("canceled")
    {
        return Some(SigningFailureKind::PinentryCancelled);
    }
    Some(SigningFailureKind::Other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_signing_failures_from_git_gpg_and_ssh_output() {
        let missing_program = concat!(
            "error: cannot spawn C:/nonexistent/gpg.exe: No such file or directory\n",
            "error: gpg failed to sign the data:\n",
            "(no gpg output)\n",
            "fatal: failed to write commit object\n",
        );
        assert_eq!(
            classify_signing_failure(missing_program),
            Some(SigningFailureKind::ToolMissing)
        );

        let no_secret = concat!(
            "error: gpg failed to sign the data:\n",
            "gpg: skipped \"ABCDEF0123456789\": No secret key\n",
            "gpg: signing failed: No secret key\n",
            "fatal: failed to write commit object\n",
        );
        assert_eq!(
            classify_signing_failure(no_secret),
            Some(SigningFailureKind::NoSigningKey)
        );

        let unset_ssh =
            "fatal: either user.signingkey or gpg.ssh.defaultKeyCommand needs to be configured\n";
        assert_eq!(
            classify_signing_failure(unset_ssh),
            Some(SigningFailureKind::NoSigningKey)
        );

        let empty_ssh = concat!(
            "error: user.signingKey needs to be set for ssh signing\n",
            "fatal: failed to write commit object\n",
        );
        assert_eq!(
            classify_signing_failure(empty_ssh),
            Some(SigningFailureKind::NoSigningKey)
        );

        let missing_key_file = "error: Couldn't load public key C:/missing/id_ed25519: No such file or directory?\nfatal: failed to write commit object\n";
        assert_eq!(
            classify_signing_failure(missing_key_file),
            Some(SigningFailureKind::NoSigningKey)
        );

        let pinentry = "gpg: signing failed: Operation cancelled\ngpg: pinentry cancelled\n";
        assert_eq!(
            classify_signing_failure(pinentry),
            Some(SigningFailureKind::PinentryCancelled)
        );

        let expired =
            "gpg: skipped \"KEY\": Unusable secret key\ngpg: signing failed: Unusable secret key\n";
        assert_eq!(
            classify_signing_failure(expired),
            Some(SigningFailureKind::KeyExpired)
        );

        let tag_missing = "error: cannot spawn C:/nonexistent/gpg.exe: No such file or directory\nerror: gpg failed to sign the data:\nerror: unable to sign the tag\n";
        assert_eq!(
            classify_signing_failure(tag_missing),
            Some(SigningFailureKind::ToolMissing)
        );

        // Non-signing failures must not be misclassified.
        assert_eq!(
            classify_signing_failure("nothing to commit, working tree clean"),
            None
        );
        assert_eq!(
            classify_signing_failure("fatal: Unable to create '.git/index.lock': File exists."),
            None
        );
        assert_eq!(
            classify_signing_failure("error: hook declined commit"),
            None
        );
    }
}
