//! The background composer scheduler (composer Phase 7).
//!
//! The in-Zed composer (`fan_out` in `ComposerTool`) is mock-persistent: its
//! queue lives in `plan_store`, but the fan-out timer only runs while the Zed
//! thread is alive. This module is the real-persistence counterpart: a
//! self-waking headless loop that reads the *same* `plan_store` queue,
//! dispatches queued plans to driver threads, and records its wake stamps so a
//! restarted scheduler resumes where it left off.
//!
//! The tick itself is pure and store-backed (`tick`), so the falsifying
//! conditions — a halted queue selects nothing, a restarted scheduler
//! re-selects the same queued work, and the wake stamp advances on a schedule —
//! are testable without a live model or a GUI.

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};

use super::{ComposerQueueEntry, PreparedDriver, driver_brief, fanout_budget};
use crate::automations::Schedule;
use plan_store::PlanStore;

/// The scheduler's default interval: the composer wakes every minute to look
/// for queued plans. A plan's own `queue_budget` bounds how many drivers run
/// concurrently; the interval bounds how long a newly enqueued plan waits.
pub const DEFAULT_SCHEDULE: &str = "1m";

/// The scheduler's configuration: how often it wakes and which model override
/// (if any) it forwards to every dispatched driver.
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    pub schedule: Schedule,
    pub model: Option<String>,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            // `DEFAULT_SCHEDULE` is a constant valid interval; the fallback
            // keeps the default infallible without panicking on a typo.
            schedule: Schedule::parse(DEFAULT_SCHEDULE)
                .unwrap_or(Schedule::Every(chrono::Duration::minutes(1))),
            model: None,
        }
    }
}

/// What a single tick did: the drivers it dispatched (one per selected queued
/// plan) and whether the queue was halted.
#[derive(Debug, Clone, Default)]
pub struct TickOutcome {
    pub halted: bool,
    pub drivers: Vec<PreparedDriver>,
}

/// The next time the scheduler should wake, measured from `last_wake`: the
/// schedule's `next_fire` semantics (a never-woken scheduler fires one interval
/// from `now`; an overdue scheduler fires immediately). The wake stamp persisted
/// in `plan_store` is passed as the schedule's `last_run`, so a restarted
/// scheduler re-derives the same due time instead of starting a fresh interval.
pub fn next_wake(
    schedule: Schedule,
    now: DateTime<Utc>,
    last_wake: Option<DateTime<Utc>>,
) -> DateTime<Utc> {
    schedule.next_fire(now, last_wake)
}

/// Run one scheduler tick against `store`: unless the queue is halted, select
/// the queued plans up to the persisted budget, mark each one `running` with a
/// scheduler-held holder, and build one dispatch spec per plan. The tick's
/// `now` is recorded as the scheduler's `last_wake`; the completion time as
/// `last_tick_at`.
///
/// `dispatch_id` is the holder written to each selected row's `queue_holder`.
/// The headless daemon passes the id of the driver thread it is about to
/// spawn; tests pass a fixed value so the row is observable.
pub fn tick(
    store: &PlanStore,
    config: &SchedulerConfig,
    now: DateTime<Utc>,
    dispatch_id: &str,
) -> Result<TickOutcome> {
    if store.queue_halted()? {
        store.record_scheduler_tick(now, Utc::now())?;
        return Ok(TickOutcome {
            halted: true,
            drivers: Vec::new(),
        });
    }

    let entries = store.queue_entries()?;
    let budget = fanout_budget(&entries);
    let selected = plan_store::select_queued_for_fanout(&entries, budget);
    let orchestrator_tools = crate::role_tool_allowlist("orchestrator")
        .iter()
        .map(|tool| tool.to_string())
        .collect::<Vec<_>>();

    let mut drivers = Vec::with_capacity(selected.len());
    for entry in selected {
        let plan_id = entry.plan_id.clone();
        let holder = format!("{dispatch_id}:{plan_id}");
        store.mark_queue_running(&plan_id, &holder)?;
        drivers.push(PreparedDriver {
            plan_id: plan_id.clone(),
            label: format!("Driver: {plan_id}"),
            message: driver_brief(&plan_id),
            tools: orchestrator_tools.clone(),
            model: config.model.clone(),
        });
    }

    store.record_scheduler_tick(now, Utc::now())?;
    Ok(TickOutcome {
        halted: false,
        drivers,
    })
}

/// The scheduler's persisted wake stamp parsed back into a `DateTime`, so the
/// next tick can feed it to `next_wake` as the schedule's `last_run`.
pub fn last_wake_at(store: &PlanStore) -> Result<Option<DateTime<Utc>>> {
    let state = store.scheduler_state()?;
    let Some(raw) = state.last_wake else {
        return Ok(None);
    };
    let parsed = DateTime::parse_from_rfc3339(&raw)
        .with_context(|| format!("parsing scheduler last_wake {raw:?}"))?
        .with_timezone(&Utc);
    Ok(Some(parsed))
}

/// A control request, serialized as JSON over the control socket and handled
/// without the agent: the composer tool's queue operations, callable from an
/// external process against the same `plan_store` queue.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum ControlRequest {
    Enqueue {
        plan_id: String,
        #[serde(default)]
        rank: i64,
        #[serde(default = "default_control_budget")]
        budget: i64,
    },
    Dequeue {
        plan_id: String,
    },
    Queue,
    Pause {
        plan_id: String,
        #[serde(default)]
        reason: String,
    },
    StopAll,
    ResumeQueue,
    SchedulerState,
}

fn default_control_budget() -> i64 {
    1
}

/// The control API's response, one variant per request shape.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlResponse {
    Success {
        message: String,
    },
    Queue {
        entries: Vec<ComposerQueueEntry>,
        halted: bool,
    },
    SchedulerState {
        last_wake: Option<String>,
        last_tick_at: Option<String>,
    },
    Error {
        error: String,
    },
}

/// Apply a control request to `store`. This is the single write path shared by
/// the control socket and the tests: every request mutates the same `plan_store`
/// queue the agent's `composer` tool reads, so a plan enqueued by the API and a
/// plan enqueued by the agent are one queue.
pub fn handle_control_request(store: &PlanStore, request: ControlRequest) -> ControlResponse {
    match apply_control_request(store, request) {
        Ok(response) => response,
        Err(error) => ControlResponse::Error {
            error: format!("{error:#}"),
        },
    }
}

fn apply_control_request(store: &PlanStore, request: ControlRequest) -> Result<ControlResponse> {
    match request {
        ControlRequest::Enqueue {
            plan_id,
            rank,
            budget,
        } => {
            store.enqueue_plan(&plan_id, rank, budget, None)?;
            Ok(ControlResponse::Success {
                message: format!("Enqueued plan `{plan_id}` at rank {rank} with budget {budget}"),
            })
        }
        ControlRequest::Dequeue { plan_id } => {
            store.dequeue_plan(&plan_id)?;
            Ok(ControlResponse::Success {
                message: format!("Dequeued plan `{plan_id}`"),
            })
        }
        ControlRequest::Queue => {
            let entries = store.queue_entries()?;
            let halted = store.queue_halted()?;
            Ok(ControlResponse::Queue {
                entries: entries
                    .into_iter()
                    .map(|entry| ComposerQueueEntry {
                        plan_id: entry.plan_id,
                        state: entry.state,
                        rank: entry.rank,
                        budget: entry.budget,
                        holder: entry.holder,
                        node: entry.node,
                        active_node: entry.active_node,
                        heartbeat: entry.heartbeat,
                        blocker: entry.blocker,
                        waiting_on: entry.waiting_on,
                    })
                    .collect(),
                halted,
            })
        }
        ControlRequest::Pause { plan_id, reason } => {
            let entry = store.mark_queue_paused(&plan_id, "control")?;
            let message = if reason.is_empty() {
                format!("Paused plan `{plan_id}` (state: {})", entry.state)
            } else {
                format!(
                    "Paused plan `{plan_id}` (state: {}, reason: {reason})",
                    entry.state
                )
            };
            Ok(ControlResponse::Success { message })
        }
        ControlRequest::StopAll => {
            store.halt_queue()?;
            Ok(ControlResponse::Success {
                message: "Halted composer queue".to_string(),
            })
        }
        ControlRequest::ResumeQueue => {
            store.resume_queue()?;
            Ok(ControlResponse::Success {
                message: "Cleared composer queue halt; paused plans stay paused".to_string(),
            })
        }
        ControlRequest::SchedulerState => {
            let state = store.scheduler_state()?;
            Ok(ControlResponse::SchedulerState {
                last_wake: state.last_wake,
                last_tick_at: state.last_tick_at,
            })
        }
    }
}

/// The address the local control API binds when none is configured: loopback
/// only, so the queue is never exposed off the machine.
pub const DEFAULT_CONTROL_ADDR: &str = "127.0.0.1:47321";

/// Serve the control API on `listener` until the process exits: each accepted
/// connection carries one JSON `ControlRequest` line and receives one JSON
/// `ControlResponse` line. The API reads and writes the same SQLite queue as
/// the agent's `composer` tool (`plan_store::PlanStore::open_default`), so a
/// plan enqueued by the API and one enqueued by the agent are one queue.
///
/// This is a blocking loop meant to run on a dedicated daemon thread.
pub fn serve_control(listener: std::net::TcpListener) -> Result<()> {
    serve_control_with(listener, PlanStore::open_default)
}

/// The testable core of `serve_control`: each connection opens the store via
/// `open_store` and applies one JSON `ControlRequest`. A test passes a closure
/// that opens an isolated in-memory or temp-file store so the control path is
/// exercised end-to-end without touching the real user database.
pub fn serve_control_with<O>(listener: std::net::TcpListener, open_store: O) -> Result<()>
where
    O: Fn() -> Result<PlanStore>,
{
    for incoming in listener.incoming() {
        let stream = incoming.context("accepting a control connection")?;
        if let Err(error) = handle_control_connection(stream, &open_store) {
            log::error!("[COMPOSER] control connection failed: {error:#}");
        }
    }
    Ok(())
}

fn handle_control_connection<O>(stream: std::net::TcpStream, open_store: &O) -> Result<()>
where
    O: Fn() -> Result<PlanStore>,
{
    use std::io::{BufRead as _, BufReader, Write as _};

    let mut writer = stream.try_clone().context("cloning control socket")?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .context("reading control request")?;
    if read == 0 {
        return Ok(());
    }

    let response = match serde_json::from_str::<ControlRequest>(line.trim()) {
        Ok(request) => match open_store() {
            Ok(store) => handle_control_request(&store, request),
            Err(error) => ControlResponse::Error {
                error: format!("opening plan store: {error:#}"),
            },
        },
        Err(error) => ControlResponse::Error {
            error: format!("invalid control request: {error}"),
        },
    };

    let mut payload = serde_json::to_string(&response).context("serializing control response")?;
    payload.push('\n');
    writer
        .write_all(payload.as_bytes())
        .context("writing control response")?;
    writer.flush().context("flushing control response")?;
    Ok(())
}

/// Run one self-waking scheduler cycle: compute the next due time from the
/// persisted `last_wake` (an overdue scheduler is due immediately, so a
/// restarted scheduler resumes its queue rather than waiting a fresh interval),
/// run `tick` when due, and dispatch each returned driver through `dispatch`.
///
/// Returns the drivers this cycle dispatched, or `None` when the scheduler is
/// not due yet. `dispatch` is the headless driver-spawn seam: the daemon
/// supplies a real driver spawner while tests supply a recorder. Keeping this
/// step separate from the daemon's `loop { wake_once(..) }` keeps the schedule
/// arithmetic and dispatch seam testable without an LLM.
pub fn wake_once<W>(
    store: &PlanStore,
    config: &SchedulerConfig,
    now: DateTime<Utc>,
    dispatch_id: &str,
    mut dispatch: W,
) -> Result<Option<Vec<PreparedDriver>>>
where
    W: FnMut(&PlanStore, &PreparedDriver) -> Result<()>,
{
    let last_wake = last_wake_at(store)?;
    let due = next_wake(config.schedule, now, last_wake);
    if due > now {
        return Ok(None);
    }

    let outcome = tick(store, config, now, dispatch_id)?;
    if outcome.halted {
        return Ok(Some(Vec::new()));
    }
    for driver in &outcome.drivers {
        dispatch(store, driver)?;
    }
    Ok(Some(outcome.drivers))
}

/// The wake interval a scheduler waits before its next cycle, given the
/// persisted `last_wake` and the current time.
pub fn wake_delay(
    config: &SchedulerConfig,
    now: DateTime<Utc>,
    last_wake: Option<DateTime<Utc>>,
) -> chrono::Duration {
    next_wake(config.schedule, now, last_wake) - now
}

/// Seed the scheduler's first wake stamp when none is persisted. A fresh
/// scheduler has no `last_wake`, and `wake_once` treats a never-woken scheduler
/// as "not due" (one interval out) on every cycle — if nothing records that
/// first stamp the loop sleeps a full interval and skips again forever, never
/// dispatching. Seeding the start time makes the first tick due one interval
/// from startup; a restarted scheduler already has an (overdue) stamp and fires
/// immediately.
fn prime_scheduler_wake(store: &PlanStore) -> Result<()> {
    if store.scheduler_state()?.last_wake.is_none() {
        let now = Utc::now();
        store.record_scheduler_tick(now, now)?;
    }
    Ok(())
}

/// Spawn the self-waking scheduler on a dedicated OS thread and return its
/// join handle. The loop wakes on the schedule, runs `wake_once`, and hands
/// every selected driver to `dispatch`. `dispatch` is the headless driver-spawn
/// seam: the daemon binary supplies the real `NativeAgent` spawner while tests
/// supply a recorder. This thread is independent of Zed's foreground executor,
/// so it keeps running after the GUI process exits — the Phase 7 falsifying
/// condition the in-process `zed/src/automations.rs` timer fails.
///
/// The caller owns process lifetime: run this from a headless binary (not the
/// Zed GUI), which is what keeps dispatching while Zed is closed.
pub fn spawn_scheduler<W>(config: SchedulerConfig, mut dispatch: W) -> std::thread::JoinHandle<()>
where
    W: FnMut(&PlanStore, &PreparedDriver) -> Result<()> + Send + 'static,
{
    std::thread::spawn(move || {
        if let Err(error) = PlanStore::open_default().and_then(|store| prime_scheduler_wake(&store))
        {
            log::error!("[COMPOSER] priming scheduler wake stamp failed: {error:#}");
        }
        loop {
            let outcome = (|| -> Result<Option<Vec<PreparedDriver>>> {
                let store = PlanStore::open_default()?;
                let now = Utc::now();
                wake_once(&store, &config, now, "scheduler", &mut dispatch)
            })();
            match outcome {
                Ok(Some(dispatched)) => {
                    log::info!(
                        "[COMPOSER] scheduler tick dispatched {} driver(s)",
                        dispatched.len()
                    );
                }
                Ok(None) => {}
                Err(error) => log::error!("[COMPOSER] scheduler tick failed: {error:#}"),
            }
            let store = match PlanStore::open_default() {
                Ok(store) => store,
                Err(error) => {
                    log::error!("[COMPOSER] opening plan store for next wake: {error:#}");
                    std::thread::sleep(std::time::Duration::from_secs(60));
                    continue;
                }
            };
            let last_wake = last_wake_at(&store).ok().flatten();
            let delay = wake_delay(&config, Utc::now(), last_wake);
            let wait = delay.to_std().unwrap_or_else(|_| std::time::Duration::ZERO);
            std::thread::sleep(wait);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone as _};

    fn store() -> PlanStore {
        PlanStore::open_in_memory().expect("open in-memory store")
    }

    fn ts(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0)
            .single()
            .expect("valid timestamp")
    }

    fn config() -> SchedulerConfig {
        SchedulerConfig {
            schedule: Schedule::parse("5m").expect("schedule"),
            model: Some("deepseek/deepseek-flash".to_string()),
        }
    }

    #[test]
    fn a_fresh_scheduler_is_primed_so_its_first_wake_becomes_due() {
        let store = store();
        assert_eq!(last_wake_at(&store).unwrap(), None);

        prime_scheduler_wake(&store).unwrap();
        assert!(last_wake_at(&store).unwrap().is_some());

        // Priming is idempotent: an existing stamp is not clobbered.
        let first = last_wake_at(&store).unwrap();
        prime_scheduler_wake(&store).unwrap();
        assert_eq!(last_wake_at(&store).unwrap(), first);
    }

    #[test]
    fn wake_once_only_dispatches_when_due_and_records_each_driver() {
        let store = store();
        store.enqueue_plan("plan-a", 10, 1, None).unwrap();
        let config = config();
        let now = ts(1_700_000_000);

        // First cycle has no prior wake, so it is not due yet and dispatches
        // nothing; the stamp is not advanced by a skipped cycle.
        let mut dispatched = Vec::new();
        let skipped = wake_once(&store, &config, now, "sched", |_, driver| {
            dispatched.push(driver.plan_id.clone());
            Ok(())
        })
        .unwrap();
        assert!(skipped.is_none());
        assert!(dispatched.is_empty());
        assert_eq!(last_wake_at(&store).unwrap(), None);

        // Record a wake one interval ago: the scheduler is now due and
        // dispatches the queued plan through the seam.
        store
            .record_scheduler_tick(now - Duration::minutes(5), now - Duration::minutes(5))
            .unwrap();
        let due = wake_once(&store, &config, now, "sched", |_, driver| {
            dispatched.push(driver.plan_id.clone());
            Ok(())
        })
        .unwrap();
        let plans: Vec<String> = due
            .expect("due cycle should run")
            .into_iter()
            .map(|driver| driver.plan_id)
            .collect();
        assert_eq!(plans, ["plan-a"]);
        assert_eq!(dispatched, ["plan-a"]);
    }

    #[test]
    fn wake_delay_matches_the_schedule_interval() {
        let config = config();
        let now = ts(1_700_000_000);
        assert_eq!(wake_delay(&config, now, None), Duration::minutes(5));
        assert_eq!(
            wake_delay(&config, now, Some(now - Duration::minutes(5))),
            Duration::minutes(0)
        );
        assert_eq!(
            wake_delay(&config, now, Some(now - Duration::minutes(20))),
            Duration::minutes(0)
        );
    }

    #[test]
    fn a_halted_queue_selects_nothing_and_a_resumed_one_dispatches() {
        let store = store();
        store.enqueue_plan("plan-a", 10, 2, None).unwrap();
        store.halt_queue().unwrap();

        let halted = tick(&store, &config(), ts(1_700_000_000), "sched").unwrap();
        assert!(halted.halted);
        assert!(halted.drivers.is_empty());
        assert_eq!(
            store.queue_entry("plan-a").unwrap().unwrap().state,
            plan_store::QUEUE_STATE_PAUSED
        );

        // Halting paused the queued row; a fresh enqueue after resume is
        // selected on the next tick.
        store.resume_queue().unwrap();
        store.enqueue_plan("plan-b", 20, 2, None).unwrap();
        let resumed = tick(&store, &config(), ts(1_700_000_060), "sched").unwrap();
        assert!(!resumed.halted);
        let plan_ids: Vec<&str> = resumed
            .drivers
            .iter()
            .map(|driver| driver.plan_id.as_str())
            .collect();
        assert_eq!(plan_ids, ["plan-b"]);
    }

    #[test]
    fn a_tick_selects_queued_plans_up_to_budget_and_marks_them_running() {
        let store = store();
        for (plan_id, rank, budget) in [("plan-a", 10, 2), ("plan-b", 20, 2), ("plan-c", 30, 2)] {
            store.enqueue_plan(plan_id, rank, budget, None).unwrap();
        }
        // The first queued row's budget (2) caps the selection at two.
        let outcome = tick(&store, &config(), ts(1_700_000_000), "sched").unwrap();
        assert!(!outcome.halted);
        let plan_ids: Vec<&str> = outcome
            .drivers
            .iter()
            .map(|driver| driver.plan_id.as_str())
            .collect();
        assert_eq!(plan_ids, ["plan-a", "plan-b"]);

        for plan_id in ["plan-a", "plan-b"] {
            let entry = store.queue_entry(plan_id).unwrap().unwrap();
            assert_eq!(entry.state, plan_store::QUEUE_STATE_RUNNING);
            assert_eq!(
                entry.holder.as_deref(),
                Some(&format!("sched:{plan_id}")[..])
            );
        }
        // The third plan stays queued for the next tick.
        assert_eq!(
            store.queue_entry("plan-c").unwrap().unwrap().state,
            plan_store::QUEUE_STATE_QUEUED
        );
    }

    #[test]
    fn a_tick_produces_the_fan_out_dispatch_spec_per_selected_plan() {
        let store = store();
        store.enqueue_plan("plan-a", 10, 1, None).unwrap();
        store.enqueue_plan("plan-b", 20, 1, None).unwrap();

        let outcome = tick(&store, &config(), ts(1_700_000_000), "sched").unwrap();
        let driver = &outcome.drivers[0];
        assert_eq!(driver.plan_id, "plan-a");
        assert_eq!(driver.label, "Driver: plan-a");
        assert_eq!(driver.message, driver_brief("plan-a"));
        assert_eq!(driver.model.as_deref(), Some("deepseek/deepseek-flash"));
        let expected_tools: Vec<String> = crate::role_tool_allowlist("orchestrator")
            .iter()
            .map(|tool| tool.to_string())
            .collect();
        assert_eq!(driver.tools, expected_tools);
    }

    #[test]
    fn the_wake_stamp_advances_on_the_schedule_and_fires_overdue_now() {
        let store = store();
        let schedule = Schedule::parse("5m").expect("schedule");
        let now = ts(1_700_000_000);

        // First tick: nothing to do, but the wake stamp is recorded.
        tick(&store, &config(), now, "sched").unwrap();
        assert_eq!(last_wake_at(&store).unwrap(), Some(now));

        // Never woken before: next wake is one interval from now.
        assert_eq!(next_wake(schedule, now, None), now + Duration::minutes(5));
        // Woke two intervals ago: overdue, so it fires immediately.
        assert_eq!(
            next_wake(schedule, now, Some(now - Duration::minutes(10))),
            now
        );
        // Woke one interval ago: due now.
        assert_eq!(
            next_wake(schedule, now, Some(now - Duration::minutes(5))),
            now
        );
        // Woke just now: next wake is a full interval out.
        assert_eq!(
            next_wake(schedule, now, Some(now)),
            now + Duration::minutes(5)
        );
    }

    #[test]
    fn a_restarted_scheduler_re_selects_the_same_queued_work() {
        let store = store();
        store.enqueue_plan("plan-a", 10, 2, None).unwrap();
        store.enqueue_plan("plan-b", 20, 2, None).unwrap();

        // First tick claims plan-a and marks it running.
        let first = tick(&store, &config(), ts(1_700_000_000), "sched").unwrap();
        assert_eq!(first.drivers.len(), 2);

        // A fresh scheduler over the same store sees the persisted state: the
        // running plans are not selected again, and a newly queued plan is.
        store.enqueue_plan("plan-c", 30, 2, None).unwrap();
        let second = tick(&store, &config(), ts(1_700_000_060), "sched-2").unwrap();
        let plan_ids: Vec<&str> = second
            .drivers
            .iter()
            .map(|driver| driver.plan_id.as_str())
            .collect();
        assert_eq!(plan_ids, ["plan-c"]);
        assert_eq!(
            last_wake_at(&store).unwrap(),
            Some(ts(1_700_000_060)),
            "the restarted scheduler advances the persisted wake stamp"
        );
    }

    #[test]
    fn the_control_api_shares_the_same_queue_as_the_agent() {
        let store = store();

        let enqueue = handle_control_request(
            &store,
            ControlRequest::Enqueue {
                plan_id: "plan-a".to_string(),
                rank: 10,
                budget: 2,
            },
        );
        assert!(matches!(enqueue, ControlResponse::Success { .. }));
        // The agent-side queue read sees the API-enqueued plan.
        assert_eq!(
            store.queue_entry("plan-a").unwrap().unwrap().state,
            "queued"
        );

        let ControlResponse::Queue { entries, halted } =
            handle_control_request(&store, ControlRequest::Queue)
        else {
            panic!("expected Queue response");
        };
        assert_eq!(entries.len(), 1);
        assert!(!halted);

        let stop = handle_control_request(&store, ControlRequest::StopAll);
        assert!(matches!(stop, ControlResponse::Success { .. }));
        assert!(store.queue_halted().unwrap());

        let resume = handle_control_request(&store, ControlRequest::ResumeQueue);
        assert!(matches!(resume, ControlResponse::Success { .. }));
        assert!(!store.queue_halted().unwrap());

        handle_control_request(
            &store,
            ControlRequest::Dequeue {
                plan_id: "plan-a".to_string(),
            },
        );
        assert_eq!(store.queue_state("plan-a").unwrap(), "none");
    }

    #[test]
    fn the_control_socket_enqueues_into_the_shared_queue() {
        use std::io::{BufRead as _, BufReader, Write as _};

        let dir = std::env::temp_dir().join(format!(
            "zed-composer-control-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("plans.db");
        let path_for_server = path.clone();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            // Serve exactly one connection then return.
            let incoming = listener.incoming().next();
            let stream = incoming.expect("one connection").expect("accept");
            let open = || PlanStore::open_at(&path_for_server);
            handle_control_connection(stream, &open).expect("handle control connection");
        });

        let mut client = std::net::TcpStream::connect(addr).unwrap();
        let request = ControlRequest::Enqueue {
            plan_id: "plan-a".to_string(),
            rank: 10,
            budget: 2,
        };
        let mut line = serde_json::to_string(&request).unwrap();
        line.push('\n');
        client.write_all(line.as_bytes()).unwrap();
        client.flush().unwrap();

        let mut response_line = String::new();
        BufReader::new(client)
            .read_line(&mut response_line)
            .unwrap();
        let response: ControlResponse =
            serde_json::from_str(response_line.trim()).expect("valid response JSON");
        assert!(matches!(response, ControlResponse::Success { .. }));
        server.join().expect("server thread");

        // The enqueue landed in the store the agent reads: one shared queue.
        let store = PlanStore::open_at(&path).unwrap();
        let entry = store.queue_entry("plan-a").unwrap().unwrap();
        assert_eq!(entry.state, plan_store::QUEUE_STATE_QUEUED);
        assert_eq!(entry.rank, Some(10));
        assert_eq!(entry.budget, Some(2));

        drop(store);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn control_requests_round_trip_as_json() {
        let request = ControlRequest::Enqueue {
            plan_id: "plan-a".to_string(),
            rank: 10,
            budget: 2,
        };
        let serialized = serde_json::to_value(&request).expect("serialize");
        assert_eq!(serialized["operation"], serde_json::json!("enqueue"));
        let round_tripped: ControlRequest =
            serde_json::from_value(serialized).expect("deserialize");
        assert_eq!(round_tripped, request);
    }
}
