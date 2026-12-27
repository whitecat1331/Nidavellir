//! Interactive plan tree and plan page (1.29 re-scope).
//!
//! One main-editor-area `Item` renders the plan taxonomy as a collapsible
//! master–detail tree: `Plans` at the root, categories, subcategories, and
//! plan/slice leaves on the left, the plan page on the right. Progressive
//! disclosure keeps it navigable: a click expands a branch's children, a click
//! on a plan opens its page. The page carries the plan's metadata, summary, the
//! read-only dev-flow decision (from `plan_flow`, the same coordinator the agent
//! tool uses), related/blocking/slice chips, and a contained plan-scoped chat.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol::schema::v1 as acp;
use agent_ui::thread_metadata_store::{ThreadMetadata, ThreadMetadataStore};
use chrono::{DateTime, Utc};
use editor::Editor;
use fs::Fs;
use gpui::{
    AnyElement, App, ClickEvent, Context, ElementId, Entity, EventEmitter, FocusHandle, Focusable,
    Render, WeakEntity, Window, actions, px,
};
use notifications::status_toast::StatusToast;
use plan_flow::{Attempt, DoneEntry, GraphState, ROUTE, STALL_SECONDS, is_human_gate, next_ready};
use plan_store::{
    AmendmentRow, CategorizedPlanRow, CategoryRow, EdgeRow, EvidenceRow, FleetPlanRow, Lifecycle,
    PlanParentRow, PlanStore,
};
use project::Project;
use ui::{Button, Color, Label, LabelSize, prelude::*};
use workspace::Workspace;
use workspace::item::Item;

pub use zed_actions::plan_graph::{OpenPlan, RevealPlan};

actions!(plan_graph, [DeployPlanGraph]);

/// The debugger loop's `stage→…→fix` sub-graph (1.29 D8).
const DEBUGGER_SUB_GRAPH: [&str; 6] = ["stage", "test", "verify", "restart", "run", "fix"];

pub fn debugger_sub_graph(scoped: bool) -> &'static [&'static str] {
    if scoped { &DEBUGGER_SUB_GRAPH } else { &[] }
}

const LEGEND_STATES: [NodeState; 4] = [
    NodeState::Moving,
    NodeState::Stuck,
    NodeState::Blocked,
    NodeState::Done,
];

/// A plan's build-progress state — the color/shape axis (1.29 D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeState {
    Moving,
    Stuck,
    Blocked,
    Done,
    Pending,
}

impl NodeState {
    pub fn label(self) -> &'static str {
        match self {
            NodeState::Moving => "moving",
            NodeState::Stuck => "stuck",
            NodeState::Blocked => "blocked",
            NodeState::Done => "done",
            NodeState::Pending => "pending",
        }
    }
}

/// The shape glyph a state renders as.
pub fn node_shape(state: NodeState) -> &'static str {
    match state {
        NodeState::Moving => "●",
        NodeState::Stuck => "▲",
        NodeState::Blocked => "◆",
        NodeState::Done => "■",
        NodeState::Pending => "○",
    }
}

/// The color a state renders as.
pub fn node_color(state: NodeState) -> Color {
    match state {
        NodeState::Moving => Color::Success,
        NodeState::Stuck => Color::Warning,
        NodeState::Blocked => Color::Error,
        NodeState::Done => Color::Info,
        NodeState::Pending => Color::Muted,
    }
}

/// The legend: one entry per progress state, `(state, shape, label)`.
pub fn legend() -> Vec<(NodeState, &'static str, &'static str)> {
    LEGEND_STATES
        .iter()
        .map(|state| (*state, node_shape(*state), state.label()))
        .collect()
}

fn parse_time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

/// Derive a plan's node state from its graph-state row + done nodes.
pub fn derive_node_state(
    plan: &FleetPlanRow,
    done_nodes: &[String],
    now: DateTime<Utc>,
) -> NodeState {
    if plan.current_node.as_deref() == Some("complete") {
        return NodeState::Done;
    }
    if plan.blocked_reason.is_some() {
        return NodeState::Blocked;
    }
    if let Some(_active) = &plan.active_node {
        let idle = plan
            .heartbeat
            .as_deref()
            .and_then(parse_time)
            .map(|time| (now - time).num_seconds())
            .unwrap_or(i64::MAX);
        if idle > STALL_SECONDS {
            return NodeState::Stuck;
        }
        return NodeState::Moving;
    }
    let done: HashSet<&str> = done_nodes.iter().map(|node| node.as_str()).collect();
    match next_ready(&done) {
        Some(node) if is_human_gate(node) => NodeState::Blocked,
        Some(_) | None => NodeState::Pending,
    }
}

/// One plan node as the flat graph projection renders it (kept for tests and
/// the fleet-style read path).
pub struct GraphNode {
    pub id: String,
    pub name: String,
    pub state: NodeState,
    pub phase: String,
    pub done_count: usize,
    pub breaker: String,
}

/// A `Blocked by` / `Related` edge between two plan nodes.
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub kind: String,
}

fn breaker_for(plan: &FleetPlanRow) -> String {
    if plan.current_node.as_deref() == Some("complete") {
        return "closed".to_string();
    }
    if plan.blocked_reason.is_some() {
        return "open".to_string();
    }
    if plan.active_node.is_some() {
        return "closed".to_string();
    }
    "half-open".to_string()
}

/// Project the store into flat graph nodes and edges (the projection tests use
/// this; the wheel reads `categorized_plans` instead).
pub fn project_graph(store: &PlanStore, now: DateTime<Utc>) -> (Vec<GraphNode>, Vec<EdgeRow>) {
    let plans = store.fleet_plans().unwrap_or_default();
    let edges = store.edges().unwrap_or_default();

    let nodes = plans
        .into_iter()
        .map(|plan| {
            let done_nodes = store.done_nodes(&plan.id).unwrap_or_default();
            let state = derive_node_state(&plan, &done_nodes, now);
            GraphNode {
                id: plan.id.clone(),
                name: plan.name.clone(),
                state,
                phase: plan.current_node.clone().unwrap_or_else(|| "—".to_string()),
                done_count: done_nodes.len(),
                breaker: breaker_for(&plan),
            }
        })
        .collect();

    (nodes, edges)
}

/// The hover summary (1.29 D7).
pub fn tooltip_text(node: &GraphNode) -> String {
    format!(
        "{} — {} (current: {}, {} done, breaker: {})",
        node.name,
        node.state.label(),
        node.phase,
        node.done_count,
        node.breaker
    )
}

/// One node of a plan's dev-flow.
pub struct DevFlowNode {
    pub node: String,
    pub done: bool,
    /// A done node is `complete` only when its evidence is present.
    pub complete: bool,
    pub is_human_gate: bool,
    pub evidence: Option<EvidenceRow>,
}

/// A done node's evidence is complete iff the falsifying condition, the
/// negative-control flag, and the artifact are all present (1.28 D2).
pub fn evidence_complete(evidence: &EvidenceRow) -> bool {
    evidence
        .artifact_sha
        .as_deref()
        .is_some_and(|sha| !sha.is_empty())
        && evidence
            .falsifying_condition
            .as_deref()
            .is_some_and(|condition| !condition.is_empty())
        && evidence.negative_control.is_some()
}

/// Project one plan's 11-node dev-flow from the store.
pub fn project_dev_flow(store: &PlanStore, plan_id: &str) -> Vec<DevFlowNode> {
    let done = store.done_nodes(plan_id).unwrap_or_default();
    let evidence = store.evidence_for(plan_id).unwrap_or_default();
    dev_flow_from_rows(&done, evidence)
}

fn dev_flow_from_rows(done: &[String], evidence: Vec<EvidenceRow>) -> Vec<DevFlowNode> {
    let done_set: HashSet<&str> = done.iter().map(|node| node.as_str()).collect();
    let evidence_by_node: HashMap<String, EvidenceRow> = evidence
        .into_iter()
        .map(|row| (row.node.clone(), row))
        .collect();

    ROUTE
        .iter()
        .map(|&node| {
            let done = done_set.contains(node);
            let evidence = evidence_by_node.get(node).cloned();
            let complete = done && evidence.as_ref().is_some_and(evidence_complete);
            DevFlowNode {
                node: node.to_string(),
                done,
                complete,
                is_human_gate: is_human_gate(node),
                evidence,
            }
        })
        .collect()
}

/// The colour a dev-flow node renders as.
pub fn dev_flow_visual(node: &DevFlowNode) -> (&'static str, Color) {
    if node.done && node.complete {
        ("●", Color::Success)
    } else if node.done {
        ("◐", Color::Warning)
    } else if node.is_human_gate {
        ("⏸", Color::Error)
    } else {
        ("○", Color::Muted)
    }
}

/// The colour a plan's current dev-flow step renders as on the in-progress
/// overview, so the dashboard reads at a glance which stage each plan sits on.
/// Human gates keep the `dev_flow_visual` convention (they are blocked on the
/// operator), and `complete` is the only success colour.
pub fn step_color(node: &str) -> Color {
    match node.trim().to_ascii_lowercase().as_str() {
        "plan" | "promote" | "claim" | "fork" => Color::Info,
        "implement" => Color::Accent,
        "verify" | "compile" | "accept" => Color::Warning,
        "merge" | "release" => Color::Error,
        "complete" => Color::Success,
        _ => Color::Muted,
    }
}

/// The coordinator's read-only decision for a plan (1.29 D2, Option B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionKind {
    Active,
    Blocked,
    Retry,
    Next,
    Paused,
    Done,
}

pub struct Decision {
    pub kind: DecisionKind,
    pub node: String,
    pub reason: String,
    pub spent_tokens: u64,
    pub predicate: Option<String>,
}

/// Project the coordinator's decision order as a read-only view over the store.
pub fn project_decision(store: &PlanStore, plan_id: &str) -> Decision {
    let plan = match store.plan(plan_id) {
        Ok(Some(plan)) => plan,
        Ok(None) => {
            return Decision {
                kind: DecisionKind::Paused,
                node: "—".to_string(),
                reason: "plan not found".to_string(),
                spent_tokens: 0,
                predicate: None,
            };
        }
        Err(error) => {
            log::error!("[GRAPH] failed to read plan {plan_id}: {error:#}");
            return Decision {
                kind: DecisionKind::Paused,
                node: "—".to_string(),
                reason: "plan store unavailable".to_string(),
                spent_tokens: 0,
                predicate: None,
            };
        }
    };

    if plan.current_node.as_deref() == Some("complete") {
        return Decision {
            kind: DecisionKind::Done,
            node: "complete".to_string(),
            reason: "plan complete".to_string(),
            spent_tokens: 0,
            predicate: None,
        };
    }
    if let Some(reason) = &plan.blocked_reason {
        return Decision {
            kind: DecisionKind::Blocked,
            node: plan.current_node.clone().unwrap_or_default(),
            reason: format!("blocked — {reason}"),
            spent_tokens: 0,
            predicate: None,
        };
    }

    // The store's row is a projection of `progress.json`; rebuild just enough of
    // the graph state for `plan_flow::coordinate` to decide with the same engine
    // the agent tool runs. The page never mutates the plan (D2).
    let evidence = store.evidence_for(plan_id).unwrap_or_default();
    let failed: HashSet<&str> = evidence
        .iter()
        .filter(|row| row.gate_exit_code == Some(1))
        .map(|row| row.node.as_str())
        .collect();
    let done = store
        .done_nodes(plan_id)
        .unwrap_or_default()
        .into_iter()
        .map(|node| {
            let failed = failed.contains(node.as_str());
            DoneEntry {
                node,
                artifact: String::new(),
                at: String::new(),
                failed,
                attempts: vec![Attempt {
                    at: String::new(),
                    artifact: String::new(),
                    failed,
                    failure: None,
                    cost: None,
                    warnings: Vec::new(),
                }],
                cost: None,
            }
        })
        .collect();
    let active = plan.active_node.map(|node| plan_flow::ActiveNode {
        node,
        executor: plan.holder.unwrap_or_default(),
        started_at: plan.heartbeat.clone().unwrap_or_default(),
        last_activity_at: plan.heartbeat.unwrap_or_default(),
    });
    let mut state = GraphState {
        plan: plan.id,
        repo: plan.repo.unwrap_or_default(),
        scope: None,
        current: plan.current_node,
        done,
        next: Vec::new(),
        blocker: None,
        budget: None,
        active,
        back_edges: Vec::new(),
        warnings: Vec::new(),
        authorized: None,
    };

    let retrying = plan_flow::retry_candidate(&state);
    let decision = plan_flow::coordinate(&mut state, false, Utc::now());
    let node = decision.node.unwrap_or_else(|| "—".to_string());
    let kind = match decision.action.as_str() {
        "continue" => DecisionKind::Active,
        "dispatch" if retrying.as_deref() == Some(node.as_str()) => DecisionKind::Retry,
        "dispatch" => DecisionKind::Next,
        "pause" if decision.predicate.as_deref() == Some("human_gate") => DecisionKind::Blocked,
        _ => DecisionKind::Paused,
    };
    Decision {
        kind,
        node,
        reason: decision.reason,
        spent_tokens: decision.spent_tokens,
        predicate: decision.predicate,
    }
}

pub fn decision_text(decision: &Decision) -> String {
    match decision.kind {
        DecisionKind::Done => "Done — plan complete".to_string(),
        DecisionKind::Active => format!("{} — active", decision.node),
        DecisionKind::Blocked => format!("⏸ blocked at {} — {}", decision.node, decision.reason),
        DecisionKind::Retry => format!("retry {} — {}", decision.node, decision.reason),
        DecisionKind::Next => format!("next step: {}", decision.node),
        DecisionKind::Paused => format!("paused — {}", decision.reason),
    }
}

fn human_gate_label(node: &str) -> (&'static str, &'static str, &'static str) {
    match node {
        "accept" => (
            "Launch acceptance",
            "Launch",
            "Launch a fresh build and verify the artifact end-to-end before merging.",
        ),
        "merge" => (
            "Merge + rebuild",
            "Merge",
            "Merge the branch into feature and rebuild the shared slot.",
        ),
        "release" => (
            "Release",
            "Release",
            "Ship feature → dev and rebuild the release slots.",
        ),
        "complete" => (
            "Complete",
            "Complete",
            "Mark the plan complete and archive it.",
        ),
        _ => (
            "Human gate",
            "Perform",
            "A human decision is required before the plan can advance.",
        ),
    }
}

// ---------------------------------------------------------------------------
// Wheel model (pure)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeKind {
    Root,
    Project,
    History,
    Category,
    Subcategory,
    Plan,
    SliceGroup,
    Slice,
}

/// A visible wheel node before layout. `expandable` is what a click toggles;
/// `children` is populated only when the node is expanded.
#[derive(Debug, Clone, PartialEq)]
pub struct VisibleNode {
    pub key: String,
    pub label: String,
    pub kind: TreeKind,
    pub plan_id: Option<String>,
    pub state: NodeState,
    pub expanded: bool,
    pub expandable: bool,
    pub slice_count: usize,
    pub children: Vec<VisibleNode>,
}

impl VisibleNode {
    fn new(key: String, label: String, kind: TreeKind) -> Self {
        Self {
            key,
            label,
            kind,
            plan_id: None,
            state: NodeState::Pending,
            expanded: false,
            expandable: false,
            slice_count: 0,
            children: Vec::new(),
        }
    }
}

fn short_label(text: &str) -> String {
    let text = text.trim_end_matches(".md");
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 46 {
        collapse_plan_prefix(&collapsed)
    } else {
        let truncated: String = collapsed.chars().take(45).collect();
        format!("{}…", collapse_plan_prefix(&truncated))
    }
}

fn collapse_plan_prefix(text: &str) -> String {
    text.trim_start_matches("PLAN_OF_ACTION-")
        .trim_start_matches("plan-of-action-")
        .to_string()
}

fn plan_label(plan: &CategorizedPlanRow) -> String {
    short_label(&plan.name)
}

/// Case-insensitive substring match over the fields the wheel leaf carries:
/// `name`, `id`, `status`, `current_node`, and `summary`. An empty query
/// matches everything (current behavior).
fn plan_matches_query(plan: &CategorizedPlanRow, query: &str) -> bool {
    let query = query.to_lowercase();
    if query.is_empty() {
        return true;
    }
    [
        plan.name.as_str(),
        plan.id.as_str(),
        plan.status.as_deref().unwrap_or(""),
        plan.current_node.as_deref().unwrap_or(""),
        plan.summary.as_deref().unwrap_or(""),
    ]
    .iter()
    .any(|haystack| haystack.to_lowercase().contains(query.as_str()))
}

/// The dashboard's in-progress view: only plans that are actually in flight,
/// optionally narrowed by the search query, ordered by name. The full plan list
/// is the tree's job, so a never-started backlog plan is not selected here.
fn in_progress_plans(plans: &[CategorizedPlanRow], query: &str) -> Vec<CategorizedPlanRow> {
    let mut selected: Vec<CategorizedPlanRow> = plans
        .iter()
        .filter(|plan| plan.is_in_flight() && plan_matches_query(plan, query))
        .cloned()
        .collect();
    selected.sort_by(|a, b| a.name.cmp(&b.name));
    selected
}

fn plan_state(plan: &CategorizedPlanRow, fleet: Option<&FleetPlanRow>) -> NodeState {
    if plan.lifecycle() == Lifecycle::History {
        return NodeState::Done;
    }
    let Some(fleet) = fleet else {
        return NodeState::Pending;
    };
    if fleet.blocked_reason.is_some() {
        return NodeState::Blocked;
    }
    if fleet.active_node.is_some() {
        return NodeState::Moving;
    }
    if fleet.current_node.as_deref() == Some("complete") {
        return NodeState::Done;
    }
    NodeState::Pending
}

fn slices_for<'a>(parents: &'a [PlanParentRow], plan_id: &str) -> Vec<&'a str> {
    parents
        .iter()
        .filter(|parent| parent.parent_id == plan_id)
        .map(|parent| parent.plan_id.as_str())
        .collect()
}

/// Map a plan's `repo` to its project facet: the tree key and the human label.
/// The two known repos get named facets; anything else falls into one "Other"
/// facet so an unrecognized or missing repo never spawns a root per typo.
fn project_facet(repo: Option<&str>) -> (String, String) {
    match repo {
        Some("zed") => ("project:zed".to_string(), "Fork (zed)".to_string()),
        Some("zed-debugger-demo") => (
            "project:zed-debugger-demo".to_string(),
            "Harness (zed-debugger-demo)".to_string(),
        ),
        _ => ("project:other".to_string(), "Other".to_string()),
    }
}

/// Build the visible wheel tree from the taxonomy, assignments, parent links
/// and expansion state. Pure so the disclosure rules are testable.
pub fn build_visible_tree(
    categories: &[CategoryRow],
    plans: &[CategorizedPlanRow],
    parents: &[PlanParentRow],
    fleet: &HashMap<String, FleetPlanRow>,
    expanded: &HashSet<String>,
    history_visible: bool,
) -> VisibleNode {
    let plan_by_id: HashMap<&str, &CategorizedPlanRow> =
        plans.iter().map(|plan| (plan.id.as_str(), plan)).collect();

    // Group plans into project facets (fork vs harness, and anything else),
    // ordered by label so the tree is stable across reloads.
    let mut project_groups: HashMap<String, (String, Vec<&CategorizedPlanRow>)> = HashMap::new();
    for plan in plans {
        let (key, label) = project_facet(plan.repo.as_deref());
        project_groups
            .entry(key)
            .or_insert_with(|| (label, Vec::new()))
            .1
            .push(plan);
    }
    let mut projects: Vec<(String, String, Vec<&CategorizedPlanRow>)> = project_groups
        .into_iter()
        .map(|(key, (label, plans))| (key, label, plans))
        .collect();
    projects.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

    let mut root_children = Vec::new();
    for (project_key, project_label, project_plans) in projects {
        let live: Vec<&CategorizedPlanRow> = project_plans
            .iter()
            .filter(|plan| plan.lifecycle() == Lifecycle::Live)
            .copied()
            .collect();
        let history: Vec<&CategorizedPlanRow> = project_plans
            .iter()
            .filter(|plan| plan.lifecycle() == Lifecycle::History)
            .copied()
            .collect();

        let mut project_children = build_category_children(
            categories,
            &live,
            parents,
            &plan_by_id,
            fleet,
            expanded,
            &project_key,
        );
        if history_visible {
            if let Some(history_node) = build_history_node(&history, expanded, &project_key) {
                project_children.push(history_node);
            }
        }

        let project_expanded = expanded.contains(&project_key);
        let mut node = VisibleNode::new(
            project_key,
            format!("{project_label} · {}", project_plans.len()),
            TreeKind::Project,
        );
        node.expandable = !project_children.is_empty();
        node.expanded = project_expanded;
        node.children = if project_expanded {
            project_children
        } else {
            Vec::new()
        };
        root_children.push(node);
    }

    let mut root = VisibleNode::new("root".to_string(), "Plans".to_string(), TreeKind::Root);
    let root_expanded = expanded.contains("root");
    root.expandable = true;
    root.expanded = root_expanded;
    root.children = if root_expanded {
        root_children
    } else {
        Vec::new()
    };
    root
}

/// Build the category -> subcategory -> plan subtree for one project's live plans.
/// Every node key is prefixed with the project key so a category that spans
/// projects never collides on the global key.
fn build_category_children(
    categories: &[CategoryRow],
    live: &[&CategorizedPlanRow],
    parents: &[PlanParentRow],
    plan_by_id: &HashMap<&str, &CategorizedPlanRow>,
    fleet: &HashMap<String, FleetPlanRow>,
    expanded: &HashSet<String>,
    prefix: &str,
) -> Vec<VisibleNode> {
    let mut top_categories: Vec<&CategoryRow> = categories
        .iter()
        .filter(|category| category.parent_id.is_none())
        .collect();
    top_categories.sort_by_key(|category| (category.rank, category.name.clone()));

    let mut root_children = Vec::new();
    for category in top_categories {
        let mut subs: Vec<&CategoryRow> = categories
            .iter()
            .filter(|sub| sub.parent_id.as_deref() == Some(category.id.as_str()))
            .collect();
        subs.sort_by_key(|sub| (sub.rank, sub.name.clone()));

        let mut cat_children = Vec::new();
        let mut category_live_count = 0;
        for sub in subs {
            let mut members: Vec<&CategorizedPlanRow> = live
                .iter()
                .filter(|plan| plan.category_id.as_deref() == Some(sub.id.as_str()))
                .copied()
                .collect();
            members.sort_by(|a, b| a.name.cmp(&b.name));
            category_live_count += members.len();

            let mut sub_children = Vec::new();
            for plan in members {
                let slices = slices_for(parents, &plan.id);
                let plan_key = format!("{prefix}/plan:{}", plan.id);
                let plan_expanded = expanded.contains(&plan_key);
                let mut children = Vec::new();
                if plan_expanded && !slices.is_empty() {
                    let group_key = format!("{prefix}/slices:{}", plan.id);
                    let group_expanded = expanded.contains(&group_key);
                    let mut slice_children = Vec::new();
                    if group_expanded {
                        for slice_id in &slices {
                            if let Some(slice) = plan_by_id.get(slice_id) {
                                let mut node = VisibleNode::new(
                                    format!("{prefix}/slice:{slice_id}"),
                                    plan_label(slice),
                                    TreeKind::Slice,
                                );
                                node.plan_id = Some((*slice_id).to_string());
                                node.state = plan_state(slice, fleet.get(*slice_id));
                                slice_children.push(node);
                            }
                        }
                    }
                    let mut group = VisibleNode::new(
                        group_key,
                        format!("slices ({})", slices.len()),
                        TreeKind::SliceGroup,
                    );
                    group.plan_id = Some(plan.id.clone());
                    group.expandable = !slice_children.is_empty();
                    group.expanded = group_expanded;
                    group.slice_count = slices.len();
                    group.children = slice_children;
                    children.push(group);
                }

                let mut node = VisibleNode::new(plan_key, plan_label(plan), TreeKind::Plan);
                node.plan_id = Some(plan.id.clone());
                node.state = plan_state(plan, fleet.get(plan.id.as_str()));
                node.expandable = !slices.is_empty();
                node.expanded = plan_expanded;
                node.slice_count = slices.len();
                node.children = if plan_expanded { children } else { Vec::new() };
                sub_children.push(node);
            }

            let sub_key = format!("{prefix}/sub:{}", sub.id);
            let sub_expanded = expanded.contains(&sub_key);
            let mut node = VisibleNode::new(
                sub_key,
                format!("{} · {}", sub.name, sub_children.len()),
                TreeKind::Subcategory,
            );
            node.expandable = !sub_children.is_empty();
            node.expanded = sub_expanded;
            node.children = if sub_expanded {
                sub_children
            } else {
                Vec::new()
            };
            cat_children.push(node);
        }

        let cat_key = format!("{prefix}/cat:{}", category.id);
        let cat_expanded = expanded.contains(&cat_key);
        let mut node = VisibleNode::new(
            cat_key,
            format!("{} · {}", category.name, category_live_count),
            TreeKind::Category,
        );
        node.expandable = !cat_children.is_empty();
        node.expanded = cat_expanded;
        node.children = if cat_expanded {
            cat_children
        } else {
            Vec::new()
        };
        root_children.push(node);
    }
    root_children
}

/// Build one project's history subtree, if it has any history plans.
fn build_history_node(
    history: &[&CategorizedPlanRow],
    expanded: &HashSet<String>,
    prefix: &str,
) -> Option<VisibleNode> {
    if history.is_empty() {
        return None;
    }
    let key = format!("{prefix}/history");
    let is_expanded = expanded.contains(&key);
    let mut history_nodes: Vec<VisibleNode> = history
        .iter()
        .map(|plan| {
            let mut node = VisibleNode::new(
                format!("{prefix}/hist:{}", plan.id),
                plan_label(plan),
                TreeKind::Plan,
            );
            node.plan_id = Some(plan.id.clone());
            node.state = NodeState::Done;
            node
        })
        .collect();
    history_nodes.sort_by(|a, b| a.label.cmp(&b.label));
    let mut node = VisibleNode::new(
        key,
        format!("History · {}", history_nodes.len()),
        TreeKind::History,
    );
    node.state = NodeState::Done;
    node.expandable = true;
    node.expanded = is_expanded;
    node.children = if is_expanded {
        history_nodes
    } else {
        Vec::new()
    };
    Some(node)
}

/// Strip directories and plan-file suffixes from a thread's `plan_path` and
/// normalize it to the store's plan id, so a graph-tool tag and a plan-page tag
/// match the same plan.
fn plan_markdown_path(progress_path: &str) -> Option<PathBuf> {
    let path = Path::new(progress_path);
    let file = path.file_name()?.to_str()?;
    let stem = file
        .strip_suffix(".progress.json")
        .or_else(|| file.strip_suffix(".progress"))
        .or_else(|| file.strip_suffix(".json"))?;
    Some(path.with_file_name(format!("{stem}.md")))
}

/// The `plans/` bank folders a plan markdown file can live in, searched in
/// this order so a live plan resolves to its in-progress file first.
const PLAN_BANK_FOLDERS: [&str; 4] = [
    "in-progress-plans",
    "initial-plans",
    "completed-plans",
    "rejected-plans",
];

fn plan_markdown_file_name(name: &str) -> String {
    if name.ends_with(".md") {
        name.to_string()
    } else {
        format!("{name}.md")
    }
}

fn plan_markdown_candidates(file_name: &str) -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(PLAN_BANK_FOLDERS.len() + 1);
    for folder in PLAN_BANK_FOLDERS {
        candidates.push(PathBuf::from("plans").join(folder).join(file_name));
    }
    candidates.push(PathBuf::from("plans").join(file_name));
    candidates
}

fn markdown_path_from_progress_path(progress_path: &str) -> PathBuf {
    let markdown_path = if progress_path.ends_with(".md") {
        PathBuf::from(progress_path)
    } else {
        plan_markdown_path(progress_path).unwrap_or_else(|| PathBuf::from(progress_path))
    };
    // The graph tool records paths with a `~` prefix (unexpanded); expand it
    // before opening, since `open_abs_path` does not expand `~`.
    match markdown_path.to_string_lossy().strip_prefix("~/") {
        Some(rest) => paths::home_dir().join(rest),
        None => markdown_path,
    }
}

/// Derive the markdown sibling of a recorded `progress.json` path, but only
/// when that file exists: the store keeps the path recorded when the plan was
/// first driven, so moving the plan between `plans/` banks leaves it stale.
fn recorded_markdown_path(progress_path: &str) -> Option<PathBuf> {
    let markdown_path = markdown_path_from_progress_path(progress_path);
    markdown_path.is_file().then_some(markdown_path)
}

/// Resolve a plan's markdown file path for `RevealPlan` (plain click). Prefers
/// the graph tool's recorded `progress.json` path (deriving its sibling `.md`)
/// when that file exists; when the recorded path is missing or stale (the plan
/// moved between `plans/` banks), or a plan the graph tool has not yet driven
/// has no `progress.json` on record, fall back to locating `<name>.md` under a
/// visible worktree's `plans/` bank.
fn resolve_plan_markdown_path(
    store: &PlanStore,
    workspace: &Workspace,
    plan_id: &str,
    cx: &App,
) -> Option<PathBuf> {
    if let Ok(Some(path)) = store.plan_path(plan_id) {
        if let Some(markdown_path) = recorded_markdown_path(&path) {
            return Some(markdown_path);
        }
    }

    let file_name = plan_markdown_file_name(&store.plan(plan_id).ok().flatten()?.name);
    let project = workspace.project().read(cx);
    for candidate in plan_markdown_candidates(&file_name) {
        if let Some(project_path) = project.find_project_path(&candidate, cx) {
            return project.absolute_path(&project_path, cx);
        }
    }
    None
}

/// Open a plan's markdown file in the editor (the file-explorer "select the
/// plan" view) so a plain click on a plan deep link lands on the raw plan rather
/// than the structured graph.
fn reveal_plan_file(
    workspace: &mut Workspace,
    plan_id: &str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let store = PlanGraph::open_store();
    let Some(markdown_path) = resolve_plan_markdown_path(&store, workspace, plan_id, cx) else {
        return;
    };
    let project = workspace.project().clone();
    let entry_id = project.update(cx, |project, cx| {
        let project_path = project.find_project_path(&markdown_path, cx)?;
        project
            .entry_for_path(&project_path, cx)
            .map(|entry| entry.id)
    });
    workspace
        .open_abs_path(
            markdown_path,
            workspace::OpenOptions {
                focus: Some(true),
                ..Default::default()
            },
            window,
            cx,
        )
        .detach_and_log_err(cx);
    if let Some(entry_id) = entry_id {
        project.update(cx, |_, cx| {
            cx.emit(project::Event::RevealInProjectPanel(entry_id));
        });
    }
}

pub fn plan_id_from_path(path: &str) -> String {
    let name = path
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or(path);
    let mut stem = name;
    for suffix in [".json", ".progress", ".md"] {
        stem = stem.strip_suffix(suffix).unwrap_or(stem);
    }
    stem.to_ascii_lowercase().replace('_', "-")
}

/// The queue holder key for a driver thread: the same hyphenated id the
/// sidebar thread metadata stores, so the queue row and the thread agree on
/// which driver owns the plan.
fn driver_holder_key(thread_id: agent_ui::ThreadId) -> String {
    thread_id.to_key_string()
}

/// The total concurrency budget a fan-out uses when the caller does not pass
/// one: the first positive `queue_budget` in queue order (the composer's
/// persisted budget), or the composer's default budget (`2`) when no queued
/// row sets one.
fn fanout_budget(entries: &[plan_store::QueueEntry]) -> i64 {
    entries
        .iter()
        .filter_map(|entry| entry.budget)
        .find(|budget| *budget > 0)
        .unwrap_or(plan_store::DEFAULT_QUEUE_CONCURRENCY_BUDGET)
}

/// Reveal a plan in the tree by expanding the `root` to category to subcategory
/// path that leads to it (or, for a slice, its parent plan's `slices` group).
fn expand_path_to_plan(
    expanded: &mut HashSet<String>,
    categories: &[CategoryRow],
    plans: &[CategorizedPlanRow],
    parents: &[PlanParentRow],
    plan_id: &str,
) {
    expanded.insert("root".to_string());
    let Some(plan) = plans.iter().find(|plan| plan.id == plan_id) else {
        return;
    };

    let (prefix, _) = project_facet(plan.repo.as_deref());
    expanded.insert(prefix.clone());

    let mut category_id = plan.category_id.clone();
    if category_id.is_none() {
        if let Some(parent) = parents.iter().find(|parent| parent.plan_id == plan_id) {
            expanded.insert(format!("{prefix}/plan:{}", parent.parent_id));
            expanded.insert(format!("{prefix}/slices:{}", parent.parent_id));
            category_id = plans
                .iter()
                .find(|plan| plan.id == parent.parent_id)
                .and_then(|plan| plan.category_id.clone());
        }
    }

    while let Some(id) = category_id {
        let Some(category) = categories.iter().find(|category| category.id == id) else {
            break;
        };
        let key = if category.parent_id.is_none() {
            format!("{prefix}/cat:{}", category.id)
        } else {
            format!("{prefix}/sub:{}", category.id)
        };
        expanded.insert(key);
        category_id = category.parent_id.clone();
    }
}

fn toggle(expanded: &mut HashSet<String>, key: &str) {
    if !expanded.remove(key) {
        expanded.insert(key.to_string());
    }
}

// ---------------------------------------------------------------------------
// The Item
// ---------------------------------------------------------------------------

struct RelationChip {
    id: String,
    label: String,
    incoming: bool,
}

struct PageData {
    id: String,
    name: String,
    repo: Option<String>,
    stage: Option<String>,
    status: Option<String>,
    current_node: Option<String>,
    path: Option<String>,
    lifecycle: Lifecycle,
    summary: Option<String>,
    detail: Option<String>,
    decision: Decision,
    related: Vec<RelationChip>,
    blocking: Vec<RelationChip>,
    slices: Vec<RelationChip>,
    dev_flow: Vec<DevFlowNode>,
    debugger_scoped: bool,
    /// This plan's composer-queue row when it is queued (none otherwise).
    queue: Option<plan_store::QueueEntry>,
}

/// The plan navigation `Item` (main editor area, not a bottom `Panel`).
pub struct PlanGraph {
    focus_handle: FocusHandle,
    workspace: WeakEntity<Workspace>,
    fs: Arc<dyn Fs>,
    project: Entity<Project>,
    search_editor: Entity<Editor>,
    categories: Vec<CategoryRow>,
    plans: Vec<CategorizedPlanRow>,
    parents: Vec<PlanParentRow>,
    fleet: HashMap<String, FleetPlanRow>,
    edges: Vec<EdgeRow>,
    expanded: HashSet<String>,
    history_visible: bool,
    page_stack: Vec<String>,
    page: Option<PageData>,
    not_found_plan: Option<String>,
    conversation_view: Option<Entity<agent_ui::ConversationView>>,
    coordinator_view: Option<Entity<agent_ui::ConversationView>>,
    driver_started: bool,
    /// The composer queue, refreshed alongside the queue readout and fan-out
    /// control so the page shows the owning driver per plan.
    queue: Vec<plan_store::QueueEntry>,
    threads: Vec<agent::DbThreadMetadata>,
    amendments: Vec<AmendmentRow>,
}

impl PlanGraph {
    fn new(
        workspace: WeakEntity<Workspace>,
        fs: Arc<dyn Fs>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search plans…", window, cx);
            editor
        });
        cx.subscribe(&search_editor, |_this: &mut Self, _editor, event, cx| {
            if let editor::EditorEvent::BufferEdited = event {
                cx.notify();
            }
        })
        .detach();

        let mut graph = Self {
            focus_handle: cx.focus_handle(),
            workspace,
            fs,
            project,
            search_editor,
            categories: Vec::new(),
            plans: Vec::new(),
            parents: Vec::new(),
            fleet: HashMap::new(),
            edges: Vec::new(),
            expanded: HashSet::new(),
            history_visible: false,
            page_stack: Vec::new(),
            page: None,
            not_found_plan: None,
            conversation_view: None,
            coordinator_view: None,
            driver_started: false,
            queue: Vec::new(),
            threads: Vec::new(),
            amendments: Vec::new(),
        };
        // Keep this plan's thread history current: a chat turn creates or
        // updates a thread whose plan_path links it here, and the thread store
        // reloads (and notifies) after each save.
        let thread_store = agent::ThreadStore::global(cx);
        cx.observe(&thread_store, |this, _store, cx| {
            if this.page.is_some() {
                this.refresh_threads(cx);
                cx.notify();
            }
        })
        .detach();
        graph.refresh();
        graph.ensure_coordinator_view(None, window, cx);
        graph
    }

    fn open_store() -> PlanStore {
        PlanStore::open_default()
            .or_else(|_| PlanStore::open_in_memory())
            .expect("plan store (on-disk or in-memory)")
    }

    fn refresh(&mut self) {
        let store = Self::open_store();
        self.categories = store.categories().unwrap_or_else(|error| {
            log::error!("[GRAPH] failed to read categories: {error:#}");
            Vec::new()
        });
        self.plans = store.categorized_plans().unwrap_or_else(|error| {
            log::error!("[GRAPH] failed to read categorized plans: {error:#}");
            Vec::new()
        });
        self.parents = store.plan_parents().unwrap_or_else(|error| {
            log::error!("[GRAPH] failed to read plan parents: {error:#}");
            Vec::new()
        });
        self.edges = store.edges().unwrap_or_else(|error| {
            log::error!("[GRAPH] failed to read edges: {error:#}");
            Vec::new()
        });
        self.fleet = store
            .fleet_plans()
            .unwrap_or_else(|error| {
                log::error!("[GRAPH] failed to read fleet plans: {error:#}");
                Vec::new()
            })
            .into_iter()
            .map(|plan| (plan.id.clone(), plan))
            .collect();
        self.queue = store.queue_entries().unwrap_or_else(|error| {
            log::error!("[GRAPH] failed to read composer queue: {error:#}");
            Vec::new()
        });
    }

    fn search_query(&self, cx: &App) -> String {
        self.search_editor.read(cx).text(cx).trim().to_lowercase()
    }

    fn filtered_plans(&self, query: &str) -> Vec<CategorizedPlanRow> {
        self.plans
            .iter()
            .filter(|plan| plan_matches_query(plan, query))
            .cloned()
            .collect()
    }

    fn visible_tree_from(&self, plans: &[CategorizedPlanRow]) -> VisibleNode {
        build_visible_tree(
            &self.categories,
            plans,
            &self.parents,
            &self.fleet,
            &self.expanded,
            self.history_visible,
        )
    }

    fn plan_display(&self, plan_id: &str) -> String {
        self.plans
            .iter()
            .find(|plan| plan.id == plan_id)
            .map(plan_label)
            .unwrap_or_else(|| short_label(plan_id))
    }

    fn open_plan(&mut self, plan_id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate_to_plan(&plan_id, window, cx);
    }

    fn navigate_to_plan(&mut self, plan_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        expand_path_to_plan(
            &mut self.expanded,
            &self.categories,
            &self.plans,
            &self.parents,
            plan_id,
        );
        self.page_stack.push(plan_id.to_string());
        self.load_page(plan_id);
        self.refresh_threads(cx);
        self.refresh_queue();
        self.refresh_amendments();
        self.conversation_view = None;
        self.driver_started = false;
        self.ensure_conversation_view(None, false, None, window, cx);
        cx.notify();
    }

    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.page_stack.pop();
        match self.page_stack.last().cloned() {
            Some(plan_id) => {
                self.load_page(&plan_id);
                self.refresh_threads(cx);
                self.refresh_queue();
                self.refresh_amendments();
                self.conversation_view = None;
                self.driver_started = false;
                self.ensure_conversation_view(None, false, None, window, cx);
            }
            None => {
                self.page = None;
                self.not_found_plan = None;
                self.conversation_view = None;
                self.driver_started = false;
            }
        }
        cx.notify();
    }

    fn close_page(&mut self, cx: &mut Context<Self>) {
        if self.page_stack.is_empty() {
            return;
        }
        self.page_stack.clear();
        self.page = None;
        self.not_found_plan = None;
        self.conversation_view = None;
        self.driver_started = false;
        cx.notify();
    }

    fn load_page(&mut self, plan_id: &str) {
        let store = Self::open_store();
        let Some(plan) = self.plans.iter().find(|plan| plan.id == plan_id).cloned() else {
            self.page = None;
            self.not_found_plan = Some(plan_id.to_string());
            return;
        };
        self.not_found_plan = None;

        let mut related = Vec::new();
        let mut blocking = Vec::new();
        for edge in &self.edges {
            let (other, incoming) = if edge.from_plan == plan_id {
                (&edge.to_plan, false)
            } else if edge.to_plan == plan_id {
                (&edge.from_plan, true)
            } else {
                continue;
            };
            let chip = RelationChip {
                id: other.clone(),
                label: self.plan_display(other),
                incoming,
            };
            match edge.kind.as_str() {
                "blocked_by" => blocking.push(chip),
                "related" => related.push(chip),
                _ => {}
            }
        }
        related.sort_by(|a, b| a.label.cmp(&b.label));
        blocking.sort_by(|a, b| a.label.cmp(&b.label));

        let slices = self
            .parents
            .iter()
            .filter(|parent| parent.parent_id == plan_id)
            .map(|parent| RelationChip {
                id: parent.plan_id.clone(),
                label: self.plan_display(&parent.plan_id),
                incoming: false,
            })
            .collect();

        let done = store.done_nodes(plan_id).unwrap_or_default();
        let evidence = store.evidence_for(plan_id).unwrap_or_default();
        self.page = Some(PageData {
            id: plan.id.clone(),
            name: plan.name.clone(),
            repo: plan.repo.clone(),
            stage: plan.stage.clone(),
            status: plan.status.clone(),
            current_node: plan.current_node.clone(),
            path: store.plan_path(plan_id).unwrap_or(None),
            lifecycle: plan.lifecycle(),
            summary: plan.summary.clone(),
            detail: plan.detail,
            decision: project_decision(&store, plan_id),
            related,
            blocking,
            slices,
            dev_flow: dev_flow_from_rows(&done, evidence),
            debugger_scoped: store.debugger_scoped(plan_id).unwrap_or(false),
            queue: store.queue_entry(plan_id).unwrap_or(None),
        });
    }

    fn current_plan_id(&self) -> Option<String> {
        self.page.as_ref().map(|page| page.id.clone())
    }

    fn refresh_threads(&mut self, cx: &mut Context<Self>) {
        // A thread's plan identity is the normalized store plan id, so match
        // on `page.id` rather than the recorded `progress.json` path.
        let Some(plan_id) = self.page.as_ref().map(|page| page.id.clone()) else {
            self.threads.clear();
            return;
        };
        let thread_store = agent::ThreadStore::global(cx);
        self.threads = thread_store
            .read(cx)
            .entries()
            .filter(|thread| thread.plan_path == Some(plan_id.clone()))
            .collect();
    }

    /// The composer queue: queued/running/paused plans in `queue_rank` order,
    /// read from the store so the fan-out control and its readout reflect the
    /// persisted queue rather than an in-memory map.
    fn refresh_queue(&mut self) {
        self.queue = Self::open_store().queue_entries().unwrap_or_else(|error| {
            log::error!("[GRAPH] failed to read composer queue: {error:#}");
            Vec::new()
        });
    }

    fn refresh_amendments(&mut self) {
        let Some(plan_id) = self.current_plan_id() else {
            self.amendments.clear();
            return;
        };
        let store = Self::open_store();
        self.amendments = store
            .amendments(&plan_id)
            .unwrap_or_else(|error| {
                log::error!("[GRAPH] failed to read amendments: {error:#}");
                Vec::new()
            })
            .into_iter()
            .filter(|amendment| amendment.status == "pending")
            .collect();
    }

    fn accept_amendment(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(progress_path) = self.page.as_ref().and_then(|page| page.path.clone()) else {
            return;
        };
        let Some(markdown_path) = plan_markdown_path(&progress_path) else {
            return;
        };
        let Some(amendment) = self.amendments.iter().find(|a| a.id == id).cloned() else {
            return;
        };
        let applied = std::fs::read_to_string(&markdown_path)
            .ok()
            .filter(|content| content.contains(&amendment.old_text))
            .map(|content| {
                let updated = content.replacen(&amendment.old_text, &amendment.new_text, 1);
                std::fs::write(&markdown_path, updated).is_ok()
            })
            .unwrap_or(false);
        if applied {
            let store = Self::open_store();
            if let Err(error) = store.set_amendment_status(&id, "accepted") {
                log::error!("[GRAPH] failed to mark amendment accepted: {error:#}");
            }
        }
        self.refresh_amendments();
        cx.notify();
    }

    fn reject_amendment(&mut self, id: String, cx: &mut Context<Self>) {
        let store = Self::open_store();
        if let Err(error) = store.set_amendment_status(&id, "rejected") {
            log::error!("[GRAPH] failed to mark amendment rejected: {error:#}");
        }
        self.refresh_amendments();
        cx.notify();
    }

    fn ensure_conversation_view(
        &mut self,
        initial_content: Option<agent_ui::AgentInitialContent>,
        is_driver: bool,
        resume_session_id: Option<acp::SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.conversation_view.is_some() {
            return;
        }
        let Some(plan_id) = self.current_plan_id() else {
            return;
        };
        if self.workspace.upgrade().is_none() {
            return;
        }
        let fs = self.fs.clone();
        let project = self.project.clone();
        let thread_store = agent::ThreadStore::global(cx);
        let agent = agent_ui::Agent::NativeAgent;
        let server = agent.server(fs, thread_store.clone());
        let connection_store =
            cx.new(|cx| agent_ui::AgentConnectionStore::new(project.clone(), cx));
        let workspace_handle = self.workspace.clone();
        let conversation_view = cx.new(|cx| {
            agent_ui::ConversationView::new(
                server,
                connection_store,
                agent,
                resume_session_id,
                None,
                None,
                None,
                initial_content,
                workspace_handle,
                project,
                Some(thread_store),
                agent_ui::AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        });

        // The native thread only exists once the connection establishes. Apply
        // the plan link (and the driver marker) on the first update that exposes
        // it, so this embedded thread is plan-scoped and resumable.
        let plan_path = self
            .page
            .as_ref()
            .and_then(|page| page.path.clone())
            .or_else(|| Some(plan_id.clone()));
        let applied = Cell::new(false);
        cx.observe(&conversation_view, move |_this, view, cx| {
            if applied.get() {
                return;
            }
            let Some(native_thread) = view.read(cx).as_native_thread(cx) else {
                return;
            };
            native_thread.update(cx, |thread, cx| {
                thread.set_plan_path(plan_path.clone(), cx);
                if is_driver {
                    thread.set_driver(true, cx);
                }
            });
            // Mirror the plan link (and driver marker) into the sidebar metadata
            // store now, so the plan badge and sidebar row exist without waiting
            // for a later conversation event (which may race thread creation).
            let thread_id = view.read(cx).parent_id();
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                if let Some(metadata) = store.entry(thread_id) {
                    store.save(
                        ThreadMetadata {
                            plan_path: plan_path.clone(),
                            driver: is_driver,
                            ..metadata.clone()
                        },
                        cx,
                    );
                }
            });
            applied.set(true);
        })
        .detach();

        // Re-project the decision whenever the thread turns, so the page's node
        // and spend stay current without reopening the page.
        cx.observe(&conversation_view, |this, _view, cx| {
            this.refresh_decision(cx);
        })
        .detach();

        self.conversation_view = Some(conversation_view);
    }

    fn open_thread_in_chat(
        &mut self,
        session_id: acp::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.conversation_view = None;
        self.driver_started = false;
        self.ensure_conversation_view(None, false, Some(session_id), window, cx);
        cx.notify();
    }

    fn new_thread_in_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.conversation_view = None;
        self.driver_started = false;
        self.ensure_conversation_view(None, false, None, window, cx);
        cx.notify();
    }

    fn start_driver(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(plan_id) = self.current_plan_id() else {
            return;
        };
        let brief = Self::driver_brief(&plan_id);
        self.conversation_view = None;
        self.driver_started = true;
        self.ensure_conversation_view(
            Some(agent_ui::AgentInitialContent::ContentBlock {
                blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(brief))],
                auto_submit: true,
            }),
            true,
            None,
            window,
            cx,
        );
        cx.notify();
    }

    /// Start one driver thread per queued plan, up to the composer's concurrency
    /// budget, and record each driver as its plan's queue holder.
    ///
    /// This is the N-plan version of `start_driver`: the selection comes from
    /// `PlanStore::queue_entries()` in `queue_rank` order (capped by the total
    /// concurrency budget, `total_budget` or the composer's persisted
    /// `queue_budget`, default 2), each plan gets the same `driver_brief` seed
    /// auto-submitted, and its queue row is marked `running` with the
    /// newly-created driver thread as holder. The driver thread itself runs the
    /// existing `plan-driver` loop through the graph tool; no new driver loop is
    /// introduced here.
    fn fan_out_drivers(
        &mut self,
        total_budget: Option<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = Self::open_store();
        let entries = store.queue_entries().unwrap_or_else(|error| {
            log::error!("[GRAPH] failed to read composer queue: {error:#}");
            Vec::new()
        });
        let budget = total_budget.unwrap_or_else(|| fanout_budget(&entries));
        let selected = plan_store::select_queued_for_fanout(&entries, budget);
        if selected.is_empty() {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            log::error!("[GRAPH] cannot fan out drivers: workspace is no longer available");
            return;
        };
        for entry in selected {
            match Self::start_driver_thread(&workspace, &entry.plan_id, window, cx) {
                Ok(driver_id) => {
                    log::debug!(
                        "[GRAPH] started driver thread {driver_id:?} for queued plan `{}`",
                        entry.plan_id
                    );
                }
                Err(error) => {
                    log::error!(
                        "[GRAPH] failed to start driver thread for `{}`: {error:#}",
                        entry.plan_id
                    );
                }
            }
        }
        self.refresh_queue();
        cx.notify();
    }

    /// Spawn one driver thread for a queued plan: the same `driver_brief` the
    /// single-plan `start_driver` seeds, the plan linked so `graph`/`switch_role`
    /// know which plan the thread drives, then record the thread as the plan's
    /// queue holder so the queue row and the driver agree.
    fn start_driver_thread(
        workspace: &Entity<Workspace>,
        plan_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<agent_ui::ThreadId, String> {
        let brief = Self::driver_brief(plan_id);
        let panel = workspace
            .read(cx)
            .panel::<agent_ui::AgentPanel>(cx)
            .ok_or_else(|| "workspace has no agent panel".to_string())?;
        let driver_id = panel.update(cx, |panel, cx| {
            panel.create_thread_with_options(
                agent_ui::CreateThreadOptions {
                    title: Some(format!("Driver: {plan_id}").into()),
                    initial_content: Some(agent_ui::AgentInitialContent::ContentBlock {
                        blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(brief))],
                        auto_submit: true,
                    }),
                    agent: Some(agent_ui::Agent::NativeAgent),
                    focus: false,
                    plan_path: Some(plan_id.to_string()),
                    driver: true,
                    ..agent_ui::CreateThreadOptions::default()
                },
                agent_ui::AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        });
        Self::open_store()
            .mark_queue_running(plan_id, &driver_holder_key(driver_id))
            .map_err(|error| format!("{error:#}"))?;
        Ok(driver_id)
    }

    fn driver_brief(plan_id: &str) -> String {
        format!(
            "You are the driver thread for plan `{plan_id}`. Drive its dev-flow to \
             acceptance-ready by orchestrating, not doing: use the `graph` tool to \
             `coordinate` before each step, and for each agent-run node (`plan`, \
             `claim`/`fork`, `implement`, `accept`) delegate the work to a role-scoped \
             sub-agent via `spawn_agent` — set the sub-agent's `tools` to the role's \
             allowlist, put the full task in the message, and wait for its final message, \
             which is the node's artifact. Validate the artifact, then `advance` the gate. \
             Run `verify` and `compile` yourself on the compiler VM; do not spawn a \
             sub-agent for them. `merge`, `release`, and `complete` are human gates — \
             stop and ask, never advance past them. If the plan itself is wrong (a \
             missing step, a wrong acceptance criterion, a bad re-slice), propose the \
             amendment as an edit-file diff the operator accepts — never rewrite or \
             complete the plan unilaterally. When you stop, report the plan's current \
             node and spend."
        )
    }

    fn refresh_decision(&mut self, cx: &mut Context<Self>) {
        let Some(plan_id) = self.current_plan_id() else {
            return;
        };
        let store = Self::open_store();
        let decision = project_decision(&store, &plan_id);
        if let Some(page) = self.page.as_mut() {
            page.decision = decision;
        }
        cx.notify();
    }

    fn notify_human_gate(&mut self, node: String, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let (label, _action, _description) = human_gate_label(&node);
        let message = format!("{label} is a human gate — perform it via the normal tooling.");
        workspace.update(cx, |workspace, cx| {
            let toast = StatusToast::new(message, cx, |this, _cx| this.dismiss_button(true));
            workspace.toggle_status_toast(toast, cx);
        });
    }

    fn ensure_coordinator_view(
        &mut self,
        resume_session_id: Option<acp::SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.coordinator_view.is_some() {
            return;
        }
        if self.workspace.upgrade().is_none() {
            return;
        }
        let fs = self.fs.clone();
        let project = self.project.clone();
        let thread_store = agent::ThreadStore::global(cx);
        let agent = agent_ui::Agent::NativeAgent;
        let server = agent.server(fs, thread_store.clone());
        let connection_store =
            cx.new(|cx| agent_ui::AgentConnectionStore::new(project.clone(), cx));
        let workspace_handle = self.workspace.clone();
        let coordinator_view = cx.new(|cx| {
            agent_ui::ConversationView::new(
                server,
                connection_store,
                agent,
                resume_session_id,
                None,
                None,
                None,
                None,
                workspace_handle,
                project,
                Some(thread_store),
                agent_ui::AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        });

        // The coordinator is the plan-manager for the Plans namespace. Put it in
        // plan mode so the plan-manager skill loads (the driver, not the
        // coordinator, loads dev-flow), but never auto-submit a prompt — it stays
        // idle until the operator drives it.
        let applied = Cell::new(false);
        cx.observe(&coordinator_view, move |_this, view, cx| {
            if applied.get() {
                return;
            }
            let Some(native_thread) = view.read(cx).as_native_thread(cx) else {
                return;
            };
            native_thread.update(cx, |thread, cx| {
                thread.set_planning(true, cx);
            });
            applied.set(true);
        })
        .detach();

        self.coordinator_view = Some(coordinator_view);
    }

    fn new_coordinator_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.coordinator_view = None;
        self.ensure_coordinator_view(None, window, cx);
        cx.notify();
    }

    fn open_coordinator_thread(
        &mut self,
        session_id: acp::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.coordinator_view = None;
        self.ensure_coordinator_view(Some(session_id), window, cx);
        cx.notify();
    }

    fn coordinator_threads(&self, cx: &App) -> Vec<agent::DbThreadMetadata> {
        agent::ThreadStore::global(cx)
            .read(cx)
            .entries()
            .filter(|thread| thread.planning)
            .collect()
    }

    fn toggle_history(&mut self, cx: &mut Context<Self>) {
        self.history_visible = !self.history_visible;
        cx.notify();
    }

    fn deploy(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let existing = workspace.items_of_type::<PlanGraph>(cx).next();
        if let Some(existing) = existing {
            workspace.activate_item(&existing, true, true, window, cx);
            existing
        } else {
            let workspace_handle = cx.entity().downgrade();
            let fs = workspace.app_state().fs.clone();
            let project = workspace.project().clone();
            let item = cx.new(|cx| PlanGraph::new(workspace_handle, fs, project, window, cx));
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
            item
        }
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_2()
            .items_center()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Label::new(format!(
                    "Plans · {} live",
                    self.plans
                        .iter()
                        .filter(|plan| plan.lifecycle() == Lifecycle::Live)
                        .count()
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .child(div().w(px(240.0)).child(self.search_editor.clone()))
            .child(Button::new("tree-history", "History").on_click(
                cx.listener(|this: &mut PlanGraph, _: &ClickEvent, _, cx| this.toggle_history(cx)),
            ))
            .when(!self.queue.is_empty(), |this| {
                this.child(Button::new("composer-fan-out", "Fan out drivers").on_click(
                    cx.listener(|this: &mut PlanGraph, _: &ClickEvent, window, cx| {
                        this.fan_out_drivers(None, window, cx);
                    }),
                ))
            })
            .child(
                Label::new("click a branch to expand · click a plan to open it")
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
    }

    fn click_node(&mut self, node: &VisibleNode, window: &mut Window, cx: &mut Context<Self>) {
        match node.kind {
            TreeKind::Root => {
                // The Plans root is the dashboard's node: clicking it returns to the
                // dashboard (clearing any open plan page) and toggles the tree.
                self.close_page(cx);
                let expanding = !self.expanded.contains("root");
                if expanding {
                    self.expanded.insert("root".to_string());
                } else {
                    self.expanded.clear();
                }
            }
            TreeKind::Project
            | TreeKind::Category
            | TreeKind::Subcategory
            | TreeKind::History
            | TreeKind::SliceGroup => {
                toggle(&mut self.expanded, &node.key);
            }
            TreeKind::Plan => {
                if node.expandable {
                    toggle(&mut self.expanded, &node.key);
                } else if let Some(plan_id) = node.plan_id.clone() {
                    self.open_plan(plan_id, window, cx);
                    return;
                }
            }
            TreeKind::Slice => {
                if let Some(plan_id) = node.plan_id.clone() {
                    self.open_plan(plan_id, window, cx);
                    return;
                }
            }
        }
        cx.notify();
    }

    fn render_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let query = self.search_query(cx);
        let filtered = self.filtered_plans(&query);
        if !query.is_empty() && filtered.is_empty() {
            return v_flex()
                .id(ElementId::Name("plan-tree".into()))
                .flex_1()
                .p_4()
                .child(
                    Label::new(format!("No plans match “{query}”"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element();
        }
        let root = self.visible_tree_from(&filtered);
        v_flex()
            .id(ElementId::Name("plan-tree".into()))
            .flex_1()
            .overflow_y_scroll()
            .child(self.render_tree_row(&root, 0, cx))
            .into_any_element()
    }

    fn render_tree_row(
        &self,
        node: &VisibleNode,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = node.key.clone();
        let expandable = node.expandable;
        let state = node.state;
        let selected = self
            .page
            .as_ref()
            .map(|page| page.id.as_str())
            .is_some_and(|id| node.plan_id.as_deref() == Some(id));
        let glyph = node_shape(state);
        let glyph_color = node_color(state);

        let click_node = node.clone();
        let row = div()
            .id(ElementId::Name(format!("tree-node:{key}").into()))
            .pl(px((depth as f32 * 14.0) + 8.0))
            .pr_2()
            .py_1()
            .flex()
            .items_center()
            .gap_1()
            .cursor_pointer()
            .rounded_md()
            .when(selected, |this| {
                this.bg(cx.theme().colors().element_selected)
            })
            .hover(|this| this.bg(cx.theme().colors().element_hover))
            .on_click(
                cx.listener(move |this: &mut PlanGraph, _: &ClickEvent, window, cx| {
                    this.click_node(&click_node, window, cx);
                }),
            )
            .child(
                Label::new(if expandable {
                    if node.expanded { "▾" } else { "▸" }
                } else {
                    "·"
                })
                .size(LabelSize::XSmall)
                .color(Color::Muted),
            )
            .child(Label::new(glyph).size(LabelSize::XSmall).color(glyph_color))
            .child(Label::new(node.label.clone()).size(LabelSize::Small))
            .when(node.slice_count > 0, |this| {
                this.child(
                    Label::new(format!("slices ({})", node.slice_count))
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
            });

        if node.expanded && !node.children.is_empty() {
            v_flex()
                .child(row)
                .children(
                    node.children
                        .iter()
                        .map(|child| self.render_tree_row(child, depth + 1, cx)),
                )
                .into_any_element()
        } else {
            row.into_any_element()
        }
    }

    fn render_detail(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.page.is_some() {
            h_flex()
                .size_full()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_page(window, cx)),
                )
                .when_some(self.conversation_view.clone(), |this, view| {
                    this.child(
                        div()
                            .w(px(440.0))
                            .h_full()
                            .border_l_1()
                            .border_color(cx.theme().colors().border)
                            .child(view),
                    )
                })
                .into_any_element()
        } else if let Some(plan_id) = &self.not_found_plan {
            v_flex()
                .size_full()
                .p_8()
                .gap_2()
                .child(Label::new("Plan not found").size(LabelSize::Large))
                .child(
                    Label::new(format!(
                        "No plan matches “{plan_id}”. It may have been renamed, \
                         folded, or completed — check the tree on the left."
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .into_any_element()
        } else {
            h_flex()
                .size_full()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_dashboard(cx)),
                )
                .when_some(self.coordinator_view.clone(), |this, view| {
                    this.child(
                        v_flex()
                            .w(px(440.0))
                            .h_full()
                            .border_l_1()
                            .border_color(cx.theme().colors().border)
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .items_center()
                                    .px_3()
                                    .py_2()
                                    .border_b_1()
                                    .border_color(cx.theme().colors().border)
                                    .child(
                                        Label::new("Coordinator")
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        Button::new("coordinator-new-thread", "New thread")
                                            .style(ButtonStyle::Outlined)
                                            .label_size(LabelSize::Small)
                                            .start_icon(
                                                Icon::new(IconName::Plus).size(IconSize::Small),
                                            )
                                            .on_click(cx.listener(
                                                |this, _: &ClickEvent, window, cx| {
                                                    this.new_coordinator_thread(window, cx);
                                                },
                                            )),
                                    ),
                            )
                            .child(div().flex_1().min_h_0().child(view)),
                    )
                })
                .into_any_element()
        }
    }

    fn render_dashboard(&self, cx: &mut Context<Self>) -> AnyElement {
        let query = self.search_query(cx);
        let plans = in_progress_plans(&self.plans, &query);
        let count = plans.len();
        let coordinator_threads = self.coordinator_threads(cx);

        let body: AnyElement = if plans.is_empty() {
            let message = if query.is_empty() {
                "No plans are in progress right now.".to_string()
            } else {
                format!("No in-progress plans match “{query}”")
            };
            Label::new(message)
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element()
        } else {
            v_flex()
                .gap_2()
                .children(
                    plans
                        .into_iter()
                        .map(|plan| self.render_in_flight_card(&plan, cx)),
                )
                .into_any_element()
        };

        v_flex()
            .id(ElementId::Name("plans-dashboard".into()))
            .size_full()
            .min_w_0()
            .overflow_x_hidden()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .p_8()
                    .gap_6()
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(Label::new("In progress").size(LabelSize::Large))
                            .child(
                                Label::new(format!("{count} in flight"))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        Label::new(
                            "The plans being worked right now. Open one to drive it, \
                             or use the coordinator chat on the right. Every plan lives \
                             in the tree on the left.",
                        )
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    )
                    .child(body)
                    .child(section(
                        "Threads",
                        v_flex()
                            .gap_1()
                            .when(coordinator_threads.is_empty(), |this| {
                                this.child(
                                    Label::new("No coordinator threads yet.")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            })
                            .children(coordinator_threads.iter().map(|thread| {
                                let session_id = thread.id.clone();
                                h_flex()
                                    .id(ElementId::Name(
                                        format!("coordinator-thread:{}", thread.id).into(),
                                    ))
                                    .gap_2()
                                    .items_center()
                                    .cursor_pointer()
                                    .rounded_md()
                                    .hover(|this| this.bg(cx.theme().colors().element_hover))
                                    .on_click(cx.listener(
                                        move |this, _: &ClickEvent, window, cx| {
                                            this.open_coordinator_thread(
                                                session_id.clone(),
                                                window,
                                                cx,
                                            );
                                        },
                                    ))
                                    .child(Label::new(thread.title.clone()).size(LabelSize::Small))
                                    .into_any_element()
                            }))
                            .into_any_element(),
                    )),
            )
            .into_any_element()
    }

    fn render_in_flight_card(
        &self,
        plan: &CategorizedPlanRow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let plan_id = plan.id.clone();
        let step = plan
            .current_node
            .as_deref()
            .map(str::trim)
            .filter(|node| !node.is_empty());
        let goal = plan
            .summary
            .clone()
            .filter(|summary| !summary.trim().is_empty())
            .unwrap_or_else(|| "No goal recorded for this plan.".to_string());

        v_flex()
            .id(ElementId::Name(format!("dashboard-plan:{plan_id}").into()))
            .w_full()
            .min_w_0()
            .gap_2()
            .px_4()
            .py_3()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().element_background)
            .cursor_pointer()
            .hover(|this| this.bg(cx.theme().colors().element_hover))
            .on_click(
                cx.listener(move |this: &mut PlanGraph, _: &ClickEvent, window, cx| {
                    this.open_plan(plan_id.clone(), window, cx);
                }),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .items_center()
                    .child(
                        Label::new(plan_label(plan))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .flex_1()
                            .truncate_middle(),
                    )
                    .child(step_badge(step, cx)),
            )
            .child(Label::new(goal).size(LabelSize::Small).line_clamp(2))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .when_some(plan.status_label(), |this, status| {
                        this.child(meta_chip("status", &status, cx))
                    })
                    .child(meta_chip("next", step.unwrap_or("not started"), cx)),
            )
            .into_any_element()
    }

    fn render_page(&self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(page) = self.page.as_ref() else {
            return div().into_any_element();
        };
        let can_go_back = self.page_stack.len() > 1;
        let title = short_label(&page.name);
        let summary = page
            .detail
            .clone()
            .or_else(|| page.summary.clone())
            .unwrap_or_else(|| "No summary recorded for this plan.".to_string());
        let decision_color = match page.decision.kind {
            DecisionKind::Done => Color::Info,
            DecisionKind::Active => Color::Success,
            DecisionKind::Blocked => Color::Error,
            DecisionKind::Retry => Color::Warning,
            DecisionKind::Next => Color::Accent,
            DecisionKind::Paused => Color::Muted,
        };
        let has_relations =
            !page.related.is_empty() || !page.blocking.is_empty() || !page.slices.is_empty();
        let human_gate_node = (page.decision.kind == DecisionKind::Blocked
            && page.decision.predicate.as_deref() == Some("human_gate"))
        .then(|| page.decision.node.clone());

        v_flex()
            .id(ElementId::Name("plan-page".into()))
            .size_full()
            .min_w_0()
            .overflow_x_hidden()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .p_8()
                    .gap_6()
                    .child(
                        h_flex()
                            .w_full()
                            .gap_4()
                            .items_start()
                            .justify_between()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_3()
                                    .child(
                                        h_flex()
                                            .gap_3()
                                            .items_center()
                                            .child(Label::new(title).size(LabelSize::Large))
                                            .child(badge(
                                                if page.lifecycle == Lifecycle::History {
                                                    "history"
                                                } else {
                                                    "live"
                                                },
                                                if page.lifecycle == Lifecycle::History {
                                                    Color::Muted
                                                } else {
                                                    Color::Success
                                                },
                                                cx,
                                            )),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .flex_wrap()
                                            .child(meta_chip("id", &page.id, cx))
                                            .when_some(page.repo.clone(), |this, repo| {
                                                this.child(meta_chip("repo", &repo, cx))
                                            })
                                            .when_some(page.stage.clone(), |this, stage| {
                                                this.child(meta_chip("stage", &stage, cx))
                                            })
                                            .when_some(page.status.clone(), |this, status| {
                                                this.child(meta_chip("status", &status, cx))
                                            })
                                            .when_some(page.current_node.clone(), |this, node| {
                                                this.child(meta_chip("current", &node, cx))
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .when(can_go_back, |this| {
                                        this.child(Button::new("page-back", "← Back").on_click(
                                            cx.listener(
                                                |this: &mut PlanGraph,
                                                 _: &ClickEvent,
                                                 window,
                                                 cx| { this.back(window, cx) },
                                            ),
                                        ))
                                    })
                                    .child(Button::new("page-close", "Close").on_click(
                                        cx.listener(|this: &mut PlanGraph, _: &ClickEvent, _, cx| {
                                            this.close_page(cx)
                                        }),
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .rounded_lg()
                            .border_1()
                            .border_color(cx.theme().colors().border_variant)
                            .bg(cx.theme().colors().element_background)
                            .px_4()
                            .py_3()
                            .child(
                                v_flex()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .gap_3()
                                            .items_center()
                                            .child(
                                                Label::new("Decision")
                                                    .size(LabelSize::XSmall)
                                                    .color(Color::Muted),
                                            )
                                            .child(
                                                Label::new(decision_text(&page.decision))
                                                    .color(decision_color),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_3()
                                            .items_center()
                                            .child(
                                                Label::new("Spend")
                                                    .size(LabelSize::XSmall)
                                                    .color(Color::Muted),
                                            )
                                            .child(
                                                Label::new(format!(
                                                    "{} tokens",
                                                    page.decision.spent_tokens
                                                ))
                                                .size(LabelSize::Small),
                                            ),
                                    )
                                    .when_some(page.decision.predicate.clone(), |this, predicate| {
                                        this.child(
                                            h_flex()
                                                .gap_3()
                                                .items_center()
                                                .child(
                                                    Label::new("Break predicate")
                                                        .size(LabelSize::XSmall)
                                                        .color(Color::Muted),
                                                )
                                                .child(
                                                    Label::new(predicate)
                                                        .size(LabelSize::Small)
                                                        .color(Color::Warning),
                                                ),
                                        )
                                    })
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .when_some(page.queue.clone(), |this, queue| {
                                                this.child(
                                                    Label::new(format!(
                                                        "Queue: {} (holder {})",
                                                        queue.state,
                                                        queue.holder.as_deref().unwrap_or("—")
                                                    ))
                                                    .size(LabelSize::Small)
                                                    .color(Color::Muted),
                                                )
                                            })
                                            .when(self.driver_started, |this| {
                                                this.child(
                                                    Label::new("Driver running")
                                                        .size(LabelSize::Small)
                                                        .color(Color::Success),
                                                )
                                            })
                                            .when(!self.driver_started, |this| {
                                                this.child(
                                                    Button::new("plan-start", "Start").on_click(
                                                        cx.listener(
                                                            |this: &mut PlanGraph,
                                                             _: &ClickEvent,
                                                             window,
                                                             cx| {
                                                                this.start_driver(window, cx)
                                                            },
                                                        ),
                                                    ),
                                                )
                                            }),
                                    ),
                            ),
                    )
                    .when_some(human_gate_node, |this, node| {
                        let (label, action, description) = human_gate_label(&node);
                        this.child(
                            div()
                                .w_full()
                                .rounded_lg()
                                .border_1()
                                .border_color(cx.theme().colors().border_variant)
                                .bg(cx.theme().colors().element_background)
                                .px_4()
                                .py_3()
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .gap_3()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    Label::new(label)
                                                        .size(LabelSize::Small)
                                                        .color(Color::Accent),
                                                )
                                                .child(Button::new("plan-gate", action).on_click(
                                                    cx.listener(
                                                        move |this: &mut PlanGraph,
                                                              _: &ClickEvent,
                                                              _window,
                                                              cx| {
                                                            this.notify_human_gate(
                                                                node.clone(),
                                                                cx,
                                                            )
                                                        },
                                                    ),
                                                )),
                                        )
                                        .child(
                                            Label::new(description)
                                                .size(LabelSize::XSmall)
                                                .color(Color::Muted),
                                        ),
                                ),
                        )
                    })
                    .child(section(
                        "Summary",
                        div()
                            .w_full()
                            .child(Label::new(summary).color(Color::Default))
                            .into_any_element(),
                    ))
                    .when(!self.amendments.is_empty(), |this| {
                        this.child(section(
                            "Amendments",
                            v_flex()
                                .gap_2()
                                .children(self.amendments.iter().map(|amendment| {
                                    let id = amendment.id.clone();
                                    v_flex()
                                        .gap_2()
                                        .p_2()
                                        .border_1()
                                        .border_color(cx.theme().colors().border)
                                        .rounded_md()
                                        .child(
                                            Label::new(amendment.reason.clone())
                                                .size(LabelSize::Small),
                                        )
                                        .child(
                                            v_flex()
                                                .gap_1()
                                                .child(
                                                    Label::new(amendment.old_text.clone())
                                                        .size(LabelSize::XSmall)
                                                        .color(Color::Muted),
                                                )
                                                .child(
                                                    Label::new(amendment.new_text.clone())
                                                        .size(LabelSize::XSmall)
                                                        .color(Color::Accent),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .child(
                                                    Button::new("plan-amend-accept", "Accept")
                                                        .label_size(LabelSize::Small)
                                                        .on_click({
                                                            let id = id.clone();
                                                            cx.listener(
                                                                move |this,
                                                                      _: &ClickEvent,
                                                                      _,
                                                                      cx| {
                                                                    this.accept_amendment(
                                                                        id.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    Button::new("plan-amend-reject", "Reject")
                                                        .label_size(LabelSize::Small)
                                                        .on_click(cx.listener(
                                                            move |this, _: &ClickEvent, _, cx| {
                                                                this.reject_amendment(id.clone(), cx);
                                                            },
                                                        )),
                                                ),
                                        )
                                        .into_any_element()
                                }))
                                .into_any_element(),
                        ))
                    })
                    .when(has_relations, |this| {
                        this.child(section(
                            "Relationships",
                            v_flex()
                                .gap_4()
                                .when(!page.related.is_empty(), |this| {
                                    this.child(chip_row("Related", &page.related, cx))
                                })
                                .when(!page.blocking.is_empty(), |this| {
                                    this.child(chip_row("Blocked by", &page.blocking, cx))
                                })
                                .when(!page.slices.is_empty(), |this| {
                                    this.child(chip_row("Slices", &page.slices, cx))
                                })
                                .into_any_element(),
                        ))
                    })
                    .child(section(
                        "Dev flow",
                        v_flex()
                            .gap_3()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .flex_wrap()
                                    .children(page.dev_flow.iter().map(|node| flow_pill(node, cx))),
                            )
                            .when(page.debugger_scoped, |this| {
                                this.child(
                                    Label::new(
                                        "Debugger loop (stage → test → verify → restart → run → fix)",
                                    )
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                                )
                            })
                            .into_any_element(),
                    ))
                    .child(
                        v_flex()
                            .w_full()
                            .gap_3()
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .child(
                                        Label::new("Threads".to_string())
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        Button::new("plan-new-thread", "New thread")
                                            .style(ButtonStyle::Outlined)
                                            .label_size(LabelSize::Small)
                                            .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                                            .on_click(cx.listener(
                                                |this, _: &ClickEvent, window, cx| {
                                                    this.new_thread_in_chat(window, cx);
                                                },
                                            )),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .gap_1()
                                    .when(self.threads.is_empty(), |this| {
                                        this.child(
                                            Label::new("No threads linked to this plan yet.")
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        )
                                    })
                                    .children(self.threads.iter().map(|thread| {
                                        let session_id = thread.id.clone();
                                        h_flex()
                                            .id(ElementId::Name(format!("plan-thread:{}", thread.id).into()))
                                            .gap_2()
                                            .items_center()
                                            .cursor_pointer()
                                            .rounded_md()
                                            .hover(|this| this.bg(cx.theme().colors().element_hover))
                                            .on_click(cx.listener(
                                                move |this, _: &ClickEvent, window, cx| {
                                                    this.open_thread_in_chat(session_id.clone(), window, cx);
                                                },
                                            ))
                                            .child(
                                                Label::new(thread.title.clone())
                                                    .size(LabelSize::Small),
                                            )
                                            .when(thread.driver, |this| {
                                                this.child(badge("driver", Color::Accent, cx))
                                            })
                                            .into_any_element()
                                    }))
                                    .into_any_element(),
                            )
                            .into_any_element(),
                    )
            )
            .into_any_element()
    }
}

fn section(title: &str, body: AnyElement) -> AnyElement {
    v_flex()
        .w_full()
        .gap_3()
        .child(
            Label::new(title.to_string())
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        )
        .child(body)
        .into_any_element()
}

fn meta_chip(label: &str, value: &str, cx: &App) -> AnyElement {
    h_flex()
        .gap_2()
        .items_center()
        .px_3()
        .py_1p5()
        .rounded_full()
        .bg(cx.theme().colors().element_background)
        .child(
            Label::new(label.to_string())
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        )
        .child(Label::new(value.to_string()).size(LabelSize::Small))
        .into_any_element()
}

fn flow_pill(node: &DevFlowNode, cx: &App) -> AnyElement {
    let (glyph, color) = dev_flow_visual(node);
    h_flex()
        .gap_2()
        .items_center()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .bg(cx.theme().colors().element_background)
        .child(Label::new(glyph).size(LabelSize::Small).color(color))
        .child(
            Label::new(node.node.clone())
                .size(LabelSize::Small)
                .color(if node.is_human_gate {
                    Color::Muted
                } else {
                    Color::Default
                }),
        )
        .into_any_element()
}

fn badge(label: &str, color: Color, cx: &App) -> AnyElement {
    div()
        .px_2()
        .py_1()
        .rounded_full()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .child(
            Label::new(label.to_string())
                .size(LabelSize::XSmall)
                .color(color),
        )
        .into_any_element()
}

/// The prominent step badge on an in-progress card. Larger than [`badge`] and
/// colour-coded per dev-flow stage, because the dashboard's job is to show at a
/// glance which step each in-flight plan sits on.
fn step_badge(step: Option<&str>, cx: &App) -> AnyElement {
    let (label, color) = match step {
        Some(step) => (step.to_string(), step_color(step)),
        None => ("not started".to_string(), Color::Muted),
    };
    h_flex()
        .flex_none()
        .gap_2()
        .items_center()
        .px_3()
        .py_1p5()
        .rounded_full()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .bg(cx.theme().colors().element_background)
        .child(Label::new("●").size(LabelSize::Small).color(color))
        .child(Label::new(label).size(LabelSize::Small).color(color))
        .into_any_element()
}

fn chip_row(title: &str, chips: &[RelationChip], cx: &mut Context<PlanGraph>) -> AnyElement {
    v_flex()
        .w_full()
        .gap_2()
        .child(
            Label::new(title.to_string())
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        )
        .child(
            h_flex()
                .gap_2()
                .flex_wrap()
                .children(chips.iter().map(|chip| {
                    let id = chip.id.clone();
                    let label = if chip.incoming {
                        format!("← {}", chip.label)
                    } else {
                        format!("→ {}", chip.label)
                    };
                    div()
                        .id(ElementId::Name(
                            format!("chip:{}:{}:{}", title, chip.id, chip.incoming).into(),
                        ))
                        .px_3()
                        .py_1p5()
                        .rounded_full()
                        .border_1()
                        .border_color(cx.theme().colors().border_variant)
                        .bg(cx.theme().colors().element_background)
                        .cursor_pointer()
                        .hover(|this| this.bg(cx.theme().colors().element_hover))
                        .on_click(cx.listener(
                            move |this: &mut PlanGraph, _: &ClickEvent, window, cx| {
                                this.open_plan(id.clone(), window, cx)
                            },
                        ))
                        .child(Label::new(label).size(LabelSize::Small))
                        .into_any_element()
                })),
        )
        .into_any_element()
}

impl Focusable for PlanGraph {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<()> for PlanGraph {}

impl Render for PlanGraph {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().size_full().child(self.render_toolbar(cx)).child(
            h_flex()
                .flex_1()
                .min_h_0()
                .child(
                    div()
                        .w(px(320.0))
                        .h_full()
                        .border_r_1()
                        .border_color(cx.theme().colors().border)
                        .child(self.render_tree(cx)),
                )
                .child(
                    div()
                        .flex_1()
                        .h_full()
                        .child(self.render_detail(window, cx)),
                ),
        )
    }
}

impl Item for PlanGraph {
    type Event = ();

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> ui::SharedString {
        "Plan graph".into()
    }
}

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(
            |workspace: &mut Workspace, _: &DeployPlanGraph, window, cx| {
                PlanGraph::deploy(workspace, window, cx);
            },
        );
        workspace.register_action(|workspace: &mut Workspace, action: &OpenPlan, window, cx| {
            let item = PlanGraph::deploy(workspace, window, cx);
            let plan_id = action.plan_id.clone();
            item.update(cx, |graph, cx| {
                graph.navigate_to_plan(plan_id.as_ref(), window, cx);
            });
        });
        workspace.register_action(
            |workspace: &mut Workspace, action: &RevealPlan, window, cx| {
                reveal_plan_file(workspace, action.plan_id.as_ref(), window, cx);
            },
        );
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use plan_store::{GraphSnapshot, RoadmapPlanRow};

    fn category(id: &str, parent: Option<&str>, name: &str, rank: i64) -> CategoryRow {
        CategoryRow {
            id: id.to_string(),
            parent_id: parent.map(str::to_string),
            name: name.to_string(),
            rank,
        }
    }

    fn plan(
        id: &str,
        name: &str,
        category_id: Option<&str>,
        status: Option<&str>,
    ) -> CategorizedPlanRow {
        CategorizedPlanRow {
            id: id.to_string(),
            name: name.to_string(),
            repo: Some("zed".to_string()),
            stage: Some("plan".to_string()),
            status: status.map(str::to_string),
            current_node: Some("implement".to_string()),
            category_id: category_id.map(str::to_string),
            category_source: Some("auto".to_string()),
            summary: Some("one-line summary".to_string()),
            detail: Some("a paragraph".to_string()),
        }
    }

    fn taxonomy() -> Vec<CategoryRow> {
        vec![
            category("feature", None, "Feature", 100),
            category("feature/agent-core", Some("feature"), "Agent Core", 110),
            category("bug", None, "Bug", 200),
            category("bug/threads", Some("bug"), "Threads", 210),
        ]
    }

    fn expanded(keys: &[&str]) -> HashSet<String> {
        keys.iter().map(|key| key.to_string()).collect()
    }

    fn find<'a>(node: &'a VisibleNode, key: &str) -> Option<&'a VisibleNode> {
        if node.key == key {
            return Some(node);
        }
        node.children.iter().find_map(|child| find(child, key))
    }

    #[test]
    fn plan_matches_query_covers_name_id_status_node_and_summary() {
        let plan = plan(
            "p1",
            "Search this plan",
            Some("feature/agent-core"),
            Some("in progress"),
        );
        assert!(plan_matches_query(&plan, "search"), "name");
        assert!(plan_matches_query(&plan, "p1"), "id");
        assert!(plan_matches_query(&plan, "progress"), "status");
        assert!(plan_matches_query(&plan, "implement"), "current node");
        assert!(plan_matches_query(&plan, "one-line"), "summary");
        assert!(plan_matches_query(&plan, ""), "empty query matches all");
    }

    #[test]
    fn plan_matches_query_is_case_insensitive_and_negative() {
        let plan = plan(
            "p1",
            "Search this plan",
            Some("feature/agent-core"),
            Some("in progress"),
        );
        assert!(plan_matches_query(&plan, "SEARCH"));
        assert!(!plan_matches_query(&plan, "does-not-exist"));
    }

    #[test]
    fn in_progress_plans_keeps_only_in_flight_plans() {
        let mut backlog = plan("p2", "Backlog", None, None);
        backlog.current_node = None;
        let mut finished = plan("p3", "Finished", None, Some("done — merged"));
        finished.current_node = Some("merge".to_string());

        let plans = vec![
            plan("p1", "In flight", None, Some("in progress — 2/5")),
            backlog,
            finished,
        ];

        let ids: Vec<String> = in_progress_plans(&plans, "")
            .iter()
            .map(|plan| plan.id.clone())
            .collect();
        assert_eq!(ids, vec!["p1".to_string()]);
    }

    #[test]
    fn in_progress_plans_honours_the_search_query() {
        let plans = vec![
            plan("p1", "Search this plan", None, Some("in progress")),
            plan("p2", "Other work", None, Some("in progress")),
        ];

        let ids: Vec<String> = in_progress_plans(&plans, "search")
            .iter()
            .map(|plan| plan.id.clone())
            .collect();
        assert_eq!(ids, vec!["p1".to_string()]);
        assert!(in_progress_plans(&plans, "nothing-matches").is_empty());
    }

    #[test]
    fn step_color_colours_every_dev_flow_node() {
        for node in ROUTE {
            assert_ne!(step_color(node), Color::Muted, "{node} needs a colour");
        }
        assert_ne!(step_color("implement"), step_color("verify"));
        assert_eq!(step_color("complete"), Color::Success);
        assert_eq!(step_color(""), Color::Muted);
        assert_eq!(step_color("bogus"), Color::Muted);
    }

    #[test]
    fn wheel_starts_with_only_the_root() {
        let plans = vec![
            plan("p1", "Plan one", Some("feature/agent-core"), None),
            plan("p2", "Plan two", Some("bug/threads"), None),
        ];
        let collapsed = build_visible_tree(
            &taxonomy(),
            &plans,
            &[],
            &HashMap::new(),
            &expanded(&[]),
            false,
        );
        assert_eq!(collapsed.key, "root");
        assert!(
            collapsed.children.is_empty(),
            "only Plans is visible at first"
        );
        assert!(collapsed.expandable);

        let open = build_visible_tree(
            &taxonomy(),
            &plans,
            &[],
            &HashMap::new(),
            &expanded(&["root"]),
            false,
        );
        let labels: Vec<&str> = open.children.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, vec!["Fork (zed) · 2"]);
        assert!(open.children.iter().all(|c| c.children.is_empty()));
        assert!(open.children.iter().all(|c| c.expandable));

        let open_project = build_visible_tree(
            &taxonomy(),
            &plans,
            &[],
            &HashMap::new(),
            &expanded(&["root", "project:zed"]),
            false,
        );
        let category_labels: Vec<&str> = open_project.children[0]
            .children
            .iter()
            .map(|c| c.label.as_str())
            .collect();
        assert_eq!(category_labels, vec!["Feature · 1", "Bug · 1"]);
    }

    #[test]
    fn expanding_a_category_reveals_only_its_subcategories() {
        let plans = vec![
            plan("p1", "Plan one", Some("feature/agent-core"), None),
            plan("p2", "Plan two", Some("bug/threads"), None),
        ];
        let root = build_visible_tree(
            &taxonomy(),
            &plans,
            &[],
            &HashMap::new(),
            &expanded(&["root", "project:zed", "project:zed/cat:feature"]),
            false,
        );
        let feature = find(&root, "project:zed/cat:feature").expect("feature category");
        let bug = find(&root, "project:zed/cat:bug").expect("bug category");
        assert_eq!(feature.children.len(), 1);
        assert!(bug.children.is_empty(), "siblings stay collapsed");
        assert_eq!(
            feature.children[0].key,
            "project:zed/sub:feature/agent-core"
        );
    }

    #[test]
    fn expanding_a_category_collapses_cleanly() {
        let plans = vec![plan("p1", "Plan one", Some("feature/agent-core"), None)];
        let root_open = build_visible_tree(
            &taxonomy(),
            &plans,
            &[],
            &HashMap::new(),
            &expanded(&["root", "project:zed", "project:zed/cat:feature"]),
            false,
        );
        assert_eq!(
            find(&root_open, "project:zed/cat:feature")
                .unwrap()
                .children
                .len(),
            1
        );
        let root_closed = build_visible_tree(
            &taxonomy(),
            &plans,
            &[],
            &HashMap::new(),
            &expanded(&["root", "project:zed"]),
            false,
        );
        assert!(
            find(&root_closed, "project:zed/cat:feature")
                .unwrap()
                .children
                .is_empty()
        );
    }

    #[test]
    fn plan_with_slices_gets_a_collapsible_slice_group() {
        let plans = vec![
            plan("parent", "Parent plan", Some("feature/agent-core"), None),
            plan("slice", "Slice plan", None, None),
        ];
        let parents = vec![PlanParentRow {
            plan_id: "slice".to_string(),
            parent_id: "parent".to_string(),
        }];
        let root = build_visible_tree(
            &taxonomy(),
            &plans,
            &parents,
            &HashMap::new(),
            &expanded(&[
                "root",
                "project:zed",
                "project:zed/cat:feature",
                "project:zed/sub:feature/agent-core",
            ]),
            false,
        );
        let parent = find(&root, "project:zed/plan:parent").expect("parent plan");
        assert!(parent.expandable);
        assert!(parent.children.is_empty(), "slices are behind a toggle");

        let root = build_visible_tree(
            &taxonomy(),
            &plans,
            &parents,
            &HashMap::new(),
            &expanded(&[
                "root",
                "project:zed",
                "project:zed/cat:feature",
                "project:zed/sub:feature/agent-core",
                "project:zed/plan:parent",
            ]),
            false,
        );
        let parent = find(&root, "project:zed/plan:parent").expect("parent plan");
        assert_eq!(parent.children.len(), 1);
        assert_eq!(parent.children[0].key, "project:zed/slices:parent");
        assert_eq!(parent.children[0].label, "slices (1)");
    }

    #[test]
    fn history_is_hidden_until_toggled() {
        let plans = vec![
            plan("live", "Live plan", Some("feature/agent-core"), None),
            plan("done", "Done plan", None, Some("done — shipped")),
        ];
        let hidden = build_visible_tree(
            &taxonomy(),
            &plans,
            &[],
            &HashMap::new(),
            &expanded(&["root"]),
            false,
        );
        assert!(find(&hidden, "project:zed/history").is_none());

        let shown = build_visible_tree(
            &taxonomy(),
            &plans,
            &[],
            &HashMap::new(),
            &expanded(&["root", "project:zed", "project:zed/history"]),
            true,
        );
        let history = find(&shown, "project:zed/history").expect("history node");
        assert_eq!(history.children.len(), 1);
        assert_eq!(history.children[0].plan_id.as_deref(), Some("done"));
    }

    #[test]
    fn plans_are_grouped_into_project_facets() {
        let fork = plan("fork-plan", "Fork plan", Some("feature/agent-core"), None);
        let mut harness = plan(
            "harness-plan",
            "Harness plan",
            Some("process/debugger-loop"),
            None,
        );
        harness.repo = Some("zed-debugger-demo".to_string());

        let root = build_visible_tree(
            &taxonomy(),
            &[fork.clone(), harness.clone()],
            &[],
            &HashMap::new(),
            &expanded(&["root"]),
            false,
        );
        let labels: Vec<&str> = root.children.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["Fork (zed) · 1", "Harness (zed-debugger-demo) · 1"]
        );

        let open = build_visible_tree(
            &taxonomy(),
            &[fork, harness],
            &[],
            &HashMap::new(),
            &expanded(&[
                "root",
                "project:zed",
                "project:zed/cat:feature",
                "project:zed/sub:feature/agent-core",
            ]),
            false,
        );
        let fork_plan = find(&open, "project:zed/plan:fork-plan").expect("fork plan");
        assert_eq!(fork_plan.plan_id.as_deref(), Some("fork-plan"));
        assert!(
            find(&open, "project:zed-debugger-demo/plan:harness-plan").is_none(),
            "harness plan lives under its own facet"
        );
    }

    #[test]
    fn plan_id_from_path_normalizes_progress_and_markdown_paths() {
        assert_eq!(
            plan_id_from_path("/home/me/plans/in-progress-plans/PLAN_OF_ACTION-2026-11-19-x.md"),
            "plan-of-action-2026-11-19-x"
        );
        assert_eq!(
            plan_id_from_path("/x/PLAN_OF_ACTION-2026-11-19-x.progress.json"),
            "plan-of-action-2026-11-19-x"
        );
        assert_eq!(
            plan_id_from_path("plan-of-action-2026-11-19-x"),
            "plan-of-action-2026-11-19-x"
        );
    }

    #[test]
    fn plan_markdown_path_derives_from_a_progress_path() {
        assert_eq!(
            plan_markdown_path(
                "/home/me/plans/in-progress-plans/PLAN_OF_ACTION-2026-11-19-x.progress.json"
            ),
            Some(PathBuf::from(
                "/home/me/plans/in-progress-plans/PLAN_OF_ACTION-2026-11-19-x.md"
            ))
        );
        assert_eq!(
            plan_markdown_path("/tmp/scratch.json"),
            Some(PathBuf::from("/tmp/scratch.md"))
        );
        assert_eq!(plan_markdown_path("no-suffix"), None);
    }

    #[test]
    fn plan_markdown_file_name_appends_or_keeps_md() {
        assert_eq!(
            plan_markdown_file_name("ROLE_BADGE_VISIBILITY_AND_SWITCHING"),
            "ROLE_BADGE_VISIBILITY_AND_SWITCHING.md"
        );
        assert_eq!(plan_markdown_file_name("already.md"), "already.md");
    }

    #[test]
    fn recorded_markdown_path_ignores_stale_progress_path() {
        let base =
            std::env::temp_dir().join(format!("plan-graph-stale-path-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let progress = base.join("PLAN_X.progress.json");
        std::fs::write(&progress, "{}").unwrap();
        // The progress file exists but its markdown sibling is gone (stale path).
        assert_eq!(recorded_markdown_path(progress.to_str().unwrap()), None);
        let markdown = base.join("PLAN_X.md");
        std::fs::write(&markdown, "# plan").unwrap();
        assert_eq!(
            recorded_markdown_path(progress.to_str().unwrap()),
            Some(markdown)
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn plan_markdown_candidates_cover_banks_and_root() {
        let plans = PathBuf::from("plans");
        assert_eq!(
            plan_markdown_candidates("X.md"),
            vec![
                plans.join("in-progress-plans").join("X.md"),
                plans.join("initial-plans").join("X.md"),
                plans.join("completed-plans").join("X.md"),
                plans.join("rejected-plans").join("X.md"),
                plans.join("X.md"),
            ]
        );
    }

    fn row(id: &str, current: &str, spent: u64) -> FleetPlanRow {
        FleetPlanRow {
            id: id.to_string(),
            name: id.to_string(),
            repo: Some("zed".to_string()),
            current_node: Some(current.to_string()),
            active_node: None,
            holder: None,
            heartbeat: None,
            blocked_reason: None,
            spent_tokens: spent,
        }
    }

    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    fn snapshot(name: &str, current: &str) -> GraphSnapshot {
        GraphSnapshot {
            plan_id: name.to_string(),
            name: name.to_string(),
            repo: Some("zed".to_string()),
            current_node: Some(current.to_string()),
            path: None,
            active_node: None,
            holder: None,
            heartbeat: None,
            blocked_reason: None,
            spent_tokens: 0,
            done_nodes: vec!["plan".to_string(), "promote".to_string()],
            evidence: Vec::new(),
            ..Default::default()
        }
    }

    fn evidence() -> EvidenceRow {
        EvidenceRow {
            plan_id: "PLAN_A".to_string(),
            node: "plan".to_string(),
            artifact_sha: Some("abc123".to_string()),
            gate_exit_code: Some(0),
            report_path: None,
            falsifying_condition: Some("falsifies".to_string()),
            negative_control: Some(0),
        }
    }

    #[test]
    fn states_derive_from_graph_state() {
        let moving = FleetPlanRow {
            active_node: Some("implement".to_string()),
            heartbeat: Some(Utc::now().to_rfc3339()),
            ..row("MOVING", "implement", 0)
        };
        assert_eq!(derive_node_state(&moving, &[], now()), NodeState::Moving);
        let stalled = FleetPlanRow {
            active_node: Some("implement".to_string()),
            heartbeat: Some(
                (Utc::now() - chrono::Duration::seconds(STALL_SECONDS + 1)).to_rfc3339(),
            ),
            ..row("STALLED", "implement", 0)
        };
        assert_eq!(derive_node_state(&stalled, &[], now()), NodeState::Stuck);
        let blocked = FleetPlanRow {
            blocked_reason: Some("human gate".to_string()),
            ..row("BLOCKED", "verify", 0)
        };
        assert_eq!(derive_node_state(&blocked, &[], now()), NodeState::Blocked);
        assert_eq!(
            derive_node_state(&row("DONE", "complete", 0), &[], now()),
            NodeState::Done
        );
        assert_eq!(
            derive_node_state(&row("PENDING", "plan", 0), &[], now()),
            NodeState::Pending
        );
    }

    #[test]
    fn states_render_distinct_shape_and_color() {
        let states = [
            NodeState::Moving,
            NodeState::Stuck,
            NodeState::Blocked,
            NodeState::Done,
            NodeState::Pending,
        ];
        let shapes: HashSet<&str> = states.iter().map(|state| node_shape(*state)).collect();
        assert_eq!(shapes.len(), states.len());
        let colors: HashSet<String> = states
            .iter()
            .map(|state| format!("{:?}", node_color(*state)))
            .collect();
        assert_eq!(colors.len(), states.len());
    }

    #[test]
    fn legend_lists_all_four_states() {
        assert_eq!(legend().len(), 4);
    }

    #[test]
    fn tooltip_carries_the_summary() {
        let node = GraphNode {
            id: "PLAN_A".to_string(),
            name: "PLAN_A".to_string(),
            state: NodeState::Moving,
            phase: "implement".to_string(),
            done_count: 2,
            breaker: "closed".to_string(),
        };
        let text = tooltip_text(&node);
        assert!(text.contains("PLAN_A"));
        assert!(text.contains("moving"));
        assert!(text.contains("implement"));
    }

    #[test]
    fn evidence_complete_requires_sha_condition_and_negative_control() {
        let mut row = evidence();
        assert!(evidence_complete(&row));
        row.negative_control = None;
        assert!(!evidence_complete(&row));
        row.negative_control = Some(0);
        row.falsifying_condition = None;
        assert!(!evidence_complete(&row));
        row.falsifying_condition = Some("falsifies".to_string());
        row.artifact_sha = None;
        assert!(!evidence_complete(&row));
    }

    #[test]
    fn dev_flow_marks_done_complete_vacuous_and_human_gates() {
        let nodes = dev_flow_from_rows(
            &["plan".to_string(), "promote".to_string()],
            vec![evidence()],
        );
        let plan = nodes.iter().find(|node| node.node == "plan").unwrap();
        assert!(plan.done);
        assert!(plan.complete);
        let promote = nodes.iter().find(|node| node.node == "promote").unwrap();
        assert!(promote.done);
        assert!(!promote.complete, "a done node without evidence is vacuous");
        let merge = nodes.iter().find(|node| node.node == "merge").unwrap();
        assert!(merge.is_human_gate);
    }

    #[test]
    fn decision_projection_stops_at_human_gates_and_retries_failed_gates() {
        let store = PlanStore::open_in_memory().expect("in-memory store");

        let mut active = snapshot("PLAN_A", "implement");
        active.active_node = Some("implement".to_string());
        store.apply_graph_snapshot(&active).unwrap();
        assert_eq!(
            project_decision(&store, "PLAN_A").kind,
            DecisionKind::Active
        );

        let mut next = snapshot("PLAN_B", "verify");
        next.done_nodes = ["plan", "promote", "claim", "fork", "implement", "verify"]
            .into_iter()
            .map(str::to_string)
            .collect();
        store.apply_graph_snapshot(&next).unwrap();
        let decision = project_decision(&store, "PLAN_B");
        assert_eq!(decision.kind, DecisionKind::Next);
        assert_eq!(decision.node, "compile");

        let mut gate = snapshot("PLAN_C", "accept");
        gate.done_nodes = [
            "plan",
            "promote",
            "claim",
            "fork",
            "implement",
            "verify",
            "compile",
            "accept",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        store.apply_graph_snapshot(&gate).unwrap();
        let decision = project_decision(&store, "PLAN_C");
        assert_eq!(decision.kind, DecisionKind::Blocked);
        assert_eq!(decision.node, "merge");

        let mut retry = snapshot("PLAN_D", "verify");
        retry.done_nodes = ["plan", "promote", "claim", "fork", "implement", "verify"]
            .into_iter()
            .map(str::to_string)
            .collect();
        retry.evidence = vec![EvidenceRow {
            plan_id: "PLAN_D".to_string(),
            node: "compile".to_string(),
            artifact_sha: None,
            gate_exit_code: Some(1),
            report_path: None,
            falsifying_condition: None,
            negative_control: None,
        }];
        retry.done_nodes.push("compile".to_string());
        store.apply_graph_snapshot(&retry).unwrap();
        assert_eq!(project_decision(&store, "PLAN_D").kind, DecisionKind::Retry);
    }

    #[test]
    fn roadmap_metadata_round_trips_for_the_page() {
        let store = PlanStore::open_in_memory().expect("in-memory store");
        store
            .upsert_plan_metadata(&RoadmapPlanRow {
                id: "PLAN_A".to_string(),
                name: "PLAN_A".to_string(),
                repo: Some("zed".to_string()),
                stage: Some("plan".to_string()),
                status: Some("in progress".to_string()),
                order_rank: None,
            })
            .unwrap();
        let plans = store.categorized_plans().unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].id, "PLAN_A");
    }

    #[test]
    fn expanding_a_path_reveals_the_plan_under_its_categories() {
        let plans = vec![plan("p1", "Plan one", Some("feature/agent-core"), None)];
        let mut expanded = HashSet::new();
        expand_path_to_plan(&mut expanded, &taxonomy(), &plans, &[], "p1");
        assert!(expanded.contains("root"));
        assert!(expanded.contains("project:zed"));
        assert!(expanded.contains("project:zed/cat:feature"));
        assert!(expanded.contains("project:zed/sub:feature/agent-core"));
    }

    #[test]
    fn expanding_a_slice_reveals_its_parent_slices_group() {
        let plans = vec![
            plan("parent", "Parent", Some("feature/agent-core"), None),
            plan("slice", "Slice", None, None),
        ];
        let parents = vec![PlanParentRow {
            plan_id: "slice".to_string(),
            parent_id: "parent".to_string(),
        }];
        let mut expanded = HashSet::new();
        expand_path_to_plan(&mut expanded, &taxonomy(), &plans, &parents, "slice");
        assert!(expanded.contains("root"));
        assert!(expanded.contains("project:zed"));
        assert!(expanded.contains("project:zed/cat:feature"));
        assert!(expanded.contains("project:zed/sub:feature/agent-core"));
        assert!(expanded.contains("project:zed/plan:parent"));
        assert!(expanded.contains("project:zed/slices:parent"));
    }

    #[test]
    fn driver_brief_instructs_delegation_not_doing() {
        let brief = PlanGraph::driver_brief("SOME_PLAN");
        assert!(brief.contains("orchestrating, not doing"));
        assert!(brief.contains("spawn_agent"));
        assert!(brief.contains("human gates"));
        assert!(brief.contains("SOME_PLAN"));
        assert!(!brief.contains("run `implement`"));
    }

    #[test]
    fn fanout_budget_uses_the_first_positive_queue_budget() {
        let entry = |plan_id: &str, budget: Option<i64>| plan_store::QueueEntry {
            plan_id: plan_id.to_string(),
            state: plan_store::QUEUE_STATE_QUEUED.to_string(),
            rank: None,
            budget,
            holder: None,
            updated_at: None,
        };
        assert_eq!(fanout_budget(&[]), 2);
        assert_eq!(fanout_budget(&[entry("A", None), entry("B", Some(3))]), 3);
        assert_eq!(
            fanout_budget(&[entry("A", Some(1)), entry("B", Some(3))]),
            1
        );
        assert_eq!(fanout_budget(&[entry("A", Some(0))]), 2);
    }

    #[test]
    fn driver_holder_key_is_a_hyphenated_uuid() {
        let thread_id = agent_ui::ThreadId::new();
        let key = driver_holder_key(thread_id);
        assert_eq!(key, thread_id.to_key_string());
        assert_eq!(key.len(), 36);
        assert_eq!(key.chars().filter(|c| *c == '-').count(), 4);
    }
}
