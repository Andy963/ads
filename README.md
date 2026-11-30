# ADS (Agent Dispatch & Orchestration System)

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Rust](https://img.shields.io/badge/rust-1.85%2B-orange)](https://www.rust-lang.org)
[![Node Version](https://img.shields.io/badge/node-%3E%3D24-brightgreen)](https://nodejs.org)

ADS 是一个面向 AI 编程工作流的本地 Web Console 与智能任务编排中枢。它以项目工作区为核心，提供简洁的 `Acopilot` 单对话工作区与 `PRs` 视图，并在当前回合内通过只读 Reviewer Subagent（两级折叠卡片展示）完成独立代码评审。Agent 运行时支持 Native Runtime、Codex ACP 与 Antigravity ACP。

---

## 核心特性

- **现代 Web Console**：基于 Vue 3 + Vite 构建的响应式控制台，支持移动端抽屉导航与桌面端全功能布局。
- **单车道工作区 + 内联只读 Reviewer Subagent**：顶层提供 `Acopilot` 与 `PRs` 两个视图（见 [ADR 0080](docs/adr/0080-single-lane-workspace-with-inline-reviewer-subagent.md)）。
  - **Acopilot**：负责调查、创建 GitHub Issue、实现代码、验证、准备 PR，并通过 `review_action` 在当前回合内拉起只读 Reviewer Subagent。
  - **Reviewer Subagent**：以独立配置的模型与只读隔离上下文审核精确提交，在对话中以两级折叠卡片流式展示检查与结论，并发布 Issue 审核评论。
- **多引擎 Agent 运行时**：支持进程内 **Native Runtime**、**Codex ACP** 与 **Antigravity ACP**，可在对话输入栏即时切换运行时、模型与推理强度，并在「模型配置」中统一管理 Provider、Runtime、Chat、Reviewer 与语音模型。
- **确定性安全拦截**：在命令执行边界保护 ADS 自身进程和 SQLite 数据库文件，不依赖模型提示或可变数据库规则。
- **Codex 标准技能体系**：全局技能原生对齐 `$CODEX_HOME/skills`（默认 `~/.codex/skills`）；支持对话中 `<skill_save>` 自动沉淀与存量遗留技能无损原子迁移，与 native Codex CLI 完全互通。
- **会话恢复 (Session Resume)**：支持恢复历史会话与断线重连自动增量同步。
- **多模态与语音转写**：支持拖拽/粘贴图片预览、语音一键转写 Prompt，以及代码文件与行号跳转预览模态框。

---

## 快速开始

### 1. 环境依赖
- **Rust**: `>= 1.85`（用于构建与运行 `rust-server` 后端）
- **Node.js / npm**: `>= 24.0.0`（用于构建与测试 `client/` 前端）
- **Agent runtime**: 默认后端是进程内 Native Runtime，只需配置可用的对话模型服务商；如需使用 Codex 或 Antigravity ACP 运行时，安装对应 CLI 并在设置中启用即可。

### 2. 安装与构建
```bash
git clone https://github.com/Andy963/ads.git
cd ads
npm ci --prefix client
npm --prefix client run build
cargo build --manifest-path rust-server/Cargo.toml --release -p ads-server
```

### 3. 初始化管理员
首次启动前需创建 Web Console 管理员账号：
```bash
./rust-server/target/release/ads-server init-admin --username admin --password-stdin
```

### 4. 启动服务
- **生产方式启动 Web Console**：
  ```bash
  ADS_WEB_CLIENT_DIR="$(pwd)/client/dist" ./rust-server/target/release/ads-server
  ```
  默认监听 `http://127.0.0.1:8787`。

- **开发调试模式**：
  ```bash
  cargo run --manifest-path rust-server/Cargo.toml -p ads-server  # Rust 后端
  npm --prefix client run dev                                    # 前端 Vite 热重载开发服务器
  ```

---

## 模块文档索引

详细的模块说明与进阶指南请查阅 `docs/` 目录：

- 🗂️ **[架构决策记录 (ADR) 索引](docs/adr/README.md)**：ADR 决策记录链接索引。
- 🎯 **[Codex 技能规范与架构说明](docs/adr/0007-align-skills-with-codex-standard.md)**：全局 `$CODEX_HOME/skills`、优先级（global > builtin）、`<skill_save>` 自动沉淀与迁移机制。
- 🏗 **[原生 Agent 运行时 (ADR 0013)](docs/adr/0013-native-agent-runtime-phase-1.md)**：进程内 Native Runtime 的设计、工具沙箱与凭据边界。
- 📖 **[Web Console 完整使用指南](docs/web.md)**：工作区 Tab、Provider 模型管理、移动端交互规范与 Web 专属配置。
- 🏛 **[系统架构与核心机制](docs/architecture.md)**：双层 SQLite 数据模型、Agent 适配器层、Durable Sync 状态同步协议与调度器引擎。
- ⚙️ **[完整环境变量配置参考](docs/configuration.md)**：核心配置、Web、Agent、Skills/Memory 与 Scheduler 配置全览。

---

## 常用开发命令

| 命令 | 说明 |
|---|---|
| `npm --prefix client run build` | 构建 Web client 到 `client/dist/` |
| `npm --prefix client run build:fixture` | 打包包含浏览器测试 fixture 入口（fixture.html）的前端构建 |
| `npm --prefix client test` | 运行前端 Vitest 组件与状态测试 |
| `npm --prefix client run lint` | 检查 client 代码规范 |
| `cargo build --manifest-path rust-server/Cargo.toml --release -p ads-server` | 构建 Rust 后端发布二进制 |
| `cargo test --manifest-path rust-server/Cargo.toml --workspace -- --test-threads=2` | 运行 Rust 后端全量测试 |
| `cargo clippy --manifest-path rust-server/Cargo.toml --workspace --all-targets` | 检查 Rust 后端代码规范 |
| `./rust-server/target/release/ads-server reset-admin --username admin --password-stdin` | 重置或创建新的 Web 管理员账号 |

---

## 项目目录结构

```text
ads/
├── client/            # Shared Web Console (Vue 3 + TypeScript + Vite), package.json and dist owned here
├── rust-server/       # Active Rust backend workspace (ads-server, ads-http, ads-actions, ads-acp, ...)
└── docs/              # Architecture, configuration, and migration docs
```

> 原 TypeScript 后端（`ts-server/`）已废弃并归档至独立分支 `archive/ts-server-deprecated`，`dev` 分支仅维护 `rust-server/` 与 `client/`。

---

## License

MIT License. See [LICENSE](LICENSE).
