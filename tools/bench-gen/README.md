# bench-gen — Bosk Phase 0 基准夹具生成器

为 docs/plan.md §7 Phase 0（Day 3–5）生成两件基准数据：

1. **百万提交量级合成仓库**（`gen-repo`）：线性历史 + 多分支分叉/合并拓扑，
   每 50 个 commit 左右一次 merge，每个 commit 改动 3–8 个文件，
   其中约 30% 带中文内容，另有固定数量的中文说明文档与临时文件的增删。
2. **5 万文件脏工作区**（`gen-dirty`）：N 个文件（默认 50000），
   约 10% 处于已修改状态、约 5% 为未跟踪新文件，其余 85% 干净。

生成器**只调用 git CLI 子进程**（`git init` / `git fast-import` /
`git config` / `git add` / `git commit` / `git reset`），零第三方依赖，
同一 `--seed` 下输出完全可复现。

## 构建

```sh
cd tools/bench-gen
cargo build --release
# 产物: target/release/bench-gen.exe
```

本 crate 自带空的 `[workspace]` 表，不属于上层 workspace，
与根 Cargo workspace 脚手架互不干扰。

## 用法

### gen-repo

```sh
bench-gen gen-repo --commits N --out DIR [--branches M] [--seed S] [--checkpoint-every K]
```

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--commits N` | 必填 | 生成的 commit 总数（含根提交，`rev-list --count HEAD` == N） |
| `--out DIR` | 必填 | 目标仓库目录（建议放在仓库外）；已有 git 仓库会被 `fast-import --force` 覆盖引用 |
| `--branches M` | 4 | 特性分支名数量，名字按段循环复用（`feat-0..feat-(M-1)`） |
| `--seed S` | 42 | 随机种子，同 seed 完全复现 |
| `--checkpoint-every K` | 0（关闭） | 每 K 个 commit 向 fast-import 写一次 `checkpoint`，控制大仓库导入期内存 |

拓扑结构：根提交之后，每段恰 50 个 commit —— 24 个提交在特性分支上
（首个提交从当前 main tip 分叉），25 个提交独立落在 main 上，最后 1 个
merge 提交合回 main（24 + 25 + 1 = 50）。commit 总数不足一段的尾部
按需收缩（≥4 时仍做一次小型分叉/合并，<4 时线性补齐）。
文件树有界：256 个池化源码路径 + 500 个中文说明文档槽位 +
64 个临时 scratch 文件，因此百万提交下 checkout 依然轻量。

### gen-dirty

```sh
bench-gen gen-dirty --files N --out DIR [--seed S]
```

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--files N` | 50000 | 工作区文件总数（含 untracked） |
| `--out DIR` | 必填 | 目标目录，必须为空或不存在 |
| `--seed S` | 42 | 随机种子 |

分类规则（按索引哈希确定）：2/20 已修改（≈10%）、1/20 未跟踪（≈5%）、
其余干净（≈85%）。流程是先提交基线（干净 + 待修改 = 95%），再改写修改类
文件、写入未跟踪文件，因此 `git status --porcelain` 行数 ≈ 15% × N。
`core.autocrlf` 已在夹具仓库内强制关闭，Windows 下计数不受换行转换影响。

## 全量基准生成（推荐命令）

目标目录在仓库之外：`C:\Users\ShiningRay\bench-fixtures\`。

```sh
# 百万提交仓库（约 2.9 GB pack，预计 10–15 分钟）
tools\bench-gen\target\release\bench-gen.exe gen-repo --commits 1000000 ^
  --out C:\Users\ShiningRay\bench-fixtures\repo-1m ^
  --branches 8 --checkpoint-every 50000

# 5 万文件脏工作区（约 130 MB，预计 2–5 分钟）
tools\bench-gen\target\release\bench-gen.exe gen-dirty --files 50000 ^
  --out C:\Users\ShiningRay\bench-fixtures\dirty-50k
```

小规模实测（rustc 1.101.0 / git 2.56.0.windows.4 / Windows）：

| 命令 | 实测 | 速率 | 全量外推 |
| --- | --- | --- | --- |
| `gen-repo --commits 10000 --branches 4 --checkpoint-every 5000` | 5.2 s | ≈1900 commits/s | 1M ≈ 9–11 min（含 checkpoint 余量取 10–15 min），pack ≈ 2.9 GB |
| `gen-dirty --files 2000` | 3.4 s | ≈585 files/s | 50k ≈ 1.5 min 线性外推；`git add -A` 在 Windows 上超线性增长，保守取 2–5 min，工作区 ≈ 65 MB + .git ≈ 65 MB |

## 校验方法

```sh
# gen-repo
git -C C:\Users\ShiningRay\bench-fixtures\repo-1m rev-list --count HEAD          # == 1000000
git -C C:\Users\ShiningRay\bench-fixtures\repo-1m rev-list --count --merges HEAD # ≈ commits / 50
git -C C:\Users\ShiningRay\bench-fixtures\repo-1m status --porcelain             # 应为空（已 reset --hard）

# gen-dirty
git -C C:\Users\ShiningRay\bench-fixtures\dirty-50k status --porcelain | Measure-Object -Line   # ≈ 15% × N
git -C C:\Users\ShiningRay\bench-fixtures\dirty-50k ls-files | Measure-Object -Line             # ≈ 95% × N
```

生成器结束时会打印精确的 clean / modified / untracked 计数，
可与上面两条命令的输出直接对账（2k 实测：总行数、` M` 行数、`??` 行数
三方完全一致）。

## 设计说明

- fast-import 流采用定长 `data` 块 + inline blob，末尾写 `done`，
  以 `--force --done` 启动，兼容对既有仓库重跑。
- 大仓库导入期间的内存由 `--checkpoint-every` 控制；
  实测 10k commits 时 fast-import 峰值内存约 13 MB，marks 线性增长，
  1M commits 仍在数百 MB 量级。
- `gen-repo` 结束后执行 `git reset -q --hard`，夹具仓库的工作区与索引
  干净一致（HEAD = main），可直接作为被测对象。
- 特性分支引用停留在各自最后一次合并前的 tip，模拟真实仓库遗留分支。
