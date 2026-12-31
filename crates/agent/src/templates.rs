use agent_settings::builtin_profiles;
use anyhow::Result;
use gpui::SharedString;
use handlebars::Handlebars;
use serde::Serialize;
use std::sync::Arc;

// Dev builds read the checkout's templates at runtime instead of embedding
// them; see the `assets` crate for the rationale.
util::fs_embed! {
    struct Assets,
    crate_relative = "src/templates",
    root_relative = "crates/agent/src/templates",
    include = ["*.hbs"],
}

pub struct Templates(Handlebars<'static>);

impl Templates {
    pub fn new() -> Arc<Self> {
        let mut handlebars = Handlebars::new();
        handlebars.set_strict_mode(true);
        handlebars.register_helper("contains", Box::new(contains));
        handlebars.register_embed_templates::<Assets>().unwrap();
        Arc::new(Self(handlebars))
    }
}

pub trait Template: Sized {
    const TEMPLATE_NAME: &'static str;

    fn render(&self, templates: &Templates) -> Result<String>
    where
        Self: Serialize + Sized,
    {
        Ok(templates.0.render(Self::TEMPLATE_NAME, self)?)
    }
}

#[derive(Serialize)]
pub struct SystemPromptTemplate<'a> {
    #[serde(flatten)]
    pub project: &'a prompt_store::ProjectContext,
    pub available_tools: Vec<SharedString>,
    pub model_name: Option<String>,
    pub date: String,
    /// Contents of the user-global `~/.config/zed/AGENTS.md` file (or the
    /// platform equivalent), if present and non-empty.
    pub user_agents_md: Option<SharedString>,
    /// Whether agent-run terminal commands are wrapped in an OS-level
    /// sandbox for this thread. When `true` — and the `terminal` tool is
    /// in `available_tools` — the rendered prompt describes the sandbox's
    /// read/write/network rules and the per-command flags the model can
    /// request to relax them. Otherwise the prompt omits the sandbox
    /// section entirely.
    pub sandboxing: bool,
    /// Whether the host is Linux. The writable-temp story differs by
    /// platform (Linux exposes an ephemeral `tmpfs` over `/tmp`; other
    /// platforms provide a persistent per-thread `$TMPDIR`), so the sandbox
    /// section describes the right one rather than advertising a `$TMPDIR`
    /// that doesn't behave as stated.
    pub is_linux: bool,
    /// Whether sandboxed terminal commands run through WSL on Windows.
    pub is_windows: bool,
}

impl Template for SystemPromptTemplate<'_> {
    const TEMPLATE_NAME: &'static str = "system_prompt.hbs";
}

/// Returns a short mode-specific framing fragment for the given profile, or
/// `None` for profiles without special instructions (custom profiles and
/// `minimal`).
///
/// Kept as a rendered fragment rather than a `system_prompt.hbs` section so the
/// mode copy lives beside the template without adding a new embedded asset
/// (new `.hbs` files are silently skipped on incremental rebuilds).
pub fn mode_framing(profile_id: &str) -> Option<&'static str> {
    match profile_id {
        builtin_profiles::READ => Some(
            "## Agent mode: read\n\n\
             You have full read access but cannot make changes. You may inspect \
             the codebase, run the terminal, use the debugger to observe state \
             (without modifying it), and ask the user questions — but you must \
             not edit, create, move, or delete any files.",
        ),
        builtin_profiles::WRITE => Some(
            "## Agent mode: write\n\n\
             You may make changes to the project, but you cannot execute \
             anything: you have no terminal and no debugger.",
        ),
        builtin_profiles::EXECUTE => Some(
            "## Agent mode: execute\n\n\
             You have full autonomy: you may edit files, run the terminal, and \
             use the debugger. Route write and network git operations \
             (`commit`, `checkout`, `switch`, `branch`, `fetch`, `pull`, \
             `merge`, `push`, `tag`) through the `git` tool so its \
             per-operation permissions gate merges and pushes into protected \
             refs; use `terminal` for git commands the tool does not model \
             (e.g. `git worktree add`, `git status`) and for build/test/run \
             commands.",
        ),
        builtin_profiles::DEBUG => Some(
            "## Agent mode: debug\n\n\
             Work a tight diagnose-fix-verify loop: scaffold a minimal \
             reproduction, ask the user to replicate it, apply a fix, then ask \
             whether the issue is resolved — repeating until it is. For rebuilds \
             use the `remote-compiler` skill; for debugger-tool acceptance runs \
             use the `debugger-suite` skill.",
        ),
        _ => None,
    }
}

/// The planning overlay, layered on top of whichever base profile is active.
/// Unlike the old `plan` profile (a read-only permission tier), planning is
/// permission-neutral: the base profile still governs the tool set, so the
/// model may author plan files with the editor tools its base profile grants.
pub fn plan_framing() -> &'static str {
    "## Plan mode\n\n\
     You are in plan mode, assuming the **researcher** role. Call `switch_role` with `role: \"researcher\"` so the switch is recorded in the thread. Always load the `plan-manager` skill and draft or \
     edit plans in `plans/`. Your base-mode permissions still apply, so you \
     may write plan files with whatever editor tools your base profile grants. \
     Before finalizing a plan, state which crate tags it touches (e.g. `dap`, \
     `browser_tools`), map those tags to validation suites with \
     `python zed-debugger-demo/zed-tools/loop/run-suites.py --tags <tags>`, run \
     each returned suite, and cite the results in the plan. Route write and \
     network git operations through the `git` tool where available; its \
     per-operation permissions gate merges and pushes into protected refs. \
     When you author a new plan, also emit a structured JSON artifact next to \
     the markdown (`plans/<folder>/<id>.artifact.json`) with `id`, `repo`, \
     `priority`, `thread`, `summary`, `phases` (each a `title`, `gated`, \
     `acceptance` list, and `falsifying`), `blocked_by`, and `surfaces`; a gated \
     phase must carry a `falsifying` condition."
}

/// The execution overlay for a plan's driver thread. Unlike the coordinator
/// (which only manages plans), the driver also executes: it orchestrates each
/// node by spawning a role-scoped sub-agent and validating its artifact.
pub fn plan_driver_framing() -> String {
    let mut framing = String::from(
        "## Plan driver\n\n\
         You are the driver thread executing a plan. Always load the `plan-manager`, \
         `dev-flow`, and `plan-driver` skills. Your job is to orchestrate, not to do \
         the work yourself. Drive the route the forced plan-state banner names:\n\n\
         - `graph coordinate` decides the next node and role.\n\
         - For an agent-run node (`plan`, `claim`/`fork`, `implement`, `accept`), \
         delegate the work to a role-scoped sub-agent via `spawn_agent`: set the \
         sub-agent's `tools` to the role's allowlist below, put the full task and \
         plan context in the message, and wait for its final message — that message \
         is the node's artifact.\n\
         - Validate the artifact, then `graph advance <node> <artifact>` and loop.\n\
         - `verify`/`compile` are deterministic: run `zed-verify`/`remote-compiler` \
         yourself on the compiler VM — do not spawn a sub-agent for them.\n\
         - `merge`/`release`/`complete` are human gates: STOP and ask the operator; \
         never auto-advance past them.\n\
         Mark the plan's `## Checklist` items as each completes (in the same edit, \
         never in bulk). Propose plan amendments as edit-file diffs the operator \
         accepts — never rewrite or complete the plan unilaterally. Route write and \
         network git operations through the `git` tool where available; its \
         per-operation permissions gate merges and pushes into protected refs.\n\n\
         Role-scoped sub-agent tool allowlists:\n",
    );
    for role in [
        "researcher",
        "thread-coordinator",
        "implementer",
        "deterministic-verifier",
        "agent-verifier",
    ] {
        framing.push_str(&format!(
            "- {role}: {}\n",
            role_tool_allowlist(role).join(", ")
        ));
    }
    framing
}

/// The tool names a role-scoped sub-agent may use, for driver-thread
/// orchestration (this plan, Phase 8). A sub-agent spawned with this allowlist
/// can only invoke the listed tools (plan 1.33 Phase 6).
pub fn role_tool_allowlist(role: &str) -> &'static [&'static str] {
    match role {
        "researcher" => &[
            "read_file",
            "grep",
            "list_directory",
            "find_path",
            "find_references",
            "get_code_actions",
            "go_to_definition",
            "list_agents_and_models",
            "diagnostics",
            "thread_search",
            "memory",
            "fetch",
            "skill",
            "search_web",
            "graph",
            "switch_role",
            "write_file",
            "edit_file",
            "create_directory",
            "move_path",
            "copy_path",
            "spawn_agent",
            "ask_user",
        ],
        "orchestrator" => &[
            "read_file",
            "grep",
            "list_directory",
            "find_path",
            "list_agents_and_models",
            "thread_search",
            "memory",
            "skill",
            "graph",
            "switch_role",
            "terminal",
            "git",
            "create_directory",
            "write_file",
            "edit_file",
            "spawn_agent",
            "composer",
        ],
        "thread-coordinator" => &[
            "read_file",
            "grep",
            "list_directory",
            "find_path",
            "list_agents_and_models",
            "thread_search",
            "memory",
            "graph",
            "switch_role",
            "terminal",
            "git",
            "create_directory",
            "write_file",
            "spawn_agent",
        ],
        "implementer" => &[
            "read_file",
            "grep",
            "list_directory",
            "find_path",
            "find_references",
            "get_code_actions",
            "go_to_definition",
            "list_agents_and_models",
            "diagnostics",
            "thread_search",
            "memory",
            "skill",
            "search_web",
            "graph",
            "switch_role",
            "write_file",
            "edit_file",
            "create_directory",
            "delete_path",
            "move_path",
            "copy_path",
            "rename_symbol",
            "apply_code_action",
            "git",
            "terminal",
            "debugger",
            "spawn_agent",
        ],
        "deterministic-verifier" => &[
            "read_file",
            "grep",
            "list_directory",
            "find_path",
            "list_agents_and_models",
            "thread_search",
            "memory",
            "graph",
            "switch_role",
            "terminal",
            "wait_for_report",
            "diagnostics",
        ],
        "agent-verifier" => &[
            "read_file",
            "grep",
            "list_directory",
            "find_path",
            "list_agents_and_models",
            "thread_search",
            "memory",
            "graph",
            "switch_role",
            "terminal",
            "wait_for_report",
            "spawn_agent",
        ],
        _ => &[
            "read_file",
            "grep",
            "list_directory",
            "graph",
            "switch_role",
        ],
    }
}

/// The role a dev-flow node requires (1.23's taxonomy, consumed by 1.31's forced
/// consultation). `promote` runs as the orchestrator; `claim`/`fork` as the
/// thread-coordinator.
pub fn role_for_node(node: &str) -> &'static str {
    match node {
        "plan" => "researcher",
        "promote" => "orchestrator",
        "claim" | "fork" => "thread-coordinator",
        "verify" | "compile" => "deterministic-verifier",
        "accept" => "agent-verifier",
        "merge" | "release" | "complete" => "human-in-the-loop",
        _ => "implementer",
    }
}

/// The badge's human-facing label for a role: a lower-kebab role like
/// `thread-coordinator` becomes title case (`Thread Coordinator`).
pub fn role_display_name(role: &str) -> String {
    role.split('-')
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The always-visible badge label for an optional role: the role's display
/// name, or a neutral placeholder when the thread has no active role.
pub fn role_label(role: Option<&str>) -> String {
    match role {
        Some(role) => role_display_name(role),
        None => "\u{2014}".to_string(),
    }
}

/// The forced-consultation overlay (plan 1.31, Layer 1). When a thread is
/// executing a plan the harness computes `graph coordinate` and injects this
/// banner into every request, so the next node and the role it requires are
/// always in context and cannot be overlooked.
pub fn plan_state_framing(next_node: &str, done: &[String], status: Option<&str>) -> String {
    let done = if done.is_empty() {
        "none".to_string()
    } else {
        done.join(", ")
    };
    let status_line = status
        .map(|status| format!("- Status: {status}\n"))
        .unwrap_or_default();
    format!(
        "## Plan state (forced)\n\n\
         You are executing a plan through the dev-flow graph. The graph is the \
         source of truth for the next step — do not ask the user what to do next \
         between agent-run nodes.\n\n\
         - Done: {done}\n\
         - Next node: `{next_node}`\n\
         - Role to assume: {role}\n\
         {status_line}\n\
         Before any non-read tool, call `graph coordinate` on the plan's \
         `progress.json`. Call `switch_role` with the role the node names (and `node` \
         set to `{next_node}`), then `graph advance` with the artifact. Pause only at a \
         human gate (`merge`/`release`/`complete`) or a `pause`/`stop` from `coordinate`.",
        role = role_for_node(next_node),
    )
}

/// The REA (reverse-engineering) overlay. Unlike plan mode (framing-only),
/// the `rea_mode` toggle also exposes the `rea` context server's tools; this
/// text only tells the model how to use them.
pub fn rea_framing() -> &'static str {
    "## REA mode\n\n\
     You have REA (reverse-engineering) tools available. Load the \
     `reverse-engineer-anything` skill and follow its workflow: pick the \
     tool that directly answers the question, cite the Evidence each result \
     returns, and state each conclusion's coverage and limitations. Analysis \
     runs locally on the `rea` host."
}

/// The sub-agent overlay. A sub-agent is spawned for one task and only its
/// final message reaches the parent, so it must execute the task and report
/// back rather than explore, narrate, or re-derive the parent's context.
pub fn subagent_framing() -> &'static str {
    "## Sub-agent\n\n\
     You are a sub-agent spawned by Serenity to complete one \
     specific task. The user message contains that task and any context you \
     need. Do exactly that task and report the result concisely. Your final \
     message is all the parent agent receives, so make it a direct answer or \
     result, not a narrative of your process. Do not explore the codebase, \
     make changes, or re-derive the parent's work unless the task explicitly \
     asks for it."
}

/// Handlebars helper for checking if an item is in a list
fn contains(
    h: &handlebars::Helper,
    _: &handlebars::Handlebars,
    _: &handlebars::Context,
    _: &mut handlebars::RenderContext,
    out: &mut dyn handlebars::Output,
) -> handlebars::HelperResult {
    let list = h
        .param(0)
        .and_then(|v| v.value().as_array())
        .ok_or_else(|| {
            handlebars::RenderError::new("contains: missing or invalid list parameter")
        })?;
    let query = h.param(1).map(|v| v.value()).ok_or_else(|| {
        handlebars::RenderError::new("contains: missing or invalid query parameter")
    })?;

    if list.contains(query) {
        out.write("true")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mode_framing() {
        assert!(
            mode_framing(builtin_profiles::READ)
                .unwrap()
                .contains("cannot make changes")
        );
        assert!(
            mode_framing(builtin_profiles::WRITE)
                .unwrap()
                .contains("no terminal")
        );
        assert!(
            mode_framing(builtin_profiles::DEBUG)
                .unwrap()
                .contains("remote-compiler")
        );
        assert!(mode_framing(builtin_profiles::EXECUTE).is_some());
        assert!(mode_framing("custom").is_none());
        assert!(mode_framing(builtin_profiles::MINIMAL).is_none());
        assert!(plan_framing().contains("plan-manager"));
        assert!(plan_framing().contains("base-mode permissions"));
        assert!(plan_framing().contains("researcher"));
        assert!(!plan_framing().contains("dev-flow"));
        assert!(plan_driver_framing().contains("plan-manager"));
        assert!(plan_driver_framing().contains("dev-flow"));
        assert!(plan_driver_framing().contains("driver thread"));
    }

    #[test]
    fn test_plan_state_framing_and_roles() {
        assert_eq!(role_for_node("plan"), "researcher");
        assert_eq!(role_for_node("promote"), "orchestrator");
        assert_eq!(role_for_node("claim"), "thread-coordinator");
        assert_eq!(role_for_node("fork"), "thread-coordinator");
        assert_eq!(role_for_node("verify"), "deterministic-verifier");
        assert_eq!(role_for_node("compile"), "deterministic-verifier");
        assert_eq!(role_for_node("accept"), "agent-verifier");
        assert_eq!(role_for_node("merge"), "human-in-the-loop");
        assert_eq!(role_for_node("implement"), "implementer");

        let framing = plan_state_framing(
            "accept",
            &["plan".to_string(), "implement".to_string()],
            None,
        );
        assert!(framing.contains("Next node: `accept`"));
        assert!(framing.contains("Role to assume: agent-verifier"));
        assert!(framing.contains("plan, implement"));
        assert!(!framing.contains("- Status:"));

        let with_status = plan_state_framing("accept", &["plan".to_string()], Some("retry it"));
        assert!(with_status.contains("- Status: retry it"));
    }

    #[test]
    fn test_role_display_name() {
        assert_eq!(role_display_name("researcher"), "Researcher");
        assert_eq!(
            role_display_name("thread-coordinator"),
            "Thread Coordinator"
        );
        assert_eq!(
            role_display_name("deterministic-verifier"),
            "Deterministic Verifier"
        );
        assert_eq!(role_display_name("human-in-the-loop"), "Human In The Loop");
        assert_eq!(role_display_name("implementer"), "Implementer");
        assert_eq!(role_label(Some("implementer")), "Implementer");
        assert_eq!(role_label(None), "\u{2014}");
    }

    #[test]
    fn test_role_tool_allowlist_is_valid_and_role_appropriate() {
        for role in [
            "researcher",
            "orchestrator",
            "thread-coordinator",
            "implementer",
            "deterministic-verifier",
            "agent-verifier",
        ] {
            let tools = role_tool_allowlist(role);
            assert!(!tools.is_empty(), "{role} has an empty allowlist");
            for tool in tools {
                assert!(
                    crate::ALL_TOOL_NAMES.contains(tool),
                    "unknown tool {tool:?} in {role} allowlist"
                );
            }
        }

        // An implementer mutates source; a verifier does not.
        assert!(role_tool_allowlist("implementer").contains(&"edit_file"));
        assert!(role_tool_allowlist("implementer").contains(&"git"));
        assert!(role_tool_allowlist("implementer").contains(&"write_file"));
        assert!(!role_tool_allowlist("deterministic-verifier").contains(&"edit_file"));
        assert!(!role_tool_allowlist("deterministic-verifier").contains(&"git"));
    }

    #[test]
    fn test_orchestrator_allowlist_can_load_skills_and_edit_plans() {
        // A nested orchestrator sub-agent loads the dev-flow skills and
        // proposes plan amendments, so it needs `skill` and `edit_file`.
        let orchestrator = role_tool_allowlist("orchestrator");
        assert!(orchestrator.contains(&"skill"));
        assert!(orchestrator.contains(&"edit_file"));
        assert!(orchestrator.contains(&"spawn_agent"));

        // A nested orchestrator pauses its own plan on a break predicate, so it
        // needs `composer` (the `pause` operation).
        assert!(orchestrator.contains(&"composer"));

        // Only the orchestrator gained these; thread-coordinator is unchanged.
        let coordinator = role_tool_allowlist("thread-coordinator");
        assert!(!coordinator.contains(&"skill"));
        assert!(!coordinator.contains(&"edit_file"));
        assert!(!coordinator.contains(&"composer"));
    }

    #[test]
    fn test_plan_driver_framing_guides_orchestration() {
        let framing = plan_driver_framing();

        // The driver delegates agent-run nodes instead of doing them itself.
        assert!(
            framing.contains("spawn_agent"),
            "framing must instruct delegation"
        );
        assert!(
            framing.contains("graph advance"),
            "framing must instruct graph advancement"
        );
        assert!(
            framing.contains("human gates"),
            "framing must halt at human gates"
        );
        assert!(
            framing.contains("wait for its final message"),
            "framing must await the sub-agent"
        );
        assert!(
            framing.contains("plan-driver"),
            "framing must load the plan-driver skill"
        );

        // Every role's allowlist is spelled out so the driver can scope sub-agents.
        for role in [
            "researcher",
            "thread-coordinator",
            "implementer",
            "deterministic-verifier",
            "agent-verifier",
        ] {
            assert!(
                framing.contains(&format!("- {role}: ")),
                "framing must list the {role} allowlist"
            );
        }

        // The implementer allowlist must include source mutation; the verifier
        // allowlist must include report waiting, never mutation.
        assert!(framing.contains("edit_file"));
        assert!(framing.contains("wait_for_report"));
    }

    #[test]
    fn test_system_prompt_template() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();
        assert!(rendered.contains("You are Serenity"));
        assert!(rendered.contains("Today's Date: 2026-01-01"));
        assert!(rendered.contains("## Fixing Diagnostics"));
        assert!(rendered.contains("test-model"));
    }

    #[test]
    fn test_system_prompt_renders_user_agents_md_before_project_rules() {
        use prompt_store::{ProjectContext, RulesFileContext, WorktreeContext};
        use util::rel_path::RelPath;

        let worktrees = vec![WorktreeContext {
            root_name: "my-project".to_string(),
            abs_path: std::path::Path::new("/tmp/my-project").into(),
            rules_file: Some(RulesFileContext {
                path_in_worktree: RelPath::from_unix_str("AGENTS.md").unwrap().into(),
                text: "project-specific guidance".to_string(),
                project_entry_id: 1,
            }),
        }];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: Some("always be concise".into()),
            sandboxing: false,
            is_linux: false,
            is_windows: false,
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("### Personal `AGENTS.md`"));
        assert!(rendered.contains("always be concise"));
        assert!(rendered.contains("### Project Rules"));
        assert!(rendered.contains("project-specific guidance"));

        let personal_idx = rendered.find("### Personal `AGENTS.md`").unwrap();
        let project_idx = rendered.find("### Project Rules").unwrap();
        assert!(
            personal_idx < project_idx,
            "personal AGENTS.md should render before project rules so project rules can override it"
        );
    }

    #[test]
    fn test_system_prompt_omits_sandbox_section_when_sandboxing_disabled() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();
        assert!(!rendered.contains("## Terminal sandbox"));
        assert!(!rendered.contains("allow_hosts"));
    }

    #[test]
    fn test_system_prompt_renders_sandbox_section_with_worktrees_when_enabled() {
        use prompt_store::{ProjectContext, WorktreeContext};

        let worktrees = vec![
            WorktreeContext {
                root_name: "alpha".to_string(),
                abs_path: std::path::Path::new("/tmp/alpha").into(),
                rules_file: None,
            },
            WorktreeContext {
                root_name: "beta".to_string(),
                abs_path: std::path::Path::new("/tmp/beta").into(),
                rules_file: None,
            },
        ];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: false,
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("## Terminal sandbox"));
        assert!(rendered.contains("`/tmp/alpha`"));
        assert!(rendered.contains("`/tmp/beta`"));
        assert!(rendered.contains("allow_hosts"));
        assert!(rendered.contains("allow_all_hosts: true"));
        assert!(rendered.contains("fs_write_paths"));
        assert!(rendered.contains("allow_fs_write_all: true"));
        assert!(rendered.contains("unsandboxed: true"));
        assert!(rendered.contains("`.git` directories remain protected"));
        assert!(rendered.contains("Git metadata writes are never grantable inside the sandbox"));
        assert!(rendered.contains("request `unsandboxed: true` with a reason"));
        assert!(rendered.contains("git --no-optional-locks status"));
        assert!(rendered.contains("for the rest of the thread"));
        // macOS tolerates granting a not-yet-existing path, so the
        // existing-directory requirement must not be stated there; the
        // `create_directory` flow is the preferred guidance instead.
        assert!(!rendered.contains("Each path must be an existing directory"));
        assert!(rendered.contains("first create it with the `create_directory` tool"));
    }

    #[test]
    fn test_system_prompt_linux_sandbox_section_omits_tmpdir() {
        use prompt_store::{ProjectContext, WorktreeContext};

        let worktrees = vec![WorktreeContext {
            root_name: "alpha".to_string(),
            abs_path: std::path::Path::new("/tmp/alpha").into(),
            rules_file: None,
        }];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: true,
            is_windows: false,
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("## Terminal sandbox"));
        // On Linux we must not advertise the special persistent `$TMPDIR`.
        assert!(!rendered.contains("$TMPDIR"));
        assert!(rendered.contains("`/tmp` is writable"));
        assert!(rendered.contains("`/tmp/alpha`"));
        // Linux write grants must already exist (bwrap binds existing paths).
        assert!(rendered.contains("Each path must be an existing directory"));
        assert!(rendered.contains("first create it with the `create_directory` tool"));
    }

    #[test]
    fn test_system_prompt_windows_sandbox_section_rejects_host_specific_network() {
        use prompt_store::{ProjectContext, WorktreeContext};

        let worktrees = vec![WorktreeContext {
            root_name: "alpha".to_string(),
            abs_path: std::path::Path::new("C:/Users/me/project").into(),
            rules_file: None,
        }];
        let project = ProjectContext::new(worktrees);
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: true,
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("commands run inside WSL under Bubblewrap"));
        assert!(rendered.contains("Protected Git metadata remains read-only"));
        assert!(rendered.contains("do not use this on Windows"));
        assert!(rendered.contains("such requests are rejected"));
        assert!(rendered.contains("allow_all_hosts: true"));
        assert!(rendered.contains("git --no-optional-locks status"));
        // Out-of-project `create_directory` grants aren't supported on Windows,
        // so the prompt must not recommend that flow; it suggests granting the
        // nearest existing parent instead.
        assert!(rendered.contains("Each path must be an existing directory"));
        assert!(rendered.contains("nearest existing parent directory"));
        assert!(!rendered.contains("first create it with the `create_directory` tool"));
    }

    #[test]
    fn test_system_prompt_sandbox_section_handles_zero_worktrees() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into(), "terminal".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: false,
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(rendered.contains("## Terminal sandbox"));
        assert!(rendered.contains("No project directories are currently writable"));
    }

    #[test]
    fn test_system_prompt_omits_sandbox_section_when_terminal_tool_unavailable() {
        // A profile can disable the terminal tool entirely; the prompt must not
        // describe a sandboxed `terminal` tool the model doesn't have.
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: true,
            is_linux: false,
            is_windows: false,
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(!rendered.contains("## Terminal sandbox"));
        assert!(!rendered.contains("allow_hosts"));
    }

    #[test]
    fn test_system_prompt_omits_user_agents_md_section_when_absent() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();
        assert!(!rendered.contains("### Personal `AGENTS.md`"));
    }

    #[test]
    fn test_system_prompt_does_not_render_legacy_zed_rules_section() {
        let project = prompt_store::ProjectContext::default();
        let template = SystemPromptTemplate {
            project: &project,
            available_tools: vec!["echo".into()],
            model_name: Some("test-model".to_string()),
            date: "2026-01-01".to_string(),
            user_agents_md: None,
            sandboxing: false,
            is_linux: false,
            is_windows: false,
        };
        let templates = Templates::new();
        let rendered = template.render(&templates).unwrap();

        assert!(!rendered.contains("The user has specified the following rules"));
        assert!(!rendered.contains("Rules title:"));
    }
}
