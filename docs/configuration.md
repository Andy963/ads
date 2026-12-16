# ADS 完整环境变量参考手册

ADS (`rust-server`) 在启动时直接读取进程环境变量（不会自动解析 `.env` 文件；可通过 shell `source` 或 systemd `EnvironmentFile` 注入）。

---

## 1. 核心路径与工作区配置

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_STATE_DIR` | `.ads` | ADS 全局状态目录，存放 `state.db`、`workspaces.db` 及全局运行时数据 |
| `ADS_STATE_DB_PATH` | `$ADS_STATE_DIR/state.db` | 全局 SQLite 状态库路径覆盖 |
| `ADS_DATABASE_PATH` / `ADS_WORKSPACES_DATABASE_PATH` | `$ADS_STATE_DIR/workspaces.db` | 工作区注册表数据库路径覆盖（`ADS_DATABASE_PATH` 优先；支持 `sqlite://` 前缀） |
| `ALLOWED_DIRS` | 当前工作区根目录 | Web Console 允许访问和切换的工作区根目录白名单（逗号分隔） |
| `ADS_WEB_CLIENT_DIR` | 自动探测 | 显式指定构建后的 Web 前端静态资源目录（如 `client/dist`） |

---

## 2. Web 服务、安全与历史配置

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_WEB_HOST` | `127.0.0.1` | HTTP 与 WebSocket 监听地址 |
| `ADS_WEB_PORT` | `8787` | HTTP 与 WebSocket 监听端口 |
| `ADS_WEB_MAX_CLIENTS` | `32` | 允许同时建立的最大 WebSocket 客户端连接数 |
| `ADS_WEB_WS_PING_INTERVAL_MS` | `30000` | WebSocket 协议层 Ping 间隔（毫秒）。客户端不再发送应用层心跳，存活检测只依赖这一项 |
| `ADS_WEB_WS_MAX_MISSED_PONGS` | `6` | 判定连接断开前允许连续丢失的 Ping 次数。按默认值算，后台挂起约三分钟的标签页不会被判死 |
| `ADS_WEB_WS_MAX_PAYLOAD_BYTES` | `16777216` (16MB) | 单个 WebSocket 帧的最大允许字节数 |
| `ADS_WEB_WS_OUTBOUND_QUEUE_CAPACITY` | `256` | 每个 WebSocket 物理连接的出站有界队列容量，写满后触发限流关闭（close code `4429`） |
| `ADS_WEB_ALLOWED_ORIGINS` | 未设置 | 跨域与 WebSocket 握手白名单（逗号分隔），未设置时仅放行同源与 localhost |
| `ADS_TRUSTED_PROXIES` | 未设置 | 可信反向代理 IP/CIDR 列表（逗号分隔），用于从 `X-Forwarded-For` / `Forwarded` 中自右向左剥离可信代理跳数 |
| `ADS_WEB_SESSION_TTL_SECONDS` | `604800` (7天) | 登录状态认证 Cookie 的有效期（秒） |
| `ADS_WEB_SESSION_PEPPER` | 必填（Web 服务启动） | 用于 Web Session Token 哈希的混淆密钥（不影响用户密码的 `scrypt` 哈希）；启动 Web 服务时未设置或为空白将直接报错退出，`init-admin` / `reset-admin` / `rotate-credential-key` 管理命令不要求该变量。配置独立 `ADS_CREDENTIAL_MASTER_KEY` 后，修改本变量仅会使既有 Web Session 失效而不会影响已保存的服务商 API 密钥；未配置 `ADS_CREDENTIAL_MASTER_KEY` 时仍按旧版兼容路径用于派生上游凭据 v1 密钥（见 [ADR 0079](adr/0079-harden-web-auth-boundary-and-require-session-pepper.md)、[ADR 0087](adr/0087-decouple-credential-master-key-and-support-key-rotation.md)） |
| `ADS_CREDENTIAL_MASTER_KEY` | 未设置（兼容回退至 `ADS_WEB_SESSION_PEPPER`） | 专用于上游服务商 API 密钥 AES-256-GCM 加密的独立主密钥（启用后写入带 `keyId` 的 v2 信封，与 Web Session Pepper 解耦）；推荐生产部署显式配置 |
| `ADS_CREDENTIAL_KEY_ID` | 自动派生（`k-<16位十六进制>`） | 可选的当前凭据主密钥标识（1–64 位 ASCII 字母/数字/`. _ -`，须与 `ADS_CREDENTIAL_MASTER_KEY` 同时设置）；未设置时由派生密钥确定性计算 |
| `ADS_CREDENTIAL_PREVIOUS_KEYS` | 未设置 | 可选的旧凭据密钥列表（逗号或换行分隔，建议密钥不含逗号），用于密钥轮换窗口期内的只读回退解密（同时兼容旧 v1 与 v2 信封）；执行 `ads-server rotate-credential-key` 后即可安全移除 |
| `ADS_WEB_COOKIE_SECURE` | `auto` | 认证 Cookie 的 Secure 属性 (`auto` / `true` / `false`) |
| `ADS_WEB_PUSH_PUBLIC_KEY` | 未设置 | Web Push 的 VAPID 公钥；仅在服务端完成配置后返回给已登录客户端 |
| `ADS_WEB_PUSH_PRIVATE_KEY` | 未设置 | Web Push 的 VAPID 私钥，只能保存在服务端环境中 |
| `ADS_WEB_PUSH_SUBJECT` | 未设置 | VAPID 联系 URI，例如 `mailto:admin@example.com` |
| `ADS_WEB_LOGIN_MAX_ATTEMPTS` | `5` | 触发 IP/用户名锁定的连续密码错误阈值（并发登录在校验前会预占尝试额度） |
| `ADS_WEB_LOGIN_LOCKOUT_MS` | `300000` (5分钟) | 触发锁定后的基础冷却时长（毫秒） |
| `ADS_WEB_LOGIN_MAX_CONCURRENCY` | `4` | 登录密码 `scrypt` 校验（单次约 16 MiB 工作集）的最大应用层并发数（最小 `1`），用于防止突发请求耗尽内存或 Tokio 阻塞线程池 |
| `ADS_WEB_SESSION_SLIDING` | `false` | 是否开启滑动刷新 Session 有效期 |
| `ADS_HISTORY_MAX_ENTRIES_PER_SESSION` | `200` | 单会话保留的历史消息条数上限 |
| `ADS_HISTORY_MAX_TEXT_LENGTH` | `65536` | 单条历史记录文本的最大保留字符/字节长度 |

---

## 3. Agent 运行时与执行器配置

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_AGENT_RUNTIME` | 已弃用（忽略） | 历史变量；服务启动默认使用 `native`，并在客户端 UI 中按会话实时切换可用运行时（非空设置会打印弃用提示） |
| `CODEX_HOME` | `~/.codex` | Codex 配置、认证凭据及全局技能目录根路径 |
| `GEMINI_HOME` | `~/.gemini` | Antigravity Host-default 配置与认证凭据目录根路径 |
| `ADS_CODEX_ACP_BIN` | `codex-acp` | Codex ACP 适配器二进制路径或别名（例如 `@agentclientprotocol/codex-acp`），通过 ACP stdio 协议接入并复用 `$CODEX_HOME` 持久化凭据 |
| `ADS_AGY_BIN` | `agy` | Antigravity CLI 二进制路径或别名，通过 `agy acp --stdio` 接入 |
| `ADS_AGY_USAGE_AUTO_REFRESH_ENABLED` | `true` | 是否在 Antigravity 大回合结束后于后台自动刷新一次只读 `/usage` 配额缓存（设为 `0` / `false` 可关闭） |
| `ADS_AGY_USAGE_AUTO_REFRESH_MIN_TURN_MS` | `90000` (90秒) | 触发后台自动 `/usage` 刷新的单回合耗时下限（毫秒，`0` 表示不按耗时触发） |
| `ADS_AGY_USAGE_AUTO_REFRESH_MIN_TOOL_CALLS` | `6` | 触发后台自动 `/usage` 刷新的单回合工具调用数下限（`0` 表示不按工具数触发；发生子代理调用时也会视为大回合） |
| `ADS_AGY_USAGE_AUTO_REFRESH_COOLDOWN_MS` | `900000` (15分钟) | Antigravity 大回合后台 `/usage` 自动刷新的最小间隔（毫秒）；若当前时间已跨过已记录的 `5h` 重置时间可提前触发一次 |
| `ADS_AGY_USAGE_AUTO_REFRESH_FAILURE_COOLDOWN_MS` | `1800000` (30分钟) | 后台 `/usage` 自动刷新遇到验证、鉴权或瞬态错误后的静默熔断冷却时长（毫秒），期间不自动重试 |
| `ADS_ACP_PROBE_TIMEOUT_MS` / `ADS_AGENT_PROBE_TIMEOUT_MS` | `60000` (60秒) | 启动时探测 ACP Agent（`codex` / `agy*`）可用性与模型目录的超时时间（毫秒）；`ADS_ACP_PROBE_TIMEOUT_MS` 优先 |
| `ADS_ACP_IDLE_TIMEOUT_MS` / `ADS_AGENT_IDLE_TIMEOUT_MS` | `900000` (15分钟) | ACP 活跃 turn 的无活动看门狗超时（毫秒），`0` 表示禁用。任一 ACP 协议帧/stderr 均刷新活跃度，工具执行与权限审批期间自动暂停计时，不会对持续进展的长 turn 做 wall-clock 硬超时；真正静默超时后自动终止并重启卡死子进程 |
| `ADS_ACP_POST_OUTPUT_IDLE_TIMEOUT_MS` | `120000` (2分钟) | ACP 尾部输出静默兜底超时（毫秒），`0` 表示禁用。仅在已流式输出最终助手正文、且当前无运行中工具、无待审批权限、无活跃原生或后台子代理时生效；可快速回收上游 ACP 在吐完正文后卡死不返回 `session/prompt` 终态的进程，保留已输出正文并释放排队消息 |
| `ADS_ACP_SESSION_IDLE_TTL_MS` | `1800000` (30分钟) | ACP 空闲子进程在 turn 之间的保活 TTL（毫秒），`0` 表示禁用自动回收；仅回收非运行中会话，不影响活跃 turn |
| `ADS_ACP_RPC_TIMEOUT_MS` | `60000`（生命周期 RPC 默认 `180000`） | ACP 控制面 JSON-RPC 请求超时（毫秒）；`initialize` / `session/new` / `session/resume` / `session/load` 至少使用 180 秒窗口，resume/load 超时后自动重建子进程并回退 `session/new` |
| `ADS_UPSTREAM_RETRY_COUNT` | `3` | Native 与 ACP（`codex` / `agy*`）运行时遭遇上游瞬态网络/服务故障或提前 SSE 断流时的默认自动安全重试次数（按轮次在当前轮输出/工具前生效，`0` 表示关闭） |
| `ADS_NATIVE_STREAM_IDLE_TIMEOUT_MS` | `600000` (10分钟) | Native 上游 HTTP 流的单次响应头/chunk 空闲读超时（毫秒），`0` 表示禁用；配合 30 秒 TCP keepalive 防止半开连接无限挂起，不限制持续流式输出的总时长 |
| `ADS_NATIVE_RUNTIME_TURN_TIMEOUT_MS` | `0`（不限制） | 可选的原生 turn 总时长安全上限（毫秒）；`0` 或未设置时不做 wall-clock 硬超时，仅受用户取消、流空闲读超时与各工具自身约束 |
| `AGENT_EXEC_TOOL_ALLOWLIST` | 未设置（不限制） | Native `exec_command` 可执行命令白名单（逗号分隔）；未设置或包含 `*` 时不做命令名白名单限制（安全拦截仍始终生效） |

---

## 4. 原生运行时 (Native Runtime)

Native Runtime 是默认后端，使用 **Settings → Providers** 中配置的 OpenAI 兼容服务商与加密凭据。启动时 `RuntimeRegistry` 会自动探测所有可用运行时（`native`、经 ACP 接入的 `codex`、以及宿主机默认/多账号隔离的 `agy*`），支持在客户端即时切换并通过共享 `HistoryStore` 延续对话上下文（[ADR 0028](adr/0028-cross-runtime-session-continuation-via-history-injection.md)、[ADR 0074](adr/0074-dynamic-runtime-autoprobing-and-multi-account-switcher.md)、[ADR 0075](adr/0075-unify-codex-and-antigravity-on-acp-and-scope-providers-to-native.md)）。每轮 Native 对话都会把 `Acopilot` 会话的 durable transcript id 写入 `history_session_links`，因此会话列表可以列出 Native 会话；选择其他会话时从 `HistoryStore` 读取已保存 transcript 并注入新 Native session，不恢复 provider thread；选择当前会话则直接续接已有 transcript，不会重置。

内置 `exec_command` 默认等待 10 秒，未退出则返回 `running: true` 和 `session_id`，进程继续运行；通过 `wait_command` 等待同一进程并获取增量输出，通过 `cancel_command` 显式取消。`yield_time_ms` 只控制单次等待（最大 30 秒），不杀进程。命令默认没有执行时长上限；仅在显式指定时设置独立的 `max_runtime_ms`。

命令会话隔离在当前 turn，最多同时保留 16 个运行中或尚未取走结果的会话，这是进程／内存资源限制而非总轮数限制。模型提前结束时，运行时先收集未完成命令的真实退出结果再交还模型；运行中状态不会被记成验证成功。取消、turn deadline、重置或异常退出会清理进程组；重启只恢复历史证据，不恢复进程句柄，也不自动重跑命令。输出按完整行增量读取并脱敏，超长行／溢出明确标记截断。

`read_file` 未指定 `line_count` 时默认读取 1,000 行，显式上限为 2,000 行；只读 `search` 的操作超时为 30 秒。Native Runtime 还内置通用 `invoke_subagent` 工具（见 [ADR 0080](adr/0080-single-lane-workspace-with-inline-reviewer-subagent.md)、[ADR 0081](adr/0081-first-class-clickable-subagent-child-threads.md)），可在当前 turn 内拉起严格隔离上下文的流式子完成循环（支持 `read_only` 模式），并将完整子对话独立持久化为可点击进入的 Subagent 子会话。

### 模型 Token 预算

模型编辑器可设置 `max_input_tokens`（总上下文窗口）和 `max_output_tokens`（输出上限），也可通过高级 JSON 编辑。有效配置按以下顺序解析：

1. 模型 canonical 字段 `max_input_tokens` / `max_output_tokens`。
2. 兼容旧字段：输入侧依次为 `contextWindow`、`context_window`、`modelContextWindow`、`model_context_window`、`maxContextTokens`、`max_context_tokens`；输出侧为 `maxTokens`。
3. 默认回退值：`262,144`（输入窗口）与 `131,072`（输出预留）。

输入窗口允许 256–100,000,000，输出上限允许 1–100,000,000，均为整数；非法值不生效。未配置输出时使用默认上限并限制为不超过 `contextWindow - 64`；为避免没有输入空间，有效输出最多为 `contextWindow - 64`，projection 预留和上游 Chat Completions 的 `max_tokens` 使用同一个有效上限。输入预算等于上下文窗口减去输出预留，系统提示与工具定义也计入输入预算。不可拆分的请求仍超预算时会在调用前明确报错。

工具循环中，上一成功请求的实际 `input_tokens` 与该请求**实际投影内容**的原始估算值用于校准下一请求（比例至少为 1）；新增工具输出、工具定义及收尾请求均按同一比例预算。不使用累计费用、`output_tokens` 或 `total_tokens` 作为上下文占用。usage 缺失时保留本轮最近的有效校准；尚无有效 usage 时使用字符估算。校准不跨用户 turn、重试或模型选择保留，也不写回 transcript。

### Native lifecycle 与 capability 边界

- `durable` Web/Acopilot session 将 completed Native turn 保存到 ADS state store；每次 subagent 调用保持独立空上下文推理，并以一等子会话记录持久化到 `subagent_sessions` 与 `WEB_SUBAGENT_NAMESPACE` 的 `HistoryStore` / `SyncEventStore`（支持刷新、重连与重启后完整审计，父会话清空或项目删除时级联清理）。
- 只有 completed turn 才会恢复。interrupted、failed 和 cancelled turn 保留审计记录，但不会作为成功上下文重放；下一次 provider request 使用 durable transcript 的 token-budgeted projection。
- Native command 直接在宿主机执行，保留现有 safety、allowlist、timeout、output 和 cancellation 检查，并继承宿主 environment 与 `$HOME`。运维不能把 `native` 视为外部 ACP 沙箱运行时的等价模式。
- Provider capability 为 `supported`、`unsupported` 或 `unknown`。请求 unsupported 或 unknown 能力时，在 provider request 前以结构化 `NATIVE_CAPABILITY_UNSUPPORTED` error 失败，不做静默降级。

---

## 5. 技能、记忆与外部扩展

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_MIGRATE_LEGACY_SKILLS` | `1` | 是否在技能加载时自动非破坏性迁移遗留的 `$ADS_STATE_DIR/.agent/skills` 技能到 `$CODEX_HOME/skills`（设为 `0` 可关闭） |
| `ADS_SKILLS_METADATA_PATH` | 未设置 | 可选技能元数据 JSON 文件路径覆盖 |
| `ADS_BUILTIN_SKILLS_DIR` | 自动探测 | 可选内置技能目录路径覆盖 |
| `ADS_MEMORY_MAX_TOKENS` | `1024` | 工作区记忆写入与裁剪的最大 Token 预算 |
| `CFMEM_URL` | 未设置 | 可选 Cloudflare Memory 服务基地址（仅 Native Runtime 使用；需与 `CFMEM_API_KEY` 同时配置） |
| `CFMEM_API_KEY` | 未设置 | 可选 Cloudflare Memory API 密钥 |
| `CFMEM_RECALL_TOP_K` | `5` | 每次 CFMem 召回的最大记忆条数 |
| `CFMEM_TIMEOUT_MS` | `2000` | CFMem 请求超时（毫秒） |

> **可选外部 Skill 变量（ADS 主程序不读取）**：如在当前环境中调用外部 `$CODEX_HOME/skills/tavily-research/scripts/tavily-cli.cjs` 执行联网搜索/抓取，该脚本会读取进程环境中的 `TAVILY_BASE_URL` 与 `TAVILY_API_TOKEN`。ADS 主程序自身不依赖这两个变量。

---

## 6. 定时调度器 (Scheduler)

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_SCHEDULER_ENABLED` | `true` | 是否开启内置 Scheduler 调度引擎 |
| `ADS_SCHEDULER_TICK_MS` | `5000` | 调度轮询触发周期（毫秒） |
| `ADS_SCHEDULER_IDLE_RECYCLE_MS` | `300000` (5分钟) | 空闲工作区调度器队列实例的回收时间（毫秒，最小 `0`） |
| `ADS_SCHEDULER_LEASE_TTL_MS` | `30000` (30秒) | 调度运行租约有效期（毫秒） |
| `ADS_SCHEDULER_DUE_LIMIT` | `20` | 单次 tick 最多认领的到期任务数量 |
| `ADS_SCHEDULER_RUNNER_POLL_MS` | `1000` | 调度执行器轮询间隔（毫秒） |
| `ADS_SCHEDULER_RUNNER_TIMEOUT_SECS` | `1800` (30分钟) | 单次定时任务运行的硬超时时间（秒） |
| `ADS_SCHEDULER_RUNNER_CONCURRENCY` | `1` | 定时任务的最大并发执行数 |
| `ADS_SCHEDULER_OWNER` | `scheduler` | 调度运行归属标识 |
| `ADS_SCHEDULER_AGENT` | 未设置 | 可选指定 Scheduler 执行时使用的运行时/Agent ID（如 `native`、`codex`、`agy`） |
| `ADS_SCHEDULER_MODEL` | 未设置 | Scheduler 执行定时 Prompt 时使用的模型覆盖 |
| `ADS_SCHEDULER_COMPILE_TIMEOUT_MS` | `120000` | 定时指令自然语言编译的超时时限（毫秒） |
| `ADS_SCHEDULER_COMPILE_MAX_ATTEMPTS` | `2` | 定时指令自然语言编译的最大尝试次数 |
| `ADS_SCHEDULER_COMPILE_MODEL` | 未设置 | 定时指令自然语言编译使用的模型覆盖 |

---

## 7. 模型服务与 Web 语音配置

「模型配置」面板包含服务商（**Providers**）、运行时（**Runtimes**）以及对话（**Conversation**）、转录（**Transcription**）、纠错（**Correction**）三个服务。服务商及模型目录由服务端统一管理；服务只保存启用模型和默认模型的引用，不复制连接或模型配置。语音阶段选项及加密凭据属于当前登录账户，跨项目和设备共享。

### 服务商（多上游）

「模型配置 → 服务商」管理命名的上游服务商：名称、Base URL、API 密钥与可选的 Wire API 提示（默认 `responses`）。可随时查看和编辑已有服务商；相同地址下留空密钥表示保留，更换服务地址必须重新填写匹配的新密钥。密钥仅保存在服务端 AES-256-GCM 加密存储中，读取接口只返回是否已配置，不返回密钥。

### 凭据主密钥拆分与轮换手册

推荐将 `ADS_CREDENTIAL_MASTER_KEY` 与 `ADS_WEB_SESSION_PEPPER` 分开配置（见 [ADR 0087](adr/0087-decouple-credential-master-key-and-support-key-rotation.md)）：

1. **从旧版 `ADS_WEB_SESSION_PEPPER` 迁移到独立主密钥**：在环境中新增 `ADS_CREDENTIAL_MASTER_KEY`（保留现有 `ADS_WEB_SESSION_PEPPER`，或将旧 Pepper 放入 `ADS_CREDENTIAL_PREVIOUS_KEYS`），先预检再原子重加密：

```bash
ADS_CREDENTIAL_MASTER_KEY="<new-master-key>" \
ADS_CREDENTIAL_PREVIOUS_KEYS="<old-pepper-or-key>" \
ads-server rotate-credential-key --dry-run

ADS_CREDENTIAL_MASTER_KEY="<new-master-key>" \
ADS_CREDENTIAL_PREVIOUS_KEYS="<old-pepper-or-key>" \
ads-server rotate-credential-key
```

2. **后续轮换 `ADS_CREDENTIAL_MASTER_KEY`**：
   - 在线零停机轮换：先将新密钥设为 `ADS_CREDENTIAL_MASTER_KEY` 并把旧主密钥移入 `ADS_CREDENTIAL_PREVIOUS_KEYS`，重启 `ads-server` 使运行中服务同时识别新旧密钥；再执行 `ads-server rotate-credential-key --dry-run` 与 `ads-server rotate-credential-key` 完成原子重加密；最后移除 `ADS_CREDENTIAL_PREVIOUS_KEYS` 并再次重启即可。
   - 离线轮换：也可先停止 `ads-server`，用新旧密钥执行 `ads-server rotate-credential-key --dry-run` 与 `ads-server rotate-credential-key`，随后仅配置新的 `ADS_CREDENTIAL_MASTER_KEY` 启动服务。
3. **仅轮换 `ADS_WEB_SESSION_PEPPER`**：完成第 1 步后，直接替换 `ADS_WEB_SESSION_PEPPER` 并重启服务即可强制所有 Web Session 重新登录，已保存的服务商 API 密钥保持可读无需重新填写。

每个服务商下面列出其模型，可以同步上游目录，也可以手动添加、编辑名称和模型选项。同步只新增模型，不覆盖已有别名、选项或推理强度，也不自动启用新模型。不同服务商的同名模型以配置 ID 区分。旧的未关联模型保留在待关联分组中，需要手动指定服务商。

- **Settings → Providers 专用于 `native` 运行时**：`native` 运行时经保存的模型配置解析服务商地址、加密密钥及 API format；`codex` 与 `agy` 通过 ACP 自动发现可用模型及推理强度并复用各自持久化凭据（见 [ADR 0075](adr/0075-unify-codex-and-antigravity-on-acp-and-scope-providers-to-native.md)）。
- `native` 运行时经保存的模型配置解析服务商地址、加密密钥及 API format。`responses` 使用 `/responses`，`chat` 使用 `/chat/completions`；未设置格式的旧服务商仍走 Chat。未知格式会在请求前报错，不会静默切换协议端点。
- Native Responses 支持流式/非流式文本、图片、函数工具及结构化输出（仍需启用对应 capability）。输出上限映射为 `max_output_tokens`，effort 映射为 `reasoning.effort`。它使用 `store: false`、完整本地投影和 scoped output replay，不依赖 provider conversation；encrypted reasoning 不显示在 UI，也不作为日志内容输出。模型、端点、凭据或协议变更后不跨连接回放 opaque metadata，保留通用对话与工具证据。详见 [ADR 0037](adr/0037-native-responses-protocol.md)。
- 删除模型（包括旧的未关联模型）前会明确确认同时移除服务引用；删除默认模型时选择剩余候选，没有候选则清空默认。引用调整与删除在同一事务中执行，失败时全部回滚。删除服务商仍需先移除其服务引用；删除服务商不会删除关联模型，模型保留为待关联。

### 服务启用与默认模型

三个服务均可从目录启用多个候选。非空候选列表必须指定且只能指定一个默认模型；没有候选时默认模型为空。

- **对话**：`Acopilot` 顶部与输入框选择器只能选择当前运行时可用且已启用的对话模型。Native 默认推理强度为 `high`，默认选项为 `medium`、`high`，模型选项可显式配置其他支持的强度。
- **转录、纠错**：候选可以有多个，但每次请求只使用各自的默认模型，不并行调用、轮询或自动切换候选。两阶段的默认选择在请求开始时固定；中途修改默认只影响下一次请求。
- 连接地址及密钥只在服务商处编辑。转录和纠错页面分别保存其候选、默认模型及阶段选项，不再填写另一份连接信息。

### 语音阶段选项与迁移

- **转录**：语言默认 `zh`，留空自动检测，可设置专用提示词，最大上传 25 MiB。需要在目录中配置可转录音频的模型并将其设为该服务默认。
- **纠错**：默认关闭，可编辑专用系统提示词（最多 8000 字符，不允许空白），恢复默认只修改表单，保存后生效。高级设置可调整思考强度（默认高）和纠错超时。
- 两阶段分别解析所选模型所属服务商的密钥；可以使用同一服务商，也可以使用不同服务商。浏览器不持久化密钥输入，离开服务商编辑框会清空未提交密钥。
- 保存一个阶段的选项不会覆盖另一个阶段，也不依赖上游连接成功。
- 默认转写超时 120 秒，纠错 15 秒，总处理 135 秒；范围均为 1–180 秒，无自动重试。纠错失败或超时保留原始转写。
- **测试已保存的配置** 位于语音转写页：上传所选音频，只使用已保存设置，不保存草稿；启用纠错时还会调用纠错服务，可能产生费用。

Web 路径不读取原语音环境变量、Groq 环境密钥或 Codex 凭据，不自动导入秘密，不回退到技能。未配置、禁用、损坏或解密失败均不会激活环境回退。
