use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{Mutex, mpsc, oneshot},
    time::timeout,
};
use tracing::{debug, error, warn};

#[derive(Debug, Clone)]
pub enum RpcEvent {
    ServerRequest {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    InvalidMessage(Value),
    ProcessExited(Option<i32>),
}

type PendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, String>>>>>;

pub struct RpcClient {
    writer: mpsc::Sender<Value>,
    pending: PendingMap,
    next_id: AtomicU64,
}

impl RpcClient {
    pub async fn start(
        command: &Path,
        environment: &HashMap<String, String>,
    ) -> Result<(Arc<Self>, mpsc::Receiver<RpcEvent>)> {
        let mut child = Command::new(command)
            .args(["app-server", "--stdio"])
            .envs(environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("启动 Codex App Server 失败：{}", command.display()))?;

        let stdin = child.stdin.take().context("App Server stdin 不可用")?;
        let stdout = child.stdout.take().context("App Server stdout 不可用")?;
        let stderr = child.stderr.take().context("App Server stderr 不可用")?;
        let (writer, mut writer_rx) = mpsc::channel::<Value>(256);
        let (event_tx, event_rx) = mpsc::channel(512);
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        // 没有把codex app server child stdin 暴露给Agent
        // 而是选择用暴露channel的writer，把child的stdin固定在channel，避免混乱
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(message) = writer_rx.recv().await {
                let encoded = match serde_json::to_vec(&message) {
                    Ok(encoded) => encoded,
                    Err(error) => {
                        error!(%error, "无法序列化 App Server 消息");
                        continue;
                    }
                };
                if stdin.write_all(&encoded).await.is_err()
                    || stdin.write_all(b"\n").await.is_err()
                    || stdin.flush().await.is_err()
                {
                    break;
                }
            }
        });

        let reader_pending = pending.clone();
        let reader_events = event_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => match serde_json::from_str::<Value>(&line) {
                        Ok(message) => {
                            route_message(message, &reader_pending, &reader_events).await
                        }
                        Err(error) => warn!(%error, line, "忽略无效 App Server JSON"),
                    },
                    Ok(None) => break,
                    Err(error) => {
                        error!(%error, "读取 App Server stdout 失败");
                        break;
                    }
                }
            }
        });

        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if is_diagnostic_stderr(&line) {
                    warn!(target: "codex_app_server", "{line}");
                } else {
                    debug!(target: "codex_app_server", "{line}");
                }
            }
        });

        let exit_pending = pending.clone();
        tokio::spawn(async move {
            let status = child.wait().await.ok();
            let exit_description = status
                .as_ref()
                .map_or_else(|| "未知状态".to_owned(), ToString::to_string);
            let mut pending = exit_pending.lock().await;
            for (_, sender) in pending.drain() {
                let _ = sender.send(Err(format!("App Server 进程提前退出：{exit_description}")));
            }
            drop(pending);
            let _ = event_tx
                .send(RpcEvent::ProcessExited(
                    status.and_then(|status| status.code()),
                ))
                .await;
        });

        let client = Arc::new(Self {
            writer,
            pending,
            next_id: AtomicU64::new(1),
        });
        client.initialize().await?;
        Ok((client, event_rx))
    }

    async fn initialize(&self) -> Result<()> {
        self.request(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "lark_codex_agent",
                    "title": "Lark Codex Agent",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "capabilities": { "experimentalApi": true }
            }),
        )
        .await?;
        self.notify("initialized", json!({})).await
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id_value = json!(id);
        let key = rpc_id_key(&id_value)?;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(key.clone(), tx);
        if let Err(error) = self
            .writer
            .send(json!({"id": id_value, "method": method, "params": params}))
            .await
        {
            self.pending.lock().await.remove(&key);
            return Err(anyhow!("发送 App Server 请求失败：{error}"));
        }
        match timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(error))) => bail!("App Server {method} 返回错误：{error}"),
            Ok(Err(_)) => bail!("App Server {method} 响应通道关闭"),
            Err(_) => {
                self.pending.lock().await.remove(&key);
                bail!("App Server {method} 响应超时")
            }
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.writer
            .send(json!({"method": method, "params": params}))
            .await
            .map_err(|error| anyhow!("发送 App Server 通知失败：{error}"))
    }

    pub async fn respond(&self, id: Value, result: Value) -> Result<()> {
        self.writer
            .send(json!({"id": id, "result": result}))
            .await
            .map_err(|error| anyhow!("发送 App Server 审批响应失败：{error}"))
    }

    pub async fn respond_error(&self, id: Value, code: i64, message: &str) -> Result<()> {
        self.writer
            .send(json!({"id": id, "error": {"code": code, "message": message}}))
            .await
            .map_err(|error| anyhow!("发送 App Server 错误响应失败：{error}"))
    }
}

async fn route_message(message: Value, pending: &PendingMap, events: &mpsc::Sender<RpcEvent>) {
    let id = message.get("id").cloned();
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match (id, method) {
        (Some(id), Some(method)) => {
            let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
            let _ = events
                .send(RpcEvent::ServerRequest { id, method, params })
                .await;
        }
        (Some(id), None) => {
            let Ok(key) = rpc_id_key(&id) else {
                let _ = events.send(RpcEvent::InvalidMessage(message)).await;
                return;
            };
            if let Some(sender) = pending.lock().await.remove(&key) {
                let response = if let Some(error) = message.get("error") {
                    Err(error.to_string())
                } else {
                    Ok(message.get("result").cloned().unwrap_or(Value::Null))
                };
                let _ = sender.send(response);
            } else {
                let _ = events.send(RpcEvent::InvalidMessage(message)).await;
            }
        }
        (None, Some(method)) => {
            let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
            let _ = events.send(RpcEvent::Notification { method, params }).await;
        }
        (None, None) => {
            let _ = events.send(RpcEvent::InvalidMessage(message)).await;
        }
    }
}

fn rpc_id_key(id: &Value) -> Result<String> {
    if !(id.is_string() || id.is_number()) {
        bail!("非法 JSON-RPC id：{id}");
    }
    Ok(serde_json::to_string(id)?)
}

fn is_diagnostic_stderr(line: &str) -> bool {
    let lower = line.trim_start().to_ascii_lowercase();
    lower.starts_with("error:")
        || lower.starts_with("failed")
        || lower.starts_with("fatal:")
        || lower.starts_with("env:")
        || lower.contains("no such file or directory")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn routes_server_requests_and_responses() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (event_tx, mut event_rx) = mpsc::channel(4);
        route_message(
            json!({"id":7,"method":"item/commandExecution/requestApproval","params":{"threadId":"t"}}),
            &pending,
            &event_tx,
        )
        .await;
        assert!(matches!(
            event_rx.recv().await,
            Some(RpcEvent::ServerRequest { method, .. }) if method == "item/commandExecution/requestApproval"
        ));

        let (tx, rx) = oneshot::channel();
        pending.lock().await.insert("8".into(), tx);
        route_message(json!({"id":8,"result":{"ok":true}}), &pending, &event_tx).await;
        assert_eq!(rx.await.unwrap().unwrap(), json!({"ok":true}));
    }

    #[test]
    fn classifies_actionable_process_stderr() {
        assert!(is_diagnostic_stderr("env: node: No such file or directory"));
        assert!(is_diagnostic_stderr("failed to start"));
        assert!(!is_diagnostic_stderr("INFO model list refreshed"));
        assert!(!is_diagnostic_stderr("INFO failed_plugin_ids=[]"));
        assert!(!is_diagnostic_stderr("INFO auth_error_code=\"\""));
    }
}
