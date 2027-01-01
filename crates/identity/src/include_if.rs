//! 可选的「同步到 git config」：生成 `~/.config/bosk/identities/<profile>.gitconfig`
//! 与 `~/.gitconfig` 的 `[includeIf "gitdir:<dir>/"]` 块。
//!
//! **默认绝不写用户全局 gitconfig**：只有显式调用 [`apply_include_if_sync`] /
//! [`revert_include_if_sync`] 才会落盘；[`plan_include_if_sync`] 只读并预览将修改的
//! 文件与键值。同步块用 `# >>> bosk identity sync ... >>>` / `# <<< ... <<<` 标记包裹，
//! 只修改/删除自己的块，不碰用户其它内容，可精确 revert。

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::apply::git_overrides;
use crate::model::{IdentityProfile, is_valid_profile_id};
use crate::util::{atomic_write, default_home_dir, path_to_git_slash};

/// 同步预览中的一条键值修改。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSetting {
    /// 将写入的文件。
    pub file: PathBuf,
    /// git config 段名（如 `user`、`core`、`includeIf "gitdir:/.../"`）。
    pub section: String,
    /// 段内键名（如 `name`、`email`、`sshCommand`、`path`）。
    pub key: String,
    /// 逻辑值（未加 git config 引号转义的原始值）。
    pub value: String,
}

/// 同步路径布局：
/// - `home_dir`：`~` 展开基准；
/// - `global_gitconfig`：默认 `~/.gitconfig`，可用 `GIT_CONFIG_GLOBAL` 覆盖（测试隔离用）；
/// - `identities_dir`：默认 `~/.config/bosk/identities`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSyncPaths {
    /// home 目录。
    pub home_dir: PathBuf,
    /// 全局 gitconfig 文件路径。
    pub global_gitconfig: PathBuf,
    /// 生成的 profile gitconfig 目录。
    pub identities_dir: PathBuf,
}

impl GitSyncPaths {
    /// 以 home 目录构造默认布局（`~/.gitconfig` + `~/.config/bosk/identities`）。
    pub fn new(home_dir: impl Into<PathBuf>) -> Self {
        let home_dir = home_dir.into();
        let global_gitconfig = home_dir.join(".gitconfig");
        let identities_dir = home_dir.join(".config").join("bosk").join("identities");
        Self {
            home_dir,
            global_gitconfig,
            identities_dir,
        }
    }

    /// 从环境变量构造：home 取 `HOME`（Windows 回退 `USERPROFILE`）；
    /// 若设置 `GIT_CONFIG_GLOBAL` 则覆盖全局 gitconfig 路径。环境变量缺失返回 `None`。
    pub fn from_env() -> Option<Self> {
        let home = default_home_dir()?;
        let mut paths = Self::new(home);
        if let Some(global) = std::env::var_os("GIT_CONFIG_GLOBAL").filter(|v| !v.is_empty()) {
            paths.global_gitconfig = PathBuf::from(global);
        }
        Some(paths)
    }

    /// 覆盖全局 gitconfig 路径。
    pub fn with_global_gitconfig(mut self, path: impl Into<PathBuf>) -> Self {
        self.global_gitconfig = path.into();
        self
    }

    /// 覆盖 identities 目录。
    pub fn with_identities_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.identities_dir = path.into();
        self
    }

    /// 某 profile 生成的 gitconfig 路径：`<identities_dir>/<profile>.gitconfig`。
    pub fn profile_gitconfig_path(&self, profile_id: &str) -> Result<PathBuf, SyncError> {
        if !is_valid_profile_id(profile_id) {
            return Err(SyncError::InvalidProfileId(profile_id.to_string()));
        }
        Ok(self.identities_dir.join(format!("{profile_id}.gitconfig")))
    }
}

/// 同步/回退错误。
#[derive(Debug)]
pub enum SyncError {
    /// profile id 不是合法 slug（无法安全用作文件名/标记）。
    InvalidProfileId(String),
    /// 路径非法（如相对目录、包含换行）。
    InvalidPath(String),
    /// 全局 gitconfig 中已有不完整的标记块（拒绝覆盖）。
    MalformedGlobalConfig(String),
    /// 文件 I/O 失败。
    Io {
        /// 操作的文件路径。
        path: PathBuf,
        /// 底层错误。
        source: io::Error,
    },
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProfileId(id) => {
                write!(f, "invalid profile id for gitconfig sync: {id:?}")
            }
            Self::InvalidPath(message) => write!(f, "invalid includeIf path: {message}"),
            Self::MalformedGlobalConfig(message) => {
                write!(f, "malformed global gitconfig marker block: {message}")
            }
            Self::Io { path, source } => {
                write!(
                    f,
                    "gitconfig sync I/O error on {}: {source}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for SyncError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// `includeIf` 同步计划（预览将修改的文件与键值；不写盘）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitConfigSyncPlan {
    /// profile id。
    pub profile_id: String,
    /// 归一化后的 gitdir 模式（正斜杠、末尾带 `/`）。
    pub gitdir: String,
    /// 生成的 profile gitconfig 路径。
    pub profile_file: PathBuf,
    /// profile gitconfig 新内容。
    pub profile_file_contents: String,
    /// profile gitconfig 现有内容（不存在为 `None`）。
    pub profile_file_existing: Option<String>,
    /// profile gitconfig 是否将变化。
    pub profile_file_changed: bool,
    /// 全局 gitconfig 路径。
    pub global_gitconfig: PathBuf,
    /// 将写入的完整标记块（含 `[includeIf]` 与 path）。
    pub include_if_block: String,
    /// 全局 gitconfig 现有内容（不存在为 `None`）。
    pub global_gitconfig_existing: Option<String>,
    /// 全局 gitconfig 写入后内容。
    pub global_gitconfig_next: String,
    /// 全局 gitconfig 是否将变化。
    pub global_gitconfig_changed: bool,
    /// 将修改的键值预览列表。
    pub settings: Vec<PlannedSetting>,
    /// 将修改的文件列表（仅包含实际变化的文件）。
    pub files: Vec<PathBuf>,
}

/// `includeIf` 回退计划（预览将修改/删除的文件；不写盘）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitConfigRevertPlan {
    /// profile id。
    pub profile_id: String,
    /// 归一化后的 gitdir 模式。
    pub gitdir: String,
    /// 全局 gitconfig 路径。
    pub global_gitconfig: PathBuf,
    /// 全局 gitconfig 现有内容。
    pub global_gitconfig_existing: Option<String>,
    /// 回退后的全局 gitconfig 内容。
    pub global_gitconfig_next: String,
    /// 全局 gitconfig 是否将变化。
    pub global_gitconfig_changed: bool,
    /// profile gitconfig 路径。
    pub profile_file: PathBuf,
    /// 是否将删除生成的 profile gitconfig（无其它 includeIf 块引用时）。
    pub profile_file_removed: bool,
    /// 将修改/删除的文件列表。
    pub files: Vec<PathBuf>,
}

/// 渲染 `<profile>.gitconfig`：`[user] name/email` + `[core] sshCommand`。
///
/// 空白的 user 字段跳过；未设 `ssh_key` 时省略 `[core]` 段。值按 git config 语法
/// 正确引号/转义（例如含空格或 `\"` 的 sshCommand 会保留内层引号语义）。
pub fn render_profile_gitconfig(profile: &IdentityProfile) -> String {
    let mut out = String::new();
    let mut user_entries = Vec::new();
    if !profile.user_name.trim().is_empty() {
        user_entries.push(("name", profile.user_name.as_str()));
    }
    if !profile.user_email.trim().is_empty() {
        user_entries.push(("email", profile.user_email.as_str()));
    }
    if !user_entries.is_empty() {
        out.push_str("[user]\n");
        for (key, value) in user_entries {
            out.push_str(&format!("\t{key} = {}\n", format_git_config_value(value)));
        }
    }
    if let Some(ssh_command) = profile.ssh_command() {
        out.push_str("[core]\n");
        out.push_str(&format!(
            "\tsshCommand = {}\n",
            format_git_config_value(&ssh_command)
        ));
    }
    out
}

/// 渲染单个 `[includeIf "gitdir:<dir>/"]` 段（尾部带换行）。
///
/// `dir` 会归一为正斜杠并确保末尾 `/`（Windows 路径 `C:\work` → `gitdir:C:/work/`）；
/// 未展开 `~`（需要绝对路径时先展开；[`plan_include_if_sync`] 会用 `home_dir` 展开）。
pub fn render_include_if(gitdir: &Path, profile_gitconfig: &Path) -> String {
    let normalized = normalized_gitdir(gitdir);
    render_include_if_gitdir(&normalized, profile_gitconfig)
}

fn normalized_gitdir(gitdir: &Path) -> String {
    let mut slash = path_to_git_slash(gitdir);
    if !slash.ends_with('/') {
        slash.push('/');
    }
    slash
}

fn render_include_if_gitdir(gitdir: &str, profile_gitconfig: &Path) -> String {
    let header = format!("includeIf \"gitdir:{}\"", escape_git_subsection(gitdir));
    let path_value = format_git_config_value(&path_to_git_slash(profile_gitconfig));
    format!("[{header}]\n\tpath = {path_value}\n")
}

fn format_git_config_value(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let needs_quotes = value.is_empty()
        || chars.first().is_some_and(|ch| ch.is_whitespace())
        || chars.last().is_some_and(|ch| ch.is_whitespace())
        || value
            .chars()
            .any(|ch| matches!(ch, '#' | ';' | '"' | '\\') || ch.is_control());
    if !needs_quotes {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn escape_git_subsection(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

fn sync_markers(profile_id: &str, gitdir: &str) -> (String, String) {
    (
        format!("# >>> bosk identity sync profile={profile_id} gitdir={gitdir} >>>"),
        format!("# <<< bosk identity sync profile={profile_id} gitdir={gitdir} <<<"),
    )
}

fn build_sync_block(profile_id: &str, gitdir: &str, profile_file: &Path) -> String {
    let (begin, end) = sync_markers(profile_id, gitdir);
    let include = render_include_if_gitdir(gitdir, profile_file);
    format!("{begin}\n{include}{end}\n")
}

fn resolve_sync_gitdir(gitdir: &Path, home_dir: &Path) -> Result<String, SyncError> {
    let text = gitdir.to_string_lossy();
    let absolute = if text == "~" {
        home_dir.to_path_buf()
    } else if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        home_dir.join(rest)
    } else if gitdir.is_absolute() {
        gitdir.to_path_buf()
    } else {
        return Err(SyncError::InvalidPath(format!(
            "includeIf gitdir must be absolute or start with ~: {}",
            gitdir.display()
        )));
    };
    let normalized = normalized_gitdir(&absolute);
    if normalized.contains(['\n', '\r']) {
        return Err(SyncError::InvalidPath(
            "gitdir must not contain newline characters".to_string(),
        ));
    }
    Ok(normalized)
}

fn read_optional(path: &Path) -> Result<Option<String>, SyncError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(SyncError::Io {
            path: path.to_path_buf(),
            source: err,
        }),
    }
}

fn write_file(path: &Path, contents: &str) -> Result<(), SyncError> {
    atomic_write(path, contents.as_bytes()).map_err(|source| SyncError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn block_end_after(existing: &str, marker_end: usize) -> usize {
    if existing[marker_end..].starts_with("\r\n") {
        marker_end + 2
    } else if existing[marker_end..].starts_with('\n') {
        marker_end + 1
    } else {
        marker_end
    }
}

fn replace_marker_block(
    existing: &str,
    begin: &str,
    end: &str,
    new_block: &str,
) -> Result<Option<String>, SyncError> {
    let Some(start) = existing.find(begin) else {
        return Ok(None);
    };
    let Some(end_relative) = existing[start..].find(end) else {
        return Err(SyncError::MalformedGlobalConfig(format!(
            "begin marker without matching end marker: {begin}"
        )));
    };
    let block_end = block_end_after(existing, start + end_relative + end.len());
    let mut next = String::with_capacity(existing.len() + new_block.len());
    next.push_str(&existing[..start]);
    next.push_str(new_block);
    next.push_str(&existing[block_end..]);
    Ok(Some(next))
}

fn remove_marker_block(
    existing: &str,
    begin: &str,
    end: &str,
) -> Result<(String, bool), SyncError> {
    let Some(start) = existing.find(begin) else {
        return Ok((existing.to_string(), false));
    };
    let Some(end_relative) = existing[start..].find(end) else {
        return Err(SyncError::MalformedGlobalConfig(format!(
            "begin marker without matching end marker: {begin}"
        )));
    };
    let block_end = block_end_after(existing, start + end_relative + end.len());
    let prefix = &existing[..start];
    let suffix = &existing[block_end..];
    let cleaned_prefix = if prefix.ends_with("\n\n") {
        &prefix[..prefix.len() - 1]
    } else if prefix.ends_with("\r\n\r\n") {
        &prefix[..prefix.len() - 2]
    } else {
        prefix
    };
    Ok((format!("{cleaned_prefix}{suffix}"), true))
}

fn append_block(existing: &str, block: &str) -> String {
    if existing.is_empty() {
        return block.to_string();
    }
    let mut next = String::with_capacity(existing.len() + block.len() + 2);
    next.push_str(existing);
    if !next.ends_with('\n') {
        next.push('\n');
    }
    next.push('\n');
    next.push_str(block);
    next
}

/// 计算 `includeIf` 同步计划（只读；预览将修改的文件与键值）。
pub fn plan_include_if_sync(
    profile: &IdentityProfile,
    dir: &Path,
    paths: &GitSyncPaths,
) -> Result<GitConfigSyncPlan, SyncError> {
    if !is_valid_profile_id(&profile.id) {
        return Err(SyncError::InvalidProfileId(profile.id.clone()));
    }
    let gitdir = resolve_sync_gitdir(dir, &paths.home_dir)?;
    let profile_file = paths.profile_gitconfig_path(&profile.id)?;
    let profile_file_contents = render_profile_gitconfig(profile);
    let profile_file_existing = read_optional(&profile_file)?;
    let profile_file_changed =
        profile_file_existing.as_deref() != Some(profile_file_contents.as_str());

    let global_existing = read_optional(&paths.global_gitconfig)?;
    let existing_text = global_existing.clone().unwrap_or_default();
    let (begin, end) = sync_markers(&profile.id, &gitdir);
    let include_if_block = build_sync_block(&profile.id, &gitdir, &profile_file);
    let global_next = match replace_marker_block(&existing_text, &begin, &end, &include_if_block)? {
        Some(replaced) => replaced,
        None => append_block(&existing_text, &include_if_block),
    };
    let global_gitconfig_changed = global_existing.as_deref() != Some(global_next.as_str());

    let mut settings = Vec::new();
    for (full_key, value) in git_overrides(profile) {
        if let Some((section, key)) = full_key.split_once('.') {
            settings.push(PlannedSetting {
                file: profile_file.clone(),
                section: section.to_string(),
                key: key.to_string(),
                value,
            });
        }
    }
    settings.push(PlannedSetting {
        file: paths.global_gitconfig.clone(),
        section: format!("includeIf \"gitdir:{gitdir}\""),
        key: "path".to_string(),
        value: path_to_git_slash(&profile_file),
    });

    let mut files = Vec::new();
    if profile_file_changed {
        files.push(profile_file.clone());
    }
    if global_gitconfig_changed {
        files.push(paths.global_gitconfig.clone());
    }

    Ok(GitConfigSyncPlan {
        profile_id: profile.id.clone(),
        gitdir,
        profile_file,
        profile_file_contents,
        profile_file_existing,
        profile_file_changed,
        global_gitconfig: paths.global_gitconfig.clone(),
        include_if_block,
        global_gitconfig_existing: global_existing,
        global_gitconfig_next: global_next,
        global_gitconfig_changed,
        settings,
        files,
    })
}

/// 显式应用 `includeIf` 同步：写 `<identities_dir>/<profile>.gitconfig` 与全局
/// gitconfig 的标记块。默认流程不会调用本函数。
pub fn apply_include_if_sync(
    profile: &IdentityProfile,
    dir: &Path,
    paths: &GitSyncPaths,
) -> Result<GitConfigSyncPlan, SyncError> {
    let plan = plan_include_if_sync(profile, dir, paths)?;
    if plan.profile_file_changed {
        write_file(&plan.profile_file, &plan.profile_file_contents)?;
    }
    if plan.global_gitconfig_changed {
        write_file(&plan.global_gitconfig, &plan.global_gitconfig_next)?;
    }
    Ok(plan)
}

/// 计算 `includeIf` 回退计划（只读）：移除标记块；若没有其它块引用该 profile
/// 则预览删除生成的 profile gitconfig。
pub fn plan_include_if_revert(
    profile_id: &str,
    dir: &Path,
    paths: &GitSyncPaths,
) -> Result<GitConfigRevertPlan, SyncError> {
    if !is_valid_profile_id(profile_id) {
        return Err(SyncError::InvalidProfileId(profile_id.to_string()));
    }
    let gitdir = resolve_sync_gitdir(dir, &paths.home_dir)?;
    let profile_file = paths.profile_gitconfig_path(profile_id)?;
    let global_existing = read_optional(&paths.global_gitconfig)?;
    let (begin, end) = sync_markers(profile_id, &gitdir);
    let (global_next, global_gitconfig_changed) = match &global_existing {
        Some(existing) => remove_marker_block(existing, &begin, &end)?,
        None => (String::new(), false),
    };
    let marker_prefix = format!("# >>> bosk identity sync profile={profile_id} gitdir=");
    let still_referenced = global_next.contains(&marker_prefix);
    let profile_file_exists = profile_file.exists();
    let profile_file_removed = !still_referenced && profile_file_exists;

    let mut files = Vec::new();
    if global_gitconfig_changed {
        files.push(paths.global_gitconfig.clone());
    }
    if profile_file_removed {
        files.push(profile_file.clone());
    }

    Ok(GitConfigRevertPlan {
        profile_id: profile_id.to_string(),
        gitdir,
        global_gitconfig: paths.global_gitconfig.clone(),
        global_gitconfig_existing: global_existing,
        global_gitconfig_next: global_next,
        global_gitconfig_changed,
        profile_file,
        profile_file_removed,
        files,
    })
}

/// 显式回退 `includeIf` 同步：移除标记块并按需删除生成的 profile gitconfig。
pub fn revert_include_if_sync(
    profile_id: &str,
    dir: &Path,
    paths: &GitSyncPaths,
) -> Result<GitConfigRevertPlan, SyncError> {
    let plan = plan_include_if_revert(profile_id, dir, paths)?;
    if plan.global_gitconfig_changed {
        write_file(&plan.global_gitconfig, &plan.global_gitconfig_next)?;
    }
    if plan.profile_file_removed {
        match fs::remove_file(&plan.profile_file) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(SyncError::Io {
                    path: plan.profile_file.clone(),
                    source,
                });
            }
        }
    }
    Ok(plan)
}
