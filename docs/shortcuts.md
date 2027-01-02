# 快捷键速查表

本表**只列出 `ui-workbench` 代码中实际注册的快捷键**，不包含规划中或未实现的键位。提取基线：`main` 分支提交 `a5f5c89d`（PR #122 合并后）。

## 1. 已实现的工作台快捷键

所有自定义快捷键都在 `ui-workbench` 启动时由 `cx.bind_keys(...)` 注册（`crates/ui-workbench/src/main.rs:475-476`），动作处理器挂在 `WorkbenchView` 根容器上（`crates/ui-workbench/src/workbench.rs:1611-1626`）。

| 快捷键（Windows / Linux） | 快捷键（macOS） | 动作 | 说明 |
| --- | --- | --- | --- |
| `Ctrl+1` … `Ctrl+9` | `Cmd+1` … `Cmd+9` | 激活第 1–9 个仓库标签 | 仅对已存在的标签生效；超出现有标签数时无动作。标签条右侧也显示 `Ctrl+1..9 切换标签`。 |
| `Ctrl+,` | `Cmd+,` | 打开 Preferences 对话框 | 等价于点击标签条上的 `Preferences (Ctrl+,)` 按钮；对话框标题 `Preferences`，内含 9 个设置页。 |

### 代码证据

| 内容 | 位置 |
| --- | --- |
| 动作声明 `ActivateRepoTab1..9`、`OpenPreferences` | `crates/ui-workbench/src/workbench.rs:67-81` |
| `tab_action_bindings()`：`ctrl-1..9` 与 `cmd-1..9` 双绑 | `crates/ui-workbench/src/workbench.rs:84-100` |
| `preferences_key_bindings()`：`ctrl-,` 与 `cmd-,` 双绑 | `crates/ui-workbench/src/workbench.rs:103-108` |
| 键位注册入口 | `crates/ui-workbench/src/main.rs:475-476` |
| `on_action` 处理器（标签切换 / 打开 Preferences） | `crates/ui-workbench/src/workbench.rs:1612-1626` |
| 标签条快捷键提示文案 | `crates/ui-workbench/src/workbench.rs:1246`、`crates/ui-workbench/src/workbench.rs:1253` |
| GPUI 测试：`Ctrl+,` 派发 `OpenPreferences` | `crates/ui-workbench/tests/preferences_binding.rs:48-65` |
| GPUI 测试：`ctrl-2` / `ctrl-1` 切换标签 | 例：`crates/ui-workbench/tests/sidebar.rs`、`tests/commit_graph.rs`、`tests/commit_panel.rs`、`tests/status.rs` 等（`simulate_keystrokes("ctrl-2")` / `("ctrl-1")`） |

说明：

- 绑定时同时注册 `ctrl-` 与 `cmd-`。Windows/Linux 的 `cmd-` 不触发，macOS 的 `cmd-` 是平台修饰键；测试在 Windows/Linux 环境只断言 `ctrl-` 路径（见 `tests/preferences_binding.rs:56-58` 注释）。
- `tests/preferences_binding.rs` 顶部注释说明：真机上宿主环境可能有全局热键在系统层吞掉 `Ctrl+,` / `Ctrl+1`，因此键盘派发以 GPUI 实体级测试为证据，真实对话框交互另有真机截图留档；本表只声明绑定与动作，不承诺与系统级全局热键不冲突。

## 2. 组件内建的键盘操作（非 Bosk 注册的快捷键）

以下行为来自 `gpui-kit` 组件或标准输入控件，Bosk 没有额外注册快捷键，属于组件默认能力，**未在本仓库逐项真机验证**：

- 输入框 / 多行编辑框：标准文本输入、选区、复制粘贴、IME 组合由 `gpui-kit` `Input` / `Textarea` 处理。
- 虚拟 `List` / `Tree`：滚动、点击选择、展开/折叠由 `gpui-kit` 组件处理；`ui-graph` 中 hash 输入框按回车跳转（`Enter` 触发 `InputEvent::PressEnter`），但这是输入框事件处理，不是全局快捷键注册。
- Sidebar 右键菜单：`Tree::context_menu` 声明支持右键、`Shift+F10` 与键盘方向键/回车（见 `crates/ui-workbench/src/sidebar.rs:32-36`、`sidebar.rs:1009-1050`）；菜单中仅「在 Commit Graph 跳转」「复制名称」可用，Checkout / Merge / Rebase / Delete 为禁用占位项。

## 3. 只有按钮 / 菜单、尚无快捷键的功能

以下功能在 UI 中有明确交互入口，但代码中**没有**对应快捷键绑定（请勿按规划文档猜测键位）：

- Commit Graph 跳转：顶部输入框回车（hash 前缀 / 分支名 / 标签名）。
- Commit Graph / Props 选择：鼠标点击。
- Diff 视图：工具栏按钮切换 Split/Unified、展开/折叠、`↑ 变更` / `↓ 变更`；无键位绑定。
- Status 暂存 / 取消暂存：每行按钮与工具栏「全部暂存」「全部取消暂存」；无键位绑定。
- 提交 / Amend：按钮与选项 chips（Amend、allow-empty、签名三档）；无提交快捷键。
- 冲突解决：按钮（Ours / Theirs / Both / Manual、写入工作区（不暂存）、标记已解决（git add）、Continue、Abort）；无键位绑定。
- GitHub：PR 面板、通知中心、My Work 收件箱、对话框确认；均为鼠标按钮。
- Preferences 内各字段与操作：鼠标 / 输入框。
- 侧栏右键菜单的键盘导航属于组件默认行为（见上节），不是 Bosk 自定义快捷键。

## 4. 未实现 / 占位（不要当作可用快捷键）

- **命令面板 `Cmd/Ctrl+K`**：Phase 3 规划项，代码中不存在。
- **Vim 友好键位、全局快捷键系统、可配置 keymap**：未实现。
- **External Tools → 自定义命令的 `shortcut` 字段**：`settings.rs` 只支持解析/格式化与存储（`CustomCommand.shortcut`，`crates/ui-workbench/src/settings.rs:260-270`、`:290-315`；单元测试样例 `ctrl+k` 见 `:1519-1520`），**没有**注册为 GPUI 快捷键，也没有执行层；不能通过它实际触发命令。
- **主题切换、终端面板、外部编辑器**等 Phase 3 能力对应的快捷键：未实现。
- 侧栏右键菜单里的 Checkout / Merge / Rebase / Delete：`disabled(true)` 占位（`sidebar.rs:1046-1049`），没有快捷键，也不可点击。

## 5. 如何核对 / 更新本表

```sh
# 查找所有 KeyBinding 注册与动作处理
rg -n "KeyBinding::new|bind_keys|open_dialog|on_action" crates/ui-workbench/src
# 查找测试中的模拟按键
rg -n "simulate_keystrokes" crates/ui-workbench/tests
```

当前全部 `KeyBinding::new` 仅出现在 `crates/ui-workbench/src/workbench.rs` 的 `tab_action_bindings` 与 `preferences_key_bindings` 两个函数中；若后续新增快捷键，请同步更新本表与 `docs/architecture.md` 的 UI 层说明，并在 `ui-workbench` 测试中覆盖派发路径。
