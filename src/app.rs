use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    command::{HELP_TEXT, InboundCommand, parse_command},
    config::ResolvedConfig,
    lark::{LarkMessageEvent, LarkMessenger, outbound_key},
    model::{PendingRequest, PendingRequestKind, Task, TaskStatus},
    rpc::{RpcClient, RpcEvent},
    store::Store,
};

pub struct Agent {
    config: ResolvedConfig,
    store: Store,
    rpc: Arc<RpcClient>,
    messenger: LarkMessenger,
    outbound_sequence: u64,
    agent_messages: HashMap<String, String>,
    loaded_threads: HashSet<String>,
}

impl Agent {
    pub fn new(
        config: ResolvedConfig,
        store: Store,
        rpc: Arc<RpcClient>,
        messenger: LarkMessenger,
    ) -> Self {
        Self {
            config,
            store,
            rpc,
            messenger,
            outbound_sequence: 0,
            agent_messages: HashMap::new(),
            loaded_threads: HashSet::new(),
        }
    }

    pub async fn handle_lark_message(&mut self, event: LarkMessageEvent) -> Result<()> {
        if event.sender_type != "user"
            || event.message_type != "text"
            || (self.config.raw.lark.private_chat_only && event.chat_type != "p2p")
        {
            return Ok(());
        }
        if !self
            .config
            .raw
            .lark
            .allowed_user_ids
            .iter()
            .any(|id| id == &event.sender_id)
        {
            warn!(sender_id = event.sender_id, "忽略非白名单 Lark 用户消息");
            return Ok(());
        }
        if !self
            .store
            .mark_message_consumed(&event.message_id, &event.sender_id)?
        {
            info!(message_id = event.message_id, "忽略重复 Lark 消息");
            return Ok(());
        }

        let command = match parse_command(&event.content) {
            Ok(command) => command,
            Err(error) => {
                self.reply(
                    &event.message_id,
                    "command-error",
                    &error.to_string(),
                    "NO-TASK",
                )
                .await;
                return Ok(());
            }
        };

        if let Err(error) = self.execute_command(&event, command).await {
            error!(%error, message_id = event.message_id, "处理 Lark 指令失败");
            self.reply(
                &event.message_id,
                "command-failed",
                &format!("指令处理失败：{error}"),
                "NO-TASK",
            )
            .await;
        }
        Ok(())
    }

    async fn execute_command(
        &mut self,
        event: &LarkMessageEvent,
        command: InboundCommand,
    ) -> Result<()> {
        match command {
            InboundCommand::Start { project, prompt } => {
                self.start_task(event, &project, &prompt).await
            }
            InboundCommand::Status { task_id } => {
                let task = self.owned_task(&task_id, &event.sender_id)?;
                let text = format_task_status(&task);
                self.reply(&event.message_id, "status", &text, &task.display_id)
                    .await;
                Ok(())
            }
            InboundCommand::Continue { task_id, prompt } => {
                self.continue_task(event, &task_id, &prompt).await
            }
            InboundCommand::Approve { task_id, session } => {
                self.resolve_approval(event, &task_id, true, session).await
            }
            InboundCommand::Deny { task_id, reason } => {
                self.resolve_approval(event, &task_id, false, false).await?;
                if let Some(reason) = reason {
                    self.reply(
                        &event.message_id,
                        "denied-reason",
                        &format!("已记录拒绝原因：{reason}"),
                        &task_id,
                    )
                    .await;
                }
                Ok(())
            }
            InboundCommand::Answer { task_id, answer } => {
                self.answer_question(event, &task_id, &answer).await
            }
            InboundCommand::Cancel { task_id } => self.cancel_task(event, &task_id).await,
            InboundCommand::Help => {
                self.reply(&event.message_id, "help", HELP_TEXT, "NO-TASK")
                    .await;
                Ok(())
            }
        }
    }

    async fn start_task(
        &mut self,
        event: &LarkMessageEvent,
        project_alias: &str,
        prompt: &str,
    ) -> Result<()> {
        let cwd = self
            .config
            .projects
            .get(project_alias)
            .cloned()
            .ok_or_else(|| anyhow!("未知项目 {project_alias:?}"))?;
        if self.store.active_count()? >= self.config.raw.runtime.max_concurrent_tasks {
            bail!("当前活跃任务已达到全局上限");
        }
        let project_limit = self.config.raw.projects[project_alias].max_concurrent_tasks;
        if self.store.active_count_for_project(project_alias)? >= project_limit {
            bail!("项目 {project_alias} 已有运行中的写任务");
        }

        let uuid = Uuid::new_v4();
        let task = Task {
            id: uuid.to_string(),
            display_id: format!("LC-{}", uuid.simple().to_string()[..8].to_ascii_uppercase()),
            owner_open_id: event.sender_id.clone(),
            source_message_id: event.message_id.clone(),
            chat_id: event.chat_id.clone(),
            project_alias: project_alias.to_owned(),
            cwd: cwd.to_string_lossy().into_owned(),
            thread_id: None,
            turn_id: None,
            status: TaskStatus::Starting,
            prompt: prompt.to_owned(),
            final_message: None,
        };
        self.store.insert_task(&task)?;

        let mut params = Map::from_iter([
            ("cwd".into(), json!(task.cwd)),
            (
                "approvalPolicy".into(),
                json!(self.config.raw.codex.approval_policy),
            ),
            (
                "approvalsReviewer".into(),
                json!(self.config.raw.codex.approvals_reviewer),
            ),
            ("sandbox".into(), json!(self.config.raw.codex.sandbox)),
            ("serviceName".into(), json!("lark-codex-agent")),
        ]);
        if let Some(model) = self
            .config
            .raw
            .codex
            .model
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            params.insert("model".into(), json!(model));
        }

        let thread_result = match self
            .rpc
            .request("thread/start", Value::Object(params))
            .await
        {
            Ok(result) => result,
            Err(error) => {
                self.store
                    .finish_task(&task.id, TaskStatus::Failed, Some(&error.to_string()))?;
                return Err(error);
            }
        };
        let thread_id = required_string(&thread_result, "/thread/id", "thread/start.thread.id")?;
        self.loaded_threads.insert(thread_id.clone());
        self.store.set_thread(&task.id, &thread_id)?;

        let turn_result = self
            .rpc
            .request(
                "turn/start",
                json!({
                    "threadId": thread_id,
                    "input": [{"type":"text", "text": prompt}],
                    "clientUserMessageId": event.message_id,
                }),
            )
            .await
            .inspect_err(|error| {
                let _ =
                    self.store
                        .finish_task(&task.id, TaskStatus::Failed, Some(&error.to_string()));
            })?;
        let turn_id = required_string(&turn_result, "/turn/id", "turn/start.turn.id")?;
        self.store
            .set_turn_and_status(&task.id, Some(&turn_id), TaskStatus::Running)?;
        self.reply(
            &event.message_id,
            "created",
            &format!(
                "任务 {} 已启动\n项目：{}\n目录：{}\n可使用 /status {} 查询状态",
                task.display_id, task.project_alias, task.cwd, task.display_id
            ),
            &task.display_id,
        )
        .await;
        Ok(())
    }

    async fn continue_task(
        &mut self,
        event: &LarkMessageEvent,
        display_id: &str,
        prompt: &str,
    ) -> Result<()> {
        let task = self.owned_task(display_id, &event.sender_id)?;
        let thread_id = task.thread_id.as_deref().context("任务尚无 Codex thread")?;
        if !self.loaded_threads.contains(thread_id) {
            self.rpc
                .request("thread/resume", json!({"threadId": thread_id}))
                .await?;
            self.loaded_threads.insert(thread_id.to_owned());
        }
        if task.status == TaskStatus::Running {
            let turn_id = task.turn_id.as_deref().context("运行中的任务缺少 turn")?;
            self.rpc
                .request(
                    "turn/steer",
                    json!({
                        "threadId": thread_id,
                        "expectedTurnId": turn_id,
                        "input": [{"type":"text", "text": prompt}],
                        "clientUserMessageId": event.message_id,
                    }),
                )
                .await?;
        } else if matches!(
            task.status,
            TaskStatus::Completed
                | TaskStatus::Failed
                | TaskStatus::Interrupted
                | TaskStatus::RecoveryRequired
        ) {
            let result = self
                .rpc
                .request(
                    "turn/start",
                    json!({
                        "threadId": thread_id,
                        "input": [{"type":"text", "text": prompt}],
                        "clientUserMessageId": event.message_id,
                    }),
                )
                .await?;
            let turn_id = required_string(&result, "/turn/id", "turn/start.turn.id")?;
            self.store
                .set_turn_and_status(&task.id, Some(&turn_id), TaskStatus::Running)?;
        } else {
            bail!("任务当前状态为 {}，不能追加指令", task.status);
        }
        self.reply(
            &event.message_id,
            "continued",
            &format!("已向任务 {} 追加指令", task.display_id),
            &task.display_id,
        )
        .await;
        Ok(())
    }

    async fn resolve_approval(
        &mut self,
        event: &LarkMessageEvent,
        display_id: &str,
        accept: bool,
        session: bool,
    ) -> Result<()> {
        let task = self.owned_task(display_id, &event.sender_id)?;
        if session && !self.config.raw.runtime.allow_session_approval {
            bail!("当前配置禁止 session 级授权，请使用 once");
        }
        let pending = self
            .store
            .next_pending(&task.id)?
            .context("任务当前没有等待处理的请求")?;
        let result = approval_response(&pending, accept, session)?;
        self.rpc.respond(pending.rpc_id.clone(), result).await?;
        self.store.resolve_pending(
            &task.id,
            &pending.rpc_id,
            if accept { "accepted" } else { "declined" },
        )?;
        self.store.set_status(&task.id, TaskStatus::Running)?;
        self.reply(
            &event.message_id,
            "approval-resolved",
            &format!(
                "任务 {} 的请求已{}",
                task.display_id,
                if accept { "允许" } else { "拒绝" }
            ),
            &task.display_id,
        )
        .await;
        Ok(())
    }

    async fn answer_question(
        &mut self,
        event: &LarkMessageEvent,
        display_id: &str,
        answer: &str,
    ) -> Result<()> {
        let task = self.owned_task(display_id, &event.sender_id)?;
        let pending = self
            .store
            .next_pending(&task.id)?
            .context("任务当前没有等待回答的问题")?;
        if pending.kind != PendingRequestKind::UserInput {
            bail!("当前等待的是审批请求，请使用 /approve 或 /deny");
        }
        let questions = pending.params["questions"]
            .as_array()
            .context("App Server 用户问题缺少 questions")?;
        let mut answers = Map::new();
        for question in questions {
            let id = question["id"].as_str().context("用户问题缺少 id")?;
            answers.insert(id.to_owned(), json!({"answers":[answer]}));
        }
        self.rpc
            .respond(pending.rpc_id.clone(), json!({"answers": answers}))
            .await?;
        self.store
            .resolve_pending(&task.id, &pending.rpc_id, "answered")?;
        self.store.set_status(&task.id, TaskStatus::Running)?;
        self.reply(
            &event.message_id,
            "answered",
            &format!("已回答任务 {} 的问题", task.display_id),
            &task.display_id,
        )
        .await;
        Ok(())
    }

    async fn cancel_task(&mut self, event: &LarkMessageEvent, display_id: &str) -> Result<()> {
        let task = self.owned_task(display_id, &event.sender_id)?;
        if let Some(pending) = self.store.next_pending(&task.id)? {
            let result = match pending.kind {
                PendingRequestKind::CommandApproval | PendingRequestKind::FileApproval => {
                    json!({"decision":"cancel"})
                }
                PendingRequestKind::PermissionsApproval => json!({"permissions":{}}),
                PendingRequestKind::UserInput => json!({"answers":{}}),
            };
            self.rpc.respond(pending.rpc_id.clone(), result).await?;
            self.store
                .resolve_pending(&task.id, &pending.rpc_id, "cancelled")?;
        }
        if let (Some(thread_id), Some(turn_id)) =
            (task.thread_id.as_deref(), task.turn_id.as_deref())
        {
            let _ = self
                .rpc
                .request(
                    "turn/interrupt",
                    json!({"threadId":thread_id, "turnId":turn_id}),
                )
                .await;
        }
        self.store
            .finish_task(&task.id, TaskStatus::Interrupted, Some("用户取消"))?;
        self.reply(
            &event.message_id,
            "cancelled",
            &format!("任务 {} 已取消", task.display_id),
            &task.display_id,
        )
        .await;
        Ok(())
    }

    pub async fn handle_rpc_event(&mut self, event: RpcEvent) -> Result<()> {
        match event {
            RpcEvent::ServerRequest { id, method, params } => {
                self.handle_server_request(id, &method, params).await
            }
            RpcEvent::Notification { method, params } => {
                self.handle_notification(&method, params).await
            }
            RpcEvent::InvalidMessage(message) => {
                warn!(message = %message, "收到无法路由的 App Server 消息");
                Ok(())
            }
            RpcEvent::ProcessExited(code) => {
                bail!("Codex App Server 已退出，code={code:?}")
            }
        }
    }

    async fn handle_server_request(
        &mut self,
        id: Value,
        method: &str,
        params: Value,
    ) -> Result<()> {
        let kind = match method {
            "item/commandExecution/requestApproval" => PendingRequestKind::CommandApproval,
            "item/fileChange/requestApproval" => PendingRequestKind::FileApproval,
            "item/permissions/requestApproval" => PendingRequestKind::PermissionsApproval,
            "item/tool/requestUserInput" => PendingRequestKind::UserInput,
            _ => {
                self.rpc
                    .respond_error(id, -32601, "unsupported server request")
                    .await?;
                bail!("暂不支持 App Server 请求 {method}");
            }
        };
        let thread_id = required_string(&params, "/threadId", "server request threadId")?;
        let task = self
            .store
            .get_task_by_thread(&thread_id)?
            .context("找不到 App Server 请求对应的任务")?;
        let request = PendingRequest {
            rpc_id: id,
            task_id: task.id.clone(),
            kind,
            params,
        };
        self.store.insert_pending(&request)?;
        self.store.set_status(
            &task.id,
            if kind == PendingRequestKind::UserInput {
                TaskStatus::WaitingInput
            } else {
                TaskStatus::WaitingApproval
            },
        )?;
        let text = format_pending_request(&task, &request);
        self.reply(&task.source_message_id, "pending", &text, &task.display_id)
            .await;
        Ok(())
    }

    async fn handle_notification(&mut self, method: &str, params: Value) -> Result<()> {
        match method {
            "item/agentMessage/delta" => {
                if let (Some(thread_id), Some(delta)) =
                    (params["threadId"].as_str(), params["delta"].as_str())
                {
                    self.agent_messages
                        .entry(thread_id.to_owned())
                        .or_default()
                        .push_str(delta);
                }
            }
            "item/completed" => {
                if params["item"]["type"].as_str() == Some("agentMessage")
                    && let (Some(thread_id), Some(text)) =
                        (params["threadId"].as_str(), params["item"]["text"].as_str())
                {
                    self.agent_messages
                        .insert(thread_id.to_owned(), text.to_owned());
                }
            }
            "turn/completed" => {
                let thread_id = required_string(&params, "/threadId", "turn/completed.threadId")?;
                let task = match self.store.get_task_by_thread(&thread_id)? {
                    Some(task) => task,
                    None => return Ok(()),
                };
                let wire_status = params["turn"]["status"].as_str().unwrap_or("failed");
                let (status, fallback) = match wire_status {
                    "completed" => (TaskStatus::Completed, "任务已完成"),
                    "interrupted" => (TaskStatus::Interrupted, "任务已中断"),
                    _ => (TaskStatus::Failed, "任务执行失败"),
                };
                let message = self.agent_messages.remove(&thread_id).unwrap_or_else(|| {
                    params["turn"]["error"]["message"]
                        .as_str()
                        .unwrap_or(fallback)
                        .to_owned()
                });
                self.store.finish_task(&task.id, status, Some(&message))?;
                self.reply(
                    &task.source_message_id,
                    "completed",
                    &format!("任务 {}：{}\n\n{}", task.display_id, status, message),
                    &task.display_id,
                )
                .await;
            }
            "serverRequest/resolved" => {
                if let (Some(thread_id), Some(request_id)) =
                    (params["threadId"].as_str(), params.get("requestId"))
                    && let Some(task) = self.store.get_task_by_thread(thread_id)?
                {
                    self.store
                        .resolve_pending(&task.id, request_id, "resolved_by_server")?;
                    if matches!(
                        task.status,
                        TaskStatus::WaitingApproval | TaskStatus::WaitingInput
                    ) {
                        self.store.set_status(&task.id, TaskStatus::Running)?;
                    }
                }
                info!(params = %params, "App Server 请求已解除等待");
            }
            _ => {}
        }
        Ok(())
    }

    fn owned_task(&self, display_id: &str, sender_id: &str) -> Result<Task> {
        let task = self
            .store
            .get_task(display_id)?
            .ok_or_else(|| anyhow!("未找到任务 {display_id}"))?;
        if task.owner_open_id != sender_id {
            bail!("你不是任务 {} 的所有者", task.display_id);
        }
        Ok(task)
    }

    async fn reply(&mut self, message_id: &str, kind: &str, text: &str, task_id: &str) {
        self.outbound_sequence += 1;
        let key = outbound_key(task_id, kind, self.outbound_sequence);
        if let Err(error) = self.messenger.reply(message_id, text, &key).await {
            error!(%error, message_id, "发送 Lark 回复失败");
        }
    }
}

fn required_string(value: &Value, pointer: &str, label: &str) -> Result<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("App Server 响应缺少 {label}：{value}"))
}

fn approval_response(request: &PendingRequest, accept: bool, session: bool) -> Result<Value> {
    match request.kind {
        PendingRequestKind::CommandApproval | PendingRequestKind::FileApproval => Ok(json!({
            "decision": if accept {
                if session { "acceptForSession" } else { "accept" }
            } else {
                "decline"
            }
        })),
        PendingRequestKind::PermissionsApproval => Ok(json!({
            "permissions": if accept {
                request.params.get("permissions").cloned().unwrap_or_else(|| json!({}))
            } else {
                json!({})
            },
            "scope": if session { "session" } else { "turn" }
        })),
        PendingRequestKind::UserInput => bail!("当前等待的是问题回答，请使用 /answer"),
    }
}

fn format_task_status(task: &Task) -> String {
    let mut text = format!(
        "任务：{}\n项目：{}\n状态：{}\n目录：{}",
        task.display_id, task.project_alias, task.status, task.cwd
    );
    if let Some(final_message) = &task.final_message {
        text.push_str("\n\n最近结果：\n");
        text.push_str(final_message);
    }
    text
}

fn format_pending_request(task: &Task, request: &PendingRequest) -> String {
    match request.kind {
        PendingRequestKind::CommandApproval => format!(
            "任务 {} 请求执行命令\n目录：{}\n原因：{}\n命令：{}\n\n允许：/approve {} once\n拒绝：/deny {}",
            task.display_id,
            request.params["cwd"].as_str().unwrap_or(&task.cwd),
            request.params["reason"].as_str().unwrap_or("未提供"),
            request.params["command"].as_str().unwrap_or("未提供"),
            task.display_id,
            task.display_id,
        ),
        PendingRequestKind::FileApproval => format!(
            "任务 {} 请求修改文件\n原因：{}\n授权根目录：{}\n\n允许：/approve {} once\n拒绝：/deny {}",
            task.display_id,
            request.params["reason"].as_str().unwrap_or("未提供"),
            request.params["grantRoot"].as_str().unwrap_or("未提供"),
            task.display_id,
            task.display_id,
        ),
        PendingRequestKind::PermissionsApproval => format!(
            "任务 {} 请求额外权限\n目录：{}\n原因：{}\n权限：{}\n\n允许：/approve {} once\n拒绝：/deny {}",
            task.display_id,
            request.params["cwd"].as_str().unwrap_or(&task.cwd),
            request.params["reason"].as_str().unwrap_or("未提供"),
            request.params.get("permissions").unwrap_or(&Value::Null),
            task.display_id,
            task.display_id,
        ),
        PendingRequestKind::UserInput => {
            let questions = request.params["questions"]
                .as_array()
                .map(|questions| {
                    questions
                        .iter()
                        .filter_map(|question| question["question"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_else(|| "Codex 需要补充信息".into());
            format!(
                "任务 {} 等待你的回答\n{}\n\n回答：/answer {} <内容>",
                task.display_id, questions, task.display_id
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_approval_never_grants_more_than_requested() {
        let request = PendingRequest {
            rpc_id: json!(1),
            task_id: "task".into(),
            kind: PendingRequestKind::PermissionsApproval,
            params: json!({"permissions":{"network":{"enabled":true}}}),
        };
        assert_eq!(
            approval_response(&request, true, false).unwrap(),
            json!({"permissions":{"network":{"enabled":true}},"scope":"turn"})
        );
        assert_eq!(
            approval_response(&request, false, false).unwrap(),
            json!({"permissions":{},"scope":"turn"})
        );
    }
}
