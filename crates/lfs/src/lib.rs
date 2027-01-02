//! # lfs — Bosk Git LFS detection core (docs/plan.md §7 Phase 3, issue #37)
//!
//! Zero third-party dependencies. All external work goes through `std` plus
//! `git lfs version` / `git lfs ls-files` subprocesses invoked with argv arrays
//! (never shell strings). Git LFS is never installed automatically.
//!
//! ## Capabilities
//! - **Availability / version** ([`lfs_available`], [`lfs_available_with`],
//!   [`lfs_version`], [`lfs_version_with`]): runs `git lfs version`; a missing
//!   git binary or non-zero exit (for example `git: 'lfs' is not a git
//!   command`) returns [`LfsError::NotInstalled`] instead of panicking. The git
//!   executable and environment can be injected through [`LfsOptions`] for
//!   tests.
//! - **Repository usage** ([`repo_lfs_usage`], [`repo_lfs_usage_with`]):
//!   recursively scans `.gitattributes` for `filter=lfs` rules, detects LFS
//!   pointer files (first line `version https://git-lfs.github.com/spec/v1`),
//!   and (when `git lfs` is installed) lists `git lfs ls-files` tracked files.
//!   Returns [`LfsUsage`].
//! - **Install hint**: when a repository uses LFS while `git lfs` is missing,
//!   [`LfsUsage::warning`] and [`LfsUsage::install_hint`] carry clear guidance
//!   ([`InstallHint`] with <https://git-lfs.com> and `git lfs install`).
//!
//! UI entry points (banner, Preferences LFS section) are separate follow-up
//! issues.

pub mod attributes;
pub mod error;
mod process;
pub mod usage;

pub use attributes::{
    LFS_POINTER_HEADER, LfsAttributeRule, find_pointer_files, is_lfs_pointer_bytes,
    is_lfs_pointer_file, parse_gitattributes, scan_gitattributes,
};
pub use error::LfsError;
pub use usage::{
    InstallHint, LFS_DOWNLOAD_URL, LFS_INSTALL_COMMAND, LfsOptions, LfsTrackedFile, LfsUsage,
    LfsVersion, install_hint, lfs_available, lfs_available_with, lfs_version, lfs_version_with,
    parse_lfs_ls_files, parse_lfs_version, repo_lfs_usage, repo_lfs_usage_with,
};
