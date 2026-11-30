use prost_types::value::Kind;
use serde_json::Value;
use uuid::Uuid;
use warp_multi_agent_api::message::tool_call::read_files::File as ReadFilesFile;
use warp_multi_agent_api::message::tool_call::{CallMcpTool, ReadFiles, Tool};
use warp_multi_agent_api::message::tool_call_result::Result as ToolResult;
use warp_multi_agent_api::message::{ToolCall, ToolCallResult};
use warp_multi_agent_api::{
    CallMcpToolResult, FileContent, FileContentLineRange, ReadFilesResult, call_mcp_tool_result,
    read_files_result,
};

use crate::ai::agent::api::serde_json_to_prost;
use crate::ai::local_agent::PiToolResult;

pub(super) struct PiToolCall {
    id: String,
    tool: Tool,
    write_content: Option<String>,
    partial_output: String,
    finished: bool,
}

impl PiToolCall {
    pub fn new(name: String, mut args: Value) -> Self {
        let mut write_content = None;
        let tool = match (name.as_str(), args["path"].as_str()) {
            ("read", Some(path)) => Tool::ReadFiles(ReadFiles {
                files: vec![ReadFilesFile {
                    name: path.to_owned(),
                    line_ranges: read_range(&args).into_iter().collect(),
                }],
            }),
            _ => {
                // Pi's patch carries the applied edit. The proposed replacement text can be
                // large and would appear twice if included with the request.
                if matches!(name.as_str(), "write" | "edit")
                    && let Some(args) = args.as_object_mut()
                {
                    if name == "write"
                        && let Some(Value::String(content)) = args.remove("content")
                    {
                        write_content = Some(content);
                    }
                    args.retain(|key, _| key == "path");
                }
                let args = serde_json_to_prost(args)
                    .ok()
                    .and_then(|value| match value.kind? {
                        Kind::StructValue(args) => Some(args),
                        _ => None,
                    });
                Tool::CallMcpTool(CallMcpTool {
                    name,
                    args,
                    ..Default::default()
                })
            }
        };
        Self {
            id: Uuid::new_v4().to_string(),
            tool,
            write_content,
            partial_output: String::new(),
            finished: false,
        }
    }

    pub fn announcement(&self) -> ToolCall {
        ToolCall {
            tool_call_id: self.id.clone(),
            tool: Some(self.tool.clone()),
        }
    }

    pub fn update(&mut self, output: String) {
        if !self.finished && !output.is_empty() {
            self.partial_output = output;
        }
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn finish(&mut self, result: Option<PiToolResult>) -> Option<ToolCallResult> {
        if self.finished {
            return None;
        }
        self.finished = true;
        let partial_output = std::mem::take(&mut self.partial_output);
        let (output, failed) = if let Some(result) = result {
            let mut output = if result.output.is_empty() {
                partial_output
            } else {
                result.output
            };
            if let Some(diff) = result.diff.filter(|diff| !diff.is_empty()) {
                output.push_str("\n\n");
                output.push_str(&diff);
            } else if !result.is_error
                && let Some(content) = self.write_content.take()
            {
                output.push_str("\n\nWritten content\n");
                output.push_str(&content);
            }
            if let Tool::CallMcpTool(tool) = &self.tool
                && matches!(tool.name.as_str(), "powershell" | "bash")
            {
                let exit_code = result.exit_code.or_else(|| {
                    // Older Pi versions include the non-zero code only in the tool text.
                    if result.is_error {
                        output
                            .lines()
                            .last()?
                            .strip_prefix("Command exited with code ")?
                            .parse()
                            .ok()
                    } else {
                        Some(0)
                    }
                });
                if let Some(code) = exit_code {
                    output = format!("Exit code {code}\n\n{output}");
                }
            }
            (output, result.is_error)
        } else {
            (
                format!(
                    "Pi stopped before reporting a result. The outcome is unknown.\n\n{partial_output}"
                ),
                true,
            )
        };
        let result = match &self.tool {
            Tool::ReadFiles(read) => read_result(&read.files[0], output, failed),
            _ => external_result(output, failed),
        };
        Some(ToolCallResult {
            tool_call_id: self.id.clone(),
            context: None,
            result: Some(result),
        })
    }
}

fn read_range(args: &Value) -> Option<FileContentLineRange> {
    let limit = args["limit"].as_u64()?;
    let start = args["offset"].as_u64().unwrap_or(1).max(1);
    let end = start.saturating_add(limit.saturating_sub(1));
    Some(FileContentLineRange {
        start: u32::try_from(start).ok()?,
        end: u32::try_from(end).ok()?,
    })
}

fn read_result(file: &ReadFilesFile, output: String, failed: bool) -> ToolResult {
    let result = if failed {
        read_files_result::Result::Error(read_files_result::Error { message: output })
    } else {
        read_files_result::Result::TextFilesSuccess(read_files_result::TextFilesSuccess {
            files: vec![FileContent {
                file_path: file.name.clone(),
                content: output,
                line_range: file.line_ranges.first().copied(),
            }],
            failed_reads: Vec::new(),
        })
    };
    ToolResult::ReadFiles(ReadFilesResult {
        result: Some(result),
    })
}

fn external_result(output: String, failed: bool) -> ToolResult {
    use call_mcp_tool_result::success::result::{Result as Content, Text};

    let result = if failed {
        call_mcp_tool_result::Result::Error(call_mcp_tool_result::Error { message: output })
    } else {
        call_mcp_tool_result::Result::Success(call_mcp_tool_result::Success {
            results: vec![call_mcp_tool_result::success::Result {
                result: Some(Content::Text(Text { text: output })),
            }],
        })
    };
    ToolResult::CallMcpTool(CallMcpToolResult {
        result: Some(result),
    })
}

#[cfg(test)]
#[path = "tool_tests.rs"]
mod tests;
