use std::sync::Arc;

use agent_client_protocol::schema::v1 as acp;
use anyhow::Result;
use gpui::{App, SharedString, Task, WeakEntity};
use language_model::LanguageModelToolResultContent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{AgentTool, Thread, ToolCallEventStream, ToolInput};

/// Switch the thread's dev-flow role, recording the switch in the conversation.
///
/// Call this whenever you assume a role while executing a plan or in plan mode,
/// so the chosen role and the moment it was chosen are visible in the chat. The
/// `role` must match the dev-flow state: `researcher` in plan mode, otherwise
/// the role the linked plan's next node requires (`implementer`,
/// `thread-coordinator`, `deterministic-verifier`, `agent-verifier`,
/// `orchestrator`, or `human-in-the-loop`). When no role is active (plan mode
/// is off and no plan is linked), switching to `researcher` turns plan mode on;
/// any other role in that state is refused.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SwitchRoleToolInput {
    /// The role to switch to (e.g. "researcher", "implementer", "agent-verifier").
    pub role: String,
    /// The plan node this switch corresponds to, when executing a plan
    /// (e.g. "implement").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SwitchRoleToolOutput {
    Success { message: String },
    Error { error: String },
}

impl From<SwitchRoleToolOutput> for LanguageModelToolResultContent {
    fn from(value: SwitchRoleToolOutput) -> Self {
        serde_json::to_string(&value)
            .unwrap_or_else(|_| match value {
                SwitchRoleToolOutput::Success { message } => message,
                SwitchRoleToolOutput::Error { error } => error,
            })
            .into()
    }
}

pub struct SwitchRoleTool {
    thread: WeakEntity<Thread>,
}

impl SwitchRoleTool {
    pub fn new(thread: WeakEntity<Thread>) -> Self {
        Self { thread }
    }
}

impl AgentTool for SwitchRoleTool {
    type Input = SwitchRoleToolInput;
    type Output = SwitchRoleToolOutput;

    const NAME: &'static str = "switch_role";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        let role = match &input {
            Ok(input) => Some(input.role.as_str()),
            Err(value) => value.get("role").and_then(|role| role.as_str()),
        };
        match role {
            Some(role) => format!(
                "Switch role: {}",
                crate::role_display_name(&normalize_role(role))
            )
            .into(),
            None => "Switch role".into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|error| SwitchRoleToolOutput::Error {
                    error: format!("Failed to receive switch_role tool input: {error}"),
                })?;
            let requested = normalize_role(&input.role);
            let derived = self
                .thread
                .update(cx, |thread, cx| {
                    // The researcher role is defined by plan mode, so when no
                    // role is active a switch to researcher means entering plan
                    // mode before deriving; any other role still needs a linked
                    // plan (this plan, decisions 1 and 4).
                    if thread.current_role().is_none() && requested == "researcher" {
                        thread.set_planning(true, cx);
                    }
                    thread.current_role()
                })
                .map_err(|_| SwitchRoleToolOutput::Error {
                    error: "The thread is no longer available.".to_string(),
                })?;

            match derived {
                None => Err(SwitchRoleToolOutput::Error {
                    error:
                        "No active role: enable plan mode or link a plan before switching roles."
                            .to_string(),
                }),
                Some(role) if normalize_role(role) == requested => {
                    // Record the successful switch so the role turnstile in
                    // `run_tool` releases this turn's mutations.
                    self.thread
                        .update(cx, |thread, _cx| thread.record_role_switched())
                        .map_err(|_| SwitchRoleToolOutput::Error {
                            error: "The thread is no longer available.".to_string(),
                        })?;
                    let node = input
                        .node
                        .as_deref()
                        .map(|node| format!(" for node `{node}`"))
                        .unwrap_or_default();
                    Ok(SwitchRoleToolOutput::Success {
                        message: format!(
                            "Successfully switched to {}{node}",
                            crate::role_display_name(role)
                        ),
                    })
                }
                Some(role) => Err(SwitchRoleToolOutput::Error {
                    error: format!(
                        "Cannot switch to {}: the dev-flow state expects {}.",
                        crate::role_display_name(&requested),
                        crate::role_display_name(role)
                    ),
                }),
            }
        })
    }
}

/// Normalizes a requested role into its lower-kebab form: trims, lowercases,
/// strips a leading "switching to"/"switch to"/"role:" and turns spaces and
/// underscores into hyphens. `implementor` is accepted as a spelling of
/// `implementer`.
fn normalize_role(raw: &str) -> String {
    let lower = raw.trim().to_lowercase();
    let stripped = lower
        .strip_prefix("switching to ")
        .or_else(|| lower.strip_prefix("switch to "))
        .or_else(|| lower.strip_prefix("role:"))
        .unwrap_or(&lower)
        .trim();
    let kebab = stripped.replace([' ', '_'], "-");
    match kebab.as_str() {
        "implementor" => "implementer".to_string(),
        _ => kebab,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_role_accepts_display_and_phrase_forms() {
        assert_eq!(normalize_role("implementer"), "implementer");
        assert_eq!(normalize_role("Implementer"), "implementer");
        assert_eq!(normalize_role("Switching to Implementor"), "implementer");
        assert_eq!(
            normalize_role("switch to thread coordinator"),
            "thread-coordinator"
        );
        assert_eq!(normalize_role("role: agent-verifier"), "agent-verifier");
        assert_eq!(
            normalize_role("deterministic_verifier"),
            "deterministic-verifier"
        );
    }
}
