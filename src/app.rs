use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    command::{HELP_TEXT, InboundCommand, parse_command},
    config::ResolvedConfig,
    lark::{LarkCardActionEvent, LarkMessageEvent, LarkMessenger, outbound_key},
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
    approval_tokens: HashMap<String, String>,
    interactive_cards_enabled: bool,
}

impl Agent {
    pub fn new(
        config: ResolvedConfig,
        store: Store,
        rpc: Arc<RpcClient>,
        messenger: LarkMessenger,
    ) -> Self {
        let interactive_cards_enabled = config.raw.lark.interactive_cards;
        Self {
            config,
            store,
            rpc,
            messenger,
            outbound_sequence: 0,
            agent_messages: HashMap::new(),
            loaded_threads: HashSet::new(),
            approval_tokens: HashMap::new(),
            interactive_cards_enabled,
        }
    }

    pub fn set_interactive_cards_enabled(&mut self, enabled: bool) {
        self.interactive_cards_enabled = enabled;
    }

    pub async fn recover_tasks(&mut self) -> Result<usize> {
        let tasks = self.store.list_recovery_tasks()?;
        let mut recovered = 0;
        for task in tasks {
            match self.recover_task(&task).await {
                Ok(()) => recovered += 1,
                Err(error) => {
                    error!(%error, task_id = task.display_id, "恢复任务失败");
                    self.store.finish_task(
                        &task.id,
                        TaskStatus::Failed,
                        Some(&format!("自动恢复失败：{error}")),
                    )?;
                    self.reply(
                        &task.source_message_id,
                        "recovery-failed",
                        &format!(
                            "任务 {} 自动恢复失败：{}\n可使用 /continue {} 重新继续",
                            task.display_id, error, task.display_id
                        ),
                        &task.display_id,
                    )
                    .await;
                }
            }
        }
        Ok(recovered)
    }

    async fn recover_task(&mut self, task: &Task) -> Result<()> {
        let configured_cwd = self
            .config
            .projects
            .get(&task.project_alias)
            .context("任务项目已不在当前白名单")?;
        if configured_cwd.to_string_lossy() != task.cwd {
            bail!("任务目录与当前项目白名单不一致");
        }
        let thread_id = task
            .thread_id
            .as_deref()
            .context("任务在创建 Codex thread 前中断，无法确认是否产生副作用")?;

        let snapshot = self
            .rpc
            .request(
                "thread/read",
                json!({"threadId": thread_id, "includeTurns": true}),
            )
            .await?;
        if let Some(message) = recovered_completion(&snapshot, task.turn_id.as_deref()) {
            self.store
                .finish_task(&task.id, TaskStatus::Completed, Some(&message))?;
            self.reply(
                &task.source_message_id,
                "recovered-completed",
                &format!(
                    "任务 {} 在 Agent 重启前已完成，已恢复结果：\n\n{}",
                    task.display_id, message
                ),
                &task.display_id,
            )
            .await;
            return Ok(());
        }

        self.rpc
            .request("thread/resume", json!({"threadId": thread_id}))
            .await?;
        self.loaded_threads.insert(thread_id.to_owned());
        self.store.expire_pending_for_task(&task.id)?;

        if let Some(turn_id) = task.turn_id.as_deref() {
            let _ = self
                .rpc
                .request(
                    "turn/interrupt",
                    json!({"threadId": thread_id, "turnId": turn_id}),
                )
                .await;
        }
        let recovery_prompt = if task.turn_id.is_some() {
            "上一次执行因本地 Agent 重启而中断。请基于当前对话和工作区状态继续完成原任务；先检查已有改动，避免重复有副作用的操作，然后完成剩余工作并运行必要验证。"
        } else {
            &task.prompt
        };
        let result = self
            .rpc
            .request(
                "turn/start",
                json!({
                    "threadId": thread_id,
                    "input": [{"type":"text", "text": recovery_prompt}],
                    "clientUserMessageId": format!("recovery-{}", Uuid::new_v4()),
                }),
            )
            .await?;
        let turn_id = required_string(&result, "/turn/id", "turn/start.turn.id")?;
        self.store
            .set_turn_and_status(&task.id, Some(&turn_id), TaskStatus::Running)?;
        self.reply(
            &task.source_message_id,
            "recovered",
            &format!("任务 {} 已在原 Codex thread 中自动恢复", task.display_id),
            &task.display_id,
        )
        .await;
        Ok(())
    }

    pub fn active_task_count(&self) -> Result<usize> {
        self.store.active_count()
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

    pub async fn handle_card_action(&mut self, event: LarkCardActionEvent) -> Result<()> {
        if event.action_tag != "button"
            || !self
                .config
                .raw
                .lark
                .allowed_user_ids
                .iter()
                .any(|id| id == &event.operator_id)
        {
            return Ok(());
        }
        if !self
            .store
            .mark_message_consumed(&event.event_id, &event.operator_id)?
        {
            info!(event_id = event.event_id, "忽略重复卡片回调");
            return Ok(());
        }
        let action: ApprovalCardAction =
            serde_json::from_str(&event.action_value).context("审批卡片 action_value 无效")?;
        let synthetic_event = LarkMessageEvent {
            message_id: event.message_id.clone(),
            sender_id: event.operator_id,
            sender_type: "user".into(),
            chat_id: event.chat_id,
            chat_type: "p2p".into(),
            message_type: "interactive".into(),
            content: String::new(),
            reply_to: None,
        };
        let binding = action
            .request_id
            .as_ref()
            .zip(action.request_token.as_deref());
        let result = match (action.action.as_str(), binding) {
            (_, None) => Err(anyhow!("该审批卡片版本过旧或缺少请求绑定，请使用最新卡片")),
            ("approve", Some((request_id, request_token))) => {
                self.resolve_approval(
                    &synthetic_event,
                    &action.task_id,
                    true,
                    action.session,
                    Some((request_id, request_token)),
                )
                .await
            }
            ("deny", Some((request_id, request_token))) => {
                self.resolve_approval(
                    &synthetic_event,
                    &action.task_id,
                    false,
                    false,
                    Some((request_id, request_token)),
                )
                .await
            }
            _ => Err(anyhow!("不支持的审批卡片动作")),
        };
        if let Err(error) = result {
            self.reply(
                &event.message_id,
                "card-action-failed",
                &format!("卡片操作失败：{error}"),
                &action.task_id,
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
                self.resolve_approval(event, &task_id, true, session, None)
                    .await
            }
            InboundCommand::Deny { task_id, reason } => {
                self.resolve_approval(event, &task_id, false, false, None)
                    .await?;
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
                "任务 {} 已启动\n项目：{}\n目录：{}\n查询状态请发送：\n/status {}",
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
        expected_binding: Option<(&Value, &str)>,
    ) -> Result<()> {
        let task = self.owned_task(display_id, &event.sender_id)?;
        if session && !self.config.raw.runtime.allow_session_approval {
            bail!("当前配置禁止 session 级授权，请使用 once");
        }
        let pending = match expected_binding {
            Some((request_id, request_token)) => {
                let pending = self
                    .store
                    .get_pending(&task.id, request_id)?
                    .context("该审批请求已处理、已过期或不属于当前任务")?;
                if !approval_token_matches(
                    &self.approval_tokens,
                    &task.id,
                    request_id,
                    request_token,
                )? {
                    bail!("审批卡片与当前请求不匹配或已失效");
                }
                pending
            }
            None => self
                .store
                .next_pending(&task.id)?
                .context("任务当前没有等待处理的请求")?,
        };
        let result = approval_response(&pending, accept, session)?;
        self.rpc.respond(pending.rpc_id.clone(), result).await?;
        self.store.resolve_pending(
            &task.id,
            &pending.rpc_id,
            if accept { "accepted" } else { "declined" },
        )?;
        self.approval_tokens
            .remove(&approval_request_key(&task.id, &pending.rpc_id)?);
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
        self.approval_tokens
            .remove(&approval_request_key(&task.id, &pending.rpc_id)?);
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
            self.approval_tokens
                .remove(&approval_request_key(&task.id, &pending.rpc_id)?);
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
        let request_token = Uuid::new_v4().to_string();
        self.approval_tokens.insert(
            approval_request_key(&task.id, &request.rpc_id)?,
            request_token.clone(),
        );
        self.store.set_status(
            &task.id,
            if kind == PendingRequestKind::UserInput {
                TaskStatus::WaitingInput
            } else {
                TaskStatus::WaitingApproval
            },
        )?;
        let text = format_pending_request(&task, &request);
        if kind == PendingRequestKind::UserInput || !self.interactive_cards_enabled {
            self.reply(&task.source_message_id, "pending", &text, &task.display_id)
                .await;
        } else {
            self.reply_approval_card(&task, &request, &request_token, &text)
                .await;
        }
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
                    self.approval_tokens
                        .remove(&approval_request_key(&task.id, request_id)?);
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

    async fn reply_approval_card(
        &mut self,
        task: &Task,
        request: &PendingRequest,
        request_token: &str,
        fallback_text: &str,
    ) {
        self.outbound_sequence += 1;
        let key = outbound_key(&task.display_id, "approval-card", self.outbound_sequence);
        let card = approval_card(
            task,
            request,
            request_token,
            self.config.raw.runtime.allow_session_approval,
        );
        if let Err(error) = self
            .messenger
            .reply_card(&task.source_message_id, &card, &key)
            .await
        {
            warn!(%error, task_id = task.display_id, "发送审批卡片失败，降级为文本");
            self.reply(
                &task.source_message_id,
                "pending-fallback",
                fallback_text,
                &task.display_id,
            )
            .await;
        }
    }
}

#[derive(Debug, Deserialize)]
struct ApprovalCardAction {
    action: String,
    task_id: String,
    #[serde(default)]
    request_id: Option<Value>,
    #[serde(default)]
    request_token: Option<String>,
    #[serde(default)]
    session: bool,
}

fn required_string(value: &Value, pointer: &str, label: &str) -> Result<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("App Server 响应缺少 {label}：{value}"))
}

fn recovered_completion(snapshot: &Value, expected_turn_id: Option<&str>) -> Option<String> {
    let turns = snapshot.pointer("/thread/turns")?.as_array()?;
    let turn = match expected_turn_id {
        Some(expected) => turns
            .iter()
            .find(|turn| turn["id"].as_str() == Some(expected))?,
        None => turns.last()?,
    };
    if turn["status"].as_str() != Some("completed") {
        return None;
    }
    turn["items"]
        .as_array()?
        .iter()
        .rev()
        .find(|item| item["type"].as_str() == Some("agentMessage"))?
        .get("text")?
        .as_str()
        .map(str::to_owned)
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

fn approval_card(
    task: &Task,
    request: &PendingRequest,
    request_token: &str,
    allow_session: bool,
) -> Value {
    let detail = escape_card_markdown(&approval_card_detail(task, request));
    let callback = |action: &str, session: bool| {
        json!({
            "type": "callback",
            "value": {
                "action": action,
                "task_id": task.display_id,
                "request_id": request.rpc_id,
                "request_token": request_token,
                "session": session
            }
        })
    };
    let mut columns = vec![json!({
        "tag": "column",
        "width": "weighted",
        "weight": 1,
        "elements": [{
            "tag": "button",
            "text": {"tag":"plain_text", "content":"允许一次"},
            "type": "primary_filled",
            "width": "fill",
            "behaviors": [callback("approve", false)]
        }]
    })];
    if allow_session {
        columns.push(json!({
            "tag": "column",
            "width": "weighted",
            "weight": 1,
            "elements": [{
                "tag": "button",
                "text": {"tag":"plain_text", "content":"本会话允许"},
                "type": "default",
                "width": "fill",
                "behaviors": [callback("approve", true)]
            }]
        }));
    }
    columns.push(json!({
        "tag": "column",
        "width": "weighted",
        "weight": 1,
        "elements": [{
            "tag": "button",
            "text": {"tag":"plain_text", "content":"拒绝"},
            "type": "danger",
            "width": "fill",
            "behaviors": [callback("deny", false)],
            "confirm": {
                "title": {"tag":"plain_text", "content":"确认拒绝"},
                "text": {"tag":"plain_text", "content":"Codex 将不会执行这项操作。"}
            }
        }]
    }));
    json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "width_mode": "default",
            "enable_forward": false,
            "summary": {"content": format!("任务 {} 等待审批", task.display_id)}
        },
        "header": {
            "title": {"tag":"plain_text", "content":"Codex 操作审批"},
            "subtitle": {"tag":"plain_text", "content": format!("{} · {}", task.display_id, task.project_alias)},
            "template": "default",
            "icon": {"tag":"standard_icon", "token":"approval_colorful"},
            "text_tag_list": [{
                "tag":"text_tag",
                "text":{"tag":"plain_text", "content":"待处理"},
                "color":"yellow"
            }]
        },
        "body": {
            "direction":"vertical",
            "padding":"12px 12px 20px 12px",
            "vertical_spacing":"12px",
            "elements":[
                {
                    "tag":"column_set",
                    "flex_mode":"none",
                    "columns":[{
                        "tag":"column",
                        "width":"weighted",
                        "weight":1,
                        "background_style":"grey-50",
                        "padding":"12px",
                        "vertical_spacing":"4px",
                        "elements":[{
                            "tag":"markdown",
                            "content": format!("**请确认以下操作**\n{}", detail)
                        }]
                    }]
                },
                {
                    "tag":"column_set",
                    "flex_mode":"none",
                    "horizontal_spacing":"8px",
                    "columns": columns
                }
            ]
        }
    })
}

fn approval_card_detail(task: &Task, request: &PendingRequest) -> String {
    match request.kind {
        PendingRequestKind::CommandApproval => format!(
            "类型：执行命令\n目录：{}\n原因：{}\n命令：{}",
            request.params["cwd"].as_str().unwrap_or(&task.cwd),
            request.params["reason"].as_str().unwrap_or("未提供"),
            request.params["command"].as_str().unwrap_or("未提供")
        ),
        PendingRequestKind::FileApproval => format!(
            "类型：修改文件\n原因：{}\n授权根目录：{}",
            request.params["reason"].as_str().unwrap_or("未提供"),
            request.params["grantRoot"].as_str().unwrap_or("未提供")
        ),
        PendingRequestKind::PermissionsApproval => format!(
            "类型：额外权限\n目录：{}\n原因：{}\n权限：{}",
            request.params["cwd"].as_str().unwrap_or(&task.cwd),
            request.params["reason"].as_str().unwrap_or("未提供"),
            request.params.get("permissions").unwrap_or(&Value::Null)
        ),
        PendingRequestKind::UserInput => "类型：问题回答".into(),
    }
}

fn escape_card_markdown(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '&' => "&amp;".to_owned(),
            '<' => "&#60;".to_owned(),
            '>' => "&#62;".to_owned(),
            '*' => "&#42;".to_owned(),
            '~' => "&#126;".to_owned(),
            '[' => "&#91;".to_owned(),
            ']' => "&#93;".to_owned(),
            '(' => "&#40;".to_owned(),
            ')' => "&#41;".to_owned(),
            '#' => "&#35;".to_owned(),
            '_' => "&#95;".to_owned(),
            _ => character.to_string(),
        })
        .collect()
}

fn approval_request_key(task_id: &str, rpc_id: &Value) -> Result<String> {
    Ok(format!("{task_id}:{}", serde_json::to_string(rpc_id)?))
}

fn approval_token_matches(
    tokens: &HashMap<String, String>,
    task_id: &str,
    rpc_id: &Value,
    provided_token: &str,
) -> Result<bool> {
    let key = approval_request_key(task_id, rpc_id)?;
    Ok(tokens.get(&key).map(String::as_str) == Some(provided_token))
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

    #[test]
    fn recovers_final_message_from_completed_turn() {
        let snapshot = json!({"thread":{"turns":[
            {"id":"turn-1","status":"completed","items":[
                {"type":"agentMessage","text":"done"}
            ]}
        ]}});
        assert_eq!(
            recovered_completion(&snapshot, Some("turn-1")).as_deref(),
            Some("done")
        );
        assert!(recovered_completion(&snapshot, Some("missing")).is_none());

        let running = json!({"thread":{"turns":[
            {"id":"turn-1","status":"inProgress","items":[]}
        ]}});
        assert!(recovered_completion(&running, Some("turn-1")).is_none());
    }

    #[test]
    fn approval_card_contains_scoped_callback_actions() {
        let task = Task {
            id: "task-1".into(),
            display_id: "LC-ABC123".into(),
            owner_open_id: "ou_owner".into(),
            source_message_id: "om_source".into(),
            chat_id: "oc_chat".into(),
            project_alias: "demo".into(),
            cwd: "/tmp/demo".into(),
            thread_id: Some("thread-1".into()),
            turn_id: Some("turn-1".into()),
            status: TaskStatus::WaitingApproval,
            prompt: "work".into(),
            final_message: None,
        };
        let request = PendingRequest {
            rpc_id: json!(1),
            task_id: task.id.clone(),
            kind: PendingRequestKind::CommandApproval,
            params: json!({"command":"echo *", "cwd":"/tmp/demo"}),
        };
        let card = approval_card(&task, &request, "token-1", true);
        assert_eq!(card["schema"], "2.0");
        let buttons = card.pointer("/body/elements/1/columns").unwrap();
        assert_eq!(buttons.as_array().unwrap().len(), 3);
        assert_eq!(
            buttons[0]["elements"][0]["behaviors"][0]["value"]["task_id"],
            "LC-ABC123"
        );
        assert_eq!(
            buttons[0]["elements"][0]["behaviors"][0]["value"]["request_id"],
            json!(1)
        );
        assert_eq!(
            buttons[0]["elements"][0]["behaviors"][0]["value"]["request_token"],
            "token-1"
        );
        let content = card
            .pointer("/body/elements/0/columns/0/elements/0/content")
            .unwrap()
            .as_str()
            .unwrap();
        assert!(content.contains("echo &#42;"));
    }

    #[test]
    fn approval_token_is_bound_to_task_and_rpc_request() {
        let mut tokens = HashMap::new();
        tokens.insert(
            approval_request_key("task-1", &json!(7)).unwrap(),
            "token-1".into(),
        );

        assert!(approval_token_matches(&tokens, "task-1", &json!(7), "token-1").unwrap());
        assert!(!approval_token_matches(&tokens, "task-1", &json!(7), "old-token").unwrap());
        assert!(!approval_token_matches(&tokens, "task-1", &json!(8), "token-1").unwrap());
        assert!(!approval_token_matches(&tokens, "task-2", &json!(7), "token-1").unwrap());
    }
}
