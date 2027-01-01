//! Bosk 多身份与仓库级配置核心（docs/plan.md §10.16，GitHub issue #70）。
//!
//! 纯逻辑 crate，无 UI / GPUI 依赖；UI 部分（Preferences → Identities、仓库设置 →
//! Identity、标签显示）拆为后续独立 issue。
//!
//! # 模型与绑定
//! - [`IdentityProfile`]：`id` / `name` / `user_name` / `user_email` / `signing` /
//!   `ssh_key`（只存路径）/ `host_account` / `credential_account`（占位）。
//!   不保存私钥内容或 passphrase。
//! - [`IdentityConfig`] 持久化到 `<state-dir>/identities.json`（[`IdentityStore`]）。
//!   仓库显式绑定存 `<repo>/.git/bosk-settings.json` 的 `identity.profile` 键
//!   （[`repo_binding`]，合并写入，不破坏其它键）。
//! - 解析优先级（高 → 低）：仓库显式绑定 → 目录规则 → remote URL 规则 → 默认
//!   profile；输出 [`ResolvedIdentity`] 与 [`ResolveSource`]；无配置返回 `None`。
//!   多条规则命中的确定性排序见 [`resolve`] 模块文档。
//!
//! # 应用方式
//! - app 内部 git 子进程：[`git_overrides`]（`-c` 对）、[`git_override_args`]、
//!   [`git_environment`]（`GIT_AUTHOR_*` / `GIT_COMMITTER_*` / `GIT_SSH_COMMAND`），
//!   只影响本 app，不写用户配置。
//! - SSH key：[`ssh_command_for`] 生成 `ssh -i <key> -o IdentitiesOnly=yes`
//!   （路径按需加引号；未设返回 `None`）；[`check_ssh_key`] 检查存在性与权限
//!   （Unix 检查 600/700，Windows 跳过并注明）。
//! - 显式同步（非默认）：[`render_profile_gitconfig`] / [`render_include_if`]，
//!   [`plan_include_if_sync`] 预览文件与键值，[`apply_include_if_sync`] 写入
//!   `~/.config/bosk/identities/<profile>.gitconfig` 与 `~/.gitconfig` 的
//!   `[includeIf "gitdir:..."]` 块，[`revert_include_if_sync`] 回退。
//! - repo-local helper：[`plan_repo_local_sync`] / [`apply_repo_local_sync`]
//!   （`git config --local` argv 数组，写前返回计划）。
//!
//! # 安全
//! identities / settings JSON 只含 key 路径，不含私钥内容 / passphrase；
//! 全局 gitconfig 只在显式调用 apply 时修改，且只动自己标记的块。

pub mod apply;
pub mod config;
pub mod glob;
pub mod include_if;
pub mod model;
pub mod repo_binding;
pub mod resolve;
pub mod ssh;
pub mod util;

pub use apply::{
    RepoLocalSettingPlan, RepoLocalSyncPlan, apply_repo_local_sync, git_environment,
    git_override_args, git_overrides, plan_repo_local_sync,
};
pub use config::{
    CONFIG_VERSION, ConfigLoadIssue, DirRule, IDENTITIES_FILE_NAME, IdentityConfig, IdentityStore,
    LoadedIdentityConfig, RemoteRule,
};
pub use include_if::{
    GitConfigRevertPlan, GitConfigSyncPlan, GitSyncPaths, PlannedSetting, SyncError,
    apply_include_if_sync, plan_include_if_revert, plan_include_if_sync, render_include_if,
    render_profile_gitconfig, revert_include_if_sync,
};
pub use model::{HostAccount, IdentityProfile, SigningConfig, SigningFormat, is_valid_profile_id};
pub use repo_binding::{
    LoadedRepoBinding, REPO_IDENTITY_KEY, REPO_SETTINGS_FILE_NAME, RepoBindingError,
    RepoBindingIssue, RepoBindingPlan, clear_repo_binding, git_dir_for_repo, load_repo_binding,
    other_repo_settings, plan_repo_binding, read_repo_binding, repo_settings_file,
    write_repo_binding,
};
pub use resolve::{ResolveContext, ResolveSource, ResolvedIdentity, collect_remote_urls};
pub use ssh::{
    SshKeyCheck, SshKeyIssue, WINDOWS_PERMISSION_SKIP_NOTE, check_ssh_key, ssh_command_for,
};
pub use util::{default_home_dir, default_state_dir};
