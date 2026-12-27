mod common;

use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

use common::{AS, Project, sleep_ms};

#[test]
fn supervisor_discovers_and_schedules_work_across_waves() {
    let project = Project::new();
    let root = project.add("root task");
    let dependent = project.add("dependent task");
    project.link(&dependent, &root);
    let revision = project.commit_plan("initial plan");
    project.json(&[
        "runtime", "start", "wave-run", "--plan", &revision, "--json",
    ]);

    let report = project.json(&["up", "--once", "--json"]);
    assert_eq!(report["errors"].as_array().expect("errors").len(), 0);
    assert_eq!(
        report["reconciled"].as_array().expect("reconciled").len(),
        1
    );
    assert_eq!(report["verifications"][0]["valid"], true);

    let state = project.state("wave-run");
    assert_eq!(state["tasks"][&root]["status"], "scheduled");
    assert_eq!(state["tasks"][&dependent]["status"], "pending");

    let worker = project.json(&[
        "worker",
        "run",
        "--worker",
        "w1",
        "--provider",
        "fake",
        "--json",
    ]);
    assert_eq!(worker["type"], "completed");

    let report = project.json(&["up", "--once", "--json"]);
    assert_eq!(report["errors"].as_array().expect("errors").len(), 0);
    assert_eq!(
        report["reconciled"].as_array().expect("reconciled").len(),
        1
    );
    let state = project.state("wave-run");
    assert_eq!(state["tasks"][&dependent]["status"], "scheduled");

    let worker = project.json(&[
        "worker",
        "run",
        "--worker",
        "w1",
        "--provider",
        "fake",
        "--json",
    ]);
    assert_eq!(worker["type"], "completed");

    let report = project.json(&["up", "--once", "--json"]);
    assert_eq!(report["errors"].as_array().expect("errors").len(), 0);
    assert_eq!(report["verifications"][0]["valid"], true);
    assert_eq!(report["finished"][0]["status"], "completed");
    let state = project.state("wave-run");
    assert_eq!(state["status"], "completed");
    assert_eq!(state["tasks"][&root]["status"], "succeeded");
    assert_eq!(state["tasks"][&dependent]["status"], "succeeded");
}

#[test]
fn supervisor_recovers_expired_lease_and_fires_due_timer() {
    let project = Project::new();
    let task = project.add("recoverable task");
    let revision = project.commit_plan("recoverable plan");
    project.json(&[
        "runtime",
        "start",
        "recover-run",
        "--plan",
        &revision,
        "--json",
    ]);
    project.json(&["up", "--once", "--json"]);

    let lease_until = (OffsetDateTime::now_utc() + Duration::seconds(1))
        .format(&Rfc3339)
        .expect("lease timestamp");
    let polled = project.json(&[
        "worker",
        "poll",
        "--worker",
        "doomed-worker",
        "--lease-until",
        &lease_until,
        "--json",
    ]);
    let stale_token = polled["token"].as_str().expect("token").to_owned();

    sleep_ms(1200);
    let report = project.json(&["up", "--once", "--retry-delay", "0", "--json"]);
    assert_eq!(report["errors"].as_array().expect("errors").len(), 0);
    assert_eq!(report["recovered"].as_array().expect("recovered").len(), 1);
    assert_eq!(report["timers_fired"].as_array().expect("timers").len(), 1);
    assert_eq!(report["verifications"][0]["valid"], true);

    let stale = project.run(&[
        "worker",
        "complete",
        &stale_token,
        "--result",
        "{}",
        "--json",
    ]);
    assert!(
        !stale.status.success(),
        "stale worker completion must be rejected"
    );

    let worker = project.json(&[
        "worker",
        "run",
        "--worker",
        "replacement-worker",
        "--provider",
        "fake",
        "--json",
    ]);
    assert_eq!(worker["type"], "completed");

    let report = project.json(&["up", "--once", "--json"]);
    assert_eq!(report["errors"].as_array().expect("errors").len(), 0);
    assert_eq!(report["verifications"][0]["valid"], true);
    let state = project.state("recover-run");
    assert_eq!(state["status"], "completed");
    assert_eq!(state["tasks"][&task]["status"], "succeeded");
}

#[test]
fn supervisor_auto_activates_approved_plan_proposal() {
    let project = Project::new();
    let first = project.add("first task");
    let base_revision = project.commit_plan("base plan");
    project.json(&[
        "runtime",
        "start",
        "evolve-run",
        "--plan",
        &base_revision,
        "--json",
    ]);
    project.json(&["up", "--once", "--json"]);
    let worker = project.json(&[
        "worker",
        "run",
        "--worker",
        "w1",
        "--provider",
        "fake",
        "--json",
    ]);
    assert_eq!(worker["type"], "completed");

    let second = project.add("second task");
    let head_revision = project.commit_plan("evolve plan");
    project.json(&[
        "plan",
        "propose",
        "evolve-run",
        "--base",
        &base_revision,
        "--head",
        &head_revision,
        "--author",
        "planner",
        "--reason",
        "add a second task",
        "--id",
        "proposal-evolve",
        "--json",
    ]);
    project.json(&[
        "plan",
        "approve",
        "proposal-evolve",
        "--actor",
        "reviewer",
        "--json",
    ]);

    let report = project.json(&["up", "--once", "--json"]);
    assert_eq!(report["errors"].as_array().expect("errors").len(), 0);
    let reconciled = report["reconciled"].as_array().expect("reconciled");
    assert_eq!(reconciled.len(), 1);
    assert_eq!(reconciled[0]["revision"], head_revision);
    assert!(
        reconciled[0]["reason"]
            .as_str()
            .expect("reason")
            .contains("proposal-evolve")
    );

    let state = project.state("evolve-run");
    assert_eq!(state["plan_revision"], head_revision);
    assert_eq!(state["tasks"][&first]["status"], "succeeded");
    assert_eq!(state["tasks"][&second]["status"], "scheduled");

    let events = project.events("evolve-run");
    let succeeded_first = events
        .iter()
        .filter(|event| {
            event["kind"]["type"] == "task_succeeded" && event["kind"]["task_id"] == first
        })
        .count();
    assert_eq!(succeeded_first, 1, "completed work must not rerun");

    let worker = project.json(&[
        "worker",
        "run",
        "--worker",
        "w1",
        "--provider",
        "fake",
        "--json",
    ]);
    assert_eq!(worker["type"], "completed");
    let report = project.json(&["up", "--once", "--json"]);
    assert_eq!(report["verifications"][0]["valid"], true);
    let state = project.state("evolve-run");
    assert_eq!(state["status"], "completed");
    assert_eq!(state["tasks"][&second]["status"], "succeeded");
}

#[test]
fn concurrent_worker_processes_complete_each_task_once() {
    let project = Project::new();
    let tasks = (0..4)
        .map(|index| project.add(&format!("parallel task {index}")))
        .collect::<Vec<_>>();
    let revision = project.commit_plan("parallel plan");
    project.json(&[
        "runtime",
        "start",
        "parallel-run",
        "--plan",
        &revision,
        "--json",
    ]);
    project.json(&["up", "--once", "--json"]);

    let children = (0..4)
        .map(|index| {
            std::process::Command::new(AS)
                .arg("--workspace")
                .arg(project.root())
                .args([
                    "worker",
                    "run",
                    "--worker",
                    &format!("worker-{index}"),
                    "--provider",
                    "fake",
                    "--json",
                ])
                .current_dir(project.root())
                .spawn()
                .expect("spawn worker")
        })
        .collect::<Vec<_>>();
    for mut child in children {
        let status = child.wait().expect("wait worker");
        assert!(status.success(), "worker process failed: {status}");
    }

    let report = project.json(&["up", "--once", "--json"]);
    assert_eq!(report["errors"].as_array().expect("errors").len(), 0);
    assert_eq!(report["verifications"][0]["valid"], true);
    let state = project.state("parallel-run");
    for task in &tasks {
        assert_eq!(state["tasks"][task]["status"], "succeeded");
    }
    let events = project.events("parallel-run");
    for task in &tasks {
        let succeeded = events
            .iter()
            .filter(|event| {
                event["kind"]["type"] == "task_succeeded" && event["kind"]["task_id"] == *task
            })
            .count();
        assert_eq!(succeeded, 1, "task {task} must succeed exactly once");
    }
}

#[test]
fn supervisor_runs_cli_agent_with_retry_timer() {
    let project = Project::new();
    let task = project.add("agent task");
    let revision = project.commit_plan("agent plan");
    project.json(&[
        "runtime",
        "start",
        "agent-run",
        "--plan",
        &revision,
        "--json",
    ]);

    let script = project.root().join("stub-agent.sh");
    let counter = project.root().join("stub-count.txt");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         count_file=\"$1\"\n\
         n=0\n\
         if [ -f \"$count_file\" ]; then n=$(cat \"$count_file\"); fi\n\
         n=$((n+1))\n\
         echo \"$n\" > \"$count_file\"\n\
         if [ \"$n\" -eq 1 ]; then\n\
           echo \"rate limit: try again\" >&2\n\
           exit 1\n\
         fi\n\
         echo \"stub agent completed task\"\n\
         exit 0\n",
    )
    .expect("write stub script");
    let agent_cmd = format!("sh '{}' '{}'", script.display(), counter.display());

    let output = project.run(&[
        "up",
        "--workers",
        "1",
        "--provider",
        "cli",
        "--agent-cmd",
        &agent_cmd,
        "--lease-seconds",
        "5",
        "--tick-ms",
        "100",
        "--retry-initial-backoff-seconds",
        "0",
        "--retry-max-backoff-seconds",
        "0",
        "--max-ticks",
        "30",
        "--verify-every",
        "5",
        "--worktree",
    ]);
    assert!(
        output.status.success(),
        "supervisor failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let state = project.state("agent-run");
    assert_eq!(state["tasks"][&task]["status"], "succeeded");
    assert_eq!(state["status"], "completed");
    assert_eq!(
        std::fs::read_to_string(&counter).expect("counter").trim(),
        "2",
        "the stub agent should have been invoked twice"
    );

    let events = project.events("agent-run");
    assert!(
        events
            .iter()
            .any(|event| event["kind"]["type"] == "run_completed"),
        "supervisor should finish a quiescent run"
    );
    let completed = events
        .iter()
        .find(|event| event["kind"]["type"] == "task_succeeded")
        .expect("task_succeeded event");
    let summary = completed["kind"]["result"]["summary"]
        .as_str()
        .unwrap_or_default();
    assert!(
        summary.contains("stub agent completed task"),
        "unexpected summary: {summary}"
    );
    assert_eq!(completed["kind"]["result"]["worktree"]["isolated"], true);
    assert!(
        completed["kind"]["result"]["worktree"]["branch"]
            .as_str()
            .expect("branch")
            .starts_with("agent-stride/")
    );
    let mut artifacts = std::fs::read_dir(project.workspace().join("agents"))
        .expect("agents dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    artifacts.sort();
    assert!(
        artifacts.iter().any(|name| name.ends_with(".stdout.log")),
        "expected agent log artifacts, found {artifacts:?}"
    );
}

#[test]
fn cli_agent_heartbeat_keeps_a_long_attempt_alive() {
    let project = Project::new();
    let task = project.add("slow task");
    let revision = project.commit_plan("slow plan");
    project.json(&[
        "runtime", "start", "slow-run", "--plan", &revision, "--json",
    ]);
    project.json(&["up", "--once", "--json"]);

    let script = project.root().join("slow-agent.sh");
    std::fs::write(&script, "#!/bin/sh\nsleep 2\necho slow agent done\n")
        .expect("write slow script");
    let agent_cmd = format!("sh '{}'", script.display());
    let worker = project.json(&[
        "worker",
        "run",
        "--worker",
        "slow-worker",
        "--provider",
        "cli",
        "--agent-cmd",
        &agent_cmd,
        "--lease-seconds",
        "1",
        "--timeout-seconds",
        "15",
        "--max-steps",
        "5",
        "--json",
    ]);
    assert_eq!(
        worker["type"], "completed",
        "heartbeat should keep lease alive: {worker}"
    );
    let state = project.state("slow-run");
    assert_eq!(state["tasks"][&task]["status"], "succeeded");
}

#[test]
fn supervisor_rejects_invalid_options() {
    let project = Project::new();
    let output = project.run(&["up", "--once", "--tick-ms", "0"]);
    assert!(!output.status.success());
    let output = project.run(&["up", "--once", "--provider", "cli"]);
    assert!(!output.status.success());
}

#[test]
fn supervisor_marks_a_run_failed_when_a_task_permanently_fails() {
    let project = Project::new();
    let task = project.add("doomed task");
    let revision = project.commit_plan("doomed plan");
    project.json(&[
        "runtime",
        "start",
        "failed-run",
        "--plan",
        &revision,
        "--json",
    ]);

    let script = project.root().join("doomed-agent.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\necho 'fatal: configuration is invalid' >&2\nexit 1\n",
    )
    .expect("write doomed script");
    let agent_cmd = format!("sh '{}'", script.display());
    let output = project.run(&[
        "up",
        "--workers",
        "1",
        "--provider",
        "cli",
        "--agent-cmd",
        &agent_cmd,
        "--tick-ms",
        "100",
        "--max-ticks",
        "20",
        "--verify-every",
        "5",
    ]);
    assert!(
        output.status.success(),
        "supervisor failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let state = project.state("failed-run");
    assert_eq!(state["tasks"][&task]["status"], "failed");
    assert_eq!(state["status"], "failed");
    let events = project.events("failed-run");
    assert!(
        events
            .iter()
            .any(|event| event["kind"]["type"] == "run_failed"),
        "supervisor should fail a run with failed tasks"
    );
}

#[test]
fn runtime_complete_cli_requires_terminal_tasks() {
    let project = Project::new();
    let task = project.add("manual completion task");
    let revision = project.commit_plan("manual complete plan");
    project.json(&[
        "runtime",
        "start",
        "manual-run",
        "--plan",
        &revision,
        "--json",
    ]);
    project.json(&["up", "--once", "--json"]);

    let early = project.run(&["runtime", "complete", "manual-run", "--json"]);
    assert!(
        !early.status.success(),
        "run with active work must not complete"
    );

    let worker = project.json(&[
        "worker",
        "run",
        "--worker",
        "w1",
        "--provider",
        "fake",
        "--json",
    ]);
    assert_eq!(worker["type"], "completed");
    let state = project.state("manual-run");
    assert_eq!(state["tasks"][&task]["status"], "succeeded");
    assert_eq!(state["status"], "running");

    let result = project.json(&["runtime", "complete", "manual-run", "--json"]);
    assert_eq!(result["state"]["status"], "completed");
    let events = project.events("manual-run");
    assert!(
        events
            .iter()
            .any(|event| event["kind"]["type"] == "run_completed")
    );
}
