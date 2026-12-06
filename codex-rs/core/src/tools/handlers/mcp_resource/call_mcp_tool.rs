use std::sync::Arc;
use std::time::Instant;

use crate::function_tool::FunctionCallError;
use crate::mcp_tool_call::handle_mcp_tool_call;
use crate::original_image_detail::can_request_original_image_detail;
use crate::tools::context::McpToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::mcp_resource_spec::create_call_mcp_tool;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

use super::CallMcpToolArgs;
use super::normalize_required_string;
use super::parse_args;
use super::parse_arguments;

pub struct CallMcpToolHandler;

impl ToolExecutor<ToolInvocation> for CallMcpToolHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("call_mcp_tool")
    }

    fn spec(&self) -> ToolSpec {
        create_call_mcp_tool()
    }

    fn handle<'a>(&'a self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'a>
    where
        ToolInvocation: 'a,
    {
        Box::pin(self.handle_call(invocation))
    }
}

impl CallMcpToolHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let originating_call = invocation.originating_call().await;
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            call_id,
            tool_name,
            source,
            payload,
            ..
        } = invocation;

        let payload = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(
                    "call_mcp_tool handler received unsupported payload".to_string(),
                ));
            }
        };

        let args: CallMcpToolArgs = parse_args(parse_arguments(payload.as_str())?)?;
        let server = normalize_required_string("server", args.server)?;
        let tool = normalize_required_string("tool", args.tool)?;
        let arguments = serde_json::to_string(&args.arguments).map_err(|err| {
            FunctionCallError::RespondToModel(format!(
                "failed to serialize MCP tool arguments: {err}"
            ))
        })?;

        session.wait_for_mcp_server(&server).await;
        let Some(tool_info) = session
            .services
            .mcp_runtime
            .latest_list_all_tools()
            .await
            .into_iter()
            .find(|info| info.server_name == server && info.tool.name.as_ref() == tool)
        else {
            return Err(FunctionCallError::RespondToModel(format!(
                "MCP tool `{server}/{tool}` is not available to the model"
            )));
        };
        let prepared_call = session.prepare_mcp_call(&tool_info).await;
        let result_metadata_capture_allowed = session
            .services
            .analytics_events_client
            .is_enabled()
            && prepared_call
                .as_ref()
                .is_some_and(codex_mcp::PreparedMcpCall::is_host_owned_apps);
        let truncation_policy = prepared_call
            .as_ref()
            .and_then(codex_mcp::PreparedMcpCall::output_token_limit)
            .map(codex_utils_output_truncation::TruncationPolicy::Tokens)
            .unwrap_or(step_context.settings.model_info.truncation_policy.into());

        let started = Instant::now();
        let result = handle_mcp_tool_call(
            Arc::clone(&session),
            &step_context,
            &cancellation_token,
            call_id,
            originating_call,
            &tool_info,
            prepared_call,
            HookToolName::new(format!("mcp__{server}__{tool}")),
            tool_name,
            &source,
            arguments,
        )
        .await;

        Ok(boxed_tool_output(McpToolOutput {
            result: result.result,
            tool_input: result.tool_input,
            result_metadata_capture_allowed,
            wall_time: started.elapsed(),
            original_image_detail_supported: can_request_original_image_detail(
                &step_context.settings.model_info,
            ),
            truncation_policy,
        }))
    }
}

impl CoreToolRuntime for CallMcpToolHandler {}
