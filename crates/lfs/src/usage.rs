//! Git LFS availability/version probes and repository usage detection.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use crate::attributes::{LfsAttributeRule, find_pointer_files, scan_gitattributes};
use crate::error::LfsError;
use crate::process::{first_nonempty_line, run_git};

/// Official Git LFS download / install page (Bosk never installs it).
pub const LFS_DOWNLOAD_URL: &str = "https://git-lfs.com";
/// Command users run after installing Git LFS to enable filters.
pub const LFS_INSTALL_COMMAND: &str = "git lfs install";

/// Options for invoking git / git-lfs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsOptions {
    /// Git executable name or path (defaults to `git`). Tests can point this
    /// at a fake shim or a non-existent path.
    pub git_program: OsString,
    /// Extra environment variables applied to every git subprocess (tests can
    /// also isolate `PATH`, `GIT_CONFIG_GLOBAL`, ...).
    pub env: Vec<(OsString, OsString)>,
}

impl Default for LfsOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl LfsOptions {
    pub fn new() -> Self {
        Self {
            git_program: OsString::from("git"),
            env: Vec::new(),
        }
    }

    /// Override the git executable (name or full path).
    pub fn with_git_program(mut self, program: impl Into<OsString>) -> Self {
        self.git_program = program.into();
        self
    }

    /// Add one environment variable for child git processes.
    pub fn with_env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }
}

/// Parsed `git lfs version` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsVersion {
    /// Version string, e.g. `3.7.1`.
    pub version: String,
    /// First non-empty output line, e.g.
    /// `git-lfs/3.7.1 (GitHub; windows amd64; go 1.25.1; git b84b3384)`.
    pub raw: String,
}

/// Actionable install hint shown when a repository uses LFS without `git lfs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallHint {
    /// Human-readable message safe to show in a banner/dialog.
    pub message: String,
    /// Official download page.
    pub url: &'static str,
    /// Post-install command.
    pub command: &'static str,
}

impl std::fmt::Display for InstallHint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} ({}, then `{}`)",
            self.message, self.url, self.command
        )
    }
}

/// One file reported by `git lfs ls-files`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LfsTrackedFile {
    /// Repository-relative path.
    pub path: PathBuf,
    /// Abbreviated object id printed by `git lfs ls-files`.
    pub oid: String,
    /// Status marker (`*`, `-`, `?`) when present.
    pub status: Option<char>,
}

/// Result of scanning a repository for Git LFS usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsUsage {
    /// `.gitattributes` rules that set `filter=lfs` (including subdirectories).
    pub attributes: Vec<LfsAttributeRule>,
    /// Files reported by `git lfs ls-files` when `git lfs` is installed and the
    /// directory is a git repository; `None` when unavailable/failed.
    pub tracked_files: Option<Vec<LfsTrackedFile>>,
    /// Working-tree files whose first line is the LFS pointer header.
    pub pointer_files: Vec<PathBuf>,
    /// Whether `git lfs version` succeeded.
    pub lfs_installed: bool,
    /// Plain warning text when the repository uses LFS but `git lfs` is not
    /// installed (`None` otherwise).
    pub warning: Option<String>,
    /// Structured install hint paired with [`LfsUsage::warning`].
    pub install_hint: Option<InstallHint>,
}

impl LfsUsage {
    /// True when attributes, pointer files or tracked files indicate LFS use.
    pub fn uses_lfs(&self) -> bool {
        !self.attributes.is_empty()
            || !self.pointer_files.is_empty()
            || self
                .tracked_files
                .as_ref()
                .is_some_and(|files| !files.is_empty())
    }
}

/// The install hint returned for LFS repositories without `git lfs`.
pub fn install_hint() -> InstallHint {
    InstallHint {
        message: "Repository uses Git LFS, but `git lfs` is not installed. \
                  Bosk will not install it automatically; install Git LFS and run `git lfs install`."
            .to_owned(),
        url: LFS_DOWNLOAD_URL,
        command: LFS_INSTALL_COMMAND,
    }
}

/// Parse `git lfs version` output.
pub fn parse_lfs_version(output: &str) -> Result<LfsVersion, LfsError> {
    let raw = first_nonempty_line(output)
        .ok_or_else(|| LfsError::Parse {
            context: "git lfs version",
            message: "command returned empty output".to_owned(),
        })?
        .to_owned();
    if let Some(start) = raw.find("git-lfs/") {
        let rest = &raw[start + "git-lfs/".len()..];
        let version: String = rest
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '+'))
            .collect();
        if !version.is_empty() {
            return Ok(LfsVersion { version, raw });
        }
    }
    for token in raw.split_whitespace() {
        let candidate = token.trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '.');
        if candidate
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_digit())
            && candidate.chars().any(|ch| ch.is_ascii_digit())
        {
            return Ok(LfsVersion {
                version: candidate.to_owned(),
                raw,
            });
        }
    }
    Err(LfsError::Parse {
        context: "git lfs version",
        message: format!("no version found in {raw:?}"),
    })
}

/// Run `git lfs version` with the default options.
///
/// A missing git binary or a non-zero exit (for example `git: 'lfs' is not a
/// git command`) is reported as [`LfsError::NotInstalled`], never a panic.
pub fn lfs_version() -> Result<LfsVersion, LfsError> {
    lfs_version_with(&LfsOptions::new())
}

/// Run `git lfs version` with explicit options (injectable git binary/env).
pub fn lfs_version_with(options: &LfsOptions) -> Result<LfsVersion, LfsError> {
    let args = vec!["lfs".to_owned(), "version".to_owned()];
    let output = run_git(options, None, &args, "git lfs version")?;
    if !output.success {
        let message = first_nonempty_line(&output.stderr)
            .or_else(|| first_nonempty_line(&output.stdout))
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "`git lfs version` exited with {}",
                    output
                        .exit_code
                        .map(|code| format!("code {code}"))
                        .unwrap_or_else(|| "no exit code".to_owned())
                )
            });
        return Err(LfsError::NotInstalled {
            program: options.git_program.to_string_lossy().into_owned(),
            message,
        });
    }
    let text = if output.stdout.trim().is_empty() {
        &output.stderr
    } else {
        &output.stdout
    };
    parse_lfs_version(text)
}

/// True when `git lfs version` succeeds with the default options.
pub fn lfs_available() -> bool {
    lfs_available_with(&LfsOptions::new())
}

/// True when `git lfs version` succeeds with explicit options.
pub fn lfs_available_with(options: &LfsOptions) -> bool {
    lfs_version_with(options).is_ok()
}

/// Parse `git lfs ls-files` output (`<oid> <status> <path>` per line).
pub fn parse_lfs_ls_files(output: &str) -> Vec<LfsTrackedFile> {
    let mut files = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        let Some(first_ws) = line.find(char::is_whitespace) else {
            continue;
        };
        let oid = line[..first_ws].to_owned();
        let rest = line[first_ws..].trim_start();
        if rest.is_empty() {
            continue;
        }
        let (status, path_text) = if let Some(ws) = rest.find(char::is_whitespace) {
            let candidate = &rest[..ws];
            if candidate.len() == 1 && matches!(candidate.as_bytes()[0], b'*' | b'-' | b'?') {
                (
                    Some(candidate.as_bytes()[0] as char),
                    rest[ws..].trim_start(),
                )
            } else {
                (None, rest)
            }
        } else if rest.len() == 1 && matches!(rest, "*" | "-" | "?") {
            (rest.chars().next(), "")
        } else {
            (None, rest)
        };
        if path_text.is_empty() {
            continue;
        }
        files.push(LfsTrackedFile {
            path: normalize_relative_path(path_text),
            oid,
            status,
        });
    }
    files
}

fn normalize_relative_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim_start_matches("./");
    let mut result = PathBuf::new();
    for component in trimmed.split(['/', '\\']) {
        if component.is_empty() || component == "." {
            continue;
        }
        result.push(component);
    }
    result
}

fn query_lfs_ls_files(repo: &Path, options: &LfsOptions) -> Option<Vec<LfsTrackedFile>> {
    let args = vec!["lfs".to_owned(), "ls-files".to_owned()];
    let output = run_git(options, Some(repo), &args, "git lfs ls-files").ok()?;
    if !output.success {
        return None;
    }
    Some(parse_lfs_ls_files(&output.stdout))
}

/// Scan `repo` for Git LFS usage with the default options.
pub fn repo_lfs_usage(repo: &Path) -> Result<LfsUsage, LfsError> {
    repo_lfs_usage_with(repo, &LfsOptions::new())
}

/// Scan `repo` for Git LFS usage with explicit options.
///
/// Detects `.gitattributes` `filter=lfs` rules (root and subdirectories),
/// pointer files in the working tree, and (when `git lfs` is installed) files
/// from `git lfs ls-files`. When the repository uses LFS but `git lfs` is not
/// installed, [`LfsUsage::warning`] and [`LfsUsage::install_hint`] are filled.
pub fn repo_lfs_usage_with(repo: &Path, options: &LfsOptions) -> Result<LfsUsage, LfsError> {
    let metadata = fs::metadata(repo).map_err(|error| LfsError::Io {
        context: "scan repository for Git LFS usage",
        path: Some(repo.to_path_buf()),
        message: error.to_string(),
    })?;
    if !metadata.is_dir() {
        return Err(LfsError::Io {
            context: "scan repository for Git LFS usage",
            path: Some(repo.to_path_buf()),
            message: "not a directory".to_owned(),
        });
    }
    let attributes = scan_gitattributes(repo)?;
    let pointer_files = find_pointer_files(repo)?;
    let lfs_installed = lfs_available_with(options);
    let tracked_files = if lfs_installed {
        query_lfs_ls_files(repo, options)
    } else {
        None
    };
    let uses_lfs = !attributes.is_empty()
        || !pointer_files.is_empty()
        || tracked_files
            .as_ref()
            .is_some_and(|files| !files.is_empty());
    let hint = if uses_lfs && !lfs_installed {
        Some(install_hint())
    } else {
        None
    };
    let warning = hint.as_ref().map(|hint| hint.message.clone());
    Ok(LfsUsage {
        attributes,
        tracked_files,
        pointer_files,
        lfs_installed,
        warning,
        install_hint: hint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_lfs_version_variants() {
        let parsed =
            parse_lfs_version("git-lfs/3.7.1 (GitHub; windows amd64; go 1.25.1; git b84b3384)\n")
                .unwrap();
        assert_eq!(parsed.version, "3.7.1");
        assert!(parsed.raw.starts_with("git-lfs/3.7.1"));

        let mac = parse_lfs_version("git-lfs/3.4.0 (Apple; darwin arm64)\n").unwrap();
        assert_eq!(mac.version, "3.4.0");

        let fallback = parse_lfs_version("Git LFS 2.13.3\n").unwrap();
        assert_eq!(fallback.version, "2.13.3");

        assert!(parse_lfs_version("").is_err());
        assert!(parse_lfs_version("no version here\n").is_err());
    }

    #[test]
    fn parses_ls_files_with_status_and_spaces_in_path() {
        let output = "2cf24dba5f * a.bin\n\
                      deadbeef12 - dir/my file.bin\n\
                      abcdef1234   path/without/status.bin\n\
                      \n\
                      short\n";
        let files = parse_lfs_ls_files(output);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].oid, "2cf24dba5f");
        assert_eq!(files[0].status, Some('*'));
        assert_eq!(files[0].path, PathBuf::from("a.bin"));
        assert_eq!(files[1].status, Some('-'));
        assert_eq!(files[1].path, PathBuf::from("dir").join("my file.bin"));
        assert_eq!(files[2].status, None);
        assert_eq!(
            files[2].path,
            PathBuf::from("path").join("without").join("status.bin")
        );
    }

    #[test]
    fn install_hint_display_mentions_url_and_command() {
        let hint = install_hint();
        let text = hint.to_string();
        assert!(text.contains("https://git-lfs.com"));
        assert!(text.contains("git lfs install"));
        assert!(hint.message.contains("not installed"));
    }
}
