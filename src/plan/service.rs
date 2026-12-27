use std::path::Path;

use thiserror::Error;

use crate::{
    plan::{GitRepository, PlanError, PlanGraph},
    runtime::{RunId, RuntimeError, TaskSupersession},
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

pub fn reconcile_run(
    workspace: &Path,
    store: &mut Store,
    run_id: &RunId,
    revision: &str,
    reason: &str,
    superseded: Vec<TaskSupersession>,
    now: &str,
) -> Result<RuntimeStateResult, ReconcileRunError> {
    let state = store.runtime_state(run_id)?;
    if state.plan_revision != revision {
        store.ensure_approved_plan_revision(run_id.as_str(), revision)?;
    }
    let project_root = workspace.parent().unwrap_or(workspace);
    let repository = GitRepository::new(project_root);
    let old_plan = PlanGraph::from_git(&repository, &state.plan_revision)?;
    let new_plan = PlanGraph::from_git(&repository, revision)?;
    let change = crate::plan::reconcile(&old_plan, &new_plan, &state, superseded, reason)?;
    let command = state.reconcile_plan(
        revision.to_owned(),
        change.discovered,
        change.ready,
        change.invalidated,
        change.superseded,
        now.to_owned(),
    )?;
    Ok(store.apply_runtime_command(run_id, command)?)
}
