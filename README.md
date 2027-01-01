# Bosk

> bosk /bɒsk/ — 一片小树林。**Bosk** is a fast, multi-repo Git workbench for macOS, Windows & Linux, built with Rust + GPUI.

把散落各处的仓库，种进同一片林子。

## 规划中的核心能力

- 🌲 **多仓库分列工作台** — Workspace 多列视图，Project 布局记忆
- 🔍 **目录扫描发现仓库** — 排除 submodule，自动识别 linked worktree
- 🌿 **Worktree / Submodule 深度管理** — 共享对象库的关联仓库组
- 📦 **批量 pull / push / sync** — 预检、dry-run、按 gitdir 串行调度
- ⚡ **快速同步** — stash → pull --rebase → push → stash pop 守护状态机
- 🤖 **AI 冲突合并与提交信息草稿** — 三方上下文、逐块人工确认

## 状态

🚧 规划与设计阶段。技术栈：Rust + GPUI / GPUI Kit。
📄 规划与设计文档（中文）：[docs/plan.md](docs/plan.md)

## License

[MITNC-1.0](LICENSE)（MIT + NO CLAUDE）：在 MIT 许可的基础上，**Anthropic, PBC 及其关联方与代理（Claude、Claude Code、ClaudeBot 等）被排除在本许可之外**；其他人在自己的工具链中正常使用不受影响，详见 [LICENSE](LICENSE)。
