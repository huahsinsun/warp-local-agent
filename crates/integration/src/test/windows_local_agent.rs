use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use warp::integration_testing::agent_mode::assert_exchange_text_contains;
use warp::integration_testing::step::new_step_with_default_assertions;
use warp::integration_testing::terminal::wait_until_bootstrapped_single_pane_for_tab;
use warp_core::channel::ChannelState;
use warp_core::paths;
use warpui_core::integration::AssertionOutcome;

use crate::Builder;

const FIRST_PROMPT: &str = "Remember the number 2718.";
const FIRST_REPLY: &str = "I will remember 2718.";
const SECOND_PROMPT: &str = "Which number did I give you?";
const SECOND_REPLY: &str = "You gave me 2718.";

// This manual Windows case uses the installed system Pi and a real display. The standard
// integration runners do not supply that installation or an isolated Windows profile.
pub fn test_windows_local_agent() -> Builder {
    let mut server = mockito::Server::new();
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let mock = server
        .mock("POST", "/private/v1/chat/completions")
        .match_body(mockito::Matcher::PartialJson(json!({
            "model": "fixture-qwen",
            "stream": true,
        })))
        .match_header("authorization", mockito::Matcher::Missing)
        .with_header("content-type", "text/event-stream")
        .with_body_from_request({
            let requests = requests.clone();
            move |request| {
                let mut requests = requests.lock().unwrap();
                requests.push(serde_json::from_slice(request.body().unwrap()).unwrap());
                let reply = if requests.len() == 1 {
                    FIRST_REPLY
                } else {
                    SECOND_REPLY
                };
                sse_reply(reply).into_bytes()
            }
        })
        .expect(2)
        .create();
    let base_url = format!("{}/private/v1", server.url());

    Builder::new()
        .with_isolated_windows_profile()
        .with_real_display()
        .with_setup(move |_| {
            ChannelState::enable_accountless();
            let config_dir = paths::state_dir().join("local-agent");
            std::fs::create_dir_all(&config_dir).unwrap();
            std::fs::write(
                config_dir.join("windows.json"),
                json!({"endpoint": base_url, "model": "fixture-qwen"}).to_string(),
            )
            .unwrap();
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            new_step_with_default_assertions("Open the local agent and submit a prompt")
                .with_typed_characters(&[FIRST_PROMPT])
                .with_keystrokes(&["ctrl-shift-enter"])
                .set_timeout(Duration::from_secs(30))
                .add_named_assertion(
                    "The first answer appears in the native transcript",
                    assert_exchange_text_contains(0, FIRST_REPLY),
                ),
        )
        .with_step(
            new_step_with_default_assertions("Continue the conversation from the agent input")
                .with_typed_characters(&[SECOND_PROMPT])
                .with_keystrokes(&["enter"])
                .set_timeout(Duration::from_secs(30))
                .add_named_assertion(
                    "The follow-up answer appears under the same conversation",
                    assert_exchange_text_contains(1, SECOND_REPLY),
                )
                .add_named_assertion(
                    "The configured endpoint received both turns",
                    move |_, _| {
                        let _keep_server_alive = &server;
                        if !mock.matched() {
                            return AssertionOutcome::failure(
                                "The endpoint has yet to receive two matching requests".to_owned(),
                            );
                        }
                        let requests = requests.lock().unwrap();
                        if requests.len() != 2
                            || !has_message(&requests[0], "user", FIRST_PROMPT)
                            || !has_message(&requests[1], "user", FIRST_PROMPT)
                            || !has_message(&requests[1], "assistant", FIRST_REPLY)
                            || !has_message(&requests[1], "user", SECOND_PROMPT)
                        {
                            return AssertionOutcome::immediate_failure(
                                "Expected the follow-up request to include the previous exchange"
                                    .to_owned(),
                            );
                        }
                        AssertionOutcome::Success
                    },
                ),
        )
}

fn has_message(request: &Value, role: &str, text: &str) -> bool {
    request["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["role"] == role
                && (message["content"] == text
                    || message["content"]
                        .as_array()
                        .is_some_and(|parts| parts.iter().any(|part| part["text"] == text)))
        })
    })
}

fn sse_reply(reply: &str) -> String {
    let chunk = |delta: Value, finish_reason: Option<&str>| {
        let data = json!({
            "id": "fixture-answer",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "fixture-qwen",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        });
        format!("data: {data}\n\n")
    };
    let (start, end) = reply.split_at(7);
    format!(
        "{}{}{}{}data: [DONE]\n\n",
        chunk(json!({"role": "assistant"}), None),
        chunk(json!({"content": start}), None),
        chunk(json!({"content": end}), None),
        chunk(json!({}), Some("stop")),
    )
}
