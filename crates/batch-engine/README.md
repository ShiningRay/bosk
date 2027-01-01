# batch-engine

Bosk 批量操作引擎核心（docs/plan.md §10.4 / issue #51 + §10.5 / issue #52，纯逻辑，无 UI）。

## 能力

- **Operation 精确命令计划**：`Fetch` / `Pull { strategy }`（`FfOnly` /
  `Rebase` / `Merge`）/ `Push { force_with_lease }` / `Sync`（Quick Sync）/
  `Status` / `Stash`；`Operation::plan()` 返回与实际执行同构的 argv 序列。
- **Quick Sync 守护状态机**（§10.5）：单仓 `sync_repo` / `continue_sync` /
  `abort_sync` 与批量 `Operation::Sync` 两个入口。显式序列：脏工作区 →
  `git stash push -u -m "autobak:<时间戳>"`（命名 stash，标识/消息持久化到
  gitdir 状态文件）→ `pull --rebase` → 仅当 rebase 干净完成且本地领先才
  `push`（被拒 `fetch` → `rebase` 重试最多 2 次，绝不 force）→ `stash pop`。
  rebase 冲突不 pop stash 并标记 `Conflict`（交冲突面板）；pop 冲突 stash 保留。
  结果分类：`synced` / `fast-forwarded` / `rebased` / `conflict` /
  `skipped-dirty` / `skipped-no-upstream` / `auth-failed` / `push-rejected` 等。
- **预检分类器**：真实 git 检测 `dirty`（untracked/modified）、
  `detached_head`、`in_progress`（`rebase-merge`、`rebase-apply`、
  `MERGE_HEAD`、`CHERRY_PICK_HEAD`、`REVERT_HEAD`、`BISECT_LOG`、
  `sequencer`）、`no_upstream`、`submodule_dirty`。默认跳过并标注原因；
  `RepoPolicy` 支持逐仓改选 `DirtyPolicy::{Skip, AutoStash, Fail}` 与
  `IssuePolicy::{Skip, Fail}`。`dry_run()` 直接返回预检表 + 命令列表。
- **调度**：每仓库互斥 + 每 gitdir 串行（linked worktree 通过 `commondir`
  共享锁键）+ 全局并发信号量（默认 6，可配）+ `task-scheduler` 可取消
  任务句柄 + `Throttle` 限频事件批流（33ms 窗口，≤30 次/秒）。
- **凭据**：每次批量运行创建独立的 `HostCredentialBroker`（host-keyed
  缓存 + 每 host single-flight 锁，包装 `git_engine::remote::CredentialProvider`）；
  `GIT_TERMINAL_PROMPT=0` 与 `GIT_ASKPASS` 走 `git-engine` 已有机制。
- **结果**：逐仓库×操作 `BatchOutcome`（成功/失败/跳过/取消、耗时、日志）、
  `BatchSummary`、`BatchEngine::retry_failed()` 与 `BatchReport::to_csv()`
  （列：仓库/操作/结果/耗时/错误摘要）。

## 安全不变量

1. 批量命令永不包含 `--prune`、`--delete`、`--force`、`drop`/`clear`/
   `clean`/`reset`/`rm` 等删除或强推操作；
2. `--force-with-lease` 只出现在显式 `Push { force_with_lease: true }` 或
   逐仓 `with_force_with_lease(repo)` 的任务上，绝不隐式开启；
3. 引擎只预检/执行 `BatchRequest::tasks` 里的仓库，绝不根据扫描结果或
   `RepoGroup` 扩展选择集；
4. Quick Sync 绝不 force、不删分支；rebase 冲突时绝不 pop stash；stash 永远
   以 `autobak:<时间戳>` 命名可寻回，状态持久化到 `<gitdir>/bosk-sync-state`。

## 验证

```sh
cargo test -p batch-engine
cargo clippy -p batch-engine --all-targets -- -D warnings
cargo build --release -p batch-engine
```

集成测试使用真实 `git`、本地 bare 远端、真实 linked worktree/submodule、
本地回环 HTTP 认证服务与挂起 TCP 服务，不 mock 核心 git 行为。
