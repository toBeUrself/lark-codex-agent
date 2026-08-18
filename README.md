# Lark Codex Agent

通过受信任的 Lark Bot 私聊，在白名单项目中运行可审批、可继续的本机 Codex 长任务。

当前实现的是阶段一 MVP：

- Lark 私聊消息监听和发送者白名单
- `/codex`、`/status`、`/continue`、`/approve`、`/deny`、`/answer`、`/cancel`
- Codex App Server JSON-RPC thread/turn 管理
- 命令、文件、额外权限审批和 Codex 追问
- SQLite 任务状态、待审批请求和入站消息幂等
- 同项目写任务互斥与全局并发限制
- LaunchAgent 常驻、崩溃恢复、单实例保护和活跃任务防睡眠
- 每日滚动日志与可选的 Lark 审批交互卡片

当前异常恢复由 LaunchAgent 重启整个 Agent 完成；子进程内部无缝重连仍属于后续增强。

## 前置条件

- macOS
- Rust 1.94+
- 已安装并登录 `codex`，`codex login status` 显示使用 ChatGPT 登录
- 已安装并配置 `lark-cli`
- Lark 应用已订阅 `im.message.receive_v1`
- Lark 应用具备：
  - `im:message.p2p_msg:readonly`
  - `im:message:send_as_bot`

## 构建

```bash
cargo build --release
```

## 配置

复制 [config.example.toml](./config.example.toml)，至少替换：

- `allowed_user_ids`：允许控制电脑的 Lark `open_id`
- `[projects.*].path`：允许 Codex 操作的项目目录
- `codex.command` 和 `lark.command`：当前用户会话中的真实可执行文件路径

建议保存到：

```text
~/Library/Application Support/lark-codex-agent/config.toml
```

配置文件应设置为仅当前用户可读：

```bash
chmod 600 "$HOME/Library/Application Support/lark-codex-agent/config.toml"
```

验证配置不会连接 Lark 或启动 Codex：

```bash
cargo run -- check-config --config ./config.toml
```

验证配置、Codex App Server 协议和当前登录方式，但不连接 Lark、不创建任务：

```bash
cargo run -- doctor --config ./config.toml
```

## 运行

必须在真实 macOS 用户会话中运行，确保 `lark-cli` 能访问 Keychain：

```bash
RUST_LOG=info cargo run -- run --config ./config.toml
```

启动后，Bot 私聊中可发送：

```text
/codex rs-tools 完成需求并运行测试
/status LC-1234ABCD
/continue LC-1234ABCD 补充边界条件测试
/approve LC-1234ABCD once
/deny LC-1234ABCD 不允许访问该目录
/answer LC-1234ABCD 使用现有数据库结构
/cancel LC-1234ABCD
```

## macOS 后台常驻

先构建 release 版本，并停止正在前台运行的 Agent，避免两个进程同时消费 Lark 消息：

```bash
cargo build --release
./target/release/lark-codex-agent install --config ./config.toml
```

`install` 会校验并复制配置与当前二进制，安装
`~/Library/LaunchAgents/com.local.lark-codex-agent.plist`，然后在当前 macOS 图形用户会话中加载并启动服务。安装后的配置权限为 `600`。生成的 `PATH` 会包含配置中 `codex` 和 `lark-cli` 所在目录，因此兼容 NVM 安装的 Node CLI。

只安装而不立即启动：

```bash
./target/release/lark-codex-agent install --config ./config.toml --no-start
```

日常管理：

```bash
./target/release/lark-codex-agent service-status
./target/release/lark-codex-agent stop
./target/release/lark-codex-agent start
./target/release/lark-codex-agent uninstall
```

日志保存在：

```text
~/Library/Logs/lark-codex-agent/agent.YYYY-MM-DD.log
~/Library/Logs/lark-codex-agent/launcher.error.log
```

应用日志按天滚动并保留最近 7 份。`service-status` 同时显示 launchd 状态、任务状态统计和最近启动错误。

服务会在用户登录时启动；Lark listener 或 Codex App Server 意外退出时，进程以失败状态结束，LaunchAgent 会限速后重新拉起。重启后 Agent 会读取原 Codex thread：已完成的 turn 补发结果，未完成的 turn 在检查现有工作区状态后继续。`uninstall` 只删除 plist 和已安装的二进制，保留配置、数据库及日志。

当 `prevent_sleep_while_running = true` 时，Agent 仅在存在活跃任务期间运行 `caffeinate -i`。同一数据目录由内核文件锁保护，不能同时启动两个 Agent 实例。

修改源配置或升级二进制后，请重新执行 `install --config ...`。所有 `launchctl` 管理命令都必须在真实 macOS 用户会话中运行，以便 `lark-cli` 访问 Keychain。

## 审批行为

Codex 请求命令、文件或额外权限时，Agent 会回复原始任务消息，展示命令、目录、原因或权限范围。审批通过后，响应会写回原 JSON-RPC request，Codex 在同一个 turn 中继续。

默认禁止 session 级授权。只有显式设置：

```toml
[runtime]
allow_session_approval = true
```

之后才允许：

```text
/approve LC-1234ABCD session
```

Agent 不支持通过 Lark 永久修改 Codex execpolicy，也不会启用 `danger-full-access` 或绕过沙箱。

### MCP 凭证与 macOS Keychain

LaunchAgent 不会读取 `.zshrc`。需要环境变量的 MCP 服务可把 URL、用户名和开关等非敏感值放入配置：

```toml
[codex.environment]
GITLAB_URL = "https://gitlab.example.com"
GITLAB_TOKEN_TYPE = "private-token"
JENKINS_URL = "https://jenkins.example.com"
JENKINS_USERNAME = "your-name"
```

Token 使用 macOS Keychain 保存。以下命令会交互式提示输入密码，Token 不会出现在命令历史中：

```bash
security add-generic-password -U -s lark-codex-agent -a GITLAB_TOKEN -w
security add-generic-password -U -s lark-codex-agent -a JENKINS_API_TOKEN -w
```

然后只在配置中记录 Keychain 条目标识：

```toml
[codex.keychain_environment]
GITLAB_TOKEN = { service = "lark-codex-agent", account = "GITLAB_TOKEN" }
JENKINS_API_TOKEN = { service = "lark-codex-agent", account = "JENKINS_API_TOKEN" }
```

Agent 启动时通过 `/usr/bin/security` 读取密码，并只注入 Codex App Server 子进程。密码不会写入配置、LaunchAgent plist 或日志。更新配置后需重新执行 `install --config ...`。

### 可选审批卡片

默认使用文本审批。启用按钮卡片前，需要在 Lark 开发者后台为应用订阅回调事件 `card.action.trigger`，然后设置：

```toml
[lark]
interactive_cards = true
```

重启 Agent 后，命令、文件和额外权限审批会显示“允许一次”“拒绝”按钮；当 `allow_session_approval = true` 时还会显示“本会话允许”。回调监听不可用时会自动降级为文本审批。按钮回调仍会校验白名单用户、任务所有者、事件幂等和当前待审批请求。

## 本地数据

默认保存在：

```text
~/Library/Application Support/lark-codex-agent/agent.db
```

当前版本保存任务、原始需求、最终结果、待审批参数和消息 ID。不要把数据库提交到 Git 或发送给其他人。

## 文档

- [完整技术设计](./DESIGN.md)
- [总体架构图](./uml/architecture.svg)
- [核心类与数据模型图](./uml/detailed-architecture.svg)
