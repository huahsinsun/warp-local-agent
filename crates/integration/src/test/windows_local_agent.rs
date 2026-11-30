mod history;
mod stream_fixture;

pub use history::{
    test_windows_local_agent_history, test_windows_local_agent_history_checkpoint,
};

use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
pub use stream_fixture::test_windows_local_agent_stream_interruption;
use sysinfo::{Pid, ProcessesToUpdate, System};
use warp::integration_testing::agent_mode::{
    AGENT_STOP_BUTTON_POSITION_ID, ConversationTarget, assert_active_agent_cancelled,
    assert_active_agent_prompt_queue, assert_any_exchange_action_result, assert_any_exchange_text,
    assert_conversation_reads_file, assert_exchange_text_contains,
};
use warp::integration_testing::step::new_step_with_default_assertions;
use warp::integration_testing::terminal::{
    execute_command_successfully, execute_long_running_command_for_pane,
    wait_until_bootstrapped_single_pane_for_tab,
};
use warp_core::channel::ChannelState;
use warp_core::paths;
use warpui_core::integration::{AssertionOutcome, TestSetupUtils};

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

// Runs against installed Pi on Windows. The shared CI runners do not supply that installation.
pub fn test_windows_local_agent_development_tools() -> Builder {
    const PROMPT: &str = "Read app.txt, edit its first line, and run the project test.";
    const REPLY: &str = "The edit is on disk, the locked file was protected, and the PowerShell test exited with code 23.";
    const COMMAND: &str = "Add-Content -LiteralPath 'fixture-invocations.txt' -Value 'test'; & './test.ps1'; exit $LASTEXITCODE";
    let mut server = mockito::Server::new();
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let mock = server
        .mock("POST", "/private/v1/chat/completions")
        .match_body(mockito::Matcher::PartialJson(json!({
            "model": "fixture-qwen",
            "stream": true,
        })))
        .with_header("content-type", "text/event-stream")
        .with_body_from_request({
            let requests = requests.clone();
            move |request| {
                let mut requests = requests.lock().unwrap();
                let request: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
                let reply = match requests.len() {
                    0 => sse_tool("read", json!({"path": "app.txt"})),
                    1 if tool_message_contains(&request, "before")
                        && tool_message_contains(&request, "preexisting edit") =>
                    {
                        sse_tool(
                            "edit",
                            json!({"path": "app.txt", "edits": [{"oldText": "before", "newText": "after"}]}),
                        )
                    }
                    2 if tool_message_contains(&request, "Successfully replaced") => {
                        sse_tool("powershell", json!({"command": COMMAND}))
                    }
                    3 if tool_message_contains(&request, "tested after")
                        && tool_message_contains(&request, "Command exited with code 23") =>
                    {
                        sse_tool("edit", json!({"path": "locked.txt", "edits": [{"oldText": "locked", "newText": "changed"}]}))
                    }
                    4 if tool_message_contains(&request, "locked.txt") => sse_reply(REPLY),
                    _ => sse_reply("The requested tool result was missing from the model input."),
                };
                requests.push(request);
                reply.into_bytes()
            }
        })
        .expect(5)
        .create();

    let locked_file = Arc::new(Mutex::new(None));
    let file_lock = locked_file.clone();
    local_agent_builder(format!("{}/private/v1", server.url()), move |project| {
        std::fs::write(project.join("app.txt"), "before\npreexisting edit\n").unwrap();
        std::fs::write(
            project.join("test.ps1"),
            "Write-Output \"$($PSVersionTable.PSEdition) tested $((Get-Content -LiteralPath 'app.txt')[0])\"\nexit 23\n",
        )
        .unwrap();
        let path = project.join("locked.txt");
        std::fs::write(&path, "locked\n").unwrap();
        *file_lock.lock().unwrap() = Some(std::fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap());
    })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(execute_command_successfully("Set-Location -LiteralPath $env:WARP_LOCAL_AGENT_TEST_PROJECT"))
        .with_step(
            new_step_with_default_assertions("Run a file edit and the project test through Pi")
                .with_typed_characters(&[PROMPT])
                .with_keystrokes(&["ctrl-shift-enter"])
                .set_timeout(Duration::from_secs(45))
                .add_named_assertion(
                    "The final answer reflects the test result that Pi sent to the endpoint",
                    assert_any_exchange_text(|text| text.contains(REPLY)),
                )
                .add_named_assertion("The edit is on disk and the test ran once", move |_, _| {
                    let _keep_server_alive = &server;
                    let _keep_exclusive_file_lock_alive = &locked_file;
                    let source = std::fs::read_to_string(fixture_project().join("app.txt"));
                    let invocations = std::fs::read_to_string(fixture_project().join("fixture-invocations.txt"));
                    if mock.matched()
                        && source.as_deref().is_ok_and(|text| text == "after\npreexisting edit\n")
                        && invocations.as_ref().is_ok_and(|text| text.lines().eq(["test"]))
                    {
                        AssertionOutcome::Success
                    } else {
                        AssertionOutcome::failure(format!(
                            "Expected the edited file and a single test invocation, got {source:?} and {invocations:?}"
                        ))
                    }
                })
                .add_named_assertion(
                    "The native transcript contains the completed file read",
                    assert_conversation_reads_file(ConversationTarget::Active, |path| {
                        path.ends_with("app.txt")
                    }),
                )
                .add_named_assertion(
                    "The native transcript contains the actual diff",
                    assert_any_exchange_action_result(|result| {
                        let text = result.to_string();
                        text.contains("-before") && text.contains("+after")
                    }),
                )
                .add_named_assertion(
                    "The native transcript contains PowerShell output and exit code 23",
                    assert_any_exchange_action_result(|result| {
                        let text = result.to_string();
                        text.contains("tested after") && text.contains("Exit code 23")
                    }),
                )
                .add_named_assertion(
                    "The operating system's refused file edit reaches the transcript",
                    assert_any_exchange_action_result(|result| {
                        result.is_failed() && result.to_string().contains("locked.txt")
                    }),
                ),
        )
}

pub fn test_windows_local_agent_stop_clears_queue() -> Builder {
    const RUN: &str = "Start a project test with a child process.";
    const QUEUED: &str = "Write queued-should-not-exist.txt.";
    let requests = Arc::new(AtomicUsize::new(0));
    let received = requests.clone();
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/private/v1/chat/completions")
        .with_header("content-type", "text/event-stream")
        .with_body_from_request(move |request| {
            received.fetch_add(1, Ordering::Relaxed);
            let request: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            let last = request["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .unwrap();
            let last_prompt = last["content"].to_string();
            if last["role"] == "user" && last_prompt.contains(QUEUED) {
                sse_tool(
                    "write",
                    json!({"path": "queued-should-not-exist.txt", "content": "unexpected"}),
                )
            } else if last["role"] == "user" && last_prompt.contains(RUN) {
                sse_tool("powershell", json!({"command": "& './wait.ps1'"}))
            } else {
                sse_reply("An unexpected continuation reached the endpoint.")
            }
            .into_bytes()
        })
        .expect(1)
        .create();

    local_agent_builder(format!("{}/private/v1", server.url()), |project| {
        std::fs::write(
            project.join("wait.ps1"),
            concat!(
                "$ErrorActionPreference = 'Stop'\n",
                "Set-Content -LiteralPath 'completed-before-stop.txt' -Value 'saved'\n",
                "$PID | Set-Content -LiteralPath 'agent-shell.pid'\n",
                "$child = Start-Process -WindowStyle Hidden -FilePath (Get-Process -Id $PID).Path ",
                "-ArgumentList '-NoProfile', '-Command', 'Start-Sleep -Seconds 120' -PassThru\n",
                "$child.Id | Set-Content -LiteralPath 'agent-child.pid'\n",
                "Start-Sleep -Seconds 120\n",
                "Set-Content -LiteralPath 'unexpected-completion.txt' -Value 'escaped'\n",
            ),
        )
        .unwrap();
    })
    .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
    .with_step(execute_command_successfully(
        "Set-Location -LiteralPath $env:WARP_LOCAL_AGENT_TEST_PROJECT",
    ))
    .with_step(new_step_with_default_assertions("Open a separate PowerShell tab").with_keystrokes(&["ctrl-shift-T"]))
    .with_step(wait_until_bootstrapped_single_pane_for_tab(1))
    .with_step(execute_long_running_command_for_pane(1, 0, concat!(
        "$PID | Set-Content -LiteralPath (Join-Path $env:WARP_LOCAL_AGENT_TEST_PROJECT 'manual-shell.pid'); ",
        "Write-Output 'Manual terminal is running'; Start-Sleep -Seconds 120",
    )))
    .with_step(new_step_with_default_assertions("Return to the project's PowerShell tab").with_keystrokes(&["ctrl-1"]))
    .with_step(
        new_step_with_default_assertions("Start the project test with a real child process")
            .with_typed_characters(&[RUN])
            .with_keystrokes(&["ctrl-shift-enter"])
            .set_timeout(Duration::from_secs(30))
            .add_named_assertion("Both Pi tool processes and the manual terminal are alive", |_, _| {
                assert_stop_processes(false)
            }),
    )
    .with_step(
        new_step_with_default_assertions("Queue a follow-up behind the running test")
            .with_typed_characters(&[QUEUED])
            .with_keystrokes(&["enter"])
            .add_named_assertion("The follow-up is visible in the prompt queue", assert_active_agent_prompt_queue(&[QUEUED])),
    )
    .with_step(
        new_step_with_default_assertions("Click Stop while the test is running")
            .with_click_on_saved_position(AGENT_STOP_BUTTON_POSITION_ID)
            .set_timeout(Duration::from_secs(12))
            .add_named_assertion("The panel reports that the turn stopped", assert_active_agent_cancelled())
            .add_named_assertion("Stop removed the queued follow-up", assert_active_agent_prompt_queue(&[]))
            .add_named_assertion("The tool process tree exited and the manual terminal is alive", |_, _| {
                assert_stop_processes(true)
            })
            .add_named_assertion("No queued inference began and the completed write is intact", move |_, _| {
                let _keep_server_alive = &server;
                let count = requests.load(Ordering::Relaxed);
                if count != 1 || !mock.matched() {
                    return AssertionOutcome::immediate_failure(format!("Expected only the original model request, got {count}"));
                }
                let project = fixture_project();
                if std::fs::read_to_string(project.join("completed-before-stop.txt"))
                    .is_ok_and(|content| content.trim() == "saved")
                    && !project.join("queued-should-not-exist.txt").exists()
                    && !project.join("unexpected-completion.txt").exists()
                {
                    AssertionOutcome::Success
                } else {
                    AssertionOutcome::immediate_failure("The stopped task must keep completed writes and never send the queued prompt".to_owned())
                }
            }),
    )
}

fn assert_stop_processes(stopped: bool) -> AssertionOutcome {
    let project = fixture_project();
    let pids = ["agent-shell.pid", "agent-child.pid", "manual-shell.pid"].map(|file| {
        std::fs::read_to_string(project.join(file))
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            .map(Pid::from_u32)
    });
    let [Some(shell), Some(child), Some(manual)] = pids else {
        return AssertionOutcome::failure(format!(
            "Waiting for the three process IDs, got {pids:?}"
        ));
    };
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::Some(&[shell, child, manual]), true);
    let live = [shell, child, manual].map(|pid| system.process(pid).is_some());
    if live == [!stopped, !stopped, true] {
        AssertionOutcome::Success
    } else {
        AssertionOutcome::failure(format!(
            "Expected process existence [{}, {}, true], found {live:?}",
            !stopped, !stopped
        ))
    }
}

fn fixture_project() -> PathBuf {
    paths::state_dir().join("local-agent-test-project")
}

fn local_agent_builder(base_url: String, mut setup: impl FnMut(PathBuf) + 'static) -> Builder {
    Builder::new()
        .with_isolated_windows_profile()
        .with_real_display()
        .with_setup(move |utils: &mut TestSetupUtils| {
            ChannelState::enable_accountless();
            let config_dir = paths::state_dir().join("local-agent");
            std::fs::create_dir_all(&config_dir).unwrap();
            std::fs::write(
                config_dir.join("windows.json"),
                json!({"endpoint": base_url, "model": "fixture-qwen"}).to_string(),
            )
            .unwrap();
            let project = fixture_project();
            std::fs::create_dir_all(&project).unwrap();
            utils.set_env("WARP_LOCAL_AGENT_TEST_PROJECT", project.to_str());
            setup(project);
        })
}

fn tool_message_contains(request: &Value, text: &str) -> bool {
    request["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["role"] == "tool"
                && (message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(text))
                    || message["content"].as_array().is_some_and(|parts| {
                        parts.iter().any(|part| {
                            part["text"]
                                .as_str()
                                .is_some_and(|content| content.contains(text))
                        })
                    }))
        })
    })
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

fn sse_chunk(delta: Value, finish_reason: Option<&str>) -> String {
    let data = json!({
        "id": "fixture-answer",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "fixture-qwen",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
    });
    format!("data: {data}\n\n")
}

fn sse_reply(reply: &str) -> String {
    let (start, end) = reply.split_at(7);
    format!(
        "{}{}{}{}data: [DONE]\n\n",
        sse_chunk(json!({"role": "assistant"}), None),
        sse_chunk(json!({"content": start}), None),
        sse_chunk(json!({"content": end}), None),
        sse_chunk(json!({}), Some("stop")),
    )
}

fn sse_tool(name: &str, args: Value) -> String {
    let (prefix, suffix) = sse_tool_parts(name, args);
    format!(
        "{}{prefix}{suffix}",
        sse_chunk(json!({"role": "assistant"}), None)
    )
}

fn sse_tool_parts(name: &str, args: Value) -> (String, String) {
    let args = args.to_string();
    let (first, rest) = args.split_at(args.floor_char_boundary(args.len() / 2));
    let prefix = sse_chunk(
        json!({"tool_calls": [{"index": 0, "id": format!("call_{name}"), "type": "function", "function": {"name": name, "arguments": first}}]}),
        None,
    );
    let suffix = format!(
        "{}{}data: [DONE]\n\n",
        sse_chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": rest}}]}),
            None
        ),
        sse_chunk(json!({}), Some("tool_calls")),
    );
    (prefix, suffix)
}
