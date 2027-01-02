//! `git config` access for signing settings.
//!
//! All reads and writes go through the `git` CLI with argv arrays (never shell
//! strings). Global/local scopes are explicit, reads use `--get` /
//! `--show-origin`, and writes are always preceded by a plan listing the exact
//! key/value pairs that will change.

use std::path::{Path, PathBuf};

use crate::error::SigningError;
use crate::model::{SigningConfig, SigningFormat};
use crate::process::{self, CommandOutput};

/// git config keys managed by Bosk signing configuration.
pub const KEY_GPG_FORMAT: &str = "gpg.format";
/// `user.signingkey`
pub const KEY_USER_SIGNINGKEY: &str = "user.signingkey";
/// `commit.gpgsign`
pub const KEY_COMMIT_GPGSIGN: &str = "commit.gpgsign";
/// `tag.gpgsign`
pub const KEY_TAG_GPGSIGN: &str = "tag.gpgsign";
/// `gpg.program`
pub const KEY_GPG_PROGRAM: &str = "gpg.program";
/// `gpg.ssh.program`
pub const KEY_GPG_SSH_PROGRAM: &str = "gpg.ssh.program";
/// `gpg.ssh.allowedSignersFile`
pub const KEY_GPG_SSH_ALLOWED_SIGNERS_FILE: &str = "gpg.ssh.allowedSignersFile";

/// All signing-related git config keys in deterministic order.
pub const SIGNING_CONFIG_KEYS: [&str; 7] = [
    KEY_GPG_FORMAT,
    KEY_USER_SIGNINGKEY,
    KEY_COMMIT_GPGSIGN,
    KEY_TAG_GPGSIGN,
    KEY_GPG_PROGRAM,
    KEY_GPG_SSH_PROGRAM,
    KEY_GPG_SSH_ALLOWED_SIGNERS_FILE,
];

/// git config scope for reads/writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitConfigScope {
    /// `git config --global` (usually `~/.gitconfig` / `GIT_CONFIG_GLOBAL`).
    Global,
    /// `git config --local` (the repository's `.git/config`).
    Local,
}

impl GitConfigScope {
    /// CLI flag for this scope.
    pub fn flag(self) -> &'static str {
        match self {
            Self::Global => "--global",
            Self::Local => "--local",
        }
    }

    /// Short name (`global` / `local`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Local => "local",
        }
    }
}

/// A git config value read with `--show-origin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitConfigValue {
    /// Config key.
    pub key: String,
    /// Value (line terminator stripped).
    pub value: String,
    /// Origin reported by `git config --show-origin --get` (e.g.
    /// `file:/home/user/.gitconfig`), when available.
    pub origin: Option<String>,
}

/// Effective signing settings read from git config.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitSigningSettings {
    /// Parsed signing format; unknown values (e.g. `x509`) are `None`.
    pub format: Option<SigningFormat>,
    /// Raw `gpg.format` value.
    pub format_raw: Option<String>,
    /// `user.signingkey`.
    pub signing_key: Option<String>,
    /// `commit.gpgsign`.
    pub sign_commits: Option<bool>,
    /// `tag.gpgsign`.
    pub sign_tags: Option<bool>,
    /// `gpg.program`.
    pub gpg_program: Option<String>,
    /// `gpg.ssh.program`.
    pub ssh_program: Option<String>,
    /// `gpg.ssh.allowedSignersFile`.
    pub allowed_signers_file: Option<PathBuf>,
}

/// One planned git config write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedGitConfig {
    /// Key that will be written.
    pub key: String,
    /// Value that will be written.
    pub value: String,
    /// Current value in the target scope before the write (`None` if unset).
    pub previous: Option<String>,
    /// True when `previous != Some(value)`.
    pub changed: bool,
}

/// Preview of the git config changes that [`GitConfig::apply_signing_config`]
/// would perform. Nothing is written while building a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigningConfigPlan {
    /// Scope the plan targets.
    pub scope: GitConfigScope,
    /// Every target key with its current value and whether it changes.
    pub settings: Vec<PlannedGitConfig>,
}

impl SigningConfigPlan {
    /// True when no key would change.
    pub fn is_unchanged(&self) -> bool {
        self.settings.iter().all(|setting| !setting.changed)
    }

    /// Only the entries that would actually be written.
    pub fn changed_settings(&self) -> Vec<&PlannedGitConfig> {
        self.settings
            .iter()
            .filter(|setting| setting.changed)
            .collect()
    }
}

/// Client for git config reads/writes.
#[derive(Debug, Clone)]
pub struct GitConfig {
    repo: Option<PathBuf>,
    env: Vec<(String, String)>,
}

impl GitConfig {
    /// Client bound to a repository (needed for local scope and effective reads).
    pub fn new(repo: impl Into<PathBuf>) -> Self {
        Self {
            repo: Some(repo.into()),
            env: Vec::new(),
        }
    }

    /// Client without a repository (for `--global` reads/writes).
    pub fn global() -> Self {
        Self {
            repo: None,
            env: Vec::new(),
        }
    }

    /// Add an environment override for child `git` processes (useful for tests,
    /// e.g. isolated `GIT_CONFIG_GLOBAL` / `GIT_CONFIG_NOSYSTEM`).
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Repository path, if bound.
    pub fn repo(&self) -> Option<&Path> {
        self.repo.as_deref()
    }

    fn run_config(
        &self,
        scope: Option<GitConfigScope>,
        tail: &[String],
        context: &'static str,
    ) -> Result<CommandOutput, SigningError> {
        if scope == Some(GitConfigScope::Local) && self.repo.is_none() {
            return Err(SigningError::InvalidInput {
                context,
                message: "local git config scope requires a repository path".to_owned(),
            });
        }
        let repo = if scope == Some(GitConfigScope::Global) {
            None
        } else {
            self.repo.as_deref()
        };
        let mut args = vec!["config".to_owned()];
        if let Some(scope) = scope {
            args.push(scope.flag().to_owned());
        }
        args.extend(tail.iter().cloned());
        process::run_git_with_env(repo, &[], &args, context, &self.env)
    }

    /// Read one value (`git config [scope] --get <key>`).
    ///
    /// Exit code 1 (key not set) maps to `Ok(None)`.
    pub fn get(
        &self,
        key: &str,
        scope: Option<GitConfigScope>,
    ) -> Result<Option<String>, SigningError> {
        validate_git_key(key, "git config get")?;
        let args = vec!["--get".to_owned(), key.to_owned()];
        let output = self.run_config(scope, &args, "git config get")?;
        if output.exit_code == Some(1) {
            return Ok(None);
        }
        if !output.success {
            return Err(command_failure("git config get", "git", &args, &output));
        }
        Ok(Some(strip_one_line_ending(&output.stdout).to_owned()))
    }

    /// Read one value together with its origin (`git config [scope]
    /// --show-origin --get <key>`).
    pub fn get_with_origin(
        &self,
        key: &str,
        scope: Option<GitConfigScope>,
    ) -> Result<Option<GitConfigValue>, SigningError> {
        validate_git_key(key, "git config get")?;
        let args = vec![
            "--show-origin".to_owned(),
            "--get".to_owned(),
            key.to_owned(),
        ];
        let output = self.run_config(scope, &args, "git config get with origin")?;
        if output.exit_code == Some(1) {
            return Ok(None);
        }
        if !output.success {
            return Err(command_failure(
                "git config get with origin",
                "git",
                &args,
                &output,
            ));
        }
        let line = strip_one_line_ending(&output.stdout);
        let (origin, value) = match line.split_once('\t') {
            Some((origin, value)) => (Some(origin.to_owned()), value.to_owned()),
            None => (None, line.to_owned()),
        };
        Ok(Some(GitConfigValue {
            key: key.to_owned(),
            value,
            origin,
        }))
    }

    /// Write one value in the given scope (`git config <scope> <key> <value>`).
    pub fn set(&self, key: &str, value: &str, scope: GitConfigScope) -> Result<(), SigningError> {
        validate_git_key(key, "git config set")?;
        validate_git_value(value, "git config set")?;
        let args = vec![key.to_owned(), value.to_owned()];
        let output = self.run_config(Some(scope), &args, "git config set")?;
        if !output.success {
            return Err(command_failure("git config set", "git", &args, &output));
        }
        Ok(())
    }

    /// Remove one value (`git config <scope> --unset <key>`).
    ///
    /// A missing key (exit code 5) is treated as a no-op.
    pub fn unset(&self, key: &str, scope: GitConfigScope) -> Result<(), SigningError> {
        validate_git_key(key, "git config unset")?;
        let args = vec!["--unset".to_owned(), key.to_owned()];
        let output = self.run_config(Some(scope), &args, "git config unset")?;
        if output.success || output.exit_code == Some(5) {
            return Ok(());
        }
        Err(command_failure("git config unset", "git", &args, &output))
    }

    /// Read all signing-related keys. With `scope = None`, git's normal
    /// effective resolution order is used (local overrides global).
    pub fn read_signing_settings(
        &self,
        scope: Option<GitConfigScope>,
    ) -> Result<GitSigningSettings, SigningError> {
        let read = |key: &str, empty_is_none: bool| -> Result<Option<String>, SigningError> {
            let value = self.get(key, scope)?;
            Ok(value.filter(|value| !(empty_is_none && value.trim().is_empty())))
        };

        let format_raw = read(KEY_GPG_FORMAT, true)?;
        let format = format_raw
            .as_deref()
            .and_then(SigningFormat::from_git_config);
        let signing_key = read(KEY_USER_SIGNINGKEY, true)?;
        let sign_commits = match read(KEY_COMMIT_GPGSIGN, false)? {
            Some(raw) => Some(parse_git_bool(KEY_COMMIT_GPGSIGN, &raw)?),
            None => None,
        };
        let sign_tags = match read(KEY_TAG_GPGSIGN, false)? {
            Some(raw) => Some(parse_git_bool(KEY_TAG_GPGSIGN, &raw)?),
            None => None,
        };
        let gpg_program = read(KEY_GPG_PROGRAM, true)?;
        let ssh_program = read(KEY_GPG_SSH_PROGRAM, true)?;
        let allowed_signers_file = read(KEY_GPG_SSH_ALLOWED_SIGNERS_FILE, true)?.map(PathBuf::from);
        Ok(GitSigningSettings {
            format,
            format_raw,
            signing_key,
            sign_commits,
            sign_tags,
            gpg_program,
            ssh_program,
            allowed_signers_file,
        })
    }

    /// Build a plan for writing `config` into `scope` without touching disk.
    pub fn plan_signing_config(
        &self,
        scope: GitConfigScope,
        config: &SigningConfig,
    ) -> Result<SigningConfigPlan, SigningError> {
        config.validate()?;
        let targets = signing_config_settings(config)?;
        let mut settings = Vec::with_capacity(targets.len());
        for (key, value) in targets {
            let previous = self.get(&key, Some(scope))?;
            let changed = previous.as_deref() != Some(value.as_str());
            settings.push(PlannedGitConfig {
                key,
                value,
                previous,
                changed,
            });
        }
        Ok(SigningConfigPlan { scope, settings })
    }

    /// Plan then explicitly apply `config` in `scope`; returns the plan.
    pub fn apply_signing_config(
        &self,
        scope: GitConfigScope,
        config: &SigningConfig,
    ) -> Result<SigningConfigPlan, SigningError> {
        let plan = self.plan_signing_config(scope, config)?;
        self.apply_signing_config_plan(&plan)?;
        Ok(plan)
    }

    /// Apply a previously built plan (only entries with `changed = true`).
    pub fn apply_signing_config_plan(&self, plan: &SigningConfigPlan) -> Result<(), SigningError> {
        for setting in &plan.settings {
            if setting.changed {
                self.set(&setting.key, &setting.value, plan.scope)?;
            }
        }
        Ok(())
    }
}

/// Pure function listing the git config key/value pairs for `config`.
///
/// [`SigningFormat::Off`] returns an empty list: Bosk never touches user git
/// config while signing is off.
pub fn signing_config_settings(
    config: &SigningConfig,
) -> Result<Vec<(String, String)>, SigningError> {
    config.validate()?;
    let Some(format) = config.format.git_config_value() else {
        return Ok(Vec::new());
    };
    let mut settings = Vec::new();
    settings.push((KEY_GPG_FORMAT.to_owned(), format.to_owned()));
    if let Some(key) = &config.signing_key {
        settings.push((KEY_USER_SIGNINGKEY.to_owned(), key.trim().to_owned()));
    }
    settings.push((
        KEY_COMMIT_GPGSIGN.to_owned(),
        bool_config_value(config.sign_commits).to_owned(),
    ));
    settings.push((
        KEY_TAG_GPGSIGN.to_owned(),
        bool_config_value(config.sign_tags).to_owned(),
    ));
    if let Some(program) = &config.gpg_program {
        settings.push((KEY_GPG_PROGRAM.to_owned(), program.trim().to_owned()));
    }
    if let Some(program) = &config.ssh_program {
        settings.push((KEY_GPG_SSH_PROGRAM.to_owned(), program.trim().to_owned()));
    }
    if let Some(path) = &config.allowed_signers_file {
        settings.push((
            KEY_GPG_SSH_ALLOWED_SIGNERS_FILE.to_owned(),
            path.to_string_lossy().into_owned(),
        ));
    }
    Ok(settings)
}

fn bool_config_value(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// Parse a git boolean config value.
pub fn parse_git_bool(key: &str, value: &str) -> Result<bool, SigningError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" | "" => Ok(false),
        _ => Err(SigningError::InvalidConfigValue {
            key: key.to_owned(),
            value: value.to_owned(),
            message: "expected a git boolean (true/false/yes/no/on/off/1/0)".to_owned(),
        }),
    }
}

fn validate_git_key(key: &str, context: &'static str) -> Result<(), SigningError> {
    if key.is_empty()
        || key
            .chars()
            .any(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_')))
    {
        return Err(SigningError::InvalidInput {
            context,
            message: format!("invalid git config key {key:?}"),
        });
    }
    Ok(())
}

fn validate_git_value(value: &str, context: &'static str) -> Result<(), SigningError> {
    if value.contains('\0') || value.contains('\n') || value.contains('\r') {
        return Err(SigningError::InvalidInput {
            context,
            message: "git config value must not contain NUL or newline characters".to_owned(),
        });
    }
    Ok(())
}

fn strip_one_line_ending(text: &str) -> &str {
    let text = text.strip_suffix('\n').unwrap_or(text);
    text.strip_suffix('\r').unwrap_or(text)
}

fn command_failure(
    context: &'static str,
    program: &str,
    args: &[String],
    output: &CommandOutput,
) -> SigningError {
    let detail = process::first_nonempty_line(&output.stderr)
        .or_else(|| process::first_nonempty_line(&output.stdout))
        .unwrap_or("no output")
        .to_owned();
    SigningError::CommandFailed {
        context,
        program: program.to_owned(),
        args: args.to_vec(),
        exit_code: output.exit_code,
        message: detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_config_settings_off_changes_nothing() {
        let config = SigningConfig {
            format: SigningFormat::Off,
            signing_key: Some("KEY".to_owned()),
            sign_commits: true,
            sign_tags: true,
            ..SigningConfig::default()
        };
        assert!(signing_config_settings(&config).unwrap().is_empty());
    }

    #[test]
    fn signing_config_settings_lists_expected_keys_in_order() {
        let config = SigningConfig::new(SigningFormat::Ssh)
            .with_signing_key("~/.ssh/id_ed25519")
            .with_ssh_program("ssh-keygen")
            .with_allowed_signers_file("/tmp/allowed_signers")
            .with_defaults(true, false);
        let settings = signing_config_settings(&config).unwrap();
        assert_eq!(
            settings,
            vec![
                ("gpg.format".to_owned(), "ssh".to_owned()),
                ("user.signingkey".to_owned(), "~/.ssh/id_ed25519".to_owned()),
                ("commit.gpgsign".to_owned(), "true".to_owned()),
                ("tag.gpgsign".to_owned(), "false".to_owned()),
                ("gpg.ssh.program".to_owned(), "ssh-keygen".to_owned()),
                (
                    "gpg.ssh.allowedSignersFile".to_owned(),
                    "/tmp/allowed_signers".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn parse_git_bools_and_invalid_values() {
        assert!(parse_git_bool("k", "true").unwrap());
        assert!(parse_git_bool("k", "YES").unwrap());
        assert!(!parse_git_bool("k", "off").unwrap());
        assert!(!parse_git_bool("k", "0").unwrap());
        assert!(!parse_git_bool("k", "").unwrap());
        assert!(matches!(
            parse_git_bool("commit.gpgsign", "maybe"),
            Err(SigningError::InvalidConfigValue { .. })
        ));
    }

    #[test]
    fn validates_keys_values_and_format() {
        assert!(validate_git_key("gpg.format", "test").is_ok());
        assert!(validate_git_key("bad key", "test").is_err());
        assert!(validate_git_key("", "test").is_err());
        assert!(validate_git_value("ok", "test").is_ok());
        assert!(validate_git_value("line\nbreak", "test").is_err());
        assert_eq!(
            SigningFormat::from_git_config("openpgp"),
            Some(SigningFormat::OpenPgp)
        );
        assert_eq!(
            SigningFormat::from_git_config("SSH"),
            Some(SigningFormat::Ssh)
        );
        assert_eq!(SigningFormat::from_git_config("x509"), None);
        assert_eq!(SigningFormat::Off.git_config_value(), None);
        assert_eq!(SigningFormat::OpenPgp.git_config_value(), Some("openpgp"));
    }

    #[test]
    fn rejects_invalid_signing_config() {
        let config = SigningConfig::new(SigningFormat::OpenPgp).with_signing_key("line\nbreak");
        assert!(config.validate().is_err());
        let empty_key = SigningConfig::new(SigningFormat::OpenPgp).with_signing_key("   ");
        assert!(empty_key.validate().is_err());
        let empty_path =
            SigningConfig::new(SigningFormat::Ssh).with_allowed_signers_file(PathBuf::new());
        assert!(empty_path.validate().is_err());
    }
}
