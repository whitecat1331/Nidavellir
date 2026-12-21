//! Keyring-backed secret handling for the agent, with a hard
//! **use-not-read** invariant: no operation ever returns a secret value to
//! the model.
//!
//! The OS keyring is the only at-rest store. The standalone `secretsh` helper
//! owns all keychain access — `store`/`rotate` prompt for the value in a
//! visible terminal (echo disabled at the termios level), `run` and `delete`
//! resolve by name, and `exists` lets this tool gate mutations — so a secret
//! value never enters the Zed process at all. The model sees a *name* and the
//! command's output, never the value.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::FutureExt as _;
use gpui::{App, AsyncApp, BackgroundExecutor, SharedString, Task};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::thread::{ThreadEnvironment, ToolPermissionContext};
use crate::{AgentTool, SecretAuditEvent, ThreadsDatabase, ToolCallEventStream, ToolInput};
use agent_client_protocol::schema::v1 as acp;
use language_model::LanguageModelToolResultContent;
use util::ResultExt as _;

/// How long to wait for the human to type the secret into the masked prompt.
const STORE_PROMPT_TIMEOUT: Duration = Duration::from_secs(180);

/// How long the fork waits for a single non-interactive `secretsh` probe
/// (`exists` / `delete`) before treating the OS keyring as unavailable. The
/// `secretsh` helper bounds its own keyring I/O, but this is the fork-side
/// backstop against a wedged helper or a hung D-Bus daemon.
const KEYRING_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// One `secret-tool` invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SecretOperation {
    /// List stored secret names (names only, never values).
    List,
    /// Prompt the human to store a new secret value (never supplied by the model).
    Store,
    /// Run a command with the named secret injected (stdin, or a single env var).
    Run,
    /// Delete a stored secret.
    Delete,
    /// Prompt the human to replace an existing secret value.
    Rotate,
}

impl SecretOperation {
    fn as_str(&self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Store => "store",
            Self::Run => "run",
            Self::Delete => "delete",
            Self::Rotate => "rotate",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SecretToolInput {
    /// The operation to perform.
    pub operation: SecretOperation,
    /// The secret name (store/run/delete/rotate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional purpose description stored alongside the secret (store/rotate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Program to run with the secret injected (run only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    /// Arguments for `program` (run only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Inject the secret into this environment variable instead of stdin (run only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_var: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SecretToolOutput {
    Success { message: String },
    Error { error: String },
}

impl From<SecretToolOutput> for LanguageModelToolResultContent {
    fn from(value: SecretToolOutput) -> Self {
        match value {
            SecretToolOutput::Success { message } => message.into(),
            SecretToolOutput::Error { error } => error.into(),
        }
    }
}

pub struct SecretTool {
    environment: Rc<dyn ThreadEnvironment>,
}

impl SecretTool {
    pub fn new(environment: Rc<dyn ThreadEnvironment>) -> Self {
        Self { environment }
    }
}

impl AgentTool for SecretTool {
    type Input = SecretToolInput;
    type Output = SecretToolOutput;

    const NAME: &'static str = "secret-tool";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Execute
    }

    fn allow_in_restricted_mode() -> bool {
        false
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => format!("secret-tool {}", input.operation.as_str()).into(),
            Err(_) => "Running secret-tool operation".into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let environment = self.environment.clone();
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|error| SecretToolOutput::Error {
                    error: format!("Failed to receive secret-tool input: {error}"),
                })?;
            run_operation(input, environment, event_stream, cx).await
        })
    }
}

async fn run_operation(
    input: SecretToolInput,
    environment: Rc<dyn ThreadEnvironment>,
    event_stream: ToolCallEventStream,
    cx: &mut AsyncApp,
) -> Result<SecretToolOutput, SecretToolOutput> {
    match input.operation {
        SecretOperation::List => list(cx).await,
        SecretOperation::Store => {
            let name = required_name(&input)?;
            validate_name(&name)?;
            if matches!(
                probe_secret(cx, &name)
                    .await
                    .map_err(|error| SecretToolOutput::Error { error })?,
                SecretPresence::Present
            ) {
                return Err(SecretToolOutput::Error {
                    error: format!(
                        "A secret named {name:?} already exists; use `rotate` to change it."
                    ),
                });
            }
            let message = run_masked_prompt(
                "store",
                &name,
                input.description.as_deref(),
                environment,
                &event_stream,
                cx,
            )
            .await?;
            record_event(cx, &name, "store", &event_stream).await?;
            Ok(SecretToolOutput::Success { message })
        }
        SecretOperation::Rotate => {
            let name = required_name(&input)?;
            validate_name(&name)?;
            if matches!(
                probe_secret(cx, &name)
                    .await
                    .map_err(|error| SecretToolOutput::Error { error })?,
                SecretPresence::Missing
            ) {
                return Err(SecretToolOutput::Error {
                    error: format!("No secret named {name:?} is stored; use `store` first."),
                });
            }
            let message = run_masked_prompt(
                "rotate",
                &name,
                input.description.as_deref(),
                environment,
                &event_stream,
                cx,
            )
            .await?;
            record_event(cx, &name, "rotate", &event_stream).await?;
            Ok(SecretToolOutput::Success { message })
        }
        SecretOperation::Delete => {
            let name = required_name(&input)?;
            validate_name(&name)?;
            if matches!(
                probe_secret(cx, &name)
                    .await
                    .map_err(|error| SecretToolOutput::Error { error })?,
                SecretPresence::Missing
            ) {
                return Err(SecretToolOutput::Error {
                    error: format!("No secret named {name:?} is stored."),
                });
            }
            let result = run_secretsh(cx, &["delete", name.as_str()])
                .await
                .map_err(|error| SecretToolOutput::Error { error })?;
            if result.exit_code != Some(0) {
                return Err(SecretToolOutput::Error {
                    error: if result.combined.is_empty() {
                        format!("deleting {name:?} failed")
                    } else {
                        result.combined
                    },
                });
            }
            record_event(cx, &name, "delete", &event_stream).await?;
            Ok(SecretToolOutput::Success {
                message: format!("deleted {name:?}"),
            })
        }
        SecretOperation::Run => {
            let name = required_name(&input)?;
            validate_name(&name)?;
            let program = input
                .program
                .clone()
                .ok_or_else(|| SecretToolOutput::Error {
                    error: "`run` requires a `program`.".into(),
                })?;
            if program.is_empty() {
                return Err(SecretToolOutput::Error {
                    error: "`program` must not be empty.".into(),
                });
            }
            if matches!(
                probe_secret(cx, &name)
                    .await
                    .map_err(|error| SecretToolOutput::Error { error })?,
                SecretPresence::Missing
            ) {
                return Err(SecretToolOutput::Error {
                    error: format!("No secret named {name:?} is stored."),
                });
            }
            if !consumer_is_allowed(&name, &program, &input.args)
                .map_err(|error| SecretToolOutput::Error { error })?
            {
                return Err(SecretToolOutput::Error {
                    error: format!(
                        "consumer {program:?} is not allow-listed for secret {name:?}; \
                         the operator must register it in the consumer registry before this secret can be used"
                    ),
                });
            }
            authorize_run(&name, &program, &event_stream, cx).await?;
            let output = run_secret_command(&name, &program, &input.args, input.env_var.as_deref())
                .await
                .map_err(|error| SecretToolOutput::Error { error })?;
            record_event(cx, &name, "run", &event_stream).await?;
            Ok(SecretToolOutput::Success { message: output })
        }
    }
}

fn required_name(input: &SecretToolInput) -> Result<String, SecretToolOutput> {
    input.name.clone().ok_or_else(|| SecretToolOutput::Error {
        error: format!("`{}` requires a secret `name`.", input.operation.as_str()),
    })
}

/// A secret name becomes the keyring entry name and is embedded in the
/// `secretsh store <name>` shell command string, so it is restricted to a
/// character set with no shell metacharacters.
fn validate_name(name: &str) -> Result<(), SecretToolOutput> {
    let valid = !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.');
    if valid {
        Ok(())
    } else {
        Err(SecretToolOutput::Error {
            error: format!(
                "Invalid secret name {name:?}: use 1–128 ASCII letters, digits, `_`, `-`, or `.`."
            ),
        })
    }
}

/// Single-quote a value for embedding in a `secretsh` shell command string.
/// The description is user/model-supplied free text, so it cannot be
/// interpolated raw.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

async fn list(cx: &mut AsyncApp) -> Result<SecretToolOutput, SecretToolOutput> {
    let names = enumerated_names(cx).await?;
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        let description = description_for(cx, &name).await?;
        entries.push((name, description));
    }
    let message = if entries.is_empty() {
        "no secrets are stored yet".to_string()
    } else {
        render_list(entries)
    };
    Ok(SecretToolOutput::Success { message })
}

/// The set of stored secret names, from the helper's true keyring enumeration
/// when the platform supports it, otherwise from the audit-log registry.
async fn enumerated_names(cx: &mut AsyncApp) -> Result<Vec<String>, SecretToolOutput> {
    // Prefer the helper's true keyring enumeration. Exit 3 means this platform
    // has no enumeration support yet; fall back to the audit-log registry.
    let enumerated = run_secretsh(cx, &["list"])
        .await
        .map_err(|error| SecretToolOutput::Error { error })?;
    match enumerated.exit_code {
        Some(0) => {
            return Ok(enumerated
                .combined
                .lines()
                .map(|line| line.trim())
                .filter(|line| !line.is_empty())
                .map(|line| line.to_string())
                .collect());
        }
        Some(3) => {}
        _ => {
            return Err(SecretToolOutput::Error {
                error: if enumerated.combined.is_empty() {
                    "the OS keyring could not be read".to_string()
                } else {
                    enumerated.combined
                },
            });
        }
    }

    let database = connect_db(cx).await?;
    let events = database
        .recent_secret_audit_events(10000)
        .await
        .map_err(|error| SecretToolOutput::Error {
            error: format!("Failed to list stored secrets: {error}"),
        })?;

    // The audit log is the name registry; derive the distinct names and drop
    // any whose keyring entries were removed outside this tool. A locked or
    // unresponsive keyring is an error here, never a partial list.
    let mut present: Vec<String> = Vec::new();
    for event in events {
        if present.contains(&event.secret_name) {
            continue;
        }
        match probe_secret(cx, &event.secret_name).await {
            Ok(SecretPresence::Present) => present.push(event.secret_name),
            Ok(SecretPresence::Missing) => {}
            Err(error) => {
                return Err(SecretToolOutput::Error {
                    error: format!("keyring unavailable: {error}"),
                });
            }
        }
    }
    present.sort();
    Ok(present)
}

/// Fetch a secret's stored description, if any. A missing or unreadable entry
/// is not an error for listing — the bare name is rendered instead.
async fn description_for(
    cx: &mut AsyncApp,
    name: &str,
) -> Result<Option<String>, SecretToolOutput> {
    let result = run_secretsh(cx, &["attributes", name])
        .await
        .map_err(|error| SecretToolOutput::Error { error })?;
    if result.exit_code != Some(0) {
        return Ok(None);
    }
    let description = result.combined.trim().to_string();
    Ok((!description.is_empty()).then_some(description))
}

/// Render `name — description` for described secrets and the bare name
/// otherwise, one per line.
fn render_list(entries: Vec<(String, Option<String>)>) -> String {
    entries
        .into_iter()
        .map(|(name, description)| match description {
            Some(description) => format!("{name} — {description}"),
            None => name,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn connect_db(cx: &mut AsyncApp) -> Result<Arc<ThreadsDatabase>, SecretToolOutput> {
    cx.update(|cx| ThreadsDatabase::connect(cx))
        .await
        .map_err(|error| SecretToolOutput::Error {
            error: format!("Failed to connect to the thread database: {error}"),
        })
}

enum SecretPresence {
    Present,
    Missing,
}

/// Probe whether a named secret exists, distinguishing "missing" from "keyring
/// unavailable". Bounded by the fork-side timeout so a locked or unresponsive
/// keyring can never wedge a tool call.
async fn probe_secret(cx: &mut AsyncApp, name: &str) -> Result<SecretPresence, String> {
    let result = run_secretsh(cx, &["exists", name]).await?;
    match result.exit_code {
        Some(0) => Ok(SecretPresence::Present),
        Some(1) => Ok(SecretPresence::Missing),
        _ => Err(if result.combined.is_empty() {
            format!("the OS keyring could not be read for {name:?}")
        } else {
            result.combined
        }),
    }
}

/// Ask the human to confirm the command before it runs with the named secret
/// injected. This is the control that prevents the model from exfiltrating the
/// value by pointing `run` at an arbitrary command: the user sees the exact
/// program and the secret name before it is allowed to proceed.
async fn authorize_run(
    name: &str,
    program: &str,
    event_stream: &ToolCallEventStream,
    cx: &mut AsyncApp,
) -> Result<(), SecretToolOutput> {
    let title = format!("Run `{program}` with secret `{name}` injected");
    let context = ToolPermissionContext::new(SecretTool::NAME, vec![program.to_string()]);
    cx.update(|cx| event_stream.authorize(title, context, cx))
        .await
        .map_err(|error| SecretToolOutput::Error {
            error: format!("Secret run cancelled: {error}"),
        })
}

/// Spawn `secretsh <verb> <name>` (`verb` is `store` or `rotate`) in a terminal
/// and attach that terminal to this tool call as a `ToolCallContent::Terminal`,
/// so the conversation renders it inline (and auto-expands it) for the human to
/// type into. Returns the helper's success line (length + keyed fingerprint).
async fn run_masked_prompt(
    verb: &str,
    name: &str,
    description: Option<&str>,
    environment: Rc<dyn ThreadEnvironment>,
    event_stream: &ToolCallEventStream,
    cx: &mut AsyncApp,
) -> Result<String, SecretToolOutput> {
    let extra_env: Vec<acp::EnvVariable> = Vec::new();
    let command = match description {
        Some(description) => {
            format!(
                "secretsh {verb} {name} --description {}",
                shell_quote(description)
            )
        }
        None => format!("secretsh {verb} {name}"),
    };
    let terminal = environment
        .create_terminal(command, extra_env, None, None, None, true, cx)
        .await
        .map_err(|error| SecretToolOutput::Error {
            error: format!("Failed to start the secret prompt: {error:#}"),
        })?;

    // Reference the terminal from the tool call so the conversation renders it
    // inline (and, with `expand_terminal_card`, auto-expands it). Without this
    // the terminal is headless and the masked prompt is invisible.
    let terminal_id = terminal.id(cx).map_err(|error| SecretToolOutput::Error {
        error: format!("Failed to reference the secret prompt terminal: {error}"),
    })?;
    event_stream.update_fields(
        acp::ToolCallUpdateFields::new()
            .title(format!(
                "Enter the secret for `{name}` in the terminal below (input is hidden)"
            ))
            .content(vec![acp::ToolCallContent::Terminal(acp::Terminal::new(
                terminal_id,
            ))]),
    );

    let wait_for_exit = terminal
        .wait_for_exit(cx)
        .map_err(|error| SecretToolOutput::Error {
            error: format!("Failed to wait for the secret prompt: {error}"),
        })?;
    let mut timeout = cx.background_executor().timer(STORE_PROMPT_TIMEOUT).fuse();

    futures::select! {
        _ = wait_for_exit.clone().fuse() => {}
        _ = timeout => {
            terminal.kill(cx).log_err();
            return Err(SecretToolOutput::Error {
                error: "Timed out waiting for the secret to be entered. Retry and type it into the terminal card (input is hidden).".into(),
            });
        }
    }

    let output = terminal
        .current_output(cx)
        .map_err(|error| SecretToolOutput::Error {
            error: format!("Failed to read the secret prompt result: {error}"),
        })?;
    if output.exit_status.and_then(|status| status.exit_code) == Some(0) {
        Ok(output
            .output
            .trim()
            .lines()
            .last()
            .unwrap_or_default()
            .to_string())
    } else {
        Err(SecretToolOutput::Error {
            error: format!(
                "Secret {verb} failed: {}",
                output.output.trim().lines().last().unwrap_or_default()
            ),
        })
    }
}

/// Run `secretsh run <name> [--env VAR] -- <program> <args...>`, capturing and
/// returning the scrubbed output. The secret never enters this process.
async fn run_secret_command(
    name: &str,
    program: &str,
    args: &[String],
    env_var: Option<&str>,
) -> Result<String, String> {
    let mut argv: Vec<String> = vec!["run".into(), name.to_string()];
    if let Some(var) = env_var {
        argv.push("--env".into());
        argv.push(var.to_string());
    }
    argv.push("--".into());
    argv.push(program.to_string());
    argv.extend(args.iter().cloned());

    let output = util::command::new_command("secretsh")
        .args(&argv)
        .output()
        .await
        .map_err(|error| format!("Failed to run `secretsh`: {error}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut message = String::new();
    if !stdout.trim().is_empty() {
        message.push_str(stdout.trim());
    }
    if !stderr.trim().is_empty() {
        if !message.is_empty() {
            message.push('\n');
        }
        message.push_str(stderr.trim());
    }
    if !output.status.success() {
        return Err(format!(
            "`secretsh run {name}` exited with {}: {message}",
            output.status
        ));
    }
    if message.is_empty() {
        message = format!("`{program}` completed successfully.");
    }
    Ok(message)
}

struct SecretshResult {
    exit_code: Option<i32>,
    combined: String,
}

/// Run a non-interactive `secretsh` subcommand, bounded by
/// [`KEYRING_PROBE_TIMEOUT`], returning its exit code and combined output.
async fn run_secretsh(cx: &mut AsyncApp, args: &[&str]) -> Result<SecretshResult, String> {
    let output = bounded(
        cx.background_executor(),
        KEYRING_PROBE_TIMEOUT,
        util::command::new_command("secretsh").args(args).output(),
    )
    .await?
    .map_err(|error| format!("Failed to run `secretsh`: {error}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut combined = String::new();
    if !stdout.trim().is_empty() {
        combined.push_str(stdout.trim());
    }
    if !stderr.trim().is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(stderr.trim());
    }
    Ok(SecretshResult {
        exit_code: output.status.code(),
        combined,
    })
}

/// Race `future` against `timeout` on `executor`, returning an error instead of
/// hanging when the future never completes.
async fn bounded<T>(
    executor: &BackgroundExecutor,
    timeout: Duration,
    future: impl Future<Output = T>,
) -> Result<T, String> {
    let future = future.fuse();
    let timer = executor.timer(timeout).fuse();
    futures::pin_mut!(future, timer);
    futures::select! {
        value = future => Ok(value),
        _ = timer => Err(format!("timed out after {timeout:?}")),
    }
}

/// Resolve the operator-administered consumer registry: `$SECRETSH_CONSUMERS`
/// first, else `~/.config/secretsh/consumers.json`. The registry maps a secret
/// name to the list of consumer argv prefixes its operator trusts to *use* it.
fn consumer_registry_path() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os("SECRETSH_CONSUMERS") {
        return Some(PathBuf::from(override_path));
    }
    Some(
        util::paths::home_dir()
            .join(".config")
            .join("secretsh")
            .join("consumers.json"),
    )
}

/// Whether `program args...` is an allowed consumer for `name` under the
/// operator-administered registry. Each registry entry is a command *prefix*
/// (program + zero or more leading args), matched literally; `program` and
/// `args` are model-supplied, so nothing is resolved or canonicalized here —
/// the operator registers the exact invocation the consumer runs as. A missing
/// or malformed registry is an error (fail closed), never an allow.
fn consumer_is_allowed(name: &str, program: &str, args: &[String]) -> Result<bool, String> {
    let Some(path) = consumer_registry_path() else {
        return Err("no consumer registry is configured (set SECRETSH_CONSUMERS or install ~/.config/secretsh/consumers.json)".into());
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("reading the consumer registry {}: {error}", path.display()))?;
    let registry: HashMap<String, Vec<Vec<String>>> = serde_json::from_str(&text)
        .map_err(|error| format!("parsing the consumer registry: {error}"))?;
    let Some(allowed) = registry.get(name) else {
        return Ok(false);
    };
    let mut command = Vec::with_capacity(args.len() + 1);
    command.push(program.to_string());
    command.extend(args.iter().cloned());
    Ok(matches_any_prefix(&command, allowed))
}

/// Prefix match: `command` is allowed when any registered prefix is a prefix of
/// it, so a registered `["python3", "/abs/script.py"]` admits
/// `python3 /abs/script.py --flag` while still refusing `python3 -c ...`.
fn matches_any_prefix(command: &[String], prefixes: &[Vec<String>]) -> bool {
    prefixes.iter().any(|prefix| command.starts_with(prefix))
}

async fn record_event(
    cx: &mut AsyncApp,
    name: &str,
    operation: &str,
    event_stream: &ToolCallEventStream,
) -> Result<(), SecretToolOutput> {
    let database = connect_db(cx).await?;
    let event = SecretAuditEvent {
        id: Uuid::new_v4().to_string(),
        secret_name: name.to_string(),
        operation: operation.to_string(),
        tool_call_id: event_stream.tool_call_id().0.to_string(),
        at: Utc::now(),
    };
    database
        .insert_secret_audit_event(event)
        .await
        .map_err(|error| SecretToolOutput::Error {
            error: format!("Failed to record the secret audit event: {error}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn probe_timeout_bounds_a_hung_future(cx: &mut gpui::TestAppContext) {
        let result = bounded(
            &cx.background_executor,
            Duration::from_millis(50),
            std::future::pending::<()>(),
        )
        .await;
        assert!(result.is_err());
    }

    #[gpui::test]
    async fn probe_timeout_returns_the_value_on_completion(cx: &mut gpui::TestAppContext) {
        let result = bounded(&cx.background_executor, Duration::from_secs(5), async {
            7u8
        })
        .await;
        assert_eq!(result, Ok(7u8));
    }

    #[test]
    fn render_list_shows_description_when_present() {
        let rendered = render_list(vec![
            ("ci-signing".to_string(), Some("CI signing key".to_string())),
            ("db-pass".to_string(), None),
        ]);
        assert_eq!(rendered, "ci-signing — CI signing key\ndb-pass");
    }

    #[test]
    fn render_list_omits_separator_without_description() {
        let rendered = render_list(vec![("db-pass".to_string(), None)]);
        assert_eq!(rendered, "db-pass");
    }

    #[test]
    fn shell_quote_wraps_and_escapes() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn matches_any_prefix_admits_exact_and_trailing_args() {
        let prefixes = vec![vec!["python3".into(), "/s/run.py".into()]];
        assert!(matches_any_prefix(
            &["python3".into(), "/s/run.py".into()],
            &prefixes
        ));
        assert!(matches_any_prefix(
            &["python3".into(), "/s/run.py".into(), "--flag".into()],
            &prefixes
        ));
    }

    #[test]
    fn matches_any_prefix_refuses_interpreter_and_transforms() {
        let prefixes = vec![vec!["python3".into(), "/s/run.py".into()]];
        assert!(!matches_any_prefix(&["python3".into()], &prefixes));
        assert!(!matches_any_prefix(
            &["python3".into(), "-c".into(), "print(1)".into()],
            &prefixes
        ));
        assert!(!matches_any_prefix(&["cat".into()], &prefixes));
        assert!(!matches_any_prefix(&["base64".into()], &prefixes));
        assert!(!matches_any_prefix(
            &["sh".into(), "-c".into(), "cat".into()],
            &prefixes
        ));
    }

    #[test]
    fn matches_any_prefix_is_empty_when_no_prefixes() {
        assert!(!matches_any_prefix(&["cat".into()], &[]));
    }
}
