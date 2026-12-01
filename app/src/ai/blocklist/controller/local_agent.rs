mod tool;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::{Duration, SystemTime};

use chrono::Local;
use futures::channel::oneshot;
use prost_types::{FieldMask, Timestamp};
use uuid::Uuid;
use warp_multi_agent_api::client_action::{
    Action, AddMessagesToTask, AppendToMessageContent, CreateTask,
};
use warp_multi_agent_api::message::{AgentOutput, Message as MessageKind, UserQuery};
use warp_multi_agent_api::response_event::{self, ClientActions};
use warp_multi_agent_api::{ClientAction, Message, ResponseEvent, Task};
use warpui::{AppContext, ModelContext, ModelHandle, SingletonEntity as _};

use self::tool::PiToolCall;
use super::external_harness::ExternalHarnessTurn;
use super::input_context::local_agent_prompt;
use super::{BlocklistAIController, BlocklistAIControllerEvent, RequestInput};
use crate::ai::active_agent_views_model::ActiveAgentViewsModel;
use crate::ai::agent::conversation::{AIConversationId, ConversationStatus};
use crate::ai::agent::{AIAgentAttachment, CancellationReason, RenderableAIError};
use crate::ai::blocklist::{
    BlocklistAIHistoryModel, QueuedQuery, QueuedQueryId, QueuedQueryModel, QueuedQueryOrigin,
};
use crate::ai::llms::LLMId;
use crate::ai::local_agent::{ExecutionBinding, ModelConfig, Pi, PiEvent, Problem, updates};
use crate::persistence::model::{LocalAgentModelConfig, LocalAgentTurnOutcome};

const HISTORY_COMMIT_TIMEOUT: Duration = Duration::from_secs(12);

pub(super) struct LocalAgentSession {
    binding: Result<ExecutionBinding, Problem>,
    config: Option<ModelConfig>,
    pi: Option<Box<Pi>>,
    stopping: Option<oneshot::Receiver<bool>>,
    turn: Option<LocalAgentTurn>,
}

struct LocalAgentTurn {
    harness: ExternalHarnessTurn,
    task_id: String,
    output_messages: HashMap<u64, String>,
    tool_calls: HashMap<String, PiToolCall>,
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

impl TurnResult {
    fn stopped(confirmed: bool) -> Self {
        if confirmed {
            Self::Stopped
        } else {
            Self::Failed {
                problem: Problem::StopUnconfirmed,
                retry_prompt: false,
            }
        }
    }
}

impl BlocklistAIController {
    fn other_local_agent_owner(
        id: AIConversationId,
        ctx: &ModelContext<Self>,
    ) -> Option<ModelHandle<Self>> {
        let (_, owner) = BlocklistAIHistoryModel::as_ref(ctx)
            .local_agent_owners
            .get(&id)?;
        owner
            .upgrade(ctx)
            .filter(|owner| owner.id() != ctx.model_id())
    }

    pub(crate) fn bind_local_agent_conversation(
        &mut self,
        id: AIConversationId,
        ctx: &mut ModelContext<Self>,
    ) -> bool {
        if BlocklistAIHistoryModel::as_ref(ctx).is_deleting_local_agent(id) {
            return false;
        }
        if self.local_agent_sessions.contains_key(&id) {
            return true;
        }
        let session = if let Some(owner) = Self::other_local_agent_owner(id, ctx) {
            let Some(session) = owner.update(ctx, |controller, _| {
                match controller.local_agent_sessions.entry(id) {
                    Entry::Occupied(entry) if entry.get().turn.is_none() => Some(entry.remove()),
                    _ => None,
                }
            }) else {
                return false;
            };
            session
        } else {
            self.create_local_agent_session(id, ctx)
        };
        self.local_agent_sessions.insert(id, session);
        let owner = ctx.handle();
        BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, _| {
            history
                .local_agent_owners
                .insert(id, (self.terminal_surface_id, owner));
        });
        true
    }

    fn create_local_agent_session(
        &self,
        id: AIConversationId,
        ctx: &mut ModelContext<Self>,
    ) -> LocalAgentSession {
        if let Some(conversation) = BlocklistAIHistoryModel::as_ref(ctx).conversation(&id)
            && conversation.driver().is_local_agent()
        {
            let binding = conversation
                .local_agent_history()
                .and_then(|record| record.binding.as_deref())
                .and_then(|binding| serde_json::from_str(binding).ok())
                .ok_or(Problem::OriginalEnvironmentUnavailable);
            if let Ok(binding) = &binding {
                updates::track(binding, ctx);
            }
            return LocalAgentSession::new(binding);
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
                    record.binding = serde_json::to_string(binding).ok();
                    record.working_directory = Some(binding.cwd().into_owned());
                }
            }
        });
        LocalAgentSession::new(binding)
    }

    pub(crate) fn local_agent_view_closed(&mut self, id: AIConversationId, ctx: &AppContext) {
        if let Some(session) = self.local_agent_sessions.get_mut(&id) {
            session.release_idle_pi(ctx);
        }
    }

    pub(in crate::ai::blocklist) fn prepare_local_agent_deletion(
        &mut self,
        id: AIConversationId,
        ctx: &AppContext,
    ) -> Result<Option<oneshot::Receiver<bool>>, Problem> {
        let Some(session) = self.local_agent_sessions.get_mut(&id) else {
            return Ok(None);
        };
        if session.turn.is_some() {
            return Err(Problem::DeletionBusy);
        }
        session.release_idle_pi(ctx);
        Ok(session.stopping.take())
    }

    pub(crate) fn prepare_local_agent_prompt(
        &self,
        query: String,
        additional_attachments: HashMap<String, AIAgentAttachment>,
        ctx: &AppContext,
    ) -> Result<String, &'static str> {
        local_agent_prompt(
            query,
            self.context_model.as_ref(ctx),
            additional_attachments,
            ctx,
        )
    }

    pub(super) fn submit_local_agent_query(
        &mut self,
        query: String,
        id: AIConversationId,
        is_queued_prompt: bool,
        additional_attachments: HashMap<String, AIAgentAttachment>,
        ctx: &mut ModelContext<Self>,
    ) -> bool {
        if query.trim().is_empty() {
            return false;
        }
        let query = if is_queued_prompt {
            query
        } else {
            match self.prepare_local_agent_prompt(query, additional_attachments, ctx) {
                Ok(prompt) => prompt,
                Err(message) => {
                    ctx.emit(BlocklistAIControllerEvent::LocalAgentInputRejected(message));
                    return false;
                }
            }
        };
        self.submit_prepared_local_agent_query(query, id, is_queued_prompt, ctx)
    }

    pub(crate) fn submit_prepared_local_agent_query(
        &mut self,
        query: String,
        id: AIConversationId,
        is_queued_prompt: bool,
        ctx: &mut ModelContext<Self>,
    ) -> bool {
        let sent = self.send_local_agent_query(query, id, is_queued_prompt, ctx);
        if sent && !is_queued_prompt {
            self.context_model
                .update(ctx, |model, ctx| model.reset_context_to_default(ctx));
        } else if !sent && !is_queued_prompt {
            let history = BlocklistAIHistoryModel::as_ref(ctx);
            let message = if history
                .terminal_surface_id_for_conversation(&id)
                .is_some_and(|surface| surface != self.terminal_surface_id)
            {
                "Reopen this conversation here to send a prompt from this pane."
            } else if history
                .conversation(&id)
                .is_some_and(|conversation| conversation.status().is_in_progress())
            {
                "Wait for the active turn to finish before sending this prompt."
            } else {
                "Open a new Local Agent conversation to send this prompt."
            };
            ctx.emit(BlocklistAIControllerEvent::LocalAgentInputRejected(message));
        }
        sent
    }

    fn send_local_agent_query(
        &mut self,
        query: String,
        id: AIConversationId,
        is_queued_prompt: bool,
        ctx: &mut ModelContext<Self>,
    ) -> bool {
        let history = BlocklistAIHistoryModel::as_ref(ctx);
        if query.trim().is_empty() || history.is_deleting_local_agent(id) {
            return false;
        }
        let Some(conversation) = history.conversation(&id) else {
            return false;
        };
        let empty_conversation = conversation.exchange_count() == 0;
        let root_task = conversation.get_root_task_id().clone();
        let pi_session_id = conversation
            .local_agent_history()
            .and_then(|record| record.pi_session_id.clone());
        let saved_model = conversation
            .local_agent_history()
            .and_then(|record| record.model_config.clone());
        if !self.local_agent_sessions.contains_key(&id) {
            if history.terminal_surface_id_for_conversation(&id) != Some(self.terminal_surface_id) {
                return false;
            }
            if !conversation.driver().is_local_agent() && !empty_conversation {
                return false;
            }
            if !self.bind_local_agent_conversation(id, ctx) {
                return false;
            }
        }
        let session = self
            .local_agent_sessions
            .get_mut(&id)
            .expect("session was bound");
        if let Some(turn) = &session.turn {
            if is_queued_prompt || turn.cancel.is_none() {
                return false;
            }
            let row = QueuedQuery::new(query, QueuedQueryOrigin::AutoQueueToggle);
            QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| queue.append(id, row, ctx));
            return true;
        }
        let environment = session.binding.as_ref().map(ExecutionBinding::environment);
        let config = match (&session.config, &environment) {
            (Some(config), _) => Ok(config.clone()),
            (None, Ok(environment)) => match saved_model {
                Some(saved) => ModelConfig {
                    endpoint: saved.endpoint,
                    model: saved.model,
                }
                .validated(),
                None => ModelConfig::load(environment),
            },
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
        let stopping = session.stopping.take();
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
                session.stopping = stopping;
            }
            return false;
        };
        let (cancel, mut cancelled) = oneshot::channel();
        let turn = LocalAgentTurn {
            harness,
            task_id: root_task.to_string(),
            output_messages: HashMap::new(),
            tool_calls: HashMap::new(),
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
            is_queued_prompt,
            model_id,
            stream_id,
        });

        let spawner = ctx.spawner();
        let submitted_prompt = query.clone();
        ctx.spawn(
            async move {
                // Let startup settle before honoring Stop so a launched process always has a
                // handle we can verify. The prompt stays unsent during startup.
                if let Some(stopping) = stopping && !matches!(stopping.await, Ok(true)) {
                    return TurnResult::Failed { problem: Problem::StopUnconfirmed, retry_prompt: false };
                }
                let startup = match startup {
                    Ok(Some((binding, config, authorization))) => {
                        Pi::start(binding, id.to_string(), pi_session_id, config, authorization).await.map(|started| {
                            pi = Some(Box::new(started));
                        })
                    }
                    Ok(None) => Ok(()),
                    Err(problem) => Err(problem),
                };
                if !matches!(cancelled.try_recv(), Ok(None)) {
                    let confirmed = match pi {
                        Some(pi) => pi.terminate().await,
                        None => !matches!(startup, Err(Problem::StopUnconfirmed)),
                    };
                    return TurnResult::stopped(confirmed);
                }
                if let Err(problem) = startup {
                    return TurnResult::Failed {
                        retry_prompt: !matches!(problem, Problem::StopUnconfirmed),
                        problem,
                    };
                }
                let mut pi = pi.expect("Pi is ready");
                let history_spawner = spawner.clone();
                let mut emit = move |event| {
                    let spawner = spawner.clone();
                    async move {
                        spawner
                            .spawn(move |controller, ctx| controller.apply_pi_event(id, event, ctx))
                            .await
                            .map_err(|_| Problem::PiInterrupted)
                    }
                };
                let result = tokio::select! {
                    biased;
                    _ = cancelled => None,
                    result = async {
                        let session_id = pi.session_id().to_string();
                        let committed = history_spawner.spawn(move |controller, ctx| {
                            controller.commit_local_agent_prompt(id, &session_id, ctx)
                        }).await
                            .map_err(|_| (Problem::HistoryUnavailable, true))?
                            .map_err(|problem| (problem, true))?;
                        if let Some(committed) = committed
                            && !matches!(tokio::time::timeout(HISTORY_COMMIT_TIMEOUT, committed).await, Ok(Ok(true)))
                        {
                            return Err((Problem::HistoryUnavailable, true));
                        }
                        pi.prompt(query, &mut emit).await.map_err(|problem| (problem, false))
                    } => Some(result),
                };
                match result {
                    Some(Ok(())) => TurnResult::Completed(pi),
                    Some(Err((problem, retry_prompt))) => {
                        let problem = if pi.stop(emit).await {problem} else {Problem::StopUnconfirmed};
                        TurnResult::Failed {
                            retry_prompt: retry_prompt && !matches!(problem, Problem::StopUnconfirmed),
                            problem,
                        }
                    }
                    None => TurnResult::stopped(pi.stop(emit).await),
                }
            },
            move |controller, result, ctx| {
                controller.finish_local_agent_turn(id, submitted_prompt, result, ctx)
            },
        );
        true
    }

    pub(super) fn cancel_local_agent(
        &mut self,
        id: AIConversationId,
        reason: CancellationReason,
        ctx: &mut ModelContext<Self>,
    ) -> bool {
        let Some(session) = self.local_agent_sessions.get_mut(&id) else {
            // A stale pane can receive selection and cancellation events after a handoff.
            return Self::other_local_agent_owner(id, ctx).is_some();
        };
        Self::discard_local_agent_queue(id, ctx);
        if let Some(turn) = session.turn.as_mut()
            && let Some(cancel) = turn.cancel.take()
        {
            turn.cancellation_reason = reason;
            let _ = cancel.send(());
        }
        true
    }

    fn discard_local_agent_queue(id: AIConversationId, ctx: &mut ModelContext<Self>) {
        QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| {
            queue.clear_queue(id, ctx);
        });
    }

    pub(super) fn dispatch_local_agent_queued_prompt(
        &mut self,
        id: AIConversationId,
        query_id: Option<QueuedQueryId>,
        ctx: &mut ModelContext<Self>,
    ) -> bool {
        if let Some(session) = self.local_agent_sessions.get(&id) {
            if session.turn.is_some() {
                return true;
            }
        } else {
            let history = BlocklistAIHistoryModel::as_ref(ctx);
            if !history
                .conversation(&id)
                .is_some_and(|conversation| conversation.driver().is_local_agent())
            {
                return false;
            }
        }
        let queue = QueuedQueryModel::as_ref(ctx);
        let row = match query_id {
            Some(query_id) => queue.ready_query(id, query_id),
            None => queue.ready_head(id),
        }
        .filter(|row| !row.is_command() && row.shared_session_prompt().is_none());
        if row.is_some_and(|row| !row.attachments().is_empty()) {
            ctx.emit(BlocklistAIControllerEvent::LocalAgentInputRejected(
                "This queued prompt has a file or image attachment. Edit it to use a path or pasted text before sending.",
            ));
            return true;
        }
        let row = row.map(|row| (row.id(), row.text().to_owned()));
        if let Some((row_id, text)) = row
            && self.send_local_agent_query(text, id, true, ctx)
        {
            QueuedQueryModel::handle(ctx).update(ctx, |queue, ctx| {
                queue.remove_fired_row(id, row_id, ctx);
            });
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
        let checkpoint = matches!(
            &event,
            PiEvent::ToolStarted { .. } | PiEvent::ToolFinished { .. }
        );
        let action = match event {
            PiEvent::Text { block, delta } => turn.text_delta(block, delta),
            PiEvent::AssistantMessageStarted => {
                turn.tool_calls.retain(|_, call| !call.is_finished());
                return;
            }
            PiEvent::AssistantMessageEnded => {
                turn.output_messages.clear();
                self.persist_local_agent_transcript(id, ctx);
                return;
            }
            PiEvent::ToolStarted { id, name, args } => {
                let Entry::Vacant(call) = turn.tool_calls.entry(id) else {
                    return;
                };
                let announcement = call.insert(PiToolCall::new(name, args)).announcement();
                turn.add_message(turn.new_message(MessageKind::ToolCall(announcement)))
            }
            PiEvent::ToolUpdated { id, output } => {
                if let Some(call) = turn.tool_calls.get_mut(&id) {
                    call.update(output);
                }
                return;
            }
            PiEvent::ToolFinished { id, result } => {
                let Some(result) = turn
                    .tool_calls
                    .get_mut(&id)
                    .and_then(|call| call.finish(Some(result)))
                else {
                    return;
                };
                turn.add_message(turn.new_message(MessageKind::ToolCallResult(result)))
            }
        };
        let stream_id = turn.harness.stream_id.clone();
        self.apply_external_harness_event(&stream_id, client_actions([action]), ctx);
        if checkpoint {
            self.persist_local_agent_transcript(id, ctx);
        }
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
        let Some(mut turn) = session.turn.take() else {
            return;
        };
        let result = match result {
            TurnResult::Completed(pi) if turn.cancel.is_none() => {
                session.turn = Some(turn);
                ctx.spawn(
                    async move { TurnResult::stopped(pi.terminate().await) },
                    move |controller, result, ctx| {
                        controller.finish_local_agent_turn(id, submitted_prompt, result, ctx)
                    },
                );
                return;
            }
            result => result,
        };
        let unfinished_results: Vec<_> = turn
            .tool_calls
            .values_mut()
            .filter_map(|call| call.finish(None))
            .collect();
        let stream_id = turn.harness.stream_id.clone();
        let result = if unfinished_results.is_empty() {
            result
        } else {
            self.apply_external_harness_event(
                &stream_id,
                client_actions(unfinished_results.into_iter().map(|result| {
                    turn.add_message(turn.new_message(MessageKind::ToolCallResult(result)))
                })),
                ctx,
            );
            match result {
                TurnResult::Completed(_) => TurnResult::Failed {
                    problem: Problem::PiInterrupted,
                    retry_prompt: false,
                },
                result => result,
            }
        };
        if !matches!(result, TurnResult::Completed(_)) {
            Self::discard_local_agent_queue(id, ctx);
        }
        let outcome = match &result {
            TurnResult::Completed(_) => LocalAgentTurnOutcome::Completed,
            TurnResult::Failed { problem, .. } => {
                LocalAgentTurnOutcome::Failed(problem.to_string())
            }
            TurnResult::Stopped => LocalAgentTurnOutcome::Stopped,
        };
        Self::set_local_agent_turn_outcome(id, turn.harness.request_id, outcome, ctx);
        let terminal_surface_id = self.terminal_surface_id;
        match result {
            TurnResult::Completed(pi) => {
                let session = self
                    .local_agent_sessions
                    .get_mut(&id)
                    .expect("session was bound");
                session.pi = Some(pi);
                if !ActiveAgentViewsModel::as_ref(ctx).is_conversation_open(id, ctx) {
                    session.release_idle_pi(ctx);
                }
                BlocklistAIHistoryModel::handle(ctx).update(ctx, |history, ctx| {
                    history.mark_response_stream_completed_successfully(
                        &stream_id,
                        id,
                        terminal_surface_id,
                        ctx,
                    );
                    history.update_conversation_status(
                        terminal_surface_id,
                        id,
                        ConversationStatus::Success,
                        ctx,
                    );
                });
                self.dispatch_local_agent_queued_prompt(id, None, ctx);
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
            let conversation = history
                .conversation_mut(&id)
                .ok_or(Problem::HistoryUnavailable)?;
            let record = conversation.local_agent_history_mut();
            if record.binding.is_none() {
                return Err(Problem::OriginalEnvironmentUnavailable);
            }
            if record.model_config.is_none() {
                let config = self
                    .local_agent_sessions
                    .get(&id)
                    .and_then(|session| session.config.as_ref())
                    .ok_or(Problem::SettingsUnavailable)?;
                record.model_config = Some(LocalAgentModelConfig {
                    endpoint: config.endpoint.clone(),
                    model: config.model.clone(),
                });
            }
            match record.pi_session_id.as_deref() {
                Some(expected) if expected != session_id => {
                    return Err(Problem::SessionUnavailable);
                }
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
            stopping: None,
            turn: None,
        }
    }

    fn release_idle_pi(&mut self, ctx: &AppContext) {
        if let Some(pi) = self.pi.take() {
            let (tx, rx) = oneshot::channel();
            self.stopping = Some(rx);
            ctx.background_executor()
                .spawn(async move {
                    let _ = tx.send(pi.terminate().await);
                })
                .detach();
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

#[cfg(test)]
#[path = "local_agent_tests.rs"]
mod tests;
