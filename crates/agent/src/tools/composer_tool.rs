use agent_client_protocol::schema::v1 as acp;
use anyhow::Result;
use gpui::{App, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::sync::Arc;

use super::graph_tool::with_plan_store;
use crate::{AgentTool, ThreadEnvironment, ToolCallEventStream, ToolInput};

/// Drive the composer queue: enqueue plans, dequeue them, read the queue, and
/// fan out one orchestrator sub-agent per queued plan (up to the concurrency
/// budget).
///
/// The composer is the top Serenity thread. `fan_out` reads the persisted
/// queue from `plan_store`, selects the queued plans up to the budget, spawns
/// one nested orchestrator sub-agent per plan (seeded with the driver brief),
/// and records each new orchestrator's session id as the plan's queue holder
/// so the queue row and the orchestrator's graph executor agree. The nested
/// orchestrator in turn spawns one role-scoped sub-agent per dev-flow node.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct ComposerToolInput {
    /// Which composer operation to run.
    pub operation: ComposerOperation,

    /// The plan to enqueue or dequeue (required for `enqueue` / `dequeue`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,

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
    /// Start one orchestrator sub-agent per queued plan, up to the budget.
    FanOut,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ComposerToolOutput {
    Queue { entries: Vec<ComposerQueueEntry> },
    Started { drivers: Vec<ComposerDriver> },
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

/// An orchestrator sub-agent started by `fan_out`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComposerDriver {
    pub plan_id: String,
    pub session_id: Option<String>,
    pub title: String,
}

impl From<ComposerToolOutput> for LanguageModelToolResultContent {
    fn from(output: ComposerToolOutput) -> Self {
        serde_json::to_string(&output)
            .unwrap_or_else(|e| format!("Failed to serialize composer output: {e}"))
            .into()
    }
}

pub struct ComposerTool {
    environment: Rc<dyn ThreadEnvironment>,
}

impl ComposerTool {
    pub fn new(environment: Rc<dyn ThreadEnvironment>) -> Self {
        Self { environment }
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
/// loop, restated as orchestration instructions.
pub(crate) fn driver_brief(plan_id: &str) -> String {
    format!(
        "You are the orchestrator sub-agent for plan `{plan_id}`. Drive its dev-flow to \
         acceptance-ready by orchestrating, not doing: load the `dev-flow`, `plan-manager`, and \
         `plan-driver` skills via the `skill` tool, then use the `graph` tool to `coordinate` \
         before each step, and for each agent-run node (`plan`, `claim`/`fork`, `implement`, \
         `accept`) delegate the work to a role-scoped sub-agent via `spawn_agent` — set the \
         sub-agent's `tools` to the role's allowlist, put the full task in the message, and wait \
         for its final message, which is the node's artifact. Validate the artifact, then \
         `advance` the gate. Run `verify` and `compile` yourself on the compiler VM; do not spawn \
         a sub-agent for them. `merge`, `release`, and `complete` are human gates — stop and \
         ask, never advance past them. If the plan itself is wrong (a missing step, a wrong \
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
        cx.spawn(async move |cx| {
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
                    let Some(plan_id) = input.plan_id.clone() else {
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
                    let mut drivers = Vec::new();
                    for entry in selected {
                        let title = format!("Driver: {}", entry.plan_id);
                        let subagent = match cx.update(|cx| {
                            self.environment.create_subagent(
                                title.clone(),
                                None,
                                Some(orchestrator_tools.clone()),
                                cx,
                            )
                        }) {
                            Ok(subagent) => subagent,
                            Err(error) => {
                                log::error!(
                                    "[COMPOSER] failed to start orchestrator sub-agent for \
                                     `{}`: {error:#}",
                                    entry.plan_id
                                );
                                continue;
                            }
                        };
                        let session_id = subagent.id();
                        if let Err(error) = with_plan_store(|store| {
                            store.mark_queue_running(&entry.plan_id, &session_id.to_string())
                        }) {
                            log::error!(
                                "[COMPOSER] failed to mark plan `{}` running for orchestrator \
                                 {session_id}: {error:#}",
                                entry.plan_id
                            );
                        }
                        let plan_id_for_driver = entry.plan_id.clone();
                        let plan_id_for_brief = entry.plan_id.clone();
                        // Each orchestrator runs its dev-flow turn concurrently: one
                        // detached task per sub-agent, so `fan_out` returns promptly
                        // with `Started` and the composer can observe via `queue`.
                        cx.spawn(async move |cx| {
                            // `cx` here is scoped to the composer thread's app handle;
                            // the subagent turn itself is driven through the async app.
                            if let Err(error) = subagent
                                .send(driver_brief(&plan_id_for_brief), cx)
                                .await
                            {
                                log::error!(
                                    "[COMPOSER] orchestrator sub-agent for `{plan_id_for_driver}` \
                                     failed: {error:#}"
                                );
                            }
                        })
                        .detach();
                        drivers.push(ComposerDriver {
                            plan_id: entry.plan_id,
                            session_id: Some(session_id.to_string()),
                            title,
                        });
                    }
                    Ok(ComposerToolOutput::Started { drivers })
                }
            }
        })
    }
}
