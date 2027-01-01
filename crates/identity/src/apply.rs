//! 应用方式：app 内部 git 子进程注入、repo-local 同步 helper。

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::model::IdentityProfile;

/// 生成 `git -c` 用的配置覆盖对 `(key, value)`：
/// `("user.name", ...)`、`("user.email", ...)`、`("core.sshCommand", ...)`。
///
/// 空白的 user 字段会被跳过；未设 `ssh_key` 时没有 `core.sshCommand`。
/// 这些覆盖只影响本 app 启动的 git 子进程，不写任何用户配置文件。
pub fn git_overrides(profile: &IdentityProfile) -> Vec<(String, String)> {
    let mut overrides = Vec::new();
    if !profile.user_name.trim().is_empty() {
        overrides.push(("user.name".to_string(), profile.user_name.clone()));
    }
    if !profile.user_email.trim().is_empty() {
        overrides.push(("user.email".to_string(), profile.user_email.clone()));
    }
    if let Some(ssh_command) = profile.ssh_command() {
        overrides.push(("core.sshCommand".to_string(), ssh_command));
    }
    overrides
}

/// 把 [`git_overrides`] 展开为可直接追加到 `git` 参数表的 `-c` 数组：
/// `["-c", "user.name=...", "-c", "user.email=...", ...]`。
pub fn git_override_args(profile: &IdentityProfile) -> Vec<String> {
    let mut args = Vec::new();
    for (key, value) in git_overrides(profile) {
        args.push("-c".to_string());
        args.push(format!("{key}={value}"));
    }
    args
}

/// 生成 app 内部 git 子进程的环境变量集合：
/// `GIT_AUTHOR_NAME` / `GIT_AUTHOR_EMAIL` / `GIT_COMMITTER_NAME` /
/// `GIT_COMMITTER_EMAIL` / `GIT_SSH_COMMAND`。
pub fn git_environment(profile: &IdentityProfile) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if !profile.user_name.trim().is_empty() {
        env.insert("GIT_AUTHOR_NAME".to_string(), profile.user_name.clone());
        env.insert("GIT_COMMITTER_NAME".to_string(), profile.user_name.clone());
    }
    if !profile.user_email.trim().is_empty() {
        env.insert("GIT_AUTHOR_EMAIL".to_string(), profile.user_email.clone());
        env.insert(
            "GIT_COMMITTER_EMAIL".to_string(),
            profile.user_email.clone(),
        );
    }
    if let Some(ssh_command) = profile.ssh_command() {
        env.insert("GIT_SSH_COMMAND".to_string(), ssh_command);
    }
    env
}

impl IdentityProfile {
    /// 见 [`git_overrides`]。
    pub fn git_overrides(&self) -> Vec<(String, String)> {
        git_overrides(self)
    }

    /// 见 [`git_override_args`]。
    pub fn git_override_args(&self) -> Vec<String> {
        git_override_args(self)
    }

    /// 见 [`git_environment`]。
    pub fn git_environment(&self) -> BTreeMap<String, String> {
        git_environment(self)
    }
}

/// repo-local 同步预览中的单条设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoLocalSettingPlan {
    /// git config 键（`user.name` / `user.email` / `core.sshCommand`）。
    pub key: String,
    /// 当前 `.git/config` 中的值（未设置为 `None`）。
    pub previous: Option<String>,
    /// 将写入的值。
    pub value: String,
    /// 是否与当前值不同（`false` 时 apply 不执行该条）。
    pub changed: bool,
    /// 将执行的完整 argv 数组（含 `git` 可执行文件名）。
    pub argv: Vec<String>,
}

/// repo-local 同步计划（写前预览）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoLocalSyncPlan {
    /// 目标仓库根路径。
    pub repo_root: PathBuf,
    /// 将写入的本地设置列表。
    pub settings: Vec<RepoLocalSettingPlan>,
}

impl RepoLocalSyncPlan {
    /// 是否存在需要执行的改动。
    pub fn changed(&self) -> bool {
        self.settings.iter().any(|setting| setting.changed)
    }
}

fn read_local_config(repo_root: &Path, key: &str) -> io::Result<Option<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["config", "--local", "--get", key])
        .output()?;
    if output.status.success() {
        let mut value = String::from_utf8_lossy(&output.stdout).into_owned();
        while value.ends_with(['\r', '\n']) {
            value.pop();
        }
        Ok(Some(value))
    } else if output.status.code() == Some(1) {
        Ok(None)
    } else {
        Err(io::Error::other(format!(
            "git config --local --get {key} failed in {}: {}",
            repo_root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// 计算 repo-local 同步计划（只读）：生成 `git config --local` 的 argv 数组与当前值。
pub fn plan_repo_local_sync(
    profile: &IdentityProfile,
    repo_root: &Path,
) -> io::Result<RepoLocalSyncPlan> {
    let repo_root_text = repo_root.to_string_lossy().into_owned();
    let mut settings = Vec::new();
    for (key, value) in git_overrides(profile) {
        let previous = read_local_config(repo_root, &key)?;
        let changed = previous.as_deref() != Some(value.as_str());
        let argv = vec![
            "git".to_string(),
            "-C".to_string(),
            repo_root_text.clone(),
            "config".to_string(),
            "--local".to_string(),
            key.clone(),
            value.clone(),
        ];
        settings.push(RepoLocalSettingPlan {
            key,
            previous,
            value,
            changed,
            argv,
        });
    }
    Ok(RepoLocalSyncPlan {
        repo_root: repo_root.to_path_buf(),
        settings,
    })
}

/// 显式执行 repo-local 同步（写入 `.git/config`），返回写入前的计划。
///
/// 只执行 argv 数组，不经 shell；无改动的条目不会执行。
pub fn apply_repo_local_sync(
    profile: &IdentityProfile,
    repo_root: &Path,
) -> io::Result<RepoLocalSyncPlan> {
    let plan = plan_repo_local_sync(profile, repo_root)?;
    for setting in plan.settings.iter().filter(|setting| setting.changed) {
        let Some((program, args)) = setting.argv.split_first() else {
            continue;
        };
        let output = Command::new(program).args(args).output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "git config --local failed for {}: {}",
                setting.key,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    Ok(plan)
}
