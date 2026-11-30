use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use mockito::Matcher;
use serde_json::{Value, json};
use warp::integration_testing::agent_mode::{
    assert_active_agent_error_contains, assert_any_exchange_text, assert_exchange_action_result,
    assert_exchange_text_contains, assert_streaming_agent_text,
    checkpoint_active_local_agent_conversation, reopen_local_agent_history,
};
use warp::integration_testing::step::new_step_with_default_assertions;
use warp::integration_testing::terminal::{
    execute_command_successfully, wait_until_bootstrapped_single_pane_for_tab,
};
use warp_core::paths;
use warpui_core::integration::AssertionOutcome;

use super::{fixture_project, has_message, local_agent_builder, sse_chunk, sse_reply, sse_tool};
use crate::Builder;

const FIRST_PROMPT: &str = "Read and remember the history fixture.";
const FIRST_REPLY: &str = "I read the history fixture.";
const WRITE_PROMPT: &str = "Make the one-time recovery write.";
const FOLLOW_UP: &str = "Read from the original project again.";
const FOLLOW_UP_REPLY: &str = "The original project is still accessible.";
const ORIGINAL_RECEIPT: &str = "original-project-file-3597";
const CRASH_RECEIPT: &str = "once-only-write-9630";
const PENDING_FINAL_REPLY: &str = "The recovery write is on disk.";
const CHECKPOINT_EXIT: i32 = 87;
const CHECKPOINT_LINE: &str = "LOCAL_AGENT_HISTORY_CHECKPOINT ";
const ENDPOINT_ENV: &str = "WARP_LOCAL_AGENT_HISTORY_ENDPOINT";

pub fn test_windows_local_agent_history() -> Builder {
    let mut server = mockito::Server::new();
    let url = format!("{}/private/v1", server.url());
    let (release, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let follow_up_result = completion_mock(&mut server, FOLLOW_UP)
        .with_body_from_request(|request| {
            let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            let messages = body["messages"].as_array().unwrap();
            let last = messages.last().unwrap();
            if !has_message(&body, "user", FIRST_PROMPT)
                || !has_message(&body, "assistant", FIRST_REPLY)
                || !has_message(&body, "user", WRITE_PROMPT)
            {
                return Vec::new();
            }
            if last["role"] == "user" {
                sse_tool("read", json!({"path":"original.txt"})).into_bytes()
            } else if last["role"] == "tool"
                && last["content"].to_string().contains(ORIGINAL_RECEIPT)
            {
                sse_reply(FOLLOW_UP_REPLY).into_bytes()
            } else {
                Vec::new()
            }
        })
        .expect(2)
        .create();
    let waiting_for_final_reply = completion_mock(&mut server, CRASH_RECEIPT)
        .with_chunked_body(move |writer| {
            writer.write_all(sse_chunk(json!({"role": "assistant"}), None).as_bytes())?;
            writer
                .write_all(sse_chunk(json!({"content": PENDING_FINAL_REPLY}), None).as_bytes())?;
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(40));
            Ok(())
        })
        .expect(1)
        .create();
    let write = completion_mock(&mut server, WRITE_PROMPT)
        .with_body(sse_tool("powershell", json!({
            "command": format!(
                "Add-Content -LiteralPath 'effects.txt' -Value 'once'; Write-Output '{CRASH_RECEIPT}'"
            ),
        })))
        .expect(1)
        .create();
    let first_result = completion_mock(&mut server, ORIGINAL_RECEIPT)
        .with_body(sse_reply(FIRST_REPLY))
        .expect(1)
        .create();
    let first = completion_mock(&mut server, FIRST_PROMPT)
        .with_body(sse_tool("read", json!({"path":"original.txt"})))
        .expect(1)
        .create();

    let output = Command::new(std::env::current_exe().unwrap())
        .arg("test_windows_local_agent_history_checkpoint")
        .env(ENDPOINT_ENV, &url)
        .output()
        .expect("Could not launch the first Warp process");
    let _ = release.send(());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(CHECKPOINT_EXIT),
        "The first Warp process did not stop at the checkpoint.\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr),
    );
    first.assert();
    first_result.assert();
    write.assert();
    let expected_requests = [
        first,
        first_result,
        write,
        waiting_for_final_reply,
        follow_up_result,
    ];
    let checkpoint = stdout
        .lines()
        .find_map(|line| line.strip_prefix(CHECKPOINT_LINE))
        .expect("The first process did not print its history checkpoint");
    let (conversation_id, saved_profile): (String, PathBuf) =
        serde_json::from_str(checkpoint).unwrap();
    let effects = saved_profile.join("local-agent-test-project/effects.txt");
    let restore = reopen_local_agent_history(&conversation_id);

    local_agent_builder(url, move |_| copy_history(&saved_profile, &conversation_id))
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(
            restore
                .set_timeout(Duration::from_secs(20))
                .add_named_assertion(
                    "The previous answer remains visible",
                    assert_exchange_text_contains(0, FIRST_REPLY),
                )
                .add_named_assertion(
                    "The completed file read remains in the transcript",
                    assert_exchange_action_result(0, |result| {
                        let text = result.to_string();
                        text.starts_with("Read files: ") && text.contains("original.txt")
                    }),
                )
                .add_named_assertion(
                    "The abandoned turn shows the interrupted outcome",
                    assert_active_agent_error_contains("This turn was interrupted."),
                ),
        )
        .with_step(
            new_step_with_default_assertions("Send an explicit follow-up to the original project")
                .with_typed_characters(&[FOLLOW_UP])
                .with_keystrokes(&["enter"])
                .set_timeout(Duration::from_secs(30))
                .add_named_assertion(
                    "The next reply appears in the reopened transcript",
                    assert_any_exchange_text(|text| text.contains(FOLLOW_UP_REPLY)),
                )
                .add_named_assertion("The previous write was applied once", move |_, _| {
                    let _keep_server_alive = &server;
                    if !expected_requests.iter().all(mockito::Mock::matched) {
                        return AssertionOutcome::failure(
                            "The private endpoint received an unexpected number of requests"
                                .to_owned(),
                        );
                    }
                    assert_one_write(&effects)
                }),
        )
}

pub fn test_windows_local_agent_history_checkpoint() -> Builder {
    let url = std::env::var(ENDPOINT_ENV).expect("Run test_windows_local_agent_history");
    local_agent_builder(url, |project| {
        std::fs::write(project.join("original.txt"), ORIGINAL_RECEIPT).unwrap();
    })
    .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
    .with_step(execute_command_successfully(
        "Set-Location -LiteralPath $env:WARP_LOCAL_AGENT_TEST_PROJECT",
    ))
    .with_step(
        new_step_with_default_assertions("Finish a turn in the original project")
            .with_typed_characters(&[FIRST_PROMPT])
            .with_keystrokes(&["ctrl-shift-enter"])
            .set_timeout(Duration::from_secs(30))
            .add_named_assertion(
                "The first answer appears",
                assert_exchange_text_contains(0, FIRST_REPLY),
            ),
    )
    .with_step(
        new_step_with_default_assertions("Write a file before interrupting the process")
            .with_typed_characters(&[WRITE_PROMPT])
            .with_keystrokes(&["enter"])
            .set_timeout(Duration::from_secs(30))
            .add_named_assertion(
                "The final reply remains in progress",
                assert_streaming_agent_text(PENDING_FINAL_REPLY),
            )
            .add_named_assertion("The tool changed the original project", |_, _| {
                assert_one_write(&fixture_project().join("effects.txt"))
            }),
    )
    .with_step(checkpoint_active_local_agent_conversation(move |id| {
        let checkpoint = serde_json::to_string(&(id, paths::state_dir())).unwrap();
        println!("{CHECKPOINT_LINE}{checkpoint}");
        std::io::stdout().flush().unwrap();
        process::exit(CHECKPOINT_EXIT);
    }))
}

fn completion_mock(server: &mut mockito::Server, marker: &str) -> mockito::Mock {
    server
        .mock("POST", "/private/v1/chat/completions")
        .match_body(Matcher::Regex(marker.to_owned()))
        .with_header("content-type", "text/event-stream")
}

fn assert_one_write(path: &Path) -> AssertionOutcome {
    match std::fs::read_to_string(path) {
        Ok(text) if text.lines().eq(["once"]) => AssertionOutcome::Success,
        Ok(text) => {
            AssertionOutcome::immediate_failure(format!("Expected one write, found {text:?}"))
        }
        Err(error) => AssertionOutcome::failure(format!("Waiting for the write: {error}")),
    }
}

fn copy_history(saved_profile: &Path, conversation_id: &str) {
    let profile = paths::state_dir();
    for file in ["warp.sqlite", "warp.sqlite-wal"] {
        let source = saved_profile.join(file);
        if source.is_file() {
            std::fs::copy(source, profile.join(file)).unwrap();
        }
    }
    let session = PathBuf::from("local-agent/sessions/windows").join(conversation_id);
    std::fs::create_dir_all(profile.join(&session)).unwrap();
    std::fs::copy(
        saved_profile.join(&session).join("history.jsonl"),
        profile.join(session).join("history.jsonl"),
    )
    .unwrap();
}
