use std::collections::{HashMap, HashSet};

use uuid::Uuid;
use warp_multi_agent_api as api;
use warp_multi_agent_api::message::tool_call::Tool;
use warp_multi_agent_api::message::tool_call_result::Result as ToolResult;
use warp_multi_agent_api::message::{Message, ToolCallResult};

use super::{AIAgentExchange, AIAgentOutputStatus, FinishedAIAgentOutput, MessageId};
use crate::ai::agent::{AIAgentOutput, CancellationReason, RenderableAIError, Shared};
use crate::persistence::model::{LocalAgentConversationData, LocalAgentTurnOutcome};

const INTERRUPTED: &str =
    "This turn was interrupted. The outcome of tools without a reported result is unknown.";
const UNKNOWN_TOOL_RESULT: &str = "Pi stopped before reporting a result. The outcome is unknown.";

pub(super) fn restore_unknown_tool_results(
    task: &mut api::Task,
    history: &LocalAgentConversationData,
) {
    let reported_results: HashSet<_> = task
        .messages
        .iter()
        .filter_map(|message| match message.message.as_ref()? {
            Message::ToolCallResult(result) => {
                Some((message.request_id.as_str(), result.tool_call_id.as_str()))
            }
            _ => None,
        })
        .collect();
    let results: Vec<_> = task
        .messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            let Message::ToolCall(call) = message.message.as_ref()? else {
                return None;
            };
            if !matches!(
                history.turns.get(&message.request_id),
                Some(LocalAgentTurnOutcome::Running)
            ) || reported_results
                .contains(&(message.request_id.as_str(), call.tool_call_id.as_str()))
            {
                return None;
            }

            let result = match call.tool.as_ref()? {
                Tool::ReadFiles(_) => ToolResult::ReadFiles(api::ReadFilesResult {
                    result: Some(api::read_files_result::Result::Error(
                        api::read_files_result::Error {
                            message: UNKNOWN_TOOL_RESULT.to_owned(),
                        },
                    )),
                }),
                Tool::CallMcpTool(_) => ToolResult::CallMcpTool(api::CallMcpToolResult {
                    result: Some(api::call_mcp_tool_result::Result::Error(
                        api::call_mcp_tool_result::Error {
                            message: UNKNOWN_TOOL_RESULT.to_owned(),
                        },
                    )),
                }),
                _ => return None,
            };
            Some((
                index + 1,
                api::Message {
                    id: Uuid::new_v4().to_string(),
                    task_id: message.task_id.clone(),
                    request_id: message.request_id.clone(),
                    timestamp: message.timestamp,
                    message: Some(Message::ToolCallResult(ToolCallResult {
                        tool_call_id: call.tool_call_id.clone(),
                        context: None,
                        result: Some(result),
                    })),
                    ..Default::default()
                },
            ))
        })
        .collect();
    for (index, result) in results.into_iter().rev() {
        task.messages.insert(index, result);
    }
}

pub(super) fn restore_exchange_outcomes(
    task: &api::Task,
    exchanges: &mut [AIAgentExchange],
    history: &LocalAgentConversationData,
) {
    let outcomes_by_message: HashMap<_, _> = task
        .messages
        .iter()
        .filter_map(|message| {
            Some((
                MessageId::new(message.id.clone()),
                history.turns.get(&message.request_id)?,
            ))
        })
        .collect();
    for exchange in exchanges {
        exchange
            .working_directory
            .clone_from(&history.working_directory);
        let Some(outcome) = exchange
            .added_message_ids
            .iter()
            .find_map(|id| outcomes_by_message.get(id))
        else {
            continue;
        };
        let output = exchange.output_status.output().cloned();
        let finished_output = match outcome {
            LocalAgentTurnOutcome::Running => FinishedAIAgentOutput::Error {
                output,
                error: RenderableAIError::AgentStreamFailure {
                    error_message: INTERRUPTED.to_owned(),
                },
            },
            LocalAgentTurnOutcome::Failed(message) => FinishedAIAgentOutput::Error {
                output,
                error: RenderableAIError::AgentStreamFailure {
                    error_message: message.clone(),
                },
            },
            LocalAgentTurnOutcome::Completed => FinishedAIAgentOutput::Success {
                output: output.unwrap_or_else(|| Shared::new(AIAgentOutput::default())),
            },
            LocalAgentTurnOutcome::Stopped => FinishedAIAgentOutput::Cancelled {
                output,
                reason: CancellationReason::ManuallyCancelled,
            },
        };
        exchange.output_status = AIAgentOutputStatus::Finished { finished_output };
    }
}
