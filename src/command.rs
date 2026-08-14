use thiserror::Error;

const MAX_PROMPT_CHARS: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundCommand {
    Start {
        project: String,
        prompt: String,
    },
    Status {
        task_id: String,
    },
    Continue {
        task_id: String,
        prompt: String,
    },
    Approve {
        task_id: String,
        session: bool,
    },
    Deny {
        task_id: String,
        reason: Option<String>,
    },
    Answer {
        task_id: String,
        answer: String,
    },
    Cancel {
        task_id: String,
    },
    Help,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ParseCommandError {
    #[error("不是支持的指令；发送 /help 查看用法")]
    Unknown,
    #[error("指令参数不完整；发送 /help 查看用法")]
    MissingArguments,
    #[error("任务内容超过 {MAX_PROMPT_CHARS} 个字符")]
    TooLong,
    #[error("/approve 的方式只能是 once 或 session")]
    InvalidApprovalMode,
}

pub fn parse_command(input: &str) -> Result<InboundCommand, ParseCommandError> {
    let input = input.trim();
    if input == "/help" {
        return Ok(InboundCommand::Help);
    }

    let (verb, rest) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    let rest = rest.trim();
    match verb {
        "/codex" => {
            let (project, prompt) = required_pair(rest)?;
            check_length(prompt)?;
            Ok(InboundCommand::Start {
                project: project.to_owned(),
                prompt: prompt.to_owned(),
            })
        }
        "/status" => Ok(InboundCommand::Status {
            // 状态查询是只读操作；容忍用户复制提示文案时带上的尾部说明。
            task_id: required_first(rest)?.to_owned(),
        }),
        "/continue" => {
            let (task_id, prompt) = required_pair(rest)?;
            check_length(prompt)?;
            Ok(InboundCommand::Continue {
                task_id: task_id.to_owned(),
                prompt: prompt.to_owned(),
            })
        }
        "/approve" => {
            let (task_id, mode) = required_pair(rest)?;
            let session = match mode {
                "once" => false,
                "session" => true,
                _ => return Err(ParseCommandError::InvalidApprovalMode),
            };
            Ok(InboundCommand::Approve {
                task_id: task_id.to_owned(),
                session,
            })
        }
        "/deny" => {
            let (task_id, reason) = optional_pair(rest)?;
            Ok(InboundCommand::Deny {
                task_id: task_id.to_owned(),
                reason: reason.map(str::to_owned),
            })
        }
        "/answer" => {
            let (task_id, answer) = required_pair(rest)?;
            check_length(answer)?;
            Ok(InboundCommand::Answer {
                task_id: task_id.to_owned(),
                answer: answer.to_owned(),
            })
        }
        "/cancel" => Ok(InboundCommand::Cancel {
            task_id: required_one(rest)?.to_owned(),
        }),
        _ => Err(ParseCommandError::Unknown),
    }
}

fn required_one(input: &str) -> Result<&str, ParseCommandError> {
    if input.is_empty() || input.contains(char::is_whitespace) {
        return Err(ParseCommandError::MissingArguments);
    }
    Ok(input)
}

fn required_first(input: &str) -> Result<&str, ParseCommandError> {
    input
        .split_whitespace()
        .next()
        .ok_or(ParseCommandError::MissingArguments)
}

fn required_pair(input: &str) -> Result<(&str, &str), ParseCommandError> {
    let (first, second) = input
        .split_once(char::is_whitespace)
        .ok_or(ParseCommandError::MissingArguments)?;
    let second = second.trim();
    if first.is_empty() || second.is_empty() {
        return Err(ParseCommandError::MissingArguments);
    }
    Ok((first, second))
}

fn optional_pair(input: &str) -> Result<(&str, Option<&str>), ParseCommandError> {
    if input.is_empty() {
        return Err(ParseCommandError::MissingArguments);
    }
    match input.split_once(char::is_whitespace) {
        Some((first, second)) => Ok((first, Some(second.trim()).filter(|value| !value.is_empty()))),
        None => Ok((input, None)),
    }
}

fn check_length(value: &str) -> Result<(), ParseCommandError> {
    if value.chars().count() > MAX_PROMPT_CHARS {
        return Err(ParseCommandError::TooLong);
    }
    Ok(())
}

pub const HELP_TEXT: &str = "支持的指令：\n/codex <项目> <需求>\n/status <任务ID>\n/continue <任务ID> <补充指令>\n/approve <任务ID> once\n/deny <任务ID> [原因]\n/answer <任务ID> <回答>\n/cancel <任务ID>";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_start_with_multiline_prompt() {
        assert_eq!(
            parse_command(" /codex thanos 修复金额显示\n并运行测试 ").unwrap(),
            InboundCommand::Start {
                project: "thanos".into(),
                prompt: "修复金额显示\n并运行测试".into(),
            }
        );
    }

    #[test]
    fn parses_approval_modes() {
        assert_eq!(
            parse_command("/approve LC-123 once").unwrap(),
            InboundCommand::Approve {
                task_id: "LC-123".into(),
                session: false,
            }
        );
        assert_eq!(
            parse_command("/approve LC-123 session").unwrap(),
            InboundCommand::Approve {
                task_id: "LC-123".into(),
                session: true,
            }
        );
    }

    #[test]
    fn rejects_free_text_and_missing_arguments() {
        assert_eq!(parse_command("hello"), Err(ParseCommandError::Unknown));
        assert_eq!(
            parse_command("/codex thanos"),
            Err(ParseCommandError::MissingArguments)
        );
        assert_eq!(
            parse_command("/status LC-123 查询状态").unwrap(),
            InboundCommand::Status {
                task_id: "LC-123".into(),
            }
        );
        assert_eq!(
            parse_command("/status"),
            Err(ParseCommandError::MissingArguments)
        );
    }
}
