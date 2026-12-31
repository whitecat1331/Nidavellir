use std::path::{Path, PathBuf};
#[cfg(test)]
use std::rc::Rc;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{AgentTool, Thread, ToolCallEventStream, ToolInput};
use agent_client_protocol::schema::v1 as acp;
use anyhow::Result;
#[cfg(test)]
use chrono::DateTime;
use chrono::Utc;
use gpui::{App, AppContext as _, AsyncApp, SharedString, Task, WeakEntity};
use language_model::LanguageModelToolResultContent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The operation to perform on a plan's dev-flow progress state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GraphOperation {
    /// Create the plan's initial `progress.json`.
    Init,
    /// Read the current progress state (current node, done, next, blocker).
    #[default]
    Read,
    /// Advance to a node; refused unless every prerequisite gate is done.
    Advance,
    /// Start a node: records which executor owns it and when its active window
    /// began. Refused unless the node is ready and no other node is active.
    Begin,
    /// Refresh a node's activity timestamp so a long, legitimate wait (a remote
    /// build queue, a human gate) is not mistaken for a stalled executor.
    Heartbeat,
    /// Compute the deterministic next decision: dispatch, continue, pause, stop.
    Coordinate,
    /// Clear a recorded blocker. A stop is resumable only through this explicit
    /// operation; the automatic loop never resumes itself.
    Resume,
    /// Clear a stale `active` window left by a finished executor, so the driver
    /// can `begin` again without a full `graph init` reset (B-4).
    Abandon,
    /// Propose an edit to the plan file as a pending amendment the operator
    /// accepts or rejects (Phase J / D17); never edits the plan file directly.
    ProposeAmendment,
    /// Import every `*.progress.json` under a plans directory into the store.
    /// Idempotent: `apply_graph_snapshot` replaces by plan id, so a re-run
    /// rewrites the same rows rather than duplicating them. The directory is
    /// the `path` input, which `backfill` treats as a directory.
    Backfill,
}

/// Read, advance, and coordinate a plan's dev-flow progress state.
///
/// The dev flow (plan → promote → claim → fork → implement → verify → compile →
/// accept → merge → release → complete) is a graph of nodes and edges. Each plan
/// tracks its position in a `progress.json` next to the plan file. `advance` is
/// guarded: a transition is refused unless every prerequisite node is done, so a
/// "skip testing and merge" request cannot pass without `verify`/`compile`/`accept`.
///
/// Edges carry semantics beyond the bare route (plan 1.23c, Layers B–D):
/// - **Artifact contract (D11).** Each node declares the shape its artifact must
///   satisfy; a transition is refused on a malformed artifact, scripted rather
///   than model judgment.
/// - **Bounded retry (D12).** A failed node may be re-attempted up to a fixed
///   budget, each retry carrying a structured failure record fed into the next
///   attempt; exhausting the budget blocks further retries.
/// - **Cost and latency (D13).** Each attempt records its tokens and wall-clock;
///   a plan states a budget at `init`; below the fast-path threshold the graph
///   is not worth traversing (see `FAST_PATH_THRESHOLD_TOKENS`).
///
/// The coordinator (plan 1.23d, Layers C/F) adds:
/// - **Declared back-edges.** A failed gate may re-open `implement`; the edge is
///   declared and its traversals are counted, so `verify → implement` is
///   expressible and a second traversal stops.
/// - **Break predicates, not limits.** The loop stops on strict conditions
///   (attempt budget, same error, no artifact change, gate-failure streak,
///   output decline, cross-node cycle, stall) and pauses at human gates. There
///   is no spend ceiling.
/// - **A burn monitor.** `executor` and `active_ms` are recorded per attempt, and
///   non-blocking warnings compare spend against accepted artifacts. A repeated
///   warning pauses for a human; nothing silently aborts.
///
/// Changes here are not compiled on the laptop; run a targeted
/// `cargo check -p agent`/`cargo test -p agent` on the compiler VM
/// (`zed-tools/buildbox/verify_gate.py`) before committing so the verify gate
/// catches behavioral regressions only.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GraphToolInput {
    /// Which operation to perform.
    pub operation: GraphOperation,
    /// Path to the plan's `progress.json` (for `backfill`: the plans
    /// directory to scan for `*.progress.json` files).
    pub path: String,
    /// Plan file name (required for `init`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// Repo the plan belongs to (required for `init`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Node to advance to (required for `advance` and `begin`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Proof the node is done — commit sha, gate exit code, or report path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    /// For `advance`: whether the change touches protected surface (derived by
    /// the D17 predicate; passed by the caller, never stored in progress.json).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected: Option<bool>,
    /// For `advance`: whether the gate being advanced failed. A protected change
    /// with a failed verification gate blocks the merge transition (D17).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<bool>,
    /// For `advance`: the structured failure record for a failed attempt (D12) —
    /// what failed, why, and the suggested correction. Required when `failed` is
    /// true, so a retry edge always carries the record it feeds forward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureRecord>,
    /// For `advance`: the per-node cost and latency of this attempt (D13), in the
    /// four token fields the fork's eval harness reports plus wall-clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<NodeCost>,
    /// For `init`: the plan's stated budget (D13, inert data — nothing enforces it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<CostBudget>,
    /// For `advance`: the node type's baseline, supplied by the harness
    /// (`zed-tools/flow/`). Without it the burn warnings are `provisional`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<NodeBaseline>,
    /// For `coordinate`: whether the executor is explicitly asking for a decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<bool>,
    /// For `init`: the plan's scope. `"debugger"` marks the plan debugger-scoped,
    /// co-writing the store's `debugger_scoped` flag so the plan graph renders the
    /// conditional `stage→…→fix` sub-graph (1.29 D8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// For propose_amendment: why the plan should change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// For propose_amendment: the exact text to replace in the plan file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    /// For propose_amendment: the replacement text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_text: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GraphToolOutput {
    Success { message: String },
    Error { error: String },
}

impl From<GraphToolOutput> for LanguageModelToolResultContent {
    fn from(value: GraphToolOutput) -> Self {
        match value {
            GraphToolOutput::Success { message } => message.into(),
            GraphToolOutput::Error { error } => error.into(),
        }
    }
}

pub use plan_flow::{
    ActiveNode, ArtifactReality, Attempt, AuthorizedGate, BACK_EDGES, BackEdgeTraversal, Blocker,
    BurnWarning, CostBudget, DEBUGGER_SCOPE, DoneEntry, FAST_PATH_THRESHOLD_TOKENS, FailureRecord,
    GATE_FAILURE_STREAK, GATE_NODES, GraphState, HUMAN_GATES, MIN_BASELINE_SAMPLES, NodeBaseline,
    NodeCost, OUTPUT_DECLINE_PERCENT, PROVISIONAL_P90_TOKENS, RETRY_BUDGET, ROUTE, STALL_SECONDS,
    abandon, advance, advance_with_reality, begin, brief_for, burn_warnings, coordinate,
    derive_next, heartbeat, is_human_gate, next_decision_node, next_ready, parse_time, prereqs,
    resume, retry_candidate, spent_tokens, validate_artifact, verify_gates, verify_setup,
};

pub struct GraphTool {
    /// The owning thread's session id, captured when the tool is registered.
    /// Reading the `Thread` entity inside `run` would panic: the tool is
    /// dispatched while the thread is already being updated.
    executor: String,
    /// The owning thread, so a successful operation can record the plan it is
    /// executing. It is only touched from a deferred foreground task, never
    /// from `run`'s synchronous body (see `executor`).
    thread: WeakEntity<Thread>,
}

impl GraphTool {
    pub fn new(executor: String, thread: WeakEntity<Thread>) -> Self {
        Self { executor, thread }
    }
}

impl AgentTool for GraphTool {
    type Input = GraphToolInput;
    type Output = GraphToolOutput;

    const NAME: &'static str = "graph";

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
                GraphOperation::Init => format!(
                    "Initializing dev-flow state for {}",
                    input.plan.as_deref().unwrap_or_default()
                )
                .into(),
                GraphOperation::Read => "Reading dev-flow progress".into(),
                GraphOperation::Advance => {
                    format!("Advancing to {}", input.node.as_deref().unwrap_or_default()).into()
                }
                GraphOperation::Begin => {
                    format!("Beginning {}", input.node.as_deref().unwrap_or_default()).into()
                }
                GraphOperation::Heartbeat => "Recording dev-flow activity".into(),
                GraphOperation::Coordinate => "Computing the next dev-flow decision".into(),
                GraphOperation::Resume => "Resuming a stopped dev-flow plan".into(),
                GraphOperation::Abandon => "Clearing a stale dev-flow active window".into(),
                GraphOperation::ProposeAmendment => "Proposing a plan amendment".into(),
                GraphOperation::Backfill => "Backfilling plan progress into the store".into(),
            },
            Err(_) => "Dev-flow graph".into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let executor = self.executor.clone();
        let thread = self.thread.clone();
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|error| GraphToolOutput::Error {
                error: format!("Failed to receive graph tool input: {error}"),
            })?;
            let path = resolve_graph_path(&thread, &input.path, cx);
            let path_string = path.to_string_lossy().into_owned();
            let consulted = matches!(
                input.operation,
                GraphOperation::Read | GraphOperation::Coordinate
            );
            let output = cx
                .background_spawn(
                    async move { run_operation(input, path, Some(executor.as_str())) },
                )
                .await;
            if output.is_ok() {
                if let Err(error) = thread.update(cx, |thread, cx| {
                    // Record the plan *identity* (the store plan id), not the
                    // `progress.json` path: the store is the state-of-record.
                    thread.set_plan_path(Some(path_string), cx);
                    if consulted {
                        thread.record_graph_consulted();
                    }
                }) {
                    log::error!("[GRAPH] failed to record plan identity on thread: {error:#}");
                }
            }
            output
        })
    }
}

/// Resolve the graph tool's `path`. Absolute paths pass through unchanged; a
/// relative path is joined onto the worktree root whose name matches its first
/// component (mirroring the file tools), because a bare relative path would
/// otherwise resolve against the process CWD — one level above the workspace
/// the model's file tools see. Headless/eval contexts with no matching root
/// fall back to the process CWD, preserving the previous behavior.
fn resolve_graph_path(thread: &WeakEntity<Thread>, raw: &str, cx: &mut AsyncApp) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let resolved = thread
        .update(cx, |thread, cx| {
            thread.project.read_with(cx, |project, cx| {
                project
                    .find_project_path(path, cx)
                    .and_then(|project_path| project.absolute_path(&project_path, cx))
            })
        })
        .ok()
        .flatten();
    resolved.unwrap_or_else(|| path.to_path_buf())
}

/// The forced-consultation banner for the plan at `path`. `None` when the
/// thread is not executing a plan, the state is unreadable, or the plan has no
/// node left to run — a banner must never fail a request, and a completed plan
/// must not tell the agent to assume an implementation role.
pub fn plan_state_banner(path: Option<&str>) -> Option<String> {
    let Some(path) = path else {
        return None;
    };
    let state = match load_state_for_plan_path(path) {
        Ok(state) => state,
        // Degrade, don't vanish: a recorded-but-unreadable plan still tells the
        // agent to consult the graph instead of silently dropping the banner.
        Err(_) => {
            return Some(format!(
                "## Plan state (forced)\n\n\
                 You are linked to the plan at {path} through the dev-flow graph, but its \
                 state could not be read. Run graph read on it before making any \
                 change."
            ));
        }
    };
    let done: Vec<String> = state.done.iter().map(|entry| entry.node.clone()).collect();
    let next = next_decision_node(&state)?;
    let status = if let Some(blocker) = &state.blocker {
        if blocker.edge == "human_gate" {
            Some(
                "a human gate is waiting for authorization — pause and ask; the human records it out-of-band",
            )
        } else {
            Some("blocked — `graph resume` with the human's decision")
        }
    } else if state.active.is_some() {
        Some("a node is active — `graph coordinate` returns `continue`")
    } else if retry_candidate(&state).is_some() {
        Some("a gate failed on a previous attempt — retry it before advancing")
    } else {
        None
    };
    Some(crate::plan_state_framing(&next, &done, status))
}

/// The next ready node for a plan's progress state, or `None` when the state is
/// unreadable. Used by the Layer 2 tool-permission gate (plan 1.31).
pub fn next_plan_node(plan_path: &str) -> Option<String> {
    let state = load_state_for_plan_path(plan_path).ok()?;
    next_decision_node(&state)
}

/// The canonical plan id for a thread's recorded plan identity. Accepts either a
/// store plan id (`my-plan-slug`) or a legacy recorded path (`…/MY_PLAN.progress.json`,
/// `…/MY_PLAN.md`) and normalizes it the way the store keys plans (lowercased,
/// dash-separated filename stem), so every consumer agrees on one plan identity.
pub fn plan_id_for_identity(identity: &str) -> String {
    plan_store::normalize_plan_id(&plan_id_from_progress_path(Path::new(identity)))
}

/// Git operations that mutate the working tree or the integration line. `git`
/// is matched by operation because its kind is `Execute` regardless of read vs
/// write; `push` is handled separately so a `wip/<slug>` push (the remote
/// compiler's build-enabling fetch) is not gated.
const PLAN_GATED_GIT_OPERATIONS: &[&str] = &["commit", "merge"];

/// Whether a `git push` advances a protected ref. The git tool's permission
/// input always carries `protected:<bool>` (computed by `is_protected_ref`), so
/// a `push` with `protected:false` — a `wip/<slug>` branch, or a no-ref push —
/// is the remote compiler's build-enabling fetch and must not be gated.
fn push_targets_protected_ref(input: &str) -> bool {
    !input
        .split_whitespace()
        .any(|field| field == "protected:false")
}

/// Whether this tool call is a mutation the plan gate covers. Source-mutating
/// tools are caught by their `ToolKind` (`Edit`/`Delete`/`Move`); git is caught
/// by operation because its kind is `Execute` regardless of read vs write.
pub fn gate_covers_tool(tool_name: &str, kind: acp::ToolKind, input_values: &[String]) -> bool {
    if matches!(
        kind,
        acp::ToolKind::Edit | acp::ToolKind::Delete | acp::ToolKind::Move
    ) {
        return true;
    }
    tool_name == "git"
        && input_values.first().is_some_and(|value| {
            let Some(rest) = value.strip_prefix("operation:") else {
                return false;
            };
            let operation = rest.split_whitespace().next().unwrap_or_default();
            if PLAN_GATED_GIT_OPERATIONS.contains(&operation) {
                return true;
            }
            operation == "push" && push_targets_protected_ref(rest)
        })
}

/// Resolve a graph-tool path input to its plan id the way the rest of the
/// store does (the lowercased, dash-separated filename stem, with the
/// `progress.json`/`.md` suffix stripped). `plan_store::normalize_plan_id`
/// then aliases any remaining filename form.
fn plan_id_from_graph_path(path: &Path) -> String {
    plan_store::normalize_plan_id(&plan_id_from_progress_path(path))
}

/// Read the plan's progress state from the store. The `path` input is kept for
/// call-site compatibility: it is resolved to its plan id, which is the store
/// key (and the plan's `plans.path` column carries the recorded path).
fn load_state(path: &Path) -> Result<GraphState, GraphToolOutput> {
    let state =
        plan_store_load(&plan_id_from_graph_path(path))?.ok_or_else(|| GraphToolOutput::Error {
            error: format!(
                "No dev-flow state for {}: run `graph init` to create it.",
                path.display()
            ),
        })?;
    Ok(graph_state_from_store(&state))
}

/// Persist the authoritative graph state to the store. No `progress.json` is
/// written: the store is the sole state-of-record.
fn save_state(path: &Path, state: &GraphState) -> Result<(), GraphToolOutput> {
    plan_store_save(state, path).map_err(|error| GraphToolOutput::Error { error })
}

/// Project the in-memory graph state into the store's snapshot shape. This is
/// the state-of-record write for the **traversal** columns: the whole
/// `GraphState` destination goes into the snapshot, never re-ingested from
/// files later.
///
/// `name` is carried so a plan row the graph tool creates before
/// `roadmap.write_plan` has seen it gets the plan name (normalized) seeded on
/// `INSERT`; the store's `ON CONFLICT` clause never updates `name`/`repo`, so
/// the roadmap metadata writer remains the sole UPDATE writer of those
/// columns. `repo` stays empty for the same reason (roadmap owns it).
fn graph_snapshot(state: &GraphState, path: &Path) -> plan_store::GraphSnapshot {
    plan_store::GraphSnapshot {
        plan_id: plan_id_from_graph_path(path),
        name: state.plan.clone(),
        scope: state.scope.clone(),
        current_node: state.current.clone(),
        path: Some(path.to_string_lossy().into_owned()),
        active_node: state.active.as_ref().map(|active| active.node.clone()),
        holder: state.active.as_ref().map(|active| active.executor.clone()),
        heartbeat: state.active.as_ref().map(|active| {
            if !active.last_activity_at.is_empty() {
                active.last_activity_at.clone()
            } else {
                active.started_at.clone()
            }
        }),
        started_at: state
            .active
            .as_ref()
            .map(|active| active.started_at.clone()),
        blocked_reason: state.blocker.as_ref().map(|blocker| blocker.reason.clone()),
        blocker: state.blocker.as_ref().map(blocker_to_store),
        budget: state.budget.as_ref().map(budget_to_store),
        spent_tokens: spent_tokens(state),
        done_nodes: state.done.iter().map(|entry| entry.node.clone()).collect(),
        done: state.done.iter().map(done_entry_to_store).collect(),
        next: state
            .next
            .iter()
            .map(|value| plan_store::NodeCursor {
                value: value.clone(),
            })
            .collect(),
        back_edges: state
            .back_edges
            .iter()
            .map(|edge| plan_store::BackEdgeRow {
                from: edge.from.clone(),
                to: edge.to.clone(),
                at: edge.at.clone(),
            })
            .collect(),
        warnings: state.warnings.iter().map(warning_to_store).collect(),
        authorized: state.authorized.as_ref().map(authorized_to_store),
        evidence: state
            .done
            .iter()
            .map(|entry| plan_store::EvidenceRow {
                plan_id: plan_id_from_graph_path(path),
                node: entry.node.clone(),
                artifact_sha: Some(entry.artifact.clone()),
                gate_exit_code: Some(i64::from(entry.failed)),
                report_path: None,
                falsifying_condition: None,
                negative_control: None,
            })
            .collect(),
        ..plan_store::GraphSnapshot::default()
    }
}

/// Rebuild the graph tool's working `GraphState` from the store's lossless
/// `TraversalState` read-back. Every `progress.json` field has a home in the
/// store (Phase 1), so this is field-for-field exact.
fn graph_state_from_store(state: &plan_store::TraversalState) -> GraphState {
    GraphState {
        plan: state.plan.clone(),
        repo: state.repo.clone().unwrap_or_default(),
        scope: state.scope.clone(),
        current: state.current.clone(),
        done: state.done.iter().map(done_entry_from_store).collect(),
        next: state
            .next
            .iter()
            .map(|cursor| cursor.value.clone())
            .collect(),
        blocker: state.blocker.as_ref().map(blocker_from_store),
        budget: state.budget.as_ref().map(budget_from_store),
        active: state.active_node.as_ref().map(|node| ActiveNode {
            node: node.clone(),
            executor: state.holder.clone().unwrap_or_default(),
            started_at: state.started_at.clone().unwrap_or_default(),
            last_activity_at: state.heartbeat.clone().unwrap_or_default(),
        }),
        back_edges: state
            .back_edges
            .iter()
            .map(|edge| BackEdgeTraversal {
                from: edge.from.clone(),
                to: edge.to.clone(),
                at: edge.at.clone(),
            })
            .collect(),
        warnings: state.warnings.iter().map(warning_from_store).collect(),
        authorized: state.authorized.as_ref().map(authorized_from_store),
    }
}

fn done_entry_to_store(entry: &DoneEntry) -> plan_store::DoneNode {
    plan_store::DoneNode {
        node: entry.node.clone(),
        artifact: Some(entry.artifact.clone()),
        at: entry.at.clone(),
        failed: entry.failed,
        attempts: entry
            .attempts
            .iter()
            .enumerate()
            .map(|(ordinal, attempt)| plan_store::AttemptRow {
                plan_id: String::new(),
                node: entry.node.clone(),
                ordinal: ordinal as i64,
                at: attempt.at.clone(),
                artifact: Some(attempt.artifact.clone()),
                failed: attempt.failed,
                failure: attempt.failure.as_ref().map(failure_to_store),
                cost: attempt.cost.as_ref().map(cost_to_store),
                warnings: attempt.warnings.iter().map(warning_to_store).collect(),
            })
            .collect(),
        cost: entry.cost.as_ref().map(cost_to_store),
    }
}

fn done_entry_from_store(entry: &plan_store::DoneNode) -> DoneEntry {
    DoneEntry {
        node: entry.node.clone(),
        artifact: entry.artifact.clone().unwrap_or_default(),
        at: entry.at.clone(),
        failed: entry.failed,
        attempts: entry
            .attempts
            .iter()
            .map(|attempt| Attempt {
                at: attempt.at.clone(),
                artifact: attempt.artifact.clone().unwrap_or_default(),
                failed: attempt.failed,
                failure: attempt.failure.as_ref().map(failure_from_store),
                cost: attempt.cost.as_ref().map(cost_from_store),
                warnings: attempt.warnings.iter().map(warning_from_store).collect(),
            })
            .collect(),
        cost: entry.cost.as_ref().map(cost_from_store),
    }
}

fn blocker_to_store(blocker: &Blocker) -> plan_store::BlockerRow {
    plan_store::BlockerRow {
        edge: blocker.edge.clone(),
        reason: blocker.reason.clone(),
        spent_tokens: blocker.spent_tokens,
        last_failure: blocker.last_failure.as_ref().map(failure_to_store),
        node: blocker.node.clone(),
    }
}

fn blocker_from_store(blocker: &plan_store::BlockerRow) -> Blocker {
    Blocker {
        edge: blocker.edge.clone(),
        reason: blocker.reason.clone(),
        spent_tokens: blocker.spent_tokens,
        last_failure: blocker.last_failure.as_ref().map(failure_from_store),
        node: blocker.node.clone(),
    }
}

fn failure_to_store(failure: &FailureRecord) -> plan_store::FailureRecord {
    plan_store::FailureRecord {
        what_failed: failure.what_failed.clone(),
        why: failure.why.clone(),
        suggestion: failure.suggestion.clone(),
    }
}

fn failure_from_store(failure: &plan_store::FailureRecord) -> FailureRecord {
    FailureRecord {
        what_failed: failure.what_failed.clone(),
        why: failure.why.clone(),
        suggestion: failure.suggestion.clone(),
    }
}

fn cost_to_store(cost: &NodeCost) -> plan_store::NodeCost {
    plan_store::NodeCost {
        input_tokens: cost.input_tokens,
        output_tokens: cost.output_tokens,
        cache_creation_input_tokens: cost.cache_creation_input_tokens,
        cache_read_input_tokens: cost.cache_read_input_tokens,
        wall_clock_ms: cost.wall_clock_ms,
        executor: cost.executor.clone(),
        active_ms: cost.active_ms,
    }
}

fn cost_from_store(cost: &plan_store::NodeCost) -> NodeCost {
    NodeCost {
        input_tokens: cost.input_tokens,
        output_tokens: cost.output_tokens,
        cache_creation_input_tokens: cost.cache_creation_input_tokens,
        cache_read_input_tokens: cost.cache_read_input_tokens,
        wall_clock_ms: cost.wall_clock_ms,
        executor: cost.executor.clone(),
        active_ms: cost.active_ms,
    }
}

fn budget_to_store(budget: &CostBudget) -> plan_store::CostBudget {
    plan_store::CostBudget {
        max_tokens: budget.max_tokens,
        max_wall_clock_ms: budget.max_wall_clock_ms,
    }
}

fn budget_from_store(budget: &plan_store::CostBudget) -> CostBudget {
    CostBudget {
        max_tokens: budget.max_tokens,
        max_wall_clock_ms: budget.max_wall_clock_ms,
    }
}

fn warning_to_store(warning: &BurnWarning) -> plan_store::BurnWarning {
    plan_store::BurnWarning {
        kind: warning.kind.clone(),
        node: warning.node.clone(),
        at: warning.at.clone(),
        provisional: warning.provisional,
        detail: warning.detail.clone(),
    }
}

fn warning_from_store(warning: &plan_store::BurnWarning) -> BurnWarning {
    BurnWarning {
        kind: warning.kind.clone(),
        node: warning.node.clone(),
        at: warning.at.clone(),
        provisional: warning.provisional,
        detail: warning.detail.clone(),
    }
}

fn authorized_to_store(authorized: &AuthorizedGate) -> plan_store::AuthorizedGate {
    plan_store::AuthorizedGate {
        node: authorized.node.clone(),
        artifact: authorized.artifact.clone(),
        at: authorized.at.clone(),
    }
}

fn authorized_from_store(authorized: &plan_store::AuthorizedGate) -> AuthorizedGate {
    AuthorizedGate {
        node: authorized.node.clone(),
        artifact: authorized.artifact.clone(),
        at: authorized.at.clone(),
    }
}

/// The SQLite store backing the graph. Production opens the on-disk store under
/// the Zed data dir; tests use an isolated per-test file database (see
/// `test_store`), so a `graph` op never touches the developer's real store or a
/// sibling test's state.
#[cfg(not(test))]
pub(crate) fn with_plan_store<T>(f: impl FnOnce(&plan_store::PlanStore) -> Result<T>) -> Result<T> {
    let store = plan_store::PlanStore::open_default()?;
    f(&store)
}

#[cfg(test)]
pub(crate) fn with_plan_store<T>(f: impl FnOnce(&plan_store::PlanStore) -> Result<T>) -> Result<T> {
    let store = test_plan_store();
    f(&store)
}

#[cfg(test)]
mod test_store {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    thread_local! {
        static CURRENT: RefCell<Option<Rc<plan_store::PlanStore>>> = const { RefCell::new(None) };
    }

    /// A fresh, isolated `PlanStore` for one test. Installed thread-locally so
    /// sibling tests on other threads never share a database, and dropped by
    /// the guard when the test ends.
    pub(super) struct TestStore {
        store: Rc<plan_store::PlanStore>,
    }

    impl TestStore {
        pub(super) fn new() -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "zed-graph-test-store-{}-{}",
                std::process::id(),
                id
            ));
            std::fs::create_dir_all(&dir).expect("create test store dir");
            let store = Rc::new(
                plan_store::PlanStore::open_at(&dir.join("plans.db"))
                    .expect("open test plan store"),
            );
            let store = Self { store };
            install(store.store.clone());
            store
        }

        pub(super) fn store(&self) -> &plan_store::PlanStore {
            &self.store
        }
    }

    impl Drop for TestStore {
        fn drop(&mut self) {
            CURRENT.with(|current| *current.borrow_mut() = None);
        }
    }

    pub(super) fn install(store: Rc<plan_store::PlanStore>) {
        CURRENT.with(|current| *current.borrow_mut() = Some(store));
    }

    pub(super) fn current() -> Option<Rc<plan_store::PlanStore>> {
        CURRENT.with(|current| current.borrow().clone())
    }

    // A fallback in-memory store for tests that do not install an isolated
    // one (the legacy in-module state-machine tests). Thread-local because
    // `PlanStore` holds a raw SQLite pointer and is not `Sync`.
    thread_local! {
        static FALLBACK: RefCell<Option<Rc<plan_store::PlanStore>>> = const { RefCell::new(None) };
    }

    pub(super) fn fallback() -> Rc<plan_store::PlanStore> {
        FALLBACK.with(|fallback| {
            fallback
                .borrow_mut()
                .get_or_insert_with(|| {
                    Rc::new(
                        plan_store::PlanStore::open_in_memory()
                            .expect("open in-memory fallback plan store"),
                    )
                })
                .clone()
        })
    }
}

#[cfg(test)]
fn test_plan_store() -> Rc<plan_store::PlanStore> {
    test_store::current().unwrap_or_else(test_store::fallback)
}

#[cfg(test)]
fn test_store_guard() -> test_store::TestStore {
    test_store::TestStore::new()
}

/// Install a fresh, isolated plan store for a test outside this module (the
/// `tool_permissions` plan-gate fixtures and the `thread` role tests). The
/// returned guard clears the thread-local on drop; the fixture's state must be
/// seeded while the guard is alive.
#[cfg(test)]
pub(crate) fn isolated_plan_store_for_test() -> impl Drop {
    test_store_guard()
}

fn plan_store_load(plan_id: &str) -> Result<Option<plan_store::TraversalState>, GraphToolOutput> {
    with_plan_store(|store| store.progress_state(plan_id)).map_err(|error| GraphToolOutput::Error {
        error: format!("failed to read plan store: {error:#}"),
    })
}

fn plan_store_save(state: &GraphState, path: &Path) -> Result<(), String> {
    let snapshot = graph_snapshot(state, path);
    let debugger_scoped = state.scope.as_deref() == Some(DEBUGGER_SCOPE);
    with_plan_store(|store| {
        store.apply_graph_snapshot(&snapshot)?;
        store.set_debugger_scoped(&snapshot.plan_id, debugger_scoped)?;
        Ok(())
    })
    .map_err(|error| format!("failed to write plan store: {error:#}"))
}

/// State for the graph tool's `plan_state_banner`/`active_claim`/`next_plan_node`
/// helpers: read the plan state from the store by the plan id derived from the
/// linked plan path.
pub(crate) fn load_state_for_plan_path(plan_path: &str) -> Result<GraphState, String> {
    let plan_id = plan_id_from_graph_path(Path::new(plan_path));
    with_plan_store(|store| store.progress_state(&plan_id))
        .map_err(|error| format!("failed to read plan store: {error:#}"))?
        .map(|state| graph_state_from_store(&state))
        .ok_or_else(|| format!("no dev-flow state for {plan_path}"))
}

/// Seed the plan store for `path` with a `progress.json`-shaped fixture. Used by
/// the plan-gate / thread tests (Phase 3 consumers) that used to write a
/// `progress.json` file on disk and read it back through `next_plan_node` /
/// `plan_state_banner`. Test-only.
#[cfg(test)]
pub(crate) fn seed_plan_state_for_test(path: &Path, json: &str) {
    let state: GraphState = serde_json::from_str(json).expect("parse plan state fixture");
    plan_store_save(&state, path).expect("seed plan store");
}

fn state_json(state: &GraphState) -> String {
    serde_json::to_string(state).unwrap_or_else(|_| "{}".to_string())
}

fn plan_id_from_progress_path(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut stem = name;
    for suffix in [".json", ".progress", ".md"] {
        stem = stem.strip_suffix(suffix).unwrap_or(stem);
    }
    stem.to_ascii_lowercase().replace('_', "-")
}

/// The plan file a plan path belongs to: the same directory, with any
/// `.progress.json` / `.json` / `.progress` / `.md` suffix stripped and a single
/// `.md` appended, so a `.md` path, a legacy `.progress.json` path and a bare
/// stem all derive the sibling `.md` (B-2).
fn plan_file_path(plan_path: &Path) -> PathBuf {
    let name = plan_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut stem = name;
    for suffix in [".progress.json", ".json", ".progress", ".md"] {
        stem = stem.strip_suffix(suffix).unwrap_or(stem);
    }
    plan_path.with_file_name(format!("{stem}.md"))
}

/// The workstream ledger's claims, found by walking up from `progress_path` to
/// the harness root that holds `WORKSTREAMS.json`. `None` when it is absent or
/// unparseable — a setup byproduct that cannot be proven is treated as missing.
#[derive(Deserialize)]
struct WorkstreamsFile {
    #[serde(default)]
    claims: Vec<ClaimRecord>,
}

/// The declared scope of a workstream claim, mirroring the ledger's
/// `crates`/`paths`/`files` shape (thread-coordinator).
#[derive(Deserialize, Default, Clone, Debug)]
pub struct ClaimScope {
    #[serde(default)]
    pub crates: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Deserialize)]
pub struct ClaimRecord {
    pub id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub scope: ClaimScope,
}

fn load_claims(start_path: &Path) -> Option<Vec<ClaimRecord>> {
    for ancestor in start_path.ancestors() {
        let candidate = ancestor.join("WORKSTREAMS.json");
        if candidate.is_file() {
            let text = std::fs::read_to_string(candidate).ok()?;
            return serde_json::from_str::<WorkstreamsFile>(&text)
                .ok()
                .map(|file| file.claims);
        }
    }
    None
}

/// The active claim a plan's `claim` node names — its branch and declared scope
/// — resolved from the workstream ledger. `None` when the plan is unreadable,
/// the `claim` node is absent, or no active claim matches its artifact (the
/// claim id).
///
/// `plan_identity` is the thread's recorded plan identity (a store plan id or a
/// legacy `progress.json` path): the state comes from the plan store, and the
/// ledger is located by the plan's recorded path (from the store) or, failing
/// that, the caller's identity when it is still a filesystem path.
pub fn active_claim(plan_identity: &Path) -> Option<ClaimRecord> {
    let plan_identity = plan_identity.to_string_lossy();
    let plan_id = plan_id_for_identity(&plan_identity);
    let state = load_state_for_plan_path(&plan_identity).ok()?;
    let claim_id = state
        .done
        .iter()
        .find(|entry| entry.node == "claim")?
        .artifact
        .clone();
    let store_path = with_plan_store(|store| store.plan_path(&plan_id))
        .ok()
        .flatten()
        .map(PathBuf::from);
    // Walk up from the recorded plan path (the ledger sits at the harness root
    // that owns the plan file); if the identity is not a path, fall back to it.
    let ledger_start = store_path.as_deref().or_else(|| {
        let candidate = Path::new(plan_identity.as_ref());
        candidate.is_absolute().then_some(candidate)
    })?;
    load_claims(ledger_start)?
        .into_iter()
        .find(|claim| claim.id == claim_id && claim.status == "active")
}

/// Resolve the Layer A setup byproducts for an `advance`: the plan file (a
/// sibling `.md`), the claim (an active `WORKSTREAMS.json` entry named by the
/// `claim` node's artifact), and the fork (that claim's registered branch
/// matching the `fork` node's artifact).
fn compute_artifact_reality(
    progress_path: &Path,
    state: &GraphState,
    node: &str,
    artifact: &str,
) -> ArtifactReality {
    let plan_file_exists = plan_file_path(progress_path).is_file();
    let claim_id = state
        .done
        .iter()
        .find(|entry| entry.node == "claim")
        .map(|entry| entry.artifact.as_str());
    let fork_branch = state
        .done
        .iter()
        .find(|entry| entry.node == "fork")
        .map(|entry| entry.artifact.as_str());
    let matched = claim_id.and_then(|id| {
        load_claims(progress_path).and_then(|claims| {
            claims
                .into_iter()
                .find(|claim| claim.id.as_str() == id && claim.status == "active")
        })
    });
    let (claim_exists, fork_exists) = match matched {
        Some(claim) => (
            true,
            fork_branch.is_some_and(|branch| claim.branch.as_deref() == Some(branch)),
        ),
        None => (false, false),
    };
    // Gate byproducts are path-shaped for `verify`/`accept` (a log / report on
    // disk). `compile`'s binary-slot reality is deferred to Phase 4's external
    // writers; its sha shape is already checked by the edge guard.
    let file_byproduct = !artifact.is_empty() && std::fs::metadata(artifact).is_ok();
    let compile_artifact_exists = node != "compile" || !artifact.is_empty();
    // Phase 9: `verify` must cite the VM's own result — a log carrying the gate
    // exit marker — not an agent-chosen path. Phase 4/9: `accept` must cite a
    // structured verdict written by a non-author identity (a JSON verdict with
    // a `provenance` field).
    let verify_vm_written = node == "verify"
        && std::fs::read_to_string(artifact).is_ok_and(|content| content.contains("VERIFY_EXIT"));
    let accept_provenance = if node == "accept" {
        std::fs::read_to_string(artifact)
            .ok()
            .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
            .and_then(|value| {
                value
                    .get("provenance")
                    .and_then(|provenance| provenance.as_str())
                    .map(str::to_string)
            })
    } else {
        None
    };
    ArtifactReality {
        plan_file_exists,
        claim_exists,
        fork_exists,
        verify_log_exists: file_byproduct,
        verify_vm_written,
        compile_artifact_exists,
        accept_report_exists: file_byproduct,
        accept_provenance,
    }
}

/// Best-effort timestamp for a path-shaped artifact: the file's mtime. Sha
/// artifacts (compile/merge/release) return `None` — their reality is checked
/// by the commit itself, not by a file's mtime.
fn artifact_timestamp(artifact: &str) -> Option<chrono::DateTime<Utc>> {
    let modified = std::fs::metadata(artifact).ok()?.modified().ok()?;
    Some(chrono::DateTime::<Utc>::from(modified))
}

fn run_operation(
    input: GraphToolInput,
    path: PathBuf,
    executor: Option<&str>,
) -> Result<GraphToolOutput, GraphToolOutput> {
    match input.operation {
        GraphOperation::Init => {
            let plan = input.plan.ok_or_else(|| GraphToolOutput::Error {
                error: "`plan` is required for `operation: \"init\"`.".to_string(),
            })?;
            let repo = input.repo.ok_or_else(|| GraphToolOutput::Error {
                error: "`repo` is required for `operation: \"init\"`.".to_string(),
            })?;
            let state = GraphState {
                plan,
                repo,
                scope: input.scope,
                current: None,
                done: Vec::new(),
                next: vec!["plan".to_string()],
                blocker: None,
                budget: input.budget,
                active: None,
                back_edges: Vec::new(),
                warnings: Vec::new(),
                authorized: None,
            };
            save_state(&path, &state)?;
            Ok(GraphToolOutput::Success {
                message: format!(
                    "Initialized dev-flow state: {}\nfast_path_threshold_tokens: {FAST_PATH_THRESHOLD_TOKENS}",
                    state_json(&state)
                ),
            })
        }
        GraphOperation::Read => {
            let mut state = load_state(&path)?;
            state.next = derive_next(&state);
            Ok(GraphToolOutput::Success {
                message: format!(
                    "{}\nfast_path_threshold_tokens: {FAST_PATH_THRESHOLD_TOKENS}",
                    state_json(&state)
                ),
            })
        }
        GraphOperation::Advance => {
            let node = input.node.ok_or_else(|| GraphToolOutput::Error {
                error: "`node` is required for `operation: \"advance\"`.".to_string(),
            })?;
            let artifact = input.artifact.unwrap_or_default();
            let mut state = load_state(&path)?;
            let reality = compute_artifact_reality(&path, &state, &node, &artifact);
            let artifact_at = artifact_timestamp(&artifact);
            advance_with_reality(
                &mut state,
                &node,
                &artifact,
                input.protected.unwrap_or(false),
                input.failed.unwrap_or(false),
                input.failure,
                input.cost,
                executor,
                input.baseline.as_ref(),
                &reality,
                artifact_at,
            )
            .map_err(|error| GraphToolOutput::Error { error })?;
            save_state(&path, &state)?;
            Ok(GraphToolOutput::Success {
                message: format!("Advanced to {node}: {}", state_json(&state)),
            })
        }
        GraphOperation::Begin => {
            let node = input.node.ok_or_else(|| GraphToolOutput::Error {
                error: "`node` is required for `operation: \"begin\"`.".to_string(),
            })?;
            let executor = executor.ok_or_else(|| GraphToolOutput::Error {
                error: "`begin` needs an executor identity from the calling thread".to_string(),
            })?;
            let mut state = load_state(&path)?;
            begin(&mut state, &node, executor, Utc::now())
                .map_err(|error| GraphToolOutput::Error { error })?;
            save_state(&path, &state)?;
            Ok(GraphToolOutput::Success {
                message: format!("Began {node}: {}", state_json(&state)),
            })
        }
        GraphOperation::Heartbeat => {
            let mut state = load_state(&path)?;
            heartbeat(&mut state, Utc::now()).map_err(|error| GraphToolOutput::Error { error })?;
            save_state(&path, &state)?;
            Ok(GraphToolOutput::Success {
                message: format!("Heartbeat recorded: {}", state_json(&state)),
            })
        }
        GraphOperation::Coordinate => {
            let mut state = load_state(&path)?;
            let decision = coordinate(&mut state, input.ask.unwrap_or(false), Utc::now());
            save_state(&path, &state)?;
            let decision = serde_json::to_string(&decision).unwrap_or_else(|_| "{}".to_string());
            Ok(GraphToolOutput::Success {
                message: format!("{decision}\nstate: {}", state_json(&state)),
            })
        }
        GraphOperation::Resume => {
            let artifact = input.artifact.unwrap_or_default();
            let mut state = load_state(&path)?;
            let message = resume(&mut state, &artifact, Utc::now())
                .map_err(|error| GraphToolOutput::Error { error })?;
            save_state(&path, &state)?;
            Ok(GraphToolOutput::Success {
                message: format!("{message}\nstate: {}", state_json(&state)),
            })
        }
        GraphOperation::Abandon => {
            let mut state = load_state(&path)?;
            let message =
                abandon(&mut state, executor).map_err(|error| GraphToolOutput::Error { error })?;
            save_state(&path, &state)?;
            Ok(GraphToolOutput::Success {
                message: format!("{message}\nstate: {}", state_json(&state)),
            })
        }
        GraphOperation::ProposeAmendment => {
            let reason = input.reason.ok_or_else(|| GraphToolOutput::Error {
                error: "reason is required for propose_amendment".to_string(),
            })?;
            let old_text = input.old_text.ok_or_else(|| GraphToolOutput::Error {
                error: "old_text is required for propose_amendment".to_string(),
            })?;
            let new_text = input.new_text.ok_or_else(|| GraphToolOutput::Error {
                error: "new_text is required for propose_amendment".to_string(),
            })?;
            let plan_id = plan_id_from_graph_path(&path);
            let id = format!("amend-{plan_id}-{}", Utc::now().timestamp_micros());
            with_plan_store(|store| {
                store.upsert_amendment(&plan_store::AmendmentRow {
                    id,
                    plan_id,
                    reason,
                    old_text,
                    new_text,
                    status: "pending".to_string(),
                })
            })
            .map_err(|error| GraphToolOutput::Error {
                error: format!("failed to record amendment: {error:#}"),
            })?;
            Ok(GraphToolOutput::Success {
                message: "Amendment proposed; it awaits operator accept/reject on the plan page."
                    .to_string(),
            })
        }
        GraphOperation::Backfill => backfill_plans(&path),
    }
}

/// Import every `*.progress.json` under `plans_dir` into the store. Each file
/// is read as a `GraphState`, projected through the same `graph_snapshot`
/// mapper the tool's writes use, and applied with `apply_graph_snapshot`, which
/// upserts by plan id — so a second run replaces the same rows instead of
/// duplicating them. Returns the number of plans imported.
fn backfill_plans(plans_dir: &Path) -> Result<GraphToolOutput, GraphToolOutput> {
    if !plans_dir.is_dir() {
        return Err(GraphToolOutput::Error {
            error: format!(
                "backfill needs a plans directory; {} is not a directory.",
                plans_dir.display()
            ),
        });
    }
    let mut files = Vec::new();
    collect_progress_files(plans_dir, &mut files).map_err(|error| GraphToolOutput::Error {
        error: format!("failed to walk {}: {error:#}", plans_dir.display()),
    })?;
    files.sort();
    let mut imported = 0usize;
    for file in files {
        let state = load_progress_json(&file).map_err(|error| GraphToolOutput::Error {
            error: format!("failed to read {}: {error}", file.display()),
        })?;
        plan_store_save(&state, &file).map_err(|error| GraphToolOutput::Error { error })?;
        imported += 1;
    }
    Ok(GraphToolOutput::Success {
        message: format!("Imported {imported} plan(s) into the plan store."),
    })
}

/// Recursively collect every `*.progress.json` file under `dir`, matching the
/// glob `dir/**/*.progress.json` (hidden directories are skipped, as a glob
/// would).
fn collect_progress_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            let hidden = entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with('.'));
            if !hidden {
                collect_progress_files(&path, out)?;
            }
        } else if file_type.is_file() {
            let is_progress = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".progress.json"));
            if is_progress {
                out.push(path);
            }
        }
    }
    Ok(())
}

/// Read a legacy on-disk `progress.json` as a `GraphState`. This is the only
/// reader of the file format left in the fork (Phase 5, D1=A retires it).
fn load_progress_json(path: &Path) -> Result<GraphState, String> {
    let contents = std::fs::read_to_string(path).map_err(|error| format!("{error:#}"))?;
    serde_json::from_str(&contents).map_err(|error| format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "a1b2c3d4e5f6";

    fn failed_record() -> FailureRecord {
        FailureRecord {
            what_failed: "verify".to_string(),
            why: "clippy".to_string(),
            suggestion: "fix the lint".to_string(),
        }
    }

    fn distinct_failure(index: usize) -> FailureRecord {
        FailureRecord {
            what_failed: format!("gate-{index}"),
            why: format!("reason-{index}"),
            suggestion: "try again".to_string(),
        }
    }

    fn cost() -> NodeCost {
        NodeCost {
            input_tokens: 100,
            output_tokens: 20,
            cache_creation_input_tokens: 5,
            cache_read_input_tokens: 30,
            wall_clock_ms: 1500,
            executor: None,
            active_ms: None,
        }
    }

    fn fresh() -> GraphState {
        GraphState {
            plan: "TRIVIAL".to_string(),
            repo: "zed".to_string(),
            scope: None,
            current: None,
            done: Vec::new(),
            next: vec!["plan".to_string()],
            blocker: None,
            budget: None,
            active: None,
            back_edges: Vec::new(),
            warnings: Vec::new(),
            authorized: None,
        }
    }

    fn step(state: &mut GraphState, node: &str) {
        let artifact = if matches!(node, "compile" | "merge" | "release") {
            SHA
        } else {
            "artifact"
        };
        advance(state, node, artifact, false, false, None, None, None, None).unwrap();
    }

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-15T12:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc)
            + chrono::Duration::seconds(seconds)
    }

    /// Record the human's out-of-band authorization for a gate (Phase 10):
    /// clear the human-gate blocker and set the one-shot token directly, as the
    /// human would by editing the plan state — `resume` no longer mints it.
    fn mint_authorization(state: &mut GraphState, node: &str) {
        coordinate(state, false, at(0));
        state.blocker = None;
        state.authorized = Some(AuthorizedGate {
            node: node.to_string(),
            artifact: "approved by human".to_string(),
            at: at(1).to_rfc3339(),
        });
    }

    /// Set a gate authorization directly, for tests that exercise the D17 edge
    /// guard (where the coordinator would prefer a retry over pausing at the
    /// gate), so the authorization path is not what is under test.
    fn force_authorization(state: &mut GraphState, node: &str) {
        state.authorized = Some(AuthorizedGate {
            node: node.to_string(),
            artifact: "approved in test".to_string(),
            at: at(1).to_rfc3339(),
        });
    }

    #[test]
    fn happy_path_walks_the_route() {
        let mut state = fresh();
        for node in ROUTE {
            if HUMAN_GATES.contains(node) {
                mint_authorization(&mut state, node);
            }
            advance(&mut state, node, SHA, false, false, None, None, None, None).unwrap();
        }
        assert_eq!(state.current.as_deref(), Some("complete"));
        assert!(state.next.is_empty());
    }

    #[test]
    fn edge_guard_refuses_skip_to_merge() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        let error = advance(
            &mut state, "merge", SHA, false, false, None, None, None, None,
        )
        .unwrap_err();
        assert!(error.contains("verify"), "error was: {error}");
        assert!(error.contains("compile"), "error was: {error}");
        assert!(error.contains("accept"), "error was: {error}");
    }

    #[test]
    fn protected_change_blocks_merge_on_failed_verify() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        step(&mut state, "compile");
        step(&mut state, "accept");
        let error = advance(
            &mut state, "merge", SHA, true, false, None, None, None, None,
        )
        .unwrap_err();
        assert!(error.contains("protected"), "error was: {error}");
    }

    #[test]
    fn protected_change_allows_merge_when_verification_passed() {
        let mut state = fresh();
        for node in [
            "plan",
            "promote",
            "claim",
            "fork",
            "implement",
            "verify",
            "compile",
            "accept",
        ] {
            step(&mut state, node);
        }
        mint_authorization(&mut state, "merge");
        advance(
            &mut state, "merge", SHA, true, false, None, None, None, None,
        )
        .unwrap();
        assert_eq!(state.current.as_deref(), Some("merge"));
    }

    #[test]
    fn unprotected_change_allows_merge_even_if_verification_failed() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        step(&mut state, "compile");
        step(&mut state, "accept");
        force_authorization(&mut state, "merge");
        advance(
            &mut state, "merge", SHA, false, false, None, None, None, None,
        )
        .unwrap();
        assert_eq!(state.current.as_deref(), Some("merge"));
    }

    #[test]
    fn a_failed_gate_is_retried_before_its_successor() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report-1",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        let decision = coordinate(&mut state, false, at(0));
        assert_eq!(decision.action, "dispatch");
        assert_eq!(decision.node.as_deref(), Some("verify"));
        assert!(decision.brief.unwrap().contains("back-edge"));

        // The edge guard stays D17-advisory for successors; the coordinator is
        // what prefers the retry, so an unprotected flow may still proceed.
        advance(
            &mut state, "compile", SHA, false, false, None, None, None, None,
        )
        .unwrap();
    }

    #[test]
    fn derive_next_matches_prereqs() {
        let mut state = fresh();
        state.done = vec![DoneEntry {
            node: "plan".to_string(),
            artifact: String::new(),
            at: String::new(),
            failed: false,
            attempts: Vec::new(),
            cost: None,
        }];
        assert_eq!(derive_next(&state), vec!["promote".to_string()]);
    }

    fn done_entry(node: &str) -> DoneEntry {
        DoneEntry {
            node: node.to_string(),
            artifact: String::new(),
            at: String::new(),
            failed: false,
            attempts: Vec::new(),
            cost: None,
        }
    }

    #[test]
    fn plan_state_banner_names_the_next_role() {
        let _store = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PLAN.progress.json");
        let mut state = fresh();
        state.done = ["plan", "promote", "claim", "fork"]
            .into_iter()
            .map(done_entry)
            .collect();
        save_state(&path, &state).unwrap();
        assert!(
            !path.exists(),
            "the banner must derive from the store, not a progress.json file"
        );

        let banner = plan_state_banner(path.to_str()).expect("banner for an active plan");
        assert!(banner.contains("Next node: `implement`"));
        assert!(banner.contains("Role to assume: implementer"));
    }

    #[test]
    fn completed_plan_yields_no_banner() {
        let _store = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PLAN.progress.json");
        let mut state = fresh();
        state.done = ROUTE.iter().map(|node| done_entry(node)).collect();
        save_state(&path, &state).unwrap();

        assert!(plan_state_banner(path.to_str()).is_none());
    }

    #[test]
    fn plan_gate_covers_mutations_only() {
        let input = |value: &str| vec![value.to_string()];

        assert!(gate_covers_tool("write_file", acp::ToolKind::Edit, &[]));
        assert!(gate_covers_tool("edit_file", acp::ToolKind::Edit, &[]));
        assert!(gate_covers_tool("delete_path", acp::ToolKind::Delete, &[]));
        // A mutating kind is refused even for a tool not on any name list.
        assert!(gate_covers_tool(
            "some_future_tool",
            acp::ToolKind::Move,
            &[]
        ));
        assert!(gate_covers_tool(
            "git",
            acp::ToolKind::Execute,
            &input("operation:commit protected:false")
        ));
        assert!(gate_covers_tool(
            "git",
            acp::ToolKind::Execute,
            &input("operation:merge ref:feature")
        ));
        assert!(gate_covers_tool(
            "git",
            acp::ToolKind::Execute,
            &input("operation:push")
        ));
        assert!(gate_covers_tool(
            "git",
            acp::ToolKind::Execute,
            &input("operation:push ref:feature protected:true")
        ));
        assert!(gate_covers_tool(
            "git",
            acp::ToolKind::Execute,
            &input("operation:push protected:true")
        ));
        assert!(!gate_covers_tool(
            "git",
            acp::ToolKind::Execute,
            &input("operation:push ref:wip/network-panel-scroll protected:false")
        ));
        assert!(!gate_covers_tool(
            "git",
            acp::ToolKind::Execute,
            &input("operation:push remote:origin protected:false")
        ));

        assert!(!gate_covers_tool(
            "git",
            acp::ToolKind::Execute,
            &input("operation:status")
        ));
        assert!(!gate_covers_tool(
            "git",
            acp::ToolKind::Execute,
            &input("operation:diff")
        ));
        assert!(!gate_covers_tool("read_file", acp::ToolKind::Read, &[]));
        assert!(!gate_covers_tool("terminal", acp::ToolKind::Execute, &[]));
    }

    #[test]
    fn next_plan_node_tracks_ready_gates() {
        let _store = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PLAN.progress.json");
        let mut state = fresh();
        state.done = ["plan", "promote", "claim", "fork", "implement"]
            .into_iter()
            .map(done_entry)
            .collect();
        save_state(&path, &state).unwrap();
        let plan_path = path.to_string_lossy().into_owned();

        assert_eq!(next_plan_node(&plan_path).as_deref(), Some("verify"));

        state.done.push(done_entry("verify"));
        save_state(&path, &state).unwrap();
        assert_eq!(next_plan_node(&plan_path).as_deref(), Some("compile"));

        state.done.push(done_entry("compile"));
        save_state(&path, &state).unwrap();
        assert_eq!(next_plan_node(&plan_path).as_deref(), Some("accept"));

        state.done.push(done_entry("accept"));
        save_state(&path, &state).unwrap();
        assert_eq!(next_plan_node(&plan_path).as_deref(), Some("merge"));
    }

    #[test]
    fn failed_gate_names_the_retry_not_the_successor() {
        let _store = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PLAN.progress.json");
        let mut state = fresh();
        for node in [
            "plan",
            "promote",
            "claim",
            "fork",
            "implement",
            "verify",
            "compile",
        ] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "accept",
            "failed accept",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        save_state(&path, &state).unwrap();
        let plan_path = path.to_string_lossy().into_owned();

        assert_eq!(next_plan_node(&plan_path).as_deref(), Some("accept"));

        let banner = plan_state_banner(path.to_str()).expect("banner for a retrying plan");
        assert!(banner.contains("Next node: `accept`"));
        assert!(!banner.contains("Next node: `merge`"));
        assert!(banner.contains("retry it before advancing"));
    }

    #[test]
    fn accept_brief_names_the_live_launch_requirement() {
        assert!(brief_for("accept", "PLAN", false).contains("live launch"));
    }

    #[test]
    fn accept_refuses_an_empty_artifact() {
        let mut state = fresh();
        for node in [
            "plan",
            "promote",
            "claim",
            "fork",
            "implement",
            "verify",
            "compile",
        ] {
            step(&mut state, node);
        }
        let error = advance(
            &mut state, "accept", "", false, false, None, None, None, None,
        )
        .unwrap_err();
        assert!(error.contains("non-empty artifact"));
    }

    #[test]
    fn unreadable_plan_yields_a_degraded_banner() {
        let _store = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PLAN.progress.json");
        // No state was written to the store for this plan id — the banner must
        // degrade, not vanish (and must not read a stray file from disk).
        std::fs::write(&path, "not valid json").unwrap();
        let banner = plan_state_banner(path.to_str()).expect("a degraded banner, not None");
        assert!(banner.contains("could not be read"));
        assert!(banner.contains("graph read"));
    }

    #[test]
    fn init_read_round_trips() {
        let _store = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PLAN.progress.json");
        let output = run_operation(
            GraphToolInput {
                operation: GraphOperation::Init,
                path: path.to_string_lossy().into_owned(),
                plan: Some("PLAN_A".to_string()),
                repo: Some("zed".to_string()),
                node: None,
                artifact: None,
                protected: None,
                failed: None,
                failure: None,
                cost: None,
                budget: Some(CostBudget {
                    max_tokens: 100_000,
                    max_wall_clock_ms: 600_000,
                }),
                baseline: None,
                ask: None,
                scope: Some("debugger".to_string()),
                reason: None,
                old_text: None,
                new_text: None,
            },
            path.clone(),
            Some("thread-1"),
        )
        .unwrap();
        assert!(matches!(output, GraphToolOutput::Success { .. }));

        let loaded = load_state(&path).unwrap();
        // Phase 1: `name` round-trips the plan name (`PLAN_A`); `repo` is owned
        // by the roadmap metadata writer and stays empty after a graph-only
        // init.
        assert_eq!(loaded.plan, "PLAN_A");
        assert_eq!(loaded.repo, "");
        assert_eq!(loaded.next, vec!["plan".to_string()]);
        let budget = loaded.budget.expect("budget should be stored");
        assert_eq!(budget.max_tokens, 100_000);
        assert_eq!(budget.max_wall_clock_ms, 600_000);
        assert_eq!(loaded.scope.as_deref(), Some("debugger"));
    }

    #[test]
    fn malformed_artifact_is_refused() {
        let mut state = fresh();
        for node in [
            "plan",
            "promote",
            "claim",
            "fork",
            "implement",
            "verify",
            "compile",
            "accept",
        ] {
            step(&mut state, node);
        }
        let error = advance(
            &mut state,
            "merge",
            "not-a-sha",
            false,
            false,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(error.contains("git commit sha"), "error was: {error}");
    }

    #[test]
    fn verbose_claim_artifact_is_refused_at_advance() {
        // B-1: a verbose claim artifact (a sentence, not a bare claim id) is
        // refused by the artifact contract at the `claim` advance, instead of
        // advancing and then stranding the plan at `implement`'s verify_setup.
        let mut state = fresh();
        for node in ["plan", "promote"] {
            step(&mut state, node);
        }
        let error = advance(
            &mut state,
            "claim",
            "I claimed the workstream claim-1 for this plan",
            false,
            false,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(
            error.contains("bare claim id"),
            "error should name the expected shape: {error}"
        );
    }

    #[test]
    fn verbose_fork_artifact_is_refused_at_advance() {
        // B-1: a fork artifact must be a bare branch name; a verbose one is
        // refused at the `fork` advance rather than stranding `verify_setup`.
        let mut state = fresh();
        for node in ["plan", "promote", "claim"] {
            step(&mut state, node);
        }
        let error = advance(
            &mut state,
            "fork",
            "created branch wip/slug on the worktree",
            false,
            false,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(
            error.contains("bare branch name"),
            "error should name the expected shape: {error}"
        );
    }

    #[test]
    fn bare_claim_and_fork_artifacts_still_advance() {
        // B-1 control: the tightened contracts accept the exact forms the
        // ledger and `verify_setup` use — a bare claim id and a bare branch.
        let mut state = fresh();
        step(&mut state, "plan");
        step(&mut state, "promote");
        advance(
            &mut state, "claim", "claim-1", false, false, None, None, None, None,
        )
        .unwrap();
        advance(
            &mut state, "fork", "wip/slug", false, false, None, None, None, None,
        )
        .unwrap();
        assert_eq!(state.current.as_deref(), Some("fork"));
    }

    #[test]
    fn plan_file_path_derives_the_sibling_md_from_any_path_form() {
        // B-2: a `.md` path used to derive `NAME.md.md`, failing the
        // `plan_file_exists` byproduct check. Every input form must derive the
        // same sibling `.md`.
        let md = Path::new("/plans/NAMING.md");
        assert_eq!(plan_file_path(md), Path::new("/plans/NAMING.md"));
        assert_eq!(
            plan_file_path(Path::new("/plans/NAMING.progress.json")),
            Path::new("/plans/NAMING.md")
        );
        assert_eq!(
            plan_file_path(Path::new("/plans/NAMING.json")),
            Path::new("/plans/NAMING.md")
        );
        assert_eq!(
            plan_file_path(Path::new("/plans/NAMING.progress")),
            Path::new("/plans/NAMING.md")
        );
    }

    #[test]
    fn failed_attempt_requires_failure_record() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        let error = advance(
            &mut state, "verify", "report", false, true, None, None, None, None,
        )
        .unwrap_err();
        assert!(error.contains("failure record"), "error was: {error}");
    }

    #[test]
    fn retry_is_bounded_and_exhausts_with_failure_record() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        for attempt in 0..(RETRY_BUDGET - 1) {
            let artifact = format!("report-{attempt}");
            advance(
                &mut state,
                "verify",
                &artifact,
                false,
                true,
                Some(distinct_failure(attempt)),
                None,
                None,
                None,
            )
            .unwrap_or_else(|error| panic!("attempt {attempt} should be allowed: {error}"));
        }
        let error = advance(
            &mut state,
            "verify",
            "report-final",
            false,
            true,
            Some(distinct_failure(9)),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(error.contains("exhausted"), "error was: {error}");
        assert!(error.contains("what_failed"), "error was: {error}");
    }

    #[test]
    fn retry_can_recover_to_passed() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        step(&mut state, "verify");
        let entry = state
            .done
            .iter()
            .find(|entry| entry.node == "verify")
            .unwrap();
        assert!(!entry.failed);
        assert_eq!(entry.attempts.len(), 2);
    }

    #[test]
    fn cost_is_recorded_per_node() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report",
            false,
            false,
            None,
            Some(cost()),
            Some("thread-9"),
            None,
        )
        .unwrap();
        let entry = state
            .done
            .iter()
            .find(|entry| entry.node == "verify")
            .unwrap();
        let recorded = entry.cost.as_ref().expect("cost should be recorded");
        assert_eq!(recorded.wall_clock_ms, 1500);
        assert_eq!(recorded.executor.as_deref(), Some("thread-9"));
        assert_eq!(
            recorded.input_tokens
                + recorded.output_tokens
                + recorded.cache_creation_input_tokens
                + recorded.cache_read_input_tokens,
            155
        );
    }

    #[test]
    fn human_gate_pauses_instead_of_dispatching() {
        let mut state = fresh();
        for node in [
            "plan",
            "promote",
            "claim",
            "fork",
            "implement",
            "verify",
            "compile",
            "accept",
        ] {
            step(&mut state, node);
        }
        let decision = coordinate(&mut state, false, at(0));
        assert_eq!(decision.action, "pause");
        assert_eq!(decision.node.as_deref(), Some("merge"));
        assert_eq!(decision.predicate.as_deref(), Some("human_gate"));
        assert!(!decision.fresh_executor);
    }

    #[test]
    fn coordinate_persists_a_human_gate_blocker() {
        let mut state = fresh();
        for node in [
            "plan",
            "promote",
            "claim",
            "fork",
            "implement",
            "verify",
            "compile",
            "accept",
        ] {
            step(&mut state, node);
        }
        let decision = coordinate(&mut state, false, at(0));
        assert_eq!(decision.action, "pause");
        assert_eq!(decision.node.as_deref(), Some("merge"));
        let blocker = state
            .blocker
            .as_ref()
            .expect("human gate persists a blocker");
        assert_eq!(blocker.edge, "human_gate");
        assert_eq!(blocker.node.as_deref(), Some("merge"));
        // A repeat coordinate keeps pausing — a gate is a decision, not a break.
        let again = coordinate(&mut state, false, at(1));
        assert_eq!(again.action, "pause");
        assert_eq!(again.predicate.as_deref(), Some("human_gate"));
    }

    #[test]
    fn advance_refuses_human_gate_without_authorization() {
        let mut state = fresh();
        for node in [
            "plan",
            "promote",
            "claim",
            "fork",
            "implement",
            "verify",
            "compile",
            "accept",
        ] {
            step(&mut state, node);
        }
        let error = advance(
            &mut state, "merge", SHA, false, false, None, None, None, None,
        )
        .unwrap_err();
        assert!(error.contains("human gate"), "error was: {error}");
        assert!(error.contains("out-of-band"), "error was: {error}");
    }

    #[test]
    fn advance_consumes_human_authorization_once() {
        let mut state = fresh();
        for node in [
            "plan",
            "promote",
            "claim",
            "fork",
            "implement",
            "verify",
            "compile",
            "accept",
        ] {
            step(&mut state, node);
        }
        mint_authorization(&mut state, "merge");
        advance(
            &mut state, "merge", SHA, false, false, None, None, None, None,
        )
        .unwrap();
        assert_eq!(state.current.as_deref(), Some("merge"));
        assert!(state.authorized.is_none(), "the authorization is one-shot");
        // The next gate is not authorized.
        let error = advance(
            &mut state, "release", SHA, false, false, None, None, None, None,
        )
        .unwrap_err();
        assert!(error.contains("human gate"), "error was: {error}");
    }

    #[test]
    fn resume_does_not_mint_human_gate_authorization() {
        let mut state = fresh();
        for node in [
            "plan",
            "promote",
            "claim",
            "fork",
            "implement",
            "verify",
            "compile",
            "accept",
        ] {
            step(&mut state, node);
        }
        // `coordinate` persists a human-gate blocker; `resume` must not mint a token.
        coordinate(&mut state, false, at(0));
        let error = resume(&mut state, "approved in test", at(1)).unwrap_err();
        assert!(error.contains("out-of-band"), "error was: {error}");
        assert!(state.authorized.is_none());
    }

    #[test]
    fn stop_resume_does_not_mint_a_gate_authorization() {
        let mut state = fresh();
        begin(&mut state, "plan", "thread-7", at(0)).unwrap();
        coordinate(&mut state, false, at(STALL_SECONDS + 1));
        assert!(state.blocker.is_some());
        resume(&mut state, "human reviewed the stall", at(0)).unwrap();
        assert!(
            state.authorized.is_none(),
            "a stop resume must not authorize a gate"
        );
    }

    #[test]
    fn a_ready_node_is_dispatched_to_a_fresh_executor() {
        let mut state = fresh();
        let decision = coordinate(&mut state, false, at(0));
        assert_eq!(decision.action, "dispatch");
        assert_eq!(decision.node.as_deref(), Some("plan"));
        assert!(decision.fresh_executor);
        assert!(decision.brief.is_some());
    }

    #[test]
    fn begin_records_the_executor_and_the_active_window() {
        let mut state = fresh();
        begin(&mut state, "plan", "thread-7", at(0)).unwrap();
        let active = state
            .active
            .as_ref()
            .expect("active node should be recorded");
        assert_eq!(active.node, "plan");
        assert_eq!(active.executor, "thread-7");
        advance(
            &mut state, "plan", "artifact", false, false, None, None, None, None,
        )
        .unwrap();
        assert!(state.active.is_none());
    }

    #[test]
    fn a_different_node_cannot_advance_while_one_is_active() {
        let mut state = fresh();
        begin(&mut state, "plan", "thread-7", at(0)).unwrap();
        let error = advance(
            &mut state, "promote", "artifact", false, false, None, None, None, None,
        )
        .unwrap_err();
        assert!(error.contains("cannot advance"), "error was: {error}");
    }

    #[test]
    fn back_edge_reopens_implement_after_a_failed_verify() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        advance(
            &mut state,
            "implement",
            "sha-fixed",
            false,
            false,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(state.back_edges.len(), 1);
        assert_eq!(state.current.as_deref(), Some("implement"));
        // The gate is still recorded as a failure until it is retried; the
        // back-edge re-opened the implementation, not the gate.
        let verify = state
            .done
            .iter()
            .find(|entry| entry.node == "verify")
            .expect("verify should still be recorded");
        assert!(verify.failed);
    }

    #[test]
    fn undeclared_back_edge_is_refused() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement", "verify"] {
            step(&mut state, node);
        }
        // `verify` may re-open `implement`; `compile` may not re-open `verify`
        // because only the implementation is re-openable.
        advance(
            &mut state,
            "compile",
            SHA,
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        let error = advance(
            &mut state, "verify", "report", false, false, None, None, None, None,
        )
        .unwrap_err();
        assert!(error.contains("already done"), "error was: {error}");
    }

    #[test]
    fn a_second_back_edge_traversal_stops_the_plan() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        for traversal in 0..2 {
            let report = format!("report-{traversal}");
            advance(
                &mut state,
                "verify",
                &report,
                false,
                true,
                Some(distinct_failure(traversal)),
                None,
                None,
                None,
            )
            .unwrap();
            let fix = format!("sha-fix-{traversal}");
            advance(
                &mut state,
                "implement",
                &fix,
                false,
                false,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        }
        let decision = coordinate(&mut state, false, at(0));
        assert_eq!(decision.action, "stop");
        assert_eq!(decision.predicate.as_deref(), Some("cross_node_cycle"));
    }

    #[test]
    fn same_error_stops() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report-1",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        advance(
            &mut state,
            "verify",
            "report-2",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        let decision = coordinate(&mut state, false, at(0));
        assert_eq!(decision.action, "stop");
        assert_eq!(decision.predicate.as_deref(), Some("same_error"));
    }

    #[test]
    fn no_semantic_progress_stops() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "same-report",
            false,
            true,
            Some(distinct_failure(0)),
            None,
            None,
            None,
        )
        .unwrap();
        advance(
            &mut state,
            "verify",
            "same-report",
            false,
            true,
            Some(distinct_failure(1)),
            None,
            None,
            None,
        )
        .unwrap();
        let decision = coordinate(&mut state, false, at(0));
        assert_eq!(decision.action, "stop");
        assert_eq!(decision.predicate.as_deref(), Some("no_semantic_progress"));
    }

    #[test]
    fn gate_failure_streak_stops() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        for attempt in 0..GATE_FAILURE_STREAK {
            let artifact = format!("report-{attempt}");
            advance(
                &mut state,
                "verify",
                &artifact,
                false,
                true,
                Some(distinct_failure(attempt)),
                None,
                None,
                None,
            )
            .unwrap();
        }
        let decision = coordinate(&mut state, false, at(0));
        assert_eq!(decision.action, "stop");
        assert_eq!(decision.predicate.as_deref(), Some("gate_failure_streak"));
    }

    #[test]
    fn output_decline_stops() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        let mut full = cost();
        full.output_tokens = 100;
        advance(
            &mut state,
            "verify",
            "report-1",
            false,
            true,
            Some(distinct_failure(0)),
            Some(full),
            None,
            None,
        )
        .unwrap();
        let mut thin = cost();
        thin.output_tokens = 20;
        advance(
            &mut state,
            "verify",
            "report-2",
            false,
            true,
            Some(distinct_failure(1)),
            Some(thin),
            None,
            None,
        )
        .unwrap();
        let decision = coordinate(&mut state, false, at(0));
        assert_eq!(decision.action, "stop");
        assert_eq!(decision.predicate.as_deref(), Some("output_decline"));
    }

    #[test]
    fn stall_stops() {
        let mut state = fresh();
        begin(&mut state, "plan", "thread-7", at(0)).unwrap();
        let decision = coordinate(&mut state, false, at(STALL_SECONDS + 1));
        assert_eq!(decision.action, "stop");
        assert_eq!(decision.predicate.as_deref(), Some("stall"));
        assert!(state.blocker.is_some());
        let resume_error = coordinate(&mut state, false, at(STALL_SECONDS + 2));
        assert_eq!(resume_error.action, "stop");
        resume(&mut state, "human reviewed the stall", at(0)).unwrap();
        let decision = coordinate(&mut state, false, at(STALL_SECONDS + 3));
        assert_eq!(decision.action, "dispatch");
    }

    #[test]
    fn heartbeat_keeps_a_long_node_alive() {
        let mut state = fresh();
        begin(&mut state, "plan", "thread-7", at(0)).unwrap();
        heartbeat(&mut state, at(STALL_SECONDS - 1)).unwrap();
        let decision = coordinate(&mut state, false, at(STALL_SECONDS + 1));
        assert_eq!(decision.action, "continue");
    }

    #[test]
    fn no_progress_burn_warning_is_recorded() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        let mut first = cost();
        first.input_tokens = 10_000;
        advance(
            &mut state,
            "verify",
            "same-report",
            false,
            true,
            Some(distinct_failure(0)),
            Some(first),
            None,
            None,
        )
        .unwrap();
        let mut second = cost();
        second.input_tokens = 40_000;
        advance(
            &mut state,
            "verify",
            "same-report",
            false,
            true,
            Some(distinct_failure(1)),
            Some(second),
            None,
            None,
        )
        .unwrap();
        assert!(
            state
                .warnings
                .iter()
                .any(|warning| warning.kind == "no_progress_burn")
        );
    }

    #[test]
    fn a_long_node_that_produces_a_new_artifact_does_not_warn() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        let mut first = cost();
        first.input_tokens = 500_000;
        advance(
            &mut state,
            "verify",
            "report-1",
            false,
            true,
            Some(distinct_failure(0)),
            Some(first),
            None,
            None,
        )
        .unwrap();
        let mut second = cost();
        second.input_tokens = 800_000;
        advance(
            &mut state,
            "verify",
            "report-2",
            false,
            true,
            Some(distinct_failure(1)),
            Some(second),
            None,
            None,
        )
        .unwrap();
        assert!(
            !state
                .warnings
                .iter()
                .any(|warning| warning.kind == "no_progress_burn")
        );
    }

    #[test]
    fn burn_anomaly_is_provisional_without_a_baseline() {
        let mut state = fresh();
        let mut hot = cost();
        hot.input_tokens = 400_000;
        advance(
            &mut state,
            "plan",
            "artifact",
            false,
            false,
            None,
            Some(hot),
            None,
            None,
        )
        .unwrap();
        let warning = state
            .warnings
            .iter()
            .find(|warning| warning.kind == "burn_anomaly")
            .expect("an anomaly should be recorded");
        assert!(warning.provisional, "no baseline means provisional");
    }

    #[test]
    fn burn_anomaly_uses_a_real_baseline_when_it_has_samples() {
        let baseline = NodeBaseline {
            samples: 5,
            median_tokens: 50_000,
            p90_tokens: 100_000,
            ..Default::default()
        };
        let mut too_cool = cost();
        too_cool.input_tokens = 40_000;
        let warnings = burn_warnings(
            "plan",
            "artifact",
            &[],
            Some(&too_cool),
            Some(&baseline),
            "2026-11-15T12:00:00+00:00",
        );
        assert!(warnings.is_empty());

        let mut hot = cost();
        hot.input_tokens = 200_000;
        let warnings = burn_warnings(
            "plan",
            "artifact",
            &[],
            Some(&hot),
            Some(&baseline),
            "2026-11-15T12:00:00+00:00",
        );
        assert_eq!(warnings.len(), 1);
        assert!(!warnings[0].provisional);
    }

    #[test]
    fn a_repeated_burn_warning_pauses() {
        let mut state = fresh();
        let warning = BurnWarning {
            kind: "no_progress_burn".to_string(),
            node: "plan".to_string(),
            at: String::new(),
            provisional: false,
            detail: "unchanged".to_string(),
        };
        state.done.push(DoneEntry {
            node: "plan".to_string(),
            artifact: "artifact".to_string(),
            at: String::new(),
            failed: false,
            attempts: vec![
                Attempt {
                    at: "1".to_string(),
                    artifact: "artifact".to_string(),
                    failed: false,
                    failure: None,
                    cost: None,
                    warnings: vec![warning.clone()],
                },
                Attempt {
                    at: "2".to_string(),
                    artifact: "artifact".to_string(),
                    failed: false,
                    failure: None,
                    cost: None,
                    warnings: vec![warning],
                },
            ],
            cost: None,
        });
        let decision = coordinate(&mut state, false, at(0));
        assert_eq!(decision.action, "pause");
        assert_eq!(decision.predicate.as_deref(), Some("repeated_burn_warning"));
    }

    #[test]
    fn resume_requires_an_artifact_and_clears_the_blocker() {
        let mut state = fresh();
        begin(&mut state, "plan", "thread-7", at(0)).unwrap();
        coordinate(&mut state, false, at(STALL_SECONDS + 1));
        assert!(resume(&mut state, "  ", at(0)).is_err());
        assert!(state.blocker.is_some());
        resume(&mut state, "human decision", at(0)).unwrap();
        assert!(state.blocker.is_none());
    }

    #[test]
    fn legacy_progress_json_still_loads() {
        let legacy = r#"{
            "plan": "OLD.md",
            "repo": "zed",
            "current": "plan",
            "done": [{
                "node": "plan",
                "artifact": "artifact",
                "at": "2026-11-15T09:00:00+00:00",
                "attempts": [{
                    "at": "2026-11-15T09:00:00+00:00",
                    "artifact": "artifact",
                    "failed": false,
                    "cost": {"input_tokens": 10, "output_tokens": 5}
                }]
            }],
            "next": ["promote"]
        }"#;
        let state: GraphState = serde_json::from_str(legacy).unwrap();
        assert_eq!(state.next, vec!["promote".to_string()]);
        assert!(state.active.is_none());
        assert!(state.warnings.is_empty());
        assert!(state.back_edges.is_empty());
        assert_eq!(spent_tokens(&state), 15);
    }

    #[test]
    fn graph_snapshot_projects_state_and_evidence() {
        let mut state = fresh();
        step(&mut state, "plan");
        step(&mut state, "promote");

        let snapshot = graph_snapshot(&state, Path::new("TRIVIAL.progress.json"));
        assert_eq!(snapshot.plan_id, "trivial");
        assert_eq!(snapshot.path.as_deref(), Some("TRIVIAL.progress.json"));
        assert_eq!(snapshot.done_nodes, vec!["plan", "promote"]);
        assert_eq!(snapshot.spent_tokens, spent_tokens(&state));

        // Phase 1: `name` is carried (seeded on INSERT, never updated on
        // CONFLICT) so a graph-only row reconstructs the plan name; `repo` is
        // owned by the roadmap metadata writer and stays unset in the snapshot.
        assert_eq!(snapshot.name, "TRIVIAL");
        assert!(snapshot.repo.is_none());

        // Evidence carries `gate_exit_code` — a column `progress.json` does not
        // carry — proving the store is a richer co-record, not a re-ingest.
        assert_eq!(snapshot.evidence.len(), 2);
        let plan_evidence = &snapshot.evidence[0];
        assert_eq!(plan_evidence.node, "plan");
        assert_eq!(plan_evidence.artifact_sha.as_deref(), Some("artifact"));
        assert_eq!(plan_evidence.gate_exit_code, Some(0));
    }

    const EXECUTOR: &str = "executor";

    fn artifact_reality(
        plan_file_exists: bool,
        claim_exists: bool,
        fork_exists: bool,
    ) -> ArtifactReality {
        ArtifactReality {
            plan_file_exists,
            claim_exists,
            fork_exists,
            ..ArtifactReality::default()
        }
    }

    fn advanced_through_setup(state: &mut GraphState) {
        for node in ["plan", "promote", "claim", "fork"] {
            step(state, node);
        }
    }

    fn begin_node(state: &mut GraphState, node: &str, at_seconds: i64) {
        begin(state, node, EXECUTOR, at(at_seconds)).unwrap();
    }

    #[test]
    fn implement_refused_without_plan_file() {
        let mut state = fresh();
        advanced_through_setup(&mut state);
        begin_node(&mut state, "implement", 0);
        let error = advance_with_reality(
            &mut state,
            "implement",
            "artifact",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &artifact_reality(false, true, true),
            None,
        )
        .unwrap_err();
        assert!(error.contains("plan file"), "error was: {error}");
    }

    #[test]
    fn implement_refused_without_claim() {
        let mut state = fresh();
        advanced_through_setup(&mut state);
        begin_node(&mut state, "implement", 0);
        let error = advance_with_reality(
            &mut state,
            "implement",
            "artifact",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &artifact_reality(true, false, true),
            None,
        )
        .unwrap_err();
        assert!(error.contains("claim"), "error was: {error}");
    }

    #[test]
    fn implement_refused_without_fork() {
        let mut state = fresh();
        advanced_through_setup(&mut state);
        begin_node(&mut state, "implement", 0);
        let error = advance_with_reality(
            &mut state,
            "implement",
            "artifact",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &artifact_reality(true, true, false),
            None,
        )
        .unwrap_err();
        assert!(error.contains("fork"), "error was: {error}");
    }

    #[test]
    fn implement_advances_when_setup_is_real() {
        let mut state = fresh();
        advanced_through_setup(&mut state);
        begin_node(&mut state, "implement", 0);
        advance_with_reality(
            &mut state,
            "implement",
            "artifact",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &artifact_reality(true, true, true),
            None,
        )
        .unwrap();
        assert_eq!(state.current.as_deref(), Some("implement"));
    }

    #[test]
    fn setup_reality_resolves_plan_claim_and_fork() {
        let dir = tempfile::tempdir().unwrap();
        let plans = dir.path().join("plans").join("in-progress-plans");
        std::fs::create_dir_all(&plans).unwrap();
        let progress = plans.join("PLAN.progress.json");
        std::fs::write(plans.join("PLAN.md"), "plan").unwrap();
        std::fs::write(
            dir.path().join("WORKSTREAMS.json"),
            r#"{"version":1,"claims":[{"id":"claim-1","status":"active","branch":"wip/slug"}]}"#,
        )
        .unwrap();

        let mut state = fresh();
        state.done = ["plan", "promote", "claim", "fork"]
            .into_iter()
            .map(done_entry)
            .collect();
        for entry in &mut state.done {
            match entry.node.as_str() {
                "claim" => entry.artifact = "claim-1".to_string(),
                "fork" => entry.artifact = "wip/slug".to_string(),
                _ => {}
            }
        }

        let reality = compute_artifact_reality(&progress, &state, "implement", "artifact");
        assert!(reality.plan_file_exists);
        assert!(reality.claim_exists);
        assert!(reality.fork_exists);
    }

    #[test]
    fn verify_vm_written_accepts_a_failed_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("VERIFY_FAILED.md");
        std::fs::write(&log, "VERIFY_EXIT 101\n").unwrap();
        let progress = dir.path().join("PLAN.progress.json");

        let reality =
            compute_artifact_reality(&progress, &fresh(), "verify", log.to_str().unwrap());
        assert!(
            reality.verify_vm_written,
            "a failed verify log is still VM-written"
        );
    }

    #[test]
    fn verify_without_exit_marker_is_not_vm_written() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("report.md");
        std::fs::write(&log, "the agent wrote this\n").unwrap();
        let progress = dir.path().join("PLAN.progress.json");

        let reality =
            compute_artifact_reality(&progress, &fresh(), "verify", log.to_str().unwrap());
        assert!(!reality.verify_vm_written);
    }

    #[test]
    fn advance_without_begin_is_refused() {
        let mut state = fresh();
        let error = advance_with_reality(
            &mut state,
            "plan",
            "artifact",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &artifact_reality(true, true, true),
            None,
        )
        .unwrap_err();
        assert!(error.contains("begin"), "error was: {error}");
    }

    #[test]
    fn advance_by_a_finished_executor_s_window_is_allowed() {
        // B-4: the active window is liveness, not a lock. A driver (a different
        // executor) may advance a node begun by a finished sub-agent, so a stale
        // `active` no longer strands the plan until a `graph init` reset.
        let mut state = fresh();
        begin_node(&mut state, "plan", 0);
        advance_with_reality(
            &mut state,
            "plan",
            "artifact",
            false,
            false,
            None,
            None,
            Some("other"),
            None,
            &artifact_reality(true, true, true),
            Some(at(5)),
        )
        .unwrap();
        assert_eq!(state.current.as_deref(), Some("plan"));
        assert!(state.active.is_none());
    }

    #[test]
    fn a_driver_can_clear_a_stale_active_and_re_begin() {
        // B-4: a sub-agent's `begin` leaves `active.executor` naming its own
        // session; the driver clears it with `abandon` and re-begins the node
        // without a full reset.
        let mut state = fresh();
        begin(&mut state, "plan", "sub-agent", at(0)).unwrap();
        let error = begin(&mut state, "plan", "driver", at(1)).unwrap_err();
        assert!(error.contains("already active"), "error was: {error}");

        let cleared = abandon(&mut state, Some("driver")).unwrap();
        assert!(cleared.contains("sub-agent"), "message was: {cleared}");
        assert!(state.active.is_none());
        begin(&mut state, "plan", "driver", at(2)).unwrap();
        let active = state
            .active
            .as_ref()
            .expect("active node should be recorded");
        assert_eq!(active.executor, "driver");
    }

    #[test]
    fn begin_implement_succeeds_after_verify_failed() {
        // B-3: the verify -> implement back-edge must let `begin implement`
        // reopen the node after a failed verify; previously it was refused with
        // "implement is not ready" and a fix could not be committed.
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        begin(&mut state, "implement", EXECUTOR, at(0)).unwrap();
        let active = state
            .active
            .as_ref()
            .expect("implement should be active after the back-edge begin");
        assert_eq!(active.node, "implement");
    }

    #[test]
    fn stale_artifact_is_refused() {
        let mut state = fresh();
        begin_node(&mut state, "plan", 10);
        let error = advance_with_reality(
            &mut state,
            "plan",
            "artifact",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &artifact_reality(true, true, true),
            Some(at(5)),
        )
        .unwrap_err();
        assert!(error.contains("predates"), "error was: {error}");
    }

    #[test]
    fn advance_after_begin_succeeds() {
        let mut state = fresh();
        begin_node(&mut state, "plan", 0);
        advance_with_reality(
            &mut state,
            "plan",
            "artifact",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &artifact_reality(true, true, true),
            Some(at(5)),
        )
        .unwrap();
        assert_eq!(state.current.as_deref(), Some("plan"));
    }

    fn advanced_through_implement(state: &mut GraphState) {
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(state, node);
        }
    }

    fn gate_reality(
        verify_log_exists: bool,
        compile_artifact_exists: bool,
        accept_report_exists: bool,
    ) -> ArtifactReality {
        ArtifactReality {
            verify_log_exists,
            compile_artifact_exists,
            accept_report_exists,
            ..ArtifactReality::default()
        }
    }

    fn notary_reality(verify_vm_written: bool, accept_provenance: Option<&str>) -> ArtifactReality {
        ArtifactReality {
            verify_log_exists: true,
            verify_vm_written,
            compile_artifact_exists: true,
            accept_report_exists: true,
            accept_provenance: accept_provenance.map(str::to_string),
            ..ArtifactReality::default()
        }
    }

    #[test]
    fn verify_refused_without_log() {
        let mut state = fresh();
        advanced_through_implement(&mut state);
        begin_node(&mut state, "verify", 0);
        let error = advance_with_reality(
            &mut state,
            "verify",
            "report",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &gate_reality(false, true, true),
            None,
        )
        .unwrap_err();
        assert!(error.contains("verify log"), "error was: {error}");
    }

    #[test]
    fn compile_refused_without_binary() {
        let mut state = fresh();
        advanced_through_implement(&mut state);
        step(&mut state, "verify");
        begin_node(&mut state, "compile", 0);
        let error = advance_with_reality(
            &mut state,
            "compile",
            SHA,
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &gate_reality(true, false, true),
            None,
        )
        .unwrap_err();
        assert!(error.contains("built binary"), "error was: {error}");
    }

    #[test]
    fn accept_refused_without_report() {
        let mut state = fresh();
        advanced_through_implement(&mut state);
        step(&mut state, "verify");
        step(&mut state, "compile");
        begin_node(&mut state, "accept", 0);
        let error = advance_with_reality(
            &mut state,
            "accept",
            "report",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &gate_reality(true, true, false),
            None,
        )
        .unwrap_err();
        assert!(error.contains("accept report"), "error was: {error}");
    }

    #[test]
    fn gates_advance_with_real_byproducts() {
        let mut state = fresh();
        advanced_through_implement(&mut state);
        begin_node(&mut state, "verify", 0);
        advance_with_reality(
            &mut state,
            "verify",
            "report",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &ArtifactReality {
                verify_vm_written: true,
                ..gate_reality(true, true, true)
            },
            None,
        )
        .unwrap();
        assert_eq!(state.current.as_deref(), Some("verify"));
    }

    #[test]
    fn verify_refused_without_vm_written_result() {
        let mut state = fresh();
        advanced_through_implement(&mut state);
        begin_node(&mut state, "verify", 0);
        let error = advance_with_reality(
            &mut state,
            "verify",
            "report",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &ArtifactReality {
                verify_log_exists: true,
                ..ArtifactReality::default()
            },
            None,
        )
        .unwrap_err();
        assert!(error.contains("VM-written"), "error was: {error}");
    }

    #[test]
    fn accept_refused_without_structured_verdict() {
        let mut state = fresh();
        advanced_through_implement(&mut state);
        step(&mut state, "verify");
        step(&mut state, "compile");
        begin_node(&mut state, "accept", 0);
        let error = advance_with_reality(
            &mut state,
            "accept",
            "report",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &ArtifactReality {
                accept_report_exists: true,
                ..ArtifactReality::default()
            },
            None,
        )
        .unwrap_err();
        assert!(error.contains("provenance"), "error was: {error}");
    }

    #[test]
    fn accept_refused_with_author_provenance() {
        let mut state = fresh();
        advanced_through_implement(&mut state);
        step(&mut state, "verify");
        step(&mut state, "compile");
        begin_node(&mut state, "accept", 0);
        let error = advance_with_reality(
            &mut state,
            "accept",
            "report",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &notary_reality(true, Some(EXECUTOR)),
            None,
        )
        .unwrap_err();
        assert!(error.contains("self-certified"), "error was: {error}");
    }

    #[test]
    fn accept_advances_with_subagent_provenance() {
        let mut state = fresh();
        advanced_through_implement(&mut state);
        step(&mut state, "verify");
        step(&mut state, "compile");
        begin_node(&mut state, "accept", 0);
        advance_with_reality(
            &mut state,
            "accept",
            "report",
            false,
            false,
            None,
            None,
            Some(EXECUTOR),
            None,
            &notary_reality(true, Some("verifier")),
            None,
        )
        .unwrap();
        assert_eq!(state.current.as_deref(), Some("accept"));
    }

    fn graph_input(operation: GraphOperation, path: &Path) -> GraphToolInput {
        GraphToolInput {
            operation,
            path: path.to_string_lossy().into_owned(),
            plan: None,
            repo: None,
            node: None,
            artifact: None,
            protected: None,
            failed: None,
            failure: None,
            cost: None,
            budget: None,
            baseline: None,
            ask: None,
            scope: None,
            reason: None,
            old_text: None,
            new_text: None,
        }
    }

    fn success_message(output: GraphToolOutput) -> String {
        match output {
            GraphToolOutput::Success { message } => message,
            GraphToolOutput::Error { error } => panic!("expected success, got error: {error}"),
        }
    }

    /// A graph mutation writes only to the store — never a `progress.json` file.
    #[test]
    fn graph_mutation_creates_no_progress_json_file() {
        let _store = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PLAN.progress.json");

        let mut input = graph_input(GraphOperation::Init, &path);
        input.plan = Some("PLAN".to_string());
        input.repo = Some("zed".to_string());
        success_message(run_operation(input, path.clone(), Some("thread-1")).unwrap());
        assert!(
            !path.exists(),
            "init must not create a progress.json file on disk"
        );

        let mut input = graph_input(GraphOperation::Begin, &path);
        input.node = Some("plan".to_string());
        success_message(run_operation(input, path.clone(), Some("thread-1")).unwrap());

        let mut input = graph_input(GraphOperation::Advance, &path);
        input.node = Some("plan".to_string());
        input.artifact = Some("artifact".to_string());
        success_message(run_operation(input, path.clone(), Some("thread-1")).unwrap());
        assert!(
            !path.exists(),
            "advance must not create a progress.json file on disk"
        );
    }

    /// The store is authoritative: deleting a stray `progress.json` from disk
    /// does not change what `graph read` / `graph coordinate` report.
    #[test]
    fn store_is_authoritative_when_progress_json_is_absent_or_stale() {
        let store_guard = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PLAN.progress.json");

        // Seed state through `init` + `begin` + `advance`, then read it back.
        let mut input = graph_input(GraphOperation::Init, &path);
        input.plan = Some("PLAN".to_string());
        input.repo = Some("zed".to_string());
        success_message(run_operation(input, path.clone(), Some("thread-1")).unwrap());
        let mut input = graph_input(GraphOperation::Begin, &path);
        input.node = Some("plan".to_string());
        success_message(run_operation(input, path.clone(), Some("thread-1")).unwrap());
        let mut input = graph_input(GraphOperation::Advance, &path);
        input.node = Some("plan".to_string());
        input.artifact = Some("plan-artifact".to_string());
        success_message(run_operation(input, path.clone(), Some("thread-1")).unwrap());

        let before = success_message(
            run_operation(
                graph_input(GraphOperation::Read, &path),
                path.clone(),
                Some("thread-1"),
            )
            .unwrap(),
        );

        // A stale, contradictory file on disk must be ignored.
        std::fs::write(
            &path,
            r#"{"plan":"PLAN","repo":"zed","done":[],"next":["complete"]}"#,
        )
        .unwrap();
        let after_with_stale_file = success_message(
            run_operation(
                graph_input(GraphOperation::Read, &path),
                path.clone(),
                Some("thread-1"),
            )
            .unwrap(),
        );
        assert_eq!(
            before, after_with_stale_file,
            "a stale on-disk progress.json must not change graph read"
        );

        // Deleting the file entirely changes nothing either.
        std::fs::remove_file(&path).unwrap();
        let after_delete = success_message(
            run_operation(
                graph_input(GraphOperation::Read, &path),
                path.clone(),
                Some("thread-1"),
            )
            .unwrap(),
        );
        assert_eq!(
            before, after_delete,
            "removing progress.json must not change graph read"
        );

        // Coordinate also derives from the store, not the disk file.
        let coordinate = success_message(
            run_operation(
                graph_input(GraphOperation::Coordinate, &path),
                path.clone(),
                Some("thread-1"),
            )
            .unwrap(),
        );
        assert!(
            coordinate.contains("\"node\":\"promote\"") || coordinate.contains("promote"),
            "coordinate should dispatch promote from the stored done-set, got: {coordinate}"
        );

        // Sanity: the store really holds the advanced state.
        let state = store_guard
            .store()
            .progress_state(&plan_id_from_graph_path(&path))
            .unwrap()
            .expect("plan stored");
        assert_eq!(state.done.len(), 1);
        assert_eq!(state.done[0].node, "plan");
    }

    /// A `TraversalState` read back from the store reconstructs the exact
    /// `GraphState` shape the tool works with.
    #[test]
    fn traversal_state_reconstructs_graph_state() {
        let _store = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PLAN.progress.json");
        let mut state = fresh();
        state.done = ["plan", "promote", "claim"]
            .into_iter()
            .map(done_entry)
            .collect();
        save_state(&path, &state).unwrap();

        let loaded = load_state(&path).unwrap();
        let original = serde_json::to_value(&state).unwrap();
        let round_tripped = serde_json::to_value(&loaded).unwrap();
        assert_eq!(
            round_tripped["done"], original["done"],
            "done entries must round-trip via the store"
        );
        // Phase 1: `name` round-trips (normalized plan name) while the
        // roadmap-owned `repo` stays empty after a graph-only save.
        assert_eq!(loaded.plan, state.plan);
        assert_eq!(loaded.repo, "");
        assert_eq!(derived_next(&loaded), derived_next(&state));
    }

    fn derived_next(state: &GraphState) -> Vec<String> {
        derive_next(state)
    }

    /// The Phase 5 backfill imports a legacy `progress.json` into the store
    /// idempotently: the state round-trips through `progress_state`, and a
    /// second run replaces the row instead of duplicating it.
    #[test]
    fn backfill_imports_progress_json_idempotently() {
        let store_guard = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("in-progress-plans");
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("BACKFILL_DEMO.progress.json");

        let mut state = fresh();
        state.plan = "BACKFILL_DEMO".to_string();
        step(&mut state, "plan");
        step(&mut state, "promote");
        state.blocker = Some(Blocker {
            edge: "human_gate".to_string(),
            reason: "awaiting operator approval".to_string(),
            spent_tokens: 0,
            last_failure: None,
            node: None,
        });
        let json = serde_json::to_string_pretty(&state).unwrap();
        std::fs::write(&file, json).unwrap();

        let run = || {
            let mut input = graph_input(GraphOperation::Backfill, dir.path());
            input.path = dir.path().to_string_lossy().into_owned();
            success_message(run_operation(input, dir.path().to_path_buf(), None).unwrap())
        };

        assert!(run().contains("Imported 1 plan(s)"));
        let plan_id = plan_id_from_graph_path(&file);
        assert_eq!(plan_id, "backfill-demo");

        let stored = store_guard
            .store()
            .progress_state(&plan_id)
            .unwrap()
            .expect("backfilled plan stored");
        assert_eq!(stored.plan, "BACKFILL_DEMO");
        assert!(stored.repo.is_none());
        assert_eq!(stored.current.as_deref(), Some("promote"));
        assert_eq!(
            stored
                .done
                .iter()
                .map(|entry| entry.node.as_str())
                .collect::<Vec<_>>(),
            vec!["plan", "promote"]
        );
        let blocker = stored.blocker.as_ref().expect("blocker round-trips");
        assert_eq!(blocker.edge, "human_gate");
        assert_eq!(blocker.reason, "awaiting operator approval");
        assert_eq!(
            stored
                .next
                .iter()
                .map(|cursor| cursor.value.as_str())
                .collect::<Vec<_>>(),
            state.next.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(
            stored.path.as_deref(),
            Some(file.to_string_lossy().as_ref())
        );

        // Re-running is idempotent: same count, same single plan row, same
        // state (not a duplicate, not an error).
        assert!(run().contains("Imported 1 plan(s)"));
        let plans = store_guard.store().fleet_plans().unwrap();
        assert_eq!(
            plans.len(),
            1,
            "backfill must not duplicate plans on re-run"
        );
        let replayed = store_guard
            .store()
            .progress_state(&plan_id)
            .unwrap()
            .expect("plan still stored after re-run");
        assert_eq!(replayed, stored);
    }

    /// Resume in the middle of a node across a store round-trip: `continue`
    /// names the exact active node and still carries the recorded failure
    /// record the continuing attempt needs. A response that re-derives context
    /// (restarts at `plan` or drops `last_failure`) falsifies this.
    #[test]
    fn continue_resumes_at_the_exact_node_with_failure_record() {
        let _store = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PLAN.progress.json");
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        begin(&mut state, "verify", "thread-resume", at(0)).unwrap();
        save_state(&path, &state).unwrap();

        let mut loaded = load_state(&path).unwrap();
        let decision = coordinate(&mut loaded, false, at(0));
        assert_eq!(decision.action, "continue", "decision: {decision:?}");
        assert_eq!(
            decision.node.as_deref(),
            Some("verify"),
            "resume must name the active node, not restart at plan: {decision:?}"
        );
        let failure = decision
            .last_failure
            .as_ref()
            .expect("continue must carry the recorded failure record");
        assert_eq!(failure.what_failed, failed_record().what_failed);
        assert_eq!(failure.why, failed_record().why);
        assert_eq!(failure.suggestion, failed_record().suggestion);
    }

    /// A retry `dispatch` computed after a store round-trip still targets the
    /// failed node (not `plan`, not its successor) and feeds the recorded
    /// failure record into the retry attempt.
    #[test]
    fn retry_dispatch_after_store_round_trip_carries_failure_record() {
        let _store = test_store_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PLAN.progress.json");
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        save_state(&path, &state).unwrap();

        let mut loaded = load_state(&path).unwrap();
        let decision = coordinate(&mut loaded, false, Utc::now());
        assert_eq!(decision.action, "dispatch", "decision: {decision:?}");
        assert_eq!(
            decision.node.as_deref(),
            Some("verify"),
            "retry must target verify, not restart at plan or skip to compile: {decision:?}"
        );
        let failure = decision
            .last_failure
            .as_ref()
            .expect("retry dispatch must carry the recorded failure record");
        assert_eq!(failure.what_failed, failed_record().what_failed);
        assert_eq!(failure.why, failed_record().why);
        assert_eq!(failure.suggestion, failed_record().suggestion);
    }

    /// Each retry surfaces the latest attempt's distinct failure record, so the
    /// record advances attempt-over-attempt instead of going stale.
    #[test]
    fn repeated_retries_surface_each_latest_distinct_failure() {
        let mut state = fresh();
        for node in ["plan", "promote", "claim", "fork", "implement"] {
            step(&mut state, node);
        }
        advance(
            &mut state,
            "verify",
            "report",
            false,
            true,
            Some(failed_record()),
            None,
            None,
            None,
        )
        .unwrap();
        let first = coordinate(&mut state, false, at(0));
        assert_eq!(first.action, "dispatch", "decision: {first:?}");
        assert_eq!(first.node.as_deref(), Some("verify"));
        let first_failure = first
            .last_failure
            .as_ref()
            .expect("first retry must carry its failure record");
        assert_eq!(first_failure.what_failed, failed_record().what_failed);

        advance(
            &mut state,
            "verify",
            "report-1",
            false,
            true,
            Some(distinct_failure(1)),
            None,
            None,
            None,
        )
        .unwrap();
        let second = coordinate(&mut state, false, at(1));
        assert_eq!(second.action, "dispatch", "decision: {second:?}");
        assert_eq!(second.node.as_deref(), Some("verify"));
        let second_failure = second
            .last_failure
            .as_ref()
            .expect("second retry must carry the new failure record");
        assert_eq!(second_failure.what_failed, distinct_failure(1).what_failed);
        assert_eq!(second_failure.why, distinct_failure(1).why);
        assert_ne!(
            second_failure.what_failed, first_failure.what_failed,
            "the failure record must advance to the latest attempt, not stay stale"
        );
    }
}
