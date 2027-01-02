# crates/updater — Bosk 应用内更新器（issue #41 / #47）

Rust crate 包名 `updater`，CLI/更新助手二进制 `bosk-updater`。负责 Bosk 的通道选择、manifest
检查、流式下载与 SHA-256 + Ed25519/minisign 验签、原子替换安装/健康检查/自动回滚，以及
**灰度分批、版本冻结、最低安全版本、yanked 撤版回滚与更新历史**。不依赖 UI，可在任意宿主进程或
CLI 中调用。

## 能力概览

- **通道与设置**：`stable` / `beta`；读取并兼容 `<state-dir>/settings.json` 的扁平 `update.*`
  键（既有六键 + 可选 `update.rollout_cohort`），只增改 `update.*` 且沿用 secret 键守卫。
- **检查更新**：`Updater::check()` 返回 `CheckOutcome`：
  - `UpdateAvailable(UpdateAvailable)`：有可用新版本；
  - `UpToDate`：无更高版本（或当前版本被 yanked/被策略拦截时不会返回此变体，见下）；
  - `NotInRollout(NotInRollout)`：有新版本但未命中灰度发布（不下载不安装）；
  - `Frozen(UpdateBlocked)`：有新版本但处于版本冻结期（不下载不安装）；
  - `RollbackRequired(RollbackDirective)`：当前运行版本已被撤回（yanked），拒绝继续使用并给出
    旧版本备份回滚指令或手动回滚提示。
- **下载与校验**：`Updater::download()` 流式下载到 staging（`.part` → 校验 → 就位），强制
  SHA-256 匹配；Ed25519 detached 与 minisign `.minisig`（`ED`/`Ed`）验签；`require_signature`
  强制策略。下载阶段复核灰度/冻结/yanked 门禁，未通过不发起任何下载请求。
- **安装与回滚**：显式 `Updater::install_and_restart()` 派生独立 `bosk-updater --apply-update`
  助手，等待旧 PID 退出 → 同卷复制 → 旧目录 rename 备份 → 新目录就位 → 健康检查 → 拉起新版本；
  失败（含健康检查退出码 42）自动回滚并拉起旧版。`ApplyPlan` 内嵌灰度快照，apply 阶段复核
  未命中则拒绝安装且不触碰目标目录。支持手动/按指令回滚：`Updater::rollback_to_previous()`、
  `Updater::apply_rollback_directive()`、`bosk-updater rollback`（可省略 `--backup` 自动使用
  状态文件中的旧版本备份）。
- **绝不自动安装**：定时检查（`PeriodicUpdateChecker`）只检查与发事件提示，从不自动下载/安装。

## Manifest 策略字段（issue #47）

适用于 `version.json`、多平台清单、GitHub Releases 列表，或 `{"releases": [...], ...}` 包装
对象（外层策略字段作为全局默认，release 对象可带自身策略字段；单对象清单直接写顶层字段）。

### `rollout`：灰度分批

```json
{
  "version": "0.2.0",
  "artifacts": [{ "name": "bosk-0.2.0-windows-x86_64.zip", "sha256": "…", "bytes": 123456 }],
  "rollout": {
    "percentage": 25,
    "salt": "bosk-0.2.0-rollout-v1",
    "cohorts": ["internal", "canary"],
    "channels": ["stable", "beta"],
    "min_version": "0.1.0",
    "max_version": "0.1.9",
    "freeze": false,
    "reason": "0.2.0 staged rollout"
  }
}
```

| 字段 | 类型/默认 | 说明 |
| --- | --- | --- |
| `percentage` | 0–100 整数，默认 100 | 命中条件 `bucket < percentage`；0 表示无人命中，100 表示全部命中（仍受其余过滤条件约束） |
| `salt` | 字符串，默认 `""` | 与安装 ID 拼接后做分桶哈希；发布方换 salt 可重新洗牌 |
| `cohorts` | 字符串数组，可选 | 非空时为白名单：安装的 `update.rollout_cohort`（或 `UpdaterConfig.rollout_cohort`）必须在列表内 |
| `channels` | `"stable"` / `"beta"` 数组，可选 | 非空时为白名单：当前更新通道必须在列表内 |
| `min_version` / `max_version` | semver 字符串，可选 | 仅当前**已安装版本**在闭区间内的安装参与灰度 |
| `freeze` | bool，默认 `false` | 暂停灰度发布（`true` 时表现为 `Frozen` 拦截，原因可用 `reason`） |
| `reason` | 字符串，可选 | 策略说明（用于冻结/拦截原因展示） |

也支持简写：`"rollout": true`（100% 无过滤）、`"rollout": false`（0%）、`"rollout": 50`（50%）。

**安装 ID 与分桶算法**：

- 安装 ID 首次运行由 `ring::SystemRandom` 生成（`inst-<32 hex>`）并持久化到
  `updater-state.json` 的 `install_id`；后续检查/下载/安装沿用同一 ID。
- 测试或运维可用 `UpdaterConfig.install_id` / CLI `--install-id <id>` 显式覆盖（不落盘）。
- `rollout_bucket(install_id, salt) = SHA-256("{salt}:{install_id}")` 前 4 字节大端整数 `% 100`，
  结果 `0..=99`。同一安装 ID + salt 在任意检查间确定性一致，不同安装 ID 稳定分桶。
- 未命中返回 `CheckOutcome::NotInRollout`（字段：`current/latest/channel/bucket/percentage/salt/
  cohort/reason`），`download` 与 `apply` 阶段复核未命中则拒绝（`UpdaterError::NotInRollout`，
  不下载不安装）。

### `freeze`：版本冻结

```json
{
  "freeze": {
    "channels": ["stable"],
    "versions": [">=0.2.0 <0.3.0", "0.2.5"],
    "reason": "发布窗口冻结，等待评审"
  },
  "min_supported_version": "0.1.5"
}
```

- `freeze: true` 冻结全部通道/全部版本；`freeze: false` 不冻结。
- `freeze` 对象字段：`all`（bool）、`channels`（数组，空=全部通道）、`versions`（精确版本或
  比较器范围字符串/数组，支持 `>=` `>` `<=` `<` `=`，空白或逗号分隔，`*` 表示任意；空=全部
  版本）、`reason`。对象未给 `all` 且未给 `channels`/`versions` 时视为冻结全部。
- 冻结期间检查返回 `CheckOutcome::Frozen(UpdateBlocked)`（含 `latest/channel/reason/
  frozen_channels/frozen_versions/min_supported_version`），不下载不安装；下载/安装阶段复核
  也拒绝（`UpdaterError::UpdateFrozen`）。
- **最低安全版本 `min_supported_version`**：若当前版本 `< min_supported_version`，即使处于冻结期
  也允许升级到清单中 `>= min_supported_version` 的最低可用版本（`UpdateAvailable` 会带
  `freeze_reason` 标注「安全升级例外」并通过下载/安装门禁）；当前版本已达到或高于
  `min_supported_version` 时冻结照常拦截，绝不降级到更低版本。若清单中不存在 `>= min_supported_version`
  的可用版本，返回 `Frozen` 并说明原因。

### `yanked_versions` 与 `rollback_to`：撤版与回滚

```json
{
  "version": "0.2.1",
  "yanked_versions": ["0.2.0"],
  "rollback_to": "0.1.0",
  "artifacts": [...]
}
```

- 被 `yanked_versions` 命中的版本**不会**再被选为升级目标。
- 当前运行版本命中 `yanked_versions` 时，检查立即返回 `CheckOutcome::RollbackRequired`（即使
  清单中有更高版本也不继续升级）：
  - `RollbackDirective` 字段：`current`、`yanked_versions`、`rollback_to`、`action`
    （`backup_available` / `manual_required`）、`backup_path`、`backup_version`、`reason`、
    `message`；
  - 备份来源：状态文件 `last_install.backup_path` → `update_history` 中最近仍存在的备份；若
    `rollback_to` 指定版本则优先匹配该版本的备份（按 `previous_version`/`from_version` 或备份
    目录内 `version.json`）；找到备份时 `action=backup_available`，否则 `manual_required` 并给出
    手动回滚提示。
  - 回滚执行：`Updater::apply_rollback_directive(&directive, target, restart_exe, restart_args)`
    或 CLI `bosk-updater rollback --target <dir> [--restart-exe <exe>] [--reason <text>]`
    （省略 `--backup` 时自动使用状态文件中的旧版本备份），恢复旧版本并可选拉起旧进程，同时把
    `manual_rollback` 事件与原因写入更新历史。
- 既有自动回滚（健康检查失败退出码 42 / 拉起失败 → 自动恢复备份并重启旧版）保持可用，并在
  `update_history` 中记录 `auto_rolled_back` 与具体原因。

### `update_history` 与状态文件

`updater-state.json` 在既有字段（`last_check_*`、`last_download`、`last_install`）基础上增加：

- `install_id`：首次运行生成的安装 ID；
- `last_check_message`：最近检查的说明/拦截原因（灰度未命中、冻结原因、yanked 回滚提示）；
- `update_history`：最多保留 50 条，事件类型 `attempt` / `succeeded` / `failed` /
  `auto_rolled_back` / `rollback_requested` / `manual_rollback`，每条含 `timestamp_unix`、
  `from_version`、`to_version`、`backup_path`、`reason`、`message`。
- `last_install` 新增 `previous_version` 与 `reason` 字段（旧状态文件反序列化兼容，均有默认值）。

## 设置键（`<state-dir>/settings.json`，扁平 key map）

| 键 | 类型/默认 | 说明 |
| --- | --- | --- |
| `update.channel` | string，`"stable"` | `"stable"` / `"beta"` |
| `update.endpoint` | string，GitHub Releases API | manifest URL / GitHub Releases API；支持 `owner/repo` 与仓库 URL 简写；非回环强制 HTTPS |
| `update.auto_check` | bool，`true` | 是否允许定时检查（只提示，绝不自动安装） |
| `update.require_signature` | bool，`false` | 是否强制有效签名（需配置公钥） |
| `update.check_interval_hours` | int，`24` | 定时检查间隔小时数（>= 1） |
| `update.public_key` | string/null，null | Ed25519 原始公钥（base64/hex）或 minisign `.pub` 公钥 |
| `update.rollout_cohort` | string/null，null | 灰度分组名（匹配 manifest `rollout.cohorts`）；不破坏既有六键，不触发 secret 守卫 |

`update.rollout_cohort` 置 `null` 等价于清除该键（写入时移除，读取为 `None`）。

## CLI（`bosk-updater`）

```text
bosk-updater check [OPTIONS]
bosk-updater download [OPTIONS]
bosk-updater install-and-restart (--install-dir DIR | --target-exe FILE) [OPTIONS] [--wait]
bosk-updater --apply-update --plan FILE
bosk-updater rollback --target PATH [--backup PATH] [--reason TEXT] [--restart-exe FILE] [--restart-arg ARG ...]
bosk-updater state [--staging-dir DIR]
```

通用选项：`--endpoint URL`、`--channel stable|beta`、`--current-version VER`、`--settings-file FILE`、
`--staging-dir DIR`、`--public-key KEY`、`--require-signature`、`--install-id ID`、
`--rollout-cohort NAME`、`--request-timeout-secs N`。

- `check` 输出 `CheckOutcome` JSON（`update_available` / `up_to_date` / `not_in_rollout` /
  `frozen` / `rollback_required`），退出码 0；
- `download` / `install-and-restart` 对非 `UpdateAvailable` 结论输出对应结构化 JSON 且不下载不安装；
- `rollback` 省略 `--backup` 时读取状态文件备份自动回滚；`--reason` 写入更新历史。

## 库 API 摘要

- 门面：`Updater::{new, config, current_version, state, install_id, check, check_with_cancel,
  download, download_with_options, check_and_download, prepare_install, apply_now,
  install_and_restart, rollback, rollback_to_previous, apply_rollback_directive,
  schedule_check_once, start_periodic_checks, start_periodic_checks_from_settings}`。
- 策略类型（`updater::rollout` 及 crate 根重导出）：`RolloutPolicy`、`RolloutSummary`、
  `FreezePolicy`、`ManifestPolicy`、`VersionRange`、`NotInRollout`、`UpdateBlocked`、
  `RollbackDirective`、`RollbackAction`、`rollout_bucket`。
- 检查/安装结果：`CheckOutcome::{UpdateAvailable, UpToDate, NotInRollout, Frozen,
  RollbackRequired}`、`UpdateAvailable`、`DownloadedUpdate`、`ApplyPlan`、`ApplyReport`。
- 状态：`UpdaterState`、`UpdateHistoryEntry`、`UpdateHistoryEvent`、`InstallRecord`、
  `InstallStatus`。
- 定时事件：`UpdateEvent::{CheckStarted, UpdateAvailable, UpToDate, NotInRollout, Frozen,
  RollbackRequired, CheckFailed}`（只提示）。
- 错误：`UpdaterError` 新增 `NotInRollout { reason, bucket, percentage }`、
  `UpdateFrozen { reason }`、`VersionYanked { version, rollback_to, message }`。

## 测试

```bash
cargo fmt --all -- --check
cargo build --release -p updater
cargo test -p updater
cargo clippy -p updater --all-targets -- -D warnings
cargo deny check
bash scripts/check-r6-source-refs.sh
```

- 单元测试（src 内）：分桶稳定性/覆盖度、版本范围解析、灰度过滤条件、冻结选择器、配置键兼容。
- `tests/rollout_policy.rs`：真实本地 HTTP mock + 临时目录/状态文件，覆盖 0%/100%/部分命中与
  安装 ID 持久化、通道/分组/版本范围过滤、`rollout.freeze`、下载/安装准备/apply 三阶段门禁
  （含篡改计划拒绝安装）、全冻结/按通道/按版本冻结、`min_supported_version` 安全升级与禁降级、
  yanked 指令（有备份/无备份/`rollback_to` 匹配历史备份）、更新历史与定时事件。
- `tests/rollout_e2e.rs`：真实 `rustc` 编译 0.1.0/0.2.0 桩进程 + 真实 CLI/更新助手跨进程演练——
  灰度未命中不下载不安装且旧目录保持 0.1.0、命中真实升级并自报 0.2.0、冻结时 `check`/`download`/
  `install-and-restart` 全部拒绝、0.2.0 被 yanked 后真实 `check` 返回回滚指令并由真实 `rollback`
  CLI 恢复 0.1.0 且拉起旧二进制自报 0.1.0（状态历史记录原因）。
- 既有测试（`manifest_and_check`、`download_verify`、`install_and_schedule`、`process_e2e`）保持
  全绿，其中跨进程健康检查 exit 42 自动回滚测试额外校验 `update_history` 的
  `auto_rolled_back` 原因。
- 跨平台：CI 三平台（ubuntu / windows / macos）执行 `cargo test -p updater`；Linux/macOS 使用
  同一套真实桩进程与本地 HTTP 夹具。

## 边界与未验证项

- 本 crate 不接入 UI 展示层；面板提示由 `ui-workbench` 后续接入。
- 差分增量更新不在本 crate 范围内。
- 真实 GitHub Release 公网下载、macOS/Linux 真机 GUI 安装目录替换、受信代码签名证书链联调
  未在本机验证（由 CI/发布流程覆盖的范围以当次 CI 为准）。
