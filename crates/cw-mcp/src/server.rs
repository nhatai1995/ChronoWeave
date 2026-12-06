use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, ContentBlock, GetPromptRequestParams, GetPromptResult, ListPromptsResult,
        ListResourcesResult, PaginatedRequestParams, Prompt, PromptMessage,
        ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
        ResourceContents, Role, ServerCapabilities, ServerConfig,
    },
    service::{RequestContext, RoleServer},
    tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::db_ops::{
    op_get_recent_failures, op_get_work_capsule, op_list_workspaces, op_read_capsule_by_id,
    op_read_current_capsule, op_save_session_handoff, op_search_causal_memory,
    op_trace_file_history, resolve_workspace, McpConfig,
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetWorkCapsuleArgs {
    /// Optional workspace directory path (auto-inferred from server --workspace or cwd if omitted).
    pub workspace_path: Option<String>,
    /// Maximum token budget for the capsule (default 1200, range 200..4000).
    pub max_tokens: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetRecentFailuresArgs {
    /// Optional workspace directory path.
    pub workspace_path: Option<String>,
    /// Maximum number of recent failures to return (default 5, range 1..20).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TraceFileHistoryArgs {
    /// Workspace-relative or absolute path of the file inside the workspace.
    pub file_path: String,
    /// Optional workspace directory path.
    pub workspace_path: Option<String>,
    /// Maximum number of recent revisions to show (default 3, range 1..20).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchCausalMemoryArgs {
    /// Keyword to search across errors, commands, file paths, and handoffs.
    pub keyword: String,
    /// Optional workspace directory path.
    pub workspace_path: Option<String>,
    /// Lookback window in integer hours (default 48).
    pub since_hours: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SaveSessionHandoffArgs {
    /// Current objective or task goal for the next session/agent.
    pub goal: String,
    /// Concise summary of current progress or blockers.
    pub status: String,
    /// Actionable next steps to resume seamlessly.
    pub next_steps: String,
    /// Optional workspace directory path.
    pub workspace_path: Option<String>,
}

#[derive(Clone)]
pub struct ChronoWeaveMcp {
    cfg: McpConfig,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl ChronoWeaveMcp {
    pub fn new(cfg: McpConfig) -> Self {
        Self {
            cfg,
            tool_router: Self::tool_router(),
        }
    }

    /// Compiles and returns a token-budgeted Work Capsule containing latest handoffs,
    /// unresolved errors, reverted dead-end attempts, active diffs, and recent commands.
    #[tool(description = "Get the compiled ChronoWeave Work Capsule (handoff, unresolved errors, reverted dead ends, active files, and recent commands) for a workspace.")]
    async fn get_work_capsule(
        &self,
        Parameters(args): Parameters<GetWorkCapsuleArgs>,
    ) -> Result<CallToolResult, McpError> {
        let cfg = self.cfg.clone();
        run_blocking_tool(move || {
            op_get_work_capsule(&cfg, args.workspace_path.as_deref(), args.max_tokens)
        })
        .await
    }

    /// Returns recent failed or flaky commands with extracted compiler/test diagnostics and linked files.
    #[tool(description = "Get recent failed or flaky command runs with extracted error diagnostics and linked edited files.")]
    async fn get_recent_failures(
        &self,
        Parameters(args): Parameters<GetRecentFailuresArgs>,
    ) -> Result<CallToolResult, McpError> {
        let cfg = self.cfg.clone();
        run_blocking_tool(move || {
            op_get_recent_failures(&cfg, args.workspace_path.as_deref(), args.limit)
        })
        .await
    }

    /// Traces revision history, compact diffs, REVERTED markers, and linked commands for a file.
    #[tool(description = "Trace revision history, diffs, REVERTED dead ends, and linked commands for a file in the workspace.")]
    async fn trace_file_history(
        &self,
        Parameters(args): Parameters<TraceFileHistoryArgs>,
    ) -> Result<CallToolResult, McpError> {
        let cfg = self.cfg.clone();
        run_blocking_tool(move || {
            op_trace_file_history(
                &cfg,
                &args.file_path,
                args.workspace_path.as_deref(),
                args.limit,
            )
        })
        .await
    }

    /// Searches ChronoWeave FTS5 trigram memory across extracted errors, commands, paths, and handoffs.
    #[tool(description = "Search ChronoWeave causal memory (errors, commands, file paths, handoffs) by keyword within since_hours.")]
    async fn search_causal_memory(
        &self,
        Parameters(args): Parameters<SearchCausalMemoryArgs>,
    ) -> Result<CallToolResult, McpError> {
        let cfg = self.cfg.clone();
        run_blocking_tool(move || {
            op_search_causal_memory(
                &cfg,
                &args.keyword,
                args.workspace_path.as_deref(),
                args.since_hours,
            )
        })
        .await
    }

    /// Saves a structured agent handoff note into ChronoWeave for cross-agent/session continuity.
    #[tool(description = "Save a session handoff note (goal, status, next_steps) so another agent or later session can resume seamlessly.")]
    async fn save_session_handoff(
        &self,
        Parameters(args): Parameters<SaveSessionHandoffArgs>,
    ) -> Result<CallToolResult, McpError> {
        let cfg = self.cfg.clone();
        run_blocking_tool(move || {
            op_save_session_handoff(
                &cfg,
                &args.goal,
                &args.status,
                &args.next_steps,
                args.workspace_path.as_deref(),
            )
        })
        .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ChronoWeaveMcp {
    fn get_info(&self) -> ServerConfig {
        let caps = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_prompts()
            .build();
        ServerConfig::new(caps).with_instructions(
            "ChronoWeave Causal Context Engine. Call `get_work_capsule` at session start to inspect latest handoffs, unresolved failures, and REVERTED dead ends, and call `save_session_handoff` before ending a task.",
        )
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let cfg = self.cfg.clone();
        let items = tokio::task::spawn_blocking(move || -> Result<Vec<Resource>, String> {
            let mut resources = Vec::new();
            let current_norm = resolve_workspace(&cfg, None).ok().map(|(_, n)| n);
            let workspaces = op_list_workspaces(&cfg)?;

            if let Some(ref cur) = current_norm {
                if workspaces.iter().any(|(_, root, _)| root == cur) {
                    resources.push(
                        Resource::new("chronoweave://capsule/current", "Current Work Capsule")
                            .with_description("Compiled ChronoWeave Work Capsule for the active workspace")
                            .with_mime_type("text/markdown"),
                    );
                }
            }

            for (id, root, branch) in workspaces {
                let branch_label = branch.unwrap_or_else(|| "unknown".to_string());
                resources.push(
                    Resource::new(
                        format!("chronoweave://capsule/{id}"),
                        format!("Workspace #{id} Capsule ({branch_label})"),
                    )
                    .with_description(format!("ChronoWeave Work Capsule for {root}"))
                    .with_mime_type("text/markdown"),
                );
            }
            Ok(resources)
        })
        .await
        .map_err(|e| McpError::internal_error(format!("task join error: {e}"), None))?
        .map_err(|e| McpError::internal_error(e, None))?;

        Ok(ListResourcesResult {
            resources: items,
            ..Default::default()
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri.clone();
        let cfg = self.cfg.clone();
        let markdown = tokio::task::spawn_blocking(move || -> Result<String, McpError> {
            if uri == "chronoweave://capsule/current" {
                op_read_current_capsule(&cfg).map_err(|e| McpError::invalid_params(e, None))
            } else if let Some(id_str) = uri.strip_prefix("chronoweave://capsule/") {
                let ws_id: i64 = id_str.parse().map_err(|_| {
                    McpError::invalid_params(format!("invalid workspace id in URI `{uri}`"), None)
                })?;
                op_read_capsule_by_id(&cfg, ws_id).map_err(|e| McpError::resource_not_found(e, None))
            } else {
                Err(McpError::resource_not_found(
                    format!("unknown resource URI `{uri}`"),
                    None,
                ))
            }
        })
        .await
        .map_err(|e| McpError::internal_error(format!("task join error: {e}"), None))??;

        Ok(ReadResourceResult::new(vec![
            ResourceContents::text(markdown, request.uri).with_mime_type("text/markdown"),
        ])
        .into())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let prompts = vec![
            Prompt::new(
                "resume_work",
                Some("Load the active ChronoWeave Work Capsule and resume work without repeating dead ends."),
                None,
            ),
            Prompt::new(
                "handoff_session",
                Some("Summarize current progress, blockers, and next steps into save_session_handoff."),
                None,
            ),
        ];
        Ok(ListPromptsResult {
            prompts,
            ..Default::default()
        })
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetPromptResponse, McpError> {
        let cfg = self.cfg.clone();
        match request.name.as_str() {
            "resume_work" => {
                let capsule_note = tokio::task::spawn_blocking(move || {
                    op_read_current_capsule(&cfg)
                })
                .await
                .map_err(|e| McpError::internal_error(format!("task join error: {e}"), None))?;

                let body = match capsule_note {
                    Ok(cap) => format!(
                        "Review this ChronoWeave Work Capsule first, paying special attention to unresolved failures and Tried-and-Reverted dead ends before editing files:\n\n{cap}"
                    ),
                    Err(_) => "Call `get_work_capsule` (and `get_recent_failures` if needed) to inspect the workspace's latest handoff, unresolved failures, and REVERTED dead ends before making changes.".to_string(),
                };
                Ok(GetPromptResult::new(vec![PromptMessage::new_text(Role::User, body)])
                    .with_description("Resume work using ChronoWeave causal context")
                    .into())
            }
            "handoff_session" => {
                let body = "Summarize your current objective, what was verified vs. still failing, and concrete next steps, then call `save_session_handoff` so the next agent or session can continue cleanly.".to_string();
                Ok(GetPromptResult::new(vec![PromptMessage::new_text(Role::User, body)])
                    .with_description("Save a clean session handoff into ChronoWeave")
                    .into())
            }
            other => Err(McpError::invalid_params(
                format!("unknown prompt `{other}`"),
                None,
            )),
        }
    }
}

async fn run_blocking_tool<F>(f: F) -> Result<CallToolResult, McpError>
where
    F: FnOnce() -> Result<String, String> + Send + 'static,
{
    let res = tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| McpError::internal_error(format!("worker join failed: {e}"), None))?;

    match res {
        Ok(text) => Ok(CallToolResult::success(vec![ContentBlock::text(text)])),
        Err(err) => Ok(CallToolResult::error(vec![ContentBlock::text(err)])),
    }
}
