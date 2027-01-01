//! 身份解析：按优先级高 → 低得出 `ResolvedIdentity { profile, source }`。
//!
//! 优先级：
//! 1. 仓库显式绑定（`<repo>/.git/bosk-settings.json` 的 `identity.profile`）；
//! 2. 目录规则（`dir_rules`，glob 匹配仓库路径）；
//! 3. remote URL 规则（`remote_rules`，匹配仓库任一 remote URL）；
//! 4. 默认 profile（`default_profile`）。
//!
//! 多条目录规则 / remote 规则同时命中时的确定性规则（见 [`crate::glob::more_specific`]）：
//! 1. 第一个通配符之前的字面前缀更长者胜出；
//! 2. 字面字符总数更多者胜出；
//! 3. 通配符字符数更少者胜出（`*` 比 `**` 更具体）；
//! 4. 仍相同则配置列表中靠前者（索引更小）胜出。
//!
//! 规则或显式绑定指向不存在的 profile 时忽略该绑定并继续向下匹配；
//! 完全未配置 / 无任何命中且无默认 profile 时返回 `None`。

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::IdentityConfig;
use crate::glob::{glob_match, more_specific};
use crate::model::IdentityProfile;
use crate::repo_binding::load_repo_binding;
use crate::util::{default_home_dir, expand_fs_pattern, normalize_fs_path};

/// 解析来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveSource {
    /// 仓库显式绑定。
    RepoExplicit,
    /// 目录规则。
    DirRule,
    /// remote URL 规则。
    RemoteRule,
    /// 默认 profile。
    Default,
}

impl ResolveSource {
    /// 可读标识（与 JSON/UI 展示约定一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RepoExplicit => "repo_explicit",
            Self::DirRule => "dir_rule",
            Self::RemoteRule => "remote_rule",
            Self::Default => "default",
        }
    }
}

/// 生效身份 + 来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedIdentity {
    /// 生效 profile（克隆副本）。
    pub profile: IdentityProfile,
    /// 命中来源。
    pub source: ResolveSource,
}

/// 解析输入上下文。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolveContext {
    /// 仓库根路径。
    pub repo_path: PathBuf,
    /// 仓库的 remote URL 列表（任一命中即可）。
    pub remote_urls: Vec<String>,
    /// 仓库显式绑定的 profile id。
    pub explicit_profile: Option<String>,
    /// 覆盖 home 目录（用于 `~/...` 规则展开；`None` 时取环境变量）。
    pub home_dir: Option<PathBuf>,
}

impl ResolveContext {
    /// 以仓库路径创建上下文。
    pub fn new(repo_path: impl Into<PathBuf>) -> Self {
        Self {
            repo_path: repo_path.into(),
            ..Self::default()
        }
    }

    /// 设置 remote URL 列表。
    pub fn with_remote_urls<I, S>(mut self, urls: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.remote_urls = urls.into_iter().map(Into::into).collect();
        self
    }

    /// 设置仓库显式绑定。
    pub fn with_explicit_profile(mut self, profile_id: impl Into<String>) -> Self {
        self.explicit_profile = Some(profile_id.into());
        self
    }

    /// 覆盖 home 目录。
    pub fn with_home_dir(mut self, home_dir: impl Into<PathBuf>) -> Self {
        self.home_dir = Some(home_dir.into());
        self
    }
}

impl IdentityConfig {
    /// 解析仓库生效身份；无任何绑定/默认返回 `None`。
    pub fn resolve(&self, context: &ResolveContext) -> Option<ResolvedIdentity> {
        // 1. 仓库显式绑定。
        if let Some(profile_id) = context.explicit_profile.as_deref()
            && let Some(profile) = self.profile_by_id(profile_id)
        {
            return Some(ResolvedIdentity {
                profile: profile.clone(),
                source: ResolveSource::RepoExplicit,
            });
        }

        let home = context.home_dir.clone().or_else(default_home_dir);

        // 2. 目录规则。
        if let Some(profile_id) = self.match_dir_rule(&context.repo_path, home.as_deref())
            && let Some(profile) = self.profile_by_id(&profile_id)
        {
            return Some(ResolvedIdentity {
                profile: profile.clone(),
                source: ResolveSource::DirRule,
            });
        }

        // 3. remote URL 规则。
        if let Some(profile_id) = self.match_remote_rule(&context.remote_urls)
            && let Some(profile) = self.profile_by_id(&profile_id)
        {
            return Some(ResolvedIdentity {
                profile: profile.clone(),
                source: ResolveSource::RemoteRule,
            });
        }

        // 4. 默认 profile。
        if let Some(profile_id) = self.default_profile.as_deref()
            && let Some(profile) = self.profile_by_id(profile_id)
        {
            return Some(ResolvedIdentity {
                profile: profile.clone(),
                source: ResolveSource::Default,
            });
        }

        None
    }

    /// 面向真实仓库解析：读取 `.git/bosk-settings.json` 的显式绑定，经 `git config`
    /// 收集全部 remote URL，再做 [`Self::resolve`]。
    pub fn resolve_for_repo(&self, repo_root: &Path) -> io::Result<Option<ResolvedIdentity>> {
        let loaded_binding = load_repo_binding(repo_root);
        let explicit_profile = if loaded_binding.issue.is_none() {
            loaded_binding.profile_id
        } else {
            None
        };
        let remote_urls = collect_remote_urls(repo_root)?;
        let context = ResolveContext {
            repo_path: repo_root.to_path_buf(),
            remote_urls,
            explicit_profile,
            home_dir: default_home_dir(),
        };
        Ok(self.resolve(&context))
    }

    fn match_dir_rule(&self, repo_path: &Path, home: Option<&Path>) -> Option<String> {
        let normalized_path = normalize_fs_path(repo_path);
        let mut best: Option<(&str, usize, &str)> = None;
        for (index, rule) in self.dir_rules.iter().enumerate() {
            if self.profile_by_id(&rule.profile).is_none() {
                continue;
            }
            let Some(expanded) = expand_fs_pattern(&rule.pattern, home) else {
                continue;
            };
            if !glob_match(&expanded, &normalized_path) {
                continue;
            }
            let better = match best {
                None => true,
                Some((best_pattern, best_index, _)) => {
                    more_specific(&rule.pattern, index, best_pattern, best_index)
                }
            };
            if better {
                best = Some((&rule.pattern, index, &rule.profile));
            }
        }
        best.map(|(_, _, profile)| profile.to_string())
    }

    fn match_remote_rule(&self, remote_urls: &[String]) -> Option<String> {
        let mut best: Option<(&str, usize, &str)> = None;
        for (index, rule) in self.remote_rules.iter().enumerate() {
            if self.profile_by_id(&rule.profile).is_none() {
                continue;
            }
            let matched = remote_urls
                .iter()
                .any(|url| glob_match(&rule.pattern, url.trim()));
            if !matched {
                continue;
            }
            let better = match best {
                None => true,
                Some((best_pattern, best_index, _)) => {
                    more_specific(&rule.pattern, index, best_pattern, best_index)
                }
            };
            if better {
                best = Some((&rule.pattern, index, &rule.profile));
            }
        }
        best.map(|(_, _, profile)| profile.to_string())
    }
}

/// 收集仓库所有 remote URL（`git -C <repo> config --get-regexp '^remote\..*\.url$'`）。
///
/// 无 remote 返回空列表；不是 git 仓库 / git 不可用返回 I/O 错误。
pub fn collect_remote_urls(repo_root: &Path) -> io::Result<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["config", "--get-regexp", r"^remote\..*\.url$"])
        .output()?;
    if !output.status.success() {
        if output.status.code() == Some(1) {
            return Ok(Vec::new());
        }
        return Err(io::Error::other(format!(
            "git config --get-regexp remotes failed in {}: {}",
            repo_root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut urls = Vec::new();
    for line in stdout.lines() {
        if let Some((_key, value)) = line.split_once(' ') {
            let value = value.trim();
            if !value.is_empty() {
                urls.push(value.to_string());
            }
        }
    }
    Ok(urls)
}
