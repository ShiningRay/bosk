# diff-core

Bosk Diff / 暂存纯逻辑层（无 UI 依赖），对应 docs/plan.md §6.3 / §7 Phase 2。

## 能力

| 模块 | 内容 |
| --- | --- |
| `patch` | unified diff / patch 解析：文件段、hunk、旧/新行号映射、`\ No newline at end of file`、CRLF（`\r` 保留在行内容）、中文/CJK 行、超长行、git C 风格引号路径；解析 `new file mode` / `deleted file mode` / `old mode` / `new mode` / `similarity index` / `rename from/to` / 二进制标记。 |
| `textdiff` | 行级 / 词级 diff：`imara-diff` 0.2.0（histogram 算法 + indent heuristic，git 同源）；词级用 CJK 感知 tokenizer（ASCII 词成组、CJK 单字成元），产出可直接用于行内高亮的字节区间。 |
| `stage` | hunk / 行 / 整文件选区 → 最小合法 patch → `git apply --cached`（取消暂存 `--reverse --cached`）。写操作 100% 走原生 git 机制；子进程参数数组传递（绝不拼 shell 字符串），patch 经 stdin 喂入，`core.autocrlf=false` 保证字节级精确。 |

## 统一暂存 API（Phase 2）

```rust
use diff_core::{
    stage, unstage, parse_patch, PatchBuilder, StageRequest, StageSelection,
    selection_for_line_marks, FileSelection,
};

let files = parse_patch(&diff_text)?;
let file = &files[0];

// 1) 整文件（含 rename / mode / 新文件 / 删除文件等元数据 + 全部 hunk）
stage(repo, &StageRequest::whole_file(file))?;
unstage(repo, &StageRequest::whole_file(file))?;

// 2) hunk 级（整 hunk，可多选，顺序无关、自动去重）
stage(repo, &StageRequest::hunks(file, [0]))?;
unstage(repo, &StageRequest::hunks(file, [0, 2]))?;

// 3) 行级（hunk 内任意增/删行子集；沿用现有 FileSelection 模型）
let selection: FileSelection = selection_for_line_marks(file, &marks);
stage(repo, &StageRequest::lines(file, selection))?;

// 纯构造（不触碰仓库）：UI 预览/测试/日志可用
let built = PatchBuilder::new(file).build(&StageSelection::WholeFile)?;
```

- `StageRequest<'a> { file: &'a FilePatch, selection: StageSelection }`：
  - `StageSelection::WholeFile`：全部 hunk + 文件级元数据；
  - `StageSelection::Hunks(Vec<usize>)`：只包含指定 hunk 的完整原始行（保留完整上下文）；
  - `StageSelection::Lines(FileSelection)`：hunk 内任意行子集（`HunkSelection { hunk_index, line_indices }`，`line_indices` 是 `Hunk::lines` 下标，重复 hunk 条目合并）。
- `PatchBuilder::build(&StageSelection)` 返回 `Option<BuiltPatch>`（`NoOp` 时为 `None`）；`BuiltPatch { bytes, needs_unidiff_zero }`。
- `stage` / `unstage`（或 `StageRequest::stage` / `StageRequest::unstage`）返回 `StageOutcome`：`NoOp` 或 `Applied { direction, patch_bytes }`。
- **兼容性**：原有 `build_staging_patch` / `stage_selection` / `unstage_selection` / `HunkSelection` / `FileSelection` / `selection_for_line_marks` / `selection_for_new_lines` / `changed_lines` 签名与行为保持可用（`ui-diff` 的现有调用无需改动）；迁移建议：新代码使用 `StageRequest` + `PatchBuilder` + `stage`/`unstage`。

### 行级选区语义与限制

给定选中行集合，构造「只包含被选变更」的最小合法 hunk：

- 选中的新增行保留（`+`），选中的删除行保留（`-`）；选中上下文行不产生变更；
- **未选中的删除行转为上下文行**（内容仍在 index，保持 pre-image 连续可匹配）；
- **未选中的新增行整行剔除**（不进 index）；
- 选区首尾各保留最多 3 行连续上下文（`CONTEXT_LINES`）；选区内部上下文保留，未选删除转上下文；多 hunk 按原顺序输出并累计位移重算 `@@` 头；
- 只选某替换的 `+` 行时旧行保留、新行插在旧行之后；只选 `-` 行时只删除、不加入新行；
- 多 hunk 同时选择、相邻 hunk、部分行重叠（hunk 内相邻改动行只选一部分）均支持；
- `\ No newline at end of file` 标记随所属行保留/移动；
- 若构造出的 patch 需要零上下文锚定（例如选区删到非 EOF 且 hunk 后无可补的旧侧行），`BuiltPatch::needs_unidiff_zero` 为 `true`，应用时自动附加 `--unidiff-zero`；
- 无法用行式 patch 安全表达的选区明确返回 `StageError::Build`，不触碰 index：
  - 把无尾换行的删除行转上下文后又在其后发出新增/上下文行；
  - 在无尾换行的旧末行之后插入新增行，但未同时选中该旧行删除（`git apply` 会把新增内容拼接到末行）。

### 文件级语义

- **CRLF**：`\r` 作为行内容保留，构造 patch 时按原字节写回；不经过 autocrlf 转换。
- **空文件**：空文件 → 内容、内容 → 空文件（文件继续保留在 index，不降级为删除）均支持；空的新文件/删除文件按 metadata-only patch（`new file mode` / `deleted file mode`）处理。
- **新文件**：`new file mode` + `/dev/null` 头；行级只选部分行时，只把选中行写入新 index blob。
- **删除文件**：`WholeFile` 或行级选中全部删除行时写 `deleted file mode` 并移除 index entry；只选部分删除行时自动降级为普通修改 patch（保留 index entry 与剩余行），不会误删文件。
- **rename**：`WholeFile` 与行级/hunk 级部分暂存都保留 `similarity index` / `rename from` / `rename to` 与 `--- a/old` / `+++ b/new`；取消暂存反向还原。
- **文件模式变化**：`old mode` / `new mode`（以及新文件/删除文件的 mode）在 `WholeFile` 中暂存；`Hunks` / `Lines` 只暂存内容，文件级 mode 变化需用 `WholeFile`。
- **二进制文件**：文本 patch 无法安全表达，返回 `StageError::Binary { path }`；`stage`/`unstage` 均拒绝且 index 不变，UI 应跳过或提示。

## 错误语义与 index 安全

`StageError` 分类：

| 变体 | 含义 |
| --- | --- |
| `Build(String)` | patch 构造失败（如无尾换行不可表达的部分选区、行号溢出） |
| `BadSelection(String)` | hunk/行下标越界等无效选区 |
| `Binary { path }` | 二进制文件不支持的文本暂存 |
| `ApplyRejected { command, stderr }` | `git apply --check --cached` 或 `git apply --cached` 拒绝 patch（stale patch、index 不匹配等） |
| `Git(GitError)` | git 子进程本身错误（spawn 失败、非法 UTF-8 等） |

应用流程固定为：

1. `git apply --check --cached ...`（与真正 apply 相同的 `--reverse` / `--unidiff-zero` / `--whitespace=nowarn` 参数，经 stdin 喂 patch）预检；
2. 预检通过后才执行 `git apply --cached ...`。

预检失败或 patch 构造失败时 index 不变（`tests/staging_golden.rs` 断言 `.git/index` 字节、`git ls-files -s` 与 `git diff --cached` 均不变）。

## 锁定依赖

| crate | 版本 | 许可证 | 用途 |
| --- | --- | --- | --- |
| `imara-diff` | `=0.2.0` | Apache-2.0 | 行级/词级 diff（histogram + indent heuristic） |
| `tempfile`（dev） | `=3.27.0` | MIT OR Apache-2.0 | 集成测试临时 git 仓库 |

Phase 2 未新增依赖。

## 测试（真 git，不 mock）

```sh
cargo test -p diff-core
cargo clippy -p diff-core --all-targets -- -D warnings
cargo build --release -p diff-core
```

单元测试覆盖解析（含 rename/mode/二进制/空文件元数据）与 diff；`tests/staging_golden.rs` 在 `git init` 临时仓库里用真实 git 做黄金断言：

- 选中部分行 → `stage` → `git diff --cached`（归一化仅去掉 `index` 哈希行与 hunk 头 section 文本，其余逐字比对）+ `git ls-files -s` 与预期一致 → `unstage` → 恢复暂存前状态；
- 覆盖：中文注释、Unicode/空格路径（引号/TAB 分隔）、部分行重叠（只选 `+`/只选 `-`、跳过中间变更）、同一 hunk 内「删除间新增」、多 hunk 局部选择、相邻 hunk 各自选行、hunk 级（单/多 hunk）、CRLF（替换与插入）、无尾换行（替换、删除、不可表达插入报错）、空文件（空 → 内容部分行、内容 → 空内容）、新文件（空/非空、整文件/部分行、intent-to-add）、删除文件（整文件/部分行/空文件）、rename（仅重命名、带修改部分行与整文件）、文件模式变化（仅 mode、mode + 内容）、二进制拒绝、apply 失败与无效选区下 index 字节不变、20 KB 超长行、双文件隔离。
- 说明：500+ 边界 fixture 黄金测试库由 issue #23 交付，本 crate 测试覆盖 Phase 2 任务列出的边界类型。
