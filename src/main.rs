use std::{
    fs,
    io::IsTerminal,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use lark_codex_agent::{
    app::Agent,
    config::{Config, default_config_path},
    lark::{LarkConsumer, LarkMessenger, LarkStreamEvent},
    launchd,
    rpc::RpcClient,
    runtime::{InstanceGuard, SleepGuard},
    store::Store,
};
use tracing::{error, info, warn};
use tracing_appender::{non_blocking::WorkerGuard, rolling};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(about = "Run approval-aware Codex tasks from trusted Lark messages")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Validate configuration without connecting to Lark or Codex.
    CheckConfig {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Validate configuration and the local Codex App Server login.
    Doctor {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Start the long-running Lark and Codex bridge.
    Run {
        #[arg(long)]
        config: Option<PathBuf>,
        /// Write daily rolling logs to this directory.
        #[arg(long)]
        log_dir: Option<PathBuf>,
    },
    /// Install the per-user macOS LaunchAgent and start it.
    Install {
        #[arg(long)]
        config: Option<PathBuf>,
        /// Install files without loading or starting the service.
        #[arg(long)]
        no_start: bool,
    },
    /// Load and start the installed macOS LaunchAgent.
    Start,
    /// Stop and unload the macOS LaunchAgent.
    Stop,
    /// Show installation and launchd state.
    ServiceStatus,
    /// Unload the LaunchAgent and remove its plist and installed binary.
    Uninstall,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let _logging_guard = init_tracing(command_log_dir(&args.command))?;
    match args.command {
        Command::CheckConfig { config } => {
            let path = config.unwrap_or_else(default_config_path);
            let resolved = Config::load(&path)?;
            println!(
                "配置有效：{} 个授权用户，{} 个项目",
                resolved.raw.lark.allowed_user_ids.len(),
                resolved.projects.len()
            );
            Ok(())
        }
        Command::Doctor { config } => {
            let path = config.unwrap_or_else(default_config_path);
            let resolved = Config::load(&path)?;
            let codex_environment = resolved.raw.codex.resolve_environment()?;
            let (rpc, _events) =
                RpcClient::start(&resolved.raw.codex.command, &codex_environment).await?;
            let account = rpc
                .request("account/read", serde_json::json!({"refreshToken": false}))
                .await?;
            let auth_type = account
                .pointer("/account/type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("未登录");
            let plan = account
                .pointer("/account/planType")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-");
            let cwd = resolved
                .projects
                .values()
                .next()
                .context("配置中没有项目")?;
            let thread = rpc
                .request(
                    "thread/start",
                    serde_json::json!({
                        "cwd": cwd,
                        "approvalPolicy": resolved.raw.codex.approval_policy,
                        "approvalsReviewer": resolved.raw.codex.approvals_reviewer,
                        "sandbox": resolved.raw.codex.sandbox,
                        "serviceName": "lark-codex-agent-doctor",
                        "ephemeral": true
                    }),
                )
                .await?;
            let thread_id = thread
                .pointer("/thread/id")
                .and_then(serde_json::Value::as_str)
                .context("thread/start 响应缺少 thread.id")?;
            println!(
                "配置有效；Codex App Server 正常；thread/start={thread_id}；认证={auth_type}；套餐={plan}"
            );
            Ok(())
        }
        Command::Run { config, .. } => run(config.unwrap_or_else(default_config_path)).await,
        Command::Install { config, no_start } => {
            let source = config.unwrap_or_else(default_config_path);
            let paths = launchd::install(&source, !no_start)?;
            println!(
                "LaunchAgent 已安装：{}\n配置：{}\n日志：{}",
                paths.plist.display(),
                paths.config.display(),
                paths.log_dir.display()
            );
            Ok(())
        }
        Command::Start => {
            launchd::start()?;
            println!("LaunchAgent 已启动");
            Ok(())
        }
        Command::Stop => {
            launchd::stop()?;
            println!("LaunchAgent 已停止；安装文件仍保留");
            Ok(())
        }
        Command::ServiceStatus => {
            println!("{}", launchd::status_text()?);
            Ok(())
        }
        Command::Uninstall => {
            let paths = launchd::uninstall()?;
            println!(
                "LaunchAgent 已卸载；配置和数据库保留在 {}；日志保留在 {}",
                paths.data_dir.display(),
                paths.log_dir.display()
            );
            Ok(())
        }
    }
}

fn command_log_dir(command: &Command) -> Option<&Path> {
    match command {
        Command::Run {
            log_dir: Some(path),
            ..
        } => Some(path),
        _ => None,
    }
}

fn init_tracing(log_dir: Option<&Path>) -> Result<Option<WorkerGuard>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    if let Some(log_dir) = log_dir {
        fs::create_dir_all(log_dir)
            .with_context(|| format!("创建日志目录失败：{}", log_dir.display()))?;
        let appender = rolling::Builder::new()
            .rotation(rolling::Rotation::DAILY)
            .filename_prefix("agent")
            .filename_suffix("log")
            .max_log_files(7)
            .build(log_dir)
            .context("创建滚动日志失败")?;
        let (writer, guard) = tracing_appender::non_blocking(appender);
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(false)
            .with_writer(writer)
            .init();
        Ok(Some(guard))
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(std::io::stderr().is_terminal())
            .init();
        Ok(None)
    }
}

async fn run(config_path: PathBuf) -> Result<()> {
    let config = Config::load(&config_path)?;
    fs::create_dir_all(&config.raw.runtime.data_dir).with_context(|| {
        format!(
            "创建数据目录失败：{}",
            config.raw.runtime.data_dir.display()
        )
    })?;
    let _instance_guard = InstanceGuard::acquire(&config.raw.runtime.data_dir)?;
    let prevent_sleep = config.raw.runtime.prevent_sleep_while_running;
    let store = Store::open(&config.raw.runtime.data_dir.join("agent.db"))?;
    let recovery_count = store.mark_active_tasks_for_recovery()?;
    if recovery_count > 0 {
        warn!(
            recovery_count,
            "发现上次运行遗留的活跃任务，已标记为需要恢复"
        );
    }
    let lark_command = config.raw.lark.command.clone();
    let interactive_cards = config.raw.lark.interactive_cards;
    let messenger = LarkMessenger::new(lark_command.clone());
    let codex_environment = config.raw.codex.resolve_environment()?;
    let (rpc, mut rpc_events) =
        RpcClient::start(&config.raw.codex.command, &codex_environment).await?;
    let mut agent = Agent::new(config, store, rpc, messenger);
    let recovered = agent.recover_tasks().await?;
    if recovered > 0 {
        info!(recovered, "已处理需要恢复的任务");
    }
    let mut sleep_guard = SleepGuard::new(prevent_sleep);
    sleep_guard.sync(agent.active_task_count()? > 0).await?;
    let (consumer, mut lark_events) = LarkConsumer::start(&lark_command).await?;
    let (mut card_consumer, mut card_events) = if interactive_cards {
        match LarkConsumer::start_card_actions(&lark_command).await {
            Ok((consumer, events)) => (Some(consumer), Some(events)),
            Err(error) => {
                warn!(%error, "Lark 卡片回调监听不可用，已降级为文本审批");
                agent.set_interactive_cards_enabled(false);
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    info!("Lark Codex Agent 已启动");

    let failure = loop {
        tokio::select! {
            event = lark_events.recv() => match event {
                Some(LarkStreamEvent::Message(message)) => {
                    if let Err(error) = agent.handle_lark_message(message).await {
                        error!(%error, "处理 Lark 消息失败");
                    }
                }
                Some(LarkStreamEvent::CardAction(action)) => {
                    if let Err(error) = agent.handle_card_action(action).await {
                        error!(%error, "处理 Lark 卡片回调失败");
                    }
                }
                Some(LarkStreamEvent::InvalidLine(line)) => warn!(line, "忽略无效 Lark 事件"),
                Some(LarkStreamEvent::Exited) | None => {
                    error!("Lark 消息监听已退出");
                    break Some(anyhow!("Lark 消息监听意外退出"));
                }
            },
            event = receive_optional_lark_event(&mut card_events), if card_events.is_some() => match event {
                Some(LarkStreamEvent::CardAction(action)) => {
                    if let Err(error) = agent.handle_card_action(action).await {
                        error!(%error, "处理 Lark 卡片回调失败");
                    }
                }
                Some(LarkStreamEvent::Message(message)) => {
                    if let Err(error) = agent.handle_lark_message(message).await {
                        error!(%error, "处理 Lark 消息失败");
                    }
                }
                Some(LarkStreamEvent::InvalidLine(line)) => warn!(line, "忽略无效卡片事件"),
                Some(LarkStreamEvent::Exited) | None => {
                    error!("Lark 卡片回调监听已退出");
                    break Some(anyhow!("Lark 卡片回调监听意外退出"));
                }
            },
            event = rpc_events.recv() => match event {
                Some(event) => {
                    if let Err(error) = agent.handle_rpc_event(event).await {
                        error!(%error, "处理 App Server 事件失败");
                    }
                }
                None => {
                    error!("App Server 事件通道已关闭");
                    break Some(anyhow!("App Server 意外退出"));
                }
            },
            signal = tokio::signal::ctrl_c() => {
                signal?;
                info!("收到退出信号");
                break None;
            }
        }
        sleep_guard.sync(agent.active_task_count()? > 0).await?;
    };
    sleep_guard.shutdown().await?;
    if let Some(consumer) = card_consumer.take() {
        consumer.shutdown().await?;
    }
    consumer.shutdown().await?;
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

async fn receive_optional_lark_event(
    receiver: &mut Option<tokio::sync::mpsc::Receiver<LarkStreamEvent>>,
) -> Option<LarkStreamEvent> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}
