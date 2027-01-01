//! 共享工具：默认目录、原子写、路径归一化与 `~` 展开。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// 当前用户 home 目录：优先 `HOME`，Windows 回退 `USERPROFILE`。
pub fn default_home_dir() -> Option<PathBuf> {
    env_path("HOME").or_else(|| env_path("USERPROFILE"))
}

/// 平台默认状态目录（`…/bosk`），与 sync-scheduler / ui-workbench 的约定一致：
/// Windows `%APPDATA%\bosk`、macOS `~/Library/Application Support/bosk`、
/// Linux `$XDG_CONFIG_HOME/bosk` 或 `~/.config/bosk`。取不到环境变量返回 `None`。
pub fn default_state_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        env_path("APPDATA").map(|dir| dir.join("bosk"))
    }
    #[cfg(target_os = "macos")]
    {
        default_home_dir().map(|home| {
            home.join("Library")
                .join("Application Support")
                .join("bosk")
        })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(dir) = env_path("XDG_CONFIG_HOME") {
            Some(dir.join("bosk"))
        } else {
            default_home_dir().map(|home| home.join(".config").join("bosk"))
        }
    }
}

/// 把路径转成适合写进 git config `path` / `gitdir:` 的字符串。
///
/// Windows 上把 `\` 归一为 `/`（git 的 `includeIf "gitdir:..."` 与 `path`
/// 都以 `/` 为正斜杠格式）；Unix 保留原样。
pub(crate) fn path_to_git_slash(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}

/// 目录规则匹配用：分隔符归一为 `/`，Windows 下大小写不敏感（与 git/POSIX 路径语义
/// 对应的平台文件系统行为一致）；Unix 保留大小写。
pub(crate) fn normalize_fs_text(text: &str) -> String {
    let normalized = text.replace('\\', "/");
    if cfg!(windows) {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

pub(crate) fn normalize_fs_path(path: &Path) -> String {
    normalize_fs_text(&path.to_string_lossy())
}

/// 展开目录规则里的 `~` / `~/...`（也接受 Windows 风格的 `~\...`，归一化后同样处理）。
/// 以 `~user/...` 开头的其它形式不支持，按字面匹配。
pub(crate) fn expand_fs_pattern(pattern: &str, home: Option<&Path>) -> Option<String> {
    let normalized = normalize_fs_text(pattern);
    if normalized == "~" {
        return home.map(normalize_fs_path);
    }
    if let Some(rest) = normalized.strip_prefix("~/") {
        let home = home?;
        let mut expanded = normalize_fs_path(home);
        expanded.push('/');
        expanded.push_str(rest);
        return Some(expanded);
    }
    Some(normalized)
}

/// 原子写：同目录临时文件 + rename 替换；自动创建父目录。
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(
        ".{file_name}.tmp-{}-{seq}-{nanos}",
        std::process::id()
    ));
    if let Err(err) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}
