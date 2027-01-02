# signing — Bosk 提交 / 标签签名核心（§10.15，issue #69 核心部分）

对应 `docs/plan.md` §10.15 与 GitHub issue #69 的核心 crate：GPG / SSH 密钥发现、
`allowed_signers` 维护、git config 计划/应用、签名 argv helper 与本地签名验证。
本 crate 零第三方依赖（仅 `std` + `git` / `gpg` / `ssh-keygen` 子进程，argv 数组
传参，绝不拼 shell 字符串），不依赖 GPUI、不读写 UI 状态。

范围外（后续独立 issue）：Preferences → Commit Signing UI、提交面板签名指示、
提交列表/详情徽标、GitHub 公钥上传（`POST /user/gpg_keys` /
`POST /user/ssh_signing_keys`）与 commit verification API；本 crate 不伪造
Verified，也不调用 GitHub API。

## 模型

- `SigningFormat::{Off, OpenPgp, Ssh}`（`Off` 映射 `None`，`OpenPgp` → `openpgp`，
  `Ssh` → `ssh`；`from_git_config` / `parse` 兼容小写输入，`x509` 不支持）。
- `SigningConfig { format, signing_key, gpg_program, ssh_program,
  allowed_signers_file, sign_commits, sign_tags }`，带 `new` / builder /
  `validate()` / `Default`。只保存 key 标识、公钥路径与程序路径，不保存私钥内容
  或 passphrase。
- `SigningStatus`（别名 `SignatureStatus`）：`Good` / `Bad` / `Unknown` /
  `Unsigned` / `ExpiredSignature` / `ExpiredKey` / `RevokedKey` /
  `MissingKey` / `Other(char)`，`from_git_code` / `git_code` / `is_good` /
  `is_signed` / `label`。
- `SignatureInfo { status, signer, key_id, fingerprint, hint, output }`。
- `SigningFailureKind::{ToolMissing, NoSigningKey, KeyExpired,
  PinentryCancelled, Other}` 与 `classify_signing_failure(text)`（供 `git-write`
  与 UI 统一分类签名失败）。
- `SigningError::{ToolNotFound, CommandFailed, InvalidInput,
  InvalidConfigValue, NotFound, Io, Parse}`，gpg 不存在时返回明确的
  `ToolNotFound`（提示安装或配置 `gpg.program`）。

## GPG 密钥发现（`gpg` 模块）

- `list_secret_keys(program)` / `list_secret_keys_with(&GpgOptions)` 执行
  `gpg [--homedir <dir>] --list-secret-keys --keyid-format=long --with-colons`。
  `GpgOptions { program, home_dir, current_dir }` 支持临时 `GNUPGHOME`
  测试（Windows Git 自带 MSYS gpg 需相对 `--homedir` + `current_dir`，见测试）。
- `parse_colons(input)` 解析为 `GpgKey { key_id, fingerprint, uid, emails,
  expires, expired, uids, subkeys }`：支持多 UID（`uid` 为首个，`uids` 全量，
  `emails` 跨 UID 去重）、子密钥（`ssb`/`sub` 及各自 `fpr`/过期）、过期 key
  （validity `e` 或 `expires` Unix 秒）、`\x3a` 等转义 UID，忽略 `tru`/`grp` 等
  记录与空/畸形行。
- `generate_gpg_key(program, &GpgKeygenRequest)` /
  `generate_gpg_key_with(&GpgOptions, &GpgKeygenRequest)`：`render_gpg_batch_params`
  渲染 `Key-Type: eddsa / Key-Curve: ed25519 / Key-Usage: sign` 参数文件，
  经 **stdin** 管道给 `gpg --batch --generate-key`（不落盘、不进 argv）；
  `passphrase = None` 或空串写 `%no-protection`，有 passphrase 时仅随参数管道
  传入且 crate 不保存。生成后重新列 secret keys，返回新增 key（优先匹配 email）。
- `detect_gpg_program()`：先 `PATH` 的 `gpg`，再 Windows Gpg4win /
  Git for Windows 自带路径与 Homebrew / `/usr/bin` 常见位置。
- GPG 环境检查：`gpg_available()` / `gpg_version()`（执行 `gpg --version`，
  解析 `GpgVersion { program, version, raw }`），`gpg_version_with(program)`
  可注入自定义/伪造路径；gpg 缺失返回 `SigningError::ToolNotFound`。
- **pinentry 说明**：GPG 签名/密钥生成时的口令弹窗由系统
  `gpg-agent` / `pinentry` 外部配置决定（`~/.gnupg/gpg-agent.conf` 的
  `pinentry-program` 等），本 crate 不内嵌、不启动、不配置 pinentry，也不保存
  passphrase；无可用 pinentry 时签名会失败并由 `classify_signing_failure`
  归类为 `PinentryCancelled` / `Other`。

## SSH 公钥与 `allowed_signers`（`ssh` 模块）

- `list_ssh_public_keys(dir)` 列 `*.pub`（排序、跳过目录），解析为
  `SshPublicKey { path, key_type, key_data, comment, fingerprint }`；
  `parse_ssh_public_key` 容错 BOM/注释行，缺少 `<type> <base64>` 报 `Parse`。
- `ssh_key_fingerprint(path, ssh_keygen)` 执行 `ssh-keygen -lf <path>` 取
  `SHA256:...`；`list_ssh_public_keys_with_fingerprints(dir, ssh_keygen)` 批量补全。
- `allowed_signers_line(email, key)` 生成
  `<email> namespaces="git" <key-type> <base64>`（拒绝空白/逗号/引号/控制字符
  的 email，防 principal 注入）。
- `upsert_allowed_signer(path, email, key)` 幂等写入：已存在完全相同行时
  **不改写文件**（`changed = false`）；同 email 旧行被替换/去重；其它行与注释
  保留；返回 `AllowedSignersUpdate { path, line, changed, entry_count }`。
  `remove_allowed_signer(path, email)` 删除该 email 条目。
- `detect_ssh_keygen_program()` 探测 `PATH` / Windows Git / OpenSSH 位置。

## SSH agent 与密钥列表（`ssh_agent` 模块）

- `list_ssh_agent_keys()` / `list_ssh_agent_keys_with(&SshAgentOptions)`：
  执行 `ssh-add -l` 解析 `<bits> <fingerprint> [comment] [(KEYTYPE)]` 为
  `SshAgentKey { bits, fingerprint, comment, key_type }`，映射
  `ED25519`/`RSA`/`ECDSA`/`ED25519-SK` 等到 OpenSSH key 类型名。
  返回 `SshAgentInfo { auth_sock, state, keys, message }`：
  - exit 0 且有身份 → `SshAgentState::IdentitiesLoaded`；
  - exit 1 / `The agent has no identities.` → `NoIdentities`（`Ok`，空 keys）；
  - exit 2 / `Could not open a connection...` 等无 agent 文本 → `NoAgent`
    （`Ok`，空 keys）；
  - `ssh-add` 缺失 → `SigningError::ToolNotFound`；其它异常非零退出 →
    `SigningError::CommandFailed`。
  `SSH_AUTH_SOCK` 由 `ssh_auth_sock()` 读取（空串视为无），
  `ssh_auth_sock_from(Option<&OsStr>)` 为纯函数；`SshAgentOptions` 可注入
  `ssh_add_program` 与 `auth_sock`。
- `list_ssh_keys(ssh_dir)` / `list_ssh_keys_with(ssh_dir, &SshKeyListOptions)`：
  合并 `ssh_dir` 下 `*.pub`（路径、comment、`ssh-keygen -lf` 指纹）与 agent
  已加载身份，返回 `SshKeyListing { keys, agent, warnings }`；
  `SshKeyEntry { path: Option<PathBuf>, key_type, key_data: Option<String>,
  comment, fingerprint, in_agent }`。磁盘 key 按文件名排序在前，agent-only key
  `path = None` 追加在后；指纹匹配决定 `in_agent`（无指纹时退化为
  comment + key_type 匹配）。目录不存在、无 key、畸形 `.pub`、指纹失败、
  `ssh-add` 缺失/异常均不整体失败：记入 `warnings`，agent 缺失/异常时
  `agent.state = Unavailable`，磁盘 key 仍返回且 `in_agent = false`。
- `detect_ssh_add_program()` 探测 `PATH` / Windows Git / OpenSSH 位置。

## git config 读写（`config` 模块）

- 键常量：`gpg.format`、`user.signingkey`、`commit.gpgsign`、`tag.gpgsign`、
  `gpg.program`、`gpg.ssh.program`、`gpg.ssh.allowedSignersFile`
  （`SIGNING_CONFIG_KEYS`）。
- `GitConfig::new(repo)` / `GitConfig::global()` + `with_env(key, value)`
  （测试隔离 `GIT_CONFIG_GLOBAL` / `GIT_CONFIG_NOSYSTEM`）。
- 读：`get(key, scope)`（`git config [--global|--local] --get <key>`，exit 1 →
  `None`）、`get_with_origin(key, scope)`（`--show-origin --get`，返回
  `GitConfigValue { key, value, origin }`）、`read_signing_settings(scope)`
  （`None` 为 git 生效值，解析 bool 与 format，非法 bool 返回
  `InvalidConfigValue`）。
- 写：`set(key, value, scope)`、`unset(key, scope)`（缺失视为幂等）。
  全部经 `git config` 子进程 argv 数组，显式 `--global` / `--local`；local 无 repo
  在 spawn 前拒绝；值含 NUL/换行拒绝。
- **写前 plan + 显式 apply**：`plan_signing_config(scope, &SigningConfig)` 返回
  `SigningConfigPlan { scope, settings: Vec<PlannedGitConfig { key, value,
  previous, changed }> }`，只读不写；`apply_signing_config_plan(&plan)` 只写入
  `changed = true` 的项；`apply_signing_config(scope, &config)` = plan + apply。
  `signing_config_settings(&config)` 为纯函数预览。`SigningFormat::Off` 生成空
  plan，**不修改用户 git config**。

## 本地验证（`verify` 模块）

- `parse_git_goodness(code)` / `SigningStatus::from_git_code`：`G` Good、`B` Bad、
  `U` Unknown、`X` ExpiredSignature、`Y` ExpiredKey、`R` RevokedKey、`E`
  MissingKey、`N` Unsigned、其它 `Other(char)`；空串 Unknown。
- `parse_git_log_signature(stdout)` 解析
  `git log -1 --format=%G?%x1f%GS%x1f%GK%x1f%GP%x1f%GF`（字段含 signer / key id /
  fingerprint）。
- `parse_verify_output(output)` 解析 `git verify-commit` /
  `git verify-tag` 人类可读输出（GPG `Good signature from "..."`、`using ... key
  <fpr>`；SSH `Good "git" signature for <email> with ... key SHA256:...`；
  BAD/无签名/缺公钥/过期/吊销/No principal matched 等）。
- `verify_commit(repo, rev)` / `verify_commit_with(repo, rev, &VerifyOptions)`：
  `%G?` 定状态，`git verify-commit` 补详情与 `output`；无签名提交直接
  `Unsigned`、不调用签名器。`verify_tag` / `verify_tag_with` 走
  `git verify-tag <tag>`（轻量 tag 与未签名附注 tag → `Unsigned`；不存在 →
  `SigningError::NotFound`）。
- `VerifyOptions { allowed_signers_file, gpg_program, ssh_program }` 以
  `git -c ...` 覆盖配置（不改用户配置）。
- **SSH 缺失提示**：当 `gpg.format=ssh` 或输出为 SSH 签名时，若
  `gpg.ssh.allowedSignersFile` 未配置/文件不存在/无匹配 principal，`SignatureInfo.hint`
  给出可操作提示（含具体路径）。
- revision 校验：空、前导 `-`、空白/控制字符在 spawn 前拒绝，防选项注入。

## 签名参数 helper（`args` 模块）

- `commit_sign_args(sign: Option<bool>) -> Vec<String>`：`None` → 空，
  `Some(true)` → `["-S"]`，`Some(false)` → `["--no-gpg-sign"]`。
- `tag_sign_args(sign: bool) -> Vec<String>`：`true` → `["-s"]`。

## 实测与未验证

实测环境（本机 Windows）：`rustc 1.101.0`，`git version 2.55.0.windows.3`，
`gpg (GnuPG) 2.4.9`（Git for Windows 自带 `C:\Program Files\Git\usr\bin\gpg.exe`），
`ssh-keygen`（System32 OpenSSH / Git usr/bin）。

- **真实 GPG 端到端已实测**：`crates/signing/tests/signing_e2e.rs`
  `gpg_discovery_generation_and_real_signing` 在临时 GNUPGHOME 中调用
  `generate_gpg_key_with` 生成 ed25519 key → `list_secret_keys_with` 与
  `parse_colons` 回读一致 → 通过 `gpg.program` 包装脚本做真实 `git commit`
  与 `git tag -s` → `git log --format=%G? = G`、`verify_commit` /
  `verify_tag` 返回 `Good` 且 signer/key_id/fingerprint 与生成 key 一致。
  若运行环境无 gpg，该测试打印 `skip: gpg not found...` 并返回（不冒充通过）。
- **真实 SSH 端到端已实测**：`ssh_discovery_allowed_signers_config_and_real_signing`
  用 `ssh-keygen` 生成临时 ed25519 key → 发现 `.pub` 与 `ssh-keygen -lf` 指纹 →
  幂等写 `allowed_signers` → 通过本 crate config plan/apply 写入仓库 local →
  真实 `git commit`（`commit.gpgsign=true`）与 `git tag -s` → `verify_commit` /
  `verify_tag` Good、signer/fingerprint 一致；缺失 allowed_signers 文件与不匹配
  key 的 hint 路径也实测。另用 fixture 断言未签名/轻量 tag、不存在 tag 与
  `--no-gpg-sign` 未签名提交。
- git config roundtrip（临时 `GIT_CONFIG_GLOBAL` 与临时仓库 local）、
  `--show-origin`、plan 只读/幂等 apply、`Off` 不改配置、非法 bool 拒绝均已实测。
- gpg colons fixture（多 UID / 子密钥 / 过期 / 多主键 / 转义 UID / 无邮箱）与
  `%G?` G/B/U/X/Y/R/E/N + 未知码、`verify-commit`/`verify-tag` 输出解析 fixture
  均为单测。
- SSH agent / 密钥合并已实测（`crates/signing/tests/tool_env.rs`）：真实
  `ssh-keygen` 生成两把 ed25519 key + fake `ssh-add` shim（已加载两把身份：一把
  匹配磁盘 key、一把 agent-only；另测 no-agent exit 2、no-identities exit 1、
  未知失败 exit 42、缺失 `.ssh` 目录、畸形 `.pub`）→ `list_ssh_keys_with`
  合并结果、`in_agent` 标记、`warnings` 与 `SSH_AUTH_SOCK` 透传均通过；默认
  `list_ssh_agent_keys()` / `list_ssh_keys()` 在本机真实 agent 上冒烟通过。
  GPG 环境检查用 fake gpg shim 解析 `9.9.9`、缺失路径 `ToolNotFound` 与真实
  `gpg --version`（本机 GnuPG 2.4.9）实测。
- **未验证 / 限制**：
  - 交互式 pinentry（取消/输入密码）弹窗本身、硬件 key（YubiKey）、ssh-agent
    委托签名、key 实际过期/吊销后的真实签名未实测；`KeyExpired` /
    `PinentryCancelled` 仅由输出 fixture 单测与 git/gpg 错误文本分类覆盖。
    真实 ssh-agent 加载/删除 key（`ssh-add add/del`）未由本 crate 执行（只读探测
    `-l`）；agent-only key 的 `key_data` 为 `None`（`ssh-add -l` 不提供 blob）。
  - `gpg --batch --generate-key` 带 passphrase 的参数路径未实测（仅无口令 key
    实测）；`render_gpg_batch_params` 有单测。
  - 非英文 locale 下 git/gpg 的英文错误关键字可能不命中；`%G?` 状态码与
    `verify-*` 退出码本身与语言无关。CI 的 Linux/macOS 若无 gpg（或 Git 不支持
    SSH 签名），对应真实端到端测试会显式 skip，本机结果不能替代 Unix 真机验证。
  - GitHub 公钥上传、Verified API、UI 徽标与 Preferences 面板未实现
    （后续独立 issue）。
