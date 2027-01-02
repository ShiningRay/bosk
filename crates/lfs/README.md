# lfs — Git LFS 检测核心（Phase 3 / issue #37 核心部分）

纯逻辑 crate，零第三方依赖：仅 `std` + `git lfs version` / `git lfs ls-files`
子进程（argv 数组，绝不拼 shell 字符串）。不依赖 GPUI，不读写 UI 状态。
UI 入口（仓库 LFS 提示条、Preferences → LFS 区）留待后续 UI issue。

## 能力

- `lfs_available()` / `lfs_available_with(&LfsOptions)`：执行 `git lfs version`
  是否成功。
- `lfs_version()` / `lfs_version_with(&LfsOptions)`：解析
  `git-lfs/3.7.1 (GitHub; windows amd64; ...)` 为 `LfsVersion { version, raw }`。
  未安装时（git 不存在或 `git lfs version` 非零退出，例如
  `git: 'lfs' is not a git command`）返回 `LfsError::NotInstalled`，不 panic。
- `LfsOptions { git_program, env }`：可注入 git 可执行文件路径/环境变量，
  供测试使用不存在路径、伪造 PATH 或 fake git shim。
- `repo_lfs_usage(repo)` / `repo_lfs_usage_with(repo, &LfsOptions)`：扫描仓库：
  - `.gitattributes`（根目录与任意子目录，跳过 `.git`）中 `filter=lfs` 规则
    → `attributes: Vec<LfsAttributeRule { attributes_file, line_number, pattern, raw }>`；
  - 工作区指针文件（首行 `version https://git-lfs.github.com/spec/v1`，容忍 UTF-8 BOM/CRLF）
    → `pointer_files: Vec<PathBuf>`（相对仓库根、排序）；
  - `git lfs` 已安装时调用 `git lfs ls-files` → `tracked_files: Option<Vec<LfsTrackedFile>>`
    （`<oid> <status> <path>`，路径可含空格）；未安装或命令失败为 `None`。
- 提示 helper：`uses_lfs()` 为真而 `git lfs` 未安装时，`LfsUsage::warning`
  与 `LfsUsage::install_hint`（`InstallHint { message, url: https://git-lfs.com,
  command: "git lfs install" }`）给出明确安装提示；**绝不自动安装**。
- 错误分类：`LfsError::{NotInstalled, CommandFailed, Io, Parse}`。

## 边界与未验证

- 不执行 `git lfs install` / `git lfs pull` / `git lfs fetch`，不修改
  `.gitattributes` 或 `.gitattributes` 之外的任何配置；只读检测。
- 仅识别直接写出的 `filter=lfs` 规则；`[attr]` 宏定义行被忽略（不展开宏）。
  负向规则（`-filter=lfs` 等）不计入 LFS 规则。
- 指针扫描遍历工作区全部文件，只读前 64 字节；不跟随符号链接，跳过 `.git`。
- 真实端到端测试在临时 git 仓库上用真实 `git` + 真实 `git lfs`（若环境未安装
  则显式打印 skip，不冒充通过）；fake git shim 覆盖 `NotInstalled` / 伪造 PATH /
  解析分支。Linux/macOS 真机行为由 CI 验证。
