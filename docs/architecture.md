# ADS 系统架构与核心机制

ADS (Agent Dispatch & Orchestration System) 采用本地优先（Local-first）的 Rust 后端与 Vue 3 前端架构，提供单车道 `Acopilot` 对话工作区、通用 Subagent 委派、多运行时切换与高可靠的增量状态同步机制。

---

## 1. 系统分层设计

```text
┌──────────────────────────────────────────────────────────────┐
│                       交互端 / Clients                        │
│                  Web Console (Vue 3 + Vite)                  │
└──────────────────────────────┬───────────────────────────────┘
                               │ HTTP / WebSocket
                               ▼
┌──────────────────────────────────────────────────────────────┐
│                     服务端核心 / ADS Core                    │
│  - ads-server / ads-http / ads-auth (Cookie Session & Limits)│
│  - WebSocket Hub & Sync Sequencer (Durable Event Log)        │
│  - Single-Lane Acopilot Orchestration & Prompt Queue         │
│  - Built-in Safety Guardrails & Enforcement Middleware       │
│  - Scheduler Runtime (Cron Engine & Spec Compiler)           │
└──────────────┬───────────────────────────────┬───────────────┘
               │                               │
               ▼                               ▼
┌──────────────────────────────┐ ┌──────────────────────────────┐
│       Agent 运行时层          │ │        双层存储系统          │
│ - ads-native (默认)          │ │ - 全局库: state.db /         │
│   进程内直连 OpenAI 兼容端点 │ │           workspaces.db      │
│   + 内置 invoke_subagent     │ │   (用户/会话/模型/账号配置)  │
│ - ads-acp                    │ │ - 工作区库:                  │
│   Codex ACP (codex-acp)      │ │   .ads/workspaces/<id>/ads.db│
│   Antigravity ACP (agy acp)  │ │   (附件/调度/历史/记忆)      │
└──────────────────────────────┘ └──────────────────────────────┘
```

---

## 2. 核心架构特性

逻辑 agent、runtime backend、execution session、provider session 和 ADS transcript 是五个不同层次。启动后 `RuntimeRegistry` 会自动探测所有可用运行时（`native`、`codex`、`agy*`），支持在客户端按会话实时切换，并通过共享 `HistoryStore` 延续对话上下文（[ADR 0028](adr/0028-cross-runtime-session-continuation-via-history-injection.md)、[ADR 0074](adr/0074-dynamic-runtime-autoprobing-and-multi-account-switcher.md)、[ADR 0075](adr/0075-unify-codex-and-antigravity-on-acp-and-scope-providers-to-native.md)）。

### 2.1 双层存储模型 (Two-Tier Storage)
- **全局状态库 (`state.db` 与 `workspaces.db`)**：
  - `state.db` 存放 Web 管理员账号、认证 Session、模型与服务商配置、加密上游凭据、Antigravity 隔离账号元数据等；历史已退役表（如 `role_profiles`、`action_jobs`、`global_rules`）仅保留结构兼容，不再参与业务流程。
  - `workspaces.db` 维护已注册的工作区目录与项目元数据。
  - 默认路径：`$ADS_STATE_DIR/state.db` 与 `$ADS_STATE_DIR/workspaces.db`。
- **工作区独立存储 (`ads.db`)**：
  - 每个由 ADS 管理的工作区在 `.ads/workspaces/<workspace-id>/ads.db` 维持独立的 SQLite 数据库。
  - 隔离存储该工作区下的本地附件（Attachments）、定时调度（Schedules）、调度运行记录、会话历史、Native transcript 与同步事件。
  - 数据按项目隔离，便于清理、备份与迁移。

### 2.2 多运行时抽象与通用 Subagent
- **Native Runtime（`ads-native`，默认）**：
  - 进程内直连 OpenAI 兼容端点（Responses / Chat Completions），按模型配置解析地址、模型与 AES-256-GCM 加密凭据。
  - 内置 `exec_command` / `wait_command` / `cancel_command` / `read_file` / `search` / `apply_patch` / `invoke_subagent` 等工具；文件工具限制在工作区内，命令直接在宿主机执行并继承宿主环境与 `$HOME`（不支持外部 sandbox 隔离）。
  - Native durable conversation 使用 ADS state store 中的 provider-neutral transcript，按 completed turn 恢复；上下文发送前经过独立的 token-aware projection 与 usage 校准。
  - Native provider capability 按 `supported` / `unsupported` / `unknown` 协商；未知或不支持的能力在请求前以结构化错误拒绝，不静默降级（见 [ADR 0026](adr/0026-native-runtime-lifecycle-and-capability-contract.md)）。
- **ACP Runtimes（`ads-acp`：`codex-acp` / `agy acp`）**：
  - 基于统一 ACP stdio JSON-RPC 内核运行 `codex-acp` 与 `agy acp`（支持宿主机默认账号及多账号隔离 profile），自动发现模型目录与推理强度。
  - 具备活动感知看门狗（`ADS_ACP_IDLE_TIMEOUT_MS`）、空闲进程 TTL 回收（`ADS_ACP_SESSION_IDLE_TTL_MS`）与独立进程组清理保护（见 [ADR 0072](adr/0072-generic-acp-v1-runtime-kernel.md)、[ADR 0077](adr/0077-activity-aware-liveness-and-resilient-timeouts.md)）。
- **通用 Subagent 与一等可点进子会话（[ADR 0080](adr/0080-single-lane-workspace-with-inline-reviewer-subagent.md)、[ADR 0081](adr/0081-first-class-clickable-subagent-child-threads.md)、[ADR 0082](adr/0082-full-acp-subagent-conversations-and-async-transcript-sync.md)）**：
  - Native 通过内置 `invoke_subagent` 在当前 turn 内启动严格隔离上下文的流式子完成循环（支持 `read_only` 模式），为每次调用分配持久化 `childSessionId`，并在 `WEB_SUBAGENT_NAMESPACE` 下独立持久化完整 `user`、`thought`、`command`、`file_change`/`patch`、`ai` 与 `error` 记录。
  - ACP 运行时统一产出完整持久化的 `acp_bridged` 子会话：`codex-acp` 在初始化阶段声明 `clientCapabilities.subagents: {}` 并通过 `AcpEventBridge` 实时桥接原生 `subagent_update`、`session_message`、子会话 `config_option_update`、`thought`、工具输出与统一 diff；`agy acp` 识别异步 `invoke_subagent` 生命周期，在后台持续增量同步 `conversation_summaries.db` 与 `transcript.jsonl`/`transcript_full.jsonl`，并在 `GET /api/subagents/:childSessionId` 提供幂等按需回填（服务端严格剥离宿主机本地转录路径，不向 HTTP/WS 泄露）。
  - SQLite v55 在 `subagent_sessions` 中记录 `upstream_session_id`、`transcript_path`、`background_async` 与 `ingested_step_count`，并通过 `HistoryStore::upsert_status_by_kind` 原位刷新父对话 `subagent:<childSessionId>` 卡片状态、模型、真实耗时与结论摘要。
  - 父对话通过聚合 `type: "subagent"` 帧渲染可点击的 `SubagentCard`，点击后在 `Acopilot` 内钻取进入独立只读子会话视图（复用 `MainChat.vue` / `MainChatMessageList.vue`），通过 `/api/subagents/:childSessionId` 与只读子 WebSocket 实时查看完整过程，返回父会话零干扰。
- **上游重试与安全守卫**：
  - 统一有界瞬态重试策略（`ADS_UPSTREAM_RETRY_COUNT`），自动识别 408/425/429/5xx/520–524 及断流，仅在未产生工具副作用前指数退避重试（[ADR 0076](adr/0076-unified-bounded-transient-retry-for-native-and-acp.md)）。
  - 命令执行边界集成不可变安全中间件（`MiddlewarePipeline`），阻止破坏 ADS 自身进程或 SQLite 数据库的危险命令。

### 2.3 状态同步协议与双向通信 (Durable Sync Protocol)
- 客户端与服务端基于增量序列号（`seq`）与 WebSocket 建立长连接通信，仅在 `Acopilot` 单车道维持单一连接。
- 服务端记录 `SyncEvent` 事件流，客户端断线重连后通过 `/api/sync/events?afterSeq=...` 自动对账补齐断线期间产生的所有消息、命令与 subagent 事件。
- 每个浏览器标签页维持独立的同步游标，避免多标签页状态竞争或事件丢失。

### 2.4 定时任务与编译引擎 (Scheduler Engine)
- 内置 Cron 调度引擎（`ads-runtime::scheduler`），支持自然语言定时指令编译（`NativeScheduleCompiler`）。
- 对话输出符合规格的 `ads-schedule` 代码块后，由编译器校验并存入工作区 `ads.db`，定时驱动无头 Agent 执行冻结的 Prompt，并将结果写入 `schedule_runs` 及 Web 通知流。
