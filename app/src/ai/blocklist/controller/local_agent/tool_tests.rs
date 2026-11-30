use serde_json::json;
use warp_multi_agent_api::call_mcp_tool_result::success::result::Result as Content;

use super::*;

#[test]
fn successful_write_shows_the_file_text_when_pi_omits_the_patch() {
    let contents = "first line\n  second line\n";
    let mut call = PiToolCall::new(
        "write".to_owned(),
        json!({"path": "file", "content": contents}),
    );
    let result = call
        .finish(Some(PiToolResult {
            output: "Successfully wrote to file".to_owned(),
            exit_code: None,
            diff: None,
            is_error: false,
        }))
        .unwrap();
    let Some(ToolResult::CallMcpTool(result)) = result.result else {
        panic!("expected an external tool result")
    };
    let Some(call_mcp_tool_result::Result::Success(success)) = result.result else {
        panic!("expected a successful write")
    };
    let Some(Content::Text(text)) = &success.results[0].result else {
        panic!("expected text output")
    };
    assert_eq!(
        text.text,
        format!("Successfully wrote to file\n\nWritten content\n{contents}")
    );
}
