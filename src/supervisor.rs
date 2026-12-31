use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    plan::{PlanReader, ReconcileRunError, reconcile_run},
    process,
    runtime::{Command as RuntimeCommand, CommandKind, RunId, RunStatus, RuntimeError, TaskStatus},
    store::{RuntimeVerification, Store, StoreError},
};

#[derive(Debug, Clone)]
pub struct SupervisorOptions {
    pub workers: usize,
    pub provider: String,
    pub model: Option<String>,
    pub agent_cmd: Option<String>,
    pub timeout_seconds: u64,
    pub run_filter: Option<String>,
    pub lease_seconds: i64,
    pub retry_delay_seconds: i64,
    pub tick_ms: u64,
    pub max_steps: u32,
    pub retry_max_attempts: u32,
    pub retry_initial_backoff_seconds: i64,
    pub retry_max_backoff_seconds: i64,
    pub worker_prefix: String,
    pub once: bool,
    pub max_ticks: u64,
    pub verify_every: u64,
    pub worktree: bool,
    pub json: bool,
    pub quiet: bool,
}

impl Default for SupervisorOptions {
    fn default() -> Self {
        Self {
            workers: 1,
            provider: "fake".to_owned(),
            model: None,
            agent_cmd: None,
            timeout_seconds: 120,
            run_filter: None,
            lease_seconds: 60,
            retry_delay_seconds: 1,
            tick_ms: 500,
            max_steps: 100,
            retry_max_attempts: 3,
            retry_initial_backoff_seconds: 5,
            retry_max_backoff_seconds: 300,
            worker_prefix: "worker".to_owned(),
            once: false,
            max_ticks: 0,
            verify_every: 10,
            worktree: false,
            json: false,
            quiet: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileAction {
    pub run_id: String,
    pub revision: String,
    pub reason: String,
    pub events: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFinish {
    pub run_id: String,
    pub status: String,
    pub events: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TickReport {
    pub tick: u64,
    pub at: String,
    pub recovered: Vec<String>,
    pub reconciled: Vec<ReconcileAction>,
    pub timers_fired: Vec<String>,
    pub finished: Vec<RunFinish>,
    pub verifications: Vec<RuntimeVerification>,
    pub errors: Vec<String>,
}

impl TickReport {
    pub fn is_empty(&self) -> bool {
        self.recovered.is_empty()
            && self.reconciled.is_empty()
            && self.timers_fired.is_empty()
            && self.finished.is_empty()
            && self.errors.is_empty()
    }
}

#[derive(Debug, Error)]
pub enum SupervisorError {
    #[error(transparent)]
    Storage(#[from] StoreError),

    #[error(transparent)]
    Reconcile(#[from] ReconcileRunError),

    #[error("invalid supervisor options: {message}")]
    InvalidOptions { message: String },

    #[error("supervisor failed to {operation}: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to format supervisor timestamp: {0}")]
    Time(String),
}

pub fn validate_options(options: &SupervisorOptions) -> Result<(), SupervisorError> {
    if options.lease_seconds <= 0 {
        return Err(SupervisorError::InvalidOptions {
            message: "lease_seconds must be greater than zero".to_owned(),
        });
    }
    if options.retry_delay_seconds < 0 {
        return Err(SupervisorError::InvalidOptions {
            message: "retry_delay must not be negative".to_owned(),
        });
    }
    if options.tick_ms == 0 {
        return Err(SupervisorError::InvalidOptions {
            message: "tick_ms must be greater than zero".to_owned(),
        });
    }
    if options.max_steps == 0 {
        return Err(SupervisorError::InvalidOptions {
            message: "max_steps must be greater than zero".to_owned(),
        });
    }
    if options.retry_max_attempts == 0 {
        return Err(SupervisorError::InvalidOptions {
            message: "retry_max_attempts must be greater than zero".to_owned(),
        });
    }
    if options.retry_initial_backoff_seconds < 0
        || options.retry_max_backoff_seconds < options.retry_initial_backoff_seconds
    {
        return Err(SupervisorError::InvalidOptions {
            message: "retry backoff range is invalid".to_owned(),
        });
    }
    if !matches!(
        options.provider.as_str(),
        "fake" | "openai" | "codex" | "claude" | "cli"
    ) {
        return Err(SupervisorError::InvalidOptions {
            message: format!("unsupported worker provider `{}`", options.provider),
        });
    }
    if options.provider == "cli"
        && options
            .agent_cmd
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
    {
        return Err(SupervisorError::InvalidOptions {
            message: "cli provider requires --agent-cmd".to_owned(),
        });
    }
    Ok(())
}

pub fn run_once(
    workspace: &Path,
    store: &mut Store,
    options: &SupervisorOptions,
) -> Result<TickReport, SupervisorError> {
    validate_options(options)?;
    let now = now_rfc3339()?;
    let mut plans = PlanReader::new(workspace);
    Ok(control_tick(&mut plans, store, options, 1, &now, true))
}

pub fn run_forever(
    workspace: &Path,
    mut store: Store,
    options: SupervisorOptions,
    binary: PathBuf,
) -> Result<(), SupervisorError> {
    validate_options(&options)?;
    process::listen_for_stop();
    let mut plans = PlanReader::new(workspace);
    let mut pool = WorkerPool::spawn(&binary, workspace, &options)?;
    let mut tick: u64 = 0;
    loop {
        tick = tick.saturating_add(1);
        let now = now_rfc3339()?;
        let verify = options.verify_every > 0 && tick.is_multiple_of(options.verify_every);
        let report = control_tick(&mut plans, &mut store, &options, tick, &now, verify);
        print_report(&report, &options);
        pool.supervise(&binary, workspace, &options);
        if options.max_ticks > 0 && tick >= options.max_ticks {
            break;
        }
        if process::stop_requested() {
            break;
        }
        thread::sleep(Duration::from_millis(options.tick_ms));
    }
    Ok(())
}

pub fn control_tick(
    plans: &mut PlanReader,
    store: &mut Store,
    options: &SupervisorOptions,
    tick: u64,
    now: &str,
    verify: bool,
) -> TickReport {
    let mut report = TickReport {
        tick,
        at: now.to_owned(),
        ..TickReport::default()
    };
    let runs = match store.list_runtime_runs() {
        Ok(runs) => runs,
        Err(error) => {
            report.errors.push(format!("list runs: {error}"));
            return report;
        }
    };
    let mut active_runs: Vec<RunId> = Vec::new();

    for summary in runs {
        if summary.status != RunStatus::Running {
            continue;
        }
        if let Some(filter) = options.run_filter.as_deref()
            && summary.run_id.as_str() != filter
        {
            continue;
        }
        let run_id = summary.run_id.clone();
        active_runs.push(run_id.clone());

        match store.recover_expired_runtime_tasks(
            &run_id,
            now,
            options.retry_delay_seconds,
            options.retry_max_attempts,
        ) {
            Ok(recovery) => {
                for task in recovery.recovered {
                    report.recovered.push(format!("{run_id}/{task}"));
                }
            }
            Err(error) => report.errors.push(format!("recover {run_id}: {error}")),
        }

        let state = match store.runtime_state(&run_id) {
            Ok(state) => state,
            Err(error) => {
                report.errors.push(format!("state {run_id}: {error}"));
                continue;
            }
        };

        let mut target: Option<(String, String)> = None;
        if state.tasks.is_empty()
            || state
                .tasks
                .values()
                .any(|task| task.status == TaskStatus::Pending)
        {
            target = Some((
                state.plan_revision.clone(),
                "schedule ready work".to_owned(),
            ));
        }
        match store.list_approved_plan_proposals(run_id.as_str()) {
            Ok(proposals) => {
                if let Some(proposal) = proposals.into_iter().find(|proposal| {
                    proposal.base_revision == state.plan_revision
                        && proposal.head_revision != state.plan_revision
                }) {
                    target = Some((
                        proposal.head_revision,
                        format!("approved plan proposal {}", proposal.proposal_id),
                    ));
                }
            }
            Err(error) => report.errors.push(format!("proposals {run_id}: {error}")),
        }

        if let Some((revision, reason)) = target {
            match reconcile_run(plans, store, &run_id, &revision, Vec::new(), now) {
                Ok(result) if result.state.status == RunStatus::Failed => {
                    report.finished.push(RunFinish {
                        run_id: run_id.to_string(),
                        status: "failed".to_owned(),
                        events: result.events.len(),
                    });
                }
                Ok(result) => report.reconciled.push(ReconcileAction {
                    run_id: run_id.to_string(),
                    revision,
                    reason,
                    events: result.events.len(),
                }),
                Err(error) => report.errors.push(format!("reconcile {run_id}: {error}")),
            }
        }
    }

    match store.list_due_runtime_timers(now, 256) {
        Ok(timers) => {
            for timer in timers {
                if !active_runs.contains(&timer.run_id) {
                    continue;
                }
                if let Some(filter) = options.run_filter.as_deref()
                    && timer.run_id.as_str() != filter
                {
                    continue;
                }
                match store.fire_runtime_timer(timer.timer_id.clone(), now) {
                    Ok(_) => report
                        .timers_fired
                        .push(format!("{}/{}", timer.run_id, timer.timer_id)),
                    Err(StoreError::RuntimeTimerConflict { .. }) => {}
                    Err(StoreError::Runtime(
                        RuntimeError::TimerAlreadyFired { .. }
                        | RuntimeError::TimerNotDue { .. }
                        | RuntimeError::TimerNotFound { .. },
                    )) => {}
                    Err(error) => report
                        .errors
                        .push(format!("fire {}: {error}", timer.timer_id)),
                }
            }
        }
        Err(error) => report.errors.push(format!("list timers: {error}")),
    }

    finish_runs(store, &active_runs, now, &mut report);

    if verify {
        match store.list_runtime_runs() {
            Ok(runs) => {
                for summary in runs {
                    if let Some(filter) = options.run_filter.as_deref()
                        && summary.run_id.as_str() != filter
                    {
                        continue;
                    }
                    match store.verify_runtime_state(&summary.run_id) {
                        Ok(verification) => report.verifications.push(verification),
                        Err(error) => report
                            .errors
                            .push(format!("verify {}: {error}", summary.run_id)),
                    }
                }
            }
            Err(error) => report.errors.push(format!("list runs for verify: {error}")),
        }
    }

    report
}

fn finish_runs(store: &mut Store, active_runs: &[RunId], now: &str, report: &mut TickReport) {
    for run_id in active_runs {
        let state = match store.runtime_state(run_id) {
            Ok(state) => state,
            Err(error) => {
                report.errors.push(format!("finish {run_id}: {error}"));
                continue;
            }
        };
        if state.status != RunStatus::Running {
            continue;
        }
        let unfinished = state.tasks.values().any(|task| !task.status.is_terminal());
        if unfinished || state.timers.values().any(|timer| !timer.fired) {
            continue;
        }
        let failed = state
            .tasks
            .values()
            .any(|task| task.status == TaskStatus::Failed);
        let (kind, status) = if failed {
            (
                CommandKind::FailRun {
                    now: now.to_owned(),
                },
                "failed",
            )
        } else {
            (
                CommandKind::CompleteRun {
                    now: now.to_owned(),
                },
                "completed",
            )
        };
        let command =
            match RuntimeCommand::new(format!("finish-{run_id}-{}", state.history_version), kind) {
                Ok(command) => command,
                Err(error) => {
                    report.errors.push(format!("finish {run_id}: {error}"));
                    continue;
                }
            };
        match store.apply_runtime_command(run_id, command) {
            Ok(result) => report.finished.push(RunFinish {
                run_id: run_id.to_string(),
                status: status.to_owned(),
                events: result.events.len(),
            }),
            Err(error) => report.errors.push(format!("finish {run_id}: {error}")),
        }
    }
}

fn print_report(report: &TickReport, options: &SupervisorOptions) {
    if options.quiet {
        return;
    }
    if options.json {
        if let Ok(line) = serde_json::to_string(report) {
            println!("{line}");
        }
        return;
    }
    if report.is_empty()
        && report
            .verifications
            .iter()
            .all(|verification| verification.valid)
    {
        return;
    }
    for item in &report.recovered {
        println!("[supervisor] recovered lease {item}");
    }
    for action in &report.reconciled {
        println!(
            "[supervisor] reconciled run {} to {} ({} event(s)): {}",
            action.run_id, action.revision, action.events, action.reason
        );
    }
    for timer in &report.timers_fired {
        println!("[supervisor] fired timer {timer}");
    }
    for finish in &report.finished {
        println!("[supervisor] run {} is {}", finish.run_id, finish.status);
    }
    for verification in &report.verifications {
        if !verification.valid {
            println!(
                "[supervisor] history verification failed for {}",
                verification.run_id
            );
        }
    }
    for error in &report.errors {
        eprintln!("[supervisor] error: {error}");
    }
}

/// A worker that lived this long was working: its exit is not one of a row.
const WORKER_SETTLED: Duration = Duration::from_secs(10);
const WORKER_RESTART_CEILING: Duration = Duration::from_secs(30);
/// How long workers get to hand their tasks back before they are killed.
const WORKER_STOP_GRACE: Duration = Duration::from_secs(2);

struct WorkerSlot {
    index: usize,
    child: Option<Child>,
    started_at: Instant,
    /// Exits in a row that came right after a start.
    quick_exits: u32,
}

impl WorkerSlot {
    /// A worker that died is replaced at once; one that keeps dying waits
    /// twice as long each time.
    fn restart_delay(&self) -> Duration {
        match self.quick_exits {
            0 | 1 => Duration::ZERO,
            exits => Duration::from_millis(250)
                .saturating_mul(1 << (exits - 1).min(16))
                .min(WORKER_RESTART_CEILING),
        }
    }

    fn note_exit(&mut self) {
        self.child = None;
        self.quick_exits = if self.started_at.elapsed() < WORKER_SETTLED {
            self.quick_exits.saturating_add(1)
        } else {
            1
        };
    }
}

struct WorkerPool {
    slots: Vec<WorkerSlot>,
}

impl WorkerPool {
    fn spawn(
        binary: &Path,
        workspace: &Path,
        options: &SupervisorOptions,
    ) -> Result<Self, SupervisorError> {
        // Filled one by one: if a later worker does not start, dropping the
        // pool stops the earlier ones.
        let mut pool = Self { slots: Vec::new() };
        for index in 0..options.workers {
            let child = spawn_worker(binary, workspace, options, index)?;
            pool.slots.push(WorkerSlot {
                index,
                child: Some(child),
                started_at: Instant::now(),
                quick_exits: 0,
            });
        }
        Ok(pool)
    }

    fn supervise(&mut self, binary: &Path, workspace: &Path, options: &SupervisorOptions) {
        for slot in &mut self.slots {
            let name = worker_name(options, slot.index);
            if let Some(child) = slot.child.as_mut() {
                let ended = match child.try_wait() {
                    Ok(None) => continue,
                    Ok(Some(status)) => format!("exited ({status})"),
                    Err(error) => format!("unavailable: {error}"),
                };
                slot.note_exit();
                if !options.quiet {
                    let delay = slot.restart_delay();
                    eprintln!("[supervisor] worker {name} {ended}; restarting in {delay:?}");
                }
            }
            if slot.started_at.elapsed() < slot.restart_delay() {
                continue;
            }
            slot.started_at = Instant::now();
            match spawn_worker(binary, workspace, options, slot.index) {
                Ok(child) => slot.child = Some(child),
                Err(error) => {
                    slot.note_exit();
                    if !options.quiet {
                        eprintln!("[supervisor] failed to start worker {name}: {error}");
                    }
                }
            }
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        let mut stopping = self
            .slots
            .iter_mut()
            .filter_map(|slot| slot.child.take())
            .map(|child| (process::ask_to_stop(&child), child))
            .collect::<Vec<_>>();
        let deadline = Instant::now() + WORKER_STOP_GRACE;
        for (asked, child) in &mut stopping {
            while *asked && Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
                thread::sleep(Duration::from_millis(25));
            }
            if !matches!(child.try_wait(), Ok(Some(_))) {
                process::kill_tree(child);
            }
        }
    }
}

fn spawn_worker(
    binary: &Path,
    workspace: &Path,
    options: &SupervisorOptions,
    index: usize,
) -> Result<Child, SupervisorError> {
    let mut command = Command::new(binary);
    command.arg("--workspace").arg(workspace);
    if options.json {
        command.arg("--json");
    }
    if options.quiet {
        command.arg("--quiet");
    }
    command
        .arg("worker")
        .arg("run")
        .arg("--loop")
        .arg("--worker")
        .arg(worker_name(options, index))
        .arg("--provider")
        .arg(&options.provider)
        .arg("--lease-seconds")
        .arg(options.lease_seconds.to_string())
        .arg("--max-steps")
        .arg(options.max_steps.to_string())
        .arg("--timeout-seconds")
        .arg(options.timeout_seconds.to_string())
        .arg("--poll-interval-ms")
        .arg(options.tick_ms.to_string())
        .arg("--retry-max-attempts")
        .arg(options.retry_max_attempts.to_string())
        .arg("--retry-initial-backoff-seconds")
        .arg(options.retry_initial_backoff_seconds.to_string())
        .arg("--retry-max-backoff-seconds")
        .arg(options.retry_max_backoff_seconds.to_string());
    if let Some(model) = &options.model {
        command.arg("--model").arg(model);
    }
    if let Some(agent_cmd) = &options.agent_cmd {
        command.arg("--agent-cmd").arg(agent_cmd);
    }
    if options.worktree {
        command.arg("--worktree");
    }
    process::own_tree(&mut command)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|source| SupervisorError::Io {
            operation: "spawn worker process",
            source,
        })
}

fn worker_name(options: &SupervisorOptions, index: usize) -> String {
    format!("{}-{}", options.worker_prefix, index + 1)
}

fn now_rfc3339() -> Result<String, SupervisorError> {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|error| SupervisorError::Time(error.to_string()))
}
