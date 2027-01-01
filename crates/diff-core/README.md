# diff-core

Bosk Phase 0（docs/plan.md §7 Day 3–5 切片 2/3）的 Diff 纯逻辑层：无 UI 依赖。

## 能力

| 模块 | 内容 |
| --- | --- |
| `patch` | unified diff / patch 解析：文件段、hunk、旧/新行号映射、`\ No newline at end of file`、CRLF（`\r` 保留在行内容）、中文/CJK 行、超长行、git C 风格引号路径、rename/new-file/deleted-file 摘要行。 |
| `textdiff` | 行级 / 词级 diff：`imara-diff` 0.2.0（histogram 算法 + indent heuristic，git 同源）；词级用 CJK 感知 tokenizer（ASCII 词成组、CJK 单字成元），产出可直接用于行内高亮的字节区间。 |
| `stage` | 行选区 → 最小 patch → `git apply --cached`（取消暂存 `--reverse --cached`）。子进程参数数组传递（绝不拼 shell 字符串），patch 经 stdin 喂入，`core.autocrlf=false` 保证字节级精确。 |

## 暂存引擎的归约规则（plan §6.3）

给定选中行集合，构造「只包含被选变更」的最小合法 hunk：

- 选中的新增行保留（`+`），选中的删除行保留（`-`）；
- **未选中的删除行转为上下文行**（内容仍在 index，保持 pre-image 连续可匹配）；
- **未选中的新增行整行剔除**（不进 index）；
- 选区首尾各保留最多 3 行上下文用于锚定；选区内部的上下文行全部保留
  （维持行号对齐，归约 patch 的 pre-image 恒为旧文件的连续切片）；
- `\ No newline at end of file` 标记随所属行保留。

## 锁定依赖

| crate | 版本 | 许可证 | 用途 |
| --- | --- | --- | --- |
| `imara-diff` | `=0.2.0` | Apache-2.0 | 行级/词级 diff（histogram + indent heuristic） |
| `tempfile`（dev） | `=3.27.0` | MIT OR Apache-2.0 | 集成测试临时 git 仓库 |

## 测试（真 git，不 mock）

```sh
cargo test -p diff-core
```

单元测试覆盖解析与 diff；`tests/staging_golden.rs` 在 `git init` 临时仓库里
用真实 git 2.x 做黄金断言：选若干行 → 暂存 → `git diff --cached` 的变更行
与选区逐字一致、index blob 与手写期望逐字节一致、`--reverse` 取消暂存完整
恢复。覆盖场景：中文注释、部分行重叠（跳过中间变更行）、同一 hunk 内
「删除间新增」的对齐难题、多 hunk 局部选择、CRLF、无尾换行（含标记传播）、
20 KB 超长行、intent-to-add 新文件、双文件隔离。
