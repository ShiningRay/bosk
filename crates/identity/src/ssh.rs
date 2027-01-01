//! SSH key 检查与 `sshCommand` 生成。
//!
//! - `IdentitiesOnly=yes` 必需：否则 ssh-agent 先试的钥匙可能登录成另一个账号。
//! - 未指定 key 时返回 `None`，跟随系统 `~/.ssh/config` 与 ssh-agent。
//! - Unix 下检查私钥文件权限（不得含 group/other 位，典型 600/700）；
//!   Windows 跳过 POSIX 权限检查（NTFS ACL 由系统管理，OpenSSH 也不执行 600 检查），
//!   并在 [`SshKeyCheck::permission_note`] 中注明。

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::model::IdentityProfile;

/// Windows 跳过 POSIX 权限检查时的说明文案。
pub const WINDOWS_PERMISSION_SKIP_NOTE: &str = "Windows skips POSIX permission checks for SSH keys (NTFS ACLs apply instead; \
     OpenSSH does not enforce 0600 there)";

/// 生成 `core.sshCommand` / `GIT_SSH_COMMAND` 值。
///
/// `key` 为 `None`（或空路径）时返回 `None`，表示跟随系统配置。
/// 路径含空格或 shell 特殊字符时自动用双引号包裹并转义。
pub fn ssh_command_for(key: Option<&Path>) -> Option<String> {
    let key = key?;
    if key.as_os_str().is_empty() {
        return None;
    }
    let key_text = key.to_string_lossy();
    let quoted = quote_shell_argument(&key_text);
    Some(format!("ssh -i {quoted} -o IdentitiesOnly=yes"))
}

fn is_shell_safe(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            '/' | '\\' | ':' | '_' | '-' | '.' | '+' | '@' | '~' | ',' | '='
        )
}

fn quote_shell_argument(value: &str) -> String {
    if !value.is_empty() && value.chars().all(is_shell_safe) {
        return value.to_string();
    }
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for (index, ch) in chars.iter().copied().enumerate() {
        match ch {
            '"' | '$' | '`' => {
                out.push('\\');
                out.push(ch);
            }
            '\\' => {
                let next = chars.get(index + 1).copied();
                if matches!(next, None | Some('\\' | '"' | '$' | '`')) {
                    out.push_str("\\\\");
                } else {
                    out.push('\\');
                }
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// SSH key 检查问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshKeyIssue {
    /// 文件不存在。
    Missing,
    /// 路径不是常规文件。
    NotAFile,
    /// Unix 权限过宽（含 group/other 位）。
    InsecurePermissions {
        /// 实际权限位（`mode & 0o777`）。
        mode: u32,
    },
    /// 元数据不可读。
    Unreadable {
        /// 底层错误文案。
        message: String,
    },
}

impl fmt::Display for SshKeyIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("SSH key file does not exist"),
            Self::NotAFile => f.write_str("SSH key path is not a regular file"),
            Self::InsecurePermissions { mode } => write!(
                f,
                "SSH key permissions {mode:04o} are too open (expected 600 or 700)"
            ),
            Self::Unreadable { message } => write!(f, "SSH key metadata unreadable: {message}"),
        }
    }
}

/// SSH key 检查结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshKeyCheck {
    /// 被检查的路径。
    pub path: PathBuf,
    /// 是否存在。
    pub exists: bool,
    /// 是否为常规文件。
    pub is_file: bool,
    /// 是否执行了 POSIX 权限检查（Unix 常规文件为 `true`，Windows 恒为 `false`）。
    pub permissions_checked: bool,
    /// 权限检查结果；未检查（Windows 或不存在/非常规文件）为 `None`。
    pub permissions_ok: Option<bool>,
    /// 发现的问题。
    pub issues: Vec<SshKeyIssue>,
}

impl SshKeyCheck {
    /// 是否可用于生成 ssh 命令（存在、是文件、且权限检查未失败）。
    pub fn usable(&self) -> bool {
        self.exists && self.is_file && self.permissions_ok != Some(false)
    }

    /// 平台说明：Windows 上跳过 POSIX 权限检查时返回提示文案。
    pub fn permission_note(&self) -> Option<&'static str> {
        if cfg!(not(unix)) && self.exists && self.is_file && !self.permissions_checked {
            Some(WINDOWS_PERMISSION_SKIP_NOTE)
        } else {
            None
        }
    }
}

/// 检查 SSH 私钥路径：存在性、是否常规文件；Unix 下额外检查权限不含 group/other 位。
///
/// Windows 跳过 POSIX 权限检查（`permissions_checked == false`、`permissions_ok == None`）。
pub fn check_ssh_key(path: &Path) -> SshKeyCheck {
    let mut issues = Vec::new();
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            issues.push(SshKeyIssue::Missing);
            return SshKeyCheck {
                path: path.to_path_buf(),
                exists: false,
                is_file: false,
                permissions_checked: false,
                permissions_ok: None,
                issues,
            };
        }
        Err(err) => {
            issues.push(SshKeyIssue::Unreadable {
                message: err.to_string(),
            });
            return SshKeyCheck {
                path: path.to_path_buf(),
                exists: false,
                is_file: false,
                permissions_checked: false,
                permissions_ok: None,
                issues,
            };
        }
    };
    let is_file = metadata.is_file();
    if !is_file {
        issues.push(SshKeyIssue::NotAFile);
    }
    let (permissions_checked, permissions_ok) =
        check_permissions(path, &metadata, is_file, &mut issues);
    SshKeyCheck {
        path: path.to_path_buf(),
        exists: true,
        is_file,
        permissions_checked,
        permissions_ok,
        issues,
    }
}

#[cfg(unix)]
fn check_permissions(
    _path: &Path,
    metadata: &fs::Metadata,
    is_file: bool,
    issues: &mut Vec<SshKeyIssue>,
) -> (bool, Option<bool>) {
    use std::os::unix::fs::PermissionsExt;

    if !is_file {
        return (false, None);
    }
    let mode = metadata.permissions().mode() & 0o777;
    let ok = mode & 0o077 == 0;
    if !ok {
        issues.push(SshKeyIssue::InsecurePermissions { mode });
    }
    (true, Some(ok))
}

#[cfg(not(unix))]
fn check_permissions(
    _path: &Path,
    _metadata: &fs::Metadata,
    _is_file: bool,
    _issues: &mut Vec<SshKeyIssue>,
) -> (bool, Option<bool>) {
    // Windows：跳过 POSIX 权限检查；见 WINDOWS_PERMISSION_SKIP_NOTE。
    (false, None)
}

impl IdentityProfile {
    /// 本档案的 `core.sshCommand` / `GIT_SSH_COMMAND` 值；未设 key 返回 `None`。
    pub fn ssh_command(&self) -> Option<String> {
        ssh_command_for(self.ssh_key.as_deref())
    }

    /// 检查本档案的 SSH key；未设 key 返回 `None`（表示跟随系统）。
    pub fn check_ssh_key(&self) -> Option<SshKeyCheck> {
        self.ssh_key.as_deref().map(check_ssh_key)
    }
}
