//! GPG secret key discovery, colon-output parsing and optional key generation.

use std::path::PathBuf;

use crate::error::SigningError;
use crate::process::{
    CommandOutput, command_failed, find_in_path, first_nonempty_line, run_command,
};

/// A GPG secret key discovered from `gpg --list-secret-keys --keyid-format=long
/// --with-colons`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpgKey {
    /// Long key id (16 hex chars) of the primary key (`sec` field 5).
    pub key_id: String,
    /// Full fingerprint of the primary key.
    pub fingerprint: String,
    /// Primary (first) user id, e.g. `Alice <alice@example.com>`.
    pub uid: String,
    /// All e-mail addresses extracted from all user ids, deduplicated.
    pub emails: Vec<String>,
    /// Expiration timestamp of the primary key in Unix seconds, if any.
    pub expires: Option<i64>,
    /// True when the primary key validity field is `e` (expired).
    pub expired: bool,
    /// All user ids (including multiple UIDs on one key).
    pub uids: Vec<String>,
    /// Subkeys belonging to this primary key.
    pub subkeys: Vec<GpgSubkey>,
}

/// A GPG subkey record (`ssb` / `sub`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpgSubkey {
    /// Long key id.
    pub key_id: String,
    /// Fingerprint of the subkey, when a following `fpr` record exists.
    pub fingerprint: Option<String>,
    /// Expiration timestamp in Unix seconds, if any.
    pub expires: Option<i64>,
    /// True when the subkey validity field is `e`.
    pub expired: bool,
}

/// Options for invoking `gpg`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpgOptions {
    /// GPG executable name or path.
    pub program: String,
    /// Optional `--homedir` value.
    pub home_dir: Option<PathBuf>,
    /// Optional working directory for the child process.
    pub current_dir: Option<PathBuf>,
}

impl GpgOptions {
    /// Options using `program` (e.g. `"gpg"` or a full path).
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            home_dir: None,
            current_dir: None,
        }
    }

    /// Set `--homedir`.
    pub fn with_home_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.home_dir = Some(dir.into());
        self
    }

    /// Set the working directory for the child process.
    pub fn with_current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.current_dir = Some(dir.into());
        self
    }
}

/// Detect a GPG program: `gpg` on `PATH`, Gpg4win / Git for Windows locations,
/// then common Homebrew / Unix paths.
pub fn detect_gpg_program() -> Option<PathBuf> {
    if let Some(found) = find_in_path("gpg") {
        return Some(found);
    }
    let candidates = gpg_candidate_paths();
    candidates.into_iter().find(|path| path.is_file())
}

fn gpg_candidate_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(windows)]
    {
        let program_files = std::env::var_os("ProgramFiles");
        let program_files_x86 = std::env::var_os("ProgramFiles(x86)");
        for base in [program_files, program_files_x86].into_iter().flatten() {
            let base = PathBuf::from(base);
            paths.push(base.join("GnuPG").join("bin").join("gpg.exe"));
            paths.push(base.join("Git").join("usr").join("bin").join("gpg.exe"));
        }
    }
    #[cfg(not(windows))]
    {
        for candidate in [
            "/opt/homebrew/bin/gpg",
            "/usr/local/bin/gpg",
            "/usr/bin/gpg",
            "/bin/gpg",
        ] {
            paths.push(PathBuf::from(candidate));
        }
    }
    paths
}

/// Run `gpg --list-secret-keys --keyid-format=long --with-colons` and parse
/// the keys. A missing gpg binary returns [`SigningError::ToolNotFound`].
pub fn list_secret_keys(program: &str) -> Result<Vec<GpgKey>, SigningError> {
    list_secret_keys_with(&GpgOptions::new(program))
}

/// Same as [`list_secret_keys`] with explicit `--homedir` / working directory.
pub fn list_secret_keys_with(options: &GpgOptions) -> Result<Vec<GpgKey>, SigningError> {
    let mut args = Vec::new();
    if let Some(home) = &options.home_dir {
        args.push("--homedir".to_owned());
        args.push(home.to_string_lossy().into_owned());
    }
    args.push("--list-secret-keys".to_owned());
    args.push("--keyid-format=long".to_owned());
    args.push("--with-colons".to_owned());
    let output = run_command(
        &options.program,
        &args,
        "gpg list secret keys",
        None,
        &[],
        options.current_dir.as_deref(),
    )?;
    if !output.success {
        return Err(command_failed(
            "gpg list secret keys",
            &options.program,
            &args,
            &output,
        ));
    }
    Ok(parse_colons(&output.stdout))
}

/// Parse `gpg --with-colons` output into primary keys.
///
/// Handles multiple UIDs, subkeys (`ssb`/`sub` with their own `fpr`), expired
/// keys (`e` validity or expiration timestamp), escaped UID characters and
/// ignores unrelated records (`tru`, `grp`, ...).
pub fn parse_colons(input: &str) -> Vec<GpgKey> {
    struct Builder {
        key_id: String,
        fingerprint: Option<String>,
        uids: Vec<String>,
        emails: Vec<String>,
        expires: Option<i64>,
        expired: bool,
        subkeys: Vec<GpgSubkey>,
    }

    impl Builder {
        fn finish(self) -> GpgKey {
            let uid = self.uids.first().cloned().unwrap_or_default();
            GpgKey {
                key_id: self.key_id,
                fingerprint: self.fingerprint.unwrap_or_default(),
                uid,
                emails: self.emails,
                expires: self.expires,
                expired: self.expired,
                uids: self.uids,
                subkeys: self.subkeys,
            }
        }
    }

    let mut keys = Vec::new();
    let mut current: Option<Builder> = None;
    let mut in_subkey = false;

    fn field<'a>(fields: &[&'a str], index: usize) -> &'a str {
        fields.get(index).copied().unwrap_or("")
    }

    for line in input.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(':').collect();
        let record = field(&fields, 0);
        match record {
            "pub" | "sec" => {
                if let Some(builder) = current.take() {
                    keys.push(builder.finish());
                }
                let key_id = field(&fields, 4).trim().to_owned();
                if key_id.is_empty() {
                    in_subkey = false;
                    continue;
                }
                let validity = field(&fields, 1).trim();
                current = Some(Builder {
                    key_id,
                    fingerprint: None,
                    uids: Vec::new(),
                    emails: Vec::new(),
                    expires: parse_timestamp(field(&fields, 6)),
                    expired: validity == "e",
                    subkeys: Vec::new(),
                });
                in_subkey = false;
            }
            "sub" | "ssb" => {
                if let Some(builder) = current.as_mut() {
                    let key_id = field(&fields, 4).trim().to_owned();
                    if key_id.is_empty() {
                        in_subkey = false;
                        continue;
                    }
                    let validity = field(&fields, 1).trim();
                    builder.subkeys.push(GpgSubkey {
                        key_id,
                        fingerprint: None,
                        expires: parse_timestamp(field(&fields, 6)),
                        expired: validity == "e",
                    });
                    in_subkey = true;
                } else {
                    in_subkey = false;
                }
            }
            "fpr" => {
                let fingerprint = field(&fields, 9).trim();
                if fingerprint.is_empty() {
                    continue;
                }
                if let Some(builder) = current.as_mut() {
                    if in_subkey {
                        if let Some(subkey) = builder.subkeys.last_mut()
                            && subkey.fingerprint.is_none()
                        {
                            subkey.fingerprint = Some(fingerprint.to_owned());
                        }
                    } else if builder.fingerprint.is_none() {
                        builder.fingerprint = Some(fingerprint.to_owned());
                    }
                }
            }
            "uid" => {
                if let Some(builder) = current.as_mut() {
                    let uid = decode_gpg_escaped(field(&fields, 9)).trim().to_owned();
                    if uid.is_empty() {
                        continue;
                    }
                    for email in extract_emails(&uid) {
                        push_unique_email(&mut builder.emails, &email);
                    }
                    builder.uids.push(uid);
                }
            }
            _ => {}
        }
    }
    if let Some(builder) = current.take() {
        keys.push(builder.finish());
    }
    keys
}

fn parse_timestamp(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    raw.parse::<i64>().ok()
}

fn push_unique_email(emails: &mut Vec<String>, email: &str) {
    if !emails
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(email))
    {
        emails.push(email.to_owned());
    }
}

fn decode_gpg_escaped(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1] == b'x'
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 2]), hex_value(bytes[index + 3]))
        {
            out.push(high * 16 + low);
            index += 4;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn extract_emails(uid: &str) -> Vec<String> {
    let mut emails = Vec::new();
    let mut rest = uid;
    while let Some(start) = rest.find('<') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('>') else {
            break;
        };
        let candidate = after[..end].trim();
        if candidate.contains('@') && !candidate.chars().any(char::is_whitespace) {
            push_unique_email(&mut emails, candidate);
        }
        rest = &after[end + 1..];
    }
    if emails.is_empty() {
        for token in uid.split_whitespace() {
            let candidate = token.trim_matches(|ch: char| {
                matches!(ch, '<' | '>' | '(' | ')' | ',' | ';' | ':' | '[' | ']')
            });
            if candidate.contains('@')
                && !candidate.starts_with('@')
                && !candidate.ends_with('@')
                && !candidate.chars().any(char::is_whitespace)
            {
                push_unique_email(&mut emails, candidate);
            }
        }
    }
    emails
}

/// Request for `generate_gpg_key` (`gpg --batch --generate-key`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpgKeygenRequest {
    /// Real name (`Name-Real`).
    pub name: String,
    /// E-mail (`Name-Email`).
    pub email: String,
    /// Optional comment (`Name-Comment`).
    pub comment: Option<String>,
    /// Optional passphrase; `None` or empty means `%no-protection`.
    ///
    /// The passphrase is only piped to gpg on stdin during generation and is
    /// never stored or persisted by this crate.
    pub passphrase: Option<String>,
    /// Optional expiration (`Expire-Date`), e.g. `1y`; `None` means `0` (never).
    pub expire_date: Option<String>,
}

impl GpgKeygenRequest {
    /// Minimal request for a non-expiring key.
    pub fn new(name: impl Into<String>, email: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            email: email.into(),
            comment: None,
            passphrase: None,
            expire_date: None,
        }
    }

    /// Set a comment.
    pub fn with_comment(mut self, comment: impl Into<String>) -> Self {
        self.comment = Some(comment.into());
        self
    }

    /// Set a passphrase (never stored by the crate).
    pub fn with_passphrase(mut self, passphrase: impl Into<String>) -> Self {
        self.passphrase = Some(passphrase.into());
        self
    }

    /// Set an expiration date value understood by gpg (e.g. `1y`).
    pub fn with_expire_date(mut self, expire_date: impl Into<String>) -> Self {
        self.expire_date = Some(expire_date.into());
        self
    }
}

/// Render the batch parameter file fed to `gpg --batch --generate-key`.
pub fn render_gpg_batch_params(request: &GpgKeygenRequest) -> Result<String, SigningError> {
    validate_param_text("gpg keygen", "name", &request.name, false)?;
    validate_param_text("gpg keygen", "email", &request.email, false)?;
    if !request.email.contains('@') {
        return Err(SigningError::InvalidInput {
            context: "gpg keygen",
            message: format!("email must contain '@': {:?}", request.email),
        });
    }
    if let Some(comment) = &request.comment {
        validate_param_text("gpg keygen", "comment", comment, true)?;
    }
    if let Some(passphrase) = &request.passphrase {
        validate_param_text("gpg keygen", "passphrase", passphrase, true)?;
    }
    let expire = request.expire_date.as_deref().unwrap_or("0");
    validate_param_text("gpg keygen", "expire_date", expire, false)?;

    let mut params = String::new();
    params.push_str("Key-Type: eddsa\n");
    params.push_str("Key-Curve: ed25519\n");
    params.push_str("Key-Usage: sign\n");
    params.push_str(&format!("Name-Real: {}\n", request.name.trim()));
    params.push_str(&format!("Name-Email: {}\n", request.email.trim()));
    if let Some(comment) = &request.comment
        && !comment.trim().is_empty()
    {
        params.push_str(&format!("Name-Comment: {}\n", comment.trim()));
    }
    params.push_str(&format!("Expire-Date: {}\n", expire.trim()));
    match &request.passphrase {
        Some(passphrase) if !passphrase.is_empty() => {
            params.push_str(&format!("Passphrase: {passphrase}\n"));
        }
        _ => params.push_str("%no-protection\n"),
    }
    params.push_str("%commit\n");
    Ok(params)
}

fn validate_param_text(
    context: &'static str,
    field: &str,
    value: &str,
    allow_empty: bool,
) -> Result<(), SigningError> {
    if !allow_empty && value.trim().is_empty() {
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

/// Generate a new ed25519 signing key with `gpg --batch --generate-key`
/// (parameter file piped on stdin) and return the newly created key.
///
/// Note: not exercised on machines without gpg; use
/// [`list_secret_keys_with`] to verify the result afterwards.
pub fn generate_gpg_key_with(
    options: &GpgOptions,
    request: &GpgKeygenRequest,
) -> Result<GpgKey, SigningError> {
    let params = render_gpg_batch_params(request)?;
    let before = list_secret_keys_with(options)?;
    let existing: Vec<String> = before.iter().map(|key| key.fingerprint.clone()).collect();
    let mut args = Vec::new();
    if let Some(home) = &options.home_dir {
        args.push("--homedir".to_owned());
        args.push(home.to_string_lossy().into_owned());
    }
    args.push("--batch".to_owned());
    args.push("--generate-key".to_owned());
    let output = run_command(
        &options.program,
        &args,
        "gpg generate key",
        Some(&params),
        &[],
        options.current_dir.as_deref(),
    )?;
    if !output.success {
        return Err(gpg_failure_with_output(
            "gpg generate key",
            &options.program,
            &args,
            &output,
        ));
    }
    let after = list_secret_keys_with(options)?;
    let new_keys: Vec<GpgKey> = after
        .into_iter()
        .filter(|key| !existing.contains(&key.fingerprint))
        .collect();
    let email = request.email.trim();
    if let Some(key) = new_keys.iter().find(|key| {
        key.emails
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(email))
    }) {
        return Ok(key.clone());
    }
    new_keys.into_iter().next().ok_or(SigningError::Parse {
        context: "gpg generate key",
        message: "gpg reported success but no new secret key was found".to_owned(),
    })
}

/// Convenience wrapper using `program` without a custom homedir.
pub fn generate_gpg_key(program: &str, request: &GpgKeygenRequest) -> Result<GpgKey, SigningError> {
    generate_gpg_key_with(&GpgOptions::new(program), request)
}

fn gpg_failure_with_output(
    context: &'static str,
    program: &str,
    args: &[String],
    output: &CommandOutput,
) -> SigningError {
    let mut error = command_failed(context, program, args, output);
    if let SigningError::CommandFailed { message, .. } = &mut error {
        let both = output.combined();
        if let Some(line) = first_nonempty_line(&both) {
            *message = line.to_owned();
        }
    }
    error
}

/// Parsed `gpg --version` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpgVersion {
    /// GPG program that answered.
    pub program: PathBuf,
    /// Version string, e.g. `2.4.9`.
    pub version: String,
    /// First non-empty `gpg --version` line.
    pub raw: String,
}

/// Parse the version token from `gpg --version` output.
pub fn parse_gpg_version(output: &str) -> Result<String, SigningError> {
    let first_line = first_nonempty_line(output).ok_or_else(|| SigningError::Parse {
        context: "gpg version",
        message: "gpg --version returned empty output".to_owned(),
    })?;
    for token in first_line.split_whitespace() {
        let candidate = token.trim_matches(|ch: char| {
            !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '+'))
        });
        if candidate
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_digit())
            && candidate.chars().any(|ch| ch.is_ascii_digit())
        {
            return Ok(candidate.to_owned());
        }
    }
    Err(SigningError::Parse {
        context: "gpg version",
        message: format!("no version found in {first_line:?}"),
    })
}

/// Run `gpg --version` with the default detected gpg program.
pub fn gpg_version() -> Result<GpgVersion, SigningError> {
    let program = detect_gpg_program()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "gpg".to_owned());
    gpg_version_with(&program)
}

/// Run `<program> --version` (injectable binary path for tests).
pub fn gpg_version_with(program: &str) -> Result<GpgVersion, SigningError> {
    let args = vec!["--version".to_owned()];
    let output = run_command(program, &args, "gpg version", None, &[], None)?;
    if !output.success {
        return Err(command_failed("gpg version", program, &args, &output));
    }
    let text = if output.stdout.trim().is_empty() {
        &output.stderr
    } else {
        &output.stdout
    };
    let raw = first_nonempty_line(text).unwrap_or("").to_owned();
    let version = parse_gpg_version(text)?;
    Ok(GpgVersion {
        program: PathBuf::from(program),
        version,
        raw,
    })
}

/// True when `gpg --version` succeeds with the detected gpg program.
pub fn gpg_available() -> bool {
    gpg_version().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn parses_gpg_version_variants() {
        assert_eq!(
            parse_gpg_version("gpg (GnuPG) 2.4.9\nlibgcrypt 1.12.2\n").unwrap(),
            "2.4.9"
        );
        assert_eq!(
            parse_gpg_version("gpg (GnuPG/MacGPG2) 2.4.1\n").unwrap(),
            "2.4.1"
        );
        assert!(parse_gpg_version("").is_err());
        assert!(parse_gpg_version("gpg (GnuPG)\n").is_err());
    }

    #[test]
    fn parses_multiple_uids_subkeys_and_expiration() {
        let output = concat!(
            "tru::1:1700000000:0:3:1:5\n",
            "sec:u:4096:1:ABCDEF1234567890:1600000000:1900000000::u:::scESC::::::23::0:\n",
            "fpr:::::::::1111111111111111111111111111111111111111:\n",
            "grp:::::::::2222222222222222222222222222222222222222:\n",
            "uid:u::::1600000000::HASH1::Alice Example <alice@example.com>::::::::::0:\n",
            "uid:u::::1600000000::HASH2::Alice Work <alice@work.example>::::::::::0:\n",
            "ssb:u:4096:1:BBBBBBBBBBBBBBBB:1600000000:1800000000:::::e::::::23:\n",
            "fpr:::::::::3333333333333333333333333333333333333333:\n",
            "ssb:e:2048:1:CCCCCCCCCCCCCCCC:1500000000:1600000000:::::s::::::23:\n",
            "fpr:::::::::4444444444444444444444444444444444444444:\n",
        );
        let keys = parse_colons(output);
        assert_eq!(keys.len(), 1);
        let key = &keys[0];
        assert_eq!(key.key_id, "ABCDEF1234567890");
        assert_eq!(key.fingerprint, "1111111111111111111111111111111111111111");
        assert_eq!(key.uid, "Alice Example <alice@example.com>");
        assert_eq!(key.uids.len(), 2);
        assert_eq!(key.emails, vec!["alice@example.com", "alice@work.example"]);
        assert_eq!(key.expires, Some(1_900_000_000));
        assert!(!key.expired);
        assert_eq!(key.subkeys.len(), 2);
        assert_eq!(key.subkeys[0].key_id, "BBBBBBBBBBBBBBBB");
        assert_eq!(
            key.subkeys[0].fingerprint.as_deref(),
            Some("3333333333333333333333333333333333333333")
        );
        assert_eq!(key.subkeys[0].expires, Some(1_800_000_000));
        assert!(!key.subkeys[0].expired);
        assert!(key.subkeys[1].expired);
        assert_eq!(key.subkeys[1].expires, Some(1_600_000_000));
        assert_eq!(
            key.subkeys[1].fingerprint.as_deref(),
            Some("4444444444444444444444444444444444444444")
        );
    }

    #[test]
    fn parses_expired_key_multiple_primary_keys_and_escaped_uid() {
        let output = concat!(
            "sec:e:2048:1:DEADBEEFDEADBEEF:1500000000:1600000000::e:::sc::::::23:\n",
            "fpr:::::::::AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA:\n",
            "uid:e::::1500000000::H1::Old User <old@example.com>::::::::::0:\n",
            "sec:u:255:22:0123456789ABCDEF:1700000000:::u:::scSC:::+::ed25519:::0:\n",
            "fpr:::::::::BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB:\n",
            "uid:u::::1700000000::H2::No Mail User::::::::::0:\n",
            "uid:u::::1700000000::H3::Escaped \\x3a Name <escaped@example.com>::::::::::0:\n",
        );
        let keys = parse_colons(output);
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].key_id, "DEADBEEFDEADBEEF");
        assert!(keys[0].expired);
        assert_eq!(keys[0].expires, Some(1_600_000_000));
        assert_eq!(keys[0].emails, vec!["old@example.com"]);
        assert_eq!(keys[1].key_id, "0123456789ABCDEF");
        assert!(!keys[1].expired);
        assert_eq!(keys[1].expires, None);
        assert_eq!(keys[1].uid, "No Mail User");
        assert_eq!(
            keys[1].uids,
            vec!["No Mail User", "Escaped : Name <escaped@example.com>"]
        );
        assert_eq!(keys[1].emails, vec!["escaped@example.com"]);
    }

    #[test]
    fn tolerates_empty_and_malformed_lines() {
        assert!(parse_colons("").is_empty());
        assert!(parse_colons("\n\nsec:u:1:1:\nfpr\nuid\n").is_empty());
        let keys = parse_colons("sec:u:2048:1:1234567890ABCDEF:1:::u:::sc:\n");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].fingerprint, "");
        assert_eq!(keys[0].uid, "");
    }

    #[test]
    fn renders_batch_params_without_and_with_protection() {
        let request = GpgKeygenRequest::new("Bosk Tester", "tester@example.com")
            .with_comment("Bosk")
            .with_expire_date("1y");
        let params = render_gpg_batch_params(&request).expect("valid params");
        assert!(params.contains("Name-Real: Bosk Tester\n"));
        assert!(params.contains("Name-Email: tester@example.com\n"));
        assert!(params.contains("Name-Comment: Bosk\n"));
        assert!(params.contains("Expire-Date: 1y\n"));
        assert!(params.contains("%no-protection\n"));
        assert!(params.ends_with("%commit\n"));
        assert!(!params.contains("Passphrase"));

        let protected = render_gpg_batch_params(
            &GpgKeygenRequest::new("A", "a@example.com").with_passphrase("secret"),
        )
        .expect("valid protected params");
        assert!(protected.contains("Passphrase: secret\n"));
        assert!(!protected.contains("%no-protection"));

        assert!(
            render_gpg_batch_params(&GpgKeygenRequest::new("Bad\nName", "a@example.com")).is_err()
        );
        assert!(render_gpg_batch_params(&GpgKeygenRequest::new("Name", "no-at")).is_err());
    }

    #[test]
    fn missing_gpg_program_is_tool_not_found() {
        let error = list_secret_keys_with(&GpgOptions::new("definitely-not-a-real-gpg-program"))
            .expect_err("missing program must fail");
        assert!(
            matches!(error, SigningError::ToolNotFound { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("not found"));
    }

    #[test]
    fn parses_email_without_angle_brackets() {
        let keys = parse_colons(
            "sec:u:2048:1:1234567890ABCDEF:1:::u:::sc:\nfpr:::::::::FFFF:\nuid:u::::1::H::Name name@example.com::::::::::0:\n",
        );
        assert_eq!(keys[0].emails, vec!["name@example.com"]);
    }

    #[test]
    fn gpg_options_accept_relative_home_dir_for_windows_git_gpg() {
        let options = GpgOptions::new("gpg")
            .with_home_dir(Path::new("gnupg"))
            .with_current_dir(Path::new("."));
        assert_eq!(options.home_dir.as_deref(), Some(Path::new("gnupg")));
        assert_eq!(options.current_dir.as_deref(), Some(Path::new(".")));
    }
}
