# conflict — Bosk 冲突解决器核心

对应 `docs/plan.md` §7 Phase 2 / §10.6 **手动部分** 与 GitHub issue #29 核心 crate。
纯逻辑 + `git` CLI（全部 argv 数组，绝不拼 shell），无 UI 依赖，不含 AI。
UI 冲突面板与 GPUI Kit `DiffConflict` 展示拆为后续独立 issue。

## 能力与 API

| 能力 | API |
|---|---|
| 检测进行中的操作 | [`detect_conflict_state`]（`MERGE_HEAD` / `rebase-merge/` / `rebase-apply/` / `CHERRY_PICK_HEAD` / `REVERT_HEAD`） |
| 列出冲突路径与 stage OID | [`list_conflicts`]（`git ls-files -u -z`，聚合 stage 1/2/3 OID） |
| 读取三方内容 | [`read_three_way_file`]、[`read_three_way_file_with_limit`]（`git cat-file -s` + `git cat-file blob <oid>`，默认 ≤ 512 KiB；NUL/非 UTF-8 拒绝） |
| 三方区段分析 | [`analyze_three_way`] → [`ConflictAnalysis`]：`segments`（`Unchanged` / `AutoMerged` / `Conflict`）+ 稳定 [`ConflictHunk`] |
| 逐 hunk 解决（纯函数） | [`HunkChoice`]、[`resolve_file`]、[`resolve_all_ours`]、[`resolve_all_theirs`]、[`resolve_all_both`] |
| 显式落盘（不 stage） | [`apply_resolution`]、[`apply_deletion`]、[`apply_resolved_file`] |
| 显式暂存 | [`stage_resolved`] → `git add -- <path>` |
| 显式继续 / 中止 | [`continue_operation`] / [`abort_operation`] → `git <op> --continue / --abort` |

## 三方内容与缺失 stage

`ThreeWayFile { path, base, ours, theirs }` 严格对应 git index：

| 字段 | index stage | 语义 |
|---|---|---|
| `base` | 1 | 共同祖先 |
| `ours` | 2 | merge/cherry-pick/revert：当前 HEAD；**rebase：当前 HEAD / upstream** |
| `theirs` | 3 | merge/cherry-pick/revert：传入提交；**rebase：被重放的提交（rebase 源）** |

缺失的 stage 用 `Option::None` 表示，常见场景：

- **add/add**：`base = None`，`ours` / `theirs` 都有内容；分析生成整文件冲突
  `base_range = 0..0`。
- **delete/modify**：一侧为 `None`、另一侧有内容；分析生成整文件冲突（保留侧区间 +
  删除侧空区间）。取保留侧得到文件内容；取删除侧得到 `ResolvedFile.deleted = true`。
- **delete/delete**：`ours = theirs = None`，自动解析为删除。
- 删除侧未改动、保留侧也没改（保留侧内容等于 base）：自动合并为删除。

## ⚠️ rebase 下 ours/theirs 与直觉相反

git index stage 编号固定：stage 2 名为 `ours`，stage 3 名为 `theirs`。但 **rebase 时
HEAD 指向正在 rebase 到的 upstream**，因此：

- `ours`（stage 2）= **当前 HEAD / upstream**（目标分支，已经位于 HEAD）；
- `theirs`（stage 3）= **被重放的提交**（正在被 rebase 的分支原有提交）。

本 crate **不交换**字段语义以保持与 git index 一致；展示层必须使用
[`side_labels(OperationKind::Rebase)`][`side_labels`] 提供的无歧义文案：

| 操作 | `ours` 标签 | `theirs` 标签 |
|---|---|---|
| merge | 当前(HEAD) | 传入(merge 源) |
| **rebase** | **当前(HEAD/upstream)** | **传入(rebase 源)** |
| cherry-pick | 当前(HEAD) | 传入(cherry-pick 提交) |
| revert | 当前(HEAD) | 传入(revert 目标) |

`tests/rebase_end_to_end.rs` 用真实 rebase 冲突断言：stage 2 内容来自 main（HEAD/
upstream），stage 3 内容来自 feature（被重放提交），并验证选择 Ours 得到 main 内容、
选择 Theirs 得到 feature 内容。

## 冲突区段模型

- `ConflictHunk { id, base_range, ours_range, theirs_range }`：`id` 按文件顺序从 0
  递增且稳定；区间为各自文本的半开**行区间**（行保留换行符，兼容 LF/CRLF/无尾换行）。
- `ConflictAnalysis.segments` 按文件顺序保留全部片段：
  - `Unchanged`：三方一致；
  - `AutoMerged { side: Ours | Theirs | Both, .. }`：只有一侧修改，或两侧改成完全一致
    （`Both`），无需用户决策；
  - `Conflict(ConflictHunk)`：纯冲突，必须由用户逐 hunk 选择。
- 行级 diff 复用 workspace 内 `diff-core`（imara-diff histogram + indent heuristic），
  不新增第三方依赖。
- `BothOursThenTheirs` / `BothTheirsThenOurs` 拼接两块文本时，若前一块末尾无 `\n`
  会自动补一个换行，避免两行粘连；`Manual(String)` 原样插入。
- `resolve_file` 中 `choices` 与 `analysis.hunks` 一一对应对齐；缺选择的 hunk 会保留
  `<<<<<<< ours` / `=======` / `>>>>>>> theirs` 标记并把 `complete` 置 `false`；
  `apply_resolved_file` 拒绝落盘不完整结果。
- “全取 ours/theirs/both”只作用于冲突 hunk；自动合并区段始终按三方合并结果保留
  （区别于 `git checkout --ours -- <file>` 的整文件覆盖）。

## 显式动作与安全不变量

1. **绝不自动 `git add` + `--continue` / `--abort`**：
   - `apply_resolution` / `apply_deletion` / `apply_resolved_file` 只写/删工作区文件；
   - `stage_resolved` 才显式执行 `git add -- <path>`；
   - `continue_operation` / `abort_operation` 只在显式调用时执行 `git merge --continue`
     / `git rebase --continue` / `git cherry-pick --continue` / `git revert --continue`
     及对应 `--abort`。
2. 修改/暂存路径必须是与 git 兼容的仓库相对路径；为空、绝对路径、含 `.` / `..`
   的路径在接触文件系统或 git 之前直接拒绝。
3. `apply_resolution` 只写工作区；在 modify/modify 冲突下调用后
   `git status --porcelain` 仍为 `UU`，直到显式 `stage_resolved`。
4. `continue_operation` / `abort_operation` 先校验当前进行中的操作类型与请求一致；
   非交互环境自动设置 `GIT_EDITOR=true`（rebase 同时 `GIT_SEQUENCE_EDITOR=true`），
   不会等待编辑器。
5. 子进程一律 `GIT_TERMINAL_PROMPT=0`、argv 数组传参；读取 blob 前先探测大小并拒绝
   二进制/非 UTF-8。

## 不在本 crate 范围

- GPUI 冲突面板、GPUI Kit `DiffConflict` 展示、`ui-workbench` 集成；
- AI 冲突合并（resolution + 理由 + 置信度、provider/BYOK、同意与脱敏、上下文截断）；
- stash pop 冲突的上层 Quick Sync 编排（复用 `batch-engine` 现有状态机）。

## 测试

`tests/` 全部使用真实 `git` 临时仓库（Windows 实测 git 2.55），不 mock：

- `merge_end_to_end.rs`：merge 冲突端到端（两处冲突 + 单侧自动合并区）、逐 hunk
  Ours/Manual 组装、`apply_resolution` 后仍 `UU`、`stage_resolved` 后仍进行中、
  `continue` 完成、merge commit 双亲；`merge --abort` 恢复现场；
- `rebase_end_to_end.rs`：rebase 冲突端到端、ours/theirs 语义与展示标签、`continue`
  后线性历史；`rebase --abort` 恢复 feature 分支；
- `missing_stages.rs`：add/add（`AA`，取 Both 端到端）、delete/modify（取保留侧与取
  删除侧两条端到端）；
- `operation_detection.rs`：cherry-pick / revert 冲突检测与 abort；
- `safety.rs`：不自动 add/continue 的专门断言、未解决时 continue 失败不改变状态、
  非法路径拒绝；
- `pure_logic.rs`：三方分析/默认策略/缺失 stage/缺选择标记/路径安全纯函数单测。
