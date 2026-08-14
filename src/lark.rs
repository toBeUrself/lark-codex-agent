use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{mpsc, oneshot},
    time::timeout,
};
use tracing::debug;

#[derive(Debug, Clone, Deserialize)]
pub struct LarkMessageEvent {
    pub message_id: String,
    pub sender_id: String,
    pub sender_type: String,
    pub chat_id: String,
    pub chat_type: String,
    pub message_type: String,
    pub content: String,
    #[serde(default)]
    pub reply_to: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LarkCardActionEvent {
    pub event_id: String,
    pub operator_id: String,
    pub message_id: String,
    pub chat_id: String,
    pub action_tag: String,
    pub action_value: String,
}

#[derive(Debug)]
pub enum LarkStreamEvent {
    Message(LarkMessageEvent),
    CardAction(LarkCardActionEvent),
    InvalidLine(String),
    Exited,
}

#[derive(Clone, Copy)]
enum EventKind {
    Message,
    CardAction,
}

pub struct LarkConsumer {
    child: Child,
    _stdin: ChildStdin,
}

impl LarkConsumer {
    pub async fn start(command: &Path) -> Result<(Self, mpsc::Receiver<LarkStreamEvent>)> {
        Self::start_event(command, "im.message.receive_v1", EventKind::Message).await
    }

    pub async fn start_card_actions(
        command: &Path,
    ) -> Result<(Self, mpsc::Receiver<LarkStreamEvent>)> {
        Self::start_event(command, "card.action.trigger", EventKind::CardAction).await
    }

    async fn start_event(
        command: &Path,
        event_key: &str,
        event_kind: EventKind,
    ) -> Result<(Self, mpsc::Receiver<LarkStreamEvent>)> {
        let mut child = Command::new(command)
            .args(["event", "consume", event_key, "--as", "bot"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("启动 Lark 消息监听失败：{}", command.display()))?;
        let stdin = child.stdin.take().context("lark-cli stdin 不可用")?;
        let stdout = child.stdout.take().context("lark-cli stdout 不可用")?;
        let stderr = child.stderr.take().context("lark-cli stderr 不可用")?;
        let (event_tx, event_rx) = mpsc::channel(256);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();

        let stdout_events = event_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let event = match event_kind {
                    EventKind::Message => serde_json::from_str(&line).map(LarkStreamEvent::Message),
                    EventKind::CardAction => {
                        serde_json::from_str(&line).map(LarkStreamEvent::CardAction)
                    }
                };
                let event = match event {
                    Ok(event) => event,
                    Err(_) => LarkStreamEvent::InvalidLine(line),
                };
                if stdout_events.send(event).await.is_err() {
                    return;
                }
            }
            let _ = stdout_events.send(LarkStreamEvent::Exited).await;
        });

        tokio::spawn(async move {
            let mut ready_tx = Some(ready_tx);
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.starts_with("[event] ready ") {
                    if let Some(sender) = ready_tx.take() {
                        let _ = sender.send(Ok(()));
                    }
                } else if line.starts_with('{')
                    && line.contains("\"ok\":false")
                    && let Some(sender) = ready_tx.take()
                {
                    let _ = sender.send(Err(line.clone()));
                }
                debug!(target: "lark_cli", "{line}");
            }
            if let Some(sender) = ready_tx {
                let _ = sender.send(Err("lark-cli 在 ready 前退出".into()));
            }
        });

        match timeout(Duration::from_secs(30), ready_rx).await {
            Ok(Ok(Ok(()))) => Ok((
                Self {
                    child,
                    _stdin: stdin,
                },
                event_rx,
            )),
            Ok(Ok(Err(error))) => bail!("Lark 监听启动失败：{error}"),
            Ok(Err(_)) => bail!("Lark 监听 ready 通道关闭"),
            Err(_) => bail!("等待 Lark 监听 ready 超时"),
        }
    }

    pub async fn shutdown(mut self) -> Result<()> {
        self.child.start_kill()?;
        let _ = self.child.wait().await;
        Ok(())
    }
}

#[derive(Clone)]
pub struct LarkMessenger {
    command: std::path::PathBuf,
}

impl LarkMessenger {
    pub fn new(command: std::path::PathBuf) -> Self {
        Self { command }
    }

    pub async fn reply(&self, message_id: &str, text: &str, idempotency_key: &str) -> Result<()> {
        let text = truncate_chars(text, 8_000);
        let output = Command::new(&self.command)
            .args([
                "im",
                "+messages-reply",
                "--as",
                "bot",
                "--message-id",
                message_id,
                "--text",
                &text,
                "--idempotency-key",
                idempotency_key,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .with_context(|| format!("启动 Lark 回复失败：{}", self.command.display()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("Lark 回复失败（{}）：{}", output.status, stderr.trim());
        }
        Ok(())
    }

    pub async fn reply_card(
        &self,
        message_id: &str,
        card: &Value,
        idempotency_key: &str,
    ) -> Result<()> {
        let content = serde_json::to_string(card)?;
        let output = Command::new(&self.command)
            .args([
                "im",
                "+messages-reply",
                "--as",
                "bot",
                "--message-id",
                message_id,
                "--msg-type",
                "interactive",
                "--content",
                &content,
                "--idempotency-key",
                idempotency_key,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .with_context(|| format!("启动 Lark 卡片回复失败：{}", self.command.display()))?;
        if !output.status.success() {
            bail!(
                "Lark 卡片回复失败（{}）：{}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }
}

pub fn outbound_key(task_id: &str, kind: &str, sequence: u64) -> String {
    let raw = format!("{task_id}-{kind}-{sequence}");
    truncate_chars(&raw, 50)
}

fn truncate_chars(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_owned();
    }
    let mut result: String = value.chars().take(max.saturating_sub(1)).collect();
    result.push('…');
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lark_event_and_limits_idempotency_key() {
        let event: LarkMessageEvent = serde_json::from_str(
            r#"{"message_id":"om_1","sender_id":"ou_1","sender_type":"user","chat_id":"oc_1","chat_type":"p2p","message_type":"text","content":"/help"}"#,
        )
        .unwrap();
        assert_eq!(event.content, "/help");
        assert!(outbound_key(&"x".repeat(60), "status", 1).chars().count() <= 50);

        let action: LarkCardActionEvent = serde_json::from_str(
            r#"{"event_id":"evt_1","operator_id":"ou_1","message_id":"om_1","chat_id":"oc_1","action_tag":"button","action_value":"{\"action\":\"approve\",\"task_id\":\"LC-1\"}"}"#,
        )
        .unwrap();
        assert_eq!(action.action_tag, "button");
    }
}
