//! The TUI-DO MCP server, for coding agents (Claude Code, Codex).
//!
//! Tools always run in the core daemon. Agents reach them two ways:
//! - `/mcp` on the daemon (streamable HTTP, token required);
//! - `tui-do-core mcp`, a stdio server the agent launches. It forwards each
//!   call to the daemon, along with the Claude session that launched it, so
//!   `start_task` can link the task to that session.
//!
//! In the Assistant's session (see `crate::assistant`), `tui-do-core mcp`
//! also lists the Assistant's tools, and the home core's daemon runs them.

pub mod tools;

use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde::{Deserialize, Serialize};

use crate::config::ConfigStore;
use crate::handoff::{Handoffs, completed_task};
use crate::links::{SessionLink, TaskSessions};
use crate::workspace::shared::SharedWorkspace;

/// A tool call forwarded from `tui-do-core mcp` to the daemon (`POST /v0/mcp/call`).
#[derive(Debug, Serialize, Deserialize)]
pub struct ForwardedCall {
    pub name: String,
    #[serde(default)]
    pub arguments: JsonObject,
    #[serde(default)]
    pub session: Option<SessionLink>,
    /// From the Assistant's session, which may call the Assistant's tools.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub assistant: bool,
}

/// The daemon's answer to a forwarded call: a result, or an error message.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CallOutcome {
    Result(serde_json::Value),
    Error(String),
}

/// Send a call to another core's `POST /v0/mcp/call`.
pub async fn forward_call(
    client: &reqwest::Client,
    endpoint: &str,
    token: &str,
    call: &ForwardedCall,
) -> CallOutcome {
    let sent = client
        .post(format!("{endpoint}/v0/mcp/call"))
        .bearer_auth(token)
        .json(call)
        .send()
        .await;
    match sent {
        Ok(res) if res.status().is_success() => res
            .json::<CallOutcome>()
            .await
            .unwrap_or_else(|e| CallOutcome::Error(format!("bad answer from tui-do-core: {e}"))),
        Ok(res) => CallOutcome::Error(format!("tui-do-core answered {}", res.status())),
        Err(e) => CallOutcome::Error(format!("tui-do-core isn't reachable at {endpoint}: {e}")),
    }
}

/// Run a call in the daemon: against its workspace, off the async workers,
/// or, on a runner (its workspace is a read-only copy), on its home core.
pub async fn run_call(
    workspace: Arc<SharedWorkspace>,
    sessions: Arc<TaskSessions>,
    config: Arc<ConfigStore>,
    handoffs: Option<Arc<Handoffs>>,
    call: ForwardedCall,
) -> CallOutcome {
    let cfg = config.get();
    if let Some(home) = cfg.home {
        let mut outcome =
            forward_call(&reqwest::Client::new(), &home.address, &home.token, &call).await;
        // Attachments are read from this machine's copy of the workspace
        if let CallOutcome::Result(value) = &mut outcome {
            crate::workspace::localize_attachments(value, &workspace.folder());
        }
        return outcome;
    }
    // Held until the call is done, so a move waits for it
    let _writing = workspace.writing().await;
    if workspace.is_frozen() {
        return CallOutcome::Error(
            "The TUI-DO home is moving to another machine; try again in a moment.".into(),
        );
    }
    if call.name == "publish_artifact" {
        let req: crate::artifacts::PublishArtifactRequest =
            match serde_json::from_value(serde_json::Value::Object(call.arguments)) {
                Ok(req) => req,
                Err(err) => return CallOutcome::Error(format!("Invalid arguments: {err}")),
            };
        let ws = Arc::clone(&workspace);
        return match tokio::task::spawn_blocking(move || crate::artifacts::publish(&ws, req)).await
        {
            Ok(Ok(result)) => match serde_json::to_value(result) {
                Ok(val) => CallOutcome::Result(val),
                Err(err) => CallOutcome::Error(err.to_string()),
            },
            Ok(Err(err)) => CallOutcome::Error(err),
            Err(err) => CallOutcome::Error(err.to_string()),
        };
    }
    if call.name == "delete_artifact" {
        let task_id = match call
            .arguments
            .get("task_id")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(v) => v.to_string(),
            None => return CallOutcome::Error("Invalid arguments: task_id is required".into()),
        };
        let slug = match call
            .arguments
            .get("slug")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(v) => v.to_string(),
            None => return CallOutcome::Error("Invalid arguments: slug is required".into()),
        };
        let ws = Arc::clone(&workspace);
        return match tokio::task::spawn_blocking(move || {
            crate::artifacts::delete(&ws, &task_id, &slug)
        })
        .await
        {
            Ok(Ok(val)) => CallOutcome::Result(val),
            Ok(Err(err)) => CallOutcome::Error(err),
            Err(err) => CallOutcome::Error(err.to_string()),
        };
    }
    let Some(ws) = workspace.current() else {
        return CallOutcome::Error(
            "Workspace not configured. Please select a workspace folder first.".into(),
        );
    };
    let root = ws.root().to_path_buf();
    let updates_to_completed = call.name == "update_task"
        && call.arguments.get("state").and_then(|s| s.as_str()) == Some("completed");
    let outcome = tokio::task::spawn_blocking(move || {
        tools::call(
            &ws,
            &sessions,
            &call.name,
            call.arguments,
            call.session.as_ref(),
        )
    })
    .await;
    match outcome {
        Ok(Ok(mut value)) => {
            crate::workspace::localize_attachments(&mut value, &root);
            // A completed task that ran on another machine brings its work back
            let completed = if updates_to_completed {
                value["slug"].as_str()
            } else {
                completed_task(&value)
            };
            if let (Some(handoffs), Some(task)) = (handoffs, completed) {
                handoffs.task_completed(task);
            }
            CallOutcome::Result(value)
        }
        Ok(Err(message)) => CallOutcome::Error(message),
        Err(err) => CallOutcome::Error(err.to_string()),
    }
}

#[derive(Clone)]
enum Backend {
    /// Inside the daemon.
    Local {
        workspace: Arc<SharedWorkspace>,
        sessions: Arc<TaskSessions>,
        config: Arc<ConfigStore>,
        handoffs: Arc<Handoffs>,
    },
    /// In `tui-do-core mcp`: forward to the daemon over HTTP.
    Daemon {
        endpoint: String,
        token: String,
        client: reqwest::Client,
        session: Option<SessionLink>,
        assistant: bool,
    },
}

#[derive(Clone)]
pub struct TuiDoMcp {
    backend: Backend,
}

impl TuiDoMcp {
    pub fn local(
        workspace: Arc<SharedWorkspace>,
        sessions: Arc<TaskSessions>,
        config: Arc<ConfigStore>,
        handoffs: Arc<Handoffs>,
    ) -> Self {
        Self {
            backend: Backend::Local {
                workspace,
                sessions,
                config,
                handoffs,
            },
        }
    }

    /// `assistant`: this server is the Assistant's, with its tools.
    pub fn forwarding(
        endpoint: String,
        token: String,
        session: Option<SessionLink>,
        assistant: bool,
    ) -> Self {
        Self {
            backend: Backend::Daemon {
                endpoint,
                token,
                client: reqwest::Client::new(),
                session,
                assistant,
            },
        }
    }

    fn is_assistants(&self) -> bool {
        matches!(
            self.backend,
            Backend::Daemon {
                assistant: true,
                ..
            }
        )
    }

    async fn call(&self, name: String, mut arguments: JsonObject) -> CallOutcome {
        if name == "publish_artifact"
            && let Err(err) = crate::artifacts::inline_file_path_arg(&mut arguments)
        {
            return CallOutcome::Error(err);
        }
        match &self.backend {
            Backend::Local {
                workspace,
                sessions,
                config,
                handoffs,
            } => {
                let call = ForwardedCall {
                    name,
                    arguments,
                    session: None,
                    assistant: false,
                };
                run_call(
                    Arc::clone(workspace),
                    Arc::clone(sessions),
                    Arc::clone(config),
                    Some(Arc::clone(handoffs)),
                    call,
                )
                .await
            }
            Backend::Daemon {
                endpoint,
                token,
                client,
                session,
                assistant,
            } => {
                let call = ForwardedCall {
                    name,
                    arguments,
                    session: session.clone(),
                    assistant: *assistant,
                };
                forward_call(client, endpoint, token, &call).await
            }
        }
    }
}

impl ServerHandler for TuiDoMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("tui-do", env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut tools = tools::definitions();
        if self.is_assistants() {
            tools.extend(tools::assistant_definitions());
        }
        Ok(ListToolsResult {
            tools,
            ..ListToolsResult::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.to_string();
        let result = match self.call(name, request.arguments.unwrap_or_default()).await {
            CallOutcome::Result(value) => {
                let text = serde_json::to_string_pretty(&value).unwrap_or_default();
                CallToolResult::success(vec![ContentBlock::text(text)])
            }
            CallOutcome::Error(message) => CallToolResult::error(vec![ContentBlock::text(message)]),
        };
        Ok(result.into())
    }
}
