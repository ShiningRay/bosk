//! 仓库显式绑定（`repo_bindings`）：存放在各仓库 `<repo>/.git/bosk-settings.json`
//! 的 `identity.profile` 键。
//!
//! 该 JSON 与 ui-workbench 的仓库级设置共用（扁平 key → JSON 值），因此本模块
//! **合并写入**：保留其它所有键，只增删 `identity.profile`，绝不覆盖整份文件。

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::model::is_valid_profile_id;
use crate::util::atomic_write;

/// 仓库级设置文件名（位于 `<repo>/.git/`，与 ui-workbench 约定一致）。
pub const REPO_SETTINGS_FILE_NAME: &str = "bosk-settings.json";
/// 仓库显式绑定使用的键（扁平 key 路径，值为 profile id 字符串）。
pub const REPO_IDENTITY_KEY: &str = "identity.profile";

/// 解析仓库 gitdir：支持普通仓库（`.git` 目录）与 worktree（`.git` 文件里的
/// `gitdir: <path>`）。
pub fn git_dir_for_repo(repo_root: &Path) -> PathBuf {
    let dot_git = repo_root.join(".git");
    if dot_git.is_file()
        && let Ok(text) = fs::read_to_string(&dot_git)
        && let Some(rest) = text
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("gitdir:"))
    {
        let target = PathBuf::from(rest.trim());
        return if target.is_absolute() {
            target
        } else {
            repo_root.join(target)
        };
    }
    dot_git
}

/// 仓库级设置文件路径（`<repo>/.git/bosk-settings.json`；worktree 解析实际 gitdir）。
pub fn repo_settings_file(repo_root: &Path) -> PathBuf {
    git_dir_for_repo(repo_root).join(REPO_SETTINGS_FILE_NAME)
}

/// 读取仓库绑定时的问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoBindingIssue {
    /// JSON 损坏或顶层不是对象。
    Corrupt(String),
    /// `identity.profile` 不是字符串。
    InvalidValue(String),
    /// 文件不可读。
    Io(String),
}

impl fmt::Display for RepoBindingIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Corrupt(message) => write!(f, "repo settings JSON corrupt: {message}"),
            Self::InvalidValue(message) => write!(f, "repo identity binding invalid: {message}"),
            Self::Io(message) => write!(f, "repo settings unreadable: {message}"),
        }
    }
}

impl std::error::Error for RepoBindingIssue {}

/// 仓库绑定加载结果（容错：损坏时返回 `None` + 原因，不 panic）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedRepoBinding {
    /// 绑定 profile id；未绑定或文件损坏时为 `None`。
    pub profile_id: Option<String>,
    /// 读取/解析问题；正常或文件不存在时为 `None`。
    pub issue: Option<RepoBindingIssue>,
}

impl LoadedRepoBinding {
    /// 是否发生了回退。
    pub fn recovered(&self) -> bool {
        self.issue.is_some()
    }
}

/// 加载仓库显式绑定：缺失文件视为未绑定（无 issue）；损坏返回 `None` + issue。
pub fn load_repo_binding(repo_root: &Path) -> LoadedRepoBinding {
    let path = repo_settings_file(repo_root);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return LoadedRepoBinding {
                profile_id: None,
                issue: None,
            };
        }
        Err(err) => {
            return LoadedRepoBinding {
                profile_id: None,
                issue: Some(RepoBindingIssue::Io(err.to_string())),
            };
        }
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            return LoadedRepoBinding {
                profile_id: None,
                issue: Some(RepoBindingIssue::Corrupt(err.to_string())),
            };
        }
    };
    let Value::Object(map) = value else {
        return LoadedRepoBinding {
            profile_id: None,
            issue: Some(RepoBindingIssue::Corrupt(
                "expected a JSON object at top level".to_string(),
            )),
        };
    };
    match map.get(REPO_IDENTITY_KEY) {
        None => LoadedRepoBinding {
            profile_id: None,
            issue: None,
        },
        Some(Value::String(id)) => LoadedRepoBinding {
            profile_id: Some(id.clone()),
            issue: None,
        },
        Some(other) => LoadedRepoBinding {
            profile_id: None,
            issue: Some(RepoBindingIssue::InvalidValue(format!(
                "{REPO_IDENTITY_KEY} must be a string, found {other}"
            ))),
        },
    }
}

/// 便捷读取：损坏/未绑定都返回 `None`。
pub fn read_repo_binding(repo_root: &Path) -> Option<String> {
    let loaded = load_repo_binding(repo_root);
    if loaded.issue.is_some() {
        None
    } else {
        loaded.profile_id
    }
}

/// 写仓库绑定时的错误。
#[derive(Debug)]
pub enum RepoBindingError {
    /// 文件 I/O 失败。
    Io(io::Error),
    /// 现有 JSON 损坏或非对象（拒绝覆盖用户数据）。
    InvalidJson { path: PathBuf, message: String },
    /// profile id 不是安全 slug 或为空。
    InvalidProfileId(String),
    /// 目标目录不是 git 仓库（缺少 `.git`）。
    NotARepository(PathBuf),
}

impl fmt::Display for RepoBindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "repo binding I/O error: {err}"),
            Self::InvalidJson { path, message } => {
                write!(f, "refusing to modify {}: {message}", path.display())
            }
            Self::InvalidProfileId(id) => write!(f, "invalid profile id: {id:?}"),
            Self::NotARepository(path) => {
                write!(f, "not a git repository (missing .git): {}", path.display())
            }
        }
    }
}

impl std::error::Error for RepoBindingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for RepoBindingError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// 写入预览：目标文件、将修改的键值、保留的其它键与最终 JSON 内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoBindingPlan {
    /// `bosk-settings.json` 路径。
    pub path: PathBuf,
    /// 修改的键（固定为 [`REPO_IDENTITY_KEY`]）。
    pub key: String,
    /// 写入后的绑定值（`None` = 清除绑定）。
    pub profile_id: Option<String>,
    /// 修改前的绑定值。
    pub previous: Option<String>,
    /// 是否会产生实际修改。
    pub changed: bool,
    /// 是否将新建文件。
    pub file_created: bool,
    /// 保留的其它键（排序后，预览用）。
    pub preserved_keys: Vec<String>,
    /// 写入后的完整 JSON 文本（pretty + 尾换行）。
    pub next_contents: String,
}

fn read_existing_object(path: &Path) -> Result<(Map<String, Value>, bool), RepoBindingError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((Map::new(), true)),
        Err(err) => return Err(RepoBindingError::Io(err)),
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|err| RepoBindingError::InvalidJson {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
    match value {
        Value::Object(map) => Ok((map, false)),
        _ => Err(RepoBindingError::InvalidJson {
            path: path.to_path_buf(),
            message: "expected a JSON object at top level".to_string(),
        }),
    }
}

/// 计算仓库绑定合并写入的预览（只读，不修改文件）。
///
/// `profile_id` 为 `None` 表示清除绑定；其它所有键原样保留。
pub fn plan_repo_binding(
    repo_root: &Path,
    profile_id: Option<&str>,
) -> Result<RepoBindingPlan, RepoBindingError> {
    if !repo_root.join(".git").exists() {
        return Err(RepoBindingError::NotARepository(repo_root.to_path_buf()));
    }
    if let Some(id) = profile_id
        && !is_valid_profile_id(id)
    {
        return Err(RepoBindingError::InvalidProfileId(id.to_string()));
    }
    let path = repo_settings_file(repo_root);
    let (mut map, missing) = read_existing_object(&path)?;
    let previous_value = map.get(REPO_IDENTITY_KEY).cloned();
    let previous = previous_value
        .as_ref()
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut changed = false;
    match profile_id {
        Some(id) => {
            let value_matches = previous.as_deref() == Some(id);
            if !value_matches {
                map.insert(REPO_IDENTITY_KEY.to_string(), Value::String(id.to_string()));
                changed = true;
            }
        }
        None => {
            if map.remove(REPO_IDENTITY_KEY).is_some() {
                changed = true;
            }
        }
    }
    let mut preserved_keys: Vec<String> = map
        .keys()
        .filter(|key| key.as_str() != REPO_IDENTITY_KEY)
        .cloned()
        .collect();
    // 与 `RepoBindingPlan` 文档一致：预览键顺序固定（不依赖 serde_json
    // 是否启用 preserve_order 特性）。
    preserved_keys.sort();
    let next_contents = format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Object(map))
            .map_err(|err| RepoBindingError::Io(io::Error::other(err)))?
    );
    Ok(RepoBindingPlan {
        path,
        key: REPO_IDENTITY_KEY.to_string(),
        profile_id: profile_id.map(str::to_string),
        previous,
        changed,
        file_created: missing && changed,
        preserved_keys,
        next_contents,
    })
}

/// 合并写入仓库显式绑定（`None` = 清除绑定），返回写入预览。
///
/// 现有 `bosk-settings.json` 损坏时拒绝覆盖并返回 [`RepoBindingError::InvalidJson`]。
pub fn write_repo_binding(
    repo_root: &Path,
    profile_id: Option<&str>,
) -> Result<RepoBindingPlan, RepoBindingError> {
    let plan = plan_repo_binding(repo_root, profile_id)?;
    if plan.changed {
        atomic_write(&plan.path, plan.next_contents.as_bytes())?;
    }
    Ok(plan)
}

/// 清除仓库显式绑定（若存在）。
pub fn clear_repo_binding(repo_root: &Path) -> Result<RepoBindingPlan, RepoBindingError> {
    write_repo_binding(repo_root, None)
}

/// 便于预览的键值映射辅助：返回 JSON 顶层除 `identity.profile` 外的键值。
pub fn other_repo_settings(repo_root: &Path) -> Result<BTreeMap<String, Value>, RepoBindingError> {
    let path = repo_settings_file(repo_root);
    let (map, _) = read_existing_object(&path)?;
    Ok(map
        .into_iter()
        .filter(|(key, _)| key != REPO_IDENTITY_KEY)
        .collect())
}
