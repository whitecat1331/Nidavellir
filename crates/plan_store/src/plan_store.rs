//! Schema'd store for dev-flow plan state and evidence (1.29 Phase 2).
//!
//! This store is the single state-of-record the fleet/roadmap/plan views
//! query. With `MOVE_PROGRESS_JSON_TO_DB` `progress.json` is retired as a write
//! target (it is only read as a migration source by `graph backfill`), and the
//! narrative markdown front matter is a **derived projection**, not a second
//! state.
//!
//! # Writer/reader inventory
//!
//! Every column has exactly **one** writer. A writer owns the columns it names
//! and must not touch another writer's columns; the `plan_store` schema below is
//! the contract and the write API methods are the only sanctioned mutation
//! paths:
//!
//! ## `plans`
//!
//! | Column | Single writer | Readers |
//! | --- | --- | --- |
//! | `id` | Whoever creates the row (`apply_graph_snapshot` via
//!   `graph_tool::plan_store_save`, `roadmap.write_plan`, `ingest.write_store`);
//!   the identity *key*, never mutated | every read |
//! | `name`, `repo`, `stage`, `status`, `summary`, `detail`, `order_rank` |
//!   `roadmap.write_plan` / `PlanStore::upsert_plan_metadata` (front-matter
//!   metadata, from `.md` `Stage`/`Status`/`Priority`/`Deferred` + the folder bank
//!   stage) | `fleet_plans`, `roadmap_plans`, `categorized_plans`, `plan`,
//!   `progress_state` (echoes `name`/`repo` to the graph tool) |
//!   — *seeding exception*: `name` is `NOT NULL`, so a writer that creates the
//!   row before `roadmap.write_plan` has seen it (`apply_graph_snapshot`,
//!   `ingest.write_store`) seeds `name` on `INSERT` only (the graph tool seeds
//!   the normalized plan name, the ingest writer the plan id); their `ON
//!   CONFLICT` clauses never update `name`/`repo`, so the roadmap writer's
//!   value is never clobbered (no last-writer-wins). `repo` is nullable and is
//!   never seeded by those writers.
//! | `scope`, `current_node`, `active_node`, `holder`, `heartbeat`,
//!   `blocked_reason`, `blocker_json`, `budget_json`, `spent_tokens`,
//!   `active_started_at`, `path`, `updated_at` | `graph_tool` →
//!   `PlanStore::apply_graph_snapshot` | `fleet_plans`, `plan`, `progress_state`,
//!   `blocker`, `budget`, `scope`, `active_started_at`, `plan_path` |
//! | `debugger_scoped` | `graph_tool::plan_store_save` → `set_debugger_scoped`
//!   (after `apply_graph_snapshot` creates the row) | `debugger_scoped` |
//! | `thread`, `surfaces` | `ingest.write_store` / `upsert_handoff_metadata`
//!   (the researcher handoff artifact) | `handoff` |
//! | `queue_state`, `queue_rank`, `queue_budget`, `queue_holder`,
//!   `queue_updated_at` | the composer queue writer — `PlanStore::enqueue_plan` /
//!   `dequeue_plan` / `set_queue_order` / `set_queue_budget` /
//!   `mark_queue_running` / `mark_queue_paused` / `halt_queue` (the only writer of
//!   these columns; `apply_graph_snapshot` and `roadmap.write_plan` leave them
//!   untouched) | `queue_entries`, `queue_entry`, `queue_state` |
//!
//! ## `composer_state`
//!
//! A single-row table (`id = 1`) holding the global queue switch. Its only
//! writer is the composer queue writer (`halt_queue` / `resume_queue`); readers
//! are `queue_halted` and `composer_tool::fan_out`, which selects nothing while
//! `halted` is set.
//!
//! ## `scheduler_state`
//!
//! A single-row table (`id = 1`) holding the background scheduler's wake
//! stamps: `last_wake` (the scheduler tick's `now` at its most recent wake) and
//! `last_tick_at` (when that tick finished, success or failure). The writer is
//! `PlanStore::record_scheduler_tick`; the reader is `scheduler_state`. The
//! schedule itself is the wall-clock interval, so a restarted scheduler reads
//! `last_wake` and fires overdue immediately instead of losing its place.
//!
//! ## `phases`
//!
//! | Column | Single writer | Readers |
//! | --- | --- | --- |
//! | `plan_id`, `idx`, `title`, `gated`, `acceptance`, `falsifying` |
//!   `ingest.write_store` / `upsert_phase` (the researcher artifact) |
//!   `phases_for`, `handoff` |
//!
//! ## `edges`
//!
//! | Column | Single writer | Readers |
//! | --- | --- | --- |
//! | `from_plan`, `to_plan`, `kind`, `order_rank` | `roadmap.write_plan` /
//!   `PlanStore::replace_edges` — replace-not-append: the plan's outgoing edge
//!   set is deleted and re-inserted as a whole, so a removed `Blocked by:` entry
//!   removes the edge. Both entry points drop a `to_plan` endpoint that names
//!   no plan (no dangling edge is written), and `replace_edges` refuses a
//!   `from_plan` that names no plan | `edges`, `roadmap_plans`, the roadmap
//!   panel |
//!
//! ## Per-traversal tables
//!
//! `plan_nodes`, `next_nodes`, `attempts`, `back_edges`, `warnings`,
//! `authorized` are all owned by `apply_graph_snapshot` and replace-not-append
//! (each replaces the plan's whole set). `evidence` is an upsert owned by
//! `apply_graph_snapshot` (`upsert_evidence`).
//!
//! ## Other tables
//!
//! `claims` (`upsert_claim`, the workstream ledger), `categories` /
//! `plan_categories` (`upsert_category`/`upsert_plan_category`, the categorizer)
//! and `plan_parents` (`upsert_plan_parent`) each have their single writers
//! outside the plan-state columns above.
//!
//! ## Git projections (not stores)
//!
//! * `plans/*.md` front matter → `roadmap.write_plan` (the metadata writer).
//! * `plans/*.progress.json` → retired by `MOVE_PROGRESS_JSON_TO_DB`; read only by
//!   `graph backfill` as an import source, never written.

use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

use anyhow::{Context as _, Result};
use indoc::indoc;
use sqlez::connection::Connection;

/// One-time store repairs are gated on `PRAGMA user_version`, so reopening a
/// store repeats the cheap schema checks but not the row rewrites.
///
/// Version 2 widens the graph snapshot into a lossless superset of
/// `progress.json`: per-attempt history, the full `blocker`, `back_edges`,
/// `warnings`, `authorized`, `budget`, the active window's `started_at`, and a
/// per-node `completed_at`/`failed` pair that carries the real values instead of
/// a save-time stamp.
const SCHEMA_VERSION: i64 = 2;

/// Normalize a plan id to its canonical store key.
///
/// The graph tool addresses a plan by its source filename
/// (`PLAN_OF_ACTION-…-interactive-graph-roadmap.md`), while the roadmap writer
/// keys the same plan by its lowercased, dash-separated stem
/// (`plan-of-action-…-interactive-graph-roadmap`). They name one plan, so the
/// store aliases the filename form onto the stem form at every boundary; an id
/// that is not a filename is left untouched.
pub fn normalize_plan_id(id: &str) -> String {
    let trimmed = id.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.strip_suffix(".md") {
        Some(stem) => stem.replace('_', "-"),
        None => trimmed.to_string(),
    }
}

/// The fleet view's plan row: the graph-state slice Phase 0's projection fixed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetPlanRow {
    pub id: String,
    pub name: String,
    pub repo: Option<String>,
    pub current_node: Option<String>,
    pub active_node: Option<String>,
    pub holder: Option<String>,
    pub heartbeat: Option<String>,
    pub blocked_reason: Option<String>,
    pub spent_tokens: u64,
}

/// The fleet view's agent row (a workstream claim).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimRow {
    pub id: String,
    pub holder: String,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub heartbeat: Option<String>,
    pub note: Option<String>,
}

/// A roadmap edge (`Blocked by` / `Related`) — the Phase 3 DAG substrate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeRow {
    pub from_plan: String,
    pub to_plan: String,
    pub kind: String,
    pub order_rank: Option<i64>,
}

/// The roadmap view's plan row: the priority tier (`order_rank`) and lifecycle
/// stage/status the roadmap panel groups by, plus the plan's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoadmapPlanRow {
    pub id: String,
    pub name: String,
    pub repo: Option<String>,
    pub stage: Option<String>,
    pub status: Option<String>,
    pub order_rank: Option<i64>,
}

/// A phase of a researched plan (the structured artifact the researcher
/// emits, 1.29 Phase 6). `acceptance` is newline-separated criteria; a gated
/// phase must carry a `falsifying` condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseRow {
    pub plan_id: String,
    pub idx: i64,
    pub title: String,
    pub gated: bool,
    pub acceptance: Option<String>,
    pub falsifying: Option<String>,
}

/// The researcher → plan → graph handoff record: the originating thread, the
/// declared surfaces, and the structured phases (the C2 plan artifact).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanHandoff {
    pub thread: Option<String>,
    pub surfaces: Vec<String>,
    pub phases: Vec<PhaseRow>,
}

/// Per-node evidence — the 1.28 ledger slice the plan view renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceRow {
    pub plan_id: String,
    pub node: String,
    pub artifact_sha: Option<String>,
    pub gate_exit_code: Option<i64>,
    pub report_path: Option<String>,
    pub falsifying_condition: Option<String>,
    pub negative_control: Option<i64>,
}

/// A node in the plan taxonomy (`Feature / Bug / QOL / Process` + subcategories).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryRow {
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub rank: i64,
}

/// A plan's category assignment. `source` records whether a human override or
/// the batch categorizer produced it; `input_hash` lets an incremental re-run
/// tell whether the plan changed since the assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanCategoryRow {
    pub plan_id: String,
    pub category_id: String,
    pub source: String,
    pub input_hash: String,
}

/// A slice's parent link (`PLAN_OF_ACTION-*` → the plan it was sliced from).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanParentRow {
    pub plan_id: String,
    pub parent_id: String,
}

/// A plan joined with its category assignment and the state the wheel groups by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategorizedPlanRow {
    pub id: String,
    pub name: String,
    pub repo: Option<String>,
    pub stage: Option<String>,
    pub status: Option<String>,
    pub current_node: Option<String>,
    pub category_id: Option<String>,
    pub category_source: Option<String>,
    /// One-line summary for the wheel leaf (from the plan markdown).
    pub summary: Option<String>,
    /// One-paragraph summary for the plan page.
    pub detail: Option<String>,
}

impl CategorizedPlanRow {
    pub fn lifecycle(&self) -> Lifecycle {
        classify_lifecycle(
            self.stage.as_deref(),
            self.status.as_deref(),
            self.current_node.as_deref(),
        )
    }

    /// The short, leading word(s) of the prose `Status:` field — `in progress`
    /// from `in progress — 3/5`.
    pub fn status_label(&self) -> Option<String> {
        status_head(self.status.as_deref())
    }

    /// Whether the plan is actively being worked: it is live, and either its
    /// status says so or its dev-flow graph has started. A live plan with no
    /// status head and no `current_node` is backlog, not in progress.
    pub fn is_in_flight(&self) -> bool {
        if self.lifecycle() != Lifecycle::Live {
            return false;
        }
        let status_in_progress = status_head(self.status.as_deref())
            .is_some_and(|head| IN_FLIGHT_HEADS.contains(&head.as_str()));
        let node_started = self
            .current_node
            .as_deref()
            .is_some_and(|node| !node.trim().is_empty());
        status_in_progress || node_started
    }
}

/// Whether a plan is still live or belongs behind the History toggle (D3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Live,
    History,
}

const HISTORY_HEADS: &[&str] = &[
    "done",
    "rejected",
    "completed",
    "complete",
    "cancelled",
    "canceled",
    "superseded",
];

/// Status heads that mean "being worked right now" (prose, like
/// [`HISTORY_HEADS`] — only the leading words are significant).
const IN_FLIGHT_HEADS: &[&str] = &["in progress", "in-progress", "in flight", "active"];

fn status_head(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    let head = value
        .split(" — ")
        .next()
        .unwrap_or(value)
        .split(" - ")
        .next()
        .unwrap_or(value)
        .split(':')
        .next()
        .unwrap_or(value)
        .trim();
    Some(head.to_ascii_lowercase())
}

/// Classify lifecycle from the same fields the harness categorizer reads.
/// Status/`stage` values are prose (`done — …`, `in progress — …`), so only the
/// leading word is significant; `current_node == complete` is the tool's own
/// end marker.
pub fn classify_lifecycle(
    stage: Option<&str>,
    status: Option<&str>,
    current_node: Option<&str>,
) -> Lifecycle {
    let node_complete = current_node
        .map(|node| node.trim().eq_ignore_ascii_case("complete"))
        .unwrap_or(false);
    let head_is_history = |value: Option<&str>| {
        status_head(value)
            .map(|head| HISTORY_HEADS.contains(&head.as_str()))
            .unwrap_or(false)
    };
    if node_complete || head_is_history(stage) || head_is_history(status) {
        Lifecycle::History
    } else {
        Lifecycle::Live
    }
}

/// A structured failure record for a failed attempt (D12).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailureRecord {
    pub what_failed: String,
    pub why: String,
    pub suggestion: String,
}

/// Per-node token usage and wall-clock captured for one attempt (D13).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NodeCost {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub wall_clock_ms: u64,
    pub executor: Option<String>,
    pub active_ms: Option<u64>,
}

/// A non-blocking burn warning (Layer D).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BurnWarning {
    pub kind: String,
    pub node: String,
    pub at: String,
    pub provisional: bool,
    pub detail: String,
}

/// A plan's stated budget (D13) — inert data; nothing enforces it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CostBudget {
    pub max_tokens: u64,
    pub max_wall_clock_ms: u64,
}

/// One attempt at a node. `ordinal` is its position within the node's
/// attempt history; `artifact` and `failure` are `None` when the attempt ended
/// without one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttemptRow {
    pub plan_id: String,
    pub node: String,
    pub ordinal: i64,
    pub at: String,
    pub artifact: Option<String>,
    pub failed: bool,
    pub failure: Option<FailureRecord>,
    pub cost: Option<NodeCost>,
    pub warnings: Vec<BurnWarning>,
}

/// A node the graph recorded as done (or recorded as failed), with the real
/// timestamp from the traversal rather than a store save-time stamp. The
/// per-attempt rows that belong to it are joined back from `attempts` by node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoneNode {
    pub node: String,
    pub artifact: Option<String>,
    pub at: String,
    pub failed: bool,
    pub attempts: Vec<AttemptRow>,
    pub cost: Option<NodeCost>,
}

/// The full `blocker` object `progress.json` carries, not only its reason text.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BlockerRow {
    pub edge: String,
    pub reason: String,
    pub spent_tokens: u64,
    pub last_failure: Option<FailureRecord>,
    pub node: Option<String>,
}

/// One traversal of a declared back-edge (Layer C row 6 counts them).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackEdgeRow {
    pub from: String,
    pub to: String,
    pub at: String,
}

/// A one-shot authorization for a human gate, recorded out-of-band by the
/// human and consumed by `advance`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthorizedGate {
    pub node: String,
    pub artifact: String,
    pub at: String,
}

/// One cursor in the traversal's derived ready-set (`progress.json`'s `next`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeCursor {
    pub value: String,
}

/// Everything the graph tool can project into the store at save time. This is
/// a lossless superset of `progress.json`'s `GraphState`: every field the JSON
/// carries has a home here, and `progress_state` rebuilds the JSON shape
/// exactly.
///
/// Only **traversal** columns are owned by `apply_graph_snapshot`; the
/// front-matter metadata (`name`/`repo`/`stage`/`status`/`summary`/`detail`/
/// `order_rank`) belongs to `roadmap.write_plan`. `name` is carried so a row the
/// graph tool creates before the roadmap writer has seen it is seeded with the
/// plan name on `INSERT` only; `apply_graph_snapshot`'s `ON CONFLICT` never
/// updates `name`/`repo`. `repo` is carried for the `GraphState` shape and is
/// not seeded (the roadmap writer owns it).
#[derive(Debug, Clone, Default)]
pub struct GraphSnapshot {
    pub plan_id: String,
    /// Seed-only: the `plans.name` column is `NOT NULL`, so a row created by
    /// the graph tool before `roadmap.write_plan` has seen it is seeded with
    /// the normalized plan name; `ON CONFLICT` never updates it, so the roadmap
    /// metadata writer remains the sole UPDATE writer of `name`.
    pub name: String,
    /// Carried for the `GraphState` shape; never seeded by the traversal writer
    /// (`roadmap.write_plan` owns `plans.repo`).
    pub repo: Option<String>,
    pub scope: Option<String>,
    pub current_node: Option<String>,
    pub path: Option<String>,
    pub active_node: Option<String>,
    pub holder: Option<String>,
    pub heartbeat: Option<String>,
    pub started_at: Option<String>,
    pub blocked_reason: Option<String>,
    pub blocker: Option<BlockerRow>,
    pub budget: Option<CostBudget>,
    pub spent_tokens: u64,
    pub done_nodes: Vec<String>,
    pub done: Vec<DoneNode>,
    pub next: Vec<NodeCursor>,
    pub attempts: Vec<AttemptRow>,
    pub back_edges: Vec<BackEdgeRow>,
    pub warnings: Vec<BurnWarning>,
    pub authorized: Option<AuthorizedGate>,
    pub evidence: Vec<EvidenceRow>,
}

/// The `progress.json`-shaped state the store rebuilds from its relational
/// rows, returned by [`PlanStore::progress_state`]. Every traversal field the
/// JSON carries has a home here — the snapshot is a lossless superset, so
/// `apply_graph_snapshot` followed by `progress_state` returns field-equal
/// values for the traversal columns.
///
/// `plan`/`repo` echo the identity columns that `roadmap.write_plan` owns (so
/// the graph tool can reconstruct its `GraphState`); they are read-only here,
/// so a store row with no roadmap metadata echoes its id as `plan` and `None`
/// as `repo` rather than whatever the graph tool held in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraversalState {
    pub plan: String,
    pub repo: Option<String>,
    pub scope: Option<String>,
    pub current: Option<String>,
    pub done: Vec<DoneNode>,
    pub next: Vec<NodeCursor>,
    pub blocker: Option<BlockerRow>,
    pub budget: Option<CostBudget>,
    pub active_node: Option<String>,
    pub holder: Option<String>,
    pub heartbeat: Option<String>,
    pub started_at: Option<String>,
    pub back_edges: Vec<BackEdgeRow>,
    pub warnings: Vec<BurnWarning>,
    pub authorized: Option<AuthorizedGate>,
    pub attempts: Vec<AttemptRow>,
    pub path: Option<String>,
}

/// The slice of `BlockerRow` that lives in its own `plans` columns. The reason
/// text is the exception: `blocked_reason` (a fleet-view column that predates
/// the full blocker object) already carries it, so the blocker JSON omits it
/// and `blocker()` recombines the two.
#[derive(serde::Serialize, serde::Deserialize)]
struct BlockerFields {
    edge: String,
    spent_tokens: u64,
    last_failure: Option<FailureRecord>,
    node: Option<String>,
}

/// The `blocker` object and the stated budget are each one JSON column rather
/// than flattened scalar columns. They are stored and read as a unit, and the
/// flattened form pushes the `plans` upsert past `sqlez`'s 16-tuple `Bind`
/// ceiling.
fn encode_blocker(blocker: &BlockerRow) -> Result<String> {
    let fields = BlockerFields {
        edge: blocker.edge.clone(),
        spent_tokens: blocker.spent_tokens,
        last_failure: blocker.last_failure.clone(),
        node: blocker.node.clone(),
    };
    serde_json::to_string(&fields).context("Failed to encode blocker")
}

fn parse_blocker(raw: &str, reason: String) -> Result<BlockerRow> {
    let fields: BlockerFields = serde_json::from_str(raw).context("Failed to decode blocker")?;
    Ok(BlockerRow {
        edge: fields.edge,
        reason,
        spent_tokens: fields.spent_tokens,
        last_failure: fields.last_failure,
        node: fields.node,
    })
}

/// Recombine the blocker from its two `plans` columns. `blocker_json` carries
/// everything except the reason text; when it is absent but `blocked_reason` is
/// set (a fleet-view-only blocker), surface the reason alone.
fn blocker_from_columns(
    blocked_reason: Option<String>,
    blocker_json: Option<String>,
) -> Result<Option<BlockerRow>> {
    match blocker_json {
        Some(json) => parse_blocker(&json, blocked_reason.unwrap_or_default()).map(Some),
        None => Ok(blocked_reason.map(|reason| BlockerRow {
            reason,
            ..BlockerRow::default()
        })),
    }
}

/// Map every plan to the plans its `Blocked by:` edges name (the `to_plan` of a
/// `kind = 'blocked_by'` edge), sorted for a stable readout order.
fn blocked_by_edges(edges: &[EdgeRow]) -> BTreeMap<String, Vec<String>> {
    let mut waiting_on: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for edge in edges {
        if edge.kind == "blocked_by" {
            waiting_on
                .entry(edge.from_plan.clone())
                .or_default()
                .push(edge.to_plan.clone());
        }
    }
    for targets in waiting_on.values_mut() {
        targets.sort();
    }
    waiting_on
}

fn encode_budget(budget: &CostBudget) -> Result<String> {
    serde_json::to_string(budget).context("Failed to encode budget")
}

fn parse_budget(raw: &str) -> Result<CostBudget> {
    serde_json::from_str(raw).context("Failed to decode budget")
}

fn encode_failure(failure: Option<&FailureRecord>) -> Result<Option<String>> {
    failure
        .map(|failure| serde_json::to_string(failure).context("Failed to encode failure record"))
        .transpose()
}

fn parse_failure(raw: Option<&str>) -> Result<Option<FailureRecord>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str::<FailureRecord>(raw)
        .map(Some)
        .context("Failed to decode failure record")
}

fn encode_cost(cost: Option<&NodeCost>) -> Result<Option<String>> {
    cost.map(|cost| serde_json::to_string(cost).context("Failed to encode cost"))
        .transpose()
}

fn parse_cost(raw: Option<&str>) -> Result<Option<NodeCost>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str::<NodeCost>(raw)
        .map(Some)
        .context("Failed to decode cost")
}

/// The per-attempt history is carried flat in `GraphSnapshot.attempts`; a
/// caller that mirrors `progress.json`'s `done[].attempts` inline gets the
/// same rows by flattening them here, in node order and then attempt order.
fn flatten_attempts(snapshot: &GraphSnapshot) -> Vec<AttemptRow> {
    if !snapshot.attempts.is_empty() {
        return snapshot.attempts.clone();
    }
    let mut attempts = Vec::new();
    for done in &snapshot.done {
        for (ordinal, attempt) in done.attempts.iter().enumerate() {
            let mut row = attempt.clone();
            row.plan_id = snapshot.plan_id.to_string();
            row.node = done.node.clone();
            row.ordinal = ordinal as i64;
            attempts.push(row);
        }
    }
    attempts
}

/// The burn warnings recorded on one attempt are a small `Vec` carried as a
/// JSON array in the `attempts.warnings_json` column: they are read and written
/// as a unit per attempt, and keeping them inline avoids a second table keyed
/// on `(plan_id, node, ordinal)`.
fn encode_attempt_warnings(warnings: &[BurnWarning]) -> Result<String> {
    serde_json::to_string(warnings).context("Failed to encode attempt warnings")
}

fn parse_attempt_warnings(raw: Option<&str>) -> Result<Vec<BurnWarning>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<BurnWarning>>(raw).context("Failed to decode attempt warnings")
}

/// A proposed edit to a plan file, emitted by the plan's driver and awaiting an
/// operator accept/reject (Phase J / D17). `old_text` to `new_text` is the exact
/// replacement; `status` is `pending` until the operator accepts or rejects it.
#[derive(Debug, Clone, PartialEq)]
pub struct AmendmentRow {
    pub id: String,
    pub plan_id: String,
    pub reason: String,
    pub old_text: String,
    pub new_text: String,
    pub status: String,
}

/// A queued plan's single-writer composer-queue row. `queue_rank` orders the
/// queue independently of the roadmap's `order_rank`; `queue_budget` is the
/// concurrency budget the plan consumes when a driver runs it; `queue_holder`
/// names the driver thread that owns the queued plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    pub plan_id: String,
    pub state: String,
    pub rank: Option<i64>,
    pub budget: Option<i64>,
    pub holder: Option<String>,
    pub updated_at: Option<String>,
    /// Driver status: the plan's current node in the dev-flow route
    /// (`plans.current_node`).
    pub node: Option<String>,
    /// Driver status: the node currently being worked (`plans.active_node`).
    pub active_node: Option<String>,
    /// Driver status: the active-window heartbeat timestamp (`plans.heartbeat`).
    pub heartbeat: Option<String>,
    /// Driver status: the traversal blocker, from `plans.blocked_reason` plus
    /// `plans.blocker_json` (edge / node / last failure).
    pub blocker: Option<BlockerRow>,
    /// Driver status: the plans this plan's `Blocked by:` edges name
    /// (`edges.to_plan` where `kind = 'blocked_by'`) — what it is waiting on.
    pub waiting_on: Vec<String>,
}

/// The scheduler's persisted wake stamps: when it last woke (the tick's `now`)
/// and when that tick finished. Both are `None` until the scheduler's first
/// tick.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SchedulerState {
    pub last_wake: Option<String>,
    pub last_tick_at: Option<String>,
}

/// Queue state of a plan waiting for a driver thread to pick it up.
pub const QUEUE_STATE_QUEUED: &str = "queued";
/// Queue state of a plan whose driver thread has been spawned.
pub const QUEUE_STATE_RUNNING: &str = "running";
/// Queue state of a plan whose driver paused it (a break predicate fired or
/// the operator stopped it). A paused plan is skipped by the next fan-out, so
/// one stuck driver never blocks the rest of the queue.
pub const QUEUE_STATE_PAUSED: &str = "paused";

/// The composer's default concurrency budget: how many queued plans a fan-out
/// starts driving at once when neither the caller nor the queue row sets one.
pub const DEFAULT_QUEUE_CONCURRENCY_BUDGET: i64 = 2;

/// The queued plans a fan-out should start, in `queue_rank` order, capped at
/// `total_budget` drivers (each plan occupies one driver slot).
///
/// `entries` is expected in `queue_rank` order (the order `queue_entries()`
/// returns); only plans whose state is `queued` are selected, so a plan a
/// previous fan-out already marked `running` is not started a second time. A
/// budget of 0 (or less) selects nothing.
pub fn select_queued_for_fanout(entries: &[QueueEntry], total_budget: i64) -> Vec<QueueEntry> {
    let cap = total_budget.max(0) as usize;
    entries
        .iter()
        .filter(|entry| entry.state == QUEUE_STATE_QUEUED)
        .take(cap)
        .cloned()
        .collect()
}

pub struct PlanStore {
    connection: Connection,
}

impl PlanStore {
    /// Open the on-disk store under the Zed data dir, creating the schema.
    pub fn open_default() -> Result<Self> {
        if *zed_env_vars::ZED_STATELESS {
            return Self::open_in_memory();
        }
        let dir = paths::data_dir().join("plans");
        std::fs::create_dir_all(&dir).context("Failed to create plans data dir")?;
        Self::open_at(&dir.join("plans.db"))
    }

    /// Open an in-memory store (tests, stateless contexts).
    pub fn open_in_memory() -> Result<Self> {
        let connection = Connection::open_memory(None);
        Self::init(connection)
    }

    /// Open (or create) the store at `path`.
    pub fn open_at(path: &Path) -> Result<Self> {
        let connection = Connection::open_file(&path.to_string_lossy());
        Self::init(connection)
    }

    fn init(connection: Connection) -> Result<Self> {
        Self::create_schema(&connection)?;
        Self::migrate(&connection)?;
        Ok(Self { connection })
    }

    fn create_schema(connection: &Connection) -> Result<()> {
        connection.exec("PRAGMA journal_mode=WAL;")?()?;
        // Column ownership is the contract (see the module docs): `name`/`repo`/
        // `stage`/`status`/`summary`/`detail`/`order_rank` are front-matter
        // metadata written only by `roadmap.write_plan`; `scope`/`current_node`/
        // `active_node`/`holder`/`heartbeat`/`blocked_*`/`spent_tokens`/
        // `active_started_at`/`path`/`blocker_json`/`budget_json` are traversal
        // state written only by `apply_graph_snapshot`; `thread`/`surfaces` are
        // the researcher handoff written only by `ingest.write_store`.
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS plans (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                repo TEXT,
                stage TEXT,
                status TEXT,
                current_node TEXT,
                path TEXT,
                active_node TEXT,
                holder TEXT,
                heartbeat TEXT,
                blocked_reason TEXT,
                spent_tokens INTEGER NOT NULL DEFAULT 0,
                debugger_scoped INTEGER NOT NULL DEFAULT 0,
                queue_state TEXT NOT NULL DEFAULT 'none',
                queue_rank INTEGER,
                queue_budget INTEGER,
                queue_holder TEXT,
                queue_updated_at TEXT,
                summary TEXT,
                detail TEXT,
                thread TEXT,
                surfaces TEXT,
                order_rank INTEGER,
                scope TEXT,
                active_started_at TEXT,
                blocker_json TEXT,
                budget_json TEXT,
                updated_at TEXT NOT NULL
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS plan_nodes (
                plan_id TEXT NOT NULL,
                node TEXT NOT NULL,
                completed_at TEXT NOT NULL,
                artifact TEXT,
                failed INTEGER NOT NULL DEFAULT 0,
                cost_json TEXT,
                PRIMARY KEY (plan_id, node)
            )
        "})?()?;
        // `plan_nodes` is keyed by `(plan_id, node)`; `attempts` and
        // `back_edges` are ordered sequences, so each carries its position
        // rather than relying on implicit rowid order across deletes.
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS next_nodes (
                plan_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                node TEXT NOT NULL,
                PRIMARY KEY (plan_id, ordinal)
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS attempts (
                plan_id TEXT NOT NULL,
                node TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                at TEXT NOT NULL,
                artifact TEXT,
                failed INTEGER NOT NULL DEFAULT 0,
                failure_json TEXT,
                cost_json TEXT,
                warnings_json TEXT,
                PRIMARY KEY (plan_id, node, ordinal)
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS back_edges (
                plan_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                from_node TEXT NOT NULL,
                to_node TEXT NOT NULL,
                traversed_at TEXT NOT NULL,
                PRIMARY KEY (plan_id, ordinal)
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS warnings (
                plan_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                kind TEXT NOT NULL,
                node TEXT NOT NULL,
                at TEXT NOT NULL,
                provisional INTEGER NOT NULL DEFAULT 0,
                detail TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (plan_id, ordinal)
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS authorized (
                plan_id TEXT PRIMARY KEY,
                node TEXT NOT NULL,
                artifact TEXT NOT NULL,
                at TEXT NOT NULL
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS claims (
                id TEXT PRIMARY KEY,
                holder TEXT NOT NULL,
                repo TEXT,
                branch TEXT,
                heartbeat TEXT,
                note TEXT,
                updated_at TEXT NOT NULL
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS edges (
                from_plan TEXT NOT NULL,
                to_plan TEXT NOT NULL,
                kind TEXT NOT NULL,
                order_rank INTEGER,
                PRIMARY KEY (from_plan, to_plan, kind)
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS evidence (
                plan_id TEXT NOT NULL,
                node TEXT NOT NULL,
                artifact_sha TEXT,
                gate_exit_code INTEGER,
                report_path TEXT,
                falsifying_condition TEXT,
                negative_control INTEGER,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (plan_id, node)
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS categories (
                id TEXT PRIMARY KEY,
                parent_id TEXT,
                name TEXT NOT NULL,
                rank INTEGER NOT NULL DEFAULT 0
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS plan_categories (
                plan_id TEXT PRIMARY KEY,
                category_id TEXT NOT NULL,
                source TEXT NOT NULL DEFAULT 'auto',
                input_hash TEXT NOT NULL DEFAULT '',
                assigned_at TEXT NOT NULL
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS plan_parents (
                plan_id TEXT PRIMARY KEY,
                parent_id TEXT NOT NULL,
                source TEXT NOT NULL DEFAULT 'parent',
                updated_at TEXT NOT NULL
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS amendments (
                id TEXT PRIMARY KEY,
                plan_id TEXT NOT NULL,
                reason TEXT NOT NULL,
                old_text TEXT NOT NULL,
                new_text TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                created_at TEXT NOT NULL
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS phases (
                plan_id TEXT NOT NULL,
                idx INTEGER NOT NULL,
                title TEXT NOT NULL,
                gated INTEGER NOT NULL DEFAULT 0,
                acceptance TEXT,
                falsifying TEXT,
                PRIMARY KEY (plan_id, idx)
            )
        "})?()?;
        // Single-row global queue switch (composer Phase 3): `halted` stops
        // every driver at once. The row is seeded here so later writers can
        // UPDATE it without an upsert race; the composer queue writer is its
        // only writer (`halt_queue`/`resume_queue`).
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS composer_state (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                halted INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL
            )
        "})?()?;
        connection.exec(indoc! {"
            INSERT OR IGNORE INTO composer_state (id, halted, updated_at)
            VALUES (1, 0, datetime('now'))
        "})?()?;
        // Single-row scheduler wake stamps (composer Phase 7): `last_wake` is
        // the tick's `now`, `last_tick_at` the tick's completion; a restarted
        // scheduler re-reads them from the store rather than an in-memory
        // timer. Seeded so a later tick can UPDATE without an upsert race.
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS scheduler_state (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                last_wake TEXT,
                last_tick_at TEXT
            )
        "})?()?;
        connection.exec(indoc! {"
            INSERT OR IGNORE INTO scheduler_state (id, last_wake, last_tick_at)
            VALUES (1, NULL, NULL)
        "})?()?;
        Ok(())
    }

    /// Bring a pre-existing store up to the current schema, then repair plan
    /// identity so every edge resolves to one row.
    ///
    /// `CREATE TABLE IF NOT EXISTS` cannot add a column to an existing table, so
    /// stores created before the debugger-scope marker need an explicit
    /// `ALTER TABLE`. The identity repair is gated once; the column check is
    /// cheap enough to repeat on every open.
    fn migrate(connection: &Connection) -> Result<()> {
        // Tables first: an old store gets the v2 tables from
        // `ensure_graph_tables`, and the column-altering passes below must see
        // those tables before they can add a column to them.
        Self::ensure_graph_tables(connection)?;
        Self::ensure_plan_columns(connection)?;
        Self::ensure_node_columns(connection)?;
        Self::ensure_warning_columns(connection)?;

        let mut version_select = connection.select::<i64>("PRAGMA user_version")?;
        let version = version_select()?.into_iter().next().unwrap_or(0);
        if version < SCHEMA_VERSION {
            if version < 1 {
                Self::dedupe_plan_identities(connection)?;
                Self::clean_dangling_edges(connection)?;
            }
            if version < 2 {
                Self::backfill_done_nodes(connection)?;
            }
            connection.exec("PRAGMA user_version = 2")?()?;
        }
        Ok(())
    }

    fn ensure_plan_columns(connection: &Connection) -> Result<()> {
        for (column, ddl) in [
            ("debugger_scoped", "INTEGER NOT NULL DEFAULT 0"),
            ("summary", "TEXT"),
            ("detail", "TEXT"),
            ("path", "TEXT"),
            ("thread", "TEXT"),
            ("surfaces", "TEXT"),
            ("scope", "TEXT"),
            ("active_started_at", "TEXT"),
            ("blocker_json", "TEXT"),
            ("budget_json", "TEXT"),
            ("queue_state", "TEXT NOT NULL DEFAULT 'none'"),
            ("queue_rank", "INTEGER"),
            ("queue_budget", "INTEGER"),
            ("queue_holder", "TEXT"),
            ("queue_updated_at", "TEXT"),
        ] {
            Self::ensure_column(connection, "plans", column, ddl)?;
        }
        Self::migrate_plan_json_columns(connection)
    }

    /// A store written before `blocker_json`/`budget_json` existed carries the
    /// flattened `blocker_*`/`budget_*` columns; fold them into the JSON
    /// columns once, then drop the old columns so nothing reads a stale flat
    /// copy after a rewrite.
    fn migrate_plan_json_columns(connection: &Connection) -> Result<()> {
        let mut select = connection.select::<(i64, String, String, i64, Option<String>, i64)>(
            "PRAGMA table_info(plans)",
        )?;
        let columns: HashSet<String> = select()?.into_iter().map(|(_, name, ..)| name).collect();
        let legacy_columns = [
            "blocker_edge",
            "blocker_spent_tokens",
            "blocker_last_failure_what_failed",
            "blocker_last_failure_why",
            "blocker_last_failure_suggestion",
            "blocker_node",
            "budget_set",
            "budget_max_tokens",
            "budget_max_wall_clock_ms",
        ];
        if !legacy_columns
            .iter()
            .any(|column| columns.contains(*column))
        {
            return Ok(());
        }
        connection.exec(indoc! {"
            UPDATE plans SET
                blocker_json = CASE
                    WHEN blocker_edge IS NULL AND blocker_last_failure_what_failed IS NULL
                         AND blocker_node IS NULL THEN blocker_json
                    ELSE json_object(
                        'edge', COALESCE(blocker_edge, ''),
                        'spent_tokens', blocker_spent_tokens,
                        'last_failure', CASE
                            WHEN blocker_last_failure_what_failed IS NULL THEN NULL
                            ELSE json_object(
                                'what_failed', blocker_last_failure_what_failed,
                                'why', COALESCE(blocker_last_failure_why, ''),
                                'suggestion', COALESCE(blocker_last_failure_suggestion, '')
                            )
                        END,
                        'node', blocker_node
                    )
                END,
                budget_json = CASE
                    WHEN budget_set = 0 THEN budget_json
                    ELSE json_object(
                        'max_tokens', budget_max_tokens,
                        'max_wall_clock_ms', budget_max_wall_clock_ms
                    )
                END
        "})?()?;
        for column in legacy_columns {
            connection.exec(&format!("ALTER TABLE plans DROP COLUMN {column}"))?()?;
        }
        Ok(())
    }

    fn ensure_node_columns(connection: &Connection) -> Result<()> {
        for (column, ddl) in [
            ("artifact", "TEXT"),
            ("failed", "INTEGER NOT NULL DEFAULT 0"),
            ("cost_json", "TEXT"),
        ] {
            Self::ensure_column(connection, "plan_nodes", column, ddl)?;
        }
        Self::migrate_node_json_columns(connection)
    }

    fn migrate_node_json_columns(connection: &Connection) -> Result<()> {
        let mut select = connection.select::<(i64, String, String, i64, Option<String>, i64)>(
            "PRAGMA table_info(plan_nodes)",
        )?;
        let columns: HashSet<String> = select()?.into_iter().map(|(_, name, ..)| name).collect();
        let legacy_columns = [
            "cost_input_tokens",
            "cost_output_tokens",
            "cost_cache_creation_input_tokens",
            "cost_cache_read_input_tokens",
            "cost_wall_clock_ms",
            "cost_executor",
            "cost_active_ms",
        ];
        if !legacy_columns
            .iter()
            .any(|column| columns.contains(*column))
        {
            return Ok(());
        }
        connection.exec(indoc! {"
            UPDATE plan_nodes SET
                cost_json = CASE
                    WHEN cost_input_tokens IS NULL THEN cost_json
                    ELSE json_object(
                        'input_tokens', cost_input_tokens,
                        'output_tokens', COALESCE(cost_output_tokens, 0),
                        'cache_creation_input_tokens', COALESCE(cost_cache_creation_input_tokens, 0),
                        'cache_read_input_tokens', COALESCE(cost_cache_read_input_tokens, 0),
                        'wall_clock_ms', COALESCE(cost_wall_clock_ms, 0),
                        'executor', cost_executor,
                        'active_ms', cost_active_ms
                    )
                END
        "})?()?;
        for column in legacy_columns {
            connection.exec(&format!("ALTER TABLE plan_nodes DROP COLUMN {column}"))?()?;
        }
        Ok(())
    }

    fn ensure_warning_columns(connection: &Connection) -> Result<()> {
        for (column, ddl) in [
            ("provisional", "INTEGER NOT NULL DEFAULT 0"),
            ("detail", "TEXT NOT NULL DEFAULT ''"),
        ] {
            Self::ensure_column(connection, "warnings", column, ddl)?;
        }
        Ok(())
    }

    /// `CREATE TABLE IF NOT EXISTS` in `create_schema` only runs on a fresh
    /// store; a store created before these tables existed gets them here.
    fn ensure_graph_tables(connection: &Connection) -> Result<()> {
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS next_nodes (
                plan_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                node TEXT NOT NULL,
                PRIMARY KEY (plan_id, ordinal)
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS attempts (
                plan_id TEXT NOT NULL,
                node TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                at TEXT NOT NULL,
                artifact TEXT,
                failed INTEGER NOT NULL DEFAULT 0,
                failure_json TEXT,
                cost_json TEXT,
                warnings_json TEXT,
                PRIMARY KEY (plan_id, node, ordinal)
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS back_edges (
                plan_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                from_node TEXT NOT NULL,
                to_node TEXT NOT NULL,
                traversed_at TEXT NOT NULL,
                PRIMARY KEY (plan_id, ordinal)
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS warnings (
                plan_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                kind TEXT NOT NULL,
                node TEXT NOT NULL,
                at TEXT NOT NULL,
                provisional INTEGER NOT NULL DEFAULT 0,
                detail TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (plan_id, ordinal)
            )
        "})?()?;
        connection.exec(indoc! {"
            CREATE TABLE IF NOT EXISTS authorized (
                plan_id TEXT PRIMARY KEY,
                node TEXT NOT NULL,
                artifact TEXT NOT NULL,
                at TEXT NOT NULL
            )
        "})?()?;
        Ok(())
    }

    fn ensure_column(connection: &Connection, table: &str, column: &str, ddl: &str) -> Result<()> {
        let mut select = connection.select::<(i64, String, String, i64, Option<String>, i64)>(
            &format!("PRAGMA table_info({table})"),
        )?;
        let columns: HashSet<String> = select()?.into_iter().map(|(_, name, ..)| name).collect();
        if !columns.contains(column) {
            connection.exec(&format!("ALTER TABLE {table} ADD COLUMN {column} {ddl}"))?()?;
        }
        Ok(())
    }

    /// A store created before the per-node `failed` column encoded failure only
    /// through `evidence.gate_exit_code`, and `plan_nodes.completed_at` held the
    /// save time rather than the node's real timestamp. Fill both from the
    /// evidence row that already names the node's artifact, once, on upgrade.
    fn backfill_done_nodes(connection: &Connection) -> Result<()> {
        let mut update = connection.exec(indoc! {"
            UPDATE plan_nodes SET
                artifact = (SELECT artifact_sha FROM evidence
                            WHERE evidence.plan_id = plan_nodes.plan_id
                              AND evidence.node = plan_nodes.node),
                failed = COALESCE((SELECT gate_exit_code FROM evidence
                                    WHERE evidence.plan_id = plan_nodes.plan_id
                                      AND evidence.node = plan_nodes.node), 0)
        "})?;
        update()
    }

    /// Merge rows that name the same plan through different id spellings into
    /// one canonical row: fill the survivor's empty columns from the twin, move
    /// its nodes/evidence/edges across, then drop the twin.
    fn dedupe_plan_identities(connection: &Connection) -> Result<()> {
        let mut id_select = connection.select::<String>("SELECT id FROM plans")?;
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for id in id_select()? {
            groups.entry(normalize_plan_id(&id)).or_default().push(id);
        }

        for (canonical, group) in groups {
            if group.len() < 2 {
                continue;
            }
            let survivor = group
                .iter()
                .find(|id| **id == canonical)
                .cloned()
                .or_else(|| group.first().cloned());
            let Some(survivor) = survivor else {
                continue;
            };
            for twin in group.iter().filter(|id| **id != survivor) {
                Self::merge_plan_row(connection, &survivor, twin)?;
                Self::remap_plan_dependents(connection, &survivor, twin)?;
                let mut delete =
                    connection.exec_bound::<String>("DELETE FROM plans WHERE id = ?1")?;
                delete(twin.clone())?;
            }
        }
        Ok(())
    }

    fn merge_plan_row(connection: &Connection, survivor: &str, twin: &str) -> Result<()> {
        let mut update = connection.exec_bound::<(String, String)>(indoc! {"
            UPDATE plans SET
                repo = COALESCE(repo, (SELECT repo FROM plans WHERE id = ?2)),
                stage = COALESCE(stage, (SELECT stage FROM plans WHERE id = ?2)),
                status = COALESCE(status, (SELECT status FROM plans WHERE id = ?2)),
                current_node = COALESCE(current_node, (SELECT current_node FROM plans WHERE id = ?2)),
                active_node = COALESCE(active_node, (SELECT active_node FROM plans WHERE id = ?2)),
                holder = COALESCE(holder, (SELECT holder FROM plans WHERE id = ?2)),
                heartbeat = COALESCE(heartbeat, (SELECT heartbeat FROM plans WHERE id = ?2)),
                blocked_reason = COALESCE(blocked_reason, (SELECT blocked_reason FROM plans WHERE id = ?2)),
                spent_tokens = MAX(spent_tokens, (SELECT spent_tokens FROM plans WHERE id = ?2)),
                debugger_scoped = MAX(debugger_scoped, (SELECT debugger_scoped FROM plans WHERE id = ?2)),
                order_rank = COALESCE(order_rank, (SELECT order_rank FROM plans WHERE id = ?2)),
                updated_at = MAX(updated_at, (SELECT updated_at FROM plans WHERE id = ?2))
            WHERE id = ?1
        "})?;
        update((survivor.to_string(), twin.to_string()))
    }

    fn remap_plan_dependents(connection: &Connection, survivor: &str, twin: &str) -> Result<()> {
        let mut move_nodes = connection.exec_bound::<(String, String)>(indoc! {"
            INSERT OR IGNORE INTO plan_nodes (plan_id, node, completed_at)
            SELECT ?1, node, completed_at FROM plan_nodes WHERE plan_id = ?2
        "})?;
        move_nodes((survivor.to_string(), twin.to_string()))?;

        let mut move_evidence = connection.exec_bound::<(String, String)>(indoc! {"
            INSERT OR IGNORE INTO evidence (plan_id, node, artifact_sha, gate_exit_code,
                                           report_path, falsifying_condition,
                                           negative_control, updated_at)
            SELECT ?1, node, artifact_sha, gate_exit_code, report_path,
                   falsifying_condition, negative_control, updated_at
            FROM evidence WHERE plan_id = ?2
        "})?;
        move_evidence((survivor.to_string(), twin.to_string()))?;

        let mut move_outgoing = connection.exec_bound::<(String, String)>(indoc! {"
            INSERT OR IGNORE INTO edges (from_plan, to_plan, kind, order_rank)
            SELECT ?1, to_plan, kind, order_rank FROM edges WHERE from_plan = ?2
        "})?;
        move_outgoing((survivor.to_string(), twin.to_string()))?;

        let mut move_incoming = connection.exec_bound::<(String, String)>(indoc! {"
            INSERT OR IGNORE INTO edges (from_plan, to_plan, kind, order_rank)
            SELECT from_plan, ?1, kind, order_rank FROM edges WHERE to_plan = ?2
        "})?;
        move_incoming((survivor.to_string(), twin.to_string()))?;

        connection.exec_bound::<String>("DELETE FROM plan_nodes WHERE plan_id = ?1")?(
            twin.to_string(),
        )?;
        connection.exec_bound::<String>("DELETE FROM evidence WHERE plan_id = ?1")?(
            twin.to_string(),
        )?;
        connection
            .exec_bound::<String>("DELETE FROM edges WHERE from_plan = ?1 OR to_plan = ?1")?(
            twin.to_string(),
        )?;
        Ok(())
    }

    /// Drop edge endpoints that name no plan, after giving a prose-truncated id
    /// one chance to resolve to its leading plan name.
    fn clean_dangling_edges(connection: &Connection) -> Result<()> {
        let mut id_select = connection.select::<String>("SELECT id FROM plans")?;
        let plan_ids: HashSet<String> = id_select()?.into_iter().collect();

        let mut edge_select = connection.select::<(String, String, String, Option<i64>)>(
            "SELECT from_plan, to_plan, kind, order_rank FROM edges",
        )?;
        let resolved = edge_select()?
            .into_iter()
            .filter_map(|(from_plan, to_plan, kind, order_rank)| {
                let from_plan = Self::resolve_edge_endpoint(&from_plan, &plan_ids)?;
                let to_plan = Self::resolve_edge_endpoint(&to_plan, &plan_ids)?;
                (from_plan != to_plan).then_some((from_plan, to_plan, kind, order_rank))
            })
            .collect::<Vec<_>>();

        let mut delete = connection.exec("DELETE FROM edges")?;
        delete()?;
        let mut insert =
            connection.exec_bound::<(String, String, String, Option<i64>)>(indoc! {"
            INSERT OR IGNORE INTO edges (from_plan, to_plan, kind, order_rank)
            VALUES (?1, ?2, ?3, ?4)
        "})?;
        for edge in resolved {
            insert(edge)?;
        }
        Ok(())
    }

    fn resolve_edge_endpoint(raw: &str, plan_ids: &HashSet<String>) -> Option<String> {
        let without_prose = raw.split(" (").next().unwrap_or(raw).trim();
        let canonical = normalize_plan_id(without_prose);
        plan_ids.contains(&canonical).then_some(canonical)
    }

    // ---- read API (matches Phase 0's query shapes) ----

    pub fn fleet_plans(&self) -> Result<Vec<FleetPlanRow>> {
        let mut select = self.connection.select_bound::<(), (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            u64,
        )>(indoc! {"
            SELECT id, name, repo, current_node, active_node, holder,
                   heartbeat, blocked_reason, spent_tokens
            FROM plans
            ORDER BY name
        "})?;
        let rows = select(())?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    id,
                    name,
                    repo,
                    current_node,
                    active_node,
                    holder,
                    heartbeat,
                    blocked_reason,
                    spent_tokens,
                )| FleetPlanRow {
                    id,
                    name,
                    repo,
                    current_node,
                    active_node,
                    holder,
                    heartbeat,
                    blocked_reason,
                    spent_tokens,
                },
            )
            .collect())
    }

    /// The fleet view's row for a single plan, or `None` when absent — the
    /// plan view's selection seam (`fleet_plans` returns every plan; the plan
    /// view selects one and reads its nodes + evidence).
    pub fn plan(&self, plan_id: &str) -> Result<Option<FleetPlanRow>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self.connection.select_bound::<String, (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            u64,
        )>(indoc! {"
            SELECT id, name, repo, current_node, active_node, holder,
                   heartbeat, blocked_reason, spent_tokens
            FROM plans WHERE id = ?1
        "})?;
        let rows = select(plan_id)?;
        Ok(rows.into_iter().next().map(
            |(
                id,
                name,
                repo,
                current_node,
                active_node,
                holder,
                heartbeat,
                blocked_reason,
                spent_tokens,
            )| FleetPlanRow {
                id,
                name,
                repo,
                current_node,
                active_node,
                holder,
                heartbeat,
                blocked_reason,
                spent_tokens,
            },
        ))
    }

    pub fn done_nodes(&self, plan_id: &str) -> Result<Vec<String>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self.connection.select_bound::<String, String>(indoc! {"
                SELECT node FROM plan_nodes WHERE plan_id = ?1 ORDER BY rowid
            "})?;
        select(plan_id)
    }

    /// Every done node in traversal order, with the real timestamp and failure
    /// flag `progress.json` records (not the store's save time or the
    /// `gate_exit_code` proxy), plus the per-attempt rows and `cost` that
    /// `done[]` carries. The attempts are joined in from the `attempts` table by
    /// node, preserving each node's recorded `ordinal` order.
    pub fn done_entries(&self, plan_id: &str) -> Result<Vec<DoneNode>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, (String, Option<String>, String, bool, Option<String>)>(
                indoc! {"
            SELECT node, artifact, completed_at, failed, cost_json
            FROM plan_nodes WHERE plan_id = ?1 ORDER BY rowid
        "},
            )?;
        let rows = select(plan_id.to_string())?;
        let mut attempts_by_node: BTreeMap<String, Vec<AttemptRow>> = BTreeMap::new();
        for attempt in self.attempts(&plan_id)? {
            attempts_by_node
                .entry(attempt.node.clone())
                .or_default()
                .push(attempt);
        }
        let mut done = Vec::with_capacity(rows.len());
        for (node, artifact, at, failed, cost_json) in rows {
            let attempts = attempts_by_node.remove(&node).unwrap_or_default();
            let cost = parse_cost(cost_json.as_deref())?;
            done.push(DoneNode {
                node,
                artifact,
                at,
                failed,
                attempts,
                cost,
            });
        }
        Ok(done)
    }

    /// The derived ready-set `plan_flow::derive_next` computes, in order.
    pub fn next_nodes(&self, plan_id: &str) -> Result<Vec<NodeCursor>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self.connection.select_bound::<String, String>(indoc! {"
            SELECT node FROM next_nodes WHERE plan_id = ?1 ORDER BY ordinal
        "})?;
        let rows = select(plan_id)?;
        Ok(rows.into_iter().map(|value| NodeCursor { value }).collect())
    }

    /// Every attempt at every node, in traversal order, with its failure
    /// record, cost, and the burn warnings recorded on that attempt.
    pub fn attempts(&self, plan_id: &str) -> Result<Vec<AttemptRow>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self.connection.select_bound::<String, (
            String,
            i64,
            String,
            Option<String>,
            bool,
            Option<String>,
            Option<String>,
            Option<String>,
        )>(indoc! {"
            SELECT node, ordinal, at, artifact, failed,
                   failure_json, cost_json, warnings_json
            FROM attempts WHERE plan_id = ?1 ORDER BY rowid
        "})?;
        let rows = select(plan_id.to_string())?;
        let mut attempts = Vec::with_capacity(rows.len());
        for (node, ordinal, at, artifact, failed, failure_json, cost_json, warnings_json) in rows {
            let failure = parse_failure(failure_json.as_deref())?;
            let cost = parse_cost(cost_json.as_deref())?;
            let warnings = parse_attempt_warnings(warnings_json.as_deref())?;
            attempts.push(AttemptRow {
                plan_id: plan_id.to_string(),
                node,
                ordinal,
                at,
                artifact,
                failed,
                failure,
                cost,
                warnings,
            });
        }
        Ok(attempts)
    }

    pub fn back_edges(&self, plan_id: &str) -> Result<Vec<BackEdgeRow>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, (String, String, String)>(indoc! {"
            SELECT from_node, to_node, traversed_at FROM back_edges
            WHERE plan_id = ?1 ORDER BY ordinal
        "})?;
        let rows = select(plan_id)?;
        Ok(rows
            .into_iter()
            .map(|(from, to, at)| BackEdgeRow { from, to, at })
            .collect())
    }

    pub fn warnings(&self, plan_id: &str) -> Result<Vec<BurnWarning>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, (String, String, String, bool, String)>(indoc! {"
            SELECT kind, node, at, provisional, detail FROM warnings
            WHERE plan_id = ?1 ORDER BY ordinal
        "})?;
        let rows = select(plan_id)?;
        Ok(rows
            .into_iter()
            .map(|(kind, node, at, provisional, detail)| BurnWarning {
                kind,
                node,
                at,
                provisional,
                detail,
            })
            .collect())
    }

    pub fn authorized(&self, plan_id: &str) -> Result<Option<AuthorizedGate>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, (String, String, String)>(indoc! {"
            SELECT node, artifact, at FROM authorized WHERE plan_id = ?1
        "})?;
        let rows = select(plan_id)?;
        Ok(rows
            .into_iter()
            .next()
            .map(|(node, artifact, at)| AuthorizedGate { node, artifact, at }))
    }

    /// The full `blocker` object (not just its reason text) and the stated
    /// budget, read from the widened `plans` row. `None` when the plan has no
    /// blocker, no budget, or does not exist.
    pub fn blocker(&self, plan_id: &str) -> Result<Option<BlockerRow>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, (Option<String>, Option<String>)>(indoc! {"
            SELECT blocked_reason, blocker_json FROM plans WHERE id = ?1
        "})?;
        let rows = select(plan_id)?;
        let Some((blocked_reason, blocker_json)) = rows.into_iter().next() else {
            return Ok(None);
        };
        let Some(blocker_json) = blocker_json else {
            return Ok(None);
        };
        let reason = blocked_reason.unwrap_or_default();
        parse_blocker(&blocker_json, reason).map(Some)
    }

    pub fn budget(&self, plan_id: &str) -> Result<Option<CostBudget>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, Option<String>>(indoc! {"
            SELECT budget_json FROM plans WHERE id = ?1
        "})?;
        let rows = select(plan_id)?;
        let Some(budget_json) = rows.into_iter().next().flatten() else {
            return Ok(None);
        };
        parse_budget(&budget_json).map(Some)
    }

    pub fn scope(&self, plan_id: &str) -> Result<Option<String>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, Option<String>>(indoc! {"
                SELECT scope FROM plans WHERE id = ?1
            "})?;
        let rows = select(plan_id)?;
        Ok(rows.into_iter().next().flatten())
    }

    pub fn active_started_at(&self, plan_id: &str) -> Result<Option<String>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, Option<String>>(indoc! {"
                SELECT active_started_at FROM plans WHERE id = ?1
            "})?;
        let rows = select(plan_id)?;
        Ok(rows.into_iter().next().flatten())
    }

    /// The whole `progress.json`-shaped state the snapshot stores, rebuilt from
    /// the relational rows — the read-back path the Phase 1 round-trip test
    /// asserts against. `None` when the plan is not in the store.
    pub fn progress_state(&self, plan_id: &str) -> Result<Option<TraversalState>> {
        let plan_id = normalize_plan_id(plan_id);
        let Some(plan) = self.plan(&plan_id)? else {
            return Ok(None);
        };
        // The graph tool's `progress.json` carried the raw `state.plan` value
        // (e.g. the plan filename); `name` is the roadmap-owned identity column,
        // so the read-back echoes whatever the metadata writer last stored.
        Ok(Some(TraversalState {
            plan: plan.name,
            repo: plan.repo,
            scope: self.scope(&plan_id)?,
            current: plan.current_node,
            done: self.done_entries(&plan_id)?,
            next: self.next_nodes(&plan_id)?,
            blocker: self.blocker(&plan_id)?,
            budget: self.budget(&plan_id)?,
            active_node: plan.active_node,
            holder: plan.holder,
            heartbeat: plan.heartbeat,
            started_at: self.active_started_at(&plan_id)?,
            back_edges: self.back_edges(&plan_id)?,
            warnings: self.warnings(&plan_id)?,
            authorized: self.authorized(&plan_id)?,
            attempts: self.attempts(&plan_id)?,
            path: self.plan_path(&plan_id)?,
        }))
    }

    pub fn claims(&self) -> Result<Vec<ClaimRow>> {
        let mut select = self.connection.select_bound::<(), (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        )>(indoc! {"
            SELECT id, holder, repo, branch, heartbeat, note FROM claims ORDER BY holder
        "})?;
        let rows = select(())?;
        Ok(rows
            .into_iter()
            .map(|(id, holder, repo, branch, heartbeat, note)| ClaimRow {
                id,
                holder,
                repo,
                branch,
                heartbeat,
                note,
            })
            .collect())
    }

    pub fn edges(&self) -> Result<Vec<EdgeRow>> {
        let mut select = self
            .connection
            .select_bound::<(), (String, String, String, Option<i64>)>(indoc! {"
            SELECT from_plan, to_plan, kind, order_rank FROM edges
        "})?;
        let rows = select(())?;
        Ok(rows
            .into_iter()
            .map(|(from_plan, to_plan, kind, order_rank)| EdgeRow {
                from_plan,
                to_plan,
                kind,
                order_rank,
            })
            .collect())
    }

    pub fn roadmap_plans(&self) -> Result<Vec<RoadmapPlanRow>> {
        let mut select = self.connection.select_bound::<(), (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
        )>(indoc! {"
            SELECT id, name, repo, stage, status, order_rank FROM plans
            ORDER BY order_rank, name
        "})?;
        let rows = select(())?;
        Ok(rows
            .into_iter()
            .map(
                |(id, name, repo, stage, status, order_rank)| RoadmapPlanRow {
                    id,
                    name,
                    repo,
                    stage,
                    status,
                    order_rank,
                },
            )
            .collect())
    }

    pub fn evidence_for(&self, plan_id: &str) -> Result<Vec<EvidenceRow>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self.connection.select_bound::<String, (
            String,
            String,
            Option<String>,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<i64>,
        )>(indoc! {"
            SELECT plan_id, node, artifact_sha, gate_exit_code, report_path,
                   falsifying_condition, negative_control
            FROM evidence WHERE plan_id = ?1 ORDER BY node
        "})?;
        let rows = select(plan_id)?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    plan_id,
                    node,
                    artifact_sha,
                    gate_exit_code,
                    report_path,
                    falsifying_condition,
                    negative_control,
                )| EvidenceRow {
                    plan_id,
                    node,
                    artifact_sha,
                    gate_exit_code,
                    report_path,
                    falsifying_condition,
                    negative_control,
                },
            )
            .collect())
    }

    pub fn categories(&self) -> Result<Vec<CategoryRow>> {
        let mut select = self
            .connection
            .select_bound::<(), (String, Option<String>, String, i64)>(indoc! {"
                SELECT id, parent_id, name, rank FROM categories ORDER BY rank, name
            "})?;
        let rows = select(())?;
        Ok(rows
            .into_iter()
            .map(|(id, parent_id, name, rank)| CategoryRow {
                id,
                parent_id,
                name,
                rank,
            })
            .collect())
    }

    pub fn plan_categories(&self) -> Result<Vec<PlanCategoryRow>> {
        let mut select = self
            .connection
            .select_bound::<(), (String, String, String, String)>(indoc! {"
            SELECT plan_id, category_id, source, input_hash
            FROM plan_categories ORDER BY plan_id
        "})?;
        let rows = select(())?;
        Ok(rows
            .into_iter()
            .map(
                |(plan_id, category_id, source, input_hash)| PlanCategoryRow {
                    plan_id,
                    category_id,
                    source,
                    input_hash,
                },
            )
            .collect())
    }

    pub fn plan_category(&self, plan_id: &str) -> Result<Option<PlanCategoryRow>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, (String, String, String, String)>(indoc! {"
            SELECT plan_id, category_id, source, input_hash
            FROM plan_categories WHERE plan_id = ?1
        "})?;
        let rows = select(plan_id)?;
        Ok(rows
            .into_iter()
            .next()
            .map(
                |(plan_id, category_id, source, input_hash)| PlanCategoryRow {
                    plan_id,
                    category_id,
                    source,
                    input_hash,
                },
            ))
    }

    pub fn plan_parents(&self) -> Result<Vec<PlanParentRow>> {
        let mut select = self
            .connection
            .select_bound::<(), (String, String)>(indoc! {"
                SELECT plan_id, parent_id FROM plan_parents ORDER BY plan_id
            "})?;
        let rows = select(())?;
        Ok(rows
            .into_iter()
            .map(|(plan_id, parent_id)| PlanParentRow { plan_id, parent_id })
            .collect())
    }

    /// Every plan with its category assignment joined in — the wheel's single
    /// read. `category_*` are `None` for a slice (attached to a parent instead)
    /// or a plan the categorizer has not seen yet.
    pub fn categorized_plans(&self) -> Result<Vec<CategorizedPlanRow>> {
        let mut select = self.connection.select_bound::<(), (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        )>(indoc! {"
            SELECT p.id, p.name, p.repo, p.stage, p.status, p.current_node,
                   c.category_id, c.source, p.summary, p.detail
            FROM plans p
            LEFT JOIN plan_categories c ON c.plan_id = p.id
            ORDER BY p.name
        "})?;
        let rows = select(())?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    id,
                    name,
                    repo,
                    stage,
                    status,
                    current_node,
                    category_id,
                    category_source,
                    summary,
                    detail,
                )| CategorizedPlanRow {
                    id,
                    name,
                    repo,
                    stage,
                    status,
                    current_node,
                    category_id,
                    category_source,
                    summary,
                    detail,
                },
            )
            .collect())
    }

    /// Whether the plan is debugger-scoped — the marker the graph tool co-writes
    /// (1.29 D8) so the plan graph renders the conditional `stage→…→fix`
    /// sub-graph. `false` for an unknown plan id.
    pub fn debugger_scoped(&self, plan_id: &str) -> Result<bool> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self.connection.select_bound::<String, bool>(indoc! {"
                SELECT debugger_scoped FROM plans WHERE id = ?1
            "})?;
        let rows = select(plan_id)?;
        Ok(rows.into_iter().next().unwrap_or(false))
    }

    /// The filesystem path to the plan's `progress.json` (the graph tool's
    /// `plan_path`). `None` for a plan the graph tool has not yet driven.
    pub fn plan_path(&self, plan_id: &str) -> Result<Option<String>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, Option<String>>(indoc! {"
                SELECT path FROM plans WHERE id = ?1
            "})?;
        let rows = select(plan_id)?;
        Ok(rows.into_iter().next().flatten())
    }

    /// Pending/accepted/rejected amendments for a plan (Phase J / D17), oldest
    /// first so the operator reviews them in the order the driver proposed them.
    pub fn amendments(&self, plan_id: &str) -> Result<Vec<AmendmentRow>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, (String, String, String, String, String, String)>(indoc! {"
            SELECT id, plan_id, reason, old_text, new_text, status
            FROM amendments WHERE plan_id = ?1 ORDER BY rowid
        "})?;
        let rows = select(plan_id)?;
        Ok(rows
            .into_iter()
            .map(
                |(id, plan_id, reason, old_text, new_text, status)| AmendmentRow {
                    id,
                    plan_id,
                    reason,
                    old_text,
                    new_text,
                    status,
                },
            )
            .collect())
    }

    pub fn upsert_amendment(&self, amendment: &AmendmentRow) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut upsert = self
            .connection
            .exec_bound::<(String, String, String, String, String, String, String)>(indoc! {"
            INSERT INTO amendments (id, plan_id, reason, old_text, new_text, status, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(id) DO UPDATE SET
                reason = excluded.reason,
                old_text = excluded.old_text,
                new_text = excluded.new_text,
                status = excluded.status,
                created_at = excluded.created_at
        "})?;
        upsert((
            amendment.id.clone(),
            normalize_plan_id(&amendment.plan_id),
            amendment.reason.clone(),
            amendment.old_text.clone(),
            amendment.new_text.clone(),
            amendment.status.clone(),
            now,
        ))
    }

    pub fn set_amendment_status(&self, id: &str, status: &str) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut update = self
            .connection
            .exec_bound::<(String, String, String)>(indoc! {"
            UPDATE amendments SET status = ?1, created_at = ?2 WHERE id = ?3
        "})?;
        update((status.to_string(), now, id.to_string()))
    }

    // ---- write API (the state-of-record) ----

    /// Apply the graph tool's state at save time: the plan row (scope, cursor,
    /// active window, blocker, budget, spend), the done nodes, the derived
    /// `next` cursors, the per-attempt history, the back-edges, the warnings,
    /// the pending gate authorization, and the evidence, in one go.
    ///
    /// This owns **traversal columns only**. The front-matter metadata
    /// (`name`/`repo`/`stage`/`status`/`summary`/`detail`/`order_rank`) belongs
    /// to `roadmap.write_plan`: a plan row first created by this method gets
    /// the normalized plan name seeded on `INSERT`, but `ON CONFLICT` never
    /// updates `name`/`repo` — so a roadmap write is never clobbered by the
    /// next graph save.
    pub fn apply_graph_snapshot(&self, snapshot: &GraphSnapshot) -> Result<()> {
        let plan_id = normalize_plan_id(&snapshot.plan_id);
        self.upsert_plan(&plan_id, snapshot)?;
        self.set_plan_path(&plan_id, snapshot.path.as_deref())?;
        self.replace_plan_nodes(&plan_id, snapshot)?;
        self.replace_next_nodes(&plan_id, &snapshot.next)?;
        let attempts = flatten_attempts(snapshot);
        self.replace_attempts(&plan_id, &attempts)?;
        self.replace_back_edges(&plan_id, &snapshot.back_edges)?;
        self.replace_warnings(&plan_id, &snapshot.warnings)?;
        self.replace_authorized(&plan_id, snapshot.authorized.as_ref())?;
        for evidence in &snapshot.evidence {
            self.upsert_evidence(&plan_id, evidence)?;
        }
        Ok(())
    }

    /// Set the plan's debugger-scope marker. The graph tool calls this after
    /// `apply_graph_snapshot` (which creates the plan row), so the marker rides
    /// the same state-of-record write as the rest of the graph state;
    /// `apply_graph_snapshot` deliberately leaves this column untouched so this
    /// is its sole writer.
    pub fn set_debugger_scoped(&self, plan_id: &str, scoped: bool) -> Result<()> {
        let plan_id = normalize_plan_id(plan_id);
        let now = chrono::Utc::now().to_rfc3339();
        let mut update = self
            .connection
            .exec_bound::<(bool, String, String)>(indoc! {"
            UPDATE plans SET debugger_scoped = ?1, updated_at = ?2 WHERE id = ?3
        "})?;
        update((scoped, now, plan_id))
    }

    /// Set the plan's `progress.json` path. The graph tool calls this as part of
    /// `apply_graph_snapshot`, so the path rides the same state-of-record write.
    pub fn set_plan_path(&self, plan_id: &str, path: Option<&str>) -> Result<()> {
        let plan_id = normalize_plan_id(plan_id);
        let now = chrono::Utc::now().to_rfc3339();
        let mut update = self
            .connection
            .exec_bound::<(Option<String>, String, String)>(indoc! {"
            UPDATE plans SET path = ?1, updated_at = ?2 WHERE id = ?3
        "})?;
        update((path.map(|value| value.to_string()), now, plan_id))
    }

    // ---- composer queue (single writer for the `queue_*` columns) ----
    //
    // `enqueue_plan`/`dequeue_plan`/`set_queue_order`/`set_queue_budget` are the
    // only writers of `queue_state`/`queue_rank`/`queue_budget`/`queue_holder`/
    // `queue_updated_at`: `apply_graph_snapshot` and `upsert_plan_metadata`
    // never touch them, preserving the one-writer column contract.

    /// Queue a plan for the composer: set it to `queued` at `rank` with a
    /// concurrency `budget` and record the driver thread that owns it. Creates
    /// the `plans` row (seeding only the `NOT NULL` identity columns) when the
    /// plan has not been seen yet, and never updates another writer's columns.
    pub fn enqueue_plan(
        &self,
        plan_id: &str,
        rank: i64,
        budget: i64,
        holder: Option<&str>,
    ) -> Result<()> {
        let plan_id = normalize_plan_id(plan_id);
        let now = chrono::Utc::now().to_rfc3339();
        let mut upsert = self
            .connection
            .exec_bound::<(String, i64, i64, Option<String>, String)>(indoc! {"
            INSERT INTO plans (id, name, queue_state, queue_rank, queue_budget,
                               queue_holder, queue_updated_at, updated_at)
            VALUES (?1, ?1, 'queued', ?2, ?3, ?4, ?5, ?5)
            ON CONFLICT(id) DO UPDATE SET
                queue_state = 'queued',
                queue_rank = excluded.queue_rank,
                queue_budget = excluded.queue_budget,
                queue_holder = excluded.queue_holder,
                queue_updated_at = excluded.queue_updated_at
        "})?;
        upsert((plan_id, rank, budget, holder.map(str::to_string), now))
    }

    /// Remove a plan from the composer queue: its queue state returns to
    /// `none`, the rank, budget and holder are cleared, and the updated stamp is
    /// refreshed. Only the queue columns are written.
    pub fn dequeue_plan(&self, plan_id: &str) -> Result<()> {
        let plan_id = normalize_plan_id(plan_id);
        let now = chrono::Utc::now().to_rfc3339();
        let mut update = self.connection.exec_bound::<(String, String)>(indoc! {"
            UPDATE plans SET
                queue_state = 'none',
                queue_rank = NULL,
                queue_budget = NULL,
                queue_holder = NULL,
                queue_updated_at = ?1
            WHERE id = ?2
        "})?;
        update((now, plan_id))
    }

    /// Reorder a queued plan. Only the queue columns are written, and a plan
    /// that is not currently queued is refused rather than silently updated.
    pub fn set_queue_order(&self, plan_id: &str, rank: i64) -> Result<()> {
        let plan_id = normalize_plan_id(plan_id);
        self.require_queued(&plan_id, "set_queue_order")?;
        let now = chrono::Utc::now().to_rfc3339();
        let mut update = self
            .connection
            .exec_bound::<(i64, String, String)>(indoc! {"
            UPDATE plans SET queue_rank = ?1, queue_updated_at = ?2 WHERE id = ?3
        "})?;
        update((rank, now, plan_id))
    }

    /// Set a queued plan's concurrency budget. Only the queue columns are
    /// written, and a plan that is not currently queued is refused.
    pub fn set_queue_budget(&self, plan_id: &str, budget: i64) -> Result<()> {
        let plan_id = normalize_plan_id(plan_id);
        self.require_queued(&plan_id, "set_queue_budget")?;
        let now = chrono::Utc::now().to_rfc3339();
        let mut update = self
            .connection
            .exec_bound::<(i64, String, String)>(indoc! {"
            UPDATE plans SET queue_budget = ?1, queue_updated_at = ?2 WHERE id = ?3
        "})?;
        update((budget, now, plan_id))
    }

    /// Mark a running plan as paused on behalf of its driver. A break predicate
    /// firing (or the operator stopping that plan) must pause only *that* plan:
    /// `select_queued_for_fanout` already skips non-`queued` rows, so pausing
    /// one plan leaves the rest of the queue free to fan out. A plan that is
    /// not currently running is refused rather than silently re-stated.
    pub fn mark_queue_paused(&self, plan_id: &str, holder: &str) -> Result<QueueEntry> {
        let plan_id = normalize_plan_id(plan_id);
        if self.queue_state(&plan_id)? != QUEUE_STATE_RUNNING {
            anyhow::bail!("mark_queue_paused: `{plan_id}` is not running");
        }
        let now = chrono::Utc::now().to_rfc3339();
        let mut update = self
            .connection
            .exec_bound::<(String, String, String, String)>(indoc! {"
            UPDATE plans SET queue_state = ?1, queue_holder = ?2, queue_updated_at = ?3
            WHERE id = ?4
        "})?;
        update((
            QUEUE_STATE_PAUSED.to_string(),
            holder.to_string(),
            now,
            plan_id.clone(),
        ))?;
        self.queue_entry(&plan_id)?
            .ok_or_else(|| anyhow::anyhow!("mark_queue_paused: `{plan_id}` vanished after update"))
    }

    /// Global stop: mark every running or queued plan as paused and set the
    /// queue's `halted` flag so a subsequent `fan_out` selects nothing. The
    /// caller must also cancel the running orchestrator sub-agents — this
    /// method owns only the persisted state.
    pub fn halt_queue(&self) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut pause = self.connection.exec_bound::<(String, String)>(indoc! {"
            UPDATE plans SET queue_state = ?1, queue_updated_at = ?2
            WHERE queue_state IN ('running', 'queued')
        "})?;
        pause((QUEUE_STATE_PAUSED.to_string(), now.clone()))?;
        let mut halt = self.connection.exec_bound::<(bool, String)>(indoc! {"
            UPDATE composer_state SET halted = ?1, updated_at = ?2 WHERE id = 1
        "})?;
        halt((true, now))
    }

    /// Whether the global queue switch is halted. While halted, `fan_out`
    /// selects nothing and driver dispatch is refused.
    pub fn queue_halted(&self) -> Result<bool> {
        let mut select = self
            .connection
            .select::<bool>("SELECT halted FROM composer_state WHERE id = 1")?;
        Ok(select()?.into_iter().next().unwrap_or(false))
    }

    /// Clear the global halt so the next `fan_out` may resume selecting queued
    /// plans. Plans paused by `halt_queue` stay `paused` — the operator resumes
    /// each explicitly, so a global stop never silently restarts a driver.
    pub fn resume_queue(&self) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut resume = self.connection.exec_bound::<(bool, String)>(indoc! {"
            UPDATE composer_state SET halted = ?1, updated_at = ?2 WHERE id = 1
        "})?;
        resume((false, now))
    }

    /// Mark a queued plan as running and record the driver thread that owns it.
    /// Only the queue columns are written, and a plan that is not currently
    /// queued is refused so the fan-out cannot re-own a plan another driver
    /// already claimed. Returns the updated queue entry.
    pub fn mark_queue_running(&self, plan_id: &str, holder: &str) -> Result<QueueEntry> {
        let plan_id = normalize_plan_id(plan_id);
        if self.queue_state(&plan_id)? != QUEUE_STATE_QUEUED {
            anyhow::bail!("mark_queue_running: `{plan_id}` is not queued");
        }
        let now = chrono::Utc::now().to_rfc3339();
        let mut update = self
            .connection
            .exec_bound::<(String, String, String, String)>(indoc! {"
            UPDATE plans SET queue_state = ?1, queue_holder = ?2, queue_updated_at = ?3
            WHERE id = ?4
        "})?;
        update((
            QUEUE_STATE_RUNNING.to_string(),
            holder.to_string(),
            now,
            plan_id.clone(),
        ))?;
        self.queue_entry(&plan_id)?
            .ok_or_else(|| anyhow::anyhow!("mark_queue_running: `{plan_id}` vanished after update"))
    }

    /// Record a background scheduler tick: persist the tick's `now` as
    /// `last_wake` and its completion stamp as `last_tick_at`. The schedule is
    /// the wall-clock interval between `last_wake` and the next due time, so a
    /// restarted scheduler re-derives an overdue fire from the store rather
    /// than from an in-memory timer it lost.
    pub fn record_scheduler_tick(
        &self,
        last_wake: chrono::DateTime<chrono::Utc>,
        last_tick_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        let mut update = self.connection.exec_bound::<(String, String)>(indoc! {"
            UPDATE scheduler_state SET last_wake = ?1, last_tick_at = ?2 WHERE id = 1
        "})?;
        update((last_wake.to_rfc3339(), last_tick_at.to_rfc3339()))
    }

    /// Read the scheduler's persisted wake stamps. Both are `None` until the
    /// scheduler's first tick.
    pub fn scheduler_state(&self) -> Result<SchedulerState> {
        let mut select = self
            .connection
            .select::<(Option<String>, Option<String>)>(indoc! {"
            SELECT last_wake, last_tick_at FROM scheduler_state WHERE id = 1
        "})?;
        let Some((last_wake, last_tick_at)) = select()?.into_iter().next() else {
            return Ok(SchedulerState::default());
        };
        Ok(SchedulerState {
            last_wake,
            last_tick_at,
        })
    }

    /// Refuse a queue mutation that names a plan the queue does not hold.
    fn require_queued(&self, plan_id: &str, role: &str) -> Result<()> {
        if self.queue_state(plan_id)? == "none" {
            anyhow::bail!("{role}: `{plan_id}` is not queued");
        }
        Ok(())
    }

    /// Read the composer queue: queued/running/paused plans in `queue_rank`
    /// order (unranked rows last), so a restart re-derives the selection from
    /// the store rather than an in-memory map.
    pub fn queue_entries(&self) -> Result<Vec<QueueEntry>> {
        let mut select = self.connection.select::<(
            String,
            String,
            Option<i64>,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        )>(indoc! {"
            SELECT id, queue_state, queue_rank, queue_budget, queue_holder,
                   queue_updated_at, current_node, active_node, heartbeat,
                   blocked_reason, blocker_json
            FROM plans
            WHERE queue_state != 'none'
            ORDER BY queue_rank IS NULL, queue_rank, id
        "})?;
        let waiting_on = blocked_by_edges(&self.edges()?);
        let mut entries = Vec::new();
        for (
            plan_id,
            state,
            rank,
            budget,
            holder,
            updated_at,
            node,
            active_node,
            heartbeat,
            blocked_reason,
            blocker_json,
        ) in select()?
        {
            let waiting_on = waiting_on.get(&plan_id).cloned().unwrap_or_default();
            entries.push(QueueEntry {
                plan_id,
                state,
                rank,
                budget,
                holder,
                updated_at,
                node,
                active_node,
                heartbeat,
                blocker: blocker_from_columns(blocked_reason, blocker_json)?,
                waiting_on,
            });
        }
        Ok(entries)
    }

    /// Read one plan's queue entry, or `None` when the plan is absent or not
    /// queued (`queue_state == 'none'`).
    pub fn queue_entry(&self, plan_id: &str) -> Result<Option<QueueEntry>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self.connection.select_bound::<String, (
            String,
            String,
            Option<i64>,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        )>(indoc! {"
            SELECT id, queue_state, queue_rank, queue_budget, queue_holder,
                   queue_updated_at, current_node, active_node, heartbeat,
                   blocked_reason, blocker_json
            FROM plans WHERE id = ?1
        "})?;
        let Some((
            id,
            state,
            rank,
            budget,
            holder,
            updated_at,
            node,
            active_node,
            heartbeat,
            blocked_reason,
            blocker_json,
        )) = select(plan_id)?.into_iter().next()
        else {
            return Ok(None);
        };
        if state == "none" {
            return Ok(None);
        }
        let waiting_on = blocked_by_edges(&self.edges()?)
            .remove(&id)
            .unwrap_or_default();
        Ok(Some(QueueEntry {
            plan_id: id,
            state,
            rank,
            budget,
            holder,
            updated_at,
            node,
            active_node,
            heartbeat,
            blocker: blocker_from_columns(blocked_reason, blocker_json)?,
            waiting_on,
        }))
    }

    /// Read one plan's queue state (`none` when it is not queued or the row does
    /// not exist yet).
    pub fn queue_state(&self, plan_id: &str) -> Result<String> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self.connection.select_bound::<String, String>(indoc! {"
            SELECT queue_state FROM plans WHERE id = ?1
        "})?;
        Ok(select(plan_id)?
            .into_iter()
            .next()
            .unwrap_or_else(|| "none".to_string()))
    }

    fn upsert_plan(&self, plan_id: &str, snapshot: &GraphSnapshot) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let blocker = snapshot.blocker.as_ref();
        let blocker_json = blocker.map(encode_blocker).transpose()?;
        let budget_json = snapshot.budget.as_ref().map(encode_budget).transpose()?;
        // The fleet view reads `blocked_reason`; a `GraphState`-shaped snapshot
        // only carries the reason inside the `blocker` object, so fall back to
        // that when the flat column was not set explicitly.
        let blocked_reason = snapshot
            .blocked_reason
            .clone()
            .or_else(|| blocker.map(|blocker| blocker.reason.clone()));
        // `name`/`repo` belong to `roadmap.write_plan`, so this writer never
        // updates them (`ON CONFLICT` omits both). `name` is `NOT NULL`, so a
        // row this method creates before the roadmap writer has seen it is
        // seeded with the normalized plan name (`normalize_plan_id(&snapshot.name)`,
        // falling back to the id when the snapshot carries no name) — the same
        // value the roadmap writer would derive from the plan file. `repo`
        // stays unseeded (roadmap owns it); `stage`/`status`/`summary`/
        // `detail`/`order_rank` are nullable and stay NULL until the roadmap
        // writer fills them.
        //
        // `sqlez` impls `Bind` for tuples up to 11 elements, so the plan
        // upsert is split in two: identity/traversal columns first, then the
        // blocker/budget/spend columns.
        let seeded_name = if snapshot.name.is_empty() {
            plan_id.to_string()
        } else {
            normalize_plan_id(&snapshot.name)
        };
        let mut upsert = self.connection.exec_bound::<(
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        )>(indoc! {"
            INSERT INTO plans (id, name, scope, current_node, active_node,
                               holder, heartbeat, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT(id) DO UPDATE SET
                scope = excluded.scope,
                current_node = excluded.current_node,
                active_node = excluded.active_node,
                holder = excluded.holder,
                heartbeat = excluded.heartbeat,
                updated_at = excluded.updated_at
        "})?;
        upsert((
            plan_id.to_string(),
            seeded_name,
            snapshot.scope.clone(),
            snapshot.current_node.clone(),
            snapshot.active_node.clone(),
            snapshot.holder.clone(),
            snapshot.heartbeat.clone(),
            now,
        ))?;
        let mut upsert_status = self.connection.exec_bound::<(
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            u64,
            String,
        )>(indoc! {"
            UPDATE plans SET
                active_started_at = ?1,
                blocked_reason = ?2,
                blocker_json = ?3,
                budget_json = ?4,
                spent_tokens = ?5
            WHERE id = ?6
        "})?;
        upsert_status((
            snapshot.started_at.clone(),
            blocked_reason,
            blocker_json,
            budget_json,
            snapshot.spent_tokens,
            plan_id.to_string(),
        ))
    }

    fn replace_plan_nodes(&self, plan_id: &str, snapshot: &GraphSnapshot) -> Result<()> {
        let mut delete = self.connection.exec_bound::<String>(indoc! {"
                DELETE FROM plan_nodes WHERE plan_id = ?1
            "})?;
        delete(plan_id.to_string())?;

        // `done` carries the traversal's own timestamp and failure flag. When a
        // caller fills only `done_nodes` (the pre-Phase-1 shape), keep the
        // node list working by stamping the save time and a false flag.
        let now = chrono::Utc::now().to_rfc3339();
        let entries: Vec<DoneNode> = if snapshot.done.is_empty() {
            snapshot
                .done_nodes
                .iter()
                .map(|node| DoneNode {
                    node: node.clone(),
                    artifact: None,
                    at: now.clone(),
                    failed: false,
                    attempts: Vec::new(),
                    cost: None,
                })
                .collect()
        } else {
            snapshot.done.clone()
        };
        let mut insert =
            self.connection
                .exec_bound::<(String, String, String, Option<String>, bool, Option<String>)>(
                    indoc! {"
                INSERT INTO plan_nodes (plan_id, node, completed_at, artifact, failed, cost_json)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "},
                )?;
        for entry in entries {
            insert((
                plan_id.to_string(),
                entry.node,
                entry.at,
                entry.artifact,
                entry.failed,
                encode_cost(entry.cost.as_ref())?,
            ))?;
        }
        Ok(())
    }

    fn replace_next_nodes(&self, plan_id: &str, next: &[NodeCursor]) -> Result<()> {
        let mut delete = self.connection.exec_bound::<String>(indoc! {"
                DELETE FROM next_nodes WHERE plan_id = ?1
            "})?;
        delete(plan_id.to_string())?;

        let mut insert = self
            .connection
            .exec_bound::<(String, i64, String)>(indoc! {"
                INSERT INTO next_nodes (plan_id, ordinal, node)
                VALUES (?1, ?2, ?3)
            "})?;
        for (ordinal, cursor) in next.iter().enumerate() {
            insert((plan_id.to_string(), ordinal as i64, cursor.value.clone()))?;
        }
        Ok(())
    }

    fn replace_attempts(&self, plan_id: &str, attempts: &[AttemptRow]) -> Result<()> {
        let mut delete = self.connection.exec_bound::<String>(indoc! {"
                DELETE FROM attempts WHERE plan_id = ?1
            "})?;
        delete(plan_id.to_string())?;

        let mut insert = self.connection.exec_bound::<(
            String,
            String,
            i64,
            String,
            Option<String>,
            bool,
            Option<String>,
            Option<String>,
            Option<String>,
        )>(indoc! {"
            INSERT INTO attempts (plan_id, node, ordinal, at, artifact, failed,
                                  failure_json, cost_json, warnings_json)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
        "})?;
        for attempt in attempts {
            let failure_json = encode_failure(attempt.failure.as_ref())?;
            let cost_json = encode_cost(attempt.cost.as_ref())?;
            let warnings_json = encode_attempt_warnings(&attempt.warnings)?;
            insert((
                plan_id.to_string(),
                attempt.node.clone(),
                attempt.ordinal,
                attempt.at.clone(),
                attempt.artifact.clone(),
                attempt.failed,
                failure_json,
                cost_json,
                Some(warnings_json),
            ))?;
        }
        Ok(())
    }

    fn replace_back_edges(&self, plan_id: &str, back_edges: &[BackEdgeRow]) -> Result<()> {
        let mut delete = self.connection.exec_bound::<String>(indoc! {"
                DELETE FROM back_edges WHERE plan_id = ?1
            "})?;
        delete(plan_id.to_string())?;

        let mut insert = self
            .connection
            .exec_bound::<(String, i64, String, String, String)>(indoc! {"
                INSERT INTO back_edges (plan_id, ordinal, from_node, to_node, traversed_at)
                VALUES (?1, ?2, ?3, ?4, ?5)
            "})?;
        for (ordinal, edge) in back_edges.iter().enumerate() {
            insert((
                plan_id.to_string(),
                ordinal as i64,
                edge.from.clone(),
                edge.to.clone(),
                edge.at.clone(),
            ))?;
        }
        Ok(())
    }

    fn replace_warnings(&self, plan_id: &str, warnings: &[BurnWarning]) -> Result<()> {
        let mut delete = self.connection.exec_bound::<String>(indoc! {"
                DELETE FROM warnings WHERE plan_id = ?1
            "})?;
        delete(plan_id.to_string())?;

        let mut insert = self
            .connection
            .exec_bound::<(String, i64, String, String, String, bool, String)>(indoc! {"
            INSERT INTO warnings (plan_id, ordinal, kind, node, at, provisional, detail)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        "})?;
        for (ordinal, warning) in warnings.iter().enumerate() {
            insert((
                plan_id.to_string(),
                ordinal as i64,
                warning.kind.clone(),
                warning.node.clone(),
                warning.at.clone(),
                warning.provisional,
                warning.detail.clone(),
            ))?;
        }
        Ok(())
    }

    fn replace_authorized(&self, plan_id: &str, authorized: Option<&AuthorizedGate>) -> Result<()> {
        let mut delete = self.connection.exec_bound::<String>(indoc! {"
                DELETE FROM authorized WHERE plan_id = ?1
            "})?;
        delete(plan_id.to_string())?;

        let Some(authorized) = authorized else {
            return Ok(());
        };
        let mut insert = self
            .connection
            .exec_bound::<(String, String, String, String)>(indoc! {"
                INSERT INTO authorized (plan_id, node, artifact, at)
                VALUES (?1, ?2, ?3, ?4)
            "})?;
        insert((
            plan_id.to_string(),
            authorized.node.clone(),
            authorized.artifact.clone(),
            authorized.at.clone(),
        ))
    }

    fn upsert_evidence(&self, plan_id: &str, evidence: &EvidenceRow) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut upsert = self.connection.exec_bound::<(
            String,
            String,
            Option<String>,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<i64>,
            String,
        )>(indoc! {"
            INSERT INTO evidence (plan_id, node, artifact_sha, gate_exit_code,
                                  report_path, falsifying_condition, negative_control,
                                  updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT(plan_id, node) DO UPDATE SET
                artifact_sha = excluded.artifact_sha,
                gate_exit_code = excluded.gate_exit_code,
                report_path = excluded.report_path,
                falsifying_condition = excluded.falsifying_condition,
                negative_control = excluded.negative_control,
                updated_at = excluded.updated_at
        "})?;
        upsert((
            plan_id.to_string(),
            evidence.node.clone(),
            evidence.artifact_sha.clone(),
            evidence.gate_exit_code,
            evidence.report_path.clone(),
            evidence.falsifying_condition.clone(),
            evidence.negative_control,
            now,
        ))
    }

    pub fn upsert_claim(&self, claim: &ClaimRow) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut upsert = self.connection.exec_bound::<(
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        )>(indoc! {"
            INSERT INTO claims (id, holder, repo, branch, heartbeat, note, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(id) DO UPDATE SET
                holder = excluded.holder,
                repo = excluded.repo,
                branch = excluded.branch,
                heartbeat = excluded.heartbeat,
                note = excluded.note,
                updated_at = excluded.updated_at
        "})?;
        upsert((
            claim.id.clone(),
            claim.holder.clone(),
            claim.repo.clone(),
            claim.branch.clone(),
            claim.heartbeat.clone(),
            claim.note.clone(),
            now,
        ))
    }

    /// Write the roadmap metadata columns (`name`/`repo`/`stage`/`status`/
    /// `order_rank`). This is the fork-side contract for those columns and the
    /// one declared writer for them — the harness roadmap writer
    /// (`zed-tools/roadmap/roadmap.py` `write_plan`) writes the same columns
    /// through SQLite directly — and the test seam the roadmap panel's read
    /// path is exercised through. `apply_graph_snapshot` deliberately leaves
    /// these columns untouched so this metadata writer owns them.
    pub fn upsert_plan_metadata(&self, plan: &RoadmapPlanRow) -> Result<()> {
        let plan_id = normalize_plan_id(&plan.id);
        let now = chrono::Utc::now().to_rfc3339();
        let mut upsert = self.connection.exec_bound::<(
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
            String,
        )>(indoc! {"
            INSERT INTO plans (id, name, repo, stage, status, order_rank, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                repo = excluded.repo,
                stage = excluded.stage,
                status = excluded.status,
                order_rank = excluded.order_rank,
                updated_at = excluded.updated_at
        "})?;
        upsert((
            plan_id,
            plan.name.clone(),
            plan.repo.clone(),
            plan.stage.clone(),
            plan.status.clone(),
            plan.order_rank,
            now,
        ))
    }

    pub fn upsert_phase(&self, phase: &PhaseRow) -> Result<()> {
        let mut upsert =
            self.connection
                .exec_bound::<(String, i64, String, bool, Option<String>, Option<String>)>(
                    indoc! {"
            INSERT INTO phases (plan_id, idx, title, gated, acceptance, falsifying)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(plan_id, idx) DO UPDATE SET
                title = excluded.title,
                gated = excluded.gated,
                acceptance = excluded.acceptance,
                falsifying = excluded.falsifying
        "},
                )?;
        upsert((
            normalize_plan_id(&phase.plan_id),
            phase.idx,
            phase.title.clone(),
            phase.gated,
            phase.acceptance.clone(),
            phase.falsifying.clone(),
        ))
    }

    /// Write the researcher handoff columns (`thread`, `surfaces`) — primary
    /// writer is `ingest.write_store`; this is the fork-side seam and the
    /// handoff test path. `name` is the `NOT NULL` roadmap-owned identity
    /// column, so the insert derives it from the plan id when this method
    /// creates the row; `ON CONFLICT` never overwrites an existing name.
    pub fn upsert_handoff_metadata(
        &self,
        plan_id: &str,
        thread: Option<&str>,
        surfaces: &[String],
    ) -> Result<()> {
        let surfaces = surfaces.join("\n");
        let mut upsert = self
            .connection
            .exec_bound::<(String, Option<String>, String, String)>(indoc! {"
            INSERT INTO plans (id, name, thread, surfaces, updated_at)
            VALUES (?1, ?1, ?2, ?3, ?4)
            ON CONFLICT(id) DO UPDATE SET
                thread = excluded.thread,
                surfaces = excluded.surfaces,
                updated_at = excluded.updated_at
        "})?;
        upsert((
            normalize_plan_id(plan_id),
            thread.map(str::to_string),
            surfaces,
            chrono::Utc::now().to_rfc3339(),
        ))
    }

    pub fn phases_for(&self, plan_id: &str) -> Result<Vec<PhaseRow>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self.connection.select_bound::<String, (
            String,
            i64,
            String,
            bool,
            Option<String>,
            Option<String>,
        )>(indoc! {"
            SELECT plan_id, idx, title, gated, acceptance, falsifying
            FROM phases WHERE plan_id = ?1 ORDER BY idx
        "})?;
        let rows = select(plan_id)?;
        Ok(rows
            .into_iter()
            .map(
                |(plan_id, idx, title, gated, acceptance, falsifying)| PhaseRow {
                    plan_id,
                    idx,
                    title,
                    gated,
                    acceptance,
                    falsifying,
                },
            )
            .collect())
    }

    pub fn handoff(&self, plan_id: &str) -> Result<Option<PlanHandoff>> {
        let plan_id = normalize_plan_id(plan_id);
        let mut select = self
            .connection
            .select_bound::<String, (Option<String>, Option<String>)>(indoc! {"
            SELECT thread, surfaces FROM plans WHERE id = ?1
        "})?;
        let rows = select(plan_id.to_string())?;
        let Some((thread, surfaces)) = rows.into_iter().next() else {
            return Ok(None);
        };
        let surfaces = surfaces
            .map(|surfaces| {
                surfaces
                    .split('\n')
                    .filter(|line| !line.trim().is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Some(PlanHandoff {
            thread,
            surfaces,
            phases: self.phases_for(&plan_id)?,
        }))
    }

    /// Upsert a single `edges` row (the test/fixture seam for one edge).
    ///
    /// The production edge writer is [`PlanStore::replace_edges`], which owns
    /// the plan's whole outgoing set with replace-not-append semantics. Both
    /// writers **drop** an endpoint that names no existing plan, mirroring the
    /// harness `roadmap.replace_edges` helper: a `Related:`/`Blocked by:` entry
    /// that names no plan (a test artifact, a skill, prose) is not a graph edge,
    /// so no dangling edge is written in the first place (the
    /// `clean_dangling_edges` repair only exists for rows that predate that).
    pub fn upsert_edge(&self, edge: &EdgeRow) -> Result<()> {
        let from_plan = normalize_plan_id(&edge.from_plan);
        let to_plan = normalize_plan_id(&edge.to_plan);
        if to_plan == from_plan || !self.plan_exists(&to_plan)? || !self.plan_exists(&from_plan)? {
            return Ok(());
        }
        let mut upsert = self
            .connection
            .exec_bound::<(String, String, String, Option<i64>)>(indoc! {"
            INSERT INTO edges (from_plan, to_plan, kind, order_rank)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(from_plan, to_plan, kind) DO UPDATE SET
                order_rank = excluded.order_rank
        "})?;
        upsert((from_plan, to_plan, edge.kind.clone(), edge.order_rank))
    }

    /// Replace a plan's whole outgoing edge set — the single edge writer.
    ///
    /// The plan's outgoing `edges` are deleted and re-inserted from `edges` as
    /// a complete set, not appended to: a `Blocked by:` entry removed from the
    /// source removes its edge. The harness `roadmap.write_plan` writes the same
    /// replace-not-append shape directly through SQLite.
    ///
    /// A `from_plan` that names no plan row is refused (there is no outgoing set
    /// to own), but a `to_plan` endpoint that names no existing plan is
    /// **dropped**, not written — mirroring the harness `roadmap.replace_edges`
    /// helper, so an un-ingested reference never becomes a dangling edge and
    /// `clean_dangling_edges` never has to repair it later.
    pub fn replace_edges(&self, from_plan: &str, edges: &[EdgeRow]) -> Result<()> {
        let from_plan = normalize_plan_id(from_plan);
        // Refuse before touching the existing rows, so a bad source leaves the
        // prior set intact.
        self.require_plan(&from_plan, "edge source")?;

        let mut delete = self.connection.exec_bound::<String>(indoc! {"
            DELETE FROM edges WHERE from_plan = ?1
        "})?;
        delete(from_plan.clone())?;

        let mut insert = self
            .connection
            .exec_bound::<(String, String, String, Option<i64>)>(indoc! {"
            INSERT OR IGNORE INTO edges (from_plan, to_plan, kind, order_rank)
            VALUES (?1, ?2, ?3, ?4)
        "})?;
        for edge in edges {
            let to_plan = normalize_plan_id(&edge.to_plan);
            if to_plan == from_plan || !self.plan_exists(&to_plan)? {
                continue;
            }
            insert((
                from_plan.clone(),
                to_plan,
                edge.kind.clone(),
                edge.order_rank,
            ))?;
        }
        Ok(())
    }

    /// Whether a `plans` row with this normalized id exists (the endpoint
    /// check the edge writers use to reject a dangling endpoint at write time).
    fn plan_exists(&self, plan_id: &str) -> Result<bool> {
        let mut select = self
            .connection
            .select_bound::<String, String>("SELECT id FROM plans WHERE id = ?1")?;
        let rows = select(plan_id.to_string())?;
        Ok(!rows.is_empty())
    }

    /// Refuse an edge source that names no `plans` row.
    fn require_plan(&self, plan_id: &str, role: &str) -> Result<()> {
        if !self.plan_exists(plan_id)? {
            anyhow::bail!("{role} `{plan_id}` names no plan in the store");
        }
        Ok(())
    }

    pub fn upsert_category(&self, category: &CategoryRow) -> Result<()> {
        let mut upsert = self
            .connection
            .exec_bound::<(String, Option<String>, String, i64)>(indoc! {"
            INSERT INTO categories (id, parent_id, name, rank)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(id) DO UPDATE SET
                parent_id = excluded.parent_id,
                name = excluded.name,
                rank = excluded.rank
        "})?;
        upsert((
            category.id.clone(),
            category.parent_id.clone(),
            category.name.clone(),
            category.rank,
        ))
    }

    /// Write an assignment only when it actually changed, so a re-run over
    /// unchanged input leaves the row (including `assigned_at`) byte-identical.
    /// Returns whether the row was written.
    pub fn upsert_plan_category(&self, row: &PlanCategoryRow) -> Result<bool> {
        if let Some(existing) = self.plan_category(&row.plan_id)? {
            if existing.category_id == row.category_id
                && existing.source == row.source
                && existing.input_hash == row.input_hash
            {
                return Ok(false);
            }
        }

        let now = chrono::Utc::now().to_rfc3339();
        let mut upsert = self
            .connection
            .exec_bound::<(String, String, String, String, String)>(indoc! {"
            INSERT INTO plan_categories (plan_id, category_id, source, input_hash, assigned_at)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(plan_id) DO UPDATE SET
                category_id = excluded.category_id,
                source = excluded.source,
                input_hash = excluded.input_hash,
                assigned_at = excluded.assigned_at
        "})?;
        upsert((
            normalize_plan_id(&row.plan_id),
            row.category_id.clone(),
            row.source.clone(),
            row.input_hash.clone(),
            now,
        ))?;
        Ok(true)
    }

    pub fn delete_plan_category(&self, plan_id: &str) -> Result<()> {
        let plan_id = normalize_plan_id(plan_id);
        let mut delete = self
            .connection
            .exec_bound::<String>("DELETE FROM plan_categories WHERE plan_id = ?1")?;
        delete(plan_id)
    }

    pub fn upsert_plan_parent(&self, parent: &PlanParentRow) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut upsert = self
            .connection
            .exec_bound::<(String, String, String)>(indoc! {"
            INSERT INTO plan_parents (plan_id, parent_id, source, updated_at)
            VALUES (?1, ?2, 'parent', ?3)
            ON CONFLICT(plan_id) DO UPDATE SET
                parent_id = excluded.parent_id,
                updated_at = excluded.updated_at
        "})?;
        upsert((
            normalize_plan_id(&parent.plan_id),
            normalize_plan_id(&parent.parent_id),
            now,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> PlanStore {
        PlanStore::open_in_memory().expect("open in-memory store")
    }

    /// Give the store a roadmap-owned metadata row for `plan_id` so the
    /// identification columns (`name`/`repo`/`stage`/`status`/`order_rank`) are
    /// filled the way the metadata writer fills them.
    fn set_metadata(store: &PlanStore, plan_id: &str) {
        store
            .upsert_plan_metadata(&RoadmapPlanRow {
                id: plan_id.to_string(),
                name: plan_id.to_string(),
                repo: Some("zed".to_string()),
                stage: Some("plan".to_string()),
                status: Some("in progress".to_string()),
                order_rank: None,
            })
            .expect("set plan metadata");
    }

    fn snapshot(name: &str, current: &str, spent: u64) -> GraphSnapshot {
        GraphSnapshot {
            plan_id: name.to_string(),
            current_node: Some(current.to_string()),
            path: None,
            active_node: None,
            holder: None,
            heartbeat: None,
            blocked_reason: None,
            spent_tokens: spent,
            done_nodes: vec!["plan".to_string(), "promote".to_string()],
            evidence: vec![EvidenceRow {
                plan_id: name.to_string(),
                node: "plan".to_string(),
                artifact_sha: Some("abc123".to_string()),
                gate_exit_code: Some(0),
                report_path: None,
                falsifying_condition: None,
                negative_control: None,
            }],
            ..GraphSnapshot::default()
        }
    }

    #[test]
    fn a_full_graph_snapshot_round_trips_every_progress_json_field() {
        let store = store();
        let snapshot = full_snapshot();
        set_metadata(&store, "FULL_PLAN");
        store
            .apply_graph_snapshot(&snapshot)
            .expect("apply graph snapshot");

        let state = store
            .progress_state(&snapshot.plan_id)
            .expect("read progress state")
            .expect("plan exists");

        // Identity, scope, cursor, and path.
        assert_eq!(state.plan, "FULL_PLAN");
        assert_eq!(state.repo.as_deref(), Some("zed"));
        assert_eq!(state.scope.as_deref(), Some("debugger"));
        assert_eq!(state.current.as_deref(), Some("verify"));
        assert_eq!(state.path.as_deref(), Some("/tmp/FULL_PLAN.progress.json"));

        // Per-node done entries keep the real `at` and `failed`, not save time or
        // the `gate_exit_code` proxy.
        assert_eq!(state.done.len(), 2);
        assert_eq!(state.done[0].node, "plan");
        assert_eq!(state.done[0].at, "2026-12-01T10:00:00+00:00");
        assert!(!state.done[0].failed);
        assert_eq!(state.done[1].node, "verify");
        assert_eq!(state.done[1].at, "2026-12-01T11:30:00+00:00");
        assert!(state.done[1].failed);
        assert_eq!(
            state.done[1].artifact.as_deref(),
            Some("implements-artifact")
        );

        // `done[].attempts` with a failure record, a full cost envelope, and the
        // attempt's own burn warnings.
        let failed_attempt = &state.done[1].attempts[0];
        assert_eq!(failed_attempt.at, "2026-12-01T11:15:00+00:00");
        assert!(failed_attempt.failed);
        assert_eq!(
            failed_attempt.artifact.as_deref(),
            Some("attempt-one-artifact")
        );
        let failure = failed_attempt.failure.as_ref().expect("failure record");
        assert_eq!(failure.what_failed, "clippy");
        assert_eq!(failure.why, "unused import");
        assert_eq!(failure.suggestion, "remove the import");
        let cost = failed_attempt.cost.as_ref().expect("attempt cost");
        assert_eq!(cost.input_tokens, 1_000);
        assert_eq!(cost.output_tokens, 250);
        assert_eq!(cost.cache_creation_input_tokens, 75);
        assert_eq!(cost.cache_read_input_tokens, 25);
        assert_eq!(cost.wall_clock_ms, 4_200);
        assert_eq!(cost.executor.as_deref(), Some("agent-1"));
        assert_eq!(cost.active_ms, Some(3_100));
        assert_eq!(failed_attempt.warnings.len(), 1);
        assert_eq!(failed_attempt.warnings[0].kind, "no_progress_burn");
        assert_eq!(failed_attempt.warnings[0].node, "verify");
        assert!(failed_attempt.warnings[0].provisional);
        assert_eq!(failed_attempt.warnings[0].detail, "spent above p90");

        // `done[].cost` is the envelope `advance` recorded for the entry.
        let done_cost = state.done[1].cost.as_ref().expect("done cost");
        assert_eq!(done_cost.input_tokens, 2_000);
        assert_eq!(done_cost.output_tokens, 500);
        assert_eq!(done_cost.executor.as_deref(), Some("agent-2"));

        // Derived `next` keeps its order.
        assert_eq!(
            state
                .next
                .iter()
                .map(|c| c.value.as_str())
                .collect::<Vec<_>>(),
            vec!["verify", "compile"]
        );

        // The full blocker object, not just its reason text.
        let blocker = state.blocker.as_ref().expect("blocker");
        assert_eq!(blocker.edge, "human_gate");
        assert_eq!(blocker.reason, "awaiting operator approval");
        assert_eq!(blocker.spent_tokens, 9_999);
        assert_eq!(blocker.node.as_deref(), Some("merge"));
        let blocker_failure = blocker.last_failure.as_ref().expect("blocker failure");
        assert_eq!(blocker_failure.what_failed, "push");
        assert_eq!(blocker_failure.why, "protected ref");
        assert_eq!(blocker_failure.suggestion, "ask the operator");

        // The stated budget.
        let budget = state.budget.as_ref().expect("budget");
        assert_eq!(budget.max_tokens, 500_000);
        assert_eq!(budget.max_wall_clock_ms, 3_600_000);

        // The active window keeps its `started_at`.
        assert_eq!(state.active_node.as_deref(), Some("verify"));
        assert_eq!(state.holder.as_deref(), Some("agent-1"));
        assert_eq!(
            state.heartbeat.as_deref(),
            Some("2026-12-01T11:45:00+00:00")
        );
        assert_eq!(
            state.started_at.as_deref(),
            Some("2026-12-01T11:00:00+00:00")
        );

        // Back-edge traversals preserve order and timestamps.
        assert_eq!(state.back_edges.len(), 2);
        assert_eq!(state.back_edges[0].from, "verify");
        assert_eq!(state.back_edges[0].to, "implement");
        assert_eq!(state.back_edges[0].at, "2026-12-01T11:20:00+00:00");
        assert_eq!(state.back_edges[1].from, "compile");
        assert_eq!(state.back_edges[1].to, "implement");

        // Top-level burn warnings.
        assert_eq!(state.warnings.len(), 1);
        assert_eq!(state.warnings[0].kind, "burn_anomaly");
        assert_eq!(state.warnings[0].node, "verify");
        assert!(!state.warnings[0].provisional);
        assert_eq!(state.warnings[0].detail, "output fell below 30%");

        // The pending human-gate authorization.
        let authorized = state.authorized.as_ref().expect("authorized gate");
        assert_eq!(authorized.node, "merge");
        assert_eq!(authorized.artifact, "approved in thread 42");
        assert_eq!(authorized.at, "2026-12-01T12:00:00+00:00");

        // Evidence still rides along.
        let evidence = store.evidence_for("FULL_PLAN").expect("evidence");
        assert_eq!(evidence.len(), 1);
        assert_eq!(
            evidence[0].artifact_sha.as_deref(),
            Some("implements-artifact")
        );
    }

    fn full_snapshot() -> GraphSnapshot {
        GraphSnapshot {
            plan_id: "FULL_PLAN".to_string(),
            // `name` seeds the INSERT (empty here falls back to the id);
            // `repo` is not seeded by the traversal writer.
            name: String::new(),
            repo: None,
            scope: Some("debugger".to_string()),
            current_node: Some("verify".to_string()),
            path: Some("/tmp/FULL_PLAN.progress.json".to_string()),
            active_node: Some("verify".to_string()),
            holder: Some("agent-1".to_string()),
            heartbeat: Some("2026-12-01T11:45:00+00:00".to_string()),
            started_at: Some("2026-12-01T11:00:00+00:00".to_string()),
            blocked_reason: Some("awaiting operator approval".to_string()),
            blocker: Some(BlockerRow {
                edge: "human_gate".to_string(),
                reason: "awaiting operator approval".to_string(),
                spent_tokens: 9_999,
                last_failure: Some(FailureRecord {
                    what_failed: "push".to_string(),
                    why: "protected ref".to_string(),
                    suggestion: "ask the operator".to_string(),
                }),
                node: Some("merge".to_string()),
            }),
            budget: Some(CostBudget {
                max_tokens: 500_000,
                max_wall_clock_ms: 3_600_000,
            }),
            spent_tokens: 9_999,
            done_nodes: vec!["plan".to_string(), "verify".to_string()],
            done: vec![
                DoneNode {
                    node: "plan".to_string(),
                    artifact: Some("plan-artifact".to_string()),
                    at: "2026-12-01T10:00:00+00:00".to_string(),
                    failed: false,
                    attempts: vec![],
                    cost: None,
                },
                DoneNode {
                    node: "verify".to_string(),
                    artifact: Some("implements-artifact".to_string()),
                    at: "2026-12-01T11:30:00+00:00".to_string(),
                    failed: true,
                    attempts: vec![AttemptRow {
                        plan_id: "FULL_PLAN".to_string(),
                        node: "verify".to_string(),
                        ordinal: 0,
                        at: "2026-12-01T11:15:00+00:00".to_string(),
                        artifact: Some("attempt-one-artifact".to_string()),
                        failed: true,
                        failure: Some(FailureRecord {
                            what_failed: "clippy".to_string(),
                            why: "unused import".to_string(),
                            suggestion: "remove the import".to_string(),
                        }),
                        cost: Some(NodeCost {
                            input_tokens: 1_000,
                            output_tokens: 250,
                            cache_creation_input_tokens: 75,
                            cache_read_input_tokens: 25,
                            wall_clock_ms: 4_200,
                            executor: Some("agent-1".to_string()),
                            active_ms: Some(3_100),
                        }),
                        warnings: vec![BurnWarning {
                            kind: "no_progress_burn".to_string(),
                            node: "verify".to_string(),
                            at: "2026-12-01T11:16:00+00:00".to_string(),
                            provisional: true,
                            detail: "spent above p90".to_string(),
                        }],
                    }],
                    cost: Some(NodeCost {
                        input_tokens: 2_000,
                        output_tokens: 500,
                        cache_creation_input_tokens: 0,
                        cache_read_input_tokens: 0,
                        wall_clock_ms: 0,
                        executor: Some("agent-2".to_string()),
                        active_ms: None,
                    }),
                },
            ],
            next: vec![
                NodeCursor {
                    value: "verify".to_string(),
                },
                NodeCursor {
                    value: "compile".to_string(),
                },
            ],
            attempts: vec![],
            back_edges: vec![
                BackEdgeRow {
                    from: "verify".to_string(),
                    to: "implement".to_string(),
                    at: "2026-12-01T11:20:00+00:00".to_string(),
                },
                BackEdgeRow {
                    from: "compile".to_string(),
                    to: "implement".to_string(),
                    at: "2026-12-01T11:40:00+00:00".to_string(),
                },
            ],
            warnings: vec![BurnWarning {
                kind: "burn_anomaly".to_string(),
                node: "verify".to_string(),
                at: "2026-12-01T11:50:00+00:00".to_string(),
                provisional: false,
                detail: "output fell below 30%".to_string(),
            }],
            authorized: Some(AuthorizedGate {
                node: "merge".to_string(),
                artifact: "approved in thread 42".to_string(),
                at: "2026-12-01T12:00:00+00:00".to_string(),
            }),
            evidence: vec![EvidenceRow {
                plan_id: "FULL_PLAN".to_string(),
                node: "verify".to_string(),
                artifact_sha: Some("implements-artifact".to_string()),
                gate_exit_code: Some(1),
                report_path: None,
                falsifying_condition: None,
                negative_control: None,
            }],
        }
    }

    #[test]
    fn fleet_plans_round_trips_a_graph_snapshot() {
        let store = store();
        set_metadata(&store, "PLAN_A");
        store
            .apply_graph_snapshot(&snapshot("PLAN_A", "implement", 42))
            .unwrap();

        let plans = store.fleet_plans().unwrap();
        assert_eq!(plans.len(), 1);
        let plan = &plans[0];
        assert_eq!(plan.id, "PLAN_A");
        assert_eq!(plan.name, "PLAN_A");
        assert_eq!(plan.repo.as_deref(), Some("zed"));
        assert_eq!(plan.current_node.as_deref(), Some("implement"));
        assert_eq!(plan.spent_tokens, 42);

        let done = store.done_nodes("PLAN_A").unwrap();
        assert_eq!(done, vec!["plan", "promote"]);
    }

    #[test]
    fn phases_and_handoff_round_trip() {
        let store = store();
        store
            .upsert_handoff_metadata(
                "PLAN_A",
                Some("zed:///agent/thread/uuid-1"),
                &["crates/gpui".to_string(), "crates/agent".to_string()],
            )
            .unwrap();
        store
            .upsert_phase(&PhaseRow {
                plan_id: "PLAN_A".to_string(),
                idx: 0,
                title: "Fleet panel".to_string(),
                gated: true,
                acceptance: Some("a".to_string()),
                falsifying: Some("b".to_string()),
            })
            .unwrap();
        store
            .upsert_phase(&PhaseRow {
                plan_id: "PLAN_A".to_string(),
                idx: 1,
                title: "Folded cleanup".to_string(),
                gated: false,
                acceptance: None,
                falsifying: None,
            })
            .unwrap();

        let handoff = store.handoff("PLAN_A").unwrap().expect("handoff exists");
        assert_eq!(
            handoff.thread.as_deref(),
            Some("zed:///agent/thread/uuid-1")
        );
        assert_eq!(handoff.surfaces, vec!["crates/gpui", "crates/agent"]);
        assert_eq!(handoff.phases.len(), 2);
        assert!(handoff.phases[0].gated);
        assert_eq!(handoff.phases[0].falsifying.as_deref(), Some("b"));
        assert!(!handoff.phases[1].gated);

        assert!(store.handoff("MISSING").unwrap().is_none());
    }

    #[test]
    fn plan_returns_single_plan_or_none() {
        let store = store();
        set_metadata(&store, "PLAN_A");
        store
            .apply_graph_snapshot(&snapshot("PLAN_A", "implement", 42))
            .unwrap();

        let plan = store.plan("PLAN_A").unwrap().expect("PLAN_A exists");
        assert_eq!(plan.id, "PLAN_A");
        assert_eq!(plan.current_node.as_deref(), Some("implement"));
        assert_eq!(plan.spent_tokens, 42);

        assert!(store.plan("MISSING").unwrap().is_none());
    }

    #[test]
    fn evidence_carries_fields_progress_json_lacks() {
        let store = store();
        set_metadata(&store, "PLAN_A");
        store
            .apply_graph_snapshot(&snapshot("PLAN_A", "implement", 0))
            .unwrap();

        let evidence = store.evidence_for("PLAN_A").unwrap();
        assert_eq!(evidence.len(), 1);
        let row = &evidence[0];
        assert_eq!(row.node, "plan");
        assert_eq!(row.artifact_sha.as_deref(), Some("abc123"));
        // `gate_exit_code` is a column `progress.json` does not carry — proving
        // the store is a richer co-record, not a re-ingest of progress.json.
        assert_eq!(row.gate_exit_code, Some(0));
    }

    #[test]
    fn a_plan_is_frozen_or_moving_distinctly() {
        let store = store();
        let mut moving = snapshot("MOVING", "verify", 0);
        moving.active_node = Some("verify".to_string());
        moving.heartbeat = Some("2026-11-18T00:00:00+00:00".to_string());
        moving.holder = Some("agent-1".to_string());

        let mut frozen = snapshot("FROZEN", "verify", 0);
        frozen.blocked_reason = Some("human gate".to_string());

        store.apply_graph_snapshot(&moving).unwrap();
        store.apply_graph_snapshot(&frozen).unwrap();

        let plans = store.fleet_plans().unwrap();
        let by_name = |name: &str| plans.iter().find(|plan| plan.name == name).unwrap();

        assert_eq!(by_name("MOVING").active_node.as_deref(), Some("verify"));
        assert_eq!(by_name("MOVING").holder.as_deref(), Some("agent-1"));
        assert_eq!(
            by_name("MOVING").heartbeat.as_deref(),
            Some("2026-11-18T00:00:00+00:00")
        );
        assert_eq!(by_name("FROZEN").active_node, None);
        assert_eq!(
            by_name("FROZEN").blocked_reason.as_deref(),
            Some("human gate")
        );
    }

    #[test]
    fn debugger_scope_round_trips() {
        let store = store();
        store
            .apply_graph_snapshot(&snapshot("PLAN_A", "implement", 0))
            .unwrap();

        assert!(!store.debugger_scoped("PLAN_A").unwrap());
        assert!(!store.debugger_scoped("MISSING").unwrap());

        store.set_debugger_scoped("PLAN_A", true).unwrap();
        assert!(store.debugger_scoped("PLAN_A").unwrap());

        store.set_debugger_scoped("PLAN_A", false).unwrap();
        assert!(!store.debugger_scoped("PLAN_A").unwrap());
    }

    #[test]
    fn amendments_round_trip_and_status() {
        let store = store();
        store
            .upsert_amendment(&AmendmentRow {
                id: "amend-1".to_string(),
                plan_id: "PLAN_A".to_string(),
                reason: "add a missing step".to_string(),
                old_text: "old".to_string(),
                new_text: "new".to_string(),
                status: "pending".to_string(),
            })
            .unwrap();

        let amendments = store.amendments("PLAN_A").unwrap();
        assert_eq!(amendments.len(), 1);
        assert_eq!(amendments[0].reason, "add a missing step");
        assert_eq!(amendments[0].old_text, "old");
        assert_eq!(amendments[0].new_text, "new");
        assert_eq!(amendments[0].status, "pending");

        store.set_amendment_status("amend-1", "accepted").unwrap();
        let amendments = store.amendments("PLAN_A").unwrap();
        assert_eq!(amendments[0].status, "accepted");
    }

    #[test]
    fn claims_round_trip() {
        let store = store();
        store
            .upsert_claim(&ClaimRow {
                id: "c1".to_string(),
                holder: "agent-1".to_string(),
                repo: Some("zed".to_string()),
                branch: Some("wip/foo".to_string()),
                heartbeat: Some("2026-11-18T00:00:00+00:00".to_string()),
                note: Some("work".to_string()),
            })
            .unwrap();

        let claims = store.claims().unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].id, "c1");
        assert_eq!(claims[0].holder, "agent-1");
        assert_eq!(claims[0].branch.as_deref(), Some("wip/foo"));
    }

    #[test]
    fn edges_round_trip() {
        let store = store();
        set_metadata(&store, "A");
        set_metadata(&store, "B");
        store
            .upsert_edge(&EdgeRow {
                from_plan: "A".to_string(),
                to_plan: "B".to_string(),
                kind: "blocked_by".to_string(),
                order_rank: Some(1),
            })
            .unwrap();

        let edges = store.edges().unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].from_plan, "A");
        assert_eq!(edges[0].to_plan, "B");
        assert_eq!(edges[0].kind, "blocked_by");
    }

    fn edge(from: &str, to: &str, kind: &str) -> EdgeRow {
        EdgeRow {
            from_plan: from.to_string(),
            to_plan: to.to_string(),
            kind: kind.to_string(),
            order_rank: None,
        }
    }

    #[test]
    fn replace_edges_replaces_the_outgoing_set() {
        let store = store();
        set_metadata(&store, "A");
        set_metadata(&store, "B");
        set_metadata(&store, "C");

        store
            .replace_edges("A", &[edge("A", "B", "blocked_by")])
            .unwrap();
        // Replacing with a different set removes the removed entry rather than
        // appending to it (replace-not-append).
        store
            .replace_edges("A", &[edge("A", "C", "blocked_by")])
            .unwrap();

        let edges = store.edges().unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].to_plan, "C");

        // An empty set clears the outgoing edges after the source plan exists.
        store.replace_edges("A", &[]).unwrap();
        assert!(store.edges().unwrap().is_empty());
    }

    #[test]
    fn replace_edges_drops_dangling_targets() {
        let store = store();
        set_metadata(&store, "A");
        set_metadata(&store, "B");
        store
            .replace_edges("A", &[edge("A", "B", "blocked_by")])
            .unwrap();

        // A target that names no plan is dropped at write time (Phase 4),
        // not written as a dangling edge; valid targets in the same set stay.
        store
            .replace_edges(
                "A",
                &[
                    edge("A", "B", "blocked_by"),
                    edge("A", "MISSING", "related"),
                ],
            )
            .unwrap();
        let edges = store.edges().unwrap();
        assert_eq!(edges.len(), 1, "the dangling target was not written");
        assert_eq!(edges[0].to_plan, "B");

        // A source that names no plan is refused (there is no outgoing set to
        // own) and leaves the prior set intact.
        let err = store
            .replace_edges("MISSING", &[edge("MISSING", "A", "blocked_by")])
            .expect_err("dangling source must be refused");
        assert!(err.to_string().contains("edge source"), "{err:#}");
        assert_eq!(store.edges().unwrap().len(), 1);
    }

    #[test]
    fn upsert_edge_drops_a_dangling_target() {
        let store = store();
        set_metadata(&store, "A");
        store
            .upsert_edge(&edge("A", "MISSING", "blocked_by"))
            .unwrap();
        assert!(
            store.edges().unwrap().is_empty(),
            "a dangling target is not written as an edge"
        );
    }

    #[test]
    fn apply_graph_snapshot_leaves_the_queue_columns_to_their_writer() {
        let store = store();
        set_metadata(&store, "PLAN_A");
        store
            .enqueue_plan("PLAN_A", 10, 2, Some("composer-v0-composer"))
            .unwrap();

        store
            .apply_graph_snapshot(&snapshot("PLAN_A", "implement", 42))
            .unwrap();

        // The graph save touches only its traversal columns: the queued
        // selection is intact, and a second graph save leaves it untouched.
        let entry = store.queue_entry("PLAN_A").unwrap().unwrap();
        assert_eq!(entry.state, "queued");
        assert_eq!(entry.rank, Some(10));
        assert_eq!(entry.budget, Some(2));
        assert_eq!(entry.holder.as_deref(), Some("composer-v0-composer"));

        store
            .apply_graph_snapshot(&snapshot("PLAN_A", "verify", 7))
            .unwrap();
        let entry = store.queue_entry("PLAN_A").unwrap().unwrap();
        assert_eq!(entry.state, "queued");
        assert_eq!(entry.rank, Some(10));
        assert_eq!(entry.budget, Some(2));
        assert_eq!(entry.holder.as_deref(), Some("composer-v0-composer"));
    }

    #[test]
    fn an_enqueued_plan_is_read_back_after_the_store_is_reopened_from_disk() {
        let dir = std::env::temp_dir().join(format!(
            "zed-plan-store-queue-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("plans.db");

        {
            let store = PlanStore::open_at(&path).unwrap();
            store
                .enqueue_plan("PLAN_A", 10, 2, Some("composer-v0-composer"))
                .unwrap();
        }

        // Re-open from disk: the queued selection is read back from the store,
        // not re-derived from an in-memory map.
        let store = PlanStore::open_at(&path).unwrap();
        let entry = store.queue_entry("PLAN_A").unwrap().unwrap();
        assert_eq!(entry.plan_id, "PLAN_A");
        assert_eq!(entry.state, "queued");
        assert_eq!(entry.rank, Some(10));
        assert_eq!(entry.budget, Some(2));
        assert_eq!(entry.holder.as_deref(), Some("composer-v0-composer"));

        drop(store);
        // Best-effort cleanup: Windows can briefly hold the WAL sidecar open.
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn queue_orders_by_rank_removes_and_reorders() {
        let store = store();
        store
            .enqueue_plan("PLAN_B", 20, 4, Some("holder-b"))
            .unwrap();
        store
            .enqueue_plan("PLAN_A", 10, 2, Some("holder-a"))
            .unwrap();
        store.enqueue_plan("PLAN_C", 30, 1, None).unwrap();

        let order: Vec<String> = store
            .queue_entries()
            .unwrap()
            .into_iter()
            .map(|entry| entry.plan_id)
            .collect();
        assert_eq!(order, ["PLAN_A", "PLAN_B", "PLAN_C"]);

        store.set_queue_order("PLAN_C", 5).unwrap();
        store.set_queue_budget("PLAN_A", 8).unwrap();
        let order: Vec<String> = store
            .queue_entries()
            .unwrap()
            .into_iter()
            .map(|entry| entry.plan_id)
            .collect();
        assert_eq!(order, ["PLAN_C", "PLAN_A", "PLAN_B"]);
        assert_eq!(
            store.queue_entry("PLAN_A").unwrap().unwrap().budget,
            Some(8)
        );

        store.dequeue_plan("PLAN_B").unwrap();
        let order: Vec<String> = store
            .queue_entries()
            .unwrap()
            .into_iter()
            .map(|entry| entry.plan_id)
            .collect();
        assert_eq!(order, ["PLAN_C", "PLAN_A"]);
        assert_eq!(store.queue_state("PLAN_B").unwrap(), "none");
        assert!(store.queue_entry("PLAN_B").unwrap().is_none());
    }

    #[test]
    fn mark_queue_running_sets_state_and_holder_for_a_queued_plan() {
        let store = store();
        store
            .enqueue_plan("PLAN_A", 10, 2, Some("composer-v0-composer"))
            .unwrap();

        let entry = store.mark_queue_running("PLAN_A", "driver-1").unwrap();
        assert_eq!(entry.state, "running");
        assert_eq!(entry.holder.as_deref(), Some("driver-1"));
        assert_eq!(entry.rank, Some(10));
        assert_eq!(entry.budget, Some(2));
        assert_eq!(store.queue_state("PLAN_A").unwrap(), "running");
    }

    #[test]
    fn mark_queue_running_refuses_a_plan_that_is_not_queued() {
        let store = store();
        assert!(store.mark_queue_running("PLAN_A", "driver-1").is_err());

        store.enqueue_plan("PLAN_A", 10, 2, None).unwrap();
        store.mark_queue_running("PLAN_A", "driver-1").unwrap();
        // A running plan is no longer `queued`, so a second fan-out cannot
        // steal ownership from the driver that already claimed it.
        assert!(store.mark_queue_running("PLAN_A", "driver-2").is_err());
        assert_eq!(
            store
                .queue_entry("PLAN_A")
                .unwrap()
                .unwrap()
                .holder
                .as_deref(),
            Some("driver-1")
        );
    }

    #[test]
    fn select_queued_for_fanout_caps_at_the_budget_in_rank_order() {
        let store = store();
        store.enqueue_plan("PLAN_A", 10, 1, None).unwrap();
        store.enqueue_plan("PLAN_B", 20, 1, None).unwrap();
        store.enqueue_plan("PLAN_C", 30, 1, None).unwrap();
        let entries = store.queue_entries().unwrap();

        let selected: Vec<String> = select_queued_for_fanout(&entries, 2)
            .into_iter()
            .map(|entry| entry.plan_id)
            .collect();
        assert_eq!(selected, ["PLAN_A", "PLAN_B"]);
        assert!(select_queued_for_fanout(&entries, 0).is_empty());
    }

    #[test]
    fn select_queued_for_fanout_skips_a_plan_that_is_already_running() {
        let store = store();
        store.enqueue_plan("PLAN_A", 10, 1, None).unwrap();
        store.enqueue_plan("PLAN_B", 20, 1, None).unwrap();
        store.enqueue_plan("PLAN_C", 30, 1, None).unwrap();
        store.mark_queue_running("PLAN_A", "driver-a").unwrap();
        let entries = store.queue_entries().unwrap();

        let selected: Vec<String> = select_queued_for_fanout(&entries, 2)
            .into_iter()
            .map(|entry| entry.plan_id)
            .collect();
        assert_eq!(selected, ["PLAN_B", "PLAN_C"]);
    }

    #[test]
    fn queue_state_reads_none_for_an_unknown_plan() {
        let store = store();
        assert_eq!(store.queue_state("NOPE").unwrap(), "none");
        assert!(store.queue_entry("NOPE").unwrap().is_none());
    }

    #[test]
    fn mark_queue_paused_pauses_only_that_plan_and_fan_out_skips_it() {
        let store = store();
        store.enqueue_plan("PLAN_A", 10, 1, None).unwrap();
        store.enqueue_plan("PLAN_B", 20, 1, None).unwrap();
        store.enqueue_plan("PLAN_C", 30, 1, None).unwrap();
        store.mark_queue_running("PLAN_A", "driver-a").unwrap();
        store.mark_queue_running("PLAN_B", "driver-b").unwrap();

        // A stuck driver pauses only its own plan.
        let paused = store.mark_queue_paused("PLAN_A", "driver-a").unwrap();
        assert_eq!(paused.state, QUEUE_STATE_PAUSED);
        assert_eq!(store.queue_state("PLAN_A").unwrap(), QUEUE_STATE_PAUSED);
        assert_eq!(store.queue_state("PLAN_B").unwrap(), QUEUE_STATE_RUNNING);
        assert_eq!(store.queue_state("PLAN_C").unwrap(), QUEUE_STATE_QUEUED);

        // The paused plan is skipped; the queue still fans out the rest.
        let entries = store.queue_entries().unwrap();
        let selected: Vec<String> = select_queued_for_fanout(&entries, 2)
            .into_iter()
            .map(|entry| entry.plan_id)
            .collect();
        assert_eq!(selected, ["PLAN_C"]);

        // Only a running plan can be paused by its driver.
        assert!(store.mark_queue_paused("PLAN_B", "driver-b").unwrap().state == QUEUE_STATE_PAUSED);
        assert!(store.mark_queue_paused("PLAN_C", "driver-c").is_err());
    }

    #[test]
    fn halt_queue_pauses_every_running_and_queued_plan_and_blocks_fan_out() {
        let store = store();
        store.enqueue_plan("PLAN_A", 10, 1, None).unwrap();
        store.enqueue_plan("PLAN_B", 20, 1, None).unwrap();
        store.enqueue_plan("PLAN_C", 30, 1, None).unwrap();
        store.mark_queue_running("PLAN_A", "driver-a").unwrap();
        store.mark_queue_running("PLAN_B", "driver-b").unwrap();
        store.mark_queue_paused("PLAN_B", "driver-b").unwrap();

        store.halt_queue().unwrap();
        assert!(store.queue_halted().unwrap());
        for plan_id in ["PLAN_A", "PLAN_B", "PLAN_C"] {
            assert_eq!(
                store.queue_state(plan_id).unwrap(),
                QUEUE_STATE_PAUSED,
                "halt must pause {plan_id}"
            );
        }

        // Every pre-existing plan was paused by the halt, so nothing is
        // selectable. (`fan_out` also refuses to select while `queue_halted`
        // is true; that is enforced in composer_tool, not here.)
        let entries = store.queue_entries().unwrap();
        assert!(select_queued_for_fanout(&entries, 2).is_empty());

        // A plan queued while halted is still queued, but `fan_out` observes
        // `queue_halted` and selects nothing until the halt is cleared.
        store.enqueue_plan("PLAN_D", 40, 1, None).unwrap();
        assert!(store.queue_halted().unwrap());

        // Clearing the halt lets the next fan-out select queued plans again.
        store.resume_queue().unwrap();
        assert!(!store.queue_halted().unwrap());
        let entries = store.queue_entries().unwrap();
        let selected: Vec<String> = select_queued_for_fanout(&entries, 2)
            .into_iter()
            .map(|entry| entry.plan_id)
            .collect();
        assert_eq!(selected, ["PLAN_D"]);
        // Plans paused by the halt stay paused: the operator resumes them.
        assert_eq!(store.queue_state("PLAN_A").unwrap(), QUEUE_STATE_PAUSED);
    }

    #[test]
    fn reorder_and_budget_refuse_a_plan_that_is_not_queued() {
        let store = store();
        set_metadata(&store, "PLAN_A");
        assert!(store.set_queue_order("PLAN_A", 5).is_err());
        assert!(store.set_queue_budget("PLAN_A", 3).is_err());
        assert_eq!(store.queue_state("PLAN_A").unwrap(), "none");
        assert!(store.queue_entry("PLAN_A").unwrap().is_none());
    }

    #[test]
    fn apply_graph_snapshot_leaves_the_metadata_columns_to_their_writer() {
        let store = store();
        set_metadata(&store, "PLAN_A");
        // Roadmap-owned metadata the graph tool never touches.
        store
            .upsert_plan_metadata(&RoadmapPlanRow {
                id: "PLAN_A".to_string(),
                name: "Real plan name".to_string(),
                repo: Some("zed-debugger-demo".to_string()),
                stage: Some("in progress".to_string()),
                status: Some("in progress — 1/3".to_string()),
                order_rank: Some(300),
            })
            .unwrap();

        store
            .apply_graph_snapshot(&snapshot("PLAN_A", "implement", 42))
            .unwrap();

        // A second roadmap write after the graph save proves last-writer-wins
        // is gone: the graph save did not clobber name/repo/stage/status/rank.
        let rows = store.roadmap_plans().unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.name, "Real plan name");
        assert_eq!(row.repo.as_deref(), Some("zed-debugger-demo"));
        assert_eq!(row.stage.as_deref(), Some("in progress"));
        assert_eq!(row.status.as_deref(), Some("in progress — 1/3"));
        assert_eq!(row.order_rank, Some(300));

        // The traversal columns the graph tool does own came through.
        let plan = store.plan("PLAN_A").unwrap().unwrap();
        assert_eq!(plan.current_node.as_deref(), Some("implement"));
        assert_eq!(plan.spent_tokens, 42);
    }

    #[test]
    fn a_graph_snapshot_creates_a_meta_less_plan_with_its_id_as_name() {
        let store = store();
        store
            .apply_graph_snapshot(&snapshot("PLAN_A", "implement", 0))
            .unwrap();
        // `name` is NOT NULL, so the traversal writer seeds it from the id; the
        // nullable metadata columns stay empty until the roadmap writer fills
        // them.
        let row = &store.roadmap_plans().unwrap()[0];
        assert_eq!(row.id, "PLAN_A");
        assert_eq!(row.name, "PLAN_A");
        assert!(row.repo.is_none());
        assert!(row.stage.is_none());
        assert!(row.status.is_none());
        assert!(row.order_rank.is_none());
    }

    #[test]
    fn graph_and_metadata_writers_preserve_the_other_writer_s_columns() {
        let store = store();
        // The graph tool creates the row first (no roadmap row exists yet).
        store
            .apply_graph_snapshot(&snapshot("PLAN_A", "implement", 42))
            .unwrap();
        // The roadmap writer then fills the metadata columns.
        store
            .upsert_plan_metadata(&RoadmapPlanRow {
                id: "PLAN_A".to_string(),
                name: "Real plan name".to_string(),
                repo: Some("zed-debugger-demo".to_string()),
                stage: Some("plan".to_string()),
                status: Some("in progress".to_string()),
                order_rank: Some(300),
            })
            .unwrap();
        // A second graph save must not touch the metadata the roadmap writer
        // set, and the roadmap writer must not touch the traversal columns.
        store
            .apply_graph_snapshot(&snapshot("PLAN_A", "verify", 7))
            .unwrap();

        let row = &store.roadmap_plans().unwrap()[0];
        assert_eq!(row.name, "Real plan name");
        assert_eq!(row.repo.as_deref(), Some("zed-debugger-demo"));
        assert_eq!(row.stage.as_deref(), Some("plan"));
        assert_eq!(row.order_rank, Some(300));
        let plan = store.plan("PLAN_A").unwrap().unwrap();
        assert_eq!(plan.current_node.as_deref(), Some("verify"));
        assert_eq!(plan.spent_tokens, 7);
    }

    #[test]
    fn roadmap_plans_returns_tier_stage_and_rank() {
        let store = store();
        let plan = |id: &str, stage: &str, rank: i64| RoadmapPlanRow {
            id: id.to_string(),
            name: id.to_string(),
            repo: Some("zed".to_string()),
            stage: Some(stage.to_string()),
            status: Some("in progress".to_string()),
            order_rank: Some(rank),
        };

        store
            .upsert_plan_metadata(&plan("P1", "plan", 200))
            .unwrap();
        store
            .upsert_plan_metadata(&plan("P3H", "draft", 600))
            .unwrap();
        store
            .upsert_plan_metadata(&plan("DEFERRED", "plan", 9999))
            .unwrap();

        // Ordered by order_rank, then name — so the roadmap panel reads
        // "what's next" (lowest rank) off the top of this list.
        let rows = store.roadmap_plans().unwrap();
        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            vec!["P1", "P3H", "DEFERRED"]
        );
        assert_eq!(rows[0].stage.as_deref(), Some("plan"));
        assert_eq!(rows[2].order_rank, Some(9999));
    }

    #[test]
    fn normalize_plan_id_aliases_filenames_to_their_stem() {
        assert_eq!(
            normalize_plan_id("PLAN_OF_ACTION-2026-11-19-interactive-graph-roadmap.md"),
            "plan-of-action-2026-11-19-interactive-graph-roadmap"
        );
        assert_eq!(
            normalize_plan_id("KEEP_AGENT_CHECKPOINTS_DURABLE.md"),
            "keep-agent-checkpoints-durable"
        );
        // A non-filename id keeps the caller's spelling.
        assert_eq!(
            normalize_plan_id("add-deepseek-vision-models"),
            "add-deepseek-vision-models"
        );
    }

    #[test]
    fn a_graph_tool_written_plan_shows_its_kebab_edges() {
        let store = store();
        store
            .upsert_plan_metadata(&RoadmapPlanRow {
                id: "plan-of-action-2026-11-19-x".to_string(),
                name: "PLAN_OF_ACTION-2026-11-19-x".to_string(),
                repo: Some("zed-debugger-demo".to_string()),
                stage: Some("plan".to_string()),
                status: Some("in progress".to_string()),
                order_rank: None,
            })
            .unwrap();
        // A `Related:` entry that names no plan is not a graph edge (Phase 4:
        // dropped at write time rather than left dangling).
        store
            .replace_edges(
                "plan-of-action-2026-11-19-x",
                &[edge(
                    "plan-of-action-2026-11-19-x",
                    "graph-engineering-ui-control-surface",
                    "related",
                )],
            )
            .unwrap();
        assert!(store.edges().unwrap().is_empty());

        // The graph tool addresses the same plan by its source filename.
        store
            .apply_graph_snapshot(&snapshot("PLAN_OF_ACTION-2026-11-19-x.md", "fork", 0))
            .unwrap();

        let plans = store.fleet_plans().unwrap();
        assert_eq!(
            plans.len(),
            1,
            "the filename write aliases onto the kebab row"
        );
        assert_eq!(plans[0].id, "plan-of-action-2026-11-19-x");
        assert_eq!(plans[0].current_node.as_deref(), Some("fork"));
        // The roadmap-owned name/repo survived the graph save.
        assert_eq!(plans[0].name, "PLAN_OF_ACTION-2026-11-19-x");
        assert_eq!(plans[0].repo.as_deref(), Some("zed-debugger-demo"));

        assert_eq!(
            store
                .plan("PLAN_OF_ACTION-2026-11-19-x.md")
                .unwrap()
                .unwrap()
                .id,
            "plan-of-action-2026-11-19-x"
        );
    }

    #[test]
    fn migration_merges_filename_twins_and_remaps_dependents() {
        let store = store();
        let exec = |sql: &str| store.connection.exec(sql).unwrap()().unwrap();
        exec(indoc! {"
            INSERT INTO plans (id, name, repo, stage, status, updated_at)
            VALUES ('foo-bar', 'FOO_BAR', 'zed-debugger-demo', 'plan', 'in progress',
                    '2026-01-01T00:00:00Z')
        "});
        exec(indoc! {"
            INSERT INTO plans (id, name, repo, current_node, updated_at)
            VALUES ('FOO_BAR.md', 'FOO_BAR.md', 'zed', 'fork', '2026-01-02T00:00:00Z')
        "});
        exec(
            "INSERT INTO plan_nodes (plan_id, node, completed_at) VALUES ('FOO_BAR.md', 'plan', '2026-01-02T00:00:00Z')",
        );
        exec(
            "INSERT INTO evidence (plan_id, node, updated_at) VALUES ('FOO_BAR.md', 'plan', '2026-01-02T00:00:00Z')",
        );
        exec(
            "INSERT INTO edges (from_plan, to_plan, kind) VALUES ('FOO_BAR.md', 'other', 'related')",
        );
        exec(
            "INSERT INTO edges (from_plan, to_plan, kind) VALUES ('before', 'FOO_BAR.md', 'blocked_by')",
        );

        PlanStore::dedupe_plan_identities(&store.connection).unwrap();

        let plans = store.fleet_plans().unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].id, "foo-bar");
        assert_eq!(plans[0].repo.as_deref(), Some("zed-debugger-demo"));
        assert_eq!(plans[0].current_node.as_deref(), Some("fork"));
        assert_eq!(store.done_nodes("foo-bar").unwrap(), vec!["plan"]);
        assert_eq!(store.evidence_for("foo-bar").unwrap().len(), 1);

        let mut edge_select = store
            .connection
            .select::<(String, String, String)>(
                "SELECT from_plan, to_plan, kind FROM edges ORDER BY from_plan",
            )
            .unwrap();
        assert_eq!(
            edge_select().unwrap(),
            vec![
                (
                    "before".to_string(),
                    "foo-bar".to_string(),
                    "blocked_by".to_string()
                ),
                (
                    "foo-bar".to_string(),
                    "other".to_string(),
                    "related".to_string()
                ),
            ]
        );
    }

    #[test]
    fn clean_dangling_edges_drops_unknown_ids_and_resolves_prose() {
        let store = store();
        store
            .upsert_plan_metadata(&RoadmapPlanRow {
                id: "interactive-graph-roadmap".to_string(),
                name: "INTERACTIVE_GRAPH_ROADMAP".to_string(),
                repo: Some("zed-debugger-demo".to_string()),
                stage: Some("plan".to_string()),
                status: None,
                order_rank: None,
            })
            .unwrap();
        store
            .upsert_plan_metadata(&RoadmapPlanRow {
                id: "dispatch".to_string(),
                name: "UI_DRIVEN_DEV_FLOW_DISPATCH".to_string(),
                repo: Some("zed-debugger-demo".to_string()),
                stage: Some("draft".to_string()),
                status: None,
                order_rank: None,
            })
            .unwrap();
        let exec = |sql: &str| store.connection.exec(sql).unwrap()().unwrap();
        exec(
            "INSERT INTO edges (from_plan, to_plan, kind) VALUES ('dispatch', 'interactive-graph-roadmap (the read-only graph slice must land and', 'blocked_by')",
        );
        exec(
            "INSERT INTO edges (from_plan, to_plan, kind) VALUES ('suite', 'browser-test', 'related')",
        );
        exec(
            "INSERT INTO edges (from_plan, to_plan, kind) VALUES ('interactive-graph-roadmap', 'interactive-graph-roadmap', 'related')",
        );

        PlanStore::clean_dangling_edges(&store.connection).unwrap();

        let edges = store.edges().unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].from_plan, "dispatch");
        assert_eq!(edges[0].to_plan, "interactive-graph-roadmap");
        assert_eq!(edges[0].kind, "blocked_by");
    }

    #[test]
    fn migrate_adds_the_debugger_scoped_column_to_an_old_store() {
        let connection = Connection::open_memory(None);
        connection
            .exec(indoc! {"
                CREATE TABLE plans (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    repo TEXT,
                    stage TEXT,
                    status TEXT,
                    current_node TEXT,
                    active_node TEXT,
                    holder TEXT,
                    heartbeat TEXT,
                    blocked_reason TEXT,
                    spent_tokens INTEGER NOT NULL DEFAULT 0,
                    order_rank INTEGER,
                    updated_at TEXT NOT NULL
                )
            "})
            .unwrap()()
        .unwrap();
        connection
            .exec("INSERT INTO plans (id, name, updated_at) VALUES ('OLD', 'OLD', '2026-01-01T00:00:00Z')")
            .unwrap()()
            .unwrap();

        let store = PlanStore::init(connection).expect("migrate an old store");
        assert!(!store.debugger_scoped("OLD").unwrap());
        store.set_debugger_scoped("OLD", true).unwrap();
        assert!(store.debugger_scoped("OLD").unwrap());
    }

    #[test]
    fn lifecycle_classifier_reads_prose_statuses() {
        assert_eq!(
            classify_lifecycle(None, Some("done — 3/3 phases accepted"), None),
            Lifecycle::History
        );
        assert_eq!(
            classify_lifecycle(None, Some("rejected"), None),
            Lifecycle::History
        );
        assert_eq!(
            classify_lifecycle(Some("done"), None, None),
            Lifecycle::History
        );
        assert_eq!(
            classify_lifecycle(None, None, Some("complete")),
            Lifecycle::History
        );

        assert_eq!(
            classify_lifecycle(Some("plan"), Some("in progress — all five phases"), None),
            Lifecycle::Live
        );
        assert_eq!(
            classify_lifecycle(Some("draft"), None, Some("fork")),
            Lifecycle::Live
        );
        assert_eq!(
            classify_lifecycle(
                None,
                Some("2026-10-13 (parked — waiting on upstream)"),
                None
            ),
            Lifecycle::Live
        );
        assert_eq!(
            classify_lifecycle(Some("plan  (promoted from draft)"), None, None),
            Lifecycle::Live
        );
    }

    #[test]
    fn in_flight_excludes_backlog_and_history() {
        let row = |status: Option<&str>, current: Option<&str>| CategorizedPlanRow {
            id: "plan".to_string(),
            name: "plan".to_string(),
            repo: Some("zed".to_string()),
            stage: None,
            status: status.map(str::to_string),
            current_node: current.map(str::to_string),
            category_id: None,
            category_source: None,
            summary: None,
            detail: None,
        };

        assert!(row(Some("in progress — 3/5"), None).is_in_flight());
        assert!(row(None, Some("verify")).is_in_flight());
        assert!(row(None, Some("merge")).is_in_flight());

        assert!(!row(None, None).is_in_flight());
        assert!(!row(Some("open"), None).is_in_flight());
        assert!(!row(Some("in progress — 3/5"), Some("complete")).is_in_flight());
        assert!(!row(Some("done — merged"), Some("merge")).is_in_flight());
    }

    #[test]
    fn categories_and_assignments_round_trip() {
        let store = store();
        store
            .upsert_category(&CategoryRow {
                id: "feature".to_string(),
                parent_id: None,
                name: "Feature".to_string(),
                rank: 100,
            })
            .unwrap();
        store
            .upsert_category(&CategoryRow {
                id: "feature/agent-core".to_string(),
                parent_id: Some("feature".to_string()),
                name: "Agent Core".to_string(),
                rank: 110,
            })
            .unwrap();
        store
            .upsert_plan_metadata(&RoadmapPlanRow {
                id: "PLAN_A".to_string(),
                name: "PLAN_A".to_string(),
                repo: Some("zed".to_string()),
                stage: Some("plan".to_string()),
                status: None,
                order_rank: None,
            })
            .unwrap();
        assert!(
            store
                .upsert_plan_category(&PlanCategoryRow {
                    plan_id: "PLAN_A".to_string(),
                    category_id: "feature/agent-core".to_string(),
                    source: "auto".to_string(),
                    input_hash: "h1".to_string(),
                })
                .unwrap()
        );

        let categories = store.categories().unwrap();
        assert_eq!(categories.len(), 2);
        assert_eq!(categories[0].id, "feature");
        assert_eq!(categories[1].parent_id.as_deref(), Some("feature"));

        let plans = store.categorized_plans().unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].category_id.as_deref(), Some("feature/agent-core"));
        assert_eq!(plans[0].category_source.as_deref(), Some("auto"));
        assert_eq!(plans[0].lifecycle(), Lifecycle::Live);
    }

    #[test]
    fn plan_category_write_is_idempotent() {
        let store = store();
        let category = PlanCategoryRow {
            plan_id: "PLAN_A".to_string(),
            category_id: "feature".to_string(),
            source: "auto".to_string(),
            input_hash: "h1".to_string(),
        };
        assert!(store.upsert_plan_category(&category).unwrap());

        let mut select = store
            .connection
            .select_bound::<String, String>(
                "SELECT assigned_at FROM plan_categories WHERE plan_id = ?1",
            )
            .unwrap();
        let timestamp_before = select("PLAN_A".to_string()).unwrap().remove(0);

        assert!(!store.upsert_plan_category(&category).unwrap());
        let timestamp_after = select("PLAN_A".to_string()).unwrap().remove(0);
        assert_eq!(timestamp_before, timestamp_after);

        let changed = PlanCategoryRow {
            category_id: "feature/agent-core".to_string(),
            ..category
        };
        assert!(store.upsert_plan_category(&changed).unwrap());
    }

    #[test]
    fn plan_parents_round_trip() {
        let store = store();
        store
            .upsert_plan_parent(&PlanParentRow {
                plan_id: "PLAN_OF_ACTION-x.md".to_string(),
                parent_id: "parent-plan".to_string(),
            })
            .unwrap();

        let parents = store.plan_parents().unwrap();
        assert_eq!(parents.len(), 1);
        assert_eq!(parents[0].plan_id, "plan-of-action-x");
        assert_eq!(parents[0].parent_id, "parent-plan");
    }

    #[test]
    fn queue_entries_report_each_drivers_live_status() {
        let store = store();
        set_metadata(&store, "PLAN_A");
        set_metadata(&store, "PLAN_B");
        store
            .enqueue_plan("PLAN_A", 10, 1, Some("driver-a"))
            .unwrap();
        store.enqueue_plan("PLAN_B", 20, 1, None).unwrap();
        store
            .apply_graph_snapshot(&GraphSnapshot {
                plan_id: "PLAN_A".to_string(),
                current_node: Some("verify".to_string()),
                active_node: Some("verify".to_string()),
                heartbeat: Some("2026-12-31T00:00:00+00:00".to_string()),
                blocked_reason: Some("awaiting operator approval".to_string()),
                blocker: Some(BlockerRow {
                    edge: "human_gate".to_string(),
                    reason: "awaiting operator approval".to_string(),
                    node: Some("merge".to_string()),
                    ..BlockerRow::default()
                }),
                ..GraphSnapshot::default()
            })
            .unwrap();
        store
            .upsert_edge(&edge("PLAN_A", "PLAN_B", "blocked_by"))
            .unwrap();

        let entries = store.queue_entries().unwrap();
        let entry_a = entries
            .iter()
            .find(|entry| entry.plan_id == "PLAN_A")
            .expect("PLAN_A entry");
        assert_eq!(entry_a.node.as_deref(), Some("verify"));
        assert_eq!(entry_a.active_node.as_deref(), Some("verify"));
        assert_eq!(
            entry_a.heartbeat.as_deref(),
            Some("2026-12-31T00:00:00+00:00")
        );
        let blocker = entry_a.blocker.as_ref().expect("PLAN_A blocker");
        assert_eq!(blocker.reason, "awaiting operator approval");
        assert_eq!(blocker.node.as_deref(), Some("merge"));
        assert_eq!(entry_a.waiting_on, vec!["PLAN_B".to_string()]);

        // The unblocked plan reports no blocker and waits on nothing.
        let entry_b = entries
            .iter()
            .find(|entry| entry.plan_id == "PLAN_B")
            .expect("PLAN_B entry");
        assert_eq!(entry_b.blocker, None);
        assert!(entry_b.waiting_on.is_empty());
    }

    #[test]
    fn scheduler_state_round_trips_wake_stamps() {
        let store = store();
        assert_eq!(store.scheduler_state().unwrap(), SchedulerState::default());

        let wake = chrono::DateTime::parse_from_rfc3339("2026-12-31T00:00:00+00:00")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let tick_at = wake + chrono::Duration::seconds(5);
        store.record_scheduler_tick(wake, tick_at).unwrap();

        let state = store.scheduler_state().unwrap();
        assert_eq!(
            state.last_wake.as_deref(),
            Some("2026-12-31T00:00:00+00:00")
        );
        assert_eq!(
            state.last_tick_at.as_deref(),
            Some("2026-12-31T00:00:05+00:00")
        );

        // A later tick replaces both stamps; the table stays single-row.
        let later = wake + chrono::Duration::minutes(1);
        store.record_scheduler_tick(later, later).unwrap();
        let state = store.scheduler_state().unwrap();
        assert_eq!(
            state.last_wake.as_deref(),
            Some("2026-12-31T00:01:00+00:00")
        );
        let mut select = store
            .connection
            .select::<i64>("SELECT count(*) FROM scheduler_state")
            .unwrap();
        assert_eq!(select().unwrap().into_iter().next().unwrap_or(0), 1);
    }

    #[test]
    fn a_reopened_store_resumes_the_persisted_queue_in_rank_order() {
        let dir = std::env::temp_dir().join(format!(
            "zed-plan-store-scheduler-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("plans.db");
        {
            let store = PlanStore::open_at(&path).unwrap();
            store.enqueue_plan("PLAN_B", 20, 1, None).unwrap();
            store.enqueue_plan("PLAN_A", 10, 1, None).unwrap();
            store.enqueue_plan("PLAN_C", 30, 1, None).unwrap();
            store.mark_queue_running("PLAN_B", "driver-b").unwrap();
            store
                .record_scheduler_tick(
                    chrono::DateTime::parse_from_rfc3339("2026-12-31T00:00:00+00:00")
                        .unwrap()
                        .with_timezone(&chrono::Utc),
                    chrono::DateTime::parse_from_rfc3339("2026-12-31T00:00:01+00:00")
                        .unwrap()
                        .with_timezone(&chrono::Utc),
                )
                .unwrap();
        }

        // A fresh store over the same file is the scheduler restarting: the
        // queue entries, rank order, state and wake stamp all survive.
        let restarted = PlanStore::open_at(&path).unwrap();
        let entries = restarted.queue_entries().unwrap();
        let ids: Vec<&str> = entries.iter().map(|entry| entry.plan_id.as_str()).collect();
        assert_eq!(ids, ["PLAN_A", "PLAN_B", "PLAN_C"]);
        assert_eq!(entries[0].state, QUEUE_STATE_QUEUED);
        assert_eq!(entries[1].state, QUEUE_STATE_RUNNING);
        assert_eq!(entries[1].holder.as_deref(), Some("driver-b"));
        assert_eq!(entries[2].state, QUEUE_STATE_QUEUED);

        // The restarted scheduler re-selects the same queued work.
        let selected: Vec<String> = select_queued_for_fanout(&entries, 1)
            .into_iter()
            .map(|entry| entry.plan_id)
            .collect();
        assert_eq!(selected, ["PLAN_A"]);
        assert_eq!(
            restarted.scheduler_state().unwrap().last_wake.as_deref(),
            Some("2026-12-31T00:00:00+00:00")
        );

        drop(restarted);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn queue_entry_surfaces_a_flat_blocked_reason_without_blocker_json() {
        let store = store();
        set_metadata(&store, "PLAN_A");
        store.enqueue_plan("PLAN_A", 10, 1, None).unwrap();
        // A fleet-view-only blocker: `blocked_reason` is set but no blocker JSON
        // column was written, so the reason alone must still surface.
        store
            .apply_graph_snapshot(&GraphSnapshot {
                plan_id: "PLAN_A".to_string(),
                blocked_reason: Some("waiting on a human gate".to_string()),
                ..GraphSnapshot::default()
            })
            .unwrap();

        let entry = store.queue_entry("PLAN_A").unwrap().unwrap();
        let blocker = entry.blocker.as_ref().expect("reason-only blocker");
        assert_eq!(blocker.reason, "waiting on a human gate");
        assert_eq!(blocker.edge, "");
        assert_eq!(blocker.node, None);
    }
}
