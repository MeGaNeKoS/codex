use crate::compact::ContextCompactionReason;
use crate::compact::ContextCompactionRequest;
use crate::compact::normalize_compaction_instruction;
use crate::function_tool::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::compact_context_spec::COMPACT_CONTEXT_TOOL_NAME;
use crate::tools::handlers::compact_context_spec::create_compact_context_tool;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;

pub(crate) const COMPACT_CONTEXT_REQUESTED_MESSAGE: &str = "Context compaction request accepted.";

pub(crate) const COMPACT_CONTEXT_ALREADY_REQUESTED_MESSAGE: &str =
    "Context compaction has already been requested for this turn.";

#[derive(Debug, Deserialize)]
struct CompactContextArgs {
    #[serde(default)]
    reason: Option<CompactContextReasonArg>,
    #[serde(default)]
    instruction: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CompactContextReasonArg {
    TaskBoundary,
    ContextDrift,
    LargeUnrelatedHistory,
    BeforeNewPlan,
    ContextPressure,
    SkillRequested,
    Other,
}

impl From<CompactContextReasonArg> for ContextCompactionReason {
    fn from(value: CompactContextReasonArg) -> Self {
        match value {
            CompactContextReasonArg::TaskBoundary => ContextCompactionReason::TaskBoundary,
            CompactContextReasonArg::ContextDrift => ContextCompactionReason::ContextDrift,
            CompactContextReasonArg::LargeUnrelatedHistory => {
                ContextCompactionReason::LargeUnrelatedHistory
            }
            CompactContextReasonArg::BeforeNewPlan => ContextCompactionReason::BeforeNewPlan,
            CompactContextReasonArg::ContextPressure => ContextCompactionReason::ContextPressure,
            CompactContextReasonArg::SkillRequested => ContextCompactionReason::SkillRequested,
            CompactContextReasonArg::Other => ContextCompactionReason::Other,
        }
    }
}

pub struct CompactContextHandler;

impl ToolExecutor<ToolInvocation> for CompactContextHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(COMPACT_CONTEXT_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_compact_context_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move { Self::handle_call(invocation).await })
    }
}

impl CompactContextHandler {
    async fn handle_call(
        invocation: ToolInvocation,
    ) -> Result<Box<dyn codex_tools::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            turn,
            payload,
            ..
        } = invocation;
        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(format!(
                    "{COMPACT_CONTEXT_TOOL_NAME} handler received unsupported payload"
                )));
            }
        };

        if !turn.config.compact_context_tool.enabled {
            return Err(FunctionCallError::RespondToModel(format!(
                "{COMPACT_CONTEXT_TOOL_NAME} is disabled; enable [tools.compact_context].enabled to use it"
            )));
        }

        let args: CompactContextArgs = parse_arguments(&arguments)?;
        let instruction = normalize_compaction_instruction(args.instruction);
        let request = ContextCompactionRequest {
            reason: args.reason.map(Into::into),
            instruction,
        };

        let queued = session.request_context_compaction(request).await;
        let message = if queued {
            COMPACT_CONTEXT_REQUESTED_MESSAGE
        } else {
            COMPACT_CONTEXT_ALREADY_REQUESTED_MESSAGE
        };

        Ok(boxed_tool_output(FunctionToolOutput::from_text(
            message.to_string(),
            Some(true),
        )))
    }
}

impl CoreToolRuntime for CompactContextHandler {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CompactContextToolConfig;
    use crate::session::tests::make_session_and_context;
    use crate::tools::context::ToolCallSource;
    use crate::tools::context::ToolInvocation;
    use crate::tools::context::ToolPayload;
    use crate::turn_diff_tracker::TurnDiffTracker;
    use codex_protocol::models::FunctionCallOutputBody;
    use codex_protocol::models::ResponseInputItem;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    fn invocation_with_args(
        session: Arc<crate::session::session::Session>,
        turn: Arc<crate::TurnContext>,
        arguments: serde_json::Value,
    ) -> ToolInvocation {
        ToolInvocation {
            session,
            turn,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
            call_id: "call-compact-context".to_string(),
            tool_name: codex_tools::ToolName::plain(COMPACT_CONTEXT_TOOL_NAME),
            source: ToolCallSource::Direct,
            payload: ToolPayload::Function {
                arguments: arguments.to_string(),
            },
        }
    }

    #[tokio::test]
    async fn handle_rejects_disabled_tool() {
        let (session, turn) = make_session_and_context().await;
        let turn = Arc::new(turn);

        let result = CompactContextHandler
            .handle(invocation_with_args(
                Arc::new(session),
                turn,
                json!({"reason": "task_boundary"}),
            ))
            .await;

        let Err(FunctionCallError::RespondToModel(message)) = result else {
            panic!("disabled compact_context should fail");
        };
        assert_eq!(
            message,
            "compact_context is disabled; enable [tools.compact_context].enabled to use it"
        );
    }

    #[tokio::test]
    async fn handle_queues_normalized_compaction_request() {
        let (session, mut turn) = make_session_and_context().await;
        Arc::make_mut(&mut turn.config).compact_context_tool =
            CompactContextToolConfig { enabled: true };
        let session = Arc::new(session);
        let turn = Arc::new(turn);

        let output = CompactContextHandler
            .handle(invocation_with_args(
                Arc::clone(&session),
                turn,
                json!({
                    "reason": "context_pressure",
                    "instruction": "  preserve this detail  ",
                }),
            ))
            .await
            .expect("compact_context should queue request");
        let response_item = output.to_response_item(
            "call-compact-context",
            &ToolPayload::Function {
                arguments: "{}".to_string(),
            },
        );
        let ResponseInputItem::FunctionCallOutput { output, .. } = response_item else {
            panic!("compact_context should return function call output");
        };
        assert_eq!(
            output.body,
            FunctionCallOutputBody::Text(COMPACT_CONTEXT_REQUESTED_MESSAGE.to_string())
        );

        let request = session
            .take_context_compaction_request()
            .await
            .expect("queued compaction request");
        assert_eq!(
            request.reason,
            Some(ContextCompactionReason::ContextPressure)
        );
        assert_eq!(request.instruction.as_deref(), Some("preserve this detail"));
    }

    #[tokio::test]
    async fn handle_keeps_first_pending_request() {
        let (session, mut turn) = make_session_and_context().await;
        Arc::make_mut(&mut turn.config).compact_context_tool =
            CompactContextToolConfig { enabled: true };
        let session = Arc::new(session);
        let turn = Arc::new(turn);

        CompactContextHandler
            .handle(invocation_with_args(
                Arc::clone(&session),
                Arc::clone(&turn),
                json!({
                    "reason": "task_boundary",
                    "instruction": "first",
                }),
            ))
            .await
            .expect("first compact_context request should queue");
        CompactContextHandler
            .handle(invocation_with_args(
                Arc::clone(&session),
                turn,
                json!({
                    "reason": "other",
                    "instruction": "second",
                }),
            ))
            .await
            .expect("duplicate compact_context request should report already requested");

        let request = session
            .take_context_compaction_request()
            .await
            .expect("first queued compaction request");
        assert_eq!(request.reason, Some(ContextCompactionReason::TaskBoundary));
        assert_eq!(request.instruction.as_deref(), Some("first"));
    }
}
