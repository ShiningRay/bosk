//! # signing — Bosk commit / tag signing core (docs/plan.md §10.15, issue #69)
//!
//! Zero third-party dependencies: all external work goes through `std` plus
//! `git` / `gpg` / `ssh-keygen` subprocesses invoked with argv arrays (never
//! shell strings). UI (Preferences → Commit Signing, commit panel indicator,
//! commit-list badges) and GitHub integration (uploading public keys and
//! commit verification API) are separate follow-up issues.
//!
//! ## Capabilities
//! - **Models** ([`model`]): [`SigningFormat`] (`Off` / `OpenPgp` / `Ssh`),
//!   [`SigningConfig`], [`SigningStatus`] (alias [`SignatureStatus`]),
//!   [`SignatureInfo`], [`SigningFailureKind`].
//! - **GPG key discovery** ([`gpg`]): parses
//!   `gpg --list-secret-keys --keyid-format=long --with-colons` into
//!   [`GpgKey`] (key id, fingerprint, UID, emails, expiration, subkeys;
//!   handles multiple UIDs, subkeys and expired keys). Optional
//!   [`generate_gpg_key_with`] runs `gpg --batch --generate-key` with the
//!   parameter file piped on stdin; passphrases are never stored by Bosk.
//! - **SSH key discovery** ([`ssh`]): lists `~/.ssh/*.pub`, parses key type /
//!   comment, optionally queries fingerprints via `ssh-keygen -lf`, generates
//!   `<email> namespaces="git" <pubkey>` lines and idempotently upserts them
//!   into an allowed signers file.
//! - **git config** ([`config`]): reads/writes `gpg.format`,
//!   `user.signingkey`, `commit.gpgsign`, `tag.gpgsign`, `gpg.program`,
//!   `gpg.ssh.program`, `gpg.ssh.allowedSignersFile` through `git config`
//!   subprocesses with explicit global/local scope; reads support `--get` and
//!   `--show-origin`; writes build a [`SigningConfigPlan`] preview first and
//!   only touch git config on explicit apply. `SigningFormat::Off` changes
//!   nothing.
//! - **Local verification** ([`verify`]): parses `git log -1 --format=%G?`
//!   (`G/B/U/X/Y/R/E/N`) and `git verify-commit` / `git verify-tag` output into
//!   [`SignatureInfo`] with signer / key id / fingerprint; missing SSH
//!   allowed-signers configuration is reported as an actionable hint.
//! - **Signing argv helpers** ([`args`]): [`commit_sign_args`] (`-S` /
//!   `--no-gpg-sign`) and [`tag_sign_args`] (`-s`).
//!
//! ## Security
//! No private key content or passphrase is stored, logged, or embedded in
//! argv; only key identifiers, public program paths and the allowed signers
//! path are handled. Git config is only modified by explicit
//! [`GitConfig::apply_signing_config`] / [`GitConfig::apply_signing_config_plan`]
//! calls after a plan is shown.

pub mod args;
pub mod config;
pub mod error;
pub mod gpg;
pub mod model;
mod process;
pub mod ssh;
pub mod verify;

pub use args::{commit_sign_args, tag_sign_args};
pub use config::{
    GitConfig, GitConfigScope, GitConfigValue, GitSigningSettings, KEY_COMMIT_GPGSIGN,
    KEY_GPG_FORMAT, KEY_GPG_PROGRAM, KEY_GPG_SSH_ALLOWED_SIGNERS_FILE, KEY_GPG_SSH_PROGRAM,
    KEY_TAG_GPGSIGN, KEY_USER_SIGNINGKEY, PlannedGitConfig, SIGNING_CONFIG_KEYS, SigningConfigPlan,
    parse_git_bool, signing_config_settings,
};
pub use error::SigningError;
pub use gpg::{
    GpgKey, GpgKeygenRequest, GpgOptions, GpgSubkey, detect_gpg_program, generate_gpg_key,
    generate_gpg_key_with, list_secret_keys, list_secret_keys_with, parse_colons,
    render_gpg_batch_params,
};
pub use model::{
    SignatureInfo, SignatureStatus, SigningConfig, SigningFailureKind, SigningFormat,
    SigningStatus, classify_signing_failure,
};
pub use ssh::{
    AllowedSignersUpdate, SshPublicKey, allowed_signers_line, detect_ssh_keygen_program,
    list_ssh_public_keys, list_ssh_public_keys_with_fingerprints, parse_ssh_public_key,
    remove_allowed_signer, ssh_key_fingerprint, unique_emails, upsert_allowed_signer,
};
pub use verify::{
    VerifyOptions, combine_verify_output, first_output_line, parse_git_goodness,
    parse_git_log_signature, parse_verify_output, verify_commit, verify_commit_with, verify_tag,
    verify_tag_with,
};
