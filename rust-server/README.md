# ADS Rust 后端

本 workspace 是 ADS 唯一的活跃后端实现（原 TypeScript 后端已废弃并归档至分支 `archive/ts-server-deprecated`）。

## 架构概览

- **SQLite 存储与迁移（`ads-state`）**：校验现有数据库 schema 版本，支持 `state.db` `0→56` 与工作区 `workspaces.db`（兼容历史 `ads.db`）`0→29` 的事务内原地迁移；负数或未来版本显式拒绝。历史退役表（`role_profiles`、`action_jobs`、`agent_messages`、`global_rules`）仅作结构兼容保留。
- **鉴权与安全（`ads-auth`）**：scrypt 密码校验（带应用层并发上限 `ADS_WEB_LOGIN_MAX_CONCURRENCY`）、IP/用户名登录限流、基于 `ADS_WEB_SESSION_PEPPER` 的 session token 哈希、HttpOnly Cookie 与上游凭据 AES-256-GCM 加密存储。
- **HTTP 与 WebSocket（`ads-http`）**：
  - HTTP：鉴权、workspace/project 管理、GitHub PR 视图、model provider/service 管理与目录同步、Antigravity 多账号及 `/usage` 配额查询、语音转写与纠错、Web Push（VAPID）、静态资源 fallback 与 multipart 图片附件读取。
  - WebSocket：`/ws` 鉴权与 Origin 校验、`bootstrap`、`history`、durable replay、会话/全局 reset、兄弟连接 rebind、`switch_chat_session`、单车道 `Acopilot` `prompt_queue_snapshot`、入队 ACK、`cancel_prompt`、`prompt_reconcile`，以及 `delta_snapshot` / `command_snapshot` / `subagent` 实时帧流式同步。
- **调度与队列（`ads-runtime`）**：prompt queue owner lease、lane 串行调度、恢复与中断 reconciliation，以及五字段 cron 解析、时区计算与 `ScheduleSpec` 归一化。
- **定时任务编译与执行（`ads-native` + `ads-runtime`）**：`NativeScheduleCompiler` 执行 `$scheduler-compile` 校验 fenced JSON 与 `ScheduleSpec`；执行循环处理 due schedule 触发、SQLite lease、retry、run 状态、下一次 `nextRunAt` 计算，并通过当前选择的 Native 或 ACP 运行时（Codex / Antigravity）执行定时 prompt。
- **Native Runtime（`ads-native`）**：Chat Completions 与 Responses 的 SSE/非流式执行、上下文投影与 token 校准、图片、scoped Responses replay、history 与 native transcript 持久化；多轮工具调用包括 `read_file`、`search`、`apply_patch`、`exec_command`、`wait_command`、`cancel_command` 与通用 `invoke_subagent`；支持 execution compaction、terminal continuation、瞬时上游重试、middleware hooks、`<tool.memory.update>` / `<tool.session_search>` 指令与可选 CFMem 长期记忆中间件。
- **统一 ACP 运行时内核（`ads-acp`）**：同时支撑 Antigravity（`AgyDriver`）与 Codex（`CodexDriver`，通过 `codex-acp` stdio ACP 接入），提供进程监督、活动感知看门狗、空闲进程 TTL 回收、能力与模型探测、流式事件与通用 Subagent 桥接、权限控制与多账号/持久化凭据复用；遗留 `ads-codex-app-server`、`ads-actions`、`ads-reviewer` 与 `ads-telegram` 已彻底移除（详见 [ADR 0072–0080](../docs/adr/README.md)）。
- **Skill 命令（`ads-http`）**：`$CODEX_HOME/skills` 与内置 skill 发现、frontmatter v1/legacy 解析、`metadata.yaml` overlay/whitelist，以及 legacy 状态目录非破坏迁移。
- **服务入口（`ads-server`）**：启动 HTTP/WebSocket 服务与后台 Scheduler，并提供 `init-admin` / `reset-admin` / `rotate-credential-key` / `backup` / `doctor` 管理子命令。

## 命令

```bash
cd rust-server
cargo fmt --all
cargo test --workspace
ADS_WEB_SESSION_PEPPER="dev-session-pepper" cargo run -p ads-server
ADS_STATE_DIR=/path/to/.ads cargo run -p ads-server -- backup --out /path/to/backup-dir
ADS_STATE_DIR=/path/to/.ads ADS_WEB_SESSION_PEPPER="dev-session-pepper" cargo run -p ads-server -- doctor
```

在 4 线程或内存受限环境编译测试时建议降低并行度：

```bash
CARGO_BUILD_JOBS=2 cargo test --workspace -- --test-threads=2
```

## 归档说明

原 TypeScript 服务端（`ts-server/`）与历史双端黑盒对齐脚本已冻结归档在 `archive/ts-server-deprecated` 分支。`rust-server/contracts/` 中的 SQLite schema、种子快照与兼容向量的维护方式见 [contracts/README.md](contracts/README.md)。
