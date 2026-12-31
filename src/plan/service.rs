use std::{collections::HashMap, path::Path, rc::Rc};

use thiserror::Error;

use crate::{
    plan::{GitRepository, PlanError, PlanGraph},
    runtime::{
        Command, CommandKind, MutableState, RunId, RuntimeError, TaskStatus, TaskSupersession,
    },
    store::{RuntimeStateResult, Store, StoreError},
};

#[derive(Debug, Error)]
pub enum ReconcileRunError {
    #[error(transparent)]
    Plan(#[from] PlanError),

    #[error(transparent)]
    Storage(#[from] StoreError),

    #[error(transparent)]
    Runtime(#[from] RuntimeError),
}

/// Plan graphs by revision. A commit never changes, so its graph is read
/// from Git once; a name that can move, a branch say, is read every time.
pub struct PlanReader {
    repository: GitRepository,
    graphs: HashMap<String, Rc<PlanGraph>>,
}

impl PlanReader {
    pub fn new(workspace: &Path) -> Self {
        Self {
            repository: GitRepository::new(workspace.parent().unwrap_or(workspace)),
            graphs: HashMap::new(),
        }
    }

    pub fn read(&mut self, revision: &str) -> Result<Rc<PlanGraph>, PlanError> {
        if let Some(graph) = self.graphs.get(revision) {
            return Ok(Rc::clone(graph));
        }
        let graph = Rc::new(PlanGraph::from_git(&self.repository, revision)?);
        let is_commit =
            revision.len() >= 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit());
        if is_commit {
            self.graphs.insert(revision.to_owned(), Rc::clone(&graph));
        }
        Ok(graph)
    }
}

/// Bring a run in line with `revision`.
///
/// The change is worked out inside the transaction that records it, from the
/// state that transaction sees: a worker finishing at the same moment comes
/// entirely before it or entirely after.
///
/// A run that is at rest with work still pending, and none of it ready, will
/// never move again: something upstream failed or left the plan. Such a run
/// is failed here, where both the plan and the state are known.
pub fn reconcile_run(
    plans: &mut PlanReader,
    store: &mut Store,
    run_id: &RunId,
    revision: &str,
    superseded: Vec<TaskSupersession>,
    now: &str,
) -> Result<RuntimeStateResult, ReconcileRunError> {
    let active_revision = store.runtime_state(run_id)?.plan_revision;
    if active_revision != revision {
        store.ensure_approved_plan_revision(run_id.as_str(), revision)?;
    }
    let old_plan = plans.read(&active_revision)?;
    let new_plan = plans.read(revision)?;
    store.apply_runtime_command_with(run_id, |state| {
        if state.plan_revision != active_revision {
            return Err(StoreError::PlanConflict {
                run_id: run_id.to_string(),
                expected: active_revision.clone(),
                actual: state.plan_revision.clone(),
            }
            .into());
        }
        next_command(&old_plan, &new_plan, state, revision, superseded, now)
    })
}

fn next_command(
    old_plan: &PlanGraph,
    new_plan: &PlanGraph,
    state: &MutableState,
    revision: &str,
    superseded: Vec<TaskSupersession>,
    now: &str,
) -> Result<Command, ReconcileRunError> {
    let change = crate::plan::reconcile(old_plan, new_plan, state, superseded, now)?;
    let stranded = change.is_empty()
        && state.plan_revision == revision
        && state.is_at_rest()
        && state
            .tasks
            .values()
            .any(|task| task.status == TaskStatus::Pending)
        && !new_plan.has_deferred_work(state, now);
    if stranded {
        return Ok(Command::new(
            format!("strand-{}-{}", state.run_id, state.history_version),
            CommandKind::FailRun {
                now: now.to_owned(),
            },
        )?);
    }
    Ok(state.reconcile_plan(
        revision.to_owned(),
        change.discovered,
        change.ready,
        change.invalidated,
        change.superseded,
        now.to_owned(),
    )?)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::next_command;
    use crate::{
        domain::{Actor, Edge, EdgeType, Issue, IssueDraft, IssueId, IssueKind, Priority},
        plan::PlanGraph,
        runtime::{
            AttemptId, Command, CommandKind, EventKind, MutableState, RunId, RunStatus, TaskId,
            TaskStatus, TimerId,
        },
    };

    const NOW: &str = "2026-10-01T00:00:00Z";

    #[derive(Debug, Clone, Copy)]
    enum Fate {
        Succeed,
        Fail,
        Retry,
        AskForPlan,
    }

    fn id(index: usize) -> IssueId {
        IssueId::new(format!("ag-{index:06}")).expect("id")
    }

    /// Issues, of which some are epics, and edges that only point back.
    fn plan(size: usize) -> impl Strategy<Value = PlanGraph> {
        let kinds = prop::collection::vec(prop::bool::weighted(0.2), size);
        let links = prop::collection::vec((0..size, 0..size, any::<bool>()), 0..size * 2);
        (kinds, links).prop_map(|(epics, links)| {
            let issues = epics
                .iter()
                .enumerate()
                .map(|(index, epic)| {
                    let draft = IssueDraft {
                        title: format!("issue {index}"),
                        description: String::new(),
                        priority: Priority::new((index % 5) as u8).expect("priority"),
                        kind: if *epic {
                            IssueKind::Epic
                        } else {
                            IssueKind::Task
                        },
                        created_at: NOW.to_owned(),
                    };
                    Issue::from_draft(id(index), draft).expect("issue")
                })
                .collect();
            let mut edges = std::collections::BTreeMap::new();
            for (one, other, parent) in links {
                if one != other {
                    let (from, to) = (one.max(other), one.min(other));
                    let kind = if parent && epics[to] {
                        EdgeType::ParentChild
                    } else {
                        EdgeType::Blocks
                    };
                    let edge = Edge::new(id(from), id(to), kind, NOW.to_owned()).expect("edge");
                    edges.insert((from, to), edge);
                }
            }
            PlanGraph::new(issues, edges.into_values().collect()).expect("graph")
        })
    }

    fn fates() -> impl Strategy<Value = Vec<Fate>> {
        let fate = prop_oneof![
            6 => Just(Fate::Succeed),
            1 => Just(Fate::Fail),
            2 => Just(Fate::Retry),
            1 => Just(Fate::AskForPlan),
        ];
        prop::collection::vec(fate, 64)
    }

    fn step(state: &mut MutableState, kind: CommandKind) {
        let request = format!("step-{}", state.history_version);
        state
            .handle(Command::new(request, kind).expect("command"))
            .expect("a legal step");
    }

    /// Hand the task to a worker and let it meet its fate.
    fn attempt(state: &mut MutableState, task_id: &TaskId, fate: Fate) {
        let version = state.history_version;
        let attempt_id = AttemptId::new(format!("attempt-{version}")).expect("attempt");
        let worker = Actor::new("worker").expect("worker");
        let (task_id, now) = (task_id.clone(), NOW.to_owned());
        step(
            state,
            CommandKind::ClaimTask {
                task_id: task_id.clone(),
                attempt_id: attempt_id.clone(),
                worker: worker.clone(),
                now: now.clone(),
            },
        );
        step(
            state,
            CommandKind::StartAttempt {
                task_id: task_id.clone(),
                attempt_id: attempt_id.clone(),
                worker: worker.clone(),
                now: now.clone(),
            },
        );
        step(
            state,
            match fate {
                Fate::Succeed => CommandKind::CompleteTask {
                    task_id,
                    attempt_id,
                    worker,
                    result: serde_json::json!({}),
                    now,
                },
                Fate::Fail => CommandKind::FailTask {
                    task_id,
                    attempt_id,
                    worker,
                    error: "failed".to_owned(),
                    now,
                },
                Fate::Retry => CommandKind::RetryTask {
                    task_id,
                    attempt_id,
                    worker,
                    timer_id: TimerId::new(format!("timer-{version}")).expect("timer"),
                    retry_at: now.clone(),
                    error: "again".to_owned(),
                    now,
                },
                Fate::AskForPlan => CommandKind::WaitTask {
                    task_id,
                    attempt_id,
                    worker,
                    reason: "needs a plan".to_owned(),
                    now,
                },
            },
        );
    }

    proptest! {
        /// Whatever the plans look like and however the tasks turn out, a run
        /// comes to an end, and no task is queued before its blockers are done.
        #[test]
        fn every_run_ends(plans in prop::collection::vec(plan(8), 1..4), fates in fates()) {
            let mut state = MutableState::new(RunId::new("run").expect("run"), "0").expect("state");
            step(&mut state, CommandKind::StartRun { now: NOW.to_owned() });
            let mut fates = fates.into_iter();
            let mut current = 0;
            for _ in 0..500 {
                if state.status != RunStatus::Running {
                    break;
                }
                // A plan is approved when a task asks for one. When there is
                // none left, the last one is approved again under a new name.
                let asked = state.tasks.values().any(|task| state.awaits_plan(task));
                let next = current + usize::from(asked);
                let graph = |index: usize| &plans[index.min(plans.len() - 1)];
                let command = next_command(
                    graph(current), graph(next), &state, &next.to_string(), Vec::new(), NOW,
                ).expect("reconcile");
                current = next;
                for event in state.handle(command).expect("a legal reconcile") {
                    let EventKind::TaskScheduled { task_id } = event.kind else {
                        continue;
                    };
                    let issue = IssueId::new(task_id.to_string()).expect("issue");
                    for blocker in graph(current).blockers(&issue) {
                        let blocker = TaskId::new(blocker.to_string()).expect("id");
                        prop_assert_eq!(state.tasks[&blocker].status, TaskStatus::Succeeded);
                    }
                }

                let due = state.timers.values().find(|timer| !timer.fired);
                let scheduled = state
                    .tasks
                    .values()
                    .find(|task| task.status == TaskStatus::Scheduled);
                if let Some(timer_id) = due.map(|timer| timer.timer_id.clone()) {
                    step(&mut state, CommandKind::FireTimer { timer_id, now: NOW.to_owned() });
                } else if let Some(task_id) = scheduled.map(|task| task.task_id.clone()) {
                    let fate = fates.next().unwrap_or(Fate::Succeed);
                    attempt(&mut state, &task_id, fate);
                } else if state.status == RunStatus::Running
                    && state.tasks.values().all(|task| task.status.is_terminal())
                {
                    let failed = state
                        .tasks
                        .values()
                        .any(|task| task.status == TaskStatus::Failed);
                    let now = NOW.to_owned();
                    step(&mut state, if failed {
                        CommandKind::FailRun { now }
                    } else {
                        CommandKind::CompleteRun { now }
                    });
                }
            }
            prop_assert!(
                matches!(state.status, RunStatus::Completed | RunStatus::Failed),
                "still {:?}: {:?}", state.status, state.tasks
            );
            prop_assert!(state.tasks.values().all(|task| task.status.is_terminal()));
        }
    }
}
