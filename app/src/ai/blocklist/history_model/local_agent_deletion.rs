use futures::channel::oneshot;
use futures::future::BoxFuture;
use warpui::{ModelContext, SingletonEntity as _};

use super::BlocklistAIHistoryModel;
use crate::ai::agent::conversation::AIConversationId;
use crate::ai::local_agent::{ExecutionBinding, Problem};
use crate::persistence::{ModelEvent, PersistenceWriter};

type LocalAgentDeletion = BoxFuture<'static, Result<(), Problem>>;

impl BlocklistAIHistoryModel {
    pub(crate) fn is_deleting_local_agent(&self, id: AIConversationId) -> bool {
        self.conversation(&id)
            .is_some_and(|c| c.local_agent_delete_pending)
    }

    pub(crate) fn prepare_local_agent_deletion(
        &mut self,
        id: AIConversationId,
        ctx: &mut ModelContext<Self>,
    ) -> Result<Option<LocalAgentDeletion>, Problem> {
        if !crate::ai::local_agent::is_enabled() {
            return Ok(None);
        }
        let on_disk = self
            .get_conversation_metadata(&id)
            .is_some_and(|m| m.has_local_data);
        if self.conversation(&id).is_none() && on_disk {
            let restored = self
                .load_conversation_from_db(&id)
                .ok_or(Problem::DeletionFailed)?;
            if !restored.driver().is_local_agent() {
                return Ok(None);
            }
            self.conversations_by_id.insert(id, restored);
        }
        let Some(conversation) = self.conversation(&id) else {
            return Ok(None);
        };
        let record = conversation.local_agent_history();
        if record.is_none() && !conversation.driver().is_local_agent() {
            return Ok(None);
        }
        if conversation.local_agent_delete_pending {
            return Err(Problem::DeletionInProgress);
        }
        let binding: Option<ExecutionBinding> = record
            .and_then(|data| data.binding.as_deref())
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| Problem::DeletionFailed)?;
        if binding.is_none() && record.is_some_and(|data| data.pi_session_id.is_some()) {
            return Err(Problem::DeletionFailed);
        }
        let persist = PersistenceWriter::as_ref(ctx).sender().is_some();
        if on_disk && !persist {
            return Err(Problem::DeletionFailed);
        }
        let owner = self
            .local_agent_owners
            .get(&id)
            .and_then(|(_, owner)| owner.upgrade(ctx));
        let stopped = match owner {
            Some(owner) => owner.update(ctx, |controller, ctx| {
                controller.prepare_local_agent_deletion(id, ctx)
            })?,
            None => None,
        };
        self.conversations_by_id
            .get_mut(&id)
            .expect("conversation was loaded")
            .local_agent_delete_pending = true;
        let spawner = ctx.spawner();
        Ok(Some(Box::pin(async move {
            if let Some(stopped) = stopped
                && !matches!(stopped.await, Ok(true))
            {
                return Err(Problem::StopUnconfirmed);
            }
            if let Some(binding) = binding {
                binding.delete_session(id).await?;
            }
            if persist {
                let (committed, confirmation) = oneshot::channel();
                spawner
                    .spawn(move |_, ctx| {
                        PersistenceWriter::as_ref(ctx).send_local_agent_event(
                            ModelEvent::DeleteLocalAgentConversation {
                                conversation_id: id.to_string(),
                                committed,
                            },
                        )
                    })
                    .await
                    .map_err(|_| Problem::DeletionFailed)?
                    .map_err(|_| Problem::DeletionFailed)?;
                if !matches!(confirmation.await, Ok(true)) {
                    return Err(Problem::DeletionFailed);
                }
            }
            Ok(())
        })))
    }
}
