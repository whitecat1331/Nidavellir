use agent_client_protocol::schema::v1 as acp;
use anyhow::Result;
use gpui::{App, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::graph_tool::with_plan_store;
use crate::{AgentTool, ToolCallEventStream, ToolInput};

/// Drive the composer queue: enqueue plans, dequeue them, read the queue, and
/// fan out orchestrator sub-agents, one per queued plan (up to the concurrency
/// budget).
///
/// The composer is the top Serenity thread. `fan_out` reads the persisted
/// queue from `plan_store`, selects the queued plans up to the budget, and
/// returns one spawn spec (label, message, tools) per plan *without spawning*
/// — a single tool call can carry only one `subagent_session_info`, so the
/// composer then calls `spawn_agent` once per spec (passing label, message, and
/// tools verbatim, with `non_blocking: true`) and finally calls
/// `dispatch { plan_id, session_id }` per returned session id — all in one
/// turn, so the queue holder is recorded at spawn and the composer ends its
/// turn without waiting on any orchestrator. Each orchestrator's final report
/// is later delivered back to the composer as a steering message, resuming it
/// at a turn boundary so it can validate the artifact and advance that plan.
/// The nested orchestrator in turn spawns one role-scoped sub-agent per
/// dev-flow node.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct ComposerToolInput {
    /// Which composer operation to run.
    pub operation: ComposerOperation,

    /// The plan to enqueue, dequeue, or dispatch (required for `enqueue` /
    /// `dequeue` / `dispatch`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,

    /// The orchestrator session id to record as the queue holder (required for
    /// `dispatch`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,

    /// Queue rank for `enqueue` (lower runs first). Defaults to 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<i64>,

    /// Concurrency budget for `enqueue`. Defaults to 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<i64>,

    /// Total concurrency budget for `fan_out`. Defaults to the first positive
    /// `queue_budget` in queue order, or the composer's default budget (2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_budget: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ComposerOperation {
    /// Add a plan to the composer queue.
    Enqueue,
    /// Remove a plan from the composer queue.
    Dequeue,
    /// List the composer queue.
    Queue,
    /// Select queued plans up to the budget and return one spawn spec per plan
    /// (label, message, tools); the composer spawns each spec non-blocking (with
    /// `non_blocking: true`) and dispatches it immediately.
    FanOut,
    /// Record the orchestrator session id that owns a queued plan.
    Dispatch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ComposerToolOutput {
    Queue { entries: Vec<ComposerQueueEntry> },
    Prepared { drivers: Vec<PreparedDriver> },
    Success { message: String },
    Error { error: String },
}

/// A composer queue entry as returned to the model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComposerQueueEntry {
    pub plan_id: String,
    pub state: String,
    pub rank: Option<i64>,
    pub budget: Option<i64>,
    pub holder: Option<String>,
}

/// A spawn spec `fan_out` returns: pass these verbatim to one `spawn_agent`
/// call so the orchestrator renders as a sub-agent card in the composer thread.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparedDriver {
    pub plan_id: String,
    pub label: String,
    pub message: String,
    pub tools: Vec<String>,
}

impl From<ComposerToolOutput> for LanguageModelToolResultContent {
    fn from(output: ComposerToolOutput) -> Self {
        serde_json::to_string(&output)
            .unwrap_or_else(|e| format!("Failed to serialize composer output: {e}"))
            .into()
    }
}

pub struct ComposerTool;

impl ComposerTool {
    pub fn new() -> Self {
        Self
    }
}

/// The concurrency budget a fan-out uses when the caller does not pass one:
/// the first positive `queue_budget` in queue order (the composer's persisted
/// budget), or the composer's default budget (`2`) when no queued row sets one.
fn fanout_budget(entries: &[plan_store::QueueEntry]) -> i64 {
    entries
        .iter()
        .filter_map(|entry| entry.budget)
        .find(|budget| *budget > 0)
        .unwrap_or(plan_store::DEFAULT_QUEUE_CONCURRENCY_BUDGET)
}

/// The prompt a nested orchestrator sub-agent is seeded with: the plan-driver
/// loop plus its resource-arbiter rules (serialize the compiler VM via
/// `verify_gate.py run`, and hit `claim.py merge-check --plan` before merging),
/// restated as orchestration instructions.
pub(crate) fn driver_brief(plan_id: &str) -> String {
    format!(
        "You are the orchestrator sub-agent for plan `{plan_id}`. Drive its dev-flow to \
         acceptance-ready by orchestrating, not doing: load the `dev-flow`, `plan-manager`, and \
         `plan-driver` skills via the `skill` tool, then use the `graph` tool to `coordinate` \
         before each step, and for each agent-run node (`plan`, `claim`/`fork`, `implement`, \
         `accept`) delegate the work to a role-scoped sub-agent via `spawn_agent` — set the \
         sub-agent's `tools` to the role's allowlist, put the full task in the message, and wait \
         for its final message, which is the node's artifact. Validate the artifact, then \
         `advance` the gate. Run `verify` and `compile` yourself on the compiler VM, one build at \
         a time: route them through `zed-tools/buildbox/verify_gate.py run` (it holds \
         `~/.verify-lock` on `zed-linux-build`); on a `REFUSED: … lock held` exit the resource is \
         busy — wait and retry, do not record a failed gate and do not proceed past it. Before \
         `merge`, run `zed-tools/workstreams/claim.py merge-check <id> --plan <plan-id>`; a \
         `hard: actual file collision`, `hard: same branch`, or `hard: same file(s)` result is a \
         claim collision — pause that plan's driver and surface it to the operator, never \
         silently merge on top of it. `merge`, `release`, and `complete` are human gates — stop \
         and ask, never advance past them. If the plan itself is wrong (a missing step, a wrong \
         acceptance criterion, a bad re-slice), propose the amendment as an edit-file diff the \
         operator accepts — never rewrite or complete the plan unilaterally. When you stop, \
         report the plan's current node and spend."
    )
}

impl AgentTool for ComposerTool {
    type Input = ComposerToolInput;
    type Output = ComposerToolOutput;

    const NAME: &'static str = "composer";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => match input.operation {
                ComposerOperation::Enqueue => "Enqueueing plan".into(),
                ComposerOperation::Dequeue => "Dequeueing plan".into(),
                ComposerOperation::Queue => "Reading composer queue".into(),
                ComposerOperation::FanOut => "Fanning out orchestrator sub-agents".into(),
                ComposerOperation::Dispatch => "Dispatching plan orchestrator".into(),
            },
            Err(_) => "Composer".into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |_cx| {
            let input = input.recv().await.map_err(|e| ComposerToolOutput::Error {
                error: format!("Failed to receive composer tool input: {e}"),
            })?;

            match input.operation {
                ComposerOperation::Enqueue => {
                    let Some(plan_id) = input.plan_id.clone() else {
                        return Err(ComposerToolOutput::Error {
                            error: "`enqueue` requires `plan_id`".to_string(),
                        });
                    };
                    let rank = input.rank.unwrap_or(0);
                    let budget = input.budget.unwrap_or(1);
                    let plan_id_for_store = plan_id.clone();
                    let result = with_plan_store(|store| {
                        store.enqueue_plan(&plan_id_for_store, rank, budget, None)
                    });
                    match result {
                        Ok(()) => Ok(ComposerToolOutput::Success {
                            message: format!(
                                "Enqueued plan `{plan_id}` at rank {rank} with budget {budget}"
                            ),
                        }),
                        Err(error) => Err(ComposerToolOutput::Error {
                            error: format!("failed to enqueue plan `{plan_id}`: {error:#}"),
                        }),
                    }
                }
                ComposerOperation::Dequeue => {
                    let Some(plan_id) = input.plan_id else {
                        return Err(ComposerToolOutput::Error {
                            error: "`dequeue` requires `plan_id`".to_string(),
                        });
                    };
                    let plan_id_for_store = plan_id.clone();
                    let result = with_plan_store(|store| store.dequeue_plan(&plan_id_for_store));
                    match result {
                        Ok(()) => Ok(ComposerToolOutput::Success {
                            message: format!("Dequeued plan `{plan_id}`"),
                        }),
                        Err(error) => Err(ComposerToolOutput::Error {
                            error: format!("failed to dequeue plan `{plan_id}`: {error:#}"),
                        }),
                    }
                }
                ComposerOperation::Queue => {
                    let entries = match with_plan_store(|store| store.queue_entries()) {
                        Ok(entries) => entries,
                        Err(error) => {
                            return Err(ComposerToolOutput::Error {
                                error: format!("failed to read composer queue: {error:#}"),
                            });
                        }
                    };
                    Ok(ComposerToolOutput::Queue {
                        entries: entries
                            .into_iter()
                            .map(|entry| ComposerQueueEntry {
                                plan_id: entry.plan_id,
                                state: entry.state,
                                rank: entry.rank,
                                budget: entry.budget,
                                holder: entry.holder,
                            })
                            .collect(),
                    })
                }
                ComposerOperation::FanOut => {
                    let entries = match with_plan_store(|store| store.queue_entries()) {
                        Ok(entries) => entries,
                        Err(error) => {
                            return Err(ComposerToolOutput::Error {
                                error: format!("failed to read composer queue: {error:#}"),
                            });
                        }
                    };
                    let budget = input
                        .total_budget
                        .unwrap_or_else(|| fanout_budget(&entries));
                    let selected = plan_store::select_queued_for_fanout(&entries, budget);
                    let orchestrator_tools = crate::role_tool_allowlist("orchestrator")
                        .iter()
                        .map(|tool| tool.to_string())
                        .collect::<Vec<_>>();
                    let drivers = selected
                        .into_iter()
                        .map(|entry| PreparedDriver {
                            plan_id: entry.plan_id.clone(),
                            label: format!("Driver: {}", entry.plan_id),
                            message: driver_brief(&entry.plan_id),
                            tools: orchestrator_tools.clone(),
                        })
                        .collect();
                    Ok(ComposerToolOutput::Prepared { drivers })
                }
                ComposerOperation::Dispatch => {
                    let Some(plan_id) = input.plan_id else {
                        return Err(ComposerToolOutput::Error {
                            error: "`dispatch` requires `plan_id`".to_string(),
                        });
                    };
                    let Some(session_id) = input.session_id else {
                        return Err(ComposerToolOutput::Error {
                            error: "`dispatch` requires `session_id`".to_string(),
                        });
                    };
                    let result =
                        with_plan_store(|store| store.mark_queue_running(&plan_id, &session_id));
                    match result {
                        Ok(_) => Ok(ComposerToolOutput::Success {
                            message: format!(
                                "Dispatched plan `{plan_id}` to orchestrator {session_id}"
                            ),
                        }),
                        Err(error) => Err(ComposerToolOutput::Error {
                            error: format!("failed to dispatch plan `{plan_id}`: {error:#}"),
                        }),
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod driver_brief_tests {
    use super::driver_brief;

    #[test]
    fn names_the_resource_arbiter_rules() {
        let brief = driver_brief("my-plan");
        assert!(
            brief.contains("zed-tools/buildbox/verify_gate.py run"),
            "seed prompt must route verify/compile through the shared build gate"
        );
        assert!(
            brief.contains("REFUSED") && brief.contains("wait and retry"),
            "seed prompt must wait and retry on a busy compiler-VM lock rather than fail the gate"
        );
        assert!(
            brief.contains("zed-tools/workstreams/claim.py merge-check <id> --plan <plan-id>"),
            "seed prompt must run the claim merge-check before merging"
        );
        assert!(brief.contains("hard: actual file collision"));
        assert!(brief.contains("hard: same branch"));
        assert!(brief.contains("hard: same file(s)"));
        assert!(
            brief.contains("pause that plan's driver and surface it to the operator"),
            "seed prompt must pause on a claim collision instead of merging over it"
        );
    }
}
