use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use chrono::Local;
use futures::channel::oneshot;
use prost_types::{FieldMask, Timestamp};
use uuid::Uuid;
use warp_multi_agent_api::client_action::{
    Action, AddMessagesToTask, AppendToMessageContent, CreateTask,
};
use warp_multi_agent_api::message::{AgentOutput, Message as MessageKind, UserQuery};
use warp_multi_agent_api::response_event::{self, ClientActions, StreamFinished, stream_finished};
use warp_multi_agent_api::{ClientAction, Message, ResponseEvent, Task};
use warpui::{ModelContext, SingletonEntity as _};

use super::external_harness::ExternalHarnessTurn;
use super::{BlocklistAIController, BlocklistAIControllerEvent, RequestInput};
use crate::ai::agent::conversation::AIConversationId;
use crate::ai::agent::{CancellationReason, RenderableAIError};
use crate::ai::blocklist::BlocklistAIHistoryModel;
use crate::ai::llms::LLMId;
use crate::ai::local_agent::{ExecutionBinding, ModelConfig, Pi, PiEvent, Problem};
use crate::persistence::model::LocalAgentTurnOutcome;

const HISTORY_COMMIT_TIMEOUT: Duration = Duration::from_secs(12);

pub(super) struct LocalAgentSession {
    binding: Result<ExecutionBinding, Problem>,
    config: Option<ModelConfig>,
    pi: Option<Box<Pi>>,
    turn: Option<LocalAgentTurn>,
}

struct LocalAgentTurn {
    harness: ExternalHarnessTurn,
    task_id: String,
    output_messages: HashMap<u64, String>,
    cancel: Option<oneshot::Sender<()>>,
    cancellation_reason: CancellationReason,
}

enum TurnResult {
    Completed(Box<Pi>),
    Failed {
        problem: Problem,
        retry_prompt: bool,
    },
    Stopped,
}

impl BlocklistAIController {
    pub(crate) fn bind_local_agent_conversation(
        &mut self,
        id: AIConversationId,
        ctx: &mut ModelContext<Self>,
    ) {
        if self.local_agent_sessions.contains_key(&id) {
            return;
        }
        let binding = ExecutionBinding::capture(
            &self.terminal_model.lock(),
            self.active_session.as_ref(ctx),
            ctx,
        );
        BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
            if let Some(conversation) = history.conversation_mut(&id) {
                let record = conversation.local_agent_history_mut();
                if let Ok(binding) = &binding {
                    record.binding = serde_json::to_value(binding).ok();
                    record.working_directory = Some(binding.cwd().into_owned());
                }
            }
        });
        self.local_agent_sessions
            .insert(id, LocalAgentSession::new(binding));
    }

    pub(super) fn send_local_agent_query(
        &mut self,
        query: String,
        id: AIConversationId,
        ctx: &mut ModelContext<Self>,
    ) -> bool {
        if query.trim().is_empty() {
            return false;
        }
        let Some(conversation) = BlocklistAIHistoryModel::as_ref(ctx).conversation(&id) else {
            return false;
        };
        let empty_conversation = conversation.exchange_count() == 0;
        let root_task = conversation.get_root_task_id().clone();
        let pi_session_id = conversation
            .local_agent_history()
            .and_then(|record| record.pi_session_id.clone());
        if !self.local_agent_sessions.contains_key(&id) {
            if conversation.driver().is_local_agent() {
                let binding = conversation
                    .local_agent_history()
                    .and_then(|record| record.binding.clone())
                    .and_then(|binding| serde_json::from_value(binding).ok())
                    .ok_or(Problem::OriginalEnvironmentUnavailable);
                self.local_agent_sessions
                    .insert(id, LocalAgentSession::new(binding));
            } else if empty_conversation {
                self.bind_local_agent_conversation(id, ctx);
            } else {
                return false;
            }
        }
        let session = self
            .local_agent_sessions
            .get_mut(&id)
            .expect("session was bound");
        if session.turn.is_some() {
            return false;
        }
        let environment = session.binding.as_ref().map(ExecutionBinding::environment);
        let config = match (&session.config, &environment) {
            (Some(config), _) => Ok(config.clone()),
            (None, Ok(environment)) => ModelConfig::load(environment),
            (None, Err(problem)) => Err((*problem).clone()),
        };
        if let Ok(config) = &config {
            session.config = Some(config.clone());
        }
        let model = config
            .as_ref()
            .map_or("Local model", |config| config.model.as_str());
        let model_id = LLMId::from(model);
        let working_directory = session
            .binding
            .as_ref()
            .ok()
            .map(|binding| binding.cwd().into_owned());
        let mut pi = session.pi.take();
        let binding = session.binding.clone();
        let startup = if pi.is_none() {
            binding
                .and_then(|binding| {
                    let config = config?;
                    let authorization = config.authorization(&binding.environment(), ctx)?;
                    Ok((binding, config, authorization))
                })
                .map(Some)
        } else {
            Ok(None)
        };
        let request = RequestInput {
            conversation_id: id,
            input_messages: vec![(root_task.clone(), Vec::new())],
            working_directory,
            model_id: model_id.clone(),
            coding_model_id: model_id.clone(),
            cli_agent_model_id: model_id.clone(),
            computer_use_model_id: model_id.clone(),
            shared_session_response_initiator: None,
            request_start_ts: Local::now(),
            supported_tools_override: None,
        };
        let Ok(harness) = self.begin_harness_turn(id, None, Some(request), ctx) else {
            if let Some(session) = self.local_agent_sessions.get_mut(&id) {
                session.pi = pi;
            }
            return false;
        };
        let (cancel, cancelled) = oneshot::channel();
        let turn = LocalAgentTurn {
            harness,
            task_id: root_task.to_string(),
            output_messages: HashMap::new(),
            cancel: Some(cancel),
            cancellation_reason: CancellationReason::ManuallyCancelled,
        };
        let mut actions = Vec::with_capacity(2);
        if empty_conversation {
            actions.push(Action::CreateTask(CreateTask {
                task: Some(Task {
                    id: turn.task_id.clone(),
                    ..Default::default()
                }),
            }));
        }
        actions.push(
            turn.add_message(turn.new_message(MessageKind::UserQuery(UserQuery {
                query: query.clone(),
                ..Default::default()
            }))),
        );
        let stream_id = turn.harness.stream_id.clone();
        let request_id = turn.harness.request_id.clone();
        Self::set_local_agent_turn_outcome(id, request_id, LocalAgentTurnOutcome::Running, ctx);
        self.apply_external_harness_event(&stream_id, client_actions(actions), ctx);
        self.persist_local_agent_transcript(id, ctx);
        self.local_agent_sessions
            .get_mut(&id)
            .expect("session was bound")
            .turn = Some(turn);
        ctx.emit(BlocklistAIControllerEvent::SentRequest {
            contains_user_query: true,
            is_queued_prompt: false,
            model_id,
            stream_id,
        });

        let spawner = ctx.spawner();
        let submitted_prompt = query.clone();
        ctx.spawn(
            async move {
                let run = async {
                    if let Some((binding, config, authorization)) = startup.map_err(|problem| (problem, true))? {
                        pi = Some(Box::new(Pi::start(binding, id.to_string(), pi_session_id, config, authorization).await
                            .map_err(|problem| (problem, true))?));
                    }
                    let pi = pi.as_mut().expect("Pi is ready");
                    let session_id = pi.session_id().to_string();
                    let committed = spawner.spawn(move |controller, ctx| {
                        controller.commit_local_agent_prompt(id, &session_id, ctx)
                    }).await.map_err(|_| (Problem::HistoryUnavailable, true))?
                        .map_err(|problem| (problem, true))?;
                    if let Some(committed) = committed
                        && !matches!(tokio::time::timeout(HISTORY_COMMIT_TIMEOUT, committed).await, Ok(Ok(true)))
                    {
                        return Err((Problem::HistoryUnavailable, true));
                    }
                    pi.prompt(query, move |event| {
                        let spawner = spawner.clone();
                        async move {
                            spawner.spawn(move |controller, ctx| controller.apply_pi_event(id, event, ctx))
                                .await.map_err(|_| Problem::PiInterrupted)
                        }
                    }).await.map_err(|problem| (problem, false))
                };
                tokio::select! {
                    biased;
                    _ = cancelled => {
                        if let Some(pi) = pi
                            && !pi.stop().await
                        {
                            return TurnResult::Failed { problem: Problem::StopUnconfirmed, retry_prompt: false };
                        }
                        TurnResult::Stopped
                    }
                    result = run => match result {
                        Ok(()) => TurnResult::Completed(pi.expect("Pi completed the turn")),
                        Err((problem, retry_prompt)) => TurnResult::Failed { problem, retry_prompt },
                    },
                }
            },
            move |controller, result, ctx| controller.finish_local_agent_turn(id, submitted_prompt, result, ctx),
        );
        true
    }

    pub(super) fn cancel_local_agent(
        &mut self,
        id: AIConversationId,
        reason: CancellationReason,
    ) -> bool {
        let Some(session) = self.local_agent_sessions.get_mut(&id) else {
            return false;
        };
        if let Some(turn) = session.turn.as_mut()
            && let Some(cancel) = turn.cancel.take()
        {
            turn.cancellation_reason = reason;
            let _ = cancel.send(());
        }
        true
    }

    fn apply_pi_event(
        &mut self,
        id: AIConversationId,
        event: PiEvent,
        ctx: &mut ModelContext<Self>,
    ) {
        let Some(turn) = self
            .local_agent_sessions
            .get_mut(&id)
            .and_then(|session| session.turn.as_mut())
        else {
            return;
        };
        let action = match event {
            PiEvent::Text { block, delta } => turn.text_delta(block, delta),
            PiEvent::AssistantMessageEnded => {
                turn.output_messages.clear();
                self.persist_local_agent_transcript(id, ctx);
                return;
            }
        };
        let stream_id = turn.harness.stream_id.clone();
        self.apply_external_harness_event(&stream_id, client_actions([action]), ctx);
    }

    fn finish_local_agent_turn(
        &mut self,
        id: AIConversationId,
        submitted_prompt: String,
        result: TurnResult,
        ctx: &mut ModelContext<Self>,
    ) {
        let Some(session) = self.local_agent_sessions.get_mut(&id) else {
            return;
        };
        let Some(turn) = session.turn.take() else {
            return;
        };
        let stream_id = turn.harness.stream_id;
        let outcome = match &result {
            TurnResult::Completed(_) => LocalAgentTurnOutcome::Completed,
            TurnResult::Failed { problem, .. } => LocalAgentTurnOutcome::Failed(problem.to_string()),
            TurnResult::Stopped => LocalAgentTurnOutcome::Stopped,
        };
        let terminal_surface_id = self.terminal_surface_id;
        Self::set_local_agent_turn_outcome(id, turn.harness.request_id, outcome, ctx);
        match result {
            TurnResult::Completed(pi) => {
                session.pi = Some(pi);
                let finished = StreamFinished {
                    reason: Some(stream_finished::Reason::Done(stream_finished::Done {})),
                    ..Default::default()
                };
                self.apply_external_harness_event(
                    &stream_id,
                    ResponseEvent {
                        r#type: Some(response_event::Type::Finished(finished)),
                    },
                    ctx,
                );
            }
            TurnResult::Failed {
                problem,
                retry_prompt,
            } => {
                let error = RenderableAIError::AgentStreamFailure {
                    error_message: problem.to_string(),
                };
                BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                    history.mark_response_stream_completed_with_error(
                        error,
                        false,
                        &stream_id,
                        id,
                        terminal_surface_id,
                        ctx,
                    );
                });
                if retry_prompt {
                    ctx.emit(BlocklistAIControllerEvent::LocalAgentRetryPrompt {
                        conversation_id: id,
                        prompt: submitted_prompt,
                    });
                }
            }
            TurnResult::Stopped => {
                self.cancel_external_harness_turn(&stream_id, turn.cancellation_reason, ctx);
            }
        }
    }

    fn set_local_agent_turn_outcome(
        id: AIConversationId,
        request_id: String,
        outcome: LocalAgentTurnOutcome,
        ctx: &mut ModelContext<Self>,
    ) {
        BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
            if let Some(conversation) = history.conversation_mut(&id) {
                conversation
                    .local_agent_history_mut()
                    .turns
                    .insert(request_id, outcome);
            }
        });
    }

    fn persist_local_agent_transcript(&self, id: AIConversationId, ctx: &mut ModelContext<Self>) {
        BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
            if let Some(conversation) = history.conversation_mut(&id) {
                conversation.write_updated_conversation_state(ctx);
            }
        });
    }

    fn commit_local_agent_prompt(
        &self,
        id: AIConversationId,
        session_id: &str,
        ctx: &mut ModelContext<Self>,
    ) -> Result<Option<oneshot::Receiver<bool>>, Problem> {
        BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
            let conversation = history.conversation_mut(&id).ok_or(Problem::HistoryUnavailable)?;
            let record = conversation.local_agent_history_mut();
            if record.binding.is_none() {
                return Err(Problem::OriginalEnvironmentUnavailable);
            }
            match record.pi_session_id.as_deref() {
                Some(expected) if expected != session_id => return Err(Problem::SessionUnavailable),
                Some(_) => {}
                None => record.pi_session_id = Some(session_id.to_owned()),
            }
            conversation.commit_local_agent_prompt(ctx)
        })
    }
}

impl LocalAgentSession {
    fn new(binding: Result<ExecutionBinding, Problem>) -> Self {
        Self {
            binding,
            config: None,
            pi: None,
            turn: None,
        }
    }
}

impl LocalAgentTurn {
    fn text_delta(&mut self, block: u64, delta: String) -> Action {
        let mut message = self.new_message(MessageKind::AgentOutput(AgentOutput { text: delta }));
        if let Some(message_id) = self.output_messages.get(&block) {
            message.id.clone_from(message_id);
            Action::AppendToMessageContent(AppendToMessageContent {
                task_id: self.task_id.clone(),
                message: Some(message),
                mask: Some(FieldMask {
                    paths: vec!["agent_output.text".to_owned()],
                }),
            })
        } else {
            self.output_messages.insert(block, message.id.clone());
            self.add_message(message)
        }
    }

    fn add_message(&self, message: Message) -> Action {
        Action::AddMessagesToTask(AddMessagesToTask {
            task_id: self.task_id.clone(),
            messages: vec![message],
        })
    }

    fn new_message(&self, kind: MessageKind) -> Message {
        Message {
            id: Uuid::new_v4().to_string(),
            task_id: self.task_id.clone(),
            request_id: self.harness.request_id.clone(),
            timestamp: Some(Timestamp::from(SystemTime::now())),
            message: Some(kind),
            ..Default::default()
        }
    }
}

fn client_actions(actions: impl IntoIterator<Item = Action>) -> ResponseEvent {
    ResponseEvent {
        r#type: Some(response_event::Type::ClientActions(ClientActions {
            actions: actions
                .into_iter()
                .map(|action| ClientAction {
                    action: Some(action),
                })
                .collect(),
        })),
    }
}
