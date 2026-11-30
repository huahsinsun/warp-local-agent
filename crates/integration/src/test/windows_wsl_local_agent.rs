use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use warp::integration_testing::agent_mode::{
    assert_exchange_text_contains, assert_exchange_text_in_tab, configure_local_agent_wsl_model,
    open_wsl_tab,
};
use warp::integration_testing::step::new_step_with_default_assertions_for_pane;
use warp::integration_testing::terminal::util::ExpectedExitStatus;
use warp::integration_testing::terminal::{
    execute_command_for_single_terminal_in_tab, wait_until_bootstrapped_single_pane_for_tab,
};
use warp::integration_testing::workspace::assert_focused_tab_index;
use warp_core::channel::ChannelState;
use warp_core::paths;
use warpui_core::integration::AssertionOutcome;

use crate::Builder;

const WINDOWS_CONTENT: &str = "sentinel-from-windows";
const WSL_CONTENT: &str = "sentinel-from-wsl";
const WINDOWS_REPLY: &str = "Read the Windows project.";
const WSL_REPLY: &str = "Read the WSL project.";

// This case needs a registered WSL distro with systemd, real Pi in both systems, and
// WSL access to the Windows loopback interface. It is run by the manual Windows runner.
pub fn test_windows_wsl_local_agent() -> Builder {
    let distro = std::env::var("WARP_TEST_WSL_DISTRO").unwrap_or_else(|_| "Ubuntu".to_owned());
    let user = run_wsl(&distro, &["/usr/bin/id", "-un"]);
    let root = run_wsl(
        &distro,
        &["/usr/bin/mktemp", "-d", "/tmp/warp-agent-test.XXXXXXXX"],
    );
    let pi = run_wsl(&distro, &["/bin/bash", "-ic", "command -v pi"]);
    let node = run_wsl(&distro, &["/bin/bash", "-ic", "command -v node"]);
    let node_dir = node
        .rsplit_once('/')
        .expect("Linux Node must be installed")
        .0;
    let project = format!("{root}/研发 同名项目");
    let venv = format!("{project}/.venv");
    let pi_dir = format!("{root}/system-bin");
    run_wsl(&distro, &["/usr/bin/mkdir", "--", &project, &pi_dir]);
    run_wsl(
        &distro,
        &["/usr/bin/ln", "-s", "--", &pi, &format!("{pi_dir}/pi")],
    );
    run_wsl(
        &distro,
        &["/usr/bin/python3", "-m", "venv", "--without-pip", &venv],
    );
    run_wsl(
        &distro,
        &[
            "/bin/sh",
            "-c",
            "printf '%s\\n' \"$1\" > \"$2\"",
            "fixture",
            WSL_CONTENT,
            &format!("{project}/sentinel.txt"),
        ],
    );

    let mut server = mockito::Server::new();
    let windows_results = Arc::new(Mutex::new(Vec::new()));
    let wsl_results = Arc::new(Mutex::new(Vec::new()));
    let windows = tool_round_trip(
        &mut server,
        "windows",
        "powershell",
        "Get-Content -LiteralPath sentinel.txt",
        WINDOWS_REPLY,
        windows_results.clone(),
    );
    let wsl = tool_round_trip(
        &mut server,
        "wsl",
        "bash",
        "python -c 'import sys; print(sys.executable)' && cat sentinel.txt",
        WSL_REPLY,
        wsl_results.clone(),
    );
    let windows_endpoint = format!("{}/windows/v1", server.url());
    let wsl_endpoint = format!("{}/wsl/v1", server.url());
    let setup_root = root.clone();
    let cleanup_distro = distro.clone();
    let command = format!(
        "HISTFILE='{root}/terminal-history'; export PATH='{pi_dir}:{node_dir}:/usr/bin:/bin'; cd -- '{project}' && . .venv/bin/activate && printf 'wsl-project-ready\\n'",
    );

    Builder::new()
        .with_isolated_windows_profile()
        .with_real_display()
        .with_setup(move |utils| {
            ChannelState::enable_accountless();
            utils.set_env("WARP_LOCAL_AGENT_WSL_TEST_DIR", Some(&setup_root));
            let project = paths::home_dir().unwrap().join("研发 同名项目");
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(project.join("sentinel.txt"), WINDOWS_CONTENT).unwrap();
            let configs = paths::state_dir().join("local-agent");
            std::fs::create_dir_all(&configs).unwrap();
            std::fs::write(
                configs.join("windows.json"),
                json!({"endpoint": windows_endpoint, "model": "fixture-windows"}).to_string(),
            ).unwrap();
        })
        .with_cleanup(move |_| {
            if root.starts_with("/tmp/warp-agent-test.") {
                run_wsl(&cleanup_distro, &["/usr/bin/rm", "-rf", "--", &root]);
            }
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(configure_local_agent_wsl_model(distro.clone(), user, wsl_endpoint, "fixture-wsl".to_owned()))
        .with_step(execute_command_for_single_terminal_in_tab(
            0, "Set-Location -LiteralPath (Join-Path $HOME '研发 同名项目'); Write-Output 'windows-project-ready'".to_owned(),
            ExpectedExitStatus::Success, "windows-project-ready".to_owned(),
        ))
        .with_step(new_step_with_default_assertions_for_pane("Open Local Agent from PowerShell", 0, 0)
            .with_typed_characters(&["Read this project's sentinel."])
            .with_keystrokes(&["ctrl-shift-enter"])
            .set_timeout(Duration::from_secs(30))
            .add_named_assertion("The Windows result stays in the first tab", assert_exchange_text_contains(0, WINDOWS_REPLY)))
        .with_step(open_wsl_tab(distro))
        .with_step(wait_until_bootstrapped_single_pane_for_tab(1))
        .with_step(execute_command_for_single_terminal_in_tab(
            1, command, ExpectedExitStatus::Success, "wsl-project-ready".to_owned(),
        ))
        .with_step(new_step_with_default_assertions_for_pane("Open Local Agent from WSL", 1, 0)
            .add_named_assertion("The WSL tab is focused", assert_focused_tab_index(1))
            .with_typed_characters(&["Read this project's sentinel using the active virtualenv."])
            .with_keystrokes(&["ctrl-shift-enter"])
            .set_timeout(Duration::from_secs(30))
            .add_named_assertion("The WSL result stays in the originating tab", assert_exchange_text_in_tab(1, 0, |text| text.contains(WSL_REPLY)))
            .add_named_assertion("The two endpoints received distinct project data and the activated Python path", move |_, _| {
                let _keep_server_alive = &server;
                let windows_results = windows_results.lock().unwrap();
                let wsl_results = wsl_results.lock().unwrap();
                if !windows.matched() || !wsl.matched() {
                    return AssertionOutcome::failure("Waiting for both model tool continuations".to_owned());
                }
                let expected_python = format!("{venv}/bin/python");
                if windows_results.len() != 1 || !windows_results[0].contains(WINDOWS_CONTENT)
                    || wsl_results.len() != 1 || !wsl_results[0].contains(WSL_CONTENT)
                    || !wsl_results[0].contains(&expected_python)
                {
                    return AssertionOutcome::immediate_failure("Each model should receive only its own project's tool data and the WSL tool should use the activated Python".to_owned());
                }
                AssertionOutcome::Success
            }))
}

fn run_wsl(distro: &str, args: &[&str]) -> String {
    let output = Command::new("wsl.exe")
        .args(["--distribution", distro, "--cd", "/", "--exec"])
        .args(args)
        .output()
        .expect("could not launch WSL test fixture");
    assert!(
        output.status.success(),
        "WSL test fixture setup failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn tool_round_trip(
    server: &mut mockito::Server,
    name: &str,
    tool: &'static str,
    command: &'static str,
    reply: &'static str,
    results: Arc<Mutex<Vec<String>>>,
) -> mockito::Mock {
    let model = format!("fixture-{name}");
    server.mock("POST", format!("/{name}/v1/chat/completions").as_str())
        .match_body(mockito::Matcher::PartialJson(json!({"model": model, "stream": true})))
        .match_header("authorization", mockito::Matcher::Missing)
        .with_header("content-type", "text/event-stream")
        .with_body_from_request(move |request| {
            let request: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            let tool_message = request["messages"].as_array().unwrap().iter()
                .find(|message| message["role"] == "tool");
            let (delta, finish) = if let Some(message) = tool_message {
                results.lock().unwrap().push(message["content"].to_string());
                (json!({"content": reply}), "stop")
            } else {
                (json!({"tool_calls": [{
                    "index": 0, "id": "call_fixture_read", "type": "function",
                    "function": { "name": tool, "arguments": json!({"command": command}).to_string() },
                }]}), "tool_calls")
            };
            let chunk = |delta: Value, finish_reason: Option<&str>| {
                let data = json!({
                    "id": "fixture", "object": "chat.completion.chunk", "created": 1, "model": model,
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
                });
                format!("data: {data}\n\n")
            };
            format!("{}{}{}data: [DONE]\n\n", chunk(json!({"role": "assistant"}), None), chunk(delta, None), chunk(json!({}), Some(finish))).into_bytes()
        }).expect(2).create()
}
