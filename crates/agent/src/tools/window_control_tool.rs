use agent_client_protocol::schema::v1 as acp;
use anyhow::Result;
use gpui::{App, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::sync::Arc;

use crate::{
    AgentTool, ThreadEnvironment, ToolCallEventStream, ToolInput, ToolPermissionContext,
    WindowControlOperation, WindowControlRequest,
};

/// Drive the Zed UI by command: read structured state and dispatch
/// actions/focus/typing, with no synthetic mouse events and no OS foreground
/// dependency.
///
/// This is a **stable-channel-only** surface (see
/// `agent::window_control_enabled`); on a `Dev`/`Nightly`/`Preview` build the
/// tool is never exposed to the model.
///
/// ### When to use
/// - To drive or inspect the Zed window in place of the pixel-based panel
///   harness: focus a view, type into the agent's message editor and submit,
///   dispatch a registered action, or read back structured UI state.
///
/// ### Operations
/// - `state` — a JSON snapshot of the active thread, focused/agent message
///   editor text, and the active item.
/// - `find` — list the registered, addressable UI selectors (optionally
///   filtered by `selector`), with their ids, labels, visibility, and text,
///   plus the matching accessibility-tree nodes (bounded by `limit`).
/// - `snapshot` — walk the live accessibility tree and return a bounded,
///   text-first view of the UI: role, label/value, a stable `#id` ref, and
///   bounds for each node. `selector` filters, `limit` bounds the count,
///   `x`/`y` resolve the deepest node under that point (`hit`), and `node`
///   resolves a ref (`#id` or `role[name="…"]`) into `node` — an unresolved
///   ref is an error, never a guess.
/// - `screenshot` — capture the window, or one node's bounds, as a PNG
///   (`target`: `window` by default, or a node ref). Prompts by default:
///   pixels cannot be redacted.
/// - `click` — invoke a selector's handler directly by `selector` id, click an
///   accessibility node by `node` ref (through its action listener or the
///   built-in click path), or click a point by `x`/`y`. No OS foreground
///   dependency.
/// - `assert` — check a selector's `expect_text`/`expect_visible`, or a
///   `node` ref's label/value/visibility.
/// - `dispatch_action` — dispatch a registered action by name.
/// - `focus` — move focus to a named view/handle
///   (`agent_panel.message_editor`, `agent_panel`, `editor`, `terminal`).
/// - `type` — insert text into an editor, optionally submitting. `target`
///   defaults to `agent_panel.message_editor`; `focused` types into whatever
///   element currently has focus (e.g. a picker or palette query editor).
/// - `press` — send a single key chord (e.g. `ctrl-shift-p`, `enter`).
/// - `open_thread` — open an existing agent thread by id or deep-link URL.
pub struct WindowControlTool {
    environment: Rc<dyn ThreadEnvironment>,
}

impl WindowControlTool {
    pub fn new(environment: Rc<dyn ThreadEnvironment>) -> Self {
        Self { environment }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WindowControlToolOutput {
    Success {
        operation: String,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        data: Option<serde_json::Value>,
    },
    Error {
        operation: String,
        error: String,
    },
}

impl From<WindowControlToolOutput> for LanguageModelToolResultContent {
    fn from(output: WindowControlToolOutput) -> Self {
        serde_json::to_string(&output)
            .unwrap_or_else(|e| format!("Failed to serialize window_control output: {e}"))
            .into()
    }
}

impl AgentTool for WindowControlTool {
    type Input = WindowControlRequest;
    type Output = WindowControlToolOutput;

    const NAME: &'static str = "window_control";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(i) => format!("Window control: {}", i.operation.label()).into(),
            Err(value) => value
                .get("operation")
                .and_then(|v| v.as_str())
                .map(|s| format!("Window control: {s}").into())
                .unwrap_or_else(|| "Window control".into()),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |cx| {
            let request = input
                .recv()
                .await
                .map_err(|e| WindowControlToolOutput::Error {
                    operation: WindowControlOperation::State.label().to_string(),
                    error: format!("Failed to receive tool input: {e}"),
                })?;

            let operation = request.operation.label().to_string();

            // The two root-add operations mutate workspace membership, so they
            // are settings-permission-gated; the read/control operations stay
            // stable-channel gated only.
            if matches!(
                request.operation,
                WindowControlOperation::AddWorktreeRoot | WindowControlOperation::AddProjectRoot
            ) {
                authorize_workspace_root_operation(&event_stream, &request, cx)
                    .await
                    .map_err(|error| WindowControlToolOutput::Error {
                        operation: operation.clone(),
                        error: error.to_string(),
                    })?;
            }

            match self.environment.window_control(request, cx).await {
                Ok(data) => Ok(WindowControlToolOutput::Success {
                    operation,
                    message: "Window control request completed".to_string(),
                    data: Some(data),
                }),
                Err(error) => Err(WindowControlToolOutput::Error {
                    operation,
                    error: error.to_string(),
                }),
            }
        })
    }
}

/// Authorize a workspace-root add through the settings permission system.
///
/// The permission string encodes the operation name, so the user can target
/// worktree vs. project adds independently (`always_allow`/`always_confirm`/
/// `always_deny` patterns on the `add_worktree_root` / `add_project_root`
/// prefix). Mirrors `debugger_tool.rs::authorize_debugger_operation`.
async fn authorize_workspace_root_operation(
    event_stream: &ToolCallEventStream,
    request: &WindowControlRequest,
    cx: &mut gpui::AsyncApp,
) -> Result<()> {
    let operation = request.operation.label();
    let path = request.path.as_deref().unwrap_or_default();
    let input = format!("{operation} path:{path}");
    let title = format!("Window control: {operation}");
    let task = cx.update(|cx| {
        event_stream.authorize(
            title,
            ToolPermissionContext::new(WindowControlTool::NAME, vec![input]),
            cx,
        )
    });
    task.await
}
