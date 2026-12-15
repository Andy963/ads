# ADS Web Console

ADS Web Console 是一个轻量级、响应式的 AI 辅助编程浏览器端界面。

---

## 核心功能与工作流

### 1. 单车道工作区与通用 Subagent (`Acopilot` + `PRs`)
Web Console 采用简洁的两栏工作区结构（见 [ADR 0080](adr/0080-single-lane-workspace-with-inline-reviewer-subagent.md)、[ADR 0081](adr/0081-first-class-clickable-subagent-child-threads.md)、[ADR 0082](adr/0082-full-acp-subagent-conversations-and-async-transcript-sync.md)）：
- **Acopilot（主对话工作区）**：
  - 统一负责方案讨论、调研、编码实现、验证测试、代码审查委派与 PR 管理。
  - 支持在当前 turn 内按需拉起隔离上下文的通用 Subagent（覆盖 Native `invoke_subagent`、Codex ACP 原生子代理与 Antigravity ACP 异步子代理），在父对话流中渲染可点击的 `SubagentCard` 预览入口（展示状态点、去重标题、运行时/模型/推理强度、真实耗时与活动步骤或 2 至 3 行结论摘要，不再拿提示词充数）。
  - 点击卡片后进入独立只读子会话视图（复用 `MainChat` / `MainChatMessageList`），完整查看子代理的多轮对话、默认折叠且可按需展开的思考链、工具输出、Patch diff 与正式报告，并通过顶部面包屑随时返回父对话。
  - 支持输出 `ads-schedule` 声明式定时任务指令，由内置 Scheduler 独立调度执行。
  - 实时展示结构化执行活动、最新执行命令和文件变更；文件变更由 Patch 卡片展示。
- **PRs（Pull Request 视图）**：
  - 展示与管理当前项目关联的 GitHub Pull Requests 及 diff 详情。

### 2. 运行时、Provider 模型与多账号配置
- **多运行时即时切换**：
  - 支持在输入框实时切换 **Native Runtime**、**Codex ACP** 与 **Antigravity ACP**（含 Host default 与隔离账号），并按当前可用运行时动态过滤兼容模型与推理强度。
- **Settings → Models 分组**：
  - **Providers**：管理 OpenAI 兼容上游服务商（地址、API format `responses`/`chat`、AES-256-GCM 加密密钥）及同步/编辑模型目录（专供 Native Runtime 使用，见 [ADR 0075](adr/0075-unify-codex-and-antigravity-on-acp-and-scope-providers-to-native.md)）。
  - **Runtimes**：查看自动探测状态、管理 Antigravity 账号登录/隔离配置及按需查询 Host default `/usage` 配额。
  - **Chat / Speech / Correction**：分别配置对话、语音转写与文本纠错服务的启用候选与默认模型。
  - 所有模型配置持久化于全局 SQLite 状态库 (`state.db`)。

### 2.1 流式回复增量与阶段边界协议 (Streaming & Phase Boundaries)

- **消息增量隔离**：WebSocket 流式回复按消息 `itemId` 隔离累计文本；多个 assistant message、工具调用与 subagent 事件交错时，不会把其他 item 的完整快照重复追加到当前回复。前端还会忽略已接收的重复累计前缀，作为传输异常时的最后一道保护。
- **阶段边界事件 (`phase_complete`)**：当单个 assistant 文本块完成时，服务端派发显式的 `phase_complete` 事件，通知客户端与重放流封板当前回复气泡并置 `streaming: false`。后续回复增量独立创建新气泡，不会将逻辑上独立的文本拼接进同一气泡。
- **阶段化快照持久化与跨轮次无碰撞 ID (`delta_snapshot`)**：增量同步日志中，流式快照按执行阶段分段持久化（`eventId` 格式为 `stream:<laneKey>:<streamId>:<phase>`，其中 `streamId` 对每个活动 stream 唯一）。轮次终端结算仅清理当前未封板的活跃快照，不删除已封板阶段；断线重放严格保持 `delta_snapshot (phase 1) -> phase_complete -> delta_snapshot (phase 2) -> ...`。
- **用户消息同步事件与原子性回滚 (`user`)**：Preflight 阶段保存用户提示词后，同步向 `SyncEventStore` 追加 `type: "user"` 增量事件，保持增量流与完整历史拓扑一致；写入失败时按精确 `kind` 回滚提示词条目。
- **断线重连与双向历史对齐 (History Gap Reconciliation)**：前端对齐算法采用 LCS（最长公共子序列）执行双向对齐，断线重放或重新拉取历史时自动回填遗漏的用户消息与助手回复，并保留原始时间戳与元数据。

### 3. 安全边界与退役规则系统
- 系统提示不再注入数据库驱动的 `<global_rules>` 内容，也不提供在线规则编辑入口。
- ADS 自身进程保护和数据库文件保护由服务端命令执行边界的确定性安全中间件负责。
- 历史 `global_rules` 表保留为惰性遗留结构，不参与正常请求路径；流程知识由 skills、仓库文档和 workspace memory 提供。

### 4. 原生会话恢复与历史管理 (Session Resume)
- 点击工具栏 **「历史会话」** 打开恢复选择器，自动扫描并展示当前工作区下的可恢复会话（标题、更新时间、轮数统计）。
- 新建或切换会话时，在线 WebSocket 通过原连接内协议切换 session；离线时自动回退到完整重连。
- 重连或后端重启后，只要持久化历史存在就会发送历史快照；服务端 SQLite `prompt_queue` 持久化排队提示词并在页面重开后恢复队列状态。
- 清空或新建会话不会删除 Composer 中尚未提交的草稿文本。

### 5. 多模态与文件联动
- **多模态图片附件**：支持拖拽、粘贴与上传图片，MainChat 提供紧凑缩略图预览与大图查看器。
- **语音输入 (Voice Input)**：内置语音转写与可选文本纠错，完成账户级语音配置后，点击麦克风录音，停止后转为 Prompt 输入文本。
- **文件与行号跳转预览 (File Preview Modal)**：
  - 对话中输出的代码路径或链接（如 `src/app.ts#L42`）自动渲染为高亮交互链接，点击弹出文件预览模态框。

---

## 移动端适配 (Mobile Experience)

Web Console 经过专门的移动端交互优化：
1. **抽屉式导航 (Drawer Navigation)**：左上角汉堡菜单可滑出抽屉，按 **项目 (Projects)**、**模型 (Models)**、**通知 (Notifications)** 进行模块切换。
2. **两栏等宽切换**：移动端顶栏按 `Acopilot | PRs` 等宽排布并支持左右滑动切换；按项目记忆上次打开的视图。
3. **独立上下文菜单 (Context Actions)**：右上角根据当前激活模块提供专属操作（如恢复会话、新建会话等）。
4. **软键盘自适应**：自动侦测移动端虚拟键盘开启与高度，精确调整底部 Composer 避让，消除空白与遮挡。

---

## Composer 浏览器与真机验收

修改输入框后，除 Web 单元测试外，还应执行可重复的真实浏览器交互场景：

```sh
npm --prefix client run build
npm --prefix client run test:composer-browser
```

场景使用本机 Chrome、独立临时用户目录和本地 API/WebSocket fixtures，不连接生产服务。可通过 `CHROME_BIN` 指定浏览器，通过 `ADS_COMPOSER_BUILD_DIR` 指定待验证的客户端构建。检查覆盖移动端触摸、桌面鼠标、320/390px 宽度、300/360/430px 缩小视口、菜单实际命中、多行全宽、清空回缩，以及可见边框与安全区的距离；终端给出元数据和截图的临时目录。模拟视口不等于真实软键盘，更不能替代安装到主屏幕的 iOS PWA。

真机排查必须在受影响页面清缓存或刷新前进行，并单独记录设备型号和 iOS 版本。在 Safari 远程 Web Inspector 中运行 `client/scripts/inspect-composer.js` 的内容，再使用真实手指操作。该脚本仅临时采集事件、资源路径、视口/安全区、布局、命中测试和文本长度/行数；不读取 Cookie、令牌、会话标识，不导出草稿或对话正文，不发送网络请求，也不随应用加载。取回记录并移除监听：

```js
const composerReport = window.ADSComposerInspection.stop();
JSON.stringify(composerReport, null, 2);
```

按「命中测试 → 事件到达 → expanded 状态 → DOM 更新 → 菜单可见且可操作」定位第一个失败环节。验收应同时覆盖空/短/自动换行/显式换行/高度封顶草稿，键盘开关、后台恢复、方向变化，实际测试附件选择器、引用、恢复输入、CJK/IME 编辑与清空回缩。分别记录可见边框到屏幕边缘的原始距离和必要安全区，普通应用间距不超过 8 CSS px。截图与桌面检查通过不构成真机验收通过。

## Web 相关环境变量

> 完整环境变量清单请参阅 [完整环境变量参考手册](configuration.md)。

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `ADS_WEB_HOST` | `127.0.0.1` | Web 服务监听地址 |
| `ADS_WEB_PORT` | `8787` | Web 服务监听端口 |
| `ADS_WEB_CLIENT_DIR` | 自动探测 | 前端静态资源目录（如 `client/dist`） |
| `ADS_WEB_ALLOWED_ORIGINS` | 未设置 | 跨域与 WebSocket 允许来源，未设置时仅放行同源与 localhost |
| `ADS_TRUSTED_PROXIES` | 未设置 | 可信反向代理 IP/CIDR 列表（逗号分隔） |
| `ADS_WEB_SESSION_TTL_SECONDS` | `604800` (7天) | 登录 Session Cookie 有效期（秒） |
| `ADS_WEB_SESSION_PEPPER` | 必填（Web 服务启动） | Web Session Token 哈希 Pepper（未配置独立主密钥时兼容回退用于凭据 v1 加密） |
| `ADS_CREDENTIAL_MASTER_KEY` | 未设置 | 推荐配置；专用于上游服务商 API 密钥加密的独立主密钥（与 Session Pepper 解耦，支持 `rotate-credential-key` 轮换） |
| `ADS_WEB_COOKIE_SECURE` | `auto` | Cookie Secure 策略 (`auto` / `true` / `false`) |
| `ADS_WEB_PUSH_PUBLIC_KEY` | 未设置 | Web Push VAPID 公钥 |
| `ADS_WEB_PUSH_PRIVATE_KEY` | 未设置 | Web Push VAPID 私钥，仅服务端使用 |
| `ADS_WEB_PUSH_SUBJECT` | 未设置 | VAPID 联系 URI，例如 `mailto:admin@example.com` |
| `ADS_WEB_LOGIN_MAX_ATTEMPTS` | `5` | 登录重试超限锁定阈值 |
| `ADS_WEB_LOGIN_LOCKOUT_MS` | `300000` (5分钟) | 登录锁定基础时长（毫秒） |
| `ADS_WEB_LOGIN_MAX_CONCURRENCY` | `4` | 登录密码 `scrypt` 校验并发上限 |
| `ADS_SCHEDULER_MODEL` | 未设置 | Scheduler 执行定时 Prompt 时使用的模型覆盖 |

### Web Push 通知

Web Push 只在助手回复成功并写入历史后发送一个不含对话正文的提醒。前台已打开的 ADS 页面会跳过系统通知；在 iPhone（iOS 16.4 或更高版本）上，需使用 HTTPS、将 ADS 添加到主屏幕并从主屏幕打开，然后在设置中点击“启用通知”。这不保持网页后台 WebSocket 常连，回到 ADS 时仍会恢复连接并同步对话。

生成一对长期复用的 VAPID 密钥：

```sh
node --input-type=commonjs -e "console.log(require('web-push').generateVAPIDKeys())"
```

将生成的公钥、私钥和联系 URI 配置在运行 ADS 的服务端环境中；不要提交私钥，也不要放进客户端配置。未配置完整或密钥无效时，通知设置会显示服务端未启用，其他 Web 功能不受影响。更换 VAPID 密钥后，需要在 ADS 设置中先关闭此设备通知，再重新启用以创建新订阅。

### 语音输入设置与验证

在「模型配置」中分别进入 **Speech（语音转写）** 和 **Correction（文本纠错）**。两个页面各自从目录中选择启用模型与默认模型，纠错不从对话模型列表单独复制密钥。Web 路径不启动技能脚本、不写常规临时音频文件。API 保留 `POST /api/audio/transcriptions` 的 `ok`/`text`，并返回 `correction.status`、安全警告以及 `timings`。ASR 失败与纠错失败分别处理；可在处理期间取消，切换会话或关闭组件会取消上游工作并丢弃旧结果。

`transcriptionMs` 包括 multipart 构造、上传、上游处理、响应读取与解析；`correctionMs` 包括可选纠错阶段或配置失败处理；`totalMs` 从服务收到已读取的音频缓冲区开始，包括校验、配置快照、两个阶段和协调开销，不包括浏览器录音和浏览器到 ADS 的上传。失败和超时同样记录阶段耗时。日志仅包含状态、提供商、字节数和耗时，不记录音频、文本、密钥、推理或原始上游错误。

验证时应在 iOS Safari 和主屏幕安装模式分别检查：长 URL、密钥粘贴/替换、键盘打开/关闭、滚动及保存按钮、刷新和真实录音。自动化 DOM 测试不能替代这些设备验证。性能比较应使用同一批获授权的非敏感录音，分别统计旧技能路径与内置路径在相同模型/纠错设置下的样本数、端到端和各阶段延迟分布，另测 turbo 和关闭纠错；没有真实样本数据时不得声称性能提升。
