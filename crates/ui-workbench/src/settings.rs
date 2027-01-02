//! 分层配置存储（issue #63 / docs/plan.md §10.13，需求⑪）。
//!
//! # 存储分层（优先级从低到高）
//!
//! 1. 内置默认：[`Settings::default()`]（类型化模型，serde JSON schema）；
//! 2. 用户设置：`<state-dir>/settings.json`（扁平 key 路径 → JSON 值）；
//! 3. 仓库级覆盖：`<repo>/.git/bosk-settings.json`（Bosk 专属项；仅存
//!    [`repo_scoped_keys`] 列出的键）。
//!
//! 合并语义：按 key 路径逐键覆盖，仓库级 > 用户 > 默认；未出现的键继承
//! 下层值（[`SettingsStore::resolve`] 输出完整类型化视图）。
//!
//! # 安全红线
//!
//! 敏感值（API key / token / password / secret / credential）绝不写入
//! JSON 层：[`SettingsStore::set_user`] / [`set_repo`] 直接拒绝（见
//! [`is_secret_key`]）；导出路径使用 [`redact_secrets`] 脱敏。API key
//! 读写经 `ai-resolver::CredentialStore`（生产为 OS keychain，service
//! `bosk.ai-resolver`），设置 JSON 最多只存非机密的 keychain 引用名
//! （`ai.key_ref`）与 provider 元数据。
//!
//! # git config 兼容项
//!
//! `user.name` / `user.email` 等与 git config 语义重合的键存入 Bosk 设置
//! 层，git config 的读写经 [`GitConfigBackend`]（默认实现
//! [`GitConfigCli`] spawn `git config`，测试可用临时
//! `GIT_CONFIG_GLOBAL` 隔离真实全局配置）。本版设置面板只存值，不自动
//! 同步写 `~/.gitconfig`；同步接入在后续 issue 落地。

use std::{
    collections::BTreeMap,
    fmt, fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use serde::{Deserialize, Serialize};

/// 设置 JSON 文件名（位于 `<state-dir>/`）。
pub const SETTINGS_FILE_NAME: &str = "settings.json";
/// 仓库级覆盖文件名（位于 `<repo>/.git/`）。
pub const REPO_SETTINGS_FILE_NAME: &str = "bosk-settings.json";

/// 敏感键名提示词（大小写不敏感，按 key 路径最后一段匹配）。
pub const SECRET_KEY_HINTS: [&str; 6] = [
    "token",
    "api_key",
    "apikey",
    "secret",
    "password",
    "credential",
];

/// 导出/分享设置时的脱敏提示文案（面板 Advanced 页引用）。
pub const EXPORT_SANITIZATION_NOTE: &str = "导出设置不包含任何密钥：API key / token 只存 OS keychain，绝不写入 JSON；\
     导出前还会按敏感键名单二次过滤。";

/// 扁平层：key 路径（`group.item`）→ JSON 值。只存显式设置过的键。
pub type LayerMap = BTreeMap<String, serde_json::Value>;

// ---------------------------------------------------------------------------
// 冻结的 key 路径（v1.0 P1 首批设置项）
// ---------------------------------------------------------------------------

/// 冻结的设置 key 路径（serde JSON schema 契约，改名即断持久化）。
pub mod keys {
    pub const AUTO_FETCH_INTERVAL: &str = "general.auto_fetch_interval_minutes";
    pub const AUTO_PRUNE: &str = "general.auto_prune";
    pub const DEFAULT_BRANCH_NAME: &str = "general.default_branch_name";
    pub const DEFAULT_CLONE_DIR: &str = "general.default_clone_dir";
    pub const REMEMBER_TABS: &str = "general.remember_tabs";
    pub const DELETE_ORIG_FILES: &str = "general.delete_orig_files";
    pub const INITIAL_COMMIT_COUNT: &str = "general.initial_commit_count";
    pub const LAZY_LOAD_HISTORY: &str = "general.lazy_load_history";
    pub const WINDOWS_LONGPATHS: &str = "general.windows_longpaths";
    pub const WINDOWS_AUTOCRLF: &str = "general.windows_autocrlf";

    pub const GIT_USER_NAME: &str = "git.user_name";
    pub const GIT_USER_EMAIL: &str = "git.user_email";
    pub const GIT_COMMIT_SIGNING_ENABLED: &str = "git.commit_signing_enabled";
    pub const GIT_COMMIT_SIGNING_FORMAT: &str = "git.commit_signing_format";
    pub const GIT_COMMIT_SIGNING_KEY: &str = "git.commit_signing_key";
    pub const GIT_EXECUTABLE_PATH: &str = "git.executable_path";
    pub const GIT_CUSTOM_ENV_VARS: &str = "git.custom_env_vars";

    // Commit Signing（issue #105 / docs/plan.md §10.15）：Bosk 设置层的签名
    // 表单值；真正写 git config 必须经 Commit Signing 页的 plan → 显式 apply。
    pub const SIGNING_FORMAT: &str = "signing.format";
    pub const SIGNING_KEY: &str = "signing.signing_key";
    pub const SIGNING_GPG_PROGRAM: &str = "signing.gpg_program";
    pub const SIGNING_SSH_PROGRAM: &str = "signing.ssh_program";
    pub const SIGNING_ALLOWED_SIGNERS_FILE: &str = "signing.allowed_signers_file";
    pub const SIGNING_SIGN_COMMITS: &str = "signing.sign_commits";
    pub const SIGNING_SIGN_TAGS: &str = "signing.sign_tags";

    pub const EXTERNAL_EDITOR: &str = "external.editor";
    pub const EXTERNAL_DIFF_TOOL: &str = "external.diff_tool";
    pub const EXTERNAL_DIFF_ARGS: &str = "external.diff_args";
    pub const EXTERNAL_MERGE_TOOL: &str = "external.merge_tool";
    pub const EXTERNAL_MERGE_ARGS: &str = "external.merge_args";
    pub const EXTERNAL_TERMINAL: &str = "external.terminal";
    pub const EXTERNAL_CUSTOM_COMMANDS: &str = "external.custom_commands";

    pub const APPEARANCE_THEME: &str = "appearance.theme";
    pub const APPEARANCE_DATE_FORMAT: &str = "appearance.date_format";
    pub const APPEARANCE_DIFF_FONT_SIZE: &str = "appearance.diff_font_size";
    pub const APPEARANCE_DIFF_TAB_WIDTH: &str = "appearance.diff_tab_width";
    pub const APPEARANCE_DIFF_WORD_WRAP: &str = "appearance.diff_word_wrap";
    pub const APPEARANCE_DIFF_LINE_NUMBERS: &str = "appearance.diff_line_numbers";
    pub const APPEARANCE_DIFF_SYNTAX_HIGHLIGHTING: &str = "appearance.diff_syntax_highlighting";
    pub const APPEARANCE_DIFF_VIEW_MODE: &str = "appearance.diff_view_mode";
    pub const APPEARANCE_COMMIT_MESSAGE_RULER: &str = "appearance.commit_message_ruler";

    // Accounts & Profiles（issue #65）：只存 GitHub 账号元数据，绝不存 token。
    pub const GITHUB_HOST: &str = "accounts.github_host";
    pub const GITHUB_LOGIN: &str = "accounts.github_login";
    pub const GITHUB_AUTH_METHOD: &str = "accounts.github_auth_method";
    pub const GITHUB_CLIENT_ID: &str = "accounts.github_client_id";

    // Identities（issue #92 / docs/plan.md §10.16）：显式「同步到 git config」
    // 开关；默认 false（未写入键即关闭），关闭时绝不写任何 git config。
    pub const IDENTITY_SYNC_ENABLED: &str = "identity.sync_enabled";

    // AI 冲突合并（issue #133 / docs/plan.md §10.6）：只存 provider 元数据、
    // 非机密 keychain 引用名（key_ref）与脱敏规则开关，绝不存 API key 明文。
    // 注意：`ai.key_ref` / `redact_*` 最后一段刻意避开 `SECRET_KEY_HINTS`
    // （`token`/`api_key` 等子串会触发 is_secret_key 拒绝写 JSON）。
    pub const AI_PROVIDER_KIND: &str = "ai.provider_kind";
    pub const AI_BASE_URL: &str = "ai.base_url";
    pub const AI_MODEL: &str = "ai.model";
    pub const AI_KEY_REF: &str = "ai.key_ref";
    pub const AI_CONTEXT_LINES: &str = "ai.context_lines";
    pub const AI_REDACT_BUILTIN_PREFIXES: &str = "ai.redact_builtin_prefixes";
    pub const AI_REDACT_CUSTOM_PREFIXES: &str = "ai.redact_custom_prefixes";
    pub const AI_REDACT_BUILTIN_KEYS: &str = "ai.redact_builtin_keys";
    pub const AI_REDACT_CUSTOM_KEYS: &str = "ai.redact_custom_keys";
    // AI 提交信息生成（issue #135 / docs/plan.md §10.7）：规则模板开关。
    // 开启（默认）时 provider 失败静默回退本地规则模板草稿，且未配置 provider 时
    // 提交面板提供纯本地「本地规则模板」按钮（不调 provider、无需同意）；关闭后
    // 失败不回退规则模板、未配置 provider 时不显示任何生成入口。
    // 键名同样避开 `SECRET_KEY_HINTS`。
    pub const AI_RULE_TEMPLATE_FALLBACK: &str = "ai.rule_template_fallback";
}

/// 允许写入仓库级覆盖层的键（Bosk 专属仓库设置；v1.0 P1 子集）。
pub fn repo_scoped_keys() -> &'static [&'static str] {
    &[
        keys::GIT_USER_NAME,
        keys::GIT_USER_EMAIL,
        keys::AUTO_FETCH_INTERVAL,
        keys::AUTO_PRUNE,
        keys::SIGNING_FORMAT,
        keys::SIGNING_KEY,
        keys::SIGNING_GPG_PROGRAM,
        keys::SIGNING_SSH_PROGRAM,
        keys::SIGNING_ALLOWED_SIGNERS_FILE,
        keys::SIGNING_SIGN_COMMITS,
        keys::SIGNING_SIGN_TAGS,
    ]
}

// ---------------------------------------------------------------------------
// 字符串枚举（存字符串保证前后兼容，取值经 parse 校验）
// ---------------------------------------------------------------------------

/// 主题枚举（#39 占位；v1.0 只存值不切主题）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub const VALUES: [&'static str; 3] = ["system", "light", "dark"];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }
}

/// Diff 视图模式枚举（inline / side-by-side，#19 占位）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffViewMode {
    Inline,
    SideBySide,
}

impl DiffViewMode {
    pub const VALUES: [&'static str; 2] = ["inline", "side_by_side"];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::SideBySide => "side_by_side",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "inline" => Some(Self::Inline),
            "side_by_side" => Some(Self::SideBySide),
            _ => None,
        }
    }
}

/// `core.autocrlf` 枚举（git config 兼容项）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoCrlf {
    True,
    False,
    Input,
}

impl AutoCrlf {
    pub const VALUES: [&'static str; 3] = ["true", "false", "input"];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::True => "true",
            Self::False => "false",
            Self::Input => "input",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "true" => Some(Self::True),
            "false" => Some(Self::False),
            "input" => Some(Self::Input),
            _ => None,
        }
    }
}

/// 提交签名格式枚举（GPG / SSH）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningFormat {
    Gpg,
    Ssh,
}

impl SigningFormat {
    pub const VALUES: [&'static str; 2] = ["gpg", "ssh"];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gpg => "gpg",
            Self::Ssh => "ssh",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "gpg" => Some(Self::Gpg),
            "ssh" => Some(Self::Ssh),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// 结构化值：Custom Commands / 环境变量
// ---------------------------------------------------------------------------

/// 一条自定义命令（Fork 风格 Custom Commands/Actions）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomCommand {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
}

/// 自定义命令的单行编辑格式：`name | command | args | shortcut`。
/// `args` 以空格分隔（支持 `$SHA` `$FILE` `$REPO` `$BRANCH` 占位符），
/// `shortcut` 可省略。此格式仅为面板文本编辑视图；存储层始终是结构化
/// JSON 数组。
pub fn format_custom_commands(commands: &[CustomCommand]) -> String {
    commands
        .iter()
        .map(|c| {
            format!(
                "{} | {} | {} | {}",
                c.name,
                c.command,
                c.args.join(" "),
                c.shortcut.as_deref().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 解析 [`format_custom_commands`] 产出的多行文本。空行跳过；
/// 字段不足 3 个时报错（name/command/args 必填）。
pub fn parse_custom_commands(text: &str) -> Result<Vec<CustomCommand>, String> {
    let mut out = Vec::new();
    for (ix, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('|').map(|p| p.trim()).collect();
        if parts.len() < 3 || parts[0].is_empty() || parts[1].is_empty() {
            return Err(format!(
                "第 {} 行格式无效：需要 `name | command | args [| shortcut]`：{line}",
                ix + 1
            ));
        }
        out.push(CustomCommand {
            name: parts[0].to_string(),
            command: parts[1].to_string(),
            args: parts[2].split_whitespace().map(str::to_string).collect(),
            shortcut: parts
                .get(3)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
        });
    }
    Ok(out)
}

/// 自定义 git 命令环境变量的单行编辑格式：`K=V; K2=V2`。
pub fn format_env_vars(vars: &[(String, String)]) -> String {
    vars.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 解析 [`format_env_vars`] 格式文本。空段跳过；缺 `=` 或键名为空报错。
pub fn parse_env_vars(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for segment in text.split(';') {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let Some((k, v)) = segment.split_once('=') else {
            return Err(format!("环境变量格式无效（需要 `KEY=VALUE`）：{segment}"));
        };
        let k = k.trim();
        if k.is_empty() {
            return Err(format!("环境变量键名为空：{segment}"));
        }
        out.push((k.to_string(), v.trim().to_string()));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 类型化设置模型（合并后的完整视图 + 内置默认）
// ---------------------------------------------------------------------------

/// General 分组设置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralSettings {
    /// 定时自动 fetch 间隔（分钟），0 = 关闭（接 #61 / §10.12；本版只存值）。
    pub auto_fetch_interval_minutes: u32,
    /// fetch 后自动 prune 远程跟踪引用。
    pub auto_prune: bool,
    /// 新仓库默认分支名。
    pub default_branch_name: String,
    /// 默认克隆目录（空 = 每次询问）。
    pub default_clone_dir: String,
    /// 启动时恢复上次打开的仓库标签与布局（已接入布局持久化）。
    pub remember_tabs: bool,
    /// 合并后删除 `*.orig` 文件（占位，由后续合并流程消费）。
    pub delete_orig_files: bool,
    /// 首屏加载的提交数上限（#18 Commit Graph 消费）。
    pub initial_commit_count: u32,
    /// 历史懒加载（滚动按需补拉）。
    pub lazy_load_history: bool,
    /// Windows 长路径支持（git config 兼容：`core.longpaths`）。
    pub windows_longpaths: bool,
    /// `core.autocrlf`：`true` / `false` / `input`（git config 兼容项）。
    pub windows_autocrlf: String,
}

impl Default for GeneralSettings {
    fn default() -> Self {
        Self {
            auto_fetch_interval_minutes: 15,
            auto_prune: false,
            default_branch_name: "main".to_string(),
            default_clone_dir: String::new(),
            remember_tabs: true,
            delete_orig_files: false,
            initial_commit_count: 2000,
            lazy_load_history: true,
            windows_longpaths: false,
            windows_autocrlf: "false".to_string(),
        }
    }
}

/// Git 分组设置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitSettings {
    /// 提交作者名（git config 兼容项；仓库级覆盖见 Repository 页签）。
    pub user_name: String,
    /// 提交作者邮箱（git config 兼容项）。
    pub user_email: String,
    /// 启用提交签名。
    pub commit_signing_enabled: bool,
    /// 签名格式：`gpg` / `ssh`。
    pub commit_signing_format: String,
    /// 签名 key：GPG key id 或 SSH 公钥路径。
    pub commit_signing_key: String,
    /// git 可执行文件路径（默认 PATH 上的 `git`；内置 Git 后续版本提供）。
    pub executable_path: String,
    /// git 命令附加环境变量（单行编辑格式 `K=V; K2=V2`）。
    pub custom_env_vars: String,
}

impl Default for GitSettings {
    fn default() -> Self {
        Self {
            user_name: String::new(),
            user_email: String::new(),
            commit_signing_enabled: false,
            commit_signing_format: "gpg".to_string(),
            commit_signing_key: String::new(),
            executable_path: "git".to_string(),
            custom_env_vars: String::new(),
        }
    }
}

/// External Tools 分组设置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalToolsSettings {
    /// 外部编辑器命令（#46 占位；本版只存值）。
    pub editor: String,
    /// 外部 diff 工具命令。
    pub diff_tool: String,
    /// 外部 diff 工具参数（空格分隔）。
    pub diff_args: String,
    /// 外部 merge 工具命令。
    pub merge_tool: String,
    /// 外部 merge 工具参数（空格分隔）。
    pub merge_args: String,
    /// 默认终端命令（空 = 系统默认）。
    pub terminal: String,
    /// 自定义命令列表（结构化存储；面板按行编辑）。
    pub custom_commands: Vec<CustomCommand>,
}

/// Appearance 分组设置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceSettings {
    /// 主题：`system` / `light` / `dark`（#39 占位；本版只存值）。
    pub theme: String,
    /// 日期时间显示格式（占位）。
    pub date_format: String,
    /// Diff 字号。
    pub diff_font_size: f64,
    /// Diff tab 宽度。
    pub diff_tab_width: f64,
    /// Diff 自动换行。
    pub diff_word_wrap: bool,
    /// Diff 显示行号。
    pub diff_line_numbers: bool,
    /// Diff 语法高亮。
    pub diff_syntax_highlighting: bool,
    /// Diff 视图模式：`inline` / `side_by_side`（#19 消费）。
    pub diff_view_mode: String,
    /// 提交信息 ruler 列宽，0 = 关闭。
    pub commit_message_ruler: u32,
}

impl Default for AppearanceSettings {
    fn default() -> Self {
        Self {
            theme: "system".to_string(),
            date_format: "YYYY-MM-DD HH:mm".to_string(),
            diff_font_size: 13.0,
            diff_tab_width: 4.0,
            diff_word_wrap: false,
            diff_line_numbers: true,
            diff_syntax_highlighting: true,
            diff_view_mode: "inline".to_string(),
            commit_message_ruler: 72,
        }
    }
}

/// Accounts & Profiles 分组设置（GitHub 账号元数据；**不含 token**）。
///
/// token 只存 OS keychain（`github::GITHUB_KEYCHAIN_SERVICE`，account = host）；
/// settings JSON 只存 host / login / 认证方式 / OAuth App client_id（非机密）。
/// 多账号为后续扩展：当前每个 host 一个活动账号元数据。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountsSettings {
    /// GitHub host：`github.com` 或 GitHub Enterprise 主机名。
    pub github_host: String,
    /// 最近一次连接成功的 GitHub login（仅元数据）。
    pub github_login: String,
    /// 认证方式：`device_flow` / `pat` / `gh_cli` / `github_app_user`。
    pub github_auth_method: String,
    /// OAuth App client_id（非机密；留空回退环境变量 `BOSK_GITHUB_CLIENT_ID`）。
    pub github_client_id: String,
}

impl Default for AccountsSettings {
    fn default() -> Self {
        Self {
            github_host: "github.com".to_string(),
            github_login: String::new(),
            github_auth_method: String::new(),
            github_client_id: String::new(),
        }
    }
}

/// Commit Signing 分组设置（issue #105 / docs/plan.md §10.15）。
///
/// 只保存签名配置（格式、key 标识 / 公钥路径、程序路径、allowed_signers
/// 路径与默认开关）。绝不保存私钥、passphrase 或 token；写 git config 前
/// 必须经过 Commit Signing 页的 plan 预览与用户显式确认。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SigningSettings {
    /// 签名格式：`off` / `openpgp` / `ssh`。
    pub format: String,
    /// GPG key id / fingerprint，或 SSH 公钥路径（`user.signingkey`）。
    pub signing_key: String,
    /// `gpg.program`（空 = 自动探测）。
    pub gpg_program: String,
    /// `gpg.ssh.program`（空 = 自动探测）。
    pub ssh_program: String,
    /// `gpg.ssh.allowedSignersFile` 路径。
    pub allowed_signers_file: String,
    /// `commit.gpgsign`（Sign commits by default）。
    pub sign_commits: bool,
    /// `tag.gpgsign`（Sign tags by default）。
    pub sign_tags: bool,
}

impl Default for SigningSettings {
    fn default() -> Self {
        Self {
            format: "off".to_string(),
            signing_key: String::new(),
            gpg_program: String::new(),
            ssh_program: String::new(),
            allowed_signers_file: String::new(),
            sign_commits: false,
            sign_tags: false,
        }
    }
}

/// AI 冲突合并分组设置（issue #133 / docs/plan.md §10.6 / §10.13）。
///
/// 安全红线：本结构只含非机密配置与 keychain 引用名（`key_ref`）；API key
/// 明文绝不进入 settings JSON，只经 `ai-resolver::save_api_key` 写入 OS
/// keychain（`CredentialStore`）。`provider_kind` 默认空串 = 未配置 provider，
/// 此时冲突面板隐藏全部 AI 功能按钮。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiSettings {
    /// provider 类型：`""`（未配置）/ `openai-compatible` / `openai` / `deepseek` /
    /// `ollama` / `anthropic`。
    pub provider_kind: String,
    /// API base URL（空时取所选 `ProviderKind::default_base_url()`）。
    pub base_url: String,
    /// 模型名（非空才可通过 `ProviderConfig::validate`）。
    pub model: String,
    /// OS keychain 中的账号引用名（service 固定为 `bosk.ai-resolver`；非明文密钥）。
    pub key_ref: String,
    /// 每个冲突 hunk 前后保留的上下文行数（默认 50）。
    pub context_lines: u32,
    /// 是否启用默认 token 前缀脱敏规则。
    pub redact_builtin_prefixes: bool,
    /// 自定义 token 前缀（逗号 / 空格 / 换行分隔）。
    pub redact_custom_prefixes: String,
    /// 是否启用默认敏感键名（password / secret 等）脱敏规则。
    pub redact_builtin_keys: bool,
    /// 自定义敏感键名 pattern（逗号 / 空格 / 换行分隔；存的是键名而非值）。
    pub redact_custom_keys: String,
    /// 提交信息生成的规则模板开关（默认 true）：provider 失败回退本地变更统计
    /// 模板；未配置 provider 时允许使用纯本地规则模板按钮（不调用 provider）。
    pub rule_template_fallback: bool,
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            provider_kind: String::new(),
            base_url: String::new(),
            model: String::new(),
            key_ref: String::new(),
            context_lines: 50,
            redact_builtin_prefixes: true,
            redact_custom_prefixes: String::new(),
            redact_builtin_keys: true,
            redact_custom_keys: String::new(),
            rule_template_fallback: true,
        }
    }
}

/// 合并后的完整设置视图（分层 resolve 的输出）。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub general: GeneralSettings,
    pub git: GitSettings,
    pub signing: SigningSettings,
    pub external: ExternalToolsSettings,
    pub appearance: AppearanceSettings,
    pub accounts: AccountsSettings,
    pub ai: AiSettings,
}

// ---------------------------------------------------------------------------
// 错误
// ---------------------------------------------------------------------------

/// 设置层读写错误。
#[derive(Debug)]
pub enum SettingsError {
    Io(io::Error),
    Json(serde_json::Error),
    /// 拒绝把敏感键写入 JSON（安全红线）。
    SecretKey(String),
    /// 该键不允许写入目标层（例如仓库级只允许 [`repo_scoped_keys`]）。
    NotRepoScoped(String),
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "设置文件读写失败：{e}"),
            Self::Json(e) => write!(f, "设置 JSON 解析失败：{e}"),
            Self::SecretKey(k) => write!(
                f,
                "敏感键 `{k}` 不允许写入设置 JSON（只存 OS keychain，keychain 集成见后续版本）"
            ),
            Self::NotRepoScoped(k) => write!(f, "键 `{k}` 不在仓库级覆盖允许列表内"),
        }
    }
}

impl std::error::Error for SettingsError {}

impl From<io::Error> for SettingsError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for SettingsError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

// ---------------------------------------------------------------------------
// 敏感键守卫与脱敏
// ---------------------------------------------------------------------------

/// key 路径的最后一段是否命中敏感词（大小写不敏感）。
pub fn is_secret_key(key: &str) -> bool {
    let last = key.rsplit('.').next().unwrap_or(key);
    let lower = last.to_lowercase();
    SECRET_KEY_HINTS.iter().any(|hint| lower.contains(hint))
}

/// 复制层并剔除敏感键（导出/分享前的脱敏过滤）。
pub fn redact_secrets(map: &LayerMap) -> LayerMap {
    map.iter()
        .filter(|(k, _)| !is_secret_key(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// 合并原语
// ---------------------------------------------------------------------------

/// 把扁平 key 路径写入嵌套 JSON 树（段间建 object）。
fn insert_path(root: &mut serde_json::Value, key: &str, value: serde_json::Value) {
    let segments: Vec<&str> = key.split('.').collect();
    let mut cur = root;
    for seg in &segments[..segments.len() - 1] {
        if !cur.is_object() {
            *cur = serde_json::Value::Object(serde_json::Map::new());
        }
        cur = cur
            .as_object_mut()
            .expect("just ensured object")
            .entry((*seg).to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    }
    if !cur.is_object() {
        *cur = serde_json::Value::Object(serde_json::Map::new());
    }
    cur.as_object_mut()
        .expect("just ensured object")
        .insert(segments[segments.len() - 1].to_string(), value);
}

/// 深合并：`overlay` 的对象键递归覆盖 `base`，其余类型直接覆盖。
pub fn deep_merge(base: &mut serde_json::Value, overlay: &serde_json::Value) {
    match (base, overlay) {
        (serde_json::Value::Object(b), serde_json::Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(k) {
                    Some(slot) if slot.is_object() && v.is_object() => deep_merge(slot, v),
                    _ => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (base, overlay) => *base = overlay.clone(),
    }
}

// ---------------------------------------------------------------------------
// SettingsStore：分层存储
// ---------------------------------------------------------------------------

/// 分层设置存储。纯逻辑（无 GPUI 依赖），可直接单测。
///
/// 用户层常驻内存；仓库层随 [`SettingsStore::set_repo_path`] 切换仓库
/// 重新加载。所有写操作立即原子落盘（设置变更低频，简单优先）。
#[derive(Debug, Clone)]
pub struct SettingsStore {
    state_dir: PathBuf,
    repo_path: Option<PathBuf>,
    user: LayerMap,
    repo: LayerMap,
}

impl SettingsStore {
    /// 空存储（两个层都不读盘）。
    pub fn new(state_dir: impl Into<PathBuf>, repo_path: Option<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            repo_path,
            user: LayerMap::new(),
            repo: LayerMap::new(),
        }
    }

    /// 打开存储：加载用户层与（若给了仓库）仓库层。文件不存在按空层
    /// 处理；JSON 损坏返回错误，由调用方决定回退（不得 panic）。
    pub fn open(
        state_dir: impl Into<PathBuf>,
        repo_path: Option<PathBuf>,
    ) -> Result<Self, SettingsError> {
        let mut store = Self::new(state_dir, repo_path);
        store.user = load_layer(&store.user_file())?;
        store.repo = match store.repo_path.as_deref() {
            Some(repo) => load_layer(&Self::repo_settings_file(repo))?,
            None => LayerMap::new(),
        };
        Ok(store)
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn repo_path(&self) -> Option<&Path> {
        self.repo_path.as_deref()
    }

    pub fn user_file(&self) -> PathBuf {
        self.state_dir.join(SETTINGS_FILE_NAME)
    }

    /// 仓库级覆盖文件路径（`<repo>/.git/bosk-settings.json`）。
    pub fn repo_settings_file(repo: &Path) -> PathBuf {
        repo.join(".git").join(REPO_SETTINGS_FILE_NAME)
    }

    pub fn repo_file(&self) -> Option<PathBuf> {
        self.repo_path.as_deref().map(Self::repo_settings_file)
    }

    pub fn user_layer(&self) -> &LayerMap {
        &self.user
    }

    pub fn repo_layer(&self) -> &LayerMap {
        &self.repo
    }

    /// 切换当前仓库并重新加载仓库级覆盖层（仓库菜单 → 本仓库设置的语义）。
    pub fn set_repo_path(&mut self, repo_path: Option<PathBuf>) -> Result<(), SettingsError> {
        if self.repo_path == repo_path {
            return Ok(());
        }
        self.repo = match repo_path.as_deref() {
            Some(repo) => load_layer(&Self::repo_settings_file(repo))?,
            None => LayerMap::new(),
        };
        self.repo_path = repo_path;
        Ok(())
    }

    /// 重新从磁盘加载当前仓库层（identity 显式绑定经 `identity` crate 合并写入
    /// `<repo>/.git/bosk-settings.json` 后调用，避免本缓存层后续保存时丢失新键）。
    pub fn reload_repo(&mut self) -> Result<(), SettingsError> {
        self.repo = match self.repo_path.as_deref() {
            Some(repo) => load_layer(&Self::repo_settings_file(repo))?,
            None => LayerMap::new(),
        };
        Ok(())
    }

    /// 用户层显式值。
    pub fn user_value(&self, key: &str) -> Option<&serde_json::Value> {
        self.user.get(key)
    }

    /// 仓库级覆盖值。
    pub fn repo_value(&self, key: &str) -> Option<&serde_json::Value> {
        self.repo.get(key)
    }

    /// 当前仓库是否覆盖了该键。
    pub fn is_repo_overridden(&self, key: &str) -> bool {
        self.repo.contains_key(key)
    }

    /// 有效值：仓库级 > 用户 > 内置默认（`None` = 键不在 schema 中）。
    pub fn resolve_value(&self, key: &str) -> Option<serde_json::Value> {
        if let Some(v) = self.repo.get(key) {
            return Some(v.clone());
        }
        if let Some(v) = self.user.get(key) {
            return Some(v.clone());
        }
        default_value_for_key(key)
    }

    /// 写用户层并落盘。敏感键被拒绝（[`SettingsError::SecretKey`]）。
    pub fn set_user(&mut self, key: &str, value: serde_json::Value) -> Result<(), SettingsError> {
        if is_secret_key(key) {
            return Err(SettingsError::SecretKey(key.to_string()));
        }
        self.user.insert(key.to_string(), value);
        self.save_user()
    }

    /// 写仓库级覆盖层并落盘。仅允许 [`repo_scoped_keys`]，敏感键同样拒绝。
    pub fn set_repo(&mut self, key: &str, value: serde_json::Value) -> Result<(), SettingsError> {
        if is_secret_key(key) {
            return Err(SettingsError::SecretKey(key.to_string()));
        }
        if !repo_scoped_keys().contains(&key) {
            return Err(SettingsError::NotRepoScoped(key.to_string()));
        }
        let Some(repo) = self.repo_path.clone() else {
            return Err(SettingsError::Io(io::Error::other(
                "没有打开的仓库，无法写仓库级覆盖",
            )));
        };
        self.repo.insert(key.to_string(), value);
        save_layer(&Self::repo_settings_file(&repo), &self.repo)
    }

    /// 恢复单项默认：从用户层移除该键（回落到内置默认）。
    pub fn remove_user(&mut self, key: &str) -> Result<bool, SettingsError> {
        let removed = self.user.remove(key).is_some();
        if removed {
            self.save_user()?;
        }
        Ok(removed)
    }

    /// 恢复继承：从仓库层移除该键（回落到用户/默认）。
    pub fn remove_repo(&mut self, key: &str) -> Result<bool, SettingsError> {
        let removed = self.repo.remove(key).is_some();
        if removed {
            let Some(repo) = self.repo_path.clone() else {
                return Ok(removed);
            };
            save_layer(&Self::repo_settings_file(&repo), &self.repo)?;
        }
        Ok(removed)
    }

    /// 恢复分组默认：移除用户层中带该前缀的所有键，返回移除数量。
    pub fn reset_user_group(&mut self, prefix: &str) -> Result<usize, SettingsError> {
        let keys: Vec<String> = self
            .user
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        for k in &keys {
            self.user.remove(k);
        }
        if !keys.is_empty() {
            self.save_user()?;
        }
        Ok(keys.len())
    }

    /// 恢复继承（分组）：移除仓库层中带该前缀的所有键。
    pub fn reset_repo_group(&mut self, prefix: &str) -> Result<usize, SettingsError> {
        let keys: Vec<String> = self
            .repo
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        for k in &keys {
            self.repo.remove(k);
        }
        if !keys.is_empty() {
            let Some(repo) = self.repo_path.clone() else {
                return Ok(keys.len());
            };
            save_layer(&Self::repo_settings_file(&repo), &self.repo)?;
        }
        Ok(keys.len())
    }

    /// 合并三层并输出类型化视图。手改文件造成类型不符时整体回落默认
    /// （保证面板可用；见 tests::resolve_with_hand_edited_type_mismatch）。
    pub fn resolve(&self) -> Settings {
        let mut root = serde_json::to_value(Settings::default()).expect("defaults serialize");
        let user_tree = tree_from_layer(&self.user);
        deep_merge(&mut root, &user_tree);
        let repo_tree = tree_from_layer(&self.repo);
        deep_merge(&mut root, &repo_tree);
        serde_json::from_value(root).unwrap_or_else(|_| Settings::default())
    }

    fn save_user(&self) -> Result<(), SettingsError> {
        save_layer(&self.user_file(), &self.user)
    }
}

/// 从层构建嵌套 JSON 树（合并用）。
fn tree_from_layer(map: &LayerMap) -> serde_json::Value {
    let mut root = serde_json::Value::Object(serde_json::Map::new());
    for (k, v) in map {
        insert_path(&mut root, k, v.clone());
    }
    root
}

/// 内置默认中该 key 路径的值（`None` = 不在 schema 中）。
pub fn default_value_for_key(key: &str) -> Option<serde_json::Value> {
    let root = serde_json::to_value(Settings::default()).ok()?;
    let mut cur = &root;
    for seg in key.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur.clone())
}

/// 读一层扁平 map；文件不存在返回空层，JSON 损坏报 `Json` 错误。
fn load_layer(path: &Path) -> Result<LayerMap, SettingsError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(LayerMap::new()),
        Err(e) => return Err(e.into()),
    };
    serde_json::from_str(&text).map_err(SettingsError::Json)
}

/// 原子写一层：临时文件 + rename，先建目录。
fn save_layer(path: &Path, map: &LayerMap) -> Result<(), SettingsError> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(map)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// git config 读写接口（兼容项；本版不接入面板自动同步）
// ---------------------------------------------------------------------------

/// git config 读取/写入的作用域。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigScope {
    /// 全局配置（`--global`；测试用临时 `GIT_CONFIG_GLOBAL` 隔离）。
    Global,
    /// 仓库本地配置（`git -C <repo> config`）。
    Repo(PathBuf),
}

/// git config 后端接口。git config 兼容项（user.name / user.email 等）
/// 的真正落盘走此接口；后续 issue 把面板值同步接上。
pub trait GitConfigBackend: fmt::Debug {
    /// 读一个键；未设置返回 `Ok(None)`。
    fn read(&self, scope: &ConfigScope, key: &str) -> io::Result<Option<String>>;
    /// 写（替换）一个键。
    fn write(&self, scope: &ConfigScope, key: &str, value: &str) -> io::Result<()>;
}

/// [`GitConfigBackend`] 的 `git config` CLI 实现（零新依赖）。
#[derive(Debug, Clone)]
pub struct GitConfigCli {
    git: PathBuf,
    /// 覆盖 `GIT_CONFIG_GLOBAL`（测试隔离真实全局配置用）。
    git_config_global: Option<PathBuf>,
}

impl Default for GitConfigCli {
    fn default() -> Self {
        Self::new()
    }
}

impl GitConfigCli {
    pub fn new() -> Self {
        Self {
            git: PathBuf::from("git"),
            git_config_global: None,
        }
    }

    pub fn with_git(mut self, git: impl Into<PathBuf>) -> Self {
        self.git = git.into();
        self
    }

    /// 用临时路径隔离全局配置（绝不触碰真实 `~/.gitconfig`）。
    pub fn with_isolated_global(mut self, path: impl Into<PathBuf>) -> Self {
        self.git_config_global = Some(path.into());
        self
    }

    fn command(&self, scope: &ConfigScope, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.git);
        if let Some(repo) = scope_repo(scope) {
            cmd.arg("-C").arg(repo);
        }
        if let Some(global) = &self.git_config_global {
            cmd.env("GIT_CONFIG_GLOBAL", global);
        }
        cmd.args(args);
        cmd.stdin(Stdio::null());
        cmd
    }

    /// 该作用域的 `git config` 子命令参数（显式作用域；绝不裸写 local）。
    fn scoped_args<'a>(scope: &ConfigScope, rest: &[&'a str]) -> Vec<&'a str> {
        let mut args = vec!["config"];
        match scope {
            ConfigScope::Global => args.push("--global"),
            ConfigScope::Repo(_) => args.push("--local"),
        }
        args.extend_from_slice(rest);
        args
    }
}

fn scope_repo(scope: &ConfigScope) -> Option<&Path> {
    match scope {
        ConfigScope::Global => None,
        ConfigScope::Repo(p) => Some(p),
    }
}

impl GitConfigBackend for GitConfigCli {
    fn read(&self, scope: &ConfigScope, key: &str) -> io::Result<Option<String>> {
        let output = self
            .command(scope, &Self::scoped_args(scope, &["--get", key]))
            .output()?;
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return Ok(if text.is_empty() { None } else { Some(text) });
        }
        // `git config --get` 以退出码 1 表示键未设置。
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        Err(io::Error::other(format!(
            "git config --get {key} 失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    fn write(&self, scope: &ConfigScope, key: &str, value: &str) -> io::Result<()> {
        // GIT_CONFIG_GLOBAL 指向的父目录不存在时 git 无法加锁写入
        // （实测 exit 255）；隔离路径由调用方给定，这里负责补建父目录。
        if let Some(global) = &self.git_config_global
            && let Some(parent) = global.parent()
        {
            fs::create_dir_all(parent)?;
        }
        let output = self
            .command(
                scope,
                &Self::scoped_args(scope, &["--replace-all", key, value]),
            )
            .output()?;
        if output.status.success() {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "git config --replace-all {key} 失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "bosk-settings-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    // ---- 默认读取 -------------------------------------------------------

    #[test]
    fn defaults_resolve_without_any_files() {
        let dir = temp_dir("defaults");
        let store = SettingsStore::new(&dir, None);
        let resolved = store.resolve();
        assert_eq!(resolved, Settings::default());
        assert_eq!(resolved.general.auto_fetch_interval_minutes, 15);
        assert_eq!(resolved.general.default_branch_name, "main");
        assert!(resolved.general.remember_tabs);
        assert_eq!(resolved.appearance.theme, "system");
        assert_eq!(resolved.appearance.diff_view_mode, "inline");
        assert_eq!(resolved.git.executable_path, "git");
        // 默认树完备：每个冻结键都能在默认层解析到。
        for key in [
            keys::AUTO_FETCH_INTERVAL,
            keys::REMEMBER_TABS,
            keys::GIT_USER_NAME,
            keys::EXTERNAL_CUSTOM_COMMANDS,
            keys::APPEARANCE_THEME,
        ] {
            assert!(store.resolve_value(key).is_some(), "default for {key}");
        }
        assert_eq!(
            store.resolve_value(keys::AUTO_FETCH_INTERVAL),
            Some(json!(15))
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- roundtrip ------------------------------------------------------

    #[test]
    fn user_layer_save_load_roundtrips() {
        let dir = temp_dir("roundtrip");
        let mut store = SettingsStore::new(&dir, None);
        store
            .set_user(keys::DEFAULT_BRANCH_NAME, json!("trunk"))
            .unwrap();
        store.set_user(keys::REMEMBER_TABS, json!(false)).unwrap();

        let reloaded = SettingsStore::open(&dir, None).expect("reopen");
        assert_eq!(
            reloaded.user_value(keys::DEFAULT_BRANCH_NAME),
            Some(&json!("trunk"))
        );
        assert_eq!(
            reloaded.user_value(keys::REMEMBER_TABS),
            Some(&json!(false))
        );
        assert_eq!(reloaded.resolve().general.default_branch_name, "trunk");
        assert!(!reloaded.resolve().general.remember_tabs);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn custom_commands_survive_json_roundtrip() {
        let dir = temp_dir("commands");
        let mut store = SettingsStore::new(&dir, None);
        let commands = vec![
            CustomCommand {
                name: "Show log".to_string(),
                command: "git".to_string(),
                args: vec![
                    "log".to_string(),
                    "--oneline".to_string(),
                    "$SHA".to_string(),
                ],
                shortcut: Some("ctrl+alt+l".to_string()),
            },
            CustomCommand {
                name: "Format".to_string(),
                command: "cargo".to_string(),
                args: vec!["fmt".to_string()],
                shortcut: None,
            },
        ];
        store
            .set_user(
                keys::EXTERNAL_CUSTOM_COMMANDS,
                serde_json::to_value(&commands).unwrap(),
            )
            .unwrap();

        let reloaded = SettingsStore::open(&dir, None).unwrap();
        let resolved = reloaded.resolve();
        assert_eq!(resolved.external.custom_commands, commands);
        // 单行编辑格式往返。
        let text = format_custom_commands(&resolved.external.custom_commands);
        assert_eq!(parse_custom_commands(&text).unwrap(), commands);
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- 分层合并优先级 -------------------------------------------------

    #[test]
    fn repo_overrides_user_overrides_default() {
        let dir = temp_dir("priority");
        let repo_a = dir.join("repo-a");
        fs::create_dir_all(repo_a.join(".git")).unwrap();

        let mut store = SettingsStore::new(&dir, Some(repo_a.clone()));
        // 键 1：三层各不同。
        store
            .set_user(keys::GIT_USER_NAME, json!("user-layer"))
            .unwrap();
        store
            .set_repo(keys::GIT_USER_NAME, json!("repo-layer"))
            .unwrap();
        assert_eq!(store.resolve().git.user_name, "repo-layer");
        assert_eq!(
            store.resolve_value(keys::GIT_USER_NAME),
            Some(json!("repo-layer"))
        );
        // 键 2：仓库级没有 → 用户层生效。
        store
            .set_user(keys::AUTO_FETCH_INTERVAL, json!(30))
            .unwrap();
        assert_eq!(store.resolve().general.auto_fetch_interval_minutes, 30);
        // 键 3：都没有 → 默认。
        assert_eq!(store.resolve().general.default_branch_name, "main");

        // 仓库层落盘位置正确。
        let repo_file = repo_a.join(".git").join(REPO_SETTINGS_FILE_NAME);
        assert!(repo_file.is_file(), "repo override written into .git");
        let text = fs::read_to_string(&repo_file).unwrap();
        assert!(text.contains("repo-layer"));
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- 仓库级覆盖不污染其它仓库 ---------------------------------------

    #[test]
    fn repo_override_does_not_leak_into_other_repos() {
        let dir = temp_dir("isolation");
        let repo_a = dir.join("repo-a");
        let repo_b = dir.join("repo-b");
        fs::create_dir_all(repo_a.join(".git")).unwrap();
        fs::create_dir_all(repo_b.join(".git")).unwrap();

        let mut store = SettingsStore::new(&dir, Some(repo_a.clone()));
        store
            .set_repo(keys::GIT_USER_EMAIL, json!("a@example.com"))
            .unwrap();

        // 同一存储切到仓库 B：读不到 A 的覆盖。
        store.set_repo_path(Some(repo_b.clone())).unwrap();
        assert!(store.repo_value(keys::GIT_USER_EMAIL).is_none());
        assert_eq!(store.resolve().git.user_email, "");

        // B 的 .git 里也没有 A 的文件。
        assert!(!repo_b.join(".git").join(REPO_SETTINGS_FILE_NAME).exists());
        // 切回 A 覆盖仍在。
        store.set_repo_path(Some(repo_a.clone())).unwrap();
        assert_eq!(
            store.repo_value(keys::GIT_USER_EMAIL),
            Some(&json!("a@example.com"))
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- reset ----------------------------------------------------------

    #[test]
    fn reset_single_item_and_group_to_defaults() {
        let dir = temp_dir("reset");
        let mut store = SettingsStore::new(&dir, None);
        store.set_user(keys::REMEMBER_TABS, json!(false)).unwrap();
        store.set_user(keys::AUTO_PRUNE, json!(true)).unwrap();
        store
            .set_user(keys::DEFAULT_BRANCH_NAME, json!("dev"))
            .unwrap();

        // 单项 reset：移除用户层键 → 回落默认。
        assert!(store.remove_user(keys::REMEMBER_TABS).unwrap());
        assert!(store.resolve().general.remember_tabs);
        assert_eq!(store.user_value(keys::REMEMBER_TABS), None);

        // 分组 reset：general.* 全部回落。
        let removed = store.reset_user_group("general.").unwrap();
        assert_eq!(removed, 2);
        assert_eq!(store.resolve(), Settings::default());

        // reset 不存在的键：静默成功。
        assert!(!store.remove_user(keys::REMEMBER_TABS).unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reset_repo_key_restores_inheritance() {
        let dir = temp_dir("reset-repo");
        let repo = dir.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let mut store = SettingsStore::new(&dir, Some(repo.clone()));
        store
            .set_user(keys::GIT_USER_NAME, json!("global-name"))
            .unwrap();
        store
            .set_repo(keys::GIT_USER_NAME, json!("repo-name"))
            .unwrap();
        assert_eq!(store.resolve().git.user_name, "repo-name");

        assert!(store.remove_repo(keys::GIT_USER_NAME).unwrap());
        assert_eq!(store.resolve().git.user_name, "global-name");
        assert!(!store.is_repo_overridden(keys::GIT_USER_NAME));
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- 敏感值不入 JSON ------------------------------------------------

    #[test]
    fn secret_keys_are_rejected_and_redacted() {
        let dir = temp_dir("secret");
        let mut store = SettingsStore::new(&dir, None);
        for key in [
            "accounts.github_token",
            "accounts.api_key",
            "misc.client_secret",
            "misc.password",
            "integrations.my_credential",
        ] {
            let err = store
                .set_user(key, json!("should-not-persist"))
                .expect_err("secret key must be rejected");
            assert!(matches!(err, SettingsError::SecretKey(_)), "{err}");
            assert!(store.user_value(key).is_none());
        }
        // 落盘文件也不含敏感键。
        let reloaded = SettingsStore::open(&dir, None).unwrap();
        assert!(reloaded.user_layer().is_empty());

        // 脱敏过滤：即便层里混入（例如旧版本或手改），导出也会剔除。
        let mut polluted = LayerMap::new();
        polluted.insert("accounts.github_token".to_string(), json!("x"));
        polluted.insert("general.auto_prune".to_string(), json!(true));
        let clean = redact_secrets(&polluted);
        assert!(!clean.contains_key("accounts.github_token"));
        assert!(clean.contains_key("general.auto_prune"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn serialized_schema_contains_no_secret_fields() {
        // schema 本身没有敏感字段；完整序列化不含敏感词键名。
        let json = serde_json::to_string(&Settings::default()).unwrap();
        for hint in SECRET_KEY_HINTS {
            assert!(
                !json.to_lowercase().contains(&format!("\"{hint}")),
                "schema must not carry `{hint}` fields"
            );
        }
    }

    // ---- Accounts & Profiles（issue #65）：元数据入 JSON，token 只进 keychain ----

    #[test]
    fn accounts_metadata_roundtrips_without_any_token() {
        let dir = temp_dir("accounts-metadata");
        let mut store = SettingsStore::new(&dir, None);
        let defaults = store.resolve().accounts;
        assert_eq!(defaults.github_host, "github.com");
        assert!(defaults.github_login.is_empty());
        assert!(defaults.github_auth_method.is_empty());

        for (key, value) in [
            (keys::GITHUB_HOST, json!("ghe.example.com")),
            (keys::GITHUB_LOGIN, json!("octocat")),
            (keys::GITHUB_AUTH_METHOD, json!("pat")),
            (keys::GITHUB_CLIENT_ID, json!("Iv1.exampleclientid")),
        ] {
            assert!(
                !is_secret_key(key),
                "{key} is account metadata, not a secret"
            );
            store.set_user(key, value).unwrap();
        }

        let mut reloaded = SettingsStore::open(&dir, None).unwrap();
        let accounts = reloaded.resolve().accounts;
        assert_eq!(accounts.github_host, "ghe.example.com");
        assert_eq!(accounts.github_login, "octocat");
        assert_eq!(accounts.github_auth_method, "pat");
        assert_eq!(accounts.github_client_id, "Iv1.exampleclientid");

        // 模拟 keychain 存 token：token 只进 keychain，settings.json 绝不含明文。
        let host = github::GitHubHost::parse("ghe.example.com").unwrap();
        let token_store = github::MemoryTokenStore::new();
        github::save_host_token(
            &token_store,
            &host,
            &github::SecretToken::new("ghp_never_in_json_123"),
        )
        .unwrap();
        assert_eq!(
            github::load_host_token(&token_store, &host)
                .unwrap()
                .unwrap()
                .expose(),
            "ghp_never_in_json_123"
        );
        let json_text = fs::read_to_string(reloaded.user_file()).unwrap();
        assert!(!json_text.contains("ghp_never_in_json_123"), "{json_text}");
        assert!(!json_text.to_lowercase().contains("token"), "{json_text}");
        assert!(json_text.contains("octocat"), "{json_text}");
        assert!(json_text.contains("ghe.example.com"), "{json_text}");

        // 敏感键（token）写入仍被拒绝。
        let err = reloaded
            .set_user("accounts.github_token", json!("ghp_never_in_json_123"))
            .expect_err("token key must stay rejected");
        assert!(matches!(err, SettingsError::SecretKey(_)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn accounts_defaults_resolve_for_frozen_keys() {
        let store = SettingsStore::new(temp_dir("accounts-defaults"), None);
        assert_eq!(
            store.resolve_value(keys::GITHUB_HOST),
            Some(json!("github.com"))
        );
        assert_eq!(store.resolve_value(keys::GITHUB_LOGIN), Some(json!("")));
        assert_eq!(
            store.resolve_value(keys::GITHUB_AUTH_METHOD),
            Some(json!(""))
        );
        assert_eq!(store.resolve_value(keys::GITHUB_CLIENT_ID), Some(json!("")));
    }

    #[test]
    fn signing_defaults_and_repo_scope_roundtrip() {
        let dir = temp_dir("signing-defaults");
        let repo = dir.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let store = SettingsStore::new(&dir, Some(repo.clone()));
        let signing = &store.resolve().signing;
        assert_eq!(signing.format, "off", "默认 off 不修改用户 git config");
        assert!(!signing.sign_commits);
        assert!(!signing.sign_tags);
        assert_eq!(
            store.resolve_value(keys::SIGNING_FORMAT),
            Some(json!("off"))
        );
        assert_eq!(store.resolve_value(keys::SIGNING_KEY), Some(json!("")));
        assert_eq!(
            store.resolve_value(keys::SIGNING_SIGN_COMMITS),
            Some(json!(false))
        );

        let mut store = store;
        store
            .set_user(keys::SIGNING_FORMAT, json!("openpgp"))
            .unwrap();
        store.set_repo(keys::SIGNING_FORMAT, json!("ssh")).unwrap();
        store
            .set_repo(keys::SIGNING_ALLOWED_SIGNERS_FILE, json!("/tmp/allowed"))
            .unwrap();
        assert_eq!(store.resolve().signing.format, "ssh");
        assert_eq!(store.resolve().signing.allowed_signers_file, "/tmp/allowed");
        // local 覆盖不影响全局用户层。
        assert_eq!(
            store.user_value(keys::SIGNING_FORMAT),
            Some(&json!("openpgp"))
        );
        assert!(store.is_repo_overridden(keys::SIGNING_FORMAT));
        store.remove_repo(keys::SIGNING_FORMAT).unwrap();
        assert_eq!(store.resolve().signing.format, "openpgp");
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- 健壮性 ---------------------------------------------------------

    #[test]
    fn resolve_with_hand_edited_type_mismatch_falls_back_to_defaults() {
        let dir = temp_dir("mismatch");
        fs::create_dir_all(&dir).unwrap();
        // 手改出类型不符的值：整体回落默认，不 panic。
        fs::write(
            dir.join(SETTINGS_FILE_NAME),
            r#"{ "general": { "auto_fetch_interval_minutes": "not-a-number" } }"#,
        )
        .unwrap();
        let store = SettingsStore::open(&dir, None).unwrap();
        assert_eq!(store.resolve(), Settings::default());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn non_repo_scoped_keys_cannot_be_written_to_repo_layer() {
        let dir = temp_dir("repo-scope");
        let repo = dir.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let mut store = SettingsStore::new(&dir, Some(repo));
        let err = store
            .set_repo(keys::APPEARANCE_THEME, json!("dark"))
            .expect_err("appearance keys are global-only");
        assert!(matches!(err, SettingsError::NotRepoScoped(_)));
    }

    #[test]
    fn string_enum_values_roundtrip() {
        for s in ThemeMode::VALUES {
            assert_eq!(ThemeMode::parse(s).unwrap().as_str(), s);
        }
        assert!(ThemeMode::parse("blue").is_none());
        for s in DiffViewMode::VALUES {
            assert_eq!(DiffViewMode::parse(s).unwrap().as_str(), s);
        }
        for s in AutoCrlf::VALUES {
            assert_eq!(AutoCrlf::parse(s).unwrap().as_str(), s);
        }
        for s in SigningFormat::VALUES {
            assert_eq!(SigningFormat::parse(s).unwrap().as_str(), s);
        }
    }

    #[test]
    fn env_vars_parse_and_format() {
        assert_eq!(
            parse_env_vars("GIT_TRACE=1 ;  GIT_SSH_COMMAND=ssh -i key").unwrap(),
            vec![
                ("GIT_TRACE".to_string(), "1".to_string()),
                ("GIT_SSH_COMMAND".to_string(), "ssh -i key".to_string()),
            ]
        );
        assert_eq!(parse_env_vars("").unwrap(), vec![]);
        assert_eq!(parse_env_vars("  ; ").unwrap(), vec![]);
        assert!(parse_env_vars("NO_EQUALS").is_err());
        assert!(parse_env_vars("=novalue-key").is_err());
        let vars = vec![("A".to_string(), "b c".to_string())];
        assert_eq!(parse_env_vars(&format_env_vars(&vars)).unwrap(), vars);
    }

    #[test]
    fn custom_commands_parse_rejects_bad_lines() {
        assert!(parse_custom_commands("only two | fields").is_err());
        assert!(parse_custom_commands(" | missing-name | args").is_err());
        let ok = parse_custom_commands("n | c | a1 a2 | ctrl+k").unwrap();
        assert_eq!(ok[0].shortcut.as_deref(), Some("ctrl+k"));
        assert_eq!(ok[0].args, vec!["a1", "a2"]);
        // 空行跳过。
        assert!(parse_custom_commands("\n\n").unwrap().is_empty());
    }

    // ---- git config CLI（临时 GIT_CONFIG_GLOBAL 隔离） ------------------

    #[test]
    fn git_config_cli_reads_and_writes_with_isolated_global() {
        let Some(git) = find_git() else {
            eprintln!("skip: git not on PATH");
            return;
        };
        let dir = temp_dir("gitconfig");
        fs::create_dir_all(&dir).unwrap();
        let global = dir.join("isolated.gitconfig");
        let backend = GitConfigCli::new()
            .with_git(&git)
            .with_isolated_global(&global);

        // 初次读：未设置。
        assert_eq!(
            backend.read(&ConfigScope::Global, "user.name").unwrap(),
            None,
            "isolated global config starts empty"
        );
        backend
            .write(&ConfigScope::Global, "user.name", "Bosk Test")
            .unwrap();
        assert_eq!(
            backend
                .read(&ConfigScope::Global, "user.name")
                .unwrap()
                .as_deref(),
            Some("Bosk Test")
        );
        // 替换语义。
        backend
            .write(&ConfigScope::Global, "user.name", "Bosk Rewritten")
            .unwrap();
        assert_eq!(
            backend
                .read(&ConfigScope::Global, "user.name")
                .unwrap()
                .as_deref(),
            Some("Bosk Rewritten")
        );
        // 真实 ~/.gitconfig 未被触碰：隔离文件之外没有写入。
        assert!(global.is_file(), "writes went to the isolated file");

        // 仓库作用域：临时仓库 init + 本地 config。
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&git, Some(&dir), &["init", "-q", repo.to_str().unwrap()]);
        backend
            .write(
                &ConfigScope::Repo(repo.clone()),
                "user.email",
                "repo@example.com",
            )
            .unwrap();
        assert_eq!(
            backend
                .read(&ConfigScope::Repo(repo.clone()), "user.email")
                .unwrap()
                .as_deref(),
            Some("repo@example.com")
        );
        // 全局作用域读不到仓库本地值。
        assert_eq!(
            backend.read(&ConfigScope::Global, "user.email").unwrap(),
            None
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    fn find_git() -> Option<String> {
        Command::new("git")
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|_| "git".to_string())
    }

    fn run_git(git: &str, cwd: Option<&Path>, args: &[&str]) {
        let mut cmd = Command::new(git);
        cmd.args(args).stdin(Stdio::null());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
