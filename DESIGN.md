# Lark Codex Agent 技术设计

> 状态：Draft v0.1  
> 目标平台：macOS（Apple Silicon 优先）  
> 实现语言：Rust  
> 核心集成：Lark CLI + Codex App Server

## 1. 背景与目标

希望在 MacBook 上运行一个常驻工具，通过 Lark 私聊接收开发指令，在预先授权的 `azFullWork` 项目中启动 Codex 完成需求。任务可能持续数小时；当 Codex 需要命令、网络、目录访问或业务判断授权时，工具应通知 Lark 用户，等待回应后在同一个 Codex 会话中继续。

本工具不是远程桌面，也不通过 AppleScript 模拟打开 Terminal 和键盘输入。它通过结构化协议连接 Codex App Server，以便可靠地处理进度事件、审批、追问、暂停、恢复和崩溃恢复。

### 1.1 目标

- 通过 Lark Bot 私聊创建、查询、补充、取消 Codex 任务。
- 仅允许在配置白名单内的项目目录执行任务。
- 支持小时级长任务，并阻止 Mac 在活跃任务期间自动空闲睡眠。
- 将 Codex 的命令、文件、网络权限申请转发到 Lark。
- 用户回应后，在原 thread/turn 中继续，而不是丢失上下文后重新执行。
- 保存任务、Codex thread、审批和消息幂等信息，进程重启后可恢复。
- 默认复用本机 Codex CLI 的 ChatGPT 登录和套餐，不要求 OpenAI API Key。
- 默认不自动提交、推送、部署或扩大沙箱权限。

### 1.2 非目标

- 不开放任意 shell 指令入口。
- 不支持公共群聊中任何成员直接控制电脑。
- 不模拟 Terminal、鼠标或键盘。
- MVP 不提供网页管理后台。
- MVP 不保证 Mac 合盖、断电或系统升级期间继续运行。
- MVP 不允许多个任务同时写入同一个仓库。

## 2. 已确认的本机能力

### 2.1 Lark

`lark-cli` 支持：

- `lark-cli event consume im.message.receive_v1 --as bot`：持续输出消息事件 NDJSON。
- 事件提供 `message_id`、`sender_id`、`chat_id`、`chat_type`、`message_type` 和已渲染的 `content`。
- `message_id` 是消息消费幂等键，不能使用 `event_id` 替代。
- `lark-cli im +messages-reply --as bot`：回复原消息，支持幂等键。

所需 Lark 能力至少包括：

- 事件订阅：`im.message.receive_v1`
- 接收私聊：`im:message.p2p_msg:readonly`
- Bot 回复：`im:message:send_as_bot`

### 2.2 Codex

本机 `codex login status` 为 `Logged in using ChatGPT`。Codex App Server 与交互式 CLI 共用本机 Codex 配置、认证缓存和 ChatGPT 套餐额度。

App Server 使用 JSON-RPC，支持：

- `thread/start`、`thread/resume`
- `turn/start`、`turn/steer`、`turn/interrupt`
- 流式计划、命令、文件变更、消息和完成事件
- 命令执行、文件变更、网络/文件权限审批
- `item/tool/requestUserInput` 用户追问

## 3. 总体架构

```mermaid
flowchart LR
    U[Lark 用户] <-->|私聊/回复| B[Lark Bot]
    B <-->|NDJSON / CLI reply| A[lark-codex-agent]
    A <-->|JSON-RPC stdio| C[Codex App Server]
    C <-->|读写与命令| R[白名单项目仓库]
    A --> S[(SQLite 状态库)]
    A --> L[JSONL/文本日志]
    A --> P[caffeinate 睡眠抑制]
    D[LaunchAgent] --> A
```

### 3.1 组件职责

| 组件 | 职责 |
|---|---|
| `LarkEventConsumer` | 管理 `lark-cli event consume` 子进程，读取并校验消息事件 |
| `LarkMessenger` | 回复任务状态、审批请求、最终结果；生成幂等键 |
| `CommandRouter` | 解析 `/codex`、`/approve`、`/answer` 等命令 |
| `AuthorizationGuard` | 校验发送者、私聊类型、项目别名、路径和任务归属 |
| `TaskManager` | 任务排队、同仓库互斥、状态流转、超时和恢复 |
| `CodexRpcClient` | 管理 App Server、JSON-RPC 请求/响应和通知分发 |
| `ApprovalBridge` | 将 App Server server request 映射为 Lark 审批，回写决定 |
| `StateStore` | 原子保存任务、thread/turn、审批、消息去重和回传记录 |
| `SleepGuard` | 有活跃任务时持有 `caffeinate`，空闲时释放 |

### 3.2 总体组件 UML

```plantuml
@startuml
title Lark Codex Agent 总体组件架构

skinparam componentStyle rectangle
skinparam shadowing false
skinparam packageStyle rectangle

actor "授权用户" as User
cloud "Lark Open Platform" as Lark
cloud "OpenAI / ChatGPT" as OpenAI

node "MacBook（真实用户会话）" as Mac {
  component "LaunchAgent" as LaunchAgent
  component "lark-cli" as LarkCli
  component "Codex App Server" as CodexServer
  component "caffeinate" as Caffeinate
  database "SQLite\nagent.db" as DB
  folder "白名单项目\n/Users/your-name/Projects/*" as Projects

  rectangle "lark-codex-agent" as Agent {
    component "LarkEventConsumer" as Consumer
    component "LarkMessenger" as Messenger
    component "CommandRouter" as Router
    component "AuthorizationGuard" as Guard
    component "TaskManager" as Tasks
    component "ApprovalBridge" as Approval
    component "CodexRpcClient" as Rpc
    component "StateStore" as Store
    component "SleepGuard" as Sleep

    Consumer --> Router : 消息事件
    Router --> Guard : 用户/项目鉴权
    Guard --> Tasks : 合法指令
    Tasks --> Rpc : thread/turn 操作
    Rpc --> Approval : server request
    Approval --> Messenger : 审批/追问通知
    Tasks --> Messenger : 状态/结果通知
    Tasks --> Store : 状态持久化
    Approval --> Store : 待审批持久化
    Tasks --> Sleep : 活跃任务计数
  }

  LaunchAgent --> Agent : 启动与保活
  Consumer --> LarkCli : event consume\nNDJSON/stdout
  Messenger --> LarkCli : messages-reply
  Rpc <--> CodexServer : JSON-RPC/stdio
  Store --> DB
  Sleep --> Caffeinate
  CodexServer --> Projects : 沙箱内读写/命令
}

User <--> Lark : 私聊指令、审批和结果
Lark <--> LarkCli : Bot 长连接与消息 API
CodexServer <--> OpenAI : ChatGPT 登录与模型请求

note right of Approval
审批响应绑定：
task + thread + turn
+ JSON-RPC request id
end note

note bottom of Projects
只能通过配置中的项目别名选择；
用户消息不能直接指定任意路径。
end note

@enduml
```

[查看渲染后的 SVG 总体架构图](./uml/architecture.svg)；另提供 [PNG 版本](./uml/architecture.png)。

总体架构图侧重组件、进程和外部系统之间的关系。需要查看源码对象的属性、关键方法、状态枚举及依赖关系时，可参阅[核心类与数据模型图](./uml/detailed-architecture.svg)；另提供 [PlantUML 源文件](./uml/detailed-architecture.puml)和 [PNG 版本](./uml/detailed-architecture.png)。

图中的安全边界是 MacBook 节点：Lark 仅负责传递用户意图和审批结果，不能直接执行本机命令；真正的命令执行始终由 Codex App Server 在指定沙箱和项目白名单内完成。

## 4. 技术选型

### 4.1 Rust 常驻进程

仓库已有多个 Rust 工具，继续采用 Rust 可复用构建、发布和运行习惯。异步运行时使用 Tokio，处理两个长连接子进程和多路事件。

建议依赖：

- `tokio`：子进程、异步 I/O、channel、signal
- `serde` / `serde_json`：Lark NDJSON 与 JSON-RPC
- `toml`：配置
- `clap`：CLI
- `rusqlite`：本地事务状态
- `tracing` / `tracing-subscriber`：结构化日志
- `anyhow` / `thiserror`：错误边界

### 4.2 Lark CLI 作为接入层

MVP 复用 `lark-cli`，不直接引入 Lark SDK：

- 已处理 Bot 认证、事件总线和消息内容转换。
- 事件消费提供 ready marker、退出原因和结构化错误。
- 减少自建 Webhook、公网入口、签名校验和 token 刷新逻辑。

约束：LaunchAgent 必须运行在真实 macOS 用户会话，保证可访问 Keychain。监听器 stdin 必须保持打开，不能重定向为 `/dev/null`，否则无界 `event consume` 会立即退出。

### 4.3 Codex App Server 作为执行层

不以 `codex exec` 作为主要执行引擎。`codex exec` 无法展示新的交互审批时会使对应动作失败；App Server 可以发起 JSON-RPC server request 并等待客户端回复。

使用本地 `stdio://` 传输，不开放 TCP/WebSocket 端口，避免新增远程攻击面。

### 4.4 SQLite 状态存储

长任务需要跨进程重启恢复，单纯内存状态不够。SQLite 提供原子更新、唯一约束和查询能力，同时仍是单机单文件部署。

## 5. 配置设计

默认配置位置：`~/Library/Application Support/lark-codex-agent/config.toml`。配置文件权限要求为 `0600`。

示例：

```toml
[lark]
allowed_user_ids = ["ou_xxx"]
private_chat_only = true
interactive_cards = false
approval_timeout_hours = 24

[codex]
command = "/opt/homebrew/bin/codex"
approval_policy = "on-request"
sandbox = "workspace-write"
approvals_reviewer = "user"
model = "" # 空值表示沿用本机 Codex 默认值

[codex.environment]
GITLAB_URL = "https://gitlab.example.com" # 仅放非敏感值

[codex.keychain_environment]
GITLAB_TOKEN = { service = "lark-codex-agent", account = "GITLAB_TOKEN" }

[runtime]
max_concurrent_tasks = 2
prevent_sleep_while_running = true

[projects.thanos]
path = "/Users/your-name/Projects/example-api"
max_concurrent_tasks = 1

[projects.admin]
path = "/Users/your-name/Projects/example-web"
max_concurrent_tasks = 1
```

启动时必须执行：

1. 路径必须为绝对路径且存在。
2. `canonicalize` 后仍位于允许的根目录中。
3. 项目别名唯一。
4. Codex 和 Lark CLI 可执行文件存在。
5. `codex login status` 为已登录。
6. Lark 事件消费 dry-run/启动前置条件通过。

配置变更在 MVP 中通过重启加载，不实现热更新。

## 6. Lark 指令协议

MVP 使用文本命令，避免第一版同时引入卡片回调事件。后续可以将审批通知升级为交互卡片，但服务端状态机保持不变。

```text
/codex <project> <需求描述>
/status <task_id>
/continue <task_id> <补充指令>
/approve <task_id> once
/approve <task_id> session
/deny <task_id> [原因]
/answer <task_id> <回答>
/cancel <task_id>
/help
```

规则：

- 只接受 `chat_type=p2p`、`sender_type=user`、`message_type=text`。
- `sender_id` 必须在白名单中。
- `/approve session` 默认配置为禁用；启用时仅对当前 Codex session 生效。
- 一个任务同一时间最多存在一个面向用户的待处理请求。若底层并发出现多个请求，按到达顺序排队展示。
- `/continue` 仅允许任务所有者调用。
- 非命令消息不会自动作为 Codex 输入，防止普通聊天误触发。

任务 ID 格式建议为短、可人工输入的 `LC-YYYYMMDD-NNNN`；数据库内部另用 UUID。

## 7. 核心流程

### 7.1 创建任务

```mermaid
sequenceDiagram
    participant U as Lark 用户
    participant A as Agent
    participant C as Codex App Server
    U->>A: /codex thanos 完成需求...
    A->>A: 鉴权、去重、项目互斥检查
    A->>C: thread/start(cwd, on-request, workspace-write)
    C-->>A: threadId
    A->>C: turn/start(threadId, prompt)
    C-->>A: turnId + 流式事件
    A-->>U: 任务已创建 + task_id
```

`thread/start` 建议参数：

```json
{
  "cwd": "/Users/your-name/Projects/example-api",
  "approvalPolicy": "on-request",
  "approvalsReviewer": "user",
  "sandbox": "workspace-write",
  "serviceName": "lark-codex-agent"
}
```

初始化 App Server 时启用 `experimentalApi`，以接收当前版本的 `item/tool/requestUserInput`，但不依赖其他实验字段完成基本任务。

### 7.2 命令审批

App Server 发出 `item/commandExecution/requestApproval` 后：

1. 使用 JSON-RPC request `id` 作为底层唯一审批标识。
2. 根据 `threadId` 找到任务，并校验该任务仍在运行。
3. 保存 `command`、`cwd`、`reason`、`additionalPermissions`、`availableDecisions`。
4. 将任务设为 `waiting_approval`，回复原 Lark 会话。
5. 用户 `/approve <task> once` 后，验证用户与请求仍有效。
6. 向 App Server 对同一个 JSON-RPC `id` 返回：

```json
{"decision":"accept"}
```

7. 收到 `serverRequest/resolved` 后更新审批状态，任务回到 `running`。

支持的映射：

| Lark 决策 | App Server decision |
|---|---|
| `once` | `accept` |
| `session` | `acceptForSession` |
| `deny` | `decline` |
| `cancel` | `cancel` |

不会在 MVP 中开放 `acceptWithExecpolicyAmendment`，避免通过聊天永久修改本机命令策略。

### 7.3 文件和权限审批

- `item/fileChange/requestApproval`：展示原因和授权根目录；决定为 `accept`、`acceptForSession`、`decline` 或 `cancel`。
- `item/permissions/requestApproval`：展示申请的网络主机和文件系统范围，只回授原请求的子集，不能扩大权限。
- 配置的项目目录内普通 `workspace-write` 修改不应频繁询问；越界写入必须明确授权。

### 7.4 Codex 追问

收到 `item/tool/requestUserInput` 时：

1. 保存问题 ID、标题、选项和自由输入要求。
2. 任务进入 `waiting_input`。
3. Lark 显示问题；MVP 使用 `/answer <task_id> <文本>`。
4. 将答案写回对应问题 ID，App Server 继续当前 turn。

如果 Codex 已正常结束 turn 后才需要补充信息，`/continue` 会在同一个 thread 中创建新 turn，不新建上下文。

### 7.5 主动追加与取消

- 任务 `running` 时 `/continue`：使用 `turn/steer` 追加输入。
- 任务已完成或当前 turn 已结束时 `/continue`：使用同一个 `threadId` 发起新的 `turn/start`。
- `/cancel`：先回复所有未决 server request 为 `cancel`，再调用 `turn/interrupt`。

### 7.6 完成回传

收到 `turn/completed` 后：

- 保存完成状态和最终 agent message。
- 汇总变更文件、测试结果、失败原因和待人工事项。
- 回复 Lark；过长内容截断，并写入本地完整日志。
- 释放项目互斥锁。
- 当前无其他活跃任务时释放睡眠抑制。

## 8. 状态机

```mermaid
stateDiagram-v2
    [*] --> queued
    queued --> starting
    starting --> running
    running --> waiting_approval
    running --> waiting_input
    waiting_approval --> running: approve/deny
    waiting_input --> running: answer
    running --> completed
    running --> failed
    running --> interrupted
    waiting_approval --> interrupted: cancel/timeout policy
    waiting_input --> interrupted: cancel/timeout policy
    failed --> starting: resume
    interrupted --> starting: resume
```

审批超时默认不自动允许。24 小时后标记为 `expired`，向 App Server 返回 `decline`；Codex 可以选择替代方案或结束任务。

## 9. 数据模型

### 9.1 `tasks`

| 字段 | 说明 |
|---|---|
| `id` | 内部 UUID |
| `display_id` | Lark 可输入的短 ID |
| `owner_open_id` | 任务所有者 |
| `source_message_id` | 创建任务的消息 |
| `chat_id` | 原会话 |
| `project_alias` / `cwd` | 固化后的项目信息 |
| `thread_id` / `turn_id` | Codex 会话标识 |
| `status` | 当前状态 |
| `prompt` | 原始需求 |
| `final_message` | 最终摘要 |
| `created_at` / `updated_at` | 时间戳 |

### 9.2 `pending_requests`

保存 JSON-RPC request ID、类型、task/thread/turn/item ID、请求详情、可选决定、发送到 Lark 的消息 ID、过期时间和处理结果。

### 9.3 `consumed_messages`

以 Lark `message_id` 建唯一索引，保存处理结果。先登记后执行业务，重复事件直接忽略。

### 9.4 `outbound_messages`

保存回复类型和幂等键。Lark 幂等键最长 50 字符，由 `task_id + event_type + sequence` 计算，避免重试产生重复通知。

## 10. 并发与隔离

- 一个常驻 App Server 可承载多个 thread。
- 全局并发由 `max_concurrent_tasks` 限制。
- 对 canonical project path 加互斥锁，同一项目同时仅一个写任务。
- 不同项目可以并行，但每个任务有独立 thread、日志和审批队列。
- 若未来需要同项目并行，必须使用独立 Git worktree，不能直接放开互斥锁。

## 11. 故障恢复

### 11.1 Lark 消费进程退出

- 解析结构化退出原因和退出码。
- 指数退避重启，最大退避 60 秒并加入 jitter。
- 等待 stderr 的 `[event] ready ...` 后才标记健康。
- stdin pipe 在整个进程生命周期保持打开；正常停止时关闭 stdin 或发送 SIGTERM，不使用 SIGKILL。

### 11.2 App Server 退出

- 所有未决 RPC 请求标记为连接中断，不自动视为已拒绝或已允许。
- 重启 App Server 后 `thread/resume` 已保存的 thread。
- 旧连接上的待审批不能原样回写；任务标记为 `recovery_required`，通知用户后以新 turn 说明中断点并继续。
- 不自动重放可能已经执行过的命令，避免重复副作用。

### 11.3 Agent 自身重启

- 扫描 `running`、`starting`、`waiting_*` 任务。
- 查询/恢复 thread，核对最近 turn 状态。
- 已完成但未通知的任务补发结果。
- 无法确定命令是否执行时进入人工确认状态，不猜测。

### 11.4 Mac 睡眠和网络中断

- 活跃任务期间运行 `caffeinate -i`，任务全部结束后释放电源断言。
- 网络中断时保留任务状态并重连，不重建任务。
- Mac 合盖通常仍会睡眠；需要长期可靠运行时应接电并保持开盖，或迁移到常在线 Mac/服务器。

## 12. 安全设计

### 12.1 信任边界

Lark 消息属于远程输入，即使来自白名单用户也不能直接拼接进 shell。所有用户文本只作为 Codex turn input；工具自身调用 `lark-cli` 和 `codex` 时必须使用参数数组，不经过 `sh -c`。

### 12.2 强制控制

- 默认只接受一个或少量明确的 `open_id`。
- 默认仅私聊，不接受 Bot、自发消息或群聊。
- 项目只能用别名选择，消息不能直接提供路径。
- 启动和每次恢复时 canonicalize 路径并核对白名单。
- Codex 默认 `workspace-write + on-request + user reviewer`。
- 禁止 `danger-full-access`、`--dangerously-bypass-approvals-and-sandbox`。
- 不通过 Lark 永久修改 execpolicy。
- 不自动执行 `git add`、`git commit`、`git push`、部署、删除数据等后果明显的操作；需在需求或单次审批中明确说明。
- Lark 通知展示命令、cwd、原因和申请权限，不只显示“是否允许”。
- MCP Token 保存在 macOS Keychain，启动时读取后只注入 Codex App Server 子进程；不写入配置或 LaunchAgent plist。
- 日志对 token、Authorization、Cookie、环境变量值等敏感字段脱敏。

### 12.3 审批防重放

- 审批必须绑定 owner、task、thread、turn、JSON-RPC request ID。
- 只处理当前 `pending` 且未过期的请求。
- 同一 Lark `message_id` 只能处理一次。
- 任务状态或 request ID 不匹配时拒绝，并提示请求已经失效。

## 13. 可观测性

本地日志目录：`~/Library/Logs/lark-codex-agent/`。

- `agent.YYYY-MM-DD.log`：生命周期、恢复、任务状态，按天滚动并保留 7 份，不记录完整 secret。
- `launcher.error.log`：进程进入 tracing 初始化前的启动错误。
- `tasks/<task_id>.jsonl`：Codex 结构化事件。
- `lark-cli.stderr.log`：Lark 消费诊断和丢事件警告。
- `app-server.stderr.log`：App Server 诊断。

健康信息至少包括：

- Lark consumer 是否 ready；
- App Server 是否 ready；
- 当前运行/等待/排队任务数；
- 最近成功接收消息和回复时间；
- 最近错误及连续重启次数。

MVP 通过 `lark-codex-agent status` 输出；后续可增加本地 loopback health endpoint。

## 14. LaunchAgent 设计

安装到：`~/Library/LaunchAgents/com.local.lark-codex-agent.plist`。

建议：

- `RunAtLoad=true`
- `KeepAlive` 仅对异常退出启用，避免配置错误导致快速重启风暴
- 明确设置 `PATH`，不能依赖交互 shell profile
- `WorkingDirectory` 指向应用数据目录
- stdout/stderr 写入用户日志目录
- 通过 `launchctl bootstrap gui/<uid>` 加载，通过 `kickstart` 立即启动

必须在真实 `gui/<uid>` 用户会话操作 LaunchAgent，以保证 Lark CLI 可以访问 macOS Keychain。

## 15. MVP 与后续阶段

### 阶段一：可验证闭环

- 单用户、私聊、项目白名单
- 文本指令
- 单个活跃任务
- App Server thread/turn 和流式状态
- 命令审批与 Codex 文本追问
- SQLite、日志、消息幂等
- 手动启动运行

### 阶段二：长期运行

- LaunchAgent 内置安装、卸载、启动、停止和状态检查命令
- 崩溃恢复、caffeinate、单实例保护和日志轮转
- 多项目并行与同项目互斥
- `/continue`、`/cancel`、状态摘要

### 阶段三：交互体验

- 可选的 Lark 审批卡片与 `card.action.trigger`，不可用时降级文本
- 允许一次、会话允许、拒绝、取消按钮
- 计划/进度节流通知
- 大日志作为文件回传

### 阶段四：增强隔离

- 每任务 Git worktree
- 审批策略模板
- 资源上限、任务配额、审计导出

## 16. 测试策略

### 16.1 单元测试

- Lark 命令解析和非法输入
- open_id、聊天类型和任务归属鉴权
- 路径 canonicalize 与白名单逃逸
- 状态机合法/非法迁移
- 审批 request/response 映射
- 消息和回复幂等键
- 日志脱敏

### 16.2 协议测试

用假的 NDJSON 子进程和 App Server JSON-RPC fixture 验证：

- 分片/连续事件读取
- response、notification、server request 并发到达
- 审批等待期间继续接收 Lark 消息
- 连接中断时所有 pending request 正确收敛
- 过期审批不能回放

### 16.3 本机集成测试

- 用临时 Git 仓库执行只读任务和受控文件修改。
- 触发一个需要网络或目录越界的操作，验证 Lark 审批后原 turn 继续。
- 模拟杀死 lark-cli、App Server 和 agent，验证各自恢复行为。
- 在得到用户明确许可后再进行真实 Lark 收发测试。

## 17. 验收标准

MVP 完成需满足：

1. 白名单用户可以通过 Lark 在白名单项目创建任务。
2. 非白名单、群聊、重复消息和非法项目不会启动 Codex。
3. Codex 可持续运行需求任务并把最终结果回复到 Lark。
4. 命令审批出现时，Lark 能看到命令、目录、原因和权限范围。
5. 用户允许后 Codex 在同一 thread/turn 继续；拒绝后不执行该操作。
6. 任务进行中可以查询状态、追加说明和取消。
7. Agent 重启后不会重复创建任务或重复执行无法确认的副作用。
8. 默认使用本机 ChatGPT 登录，不读取或要求 OpenAI API Key。
9. 任何 Lark 文本都不能绕过项目白名单和 Codex 沙箱。

## 18. 实施前需要确认的配置

- 允许控制电脑的 Lark 用户 `open_id`。
- 第一批项目别名和绝对路径。
- 是否允许两个不同项目并行；建议 MVP 先设为 1。
- 审批超时时间；建议 24 小时并默认拒绝。
- 是否允许 `/approve session`；建议 MVP 禁用。
- 任务完成后是否允许自动保留工作区改动；默认保留但不提交。
