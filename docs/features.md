# 功能现状与已知限制

本页按模块列出 Bosk 仓库当前（`main` `a5f5c89`，PR #122 合并后）已实现的功能、入口、对应 crate/issue 与已知限制。状态术语：

- **已接入 UI**：在 `ui-workbench` 或独立 bin 中有可点击/可操作的入口。
- **核心已实现，UI 待接线**：crate 已交付 API 与测试，但 Workbench / 正式入口尚未消费。
- **未实现 / 占位**：代码中不存在，或设置项只存储不生效。
- **未验证**：缺少该环境/路径的实测证据。

> 本次文档任务（#56）只改文档，未运行 GUI 真机。以下功能判断依据仓库源码、crate README 与 CI 配置；真机验证范围见 §12。

## 1. 工作台壳层与布局

| 功能 | 状态 | 说明 / 证据 |
| --- | --- | --- |
| 多仓库标签（一个仓库一个标签） | 已接入 UI | 位置参数传入仓库；同名路径复用已存布局；`Ctrl/Cmd+1..9` 切签（见 [shortcuts.md](shortcuts.md)）。 |
| Dock 布局（左 Sidebar、中 Commit Graph/PR、底 Diff/Status/Commit/Conflict） | 已接入 UI | GPUI Kit `DockArea`，布局可拖拽/停靠/切页；面板名冻结写入 `workbench-layout.json`。 |
| 布局持久化与恢复 | 已接入 UI | 400ms 去抖、临时文件 + rename 原子写入；`General → 记住标签页与布局` 关闭后启动不恢复；损坏 JSON 回退默认不 panic。 |
| 虚拟列表纪律 | 已接入 UI | 超过 100 行一律走 `virtual_list`（Commit 列表、Status、PR 列表、通知、My Work、暂存列表等）。 |
| Preferences 入口 | 已接入 UI | `Ctrl/Cmd+,` 或标签条 `Preferences (Ctrl+,)` 按钮打开对话框。 |
| 打开文件夹 / 克隆仓库 / 拖拽打开 / 标签关闭与新增按钮 | 未实现 | 当前只能命令行传入仓库，或经 PR checkout/worktree 打开新标签；`open_repo_in_workbench` 供内部使用。 |
| 多窗口 | 未实现 | 单窗口多标签。 |

## 2. Commit Graph

| 功能 | 状态 | 说明 |
| --- | --- | --- |
| 流式提交加载 + 泳道图 | 已接入 UI | `git-engine` gix 流式读取 + `git-graph` 窗口化泳道状态机 + GPUI 虚拟 List/canvas；默认窗口 `COMMIT_GRAPH_WINDOW = 100_000`。 |
| hash 前缀 / 分支名 / 标签名跳转 | 已接入 UI | 顶部输入框回车；hash 仅查已加载窗口；分支/标签窗口未命中会后台 `list_refs` 解析 tip，窗口外明确提示。 |
| ref 装饰与 PR 状态徽标 | 已接入 UI | 本地分支（HEAD 用不同配色）/远程分支/标签 chip；本地分支行显示关联 PR 徽标（与 PR Hub 共享快照）。 |
| commit subject 中 `#123` issue 链接 | 已接入 UI | 通过 `github::links` 解析；需 PR Hub 快照可用（能识别仓库 GitHub remote），否则不渲染链接。 |
| 本地签名徽标 | 已接入 UI | 后台批量读取 `%G?` / `verify-commit` 状态，行内显示 Good/Bad/Unknown/Unsigned 等徽标与 signer。 |
| 写后刷新 | 已接入 UI | Commit 成功、暂存等写操作后刷新 Status/Sidebar refs 并重载提交流。 |
| 初始提交数设置 / 懒加载更早历史 | 占位 | `initial_commit_count` / `lazy_load_history` 仅存储，当前窗口固定上限 100,000，无滚动按需补拉。 |
| 时钟倒流仓库拓扑 | 已知限制 | 默认按提交时间流式排序（等价 `Sorting::ByCommitTime`），时钟倒流可能出孤泳道；`--verify` 可用于与 `git rev-list --date-order` 对照。 |

## 3. Sidebar

| 功能 | 状态 | 说明 |
| --- | --- | --- |
| 本地分支 / 远程分支（按 remote 分组）/ 标签树 | 已接入 UI | 后台 `list_refs` 加载；annotated tag 用 peeled commit 跳转。 |
| 过滤搜索 | 已接入 UI | 大小写不敏感子串过滤，只保留命中分组并自动展开，命中高亮。 |
| 虚拟 Tree | 已接入 UI | GPUI Kit 虚拟 `Tree`，只对可视区渲染。 |
| 点击/右键跳转 Commit Graph、复制名称 | 已接入 UI | 右键菜单 + `Shift+F10` 键盘导航（组件能力）。 |
| 分支操作（Checkout / Merge / Rebase / Delete） | 未实现（禁用占位） | 菜单项 `disabled(true)`；核心写 API 在 `git-write` 已交付。 |
| watcher 自动刷新 refs | 部分 | 切标签与手动刷新已接线；`refresh_refs` 预留 watcher 钩子，但当前 refs 监听未独立接入 watcher。 |

## 4. Diff 视图

| 功能 | 状态 | 说明 |
| --- | --- | --- |
| 选中 commit 的文件列表 + Diff | 已接入 UI | `git diff-tree --numstat -z` + `git diff-tree -p -M -U3`，后台执行，旧任务经 `LatestSlot` epoch 取消并终止进程树。 |
| Split / Unified 切换、折叠/展开上下文、变更跳转 | 已接入 UI | GPUI Kit `Diff` 组件 + 工具栏按钮。 |
| 大 diff 降级 | 已接入 UI | patch > 20 MiB 转入按文件惰性加载；单行 > 20k 字符降级纯行 diff；二进制文件提示卡。 |
| 文件级缓存/LRU | 已接入 UI | 缓存上限常量 `DIFF_CACHE_MAX_ENTRIES` / `DIFF_CACHE_MAX_PATCH_BYTES`。 |
| 行 / hunk 暂存按钮（在 Diff 中直接暂存） | 未接入 Workbench | 引擎在 `diff-core`（#22/#23）已交付；`ui-diff` 有行选区暂存演示（`--repo` + 暂存选区按钮 + `git diff --cached` 校验）。Workbench 目前只有 Status 面板整文件暂存。 |
| 在 Diff 中编辑代码 | 未实现 | 只读审查+暂存定位；外部编辑器打开也是占位（#46）。 |

## 5. Status 与暂存

| 功能 | 状态 | 说明 |
| --- | --- | --- |
| 四分组展示（Unmerged / Staged / Unstaged / Untracked） | 已接入 UI | 状态字母 M/A/D/R/C/T/U/`?`；同一文件可同时出现在 Staged 与 Unstaged；rename 显示 `old → new`。 |
| watcher 防抖自动刷新 + 手动刷新 | 已接入 UI | 仅活动标签启动 watcher；800ms 防抖合并；刷新与在飞扫描合并。 |
| 操作后刷新共享快照 | 已接入 UI | Status 与 Commit 面板共享 `CommitGraphSession` 的 status 快照。 |
| 暂存 / 取消暂存（整文件） | 已接入 UI（#115 / #112） | 每行按钮 + 全部暂存 / 全部取消暂存；经 `git-write::stage_paths` / `unstage_paths` / `stage_all` / `unstage_all`，后台线程执行，`index.lock` 退避重试，失败红色错误条。 |
| 行 / hunk 暂存与取消暂存（UI） | 核心已实现，UI 待接线 | `diff-core` 统一 `StageRequest`/`StageSelection`/`PatchBuilder`/`stage`/`unstage`（#22），648 例边界黄金测试（#23）全绿。 |
| 大列表虚拟化 | 已接入 UI | 固定行高虚拟列表；50k 脏区不铺进元素树。 |

## 6. 提交 / Amend 面板

| 功能 | 状态 | 说明 |
| --- | --- | --- |
| 已暂存文件列表 | 已接入 UI | 复用 Status 快照的 staged 分组，虚拟列表。 |
| 多行提交信息 | 已接入 UI | `Textarea`；支持中文/多行；不内置标尺（设置项占位）。 |
| Amend / allow-empty / 签名三档 | 已接入 UI | 签名三档 `默认` / `是 -S` / `否 --no-gpg-sign`；一次提交后清空一次性选项。 |
| 提交执行 | 已接入 UI | `git-write::GitCliWriteEngine::commit`：临时文件 `-F`、`GIT_EDITOR=true`、不传 `--no-verify`；后台线程。 |
| 成功反馈 | 已接入 UI | 显示提交 `oid` 与 git 实际写入的 `final_message`（hooks 改写后）；刷新 Status/refs/Commit Graph。 |
| 失败处理 | 已接入 UI | 钩子拒绝 / 签名失败 / 失败分类展示，钩子输出可滚动，草稿保留；不自动降级签名、不自动重试。 |
| 按仓库草稿 | 已接入 UI | 进程内 Global `CommitDraftStore`，切标签/切仓库/布局恢复不丢；**退出进程后不持久化**。 |
| 自定义 author / 提交模板 UI / 内置编辑器 | 未实现 | — |

## 7. 冲突解决

| 功能 | 状态 | 说明 |
| --- | --- | --- |
| 冲突状态检测与横幅 | 已接入 UI | 顶部横幅显示进行中的 merge/rebase/cherry-pick/revert 摘要；点「打开冲突面板」。 |
| 三方 diff3 可视化 | 已接入 UI | 权威数据来自 `conflict` 的 index stage 1/2/3；渲染成 diff3 文本交给 GPUI Kit `DiffConflict`；rebase 下用「当前(HEAD/upstream)」/「传入(rebase 源)」标签。 |
| 逐 hunk Ours / Theirs / Both / Manual 与全取一侧 | 已接入 UI | 选择只改内存状态；组装只走 `conflict::resolve_file`。 |
| 显式写入工作区（不暂存）、标记已解决（git add）、Continue、Abort | 已接入 UI | 全部显式按钮，不自动 add/continue；`conflict::apply_resolved_file` / `stage_resolved` / `continue_operation` / `abort_operation`。 |
| Quick Sync 冲突横幅 | 已接入 UI（只读） | 读取 `<gitdir>/bosk-sync-state` 显示 rebase/stash 状态。 |
| Quick Sync Continue 收尾（push + stash pop） | 未接线 | 冲突面板 Continue 只调用 `conflict::continue_operation`；`batch-engine::continue_sync` 收尾留待 Quick Sync UI 握手。 |
| AI 冲突合并 | 未实现 | 规划 §10.6（v1.1），无 AI provider/密钥/同意流程。 |

## 8. 提交 / 标签签名

| 功能 | 状态 | 说明 |
| --- | --- | --- |
| Commit Signing 设置页 | 已接入 UI（#105） | Preferences → Commit Signing：全局/仓库级作用域、格式 off/openpgp/ssh、是否默认签提交/标签、GPG program、SSH program、allowed_signers 路径。 |
| GPG / SSH key 发现 | 已接入 UI | 调用 `signing` crate：`gpg --list-secret-keys --with-colons`、`~/.ssh/*.pub`、`ssh-keygen -lf`。 |
| allowed_signers 维护 | 已接入 UI | 幂等 upsert / remove。 |
| git config plan 预览与显式 apply | 已接入 UI | 先列出键/旧值/新值，用户点击应用才写 git config；可恢复继承。 |
| GitHub 公钥上传 / 比对 / 删除 | 已接入 UI | `GET/POST/DELETE /user/gpg_keys`、`/user/ssh_signing_keys`；未连接 GitHub 时明确提示。 |
| 提交列表签名徽标 | 已接入 UI | 本地 `%G?` / `verify-commit` 解析。 |
| GitHub 提交验证徽标 | 已接入 UI | 仅当 GitHub API `verified=true` 显示 Verified，否则 Unverified + 原因诊断；绝不伪造。 |
| X.509 签名 | 未实现 | `SigningFormat::parse` 不支持 `x509`。 |
| 私钥 / passphrase 存储 | 设计上禁止 | 只保存 key 标识/公钥/程序路径；pinentry 由系统 `gpg` 处理。 |

## 9. 多身份与仓库级配置

| 功能 | 状态 | 说明 |
| --- | --- | --- |
| Preferences → Identities | 已接入 UI（#92） | profile 增删改、默认 profile、目录 glob 规则、remote URL 规则、SSH key 扫描与检查。 |
| 解析与显示 | 已接入 UI | 优先级：仓库显式绑定 > 目录规则 > remote 规则 > 默认 profile；状态栏显示活动标签生效身份与来源；命中规则自动套用并顶部提示。 |
| 仓库显式绑定 / 解绑 | 已接入 UI | 写 `<repo>/.git/bosk-settings.json` `identity.profile`（合并写入保留其它键）。 |
| git config 对照 | 已接入 UI | `git config --show-origin` 生效值对照。 |
| 同步到 git config | 已接入 UI，默认关闭 | 显式开关；includeIf plan 预览 / apply / revert；repo-local 同步 plan/apply/revert；只动 Bosk 标记块。 |
| 私钥/凭据账户 | 占位 | `credential_account` 为占位字段；不保存私钥/passphrase。 |
| SSH 权限检查（Windows） | 已知限制 | Unix 检查 600/700；Windows 跳过并在 UI 注明。 |

## 10. GitHub 集成

| 功能 | 状态 | 说明 |
| --- | --- | --- |
| 账号连接 | 已接入 UI（#65） | OAuth Device Flow（需配置 OAuth App client_id 或 `BOSK_GITHUB_CLIENT_ID`）、Fine-grained PAT、导入 `gh auth token`；token 只存 OS keychain；支持 github.com 与 GitHub Enterprise host。 |
| 断开连接 | 已接入 UI | 删除 keychain token，清空 settings 登录元数据。 |
| PR 面板（只读基础） | 已接入 UI（#66） | 自动识别仓库 GitHub remote、读取 keychain token；Open / Draft / Merged / Closed 过滤；虚拟列表；详情只读元数据（reviewers/assignees/labels/milestone/base/head/mergeability）；checks 汇总与条目；PR diff（文件列表 + GPUI Diff，分页/大小上限降级）；60s 自动刷新限频 + 手动刷新；在浏览器中打开。 |
| 分支 ↔ PR 关联徽标 | 已接入 UI | 按 head repo/分支匹配（fork PR 区分 head repo full_name）；Commit 行与 PR 面板徽标。 |
| PR 写操作 | 已接入 UI（#67） | 新建 PR、评论、审核（approve / request changes / comment）、行内评论 + suggestion、编辑元数据、合并（merge commit / squash / rebase + 删分支选项）、关闭、rerun checks、删除本地分支；**全部先弹确认对话框**，成功后自动刷新；服务端拒绝原因分类展示（保护/必需 checks/冲突/权限/rate limit），不绕过、不 force。 |
| PR checkout / worktree | 已接入 UI | fetch PR ref + 创建本地跟踪分支或新增 worktree；成功后可在 Workbench 打开标签。 |
| 分支清理 | 已接入 UI | 已合并 PR 匹配本地分支（覆盖 squash/rebase merge），删除仅针对本地分支且必须显式确认；不自动执行。 |
| 通知中心 | 已接入 UI（#68） | 仅轮询已打开仓库标签的 open PR 状态变化：review requested / approved / changes requested / checks failed；默认 20s 限频；未读计数徽标、全部已读、点击跳转切标签并选中 PR。 |
| OS 系统 toast | 未实现 | 仅应用内通知中心 + 徽标；代码中明确注明不引入跨平台新依赖。 |
| My Work 收件箱 | 已接入 UI（#68） | 单次 GraphQL 拉取我的 PR / 待我 review / assigned（每类 page size 50）；客户端筛选「全部 / 我的 PR / 待我 Review / Assigned」；30s 自动刷新限频；点击条目跳转对应仓库标签并打开 PR（未打开仓库则提示）。 |
| commit `#123` 链接解析 | 核心已实现，UI 部分接入 | `github::links` 解析；Commit Graph subject 中使用；PR 面板/其它文本中的 `#123` 链接未逐一接线。 |
| Checks rerun | 已接入 UI | `plan_check_rerun` / rerun workflow run / failed jobs / check-run rerequest；确认后发送并刷新。 |
| GitHub App User Access Token | 未实现 | `AuthMethod::GitHubAppUser` 仅预留。 |
| GitLab | 未实现 | 规划中可选，代码无实现。 |

## 11. 设置 / Preferences（#63）

9 个页签（`preferences_pages()`）：General、Git、Commit Signing、Identities、Accounts & Profiles、External Tools、Appearance、Repository、Advanced。

| 页签 | 已接线的行为 | 仅存储 / 占位（未接线） |
| --- | --- | --- |
| General | `remember_tabs` 已接入布局恢复；AutoCRLF / Windows longpaths 等字段可存值 | 自动 fetch 间隔（等 #61）、Auto-Prune、默认分支名、默认克隆目录、删除 `.orig`、初始提交数、懒加载历史；忘记所有凭据按钮 disabled |
| Git | 读写 Bosk 设置层（`user.name` / `user.email` 等） | 写入 `git config` 的按钮 disabled（签名/身份页有各自显式同步流程）；自定义环境变量由后续执行层消费 |
| Commit Signing | 签名格式/作用域/默认开关、key 发现、allowed_signers、plan/apply、GitHub 公钥上传/比对/删除 | 见 §8 |
| Identities | profile / 规则 / SSH key 检查 / 同步开关与 plan/apply/revert | 见 §9 |
| Accounts & Profiles | GitHub 账号连接/断开、host 与 OAuth App client_id | Profiles 与 SSH 密钥管理按钮 disabled（P2 占位；身份管理已移至 Identities 页） |
| External Tools | 字段保存 | 外部编辑器、默认终端、外部 Diff/Merge 工具及参数、自定义命令与快捷键——全部等待执行层（#46 等） |
| Appearance | 字段保存 | 主题切换（#39）、日期格式、提交信息 ruler、Diff 字号/Tab/换行/行号/语法高亮/视图模式——等下游消费 |
| Repository | 仓库路径、Identity 分组（生效身份/绑定/git config 对照）、`user.name`/`user.email`/`auto fetch`/`auto prune` 仓库级覆盖与「恢复继承」 | 覆盖值仅存储，待对应功能接线 |
| Advanced | 显示存储路径与安全/导出说明 | 设置导出/导入操作未实现 |

存储规则：内置默认 < `<state-dir>/settings.json` < `<repo>/.git/bosk-settings.json`（仅 `repo_scoped_keys`）。敏感键（token/api_key/apikey/secret/password/credential）写入 JSON 层直接拒绝；导出脱敏常量已定义但导出动作未实现。

## 12. 核心已实现但 UI/入口未接线的能力

| 能力 | crate / issue | 已实现内容 | 未接入部分 |
| --- | --- | --- | --- |
| 远端 fetch/pull/push | `git-engine::remote` / #27 | 流式进度、取消/超时终止进程树、`GIT_TERMINAL_PROMPT=0` + `GIT_ASKPASS` 桥、keychain 存储、结果分类（up-to-date/fetched/fast-forward/rebased/merged/pushed/rejected/auth-failed/conflict）、autostash 可选 | Workbench 无 fetch/pull/push 按钮或进度面板 |
| 分支 / merge / rebase / stash / tag / reflog | `git-write` / #24 #25 #26 #28 #30 #31 #112 | 创建/删除/重命名/checkout/hook 安全、merge（默认/no-ff/ff-only）、rebase、交互式 todo rebase（Pick/Reword/Squash/Fixup/Drop）、冲突暂停后显式 continue/abort、stash list/push/apply/pop/drop（冲突保留 stash）、tag 轻量/附注/签名/推送/删除/list、reflog list/show/reset、index.lock 预检与重试 | Workbench 仅用其暂存与提交 API；其余无 UI（Sidebar 菜单为禁用占位） |
| 批量引擎 / Quick Sync / 推送自动同步 | `batch-engine` / #51 #52 #60 | Operation 计划、dry-run、预检分类（dirty/detached/in_progress/no_upstream/submodule_dirty）、每 gitdir 锁 + 并发上限、凭据代理、超时/取消、重试失败项、CSV；Quick Sync 守护状态机与持久化状态；推送时远端有更新自动 rebase/merge 策略 | 无批量操作 UI、Quick Sync UI、推送自动同步开关接线；仅冲突面板读取 Quick Sync 状态横幅 |
| 定时 fetch / 定时更新 | `sync-scheduler` / #61 #60 | 配置（间隔/auto_prune/remotes/FetchOnly/QuickSync/仓库覆盖）、stagger 错峰、休眠/时钟跳跃合并、失败退避 30s/2min/5min、每 gitdir 串行锁、离线跳过、状态快照文件 | 未被 `ui-workbench` 启动或消费；设置里的自动 fetch 字段尚未接线 |
| 目录扫描与仓库发现 | `workspace-scan` / #49 | 并行遍历、仓库根停止下探、submodule 分组、linked worktree 识别、bare 可配、环防护、剪枝/深度/并发配置、JSON 缓存、增量重扫 debouncer | 无扫描 UI / 打开目录流程；`batch-engine` 仅用其类型显式选择任务集合 |
| Blame | `blame` / #35 | 流式 `git blame --line-porcelain`、rev/行区间、`-M`/`-C`、取消终止进程树、有界内存、二进制检测、12k 行基准 | 无 blame 视图 UI |
| 文件历史 | `file-history` / #36 | `git log --follow --name-status -M`、rename/copy/delete、limit 截断、取消、diff 参数计划 | 无文件历史视图 UI |
| 历史搜索 | `history-search` / #44 | 作者/路径/消息/`-S`/`-G`、字面量/ERE 正则、`--all`、流式命中、limit+1 截断、取消、错误分类 | 无搜索面板/结果虚拟列表 UI |
| 崩溃日志与脱敏 | `crash-reporting` / #42 | 分级轮转日志（默认 1 MiB × 3）、URL/Bearer/Token/PEM 私钥等脱敏规则、全局 logger、panic hook（链式）与脱敏崩溃报告 | `ui-workbench` / `app` 尚未 `init` logger、未安装 panic hook；无上传后端与开关 UI |
| 身份核心 | `identity` / #70 | 模型/解析/规则/绑定/SSH 检查/includeIf 与 repo-local 同步计划 | 已接入 UI（见 §9），无主要缺口 |

## 13. 开发 / 验证 bin

| bin | 状态 | 说明 |
| --- | --- | --- |
| `ui-workbench` | 主要入口（实验性） | 见上文各模块；CLI 支持多仓库、`--state-dir`、bench 模式。 |
| `ui-diff` | Phase 0 验证切片 | GPUI Kit Diff 封装：2k/50k 合成 patch、`--patch-file`、`--repo` 工作区 diff、Split/Unified、折叠展开、滚动、帧测量、`--auto-stage A-B` 行选区暂存演示（经 `diff-core` + `git apply --cached` 校验）。 |
| `ui-graph` | Phase 0 验证切片 | 独立 commit graph：流式列表、泳道 canvas、hash/分支跳转、`--bench`、`--verify`（与 `git rev-list` 对照）。 |
| `bosk-app` | Phase 0 冒烟壳 | 一个窗口 + 文本输入框（IME 验证），无业务功能。 |
| `tools/bench-gen` | 基准夹具工具 | `gen-repo` / `gen-dirty`，独立 workspace。 |

## 14. 未实现 / 规划中

- **Phase 3 桌面体验**：命令面板（`Cmd/Ctrl+K`）、Vim 键位与全局快捷键系统、内嵌 PTY 终端、外部编辑器、多窗口、主题定制、系统托盘/通知。
- **Phase 3 分发**：macOS 公证、Windows 代码签名、Linux deb/AppImage/Flatpak、自动更新与灰度、发布流水线。
- **Phase 4**：GitLab 集成、插件系统、自动更新策略；历史搜索/Blame/文件历史 UI；PR 面板以外的跨仓库批量工作流。
- **AI**：AI 冲突合并（§10.6）、AI 生成 commit 信息（§10.7）；无 provider、keychain、同意与脱敏 UI。
- **应用生命周期**：单实例、深链、系统拖拽打开（§10.10）、应用内克隆/初始化仓库。
- **性能门禁**：bench 工具齐全，但 CI 未自动跑性能预算断言（§6.4 指标未作为门禁）。

## 15. 已知限制

1. **默认加载窗口**：Commit Graph 最多加载 100,000 条，窗口外需依赖后续懒加载（未实现）；hash 跳转仅限已加载窗口。
2. **Workbench Diff 只读**：不能在 Diff 里直接暂存行/hunk 或编辑文件。
3. **暂存错误恢复**：`index.lock` 冲突退避重试耗尽后需用户重试或手动处理，Bosk 不自动删锁。
4. **提交草稿仅进程内**：关闭应用后未提交的提交信息丢失。
5. **Quick Sync 冲突继续**：Continue 后不自动 push / stash pop（核心 `continue_sync` 未接线）。
6. **通知仅应用内**：无 OS toast；仅轮询已打开仓库标签的 open PR。
7. **GitHub 认证**：Device Flow 依赖外部 OAuth App client_id（仓库不内置）；token 需用户自备；GitHub App token 未实现。
8. **平台**：Windows UI 真机验证；Linux/macOS UI 真机未验证，Wayland/X11/IME/缩放周度冒烟为人工清单/占位 job。
9. **性能基准默认路径**：部分 bench 默认路径为开发者 Windows 路径，需显式传 `--repo`；RSS 需外部采样。
10. **依赖/许可证**：`gpui`/`gpui-kit` 为 pre-1.0，精确锁定版本；`MITNC-1.0` 非 OSI 许可，分发渠道需自行评估。

## 16. 验证状态

| 项目 | 结论 | 依据 |
| --- | --- | --- |
| CI 三平台编译 + clippy + test | 最近 main 合并（PR #122）全绿：rustfmt / cargo-deny / R6 / ubuntu-windows-macos build-test 均成功，周度冒烟占位 skipped | PR #122 `statusCheckRollup` |
| 单元/集成测试 | 各 crate 均有测试；核心 git 行为用真实 git 临时仓库；`ui-workbench` 16 个集成测试文件；`diff-core` 648 例暂存黄金测试 | 仓库源码与测试文件 |
| Windows 桌面 UI | 开发/验证主平台（真机路径集中在 Windows）；本次文档任务未重新运行 GUI | 源码注释与提交历史 |
| Linux / macOS 桌面 UI 真机 | **未验证**（CI 只做编译与测试） | CI 配置与仓库说明 |
| OS toast 通知 | **未实现**（应用内通知中心代替） | `crates/ui-workbench/src/workbench.rs` 通知中心空态文案 |
| 性能预算（§6.4） | 有 bench 工具与历史实测记录，未作为 CI 自动门禁 | `tools/bench-gen`、bench 模式源码 |
