use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::db::truncate_at_char_boundary;
use crate::{
    AgentTool, DbThreadMetadata, Message, ThreadsDatabase, ToolCallEventStream, ToolInput,
};
use agent_client_protocol::schema::v1 as acp;
use anyhow::Result;
use gpui::{App, AppContext as _, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Default per-call byte budget for `show` transcripts.
const DEFAULT_SHOW_MAX_BYTES: usize = 64 * 1024;
/// Hard ceiling on `max_bytes`; larger values are rejected.
const MAX_SHOW_MAX_BYTES: usize = 256 * 1024;
/// Per-thread content budget for `search`, so matching against a large store
/// never renders an oversized thread end to end.
const SEARCH_CONTENT_BUDGET_BYTES: usize = 64 * 1024;
/// Preview length for each `outline` entry.
const OUTLINE_PREVIEW_BYTES: usize = 120;
/// Per-thread budget for the total past-thread transcript bytes a single thread
/// may pull through `thread_search` before `show` refuses. Aligned with
/// `MAX_SHOW_MAX_BYTES` — one maximum-size `show` page.
const THREAD_SEARCH_READ_BUDGET_BYTES: usize = 256 * 1024;

/// The operation to perform against the persisted agent thread store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ThreadSearchAction {
    /// List all past agent threads, newest first.
    #[default]
    List,
    /// Search thread summaries and bounded content for a case-insensitive query.
    Search,
    /// Show a thread's transcript, bounded by `max_bytes` and pageable via
    /// `offset`.
    Show,
    /// Outline a thread's messages (role, byte size, preview) without returning
    /// the full content, so a range can be chosen before fetching.
    Outline,
}

/// Search and read past agent conversations stored on this machine.
///
/// Use this to find and read what was discussed or decided in earlier threads —
/// for example when asked to recall a previous conversation, check another
/// thread, or remember what was decided. `list` enumerates threads, `search`
/// finds threads matching a query across summaries and bounded content, `show`
/// returns one thread's transcript by id (or by the 1-based index printed by
/// `list`), and `outline` lists a thread's messages without their content.
///
/// `show` returns at most `max_bytes` of the transcript (default 65536, hard
/// ceiling 262144). When the transcript is larger it appends a `truncated`
/// note with the byte range and the `offset` to pass to continue paging.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ThreadSearchToolInput {
    /// Which operation to perform.
    pub action: ThreadSearchAction,
    /// Case-insensitive substring to search for. Required for `action: "search"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Thread id, or the 1-based index shown by `list`. Required for
    /// `action: "show"` and `action: "outline"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Maximum bytes of transcript to return for `show`. Defaults to 65536;
    /// rejected above 262144.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
    /// Byte offset to begin reading the transcript for paged `show`
    /// (0 = start). Use the `offset` returned by a prior truncated `show`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ThreadSearchToolOutput {
    Success { message: String },
    Error { error: String },
}

impl From<ThreadSearchToolOutput> for LanguageModelToolResultContent {
    fn from(value: ThreadSearchToolOutput) -> Self {
        match value {
            ThreadSearchToolOutput::Success { message } => message.into(),
            ThreadSearchToolOutput::Error { error } => error.into(),
        }
    }
}

/// Tracks how many past-thread transcript bytes this thread has already pulled
/// through `thread_search`, refusing further `show` reads once the cap is
/// reached so repeated deep reads cannot inflate the parent window by
/// accumulation. Each `Thread` owns one `ThreadSearchTool`, so a sub-agent gets
/// its own budget.
struct ReadBudget {
    spent: AtomicUsize,
    cap: usize,
}

impl ReadBudget {
    fn new(cap: usize) -> Self {
        Self {
            spent: AtomicUsize::new(0),
            cap,
        }
    }

    fn is_exhausted(&self) -> bool {
        self.spent.load(Ordering::Relaxed) >= self.cap
    }

    /// Spends `bytes` against the budget, returning an actionable refusal when
    /// the read would push this thread past its cap.
    fn try_spend(&self, bytes: usize) -> Result<(), String> {
        let mut current = self.spent.load(Ordering::Relaxed);
        loop {
            if current.saturating_add(bytes) > self.cap {
                return Err(self.exhaustion_message());
            }
            match self.spent.compare_exchange_weak(
                current,
                current + bytes,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(observed) => current = observed,
            }
        }
    }

    fn exhaustion_message(&self) -> String {
        let spent = self.spent.load(Ordering::Relaxed);
        format!(
            "thread_search deep-read budget exhausted ({}/{} KiB). Delegate the deep read to a `spawn_agent` sub-agent; `list`/`outline` remain available to choose a thread to hand off.",
            spent / 1024,
            self.cap / 1024,
        )
    }
}

pub struct ThreadSearchTool {
    budget: ReadBudget,
}

impl ThreadSearchTool {
    pub fn new() -> Self {
        Self {
            budget: ReadBudget::new(THREAD_SEARCH_READ_BUDGET_BYTES),
        }
    }
}

impl AgentTool for ThreadSearchTool {
    type Input = ThreadSearchToolInput;
    type Output = ThreadSearchToolOutput;

    const NAME: &'static str = "thread_search";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => match input.action {
                ThreadSearchAction::List => "Listing threads".into(),
                ThreadSearchAction::Search => "Searching threads".into(),
                ThreadSearchAction::Show => "Showing thread".into(),
                ThreadSearchAction::Outline => "Outlining thread".into(),
            },
            Err(_) => "Searching threads".into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let database_future = ThreadsDatabase::connect(cx);
        cx.background_spawn(async move {
            let input = input
                .recv()
                .await
                .map_err(|error| ThreadSearchToolOutput::Error {
                    error: format!("Failed to receive thread search tool input: {error}"),
                })?;
            let database =
                database_future
                    .await
                    .map_err(|error| ThreadSearchToolOutput::Error {
                        error: format!("Failed to open the thread store: {error}"),
                    })?;
            run_action(input, database.as_ref(), &self.budget).await
        })
    }
}

async fn run_action(
    input: ThreadSearchToolInput,
    database: &ThreadsDatabase,
    budget: &ReadBudget,
) -> Result<ThreadSearchToolOutput, ThreadSearchToolOutput> {
    let threads = database
        .list_threads()
        .await
        .map_err(|error| ThreadSearchToolOutput::Error {
            error: format!("Failed to list threads: {error}"),
        })?;

    match input.action {
        ThreadSearchAction::List => Ok(ThreadSearchToolOutput::Success {
            message: format_list(&threads),
        }),
        ThreadSearchAction::Search => {
            let query = input
                .query
                .filter(|query| !query.trim().is_empty())
                .ok_or_else(|| ThreadSearchToolOutput::Error {
                    error: "`query` is required for `action: \"search\"`.".to_string(),
                })?;
            search_threads(&query, &threads, database).await
        }
        ThreadSearchAction::Show => {
            let id = input.id.filter(|id| !id.trim().is_empty()).ok_or_else(|| {
                ThreadSearchToolOutput::Error {
                    error: "`id` is required for `action: \"show\"`.".to_string(),
                }
            })?;
            let max_bytes = match input.max_bytes {
                Some(value) => Some(
                    validate_max_bytes(value)
                        .map_err(|error| ThreadSearchToolOutput::Error { error })?,
                ),
                None => None,
            };
            show_thread(&id, &threads, database, max_bytes, input.offset, budget).await
        }
        ThreadSearchAction::Outline => {
            let id = input.id.filter(|id| !id.trim().is_empty()).ok_or_else(|| {
                ThreadSearchToolOutput::Error {
                    error: "`id` is required for `action: \"outline\"`.".to_string(),
                }
            })?;
            outline_thread(&id, &threads, database).await
        }
    }
}

fn validate_max_bytes(value: usize) -> Result<usize, String> {
    if value == 0 {
        return Err("`max_bytes` must be at least 1.".to_string());
    }
    if value > MAX_SHOW_MAX_BYTES {
        return Err(format!(
            "`max_bytes` must be at most {MAX_SHOW_MAX_BYTES}, got {value}"
        ));
    }
    Ok(value)
}

async fn search_threads(
    query: &str,
    threads: &[DbThreadMetadata],
    database: &ThreadsDatabase,
) -> Result<ThreadSearchToolOutput, ThreadSearchToolOutput> {
    let mut matches: Vec<String> = Vec::new();

    for metadata in threads {
        if matches_query(metadata.title.as_str(), query) {
            matches.push(format_match(metadata, "summary"));
            continue;
        }

        if let Some(thread) = database
            .load_thread(metadata.id.clone())
            .await
            .map_err(|error| ThreadSearchToolOutput::Error {
                error: format!("Failed to load thread \"{}\": {error}", metadata.id.0),
            })?
        {
            if thread
                .detailed_summary
                .as_ref()
                .is_some_and(|summary| matches_query(summary.as_str(), query))
            {
                matches.push(format_match(metadata, "summary"));
                continue;
            }

            // Match a bounded prefix of the transcript so one oversized thread
            // cannot force a full render of the whole store.
            let content =
                bounded_messages_to_markdown(&thread.messages, SEARCH_CONTENT_BUDGET_BYTES);
            if matches_query(&content, query) {
                matches.push(format_match(metadata, "content"));
            }
        }
    }

    if matches.is_empty() {
        return Ok(ThreadSearchToolOutput::Success {
            message: format!("No threads matched \"{query}\"."),
        });
    }

    let total = matches.len();
    let shown = matches.iter().take(50);
    let mut message = format!("{total} thread(s) matched \"{query}\":\n");
    for (index, entry) in shown.enumerate() {
        message.push_str(&format!("{}. {entry}\n", index + 1));
    }
    if total > 50 {
        message.push_str(&format!("\n(Showing first 50 of {total} matches.)"));
    }
    Ok(ThreadSearchToolOutput::Success { message })
}

async fn show_thread(
    id: &str,
    threads: &[DbThreadMetadata],
    database: &ThreadsDatabase,
    max_bytes: Option<usize>,
    offset: Option<usize>,
    budget: &ReadBudget,
) -> Result<ThreadSearchToolOutput, ThreadSearchToolOutput> {
    if budget.is_exhausted() {
        return Err(ThreadSearchToolOutput::Error {
            error: budget.exhaustion_message(),
        });
    }

    let metadata =
        resolve_thread(id, threads).map_err(|error| ThreadSearchToolOutput::Error { error })?;

    let thread = database
        .load_thread(metadata.id.clone())
        .await
        .map_err(|error| ThreadSearchToolOutput::Error {
            error: format!("Failed to load thread \"{}\": {error}", metadata.id.0),
        })?
        .ok_or_else(|| ThreadSearchToolOutput::Error {
            error: format!("No thread with id \"{}\".", metadata.id.0),
        })?;

    let markdown = thread.to_markdown();
    let total_bytes = markdown.len();
    let max_bytes = max_bytes.unwrap_or(DEFAULT_SHOW_MAX_BYTES);
    let offset = offset.unwrap_or(0).min(total_bytes);

    let start = floor_char_boundary(&markdown, offset);
    let shown = truncate_at_char_boundary(&markdown[start..], max_bytes);
    let next_offset = start + shown.len();
    let truncated = next_offset < total_bytes;

    if shown.is_empty() && total_bytes > 0 {
        return Ok(ThreadSearchToolOutput::Success {
            message: format!(
                "Offset {offset} is past the end of the {total_bytes}-byte transcript."
            ),
        });
    }

    budget
        .try_spend(shown.len())
        .map_err(|error| ThreadSearchToolOutput::Error { error })?;

    let mut message = shown.to_string();
    if truncated {
        message.push_str(&format!(
            "\n\n[Truncated: bytes {start}-{next_offset} of {total_bytes}. To continue, call show with offset={next_offset}.]"
        ));
    }
    Ok(ThreadSearchToolOutput::Success { message })
}

async fn outline_thread(
    id: &str,
    threads: &[DbThreadMetadata],
    database: &ThreadsDatabase,
) -> Result<ThreadSearchToolOutput, ThreadSearchToolOutput> {
    let metadata =
        resolve_thread(id, threads).map_err(|error| ThreadSearchToolOutput::Error { error })?;

    let thread = database
        .load_thread(metadata.id.clone())
        .await
        .map_err(|error| ThreadSearchToolOutput::Error {
            error: format!("Failed to load thread \"{}\": {error}", metadata.id.0),
        })?
        .ok_or_else(|| ThreadSearchToolOutput::Error {
            error: format!("No thread with id \"{}\".", metadata.id.0),
        })?;

    if thread.messages.is_empty() {
        return Ok(ThreadSearchToolOutput::Success {
            message: format!("Thread \"{}\" has no messages.", metadata.title),
        });
    }

    let mut message = format!(
        "{} message(s) in thread \"{}\":\n",
        thread.messages.len(),
        metadata.title,
    );
    for (index, entry) in thread.messages.iter().enumerate() {
        let entry = entry.as_ref();
        let markdown = entry.to_markdown();
        let preview =
            truncate_at_char_boundary(&markdown, OUTLINE_PREVIEW_BYTES).replace('\n', " ");
        message.push_str(&format!(
            "{}. [{}] {} bytes — {}\n",
            index + 1,
            message_role_label(entry),
            markdown.len(),
            preview,
        ));
    }
    message.push_str("\nUse `show` with an `offset` to read content past the default byte budget.");
    Ok(ThreadSearchToolOutput::Success { message })
}

/// Returns the largest index `<= offset` that is a UTF-8 character boundary.
fn floor_char_boundary(text: &str, offset: usize) -> usize {
    let mut index = offset;
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn message_role_label(message: &Message) -> &'static str {
    match message {
        Message::User(_) => "user",
        Message::Agent(_) => "assistant",
        Message::Resume => "resume",
        Message::Compaction(_) => "compaction",
    }
}

/// Renders messages into markdown the same way `messages_to_markdown` does, but
/// stops once `max_bytes` of output has accumulated so an oversized thread never
/// renders end to end. The result is truncated to `max_bytes` even when a single
/// message alone exceeds it.
fn bounded_messages_to_markdown(messages: &[Arc<Message>], max_bytes: usize) -> String {
    let mut markdown = String::new();
    for (index, message) in messages.iter().enumerate() {
        let message = message.as_ref();
        if index > 0 {
            markdown.push('\n');
        }
        match message {
            Message::User(_) => markdown.push_str("## User\n\n"),
            Message::Agent(_) => markdown.push_str("## Serenity\n\n"),
            Message::Resume | Message::Compaction(_) => {}
        }
        markdown.push_str(&message.to_markdown());
        if markdown.len() >= max_bytes {
            markdown.truncate(floor_char_boundary(&markdown, max_bytes));
            break;
        }
    }
    markdown
}

fn format_list(threads: &[DbThreadMetadata]) -> String {
    if threads.is_empty() {
        return "No threads found.".to_string();
    }

    let mut message = format!("{} thread(s):\n", threads.len());
    for (index, metadata) in threads.iter().enumerate() {
        message.push_str(&format!(
            "{}. [{}] {}\n   id={}\n",
            index + 1,
            metadata.updated_at,
            metadata.title,
            metadata.id.0,
        ));
    }
    message
}

fn format_match(metadata: &DbThreadMetadata, source: &str) -> String {
    format!(
        "{} [{}] (matched in {source})\n   id={}",
        metadata.title, metadata.updated_at, metadata.id.0
    )
}

/// Resolves a 1-based `list` index or a full thread id to a thread.
fn resolve_thread<'a>(
    id: &str,
    threads: &'a [DbThreadMetadata],
) -> Result<&'a DbThreadMetadata, String> {
    if let Ok(index) = id.parse::<usize>() {
        if index == 0 || index > threads.len() {
            return Err(format!(
                "No thread at index {index} ({} thread(s)).",
                threads.len()
            ));
        }
        return Ok(&threads[index - 1]);
    }

    threads
        .iter()
        .find(|metadata| metadata.id.0.as_ref() == id)
        .ok_or_else(|| format!("No thread with id \"{id}\"."))
}

fn matches_query(haystack: &str, query: &str) -> bool {
    haystack.to_lowercase().contains(&query.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DbSandboxGrants, DbThread, UserMessage, UserMessageContent};
    use acp_thread::ClientUserMessageId;
    use chrono::{DateTime, TimeZone, Utc};
    use collections::HashMap;
    use std::sync::atomic::Ordering;
    use util::path_list::PathList;

    fn session_id(value: &str) -> acp::SessionId {
        acp::SessionId::new(Arc::<str>::from(value))
    }

    fn make_thread(title: &str, updated_at: DateTime<Utc>) -> DbThread {
        DbThread {
            driver: false,
            title: title.to_string().into(),
            messages: Vec::new(),
            updated_at,
            detailed_summary: None,
            initial_project_snapshot: None,
            cumulative_token_usage: Default::default(),
            request_token_usage: HashMap::default(),
            model: None,
            profile: None,
            planning: false,
            rea_mode: false,
            plan_path: None,
            subagent_context: None,
            speed: None,
            thinking_enabled: false,
            thinking_effort: None,
            draft_prompt: None,
            ui_scroll_position: None,
            sandboxed_terminal_temp_dir: None,
            sandbox_grants: DbSandboxGrants::default(),
        }
    }

    fn user_message(text: &str) -> Arc<Message> {
        Arc::new(Message::User(UserMessage {
            id: ClientUserMessageId::new(),
            content: Arc::from([UserMessageContent::Text(text.to_string())]),
        }))
    }

    fn metadata(id: &str, title: &str, updated_at: DateTime<Utc>) -> DbThreadMetadata {
        DbThreadMetadata {
            id: session_id(id),
            parent_session_id: None,
            title: title.into(),
            updated_at,
            created_at: None,
            folder_paths: PathList::default(),
            workspace_id: None,
            plan_path: None,
            driver: false,
            planning: false,
        }
    }

    /// Test convenience: `run_action` with a fresh full-size budget, so the
    /// existing round-trip tests exercise the default path without threading a
    /// budget at every call site. Budget-specific behavior is covered by the
    /// dedicated tests at the bottom of this module.
    async fn run_action(
        input: ThreadSearchToolInput,
        database: &ThreadsDatabase,
    ) -> Result<ThreadSearchToolOutput, ThreadSearchToolOutput> {
        let budget = ReadBudget::new(THREAD_SEARCH_READ_BUDGET_BYTES);
        super::run_action(input, database, &budget).await
    }

    #[test]
    fn resolve_thread_accepts_index_and_id() {
        let timestamp = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let threads = vec![
            metadata("thread-a", "Alpha", timestamp),
            metadata("thread-b", "Beta", timestamp),
        ];

        assert_eq!(
            resolve_thread("1", &threads).unwrap().id.0.as_ref(),
            "thread-a"
        );
        assert_eq!(
            resolve_thread("2", &threads).unwrap().id.0.as_ref(),
            "thread-b"
        );
        assert_eq!(
            resolve_thread("thread-b", &threads).unwrap().id.0.as_ref(),
            "thread-b"
        );
        assert!(resolve_thread("0", &threads).is_err());
        assert!(resolve_thread("99", &threads).is_err());
        assert!(resolve_thread("missing", &threads).is_err());
    }

    #[test]
    fn format_list_numbers_newest_first_order() {
        let timestamp = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let threads = vec![
            metadata("thread-a", "Alpha", timestamp),
            metadata("thread-b", "Beta", timestamp),
        ];

        let rendered = format_list(&threads);
        assert!(rendered.starts_with("2 thread(s):\n"));
        assert!(rendered.contains("1. ["));
        assert!(rendered.contains("Alpha"));
        assert!(rendered.contains("id=thread-a"));
        assert!(rendered.contains("id=thread-b"));
    }

    #[test]
    fn format_list_is_empty_when_there_are_no_threads() {
        assert_eq!(format_list(&[]), "No threads found.");
    }

    #[test]
    fn matches_query_is_case_insensitive() {
        assert!(matches_query("Hello World", "hello"));
        assert!(matches_query("Hello World", "WORLD"));
        assert!(!matches_query("Hello World", "nope"));
    }

    #[test]
    fn floor_char_boundary_respects_utf8() {
        let text = "héllo";
        // 'h' = 1 byte, 'é' spans bytes 1..=2, so byte 2 is not a boundary.
        assert_eq!(floor_char_boundary(text, 1), 1);
        assert_eq!(floor_char_boundary(text, 2), 1);
        assert_eq!(floor_char_boundary(text, 3), 3);
        assert_eq!(floor_char_boundary(text, 100), text.len());
    }

    #[gpui::test]
    async fn list_search_and_show_round_trip(cx: &mut gpui::TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let mut alpha = make_thread("Alpha", Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap());
        alpha
            .messages
            .push(user_message("hello from the alpha thread"));
        database
            .save_thread(session_id("thread-a"), alpha, PathList::default(), None)
            .await
            .unwrap();

        let mut beta = make_thread("Beta", Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap());
        beta.messages
            .push(user_message("goodbye from the beta thread"));
        database
            .save_thread(session_id("thread-b"), beta, PathList::default(), None)
            .await
            .unwrap();

        // list
        let list = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::List,
                query: None,
                id: None,
                max_bytes: None,
                offset: None,
            },
            &database,
        )
        .await
        .unwrap();
        let ThreadSearchToolOutput::Success { message } = list else {
            panic!("list should succeed");
        };
        assert!(message.contains("Alpha"));
        assert!(message.contains("Beta"));

        // search by summary (case-insensitive)
        let summary_hit = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Search,
                query: Some("ALPHA".to_string()),
                id: None,
                max_bytes: None,
                offset: None,
            },
            &database,
        )
        .await
        .unwrap();
        let ThreadSearchToolOutput::Success { message } = summary_hit else {
            panic!("summary search should succeed");
        };
        assert!(message.contains("Alpha"));
        assert!(message.contains("(matched in summary)"));

        // search by content only
        let content_hit = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Search,
                query: Some("goodbye".to_string()),
                id: None,
                max_bytes: None,
                offset: None,
            },
            &database,
        )
        .await
        .unwrap();
        let ThreadSearchToolOutput::Success { message } = content_hit else {
            panic!("content search should succeed");
        };
        assert!(message.contains("Beta"));
        assert!(message.contains("(matched in content)"));

        // show by id
        let shown = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Show,
                query: None,
                id: Some("thread-a".to_string()),
                max_bytes: None,
                offset: None,
            },
            &database,
        )
        .await
        .unwrap();
        let ThreadSearchToolOutput::Success { message } = shown else {
            panic!("show should succeed");
        };
        assert!(message.contains("hello from the alpha thread"));

        // show by 1-based index (newest first: thread-b is index 1)
        let shown_by_index = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Show,
                query: None,
                id: Some("1".to_string()),
                max_bytes: None,
                offset: None,
            },
            &database,
        )
        .await
        .unwrap();
        let ThreadSearchToolOutput::Success { message } = shown_by_index else {
            panic!("show by index should succeed");
        };
        assert!(message.contains("goodbye from the beta thread"));

        // unknown id is an error
        let missing = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Show,
                query: None,
                id: Some("missing".to_string()),
                max_bytes: None,
                offset: None,
            },
            &database,
        )
        .await;
        assert!(matches!(
            missing,
            Err(ThreadSearchToolOutput::Error { error }) if error.contains("No thread with id")
        ));
    }

    #[gpui::test]
    async fn show_bounds_and_pages_large_transcripts(cx: &mut gpui::TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let mut thread = make_thread("Big", Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap());
        thread.messages.push(user_message(&"a".repeat(8 * 1024)));
        database
            .save_thread(session_id("thread-big"), thread, PathList::default(), None)
            .await
            .unwrap();

        // First page: a small budget truncates and reports the next offset.
        let first = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Show,
                query: None,
                id: Some("thread-big".to_string()),
                max_bytes: Some(64),
                offset: None,
            },
            &database,
        )
        .await
        .unwrap();
        let ThreadSearchToolOutput::Success { message } = first else {
            panic!("show should succeed");
        };
        assert!(
            message.contains("[Truncated:"),
            "large thread should be truncated, got: {message}"
        );
        assert!(
            message.contains("offset="),
            "truncated note should carry the continuation offset, got: {message}"
        );

        // Paging past the "## User" header (10 bytes) lands in the content.
        let paged = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Show,
                query: None,
                id: Some("thread-big".to_string()),
                max_bytes: Some(16),
                offset: Some(10),
            },
            &database,
        )
        .await
        .unwrap();
        let ThreadSearchToolOutput::Success { message } = paged else {
            panic!("paged show should succeed");
        };
        assert!(
            message.starts_with("aaaaaaaaaaaaaaaa"),
            "paged show should start at the content, got: {message}"
        );
    }

    #[gpui::test]
    async fn show_rejects_excessive_max_bytes(cx: &mut gpui::TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let mut thread = make_thread("T", Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap());
        thread.messages.push(user_message("hi"));
        database
            .save_thread(session_id("thread-t"), thread, PathList::default(), None)
            .await
            .unwrap();

        let result = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Show,
                query: None,
                id: Some("thread-t".to_string()),
                max_bytes: Some(MAX_SHOW_MAX_BYTES + 1),
                offset: None,
            },
            &database,
        )
        .await;
        assert!(matches!(
            result,
            Err(ThreadSearchToolOutput::Error { error }) if error.contains("max_bytes")
        ));

        let zero = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Show,
                query: None,
                id: Some("thread-t".to_string()),
                max_bytes: Some(0),
                offset: None,
            },
            &database,
        )
        .await;
        assert!(matches!(
            zero,
            Err(ThreadSearchToolOutput::Error { error }) if error.contains("max_bytes")
        ));
    }

    #[gpui::test]
    async fn outline_lists_messages_without_content(cx: &mut gpui::TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let mut thread = make_thread(
            "Outline",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        thread.messages.push(user_message("first message"));
        thread.messages.push(user_message("second message"));
        database
            .save_thread(
                session_id("thread-outline"),
                thread,
                PathList::default(),
                None,
            )
            .await
            .unwrap();

        let outlined = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Outline,
                query: None,
                id: Some("thread-outline".to_string()),
                max_bytes: None,
                offset: None,
            },
            &database,
        )
        .await
        .unwrap();
        let ThreadSearchToolOutput::Success { message } = outlined else {
            panic!("outline should succeed");
        };
        assert!(message.contains("2 message(s)"));
        assert!(message.contains("[user]"));
        assert!(message.contains("first message"));
    }

    #[gpui::test]
    async fn show_defaults_to_bounded_budget(cx: &mut gpui::TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let mut thread = make_thread(
            "Default",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        thread.messages.push(user_message(&"b".repeat(80 * 1024)));
        database
            .save_thread(
                session_id("thread-default"),
                thread,
                PathList::default(),
                None,
            )
            .await
            .unwrap();

        let shown = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Show,
                query: None,
                id: Some("thread-default".to_string()),
                max_bytes: None,
                offset: None,
            },
            &database,
        )
        .await
        .unwrap();
        let ThreadSearchToolOutput::Success { message } = shown else {
            panic!("show should succeed");
        };
        assert!(
            message.contains("[Truncated:"),
            "an 80 KiB thread should be truncated at the default budget, got: {message}"
        );
        assert!(
            message.contains("65536"),
            "the default budget is 64 KiB (65536 bytes), got: {message}"
        );
    }

    #[gpui::test]
    async fn search_bounds_content_scan(cx: &mut gpui::TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        // A term within the first 64 KiB of content is matched.
        let mut within = make_thread("Within", Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap());
        within.messages.push(user_message("needle-in-prefix"));
        database
            .save_thread(
                session_id("thread-within"),
                within,
                PathList::default(),
                None,
            )
            .await
            .unwrap();

        // A term pushed past the 64 KiB content budget is not matched.
        let mut beyond = make_thread("Beyond", Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap());
        let mut tail = "a".repeat(70 * 1024);
        tail.push_str(" needle-in-tail");
        beyond.messages.push(user_message(&tail));
        database
            .save_thread(
                session_id("thread-beyond"),
                beyond,
                PathList::default(),
                None,
            )
            .await
            .unwrap();

        let hit = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Search,
                query: Some("needle-in-prefix".to_string()),
                id: None,
                max_bytes: None,
                offset: None,
            },
            &database,
        )
        .await
        .unwrap();
        let ThreadSearchToolOutput::Success { message } = hit else {
            panic!("search should succeed");
        };
        assert!(message.contains("Within"));
        assert!(message.contains("(matched in content)"));

        let miss = run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Search,
                query: Some("needle-in-tail".to_string()),
                id: None,
                max_bytes: None,
                offset: None,
            },
            &database,
        )
        .await
        .unwrap();
        let ThreadSearchToolOutput::Success { message } = miss else {
            panic!("search should succeed");
        };
        assert!(
            message.contains("No threads matched"),
            "a term beyond the 64 KiB content budget should not match, got: {message}"
        );
    }

    #[test]
    fn read_budget_allows_under_cap_and_refuses_over_cap() {
        let budget = ReadBudget::new(1024);
        assert!(budget.try_spend(1024).is_ok());
        assert!(budget.is_exhausted());
        let error = budget.try_spend(1).unwrap_err();
        assert!(error.contains("thread_search deep-read budget exhausted"));
        assert!(error.contains("spawn_agent"));
    }

    #[test]
    fn fresh_tool_instance_starts_at_zero() {
        let tool = ThreadSearchTool::new();
        assert_eq!(tool.budget.spent.load(Ordering::Relaxed), 0);
    }

    #[gpui::test]
    async fn show_refuses_once_budget_is_spent(cx: &mut gpui::TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let mut thread = make_thread("Big", Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap());
        thread.messages.push(user_message(&"a".repeat(64 * 1024)));
        database
            .save_thread(session_id("thread-big"), thread, PathList::default(), None)
            .await
            .unwrap();

        // A budget smaller than one default `show` page refuses the read.
        let budget = ReadBudget::new(1024);
        let result = super::run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Show,
                query: None,
                id: Some("thread-big".to_string()),
                max_bytes: None,
                offset: None,
            },
            &database,
            &budget,
        )
        .await;
        assert!(matches!(
            result,
            Err(ThreadSearchToolOutput::Error { error })
                if error.contains("thread_search deep-read budget exhausted")
                    && error.contains("spawn_agent")
        ));
    }

    #[gpui::test]
    async fn list_and_outline_still_work_when_budget_spent(cx: &mut gpui::TestAppContext) {
        let database = ThreadsDatabase::new(cx.executor()).unwrap();

        let mut thread = make_thread("T", Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap());
        thread.messages.push(user_message("hello"));
        database
            .save_thread(session_id("thread-t"), thread, PathList::default(), None)
            .await
            .unwrap();

        // An exhausted budget leaves the cheap navigation ops available.
        let budget = ReadBudget::new(0);

        let list = super::run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::List,
                query: None,
                id: None,
                max_bytes: None,
                offset: None,
            },
            &database,
            &budget,
        )
        .await
        .unwrap();
        assert!(matches!(list, ThreadSearchToolOutput::Success { .. }));

        let outline = super::run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Outline,
                query: None,
                id: Some("thread-t".to_string()),
                max_bytes: None,
                offset: None,
            },
            &database,
            &budget,
        )
        .await
        .unwrap();
        assert!(matches!(outline, ThreadSearchToolOutput::Success { .. }));

        let show = super::run_action(
            ThreadSearchToolInput {
                action: ThreadSearchAction::Show,
                query: None,
                id: Some("thread-t".to_string()),
                max_bytes: None,
                offset: None,
            },
            &database,
            &budget,
        )
        .await;
        assert!(matches!(
            show,
            Err(ThreadSearchToolOutput::Error { error })
                if error.contains("thread_search deep-read budget exhausted")
        ));
    }
}
