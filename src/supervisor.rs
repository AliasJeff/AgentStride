use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
};

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    plan::{ReconcileRunError, reconcile_run},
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
    Ok(control_tick(workspace, store, options, 1, &now, true))
}

pub fn run_forever(
    workspace: &Path,
    mut store: Store,
    options: SupervisorOptions,
    binary: PathBuf,
) -> Result<(), SupervisorError> {
    validate_options(&options)?;
    install_signal_handlers();
    let mut pool = WorkerPool::spawn(&binary, workspace, &options)?;
    let mut tick: u64 = 0;
    loop {
        tick = tick.saturating_add(1);
        let now = now_rfc3339()?;
        let verify = options.verify_every > 0 && tick.is_multiple_of(options.verify_every);
        let report = control_tick(workspace, &mut store, &options, tick, &now, verify);
        print_report(&report, &options);
        pool.supervise(&binary, workspace, &options);
        if options.max_ticks > 0 && tick >= options.max_ticks {
            break;
        }
        if shutdown_requested() {
            break;
        }
        thread::sleep(Duration::from_millis(options.tick_ms));
    }
    Ok(())
}

#[cfg(unix)]
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_shutdown(_signal: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_signal_handlers() {
    let handler = handle_shutdown as *const () as usize;
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

#[cfg(not(unix))]
fn install_signal_handlers() {}

#[cfg(unix)]
fn shutdown_requested() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}

#[cfg(not(unix))]
fn shutdown_requested() -> bool {
    false
}

pub fn control_tick(
    workspace: &Path,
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

        match store.recover_expired_runtime_tasks(&run_id, now, options.retry_delay_seconds) {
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
            match reconcile_run(
                workspace,
                store,
                &run_id,
                &revision,
                &reason,
                Vec::new(),
                now,
            ) {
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
        let unfinished = state.tasks.values().any(|task| {
            !matches!(
                task.status,
                TaskStatus::Succeeded | TaskStatus::Failed | TaskStatus::Invalidated
            )
        });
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

struct WorkerSlot {
    index: usize,
    child: Option<Child>,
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
        let mut slots = Vec::with_capacity(options.workers);
        for index in 0..options.workers {
            let child = spawn_worker(binary, workspace, options, index)?;
            slots.push(WorkerSlot {
                index,
                child: Some(child),
            });
        }
        Ok(Self { slots })
    }

    fn supervise(&mut self, binary: &Path, workspace: &Path, options: &SupervisorOptions) {
        for slot in &mut self.slots {
            let exited = match slot.child.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => Some(Ok(status)),
                    Ok(None) => None,
                    Err(error) => Some(Err(error)),
                },
                None => Some(Err(std::io::Error::other("worker not running"))),
            };
            if let Some(outcome) = exited {
                slot.child = None;
                if !options.quiet {
                    match outcome {
                        Ok(status) => eprintln!(
                            "[supervisor] worker {} exited ({status}); restarting",
                            worker_name(options, slot.index)
                        ),
                        Err(error) => eprintln!(
                            "[supervisor] worker {} unavailable: {error}; restarting",
                            worker_name(options, slot.index)
                        ),
                    }
                }
            }
            if slot.child.is_none() {
                match spawn_worker(binary, workspace, options, slot.index) {
                    Ok(child) => slot.child = Some(child),
                    Err(error) => {
                        if !options.quiet {
                            eprintln!(
                                "[supervisor] failed to start worker {}: {error}",
                                worker_name(options, slot.index)
                            );
                        }
                    }
                }
            }
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        for slot in &mut self.slots {
            if let Some(child) = slot.child.as_mut() {
                terminate_worker(child);
            }
        }
    }
}

fn terminate_worker(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
        for _ in 0..20 {
            match child.try_wait() {
                Ok(Some(_)) => return,
                _ => thread::sleep(Duration::from_millis(25)),
            }
        }
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let _ = child.wait();
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
        let _ = child.wait();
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
    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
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
