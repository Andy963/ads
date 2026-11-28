# ADS 完整环境变量参考手册

ADS 会在启动时从当前工作目录向上查找 `.env` 文件，并自动合并 `.env.local` 中的覆盖配置。也可以通过 `ADS_ENV_PATH` 显式指定配置路径。

---

## 1. 核心与系统基础配置

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_STATE_DIR` | `<repo>/.ads` | ADS 全局状态目录，存放 `state.db` 及全局运行时数据 |
| `ADS_STATE_DB_PATH` | `$ADS_STATE_DIR/state.db` | 全局 SQLite 数据库路径覆盖 |
| `ALLOWED_DIRS` | 当前运行目录 | Web Console 与 Telegram 允许访问/切换的工作区根目录列表（逗号分隔） |
| `SANDBOX_MODE` | `workspace-write` | Codex/Worker 默认沙箱权限：`read-only`、`workspace-write` 或 `danger-full-access`；Native Runtime 不提供 sandbox isolation，命令直接宿主机执行 |
| `ADS_ENV_PATH` | 未设置 | 显式指定被加载的 `.env` 配置文件绝对路径 |
| `ADS_DEBUG` | `0` | 设为 `1` 启用 Debug 级别详细日志 |
| `ADS_LOG_FILE` / `ADS_LOG_DIR` | 未设置 | 运行时日志输出文件或目录 |
| `ADS_LOG_STDOUT` | 未设置 | 控制日志是否同时镜像输出至 stdout |

---

## 2. Web 服务与安全配置

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_WEB_HOST` | `127.0.0.1` | HTTP 与 WebSocket 监听地址 |
| `ADS_WEB_PORT` | `8787` | HTTP 与 WebSocket 监听端口 |
| `ADS_WEB_MAX_CLIENTS` | `32` | 允许同时建立的最大 WebSocket 客户端连接数 |
| `ADS_WEB_WS_PING_INTERVAL_MS` | `30000` | WebSocket 协议层 Ping 间隔（毫秒）。客户端不再发送应用层心跳，存活检测只依赖这一项 |
| `ADS_WEB_WS_MAX_MISSED_PONGS` | `6` | 判定连接断开前允许连续丢失的 Ping 次数。按默认值算，后台挂起约三分钟的标签页不会被判死 |
| `ADS_WEB_WS_MAX_PAYLOAD_BYTES` | `16777216` (16MB) | 单个 WebSocket 帧的最大允许字节数 |
| `ADS_WEB_WS_OUTBOUND_QUEUE_CAPACITY` | `256` | 每个 WebSocket 物理连接的出站有界队列容量，写满后触发限流关闭（close code `4429`） |
| `ADS_WEB_ALLOWED_ORIGINS` | 未设置 | 跨域与 WebSocket 握手白名单，未设置仅放行同源与 localhost |
| `ADS_WEB_SESSION_TTL_SECONDS` | `604800` (7天) | 登录状态认证 Cookie 的有效期 |
| `ADS_WEB_SESSION_PEPPER` | 必填（Web 服务启动） | 仅用于 Web Session Token 哈希的混淆密钥（不影响用户密码的 `scrypt` 哈希）；启动 Web 服务时未设置或为空白将直接报错退出，`init-admin` / `reset-admin` 管理命令不要求该变量。首次启用或修改该值会使所有既有 Session 失效并要求重新登录（见 [ADR 0079](adr/0079-harden-web-auth-boundary-and-require-session-pepper.md)） |
| `ADS_WEB_COOKIE_SECURE` | `auto` | 认证 Cookie 的 Secure 属性 (`auto` / `true` / `false`) |
| `ADS_WEB_PUSH_PUBLIC_KEY` | 未设置 | Web Push 的 VAPID 公钥；仅在服务端完成配置后返回给已登录客户端 |
| `ADS_WEB_PUSH_PRIVATE_KEY` | 未设置 | Web Push 的 VAPID 私钥，只能保存在服务端环境中 |
| `ADS_WEB_PUSH_SUBJECT` | 未设置 | VAPID 联系 URI，例如 `mailto:admin@example.com` |
| `ADS_WEB_LOGIN_MAX_ATTEMPTS` | `5` | 触发 IP/用户名锁定的连续密码错误阈值（并发登录在校验前会预占尝试额度） |
| `ADS_WEB_LOGIN_LOCKOUT_MS` | `300000` (5分钟) | 触发锁定后的基础冷却时长 |
| `ADS_WEB_LOGIN_MAX_CONCURRENCY` | `4` | 登录密码 `scrypt` 校验（单次约 16 MiB 工作集）的最大应用层并发数（最小 `1`），用于防止突发请求耗尽内存或 Tokio 阻塞线程池 |
| `ADS_WEB_SESSION_SLIDING` | `false` | 是否开启滑动刷新 Session 有效期 |
| `ADS_ADVISOR_CODEX_MODEL` | 未设置 | Advisor Lane 专用的 Codex 模型覆盖（旧名 `ADS_PLANNER_CODEX_MODEL` 仍兼容，已弃用） |
| `ADS_ADVISOR_SANDBOX_MODE` | `danger-full-access` | Codex/Advisor Lane 沙箱权限覆盖；用于需要调用 GitHub CLI 的场景。非法值安全回退为 `workspace-write`（旧名 `ADS_PLANNER_SANDBOX_MODE` 仍兼容，已弃用）；不影响 Native Runtime 的直接宿主机执行语义 |
| `ADS_SCHEDULER_MODEL` | 未设置 | Scheduler 执行定时 Prompt 时使用的模型覆盖 |
| `ADS_REVIEW_TEST_COMMAND` | 已由 Reviewer 自主选择替代 | 历史兼容配置；当前由 Reviewer 按 diff 自主选择验证命令（见 ADR 0060 / ADR 0066） |

---

## 3. Agent 运行时与执行器配置

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_AGENT_RUNTIME` | `native` | 启动时首选默认 Agent 运行时：`native`（默认，使用 Settings → Providers 配置的 OpenAI 兼容端点）、`codex`（经 ACP 协议 `codex-acp` 运行）或 `agy`（经 ACP 协议 `agy acp` 运行）；所有可用运行时均会自动探测并在客户端实时切换 |
| `ADS_CODEX_ACP_BIN` | `codex-acp` | Codex ACP 适配器二进制路径或别名（例如 `@agentclientprotocol/codex-acp`），通过 ACP stdio 协议接入并复用 `$CODEX_HOME` 持久化凭据 |
| `ADS_AGY_BIN` | `agy` | Antigravity CLI 二进制路径或别名，通过 `agy acp --stdio` 接入 |
| `ADS_AGENT_PROBE_TIMEOUT_MS` / `ADS_ACP_PROBE_TIMEOUT_MS` | `60000` (60秒) | 启动时探测 ACP Agent（`codex` / `agy*`）可用性与模型目录的超时时间（毫秒）；`ADS_ACP_PROBE_TIMEOUT_MS` 优先 |
| `ADS_ACP_IDLE_TIMEOUT_MS` / `ADS_AGENT_IDLE_TIMEOUT_MS` | `900000` (15分钟) | ACP 活跃 turn 的无活动看门狗超时（毫秒），`0` 表示禁用。任一 ACP 协议帧/stderr 均刷新活跃度，工具执行与权限审批期间自动暂停计时，不会对持续进展的长 turn 做 wall-clock 硬超时；真正静默超时后自动终止并重启卡死子进程 |
| `ADS_ACP_SESSION_IDLE_TTL_MS` | `1800000` (30分钟) | ACP 空闲子进程在 turn 之间的保活 TTL（毫秒），`0` 表示禁用自动回收；仅回收非运行中会话，不影响活跃 turn |
| `ADS_ACP_RPC_TIMEOUT_MS` | `60000`（生命周期 RPC 默认 `180000`） | ACP 控制面 JSON-RPC 请求超时（毫秒）；`initialize` / `session/new` / `session/resume` / `session/load` 至少使用 180 秒窗口，resume/load 超时后自动重建子进程并回退 `session/new` |
| `ADS_AGENT_MAX_RUN_TIMEOUT_MS` | `43200000` (12小时)| 历史 CLI 最大运行时长保护（毫秒），`0` 表示禁用 |
| `ADS_CLI_POST_COMPLETION_GRACE_MS`| `10000` (10秒) | CLI 报告终态结果后等待其正常退出的宽限时长 |
| `ADS_UPSTREAM_RETRY_COUNT` | `3` | Native 与 ACP（`codex` / `agy*`）运行时遭遇上游瞬态网络/服务故障或提前 SSE 断流时的默认自动安全重试次数（按轮次在当前轮输出/工具前生效，`0` 表示关闭） |
| `ADS_NATIVE_STREAM_IDLE_TIMEOUT_MS` | `600000` (10分钟) | Native 上游 HTTP 流的单次响应头/chunk 空闲读超时（毫秒），`0` 表示禁用；配合 30 秒 TCP keepalive 防止半开连接无限挂起，不限制持续流式输出的总时长 |
| `ADS_REVIEWER_IDLE_TIMEOUT_MS` | `900000` (15分钟) | Actions Reviewer（Native 与 ACP）的活跃度无响应超时（毫秒），`0` 表示禁用；ACP 工具/验证命令运行期间暂停计时 |
| `ADS_REVIEWER_MAX_DURATION_MS` | `0`（不限制） | 可选的 Actions Reviewer 总时长上限（毫秒），默认禁用以免误杀正常进展中的深度审查与全量验证；触发时取消检查并返回 `INCOMPLETE` |
| `ADS_CLI_MAX_CONCURRENCY` | `4` | 单机允许并发执行的 Agent CLI 最大数量 |
| `ADS_CLI_MAX_PENDING` | `32` | 并发占满时进入排队等待的最大请求队列长度 |
| `ADS_CLI_OUTPUT_MAX_BYTES` | `8388608` (8MB) | 单次运行捕获的 stdout/stderr 最大保留体积 |

---

## 4. 原生运行时 (Native Runtime)

Native Runtime 是默认后端，使用 **Settings → Providers** 中配置的 OpenAI 兼容服务商与加密凭据。启动时 `RuntimeRegistry` 会自动探测所有可用运行时（`native`、经 ACP 接入的 `codex`、以及宿主机默认/多账号隔离的 `agy*`），支持在客户端按 lane 实时切换并通过共享 `HistoryStore` 延续对话上下文（[ADR 0028](adr/0028-cross-runtime-session-continuation-via-history-injection.md)、[ADR 0074](adr/0074-dynamic-runtime-autoprobing-and-multi-account-switcher.md)、[ADR 0075](adr/0075-unify-codex-and-antigravity-on-acp-and-scope-providers-to-native.md)）。每轮 Native 对话都会把该 lane 的 durable transcript id 写入 `history_session_links`，因此会话列表可以列出 Native 会话；选择其他会话时从 `HistoryStore` 读取已保存 transcript 并注入新 Native session，不恢复 provider thread；选择当前 lane 自己的会话则直接续接已有 transcript，不会重置。

`ADS_AGENT_RUNTIME` 仅作为启动时的首选默认运行时提示（以及设为 `codex` 时将 Actions Reviewer 路由到 Codex ACP，见 [ADR 0066](adr/0066-runtime-unified-actions-reviewer.md)），不会隐藏或禁用其他已探测到的运行时。

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_AGENT_MAX_TOOL_ROUNDS` / `ADS_NATIVE_RUNTIME_MAX_TOOL_ROUNDS` | 已弃用 | 不再限制执行总轮数，旧值忽略；改用重复无进展检测，先提醒再暂停。单次工具超时、取消、权限和网络重试仍保留。 |
| `ADS_NATIVE_RUNTIME_TURN_TIMEOUT_MS` | `0`（不限制） | 可选的原生 turn 总时长安全上限（毫秒）；`0` 或未设置时不做 wall-clock 硬超时，仅受用户取消、流空闲读超时与各工具自身约束 |
| `ADS_NATIVE_CONTEXT_WINDOW` | `262144` | 模型未配置上下文窗口时的 fallback；不是硬下限，支持显式小窗口及 1M 以上窗口 |
| `ADS_NATIVE_CONTEXT_RESERVED_TOKENS` | `131072` | 模型未配置输出上限时的预留；未配置该变量时，小窗口默认最多预留窗口一半 |

内置 `exec_command` 默认等待 10 秒，未退出则返回 `running: true` 和 `session_id`，进程继续运行；通过 `wait_command` 等待同一进程并获取增量输出，通过 `cancel_command` 显式取消。`yield_time_ms` 只控制单次等待（最大 30 秒），不杀进程。旧 `timeout_ms` 不再向模型公布，但历史调用仍按等待时长兼容并截到 30 秒，不能恢复旧的强杀行为。命令默认没有执行时长上限；仅用户或执行策略明确要求时设置独立的 `max_runtime_ms`，不再有 10 分钟业务上限（参数仍受 Node 定时器范围约束）。

命令会话隔离在当前 turn，最多同时保留 16 个运行中或尚未取走结果的会话，这是进程／内存资源限制而非总轮数限制。模型提前结束时，运行时先收集未完成命令的真实退出结果再交还模型；运行中状态不会被记成验证成功。取消、turn deadline、重置或异常退出会清理进程组；重启只恢复历史证据，不恢复进程句柄，也不自动重跑命令。输出按完整行增量读取并脱敏，超长行／溢出明确标记截断；没有换行的片段延迟到退出时返回，静默不是超时或死循环。

`read_file` 未指定 `line_count` 时默认读取 1,000 行，显式上限仍为 2,000 行。只读 `search` 的 30 秒操作超时不变；Reviewer 改用 15 分钟活跃度超时（`ADS_REVIEWER_IDLE_TIMEOUT_MS`）与防循环保护，默认不设 30 分钟硬期限（需要时可配置 `ADS_REVIEWER_MAX_DURATION_MS`）。

### 模型 Token 预算

模型编辑器可设置 `max_input_tokens`（总上下文窗口）和 `max_output_tokens`（输出上限），
也可通过高级 JSON 编辑。有效配置按以下顺序解析：

1. 模型 canonical 字段 `max_input_tokens` / `max_output_tokens`。
2. 兼容旧字段：输入侧依次为 `contextWindow`、`context_window`、`modelContextWindow`、
   `model_context_window`、`maxContextTokens`、`max_context_tokens`；输出侧为 `maxTokens`。
3. 上述环境变量，最后才是默认值。

输入窗口允许 256–100,000,000，输出上限允许 1–100,000,000，均为整数；非法值不生效。
未配置输出时使用 `min(131072, contextWindow / 2)`（向下取整），不再按 25% 限制显式值。
为避免没有输入空间，有效输出最多为 `contextWindow - 64`；projection 预留和上游
Chat Completions 的 `max_tokens` 使用同一个有效上限。输入预算等于上下文窗口减去输出预留，
系统提示与工具定义也计入输入预算。64 token 只是最低保留，不保证足以容纳工具与任务；
不可拆分的请求仍超预算时会在调用前明确报错。

工具循环中，上一成功请求的实际 `input_tokens` 与该请求**实际投影内容**的原始估算值
用于校准下一请求（比例至少为 1）；新增工具输出、工具定义及收尾请求均按同一比例预算。
不使用累计费用、`output_tokens` 或 `total_tokens` 作为上下文占用。usage 缺失时保留本轮
最近的有效校准；尚无有效 usage 时使用字符估算。校准不跨用户 turn、重试或模型选择保留，
也不写回 transcript。它仍是近似值，不能替代模型 tokenizer 或保证内容分布突变时完全精确。

### Native lifecycle 与 capability 边界

- `durable` Web/Acopilot session 将 completed Native turn 保存到 ADS state store；`ephemeral` session（包括独立 Actions Reviewer session）始终新建，并在使用后释放。
- 只有 completed turn 才会恢复。interrupted、failed 和 cancelled turn 保留审计记录，但不会作为成功上下文重放；下一次 provider request 使用 durable transcript 的 token-budgeted projection。
- Native command 直接在宿主机执行，保留现有 safety、allowlist、timeout、output 和 cancellation 检查，并继承宿主 environment 与 `$HOME`。运维不能把 `native` 视为外部 ACP 沙箱运行时的等价模式。
- Provider capability 为 `supported`、`unsupported` 或 `unknown`。请求 unsupported 或 unknown 能力时，在 provider request 前以结构化 `NATIVE_CAPABILITY_UNSUPPORTED` error 失败，不做静默降级。

---

## 5. 技能、记忆与安全系统

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_SKILLS_AUTOLOAD` | `true` | 是否根据 Prompt 自动匹配加载相关技能 |
| `ADS_SKILLS_AUTOSAVE` | `true` | 是否自动将对话生成的技能（`<skill_save>` 块）沉淀至全局 `$CODEX_HOME/skills` 目录 |
| `ADS_MIGRATE_LEGACY_SKILLS` | `1` | 是否在技能加载时自动非破坏性迁移遗留的 `$ADS_STATE_DIR/.agent/skills` 技能到 `$CODEX_HOME/skills`（设为 `0` 可关闭） |
| `ADS_MEMORY_INJECTION_ENABLED` | `true` | 是否在系统提示中动态注入工作区长期记忆 |
| `ADS_MEMORY_MAX_TOKENS` | `1024` | 注入长期记忆的最大 Token 预算 |
| `ADS_SOUL_MAX_TOKENS` | `512` | 注入工作区 Soul 偏好的最大 Token 预算 |
| `ADS_REINJECTION_TURNS` | `6` | 系统 Instructions 周期性重新注入的轮次间隔 |
| `ADS_RULE_ENFORCEMENT_MODE` | `observe` | 兼容性日志模式；内置安全拦截始终执行，不由该变量放宽 |

---

## 6. 定时调度器 (Scheduler)

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_SCHEDULER_ENABLED` | `true` | 是否开启内置 Scheduler 调度引擎 |
| `ADS_SCHEDULER_TICK_MS` | `5000` | 调度轮询触发周期（毫秒） |
| `ADS_SCHEDULER_RUNNER_CONCURRENCY` | `1` | 定时任务的最大并发执行数 |
| `ADS_SCHEDULER_RUNNER_TIMEOUT_SECS` | `1800` (30分钟)| 单次定时任务运行的硬超时时间（秒） |
| `ADS_SCHEDULER_COMPILE_TIMEOUT_MS` | `120000` | 定时指令自然语言编译的超时时限 |

---

## 7. Optional Telegram Connector

Telegram variables belong to the standalone `ads-telegram` connector (`rust-server/crates/ads-telegram`) and are not read by ADS Core.

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `TELEGRAM_BOT_TOKEN` | 必填 | Telegram Connector 的 Bot 访问 Token |
| `TELEGRAM_ALLOWED_USER_ID` | 必填 | 唯一授权操作的 Telegram 用户数字 ID |
| `ADS_CORE_URL` | `http://127.0.0.1:8787` | ADS Core HTTP 地址 |
| `ADS_CORE_WS_URL` | Derived | ADS Core WebSocket 地址 |
| `ADS_CONNECTOR_TOKEN` | 必填 | Core connector bearer token；Connector 与 Core 必须配置为同一值 |
| `ADS_CONNECTOR_USER_ID` | 首个启用的 Web 用户 | Bearer connector 使用的凭据 owner 覆盖值；未设置或保持 `connector` 时使用首个启用的 Web 用户 |
| `TELEGRAM_MAX_REQUESTS_PER_MINUTE` | `30` | 每分钟最高请求频率限制 |
| `TELEGRAM_PROMPT_IDLE_TIMEOUT_MS` | `180000` | 连续多久没有收到同一 prompt 的任何事件时发送一次“仍在执行”提醒；不会终止 turn |
| `TELEGRAM_PROMPT_MAX_DURATION_MS` | `1800000` | 单个 prompt 的绝对等待上限，超过后 Connector 停止等待并报错；必须不小于 idle 超时 |
| `TELEGRAM_PROXY_URL` | 未设置 | 网络代理地址（如 `http://127.0.0.1:7890`） |
| `TELEGRAM_SILENT_NOTIFICATIONS` | `true` | 是否静默推送任务完成通知 |
| `TELEGRAM_NOTIFICATION_CHAT_ID` | 未设置 | 接收异步任务终态通知的 Chat ID |

## 模型服务、角色与 Web 语音配置

「模型配置」的第一个标签是服务商（Providers），之后是对话（Conversation）、转录（Transcription）、纠错（Correction）三个服务。服务商及模型目录由服务端统一管理；服务只保存启用模型和默认模型的引用，不复制连接或模型配置。语音阶段选项及加密凭据属于当前登录账户，跨项目和设备共享。

### 服务商（多上游）

「模型配置 → 服务商」管理命名的上游服务商：名称、Base URL、API 密钥与可选的 Wire API 提示（默认 `responses`）。可随时查看和编辑已有服务商；相同地址下留空密钥表示保留，更换服务地址必须重新填写匹配的新密钥。密钥仅保存在服务端 AES-256-GCM 加密存储中，读取接口只返回是否已配置，不返回密钥。

每个服务商下面列出其模型，可以同步上游目录，也可以手动添加、编辑名称和模型选项。同步只新增模型，不覆盖已有别名、选项或推理强度，也不自动启用新模型。不同服务商的同名模型以配置 ID 区分。旧的未关联模型保留在待关联分组中，需要手动指定服务商。

- **Settings → Providers 专用于 `native` 运行时**：`native` 运行时经保存的模型配置解析服务商地址、加密密钥及 API format；`codex` 与 `agy` 通过 ACP 自动发现可用模型及推理强度并复用各自持久化凭据（见 [ADR 0075](adr/0075-unify-codex-and-antigravity-on-acp-and-scope-providers-to-native.md)）。
- `native` 运行时经保存的模型配置解析服务商地址、加密密钥及 API format。`responses` 使用 `/responses`，`chat` 使用 `/chat/completions`；未设置格式的旧服务商仍走 Chat。未知格式会在请求前报错，不会静默切换协议端点。
- Native Responses 支持流式/非流式文本、图片、函数工具及结构化输出（仍需启用对应 capability）。输出上限映射为 `max_output_tokens`，effort 映射为 `reasoning.effort`。它使用 `store: false`、完整本地投影和 scoped output replay，不依赖 provider conversation；encrypted reasoning 不显示在 UI，也不作为日志内容输出。模型、端点、凭据或协议变更后不跨连接回放 opaque metadata，保留通用对话与工具证据。详见 [ADR 0037](adr/0037-native-responses-protocol.md)。
- 删除模型（包括旧的未关联模型）前会明确确认同时移除服务引用；删除默认模型时选择剩余候选，没有候选则清空默认。引用该模型的角色改用剩余的对话默认模型。引用调整与删除在同一事务中执行，失败时全部回滚。删除服务商仍需先移除其服务引用；删除服务商不会删除关联模型，模型保留为待关联。

### 服务启用与默认模型

三个服务均可从目录启用多个候选。非空候选列表必须指定且只能指定一个默认模型；没有候选时默认模型为空。

- **对话**：Acopilot、Actions 顶部选择器和角色设置只能选择已启用的对话模型。默认推理强度为 `high`，默认选项为 `medium`、`high`，不按推测的模型能力隐藏。模型选项可显式配置其他支持的强度。
- **转录、纠错**：候选可以有多个，但每次请求只使用各自的默认模型，不并行调用、轮询或自动切换候选。两阶段的默认选择在请求开始时固定；中途修改默认只影响下一次请求。
- 连接地址及密钥只在服务商处编辑。转录和纠错页面分别保存其候选、默认模型及阶段选项，不再填写另一份连接信息。

移动端采用底部四个服务标签、分组列表和整行点击。启用开关自动保存，失败时恢复原状态；默认模型在独立单选页选择。连接和阶段选项通过编辑页顶部的完成按钮提交，取消未保存编辑时需要确认丢弃。聊天切换反馈使用模型别名或上游名称，不显示内部配置 ID。

抽屉、主界面、模型管理与角色指令共用系统字体、背景、强调色、分隔线和圆角变量。移动端模型页使用 22px 标题和紧凑留白；角色切换条高 36px，可在角色栏或非编辑区左右滑动切换，保留未保存草稿，不干扰编辑器的文本选择、纵向滚动或屏幕边缘导航。

用户与 Agent 消息操作行均先显示时间，再显示按钮。Acopilot 和 Actions 的失败消息重试在各自会话内重放原消息，保留消息标识、模型及推理强度；状态栏显示等待发送、等待连接或已发送反馈，不重复新增用户消息。Action 工具（实现占位校验、评审、交付）运行期间禁止插入重试，并显示阻塞原因。

排队消息沿用相同的分组配色和圆角。消息卡片最多显示三行并可内部滚动，多条积压时由外层队列滚动，不压缩卡片；重试成功时只清除结果对应的队列卡片，不影响后续排队消息。

主界面点击模型／强度入口后，使用同样的分组列表编辑页选择模型。推理强度采用离散滑块，档位按所选模型的配置从低到高排列，拖动预览，松手提交；也支持键盘方向键调整。只有一个配置档位时不可拖动，断线或运行锁定时不可修改。

### 语音阶段选项与迁移

- **转录**：语言默认 `zh`，留空自动检测，可设置专用提示词，最大上传 25 MiB。需要在目录中配置可转录音频的模型并将其设为该服务默认。
- **纠错**：默认关闭，可编辑专用系统提示词（最多 8000 字符，不允许空白），恢复默认只修改表单，保存后生效。高级设置可调整思考强度（默认高）和纠错超时。
- 两阶段分别解析所选模型所属服务商的密钥；可以使用同一服务商，也可以使用不同服务商。浏览器不持久化密钥输入，离开服务商编辑框会清空未提交密钥。
- 保存一个阶段的选项不会覆盖另一个阶段，也不依赖上游连接成功。
- 默认转写超时 120 秒，纠错 15 秒，总处理 135 秒；范围均为 1–180 秒，无自动重试。纠错失败或超时保留原始转写。
- **测试已保存的配置** 位于语音转写页：上传所选音频，只使用已保存设置，不保存草稿；启用纠错时还会调用纠错服务，可能产生费用。

旧 UI 语音连接会迁入服务商和模型目录，复用原加密凭据引用；迁移后的语音记录只保存阶段选项，不再保留模型、地址或密钥副本。旧版纠错对话模型引用不会自动借用对话密钥，需在目录及纠错服务中明确配置。旧配置缺少系统提示词时使用默认纠错指令。原环境变量中的语言、提示词、超时可手工填写到对应表单。

Web 路径不读取原语音环境变量、Groq 环境密钥或 Codex 凭据，不自动导入秘密，不回退到技能。未配置、禁用、损坏或解密失败均不会激活环境回退。全局转写技能及独立 CLI 用法不受影响。

### 单份角色配置

Acopilot 与 Reviewer 各自只保存一条当前角色配置。角色页的模型和推理强度位于指令下方，采用与模型管理一致的分组列表和单选编辑页；选择即保存对应字段，系统指令通过保存按钮单独提交。模型保存失败或未配置可用模型均不会丢弃、阻止保存指令草稿，重新选择旧模型名对应的模型会写入其配置 ID。角色页面不维护历史版本或另一份指令副本。迁移以旧角色编辑器实际显示的当前指令为准，合并到角色表后移除旧版本表和指针表。数据库迁移只会在使用新版本启动时执行，修改源码本身不会迁移运行数据库。

## Reviewer 只读检查

`ADS_REVIEWER_TOOL_TURNS` 的正整数配置已弃用并忽略；`0` 仍可显式禁用探索。Reviewer 不限制总工具轮数或累计输出量；固定 commit 的重复无进展会先提醒再暂停。文件单次读取仍最多 100 行、输出最多 8,000 字符；超过初始 1,500 行或 40,000 字符预览的 diff 必须用 `read_diff` 分页读完。上下文按完整工具批次整理，证据不足、协议错误、网络错误均阻塞审核，不生成代码 REJECT，也不消耗返工次数。

Reviewer 执行或输出协议错误会显示具体原因并返回操作失败，不消耗返工次数，也不生成虚假的代码缺陷。输出截断、内容过滤、无效 JSON 和工具关闭后仍请求工具等错误与合法 `REJECT` 区分；只有后者要求 Acopilot 修复后重新评审。

Reviewer 的模型、推理强度和 system prompt 来自角色配置；连接使用任务所有者的 HTTP 模型配置和凭据。仅配置 Codex CLI 登录而无可用 HTTP 连接不能保证 Reviewer 可用。检查对象是精确被审查提交，不是未提交工作区；不支持写入、shell、符号链接或子模块检查。详见 ADR 0033。

Acopilot 会话中的 `review_action` 将当前 Issue-backed PR 派入 Actions Reviewer 队列并立即返回 job id，不等待裁决。Reviewer 通过当前活跃运行时（`Codex ACP` 或 `Native`，见 ADR 0066 / ADR 0075）在只读审查边界内自主选择并执行验证命令（见 ADR 0060）；PR、Issue 条件、相关 ADR、base/head 与验证报告会绑定到同一任务。任务结束后裁决写成 Issue comment（`<!-- ads:review-verdict -->`），并由服务端创建持久的 Reviewer-to-Acopilot `agent_message`；它不会进入用户 `prompt_queue`。Acopilot 泳道显示明确的 agent handoff 卡片，并以独立 lease 和 lane 执行串行化消费该消息。Reviewer 角色必须启用并配置可用模型，否则任务以操作失败结束。只有对精确目标产生的 PASS 才是该提交的评审结果；head、base 或 Issue 条件变化后须重新派审。PASS 不会自动合并，合并仍需用户明确授权。
