//! The in-process command surface that lets the agent drive the Zed UI by
//! command instead of by pixel (the reason `zed_ui`/`window_control` exists —
//! see `plans/in-progress-plans/AGENT_WINDOW_CONTROL.md`).
//!
//! A [`WindowControlHost`] is installed on the `NativeAgent` by the agent
//! panel, mirroring `SiblingThreadHost`/`DebuggerHost`. Native-agent tools
//! reach it through `ThreadEnvironment::window_control`, so the tool layer
//! never depends on `agent_ui`.
//!
//! This module owns the bearer-token half of the plan's Design D contract:
//! [`WindowControlEnvelope`] carries the token the local command file (Phase 3)
//! must present. The `state` snapshot's redaction lives in
//! `crate::tools::redaction` (`redact_sensitive`), shared with every other
//! output boundary.
//!
//! Everything here is **stable-channel only**: [`window_control_enabled`] gates
//! both installing the host and exposing the `window_control` tool, so the
//! surface ships with Nidavellir's release channel and stays out of
//! `Dev`/`Nightly`/`Preview` builds.

use anyhow::Result;
use gpui::{App, AsyncApp, Task};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A single UI control operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WindowControlOperation {
    /// Return a structured snapshot of the current UI state (active thread,
    /// focused editor text, visible affordances). Use this instead of OCR.
    State,
    /// Dispatch a registered action by name, e.g. `agent::ToggleFocus`.
    DispatchAction,
    /// Move keyboard focus to a named view/handle, e.g.
    /// `agent_panel.message_editor`.
    Focus,
    /// Insert text into an editor, optionally submitting it. `target` selects
    /// which editor: `agent_panel.message_editor` (the default) or `focused`
    /// for whatever element currently has focus (e.g. a picker or palette
    /// query editor).
    Type,
    /// Send a single key chord, e.g. `ctrl-shift-p` or `enter`.
    Press,
    /// Open an existing agent thread by id or `zed:///agent/thread/<uuid>` URL.
    OpenThread,
    /// Open a plan in the plan graph by id or `zed:///agent/plan/<id>` URL.
    OpenPlan,
    /// List the registered, addressable UI selectors (optionally filtered).
    Find,
    /// Invoke a selector's handler directly (no synthetic mouse event).
    Click,
    /// Assert on a selector's visibility or text.
    Assert,
    /// Walk the live accessibility tree and return a bounded, text-first view
    /// of the UI (role, label/value, stable ref, bounds). Use this to observe
    /// the UI instead of OCR. `selector` filters nodes, `limit` bounds the
    /// count, and `x`/`y` resolve the deepest node under a point (`hit`).
    Snapshot,
    /// Capture the window (or a single node's bounds) as a PNG.
    ///
    /// Stable-channel only and permission-gated (`confirm` by default): pixels
    /// cannot be redacted, so consent is the only control. `target` defaults to
    /// `window`; a node ref (`#id` / `role[name="…"]`) or `node` crops to that
    /// node's bounds.
    Screenshot,
    /// Add a git worktree as a workspace root, so the agent can reach a
    /// `../zed-wip-<slug>` worktree it just created. Skips the interactive
    /// folder picker. Auto-allowed by default (the agent created the worktree);
    /// the host additionally validates that `path` resolves under the configured
    /// worktree directory.
    AddWorktreeRoot,
    /// Add a non-worktree folder as a workspace root. Skips the interactive
    /// folder picker. Prompts by default, since this exposes a new file tree to
    /// the agent.
    AddProjectRoot,
}

impl WindowControlOperation {
    pub fn label(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::DispatchAction => "dispatch_action",
            Self::Focus => "focus",
            Self::Type => "type",
            Self::Press => "press",
            Self::OpenThread => "open_thread",
            Self::OpenPlan => "open_plan",
            Self::Find => "find",
            Self::Click => "click",
            Self::Assert => "assert",
            Self::Snapshot => "snapshot",
            Self::Screenshot => "screenshot",
            Self::AddWorktreeRoot => "add_worktree_root",
            Self::AddProjectRoot => "add_project_root",
        }
    }
}

/// A request from a native-agent tool to the UI host.
///
/// This doubles as the `window_control` tool's input schema, so the doc
/// comment on each field is what the model sees when deciding how to call it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct WindowControlRequest {
    /// The operation to perform.
    pub operation: WindowControlOperation,

    /// For `dispatch_action`: the registered action name (e.g.
    /// `agent::ToggleFocus`, `workspace::SaveAll`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,

    /// For `dispatch_action`: JSON arguments for the action, when it takes any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,

    /// For `focus`: the target view/handle. Known targets are
    /// `agent_panel.message_editor`, `agent_panel`, `editor`, and `terminal`.
    /// For `type`: which editor to type into. Defaults to
    /// `agent_panel.message_editor`; `focused` types into whatever element
    /// currently has focus (e.g. the command-palette query editor, any picker,
    /// any focused editor).
    /// For `screenshot`: what to capture. Defaults to `window`; a node ref
    /// (`#id` / `role[name="…"]`) crops to that node's bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,

    /// For `type`: the text to insert into the focused editor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,

    /// For `type`: whether to submit the editor contents after inserting.
    #[serde(default)]
    pub submit: bool,

    /// For `press`: a single key chord, e.g. `ctrl-shift-p`, `escape`, `enter`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<String>,

    /// For `open_thread`: the thread id (uuid) to open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,

    /// For `open_plan`: the plan id to open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,

    /// For `open_thread`/`open_plan`: a `zed:///agent/thread/<uuid>` or
    /// `zed:///agent/plan/<id>` deep link to open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,

    /// For `find`/`click`/`assert`: the selector id (e.g.
    /// `agent_panel.message_editor`). For `find`, an optional substring filter.
    /// For `snapshot`, a case-insensitive filter over role/label/value/ref.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,

    /// For `assert`: the exact text the selector must currently show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_text: Option<String>,

    /// For `assert`: the visibility the selector must currently have.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_visible: Option<bool>,

    /// For `add_worktree_root` / `add_project_root`: the absolute path of an
    /// existing directory to add as a workspace root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,

    /// For `snapshot`/`find`: cap the number of accessibility nodes returned
    /// (default 200, maximum 1000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,

    /// For `snapshot`: a window-space x coordinate (logical pixels) to resolve
    /// to the deepest accessibility node under that point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f32>,

    /// For `snapshot`: the y coordinate paired with `x`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f32>,

    /// For `snapshot`/`click`/`screenshot`: a node reference resolved against
    /// the current accessibility tree — `#<id>` or `role[name="…"]`, with an
    /// optional `#<n>` ordinal when several nodes match. An unresolved or
    /// ambiguous ref is a hard error; take a fresh `snapshot` after the UI
    /// changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,

    /// For `screenshot`: an absolute path to write the PNG to, instead of
    /// returning it inline as base64. The image is written to disk and the
    /// response carries only the path and byte count, so the image never
    /// enters the model's context — OCR it from disk instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_path: Option<String>,
}

impl WindowControlRequest {
    pub fn state() -> Self {
        Self {
            operation: WindowControlOperation::State,
            ..Self::default()
        }
    }
}

impl Default for WindowControlRequest {
    fn default() -> Self {
        Self {
            operation: WindowControlOperation::State,
            action: None,
            args: None,
            target: None,
            text: None,
            submit: false,
            keys: None,
            thread_id: None,
            plan_id: None,
            url: None,
            selector: None,
            expect_text: None,
            expect_visible: None,
            path: None,
            limit: None,
            x: None,
            y: None,
            node: None,
            save_path: None,
        }
    }
}

/// Implemented by the UI layer to let native-agent tools drive the window:
/// read structured state and dispatch actions/focus/typing, with no synthetic
/// mouse events and no OS foreground dependency.
///
/// `agent_ui::AgentPanel` installs an implementation on the `NativeAgent` when
/// it sets up a connection (dev builds only). Tools discover it through
/// `ThreadEnvironment::window_control`.
pub trait WindowControlHost {
    /// Perform `request` and return a JSON result.
    ///
    /// `state` returns the structured snapshot; the control operations return a
    /// small acknowledgement object describing what changed.
    fn window_control(
        &self,
        request: WindowControlRequest,
        cx: &mut AsyncApp,
    ) -> Task<Result<serde_json::Value>>;
}

/// Whether a build on `channel` exposes the agent window-control surface.
///
/// Nidavellir ships on the `Stable` channel, so the surface is gated to that
/// channel and stays out of `Dev`/`Nightly`/`Preview` builds.
pub fn window_control_enabled_for(channel: release_channel::ReleaseChannel) -> bool {
    matches!(channel, release_channel::ReleaseChannel::Stable)
}

/// Whether the running app exposes the agent window-control surface.
///
/// Reads the app's release-channel global (the same value `release_channel::init`
/// installs at startup), falling back to the compiled-in channel. Taking `cx`
/// keeps the gate a single, testable decision: a test can
/// `release_channel::init_test(.., Dev, cx)` and assert the surface is gone.
pub fn window_control_enabled(cx: &App) -> bool {
    let channel = release_channel::ReleaseChannel::try_global(cx)
        .unwrap_or(*release_channel::RELEASE_CHANNEL);
    window_control_enabled_for(channel)
}

/// The wire format for the non-agent (Phase 3) command file: a bearer token plus
/// the request it authorizes.
///
/// Kept separate from [`WindowControlRequest`] so the model-facing tool schema
/// never grows a token field — the token is a *transport* concern that only the
/// local command channel uses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowControlEnvelope {
    /// The token the channel was started with. A request whose token does not
    /// match is rejected without being dispatched.
    pub token: String,
    /// The operation to dispatch once the token checks out.
    pub request: WindowControlRequest,
}

impl WindowControlEnvelope {
    /// Whether `expected` authorizes this envelope.
    pub fn is_authorized(&self, expected: &str) -> bool {
        !expected.is_empty() && self.token == expected
    }
}

/// Generate a fresh, unguessable token for the local command channel (128
/// random bits, hex-encoded).
pub fn generate_channel_token() -> String {
    format!("{:032x}", rand::random::<u128>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use release_channel::ReleaseChannel;

    #[test]
    fn window_control_is_stable_channel_only() {
        assert!(window_control_enabled_for(ReleaseChannel::Stable));
        assert!(!window_control_enabled_for(ReleaseChannel::Dev));
        assert!(!window_control_enabled_for(ReleaseChannel::Nightly));
        assert!(!window_control_enabled_for(ReleaseChannel::Preview));
    }

    #[test]
    fn request_serializes_snake_case_operation() {
        let value = serde_json::to_value(WindowControlRequest {
            operation: WindowControlOperation::DispatchAction,
            action: Some("agent::ToggleFocus".into()),
            ..WindowControlRequest::default()
        })
        .unwrap();
        assert_eq!(value["operation"], "dispatch_action");
        assert_eq!(value["action"], "agent::ToggleFocus");
        // `submit` is a plain bool with a serde default, so it serializes as
        // `false` rather than being omitted; the unused optional fields are
        // omitted to keep the model's JSON small.
        assert_eq!(value["submit"], false);
        assert!(value.get("text").is_none());
    }

    #[test]
    fn default_request_is_state() {
        assert_eq!(
            WindowControlRequest::default().operation,
            WindowControlOperation::State
        );
    }

    #[test]
    fn snapshot_operation_round_trips() {
        let value = serde_json::to_value(WindowControlRequest {
            operation: WindowControlOperation::Snapshot,
            selector: Some("Button".into()),
            limit: Some(50),
            x: Some(120.0),
            y: Some(80.0),
            ..WindowControlRequest::default()
        })
        .unwrap();
        assert_eq!(value["operation"], "snapshot");
        assert_eq!(value["selector"], "Button");
        assert_eq!(value["limit"], 50);
        assert_eq!(value["x"], 120.0);

        let round_trip: WindowControlRequest = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip.operation, WindowControlOperation::Snapshot);
        assert_eq!(round_trip.limit, Some(50));
        assert_eq!(round_trip.y, Some(80.0));
    }

    #[test]
    fn screenshot_operation_round_trips() {
        let value = serde_json::to_value(WindowControlRequest {
            operation: WindowControlOperation::Screenshot,
            target: Some("button[name=\"Send\"]".into()),
            node: Some("#42".into()),
            ..WindowControlRequest::default()
        })
        .unwrap();
        assert_eq!(value["operation"], "screenshot");
        assert_eq!(value["target"], "button[name=\"Send\"]");
        assert_eq!(value["node"], "#42");

        let round_trip: WindowControlRequest = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip.operation, WindowControlOperation::Screenshot);
        assert_eq!(round_trip.target.as_deref(), Some("button[name=\"Send\"]"));
        assert_eq!(round_trip.node.as_deref(), Some("#42"));
    }

    #[test]
    fn type_focused_target_round_trips() {
        let value = serde_json::to_value(WindowControlRequest {
            operation: WindowControlOperation::Type,
            target: Some("focused".into()),
            text: Some("infra".into()),
            ..WindowControlRequest::default()
        })
        .unwrap();
        assert_eq!(value["operation"], "type");
        assert_eq!(value["target"], "focused");
        assert_eq!(value["text"], "infra");

        let round_trip: WindowControlRequest = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip.operation, WindowControlOperation::Type);
        assert_eq!(round_trip.target.as_deref(), Some("focused"));
        assert_eq!(round_trip.text.as_deref(), Some("infra"));
    }

    #[test]
    fn click_and_assert_operations_serialize() {
        let value = serde_json::to_value(WindowControlRequest {
            operation: WindowControlOperation::Assert,
            selector: Some("agent_panel.message_editor".into()),
            expect_text: Some("hi".into()),
            expect_visible: Some(true),
            ..WindowControlRequest::default()
        })
        .unwrap();
        assert_eq!(value["operation"], "assert");
        assert_eq!(value["selector"], "agent_panel.message_editor");
        assert_eq!(value["expect_text"], "hi");
        assert_eq!(value["expect_visible"], true);
    }

    #[test]
    fn channel_tokens_are_hex_and_unique() {
        let a = generate_channel_token();
        let b = generate_channel_token();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b, "each launch must mint a fresh token");
    }

    #[test]
    fn envelope_authorizes_only_a_matching_token() {
        let envelope = WindowControlEnvelope {
            token: "abc123".into(),
            request: WindowControlRequest::state(),
        };
        assert!(envelope.is_authorized("abc123"));
        assert!(!envelope.is_authorized("def456"));
        assert!(
            !envelope.is_authorized(""),
            "an unset token must never authorize"
        );
    }

    #[test]
    fn envelope_round_trips() {
        let envelope = WindowControlEnvelope {
            token: "deadbeef".into(),
            request: WindowControlRequest {
                operation: WindowControlOperation::Type,
                text: Some("hi".into()),
                submit: true,
                ..WindowControlRequest::default()
            },
        };
        let json = serde_json::to_string(&envelope).unwrap();
        let parsed: WindowControlEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.token, "deadbeef");
        assert_eq!(parsed.request.operation, WindowControlOperation::Type);
        assert!(parsed.request.submit);
    }

    #[test]
    fn workspace_root_operations_serialize() {
        let worktree = serde_json::to_value(WindowControlRequest {
            operation: WindowControlOperation::AddWorktreeRoot,
            path: Some("/tmp/zed-wip-example".into()),
            ..WindowControlRequest::default()
        })
        .unwrap();
        assert_eq!(worktree["operation"], "add_worktree_root");
        assert_eq!(worktree["path"], "/tmp/zed-wip-example");
        assert!(worktree.get("selector").is_none());

        let project = serde_json::to_value(WindowControlRequest {
            operation: WindowControlOperation::AddProjectRoot,
            path: Some("/tmp/some-project".into()),
            ..WindowControlRequest::default()
        })
        .unwrap();
        assert_eq!(project["operation"], "add_project_root");
        assert_eq!(project["path"], "/tmp/some-project");
    }
}
