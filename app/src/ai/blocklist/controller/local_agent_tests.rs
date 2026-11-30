use warpui::App;

use super::*;
use crate::ai::blocklist::controller::response_stream::ResponseStreamId;
use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};

#[test]
fn another_pane_can_take_the_original_session_only_after_its_turn_ends() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let first = add_window_with_terminal(&mut app, None);
        let second = add_window_with_terminal(&mut app, None);
        let owner = first.read(&app, |view, _| view.ai_controller().clone());
        let requester = second.read(&app, |view, _| view.ai_controller().clone());
        let (stop, mut stopped) = oneshot::channel();
        let id = owner.update(&mut app, |controller, ctx| {
            let id = controller.bind_native_prompt_conversation(None, ctx);
            assert!(controller.bind_local_agent_conversation(id, ctx));
            let session = controller.local_agent_sessions.get_mut(&id).unwrap();
            session.config = Some(ModelConfig {
                model: "model-at-first-turn".into(),
                ..ModelConfig::default()
            });
            session.turn = Some(LocalAgentTurn {
                harness: ExternalHarnessTurn {
                    stream_id: ResponseStreamId::new_for_test(),
                    request_id: "turn".into(),
                },
                task_id: "root".into(),
                output_messages: HashMap::new(),
                tool_calls: HashMap::new(),
                cancel: Some(stop),
                cancellation_reason: CancellationReason::ManuallyCancelled,
            });
            id
        });

        requester.update(&mut app, |controller, ctx| {
            assert!(!controller.bind_local_agent_conversation(id, ctx));
            assert!(controller.cancel_local_agent(id, CancellationReason::ManuallyCancelled, ctx));
        });
        assert_eq!(stopped.try_recv().unwrap(), None);
        owner.update(&mut app, |controller, ctx| {
            assert!(controller.cancel_local_agent(id, CancellationReason::ManuallyCancelled, ctx));
            controller.local_agent_sessions.get_mut(&id).unwrap().turn = None;
        });
        assert_eq!(stopped.try_recv().unwrap(), Some(()));

        requester.update(&mut app, |controller, ctx| {
            assert!(controller.bind_local_agent_conversation(id, ctx));
            assert_eq!(
                controller.local_agent_sessions[&id]
                    .config
                    .as_ref()
                    .unwrap()
                    .model,
                "model-at-first-turn"
            );
        });
        owner.read(&app, |controller, _| {
            assert!(!controller.local_agent_sessions.contains_key(&id));
        });
    });
}
