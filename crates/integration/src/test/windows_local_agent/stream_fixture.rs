use std::io;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use mockito::Matcher;
use serde_json::json;
use warp::integration_testing::agent_mode::{
    assert_active_agent_error_contains, assert_any_exchange_text, assert_streaming_agent_text,
};
use warp::integration_testing::step::new_step_with_default_assertions;
use warp::integration_testing::terminal::{
    execute_command_successfully, wait_until_bootstrapped_single_pane_for_tab,
};
use warpui_core::integration::AssertionOutcome;

use super::{fixture_project, local_agent_builder, sse_chunk, sse_reply, sse_tool_parts};
use crate::Builder;

pub fn test_windows_local_agent_stream_interruption() -> Builder {
    const RUN: &str = "Run the single-write stream fixture.";
    const STREAMING: &str = "Preparing to run the project tool.";
    const WRITTEN: &str = "tool-write-receipt";
    const NEXT: &str = "This is a new prompt after the interrupted stream.";
    const REPLY: &str = "The explicit next prompt arrived.";
    let (release_args, held_args) = mpsc::channel::<()>();
    let held_args = Arc::new(Mutex::new(held_args));
    let mut server = mockito::Server::new();
    let continued = server
        .mock("POST", "/private/v1/chat/completions")
        .match_body(Matcher::Regex(NEXT.to_owned()))
        .with_header("content-type", "text/event-stream")
        .with_body(sse_reply(REPLY))
        .expect(1)
        .create();
    let interrupted = server
        .mock("POST", "/private/v1/chat/completions")
        .match_body(Matcher::Regex(WRITTEN.to_owned()))
        .with_header("content-type", "text/event-stream")
        .with_chunked_body(|writer| {
            writer.write_all(sse_chunk(json!({"role": "assistant"}), None).as_bytes())?;
            Err(io::Error::other(
                "The model fixture dropped the SSE connection",
            ))
        })
        .expect(1)
        .create();
    let first = server
        .mock("POST", "/private/v1/chat/completions")
        .match_body(Matcher::Regex(RUN.to_owned()))
        .with_header("content-type", "text/event-stream")
        .with_chunked_body(move |writer| {
            let command = format!(
                "Add-Content -LiteralPath 'tool-effects.txt' -Value 'once'; Write-Output '{WRITTEN}'"
            );
            let (partial, suffix) = sse_tool_parts("powershell", json!({"command": command}));
            writer.write_all(sse_chunk(json!({"role": "assistant"}), None).as_bytes())?;
            writer.write_all(sse_chunk(json!({"content": STREAMING}), None).as_bytes())?;
            writer.write_all(partial.as_bytes())?;
            held_args.lock().unwrap().recv_timeout(Duration::from_secs(30))
                .map_err(io::Error::other)?;
            writer.write_all(suffix.as_bytes())
        })
        .expect(1)
        .create();

    local_agent_builder(format!("{}/private/v1", server.url()), |_| {})
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(execute_command_successfully(
            "Set-Location -LiteralPath $env:WARP_LOCAL_AGENT_TEST_PROJECT",
        ))
        .with_step(
            new_step_with_default_assertions("Hold the model stream after partial tool arguments")
                .with_typed_characters(&[RUN])
                .with_keystrokes(&["ctrl-shift-enter"])
                .set_timeout(Duration::from_secs(25))
                .add_named_assertion(
                    "Pi has delivered the streaming assistant text",
                    assert_streaming_agent_text(STREAMING),
                )
                .add_named_assertion(
                    "The tool has no side effect while its arguments are incomplete",
                    |_, _| {
                        if fixture_project().join("tool-effects.txt").exists() {
                            AssertionOutcome::immediate_failure(
                                "Found the tool's file before all arguments arrived".to_owned(),
                            )
                        } else {
                            AssertionOutcome::Success
                        }
                    },
                ),
        )
        .with_step(
            new_step_with_default_assertions(
                "Release the tool arguments and interrupt the next model stream",
            )
            .with_action(move |_, _, _| {
                release_args.send(()).unwrap();
            })
            .set_timeout(Duration::from_secs(30))
            .add_named_assertion(
                "The panel reports the interrupted model connection",
                assert_active_agent_error_contains("model endpoint is unreachable"),
            )
            .add_named_assertion("The completed shell command ran exactly once", |_, _| {
                assert_single_effect()
            }),
        )
        .with_step(
            new_step_with_default_assertions("Continue explicitly after the interruption")
                .with_typed_characters(&[NEXT])
                .with_keystrokes(&["enter"])
                .set_timeout(Duration::from_secs(30))
                .add_named_assertion(
                    "The explicit follow-up receives a reply",
                    assert_any_exchange_text(|text| text.contains(REPLY)),
                )
                .add_named_assertion("The completed command was never replayed", move |_, _| {
                    let _keep_server_alive = &server;
                    if first.matched() && interrupted.matched() && continued.matched() {
                        assert_single_effect()
                    } else {
                        AssertionOutcome::immediate_failure(
                            "Unexpected number of initial, continuation, or recovery requests"
                                .to_owned(),
                        )
                    }
                }),
        )
}

fn assert_single_effect() -> AssertionOutcome {
    let content = std::fs::read_to_string(fixture_project().join("tool-effects.txt"));
    if content.as_ref().is_ok_and(|text| text.lines().eq(["once"])) {
        AssertionOutcome::Success
    } else {
        AssertionOutcome::immediate_failure(format!("Expected a single write, found {content:?}"))
    }
}
