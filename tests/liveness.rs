//! A run always comes to an end, and an agent's work is never dropped on the
//! way there.

mod common;

use std::process::Command;

use common::{Project, sleep_ms};
use serde_json::Value;

fn start(project: &Project, run: &str) -> String {
    let revision = project.commit_plan("plan");
    project.json(&["runtime", "start", run, "--plan", &revision, "--json"]);
    tick(project);
    revision
}

fn tick(project: &Project) -> Value {
    let report = project.json(&["up", "--once", "--retry-delay", "0", "--json"]);
    assert_eq!(report["errors"], serde_json::json!([]), "{report}");
    for verification in report["verifications"].as_array().expect("verifications") {
        assert_eq!(verification["valid"], true, "{report}");
    }
    report
}

fn work(project: &Project, extra: &[&str]) -> Value {
    let mut args = vec!["worker", "run", "--worker", "w", "--json"];
    args.extend(extra);
    project.json(&args)
}

/// Run a shell script as the agent, in a worktree.
fn agent(project: &Project, script: &str, extra: &[&str]) -> Value {
    let path = project.root().join("agent.sh");
    std::fs::write(&path, script).expect("write agent");
    let command = format!("sh '{}'", path.display());
    let mut args = vec!["--provider", "cli", "--agent-cmd", &command, "--worktree"];
    args.extend(extra);
    work(project, &args)
}

fn propose(project: &Project, run: &str, base: &str, id: &str) {
    let head = project.commit_plan("next plan");
    project.json(&[
        "plan", "propose", run, "--base", base, "--head", &head, "--author", "planner", "--reason",
        "replan", "--id", id, "--json",
    ]);
    project.json(&["plan", "approve", id, "--actor", "human", "--json"]);
}

fn show(project: &Project, commit: &str, file: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["show", &format!("{commit}:{file}")])
        .current_dir(project.root())
        .output()
        .expect("git show");
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn commit_of(state: &Value, task: &str) -> String {
    state["tasks"][task]["result"]["worktree"]["commit"]
        .as_str()
        .expect("worktree commit")
        .to_owned()
}

#[test]
fn a_failed_task_ends_the_run_and_closes_what_waited_for_it() {
    let project = Project::new();
    let first = project.add("first");
    let second = project.add("second");
    let third = project.add("third");
    project.link(&second, &first);
    project.link(&third, &second);
    start(&project, "run");

    let result = agent(&project, "echo broken >&2; exit 1\n", &[]);
    assert_eq!(result["type"], "failed");
    let report = tick(&project);
    assert_eq!(report["finished"][0]["status"], "failed");

    let state = project.state("run");
    assert_eq!(state["status"], "failed");
    assert_eq!(state["tasks"][&first]["status"], "failed");
    assert_eq!(state["tasks"][&second]["status"], "invalidated");
    assert_eq!(state["tasks"][&third]["status"], "invalidated");
}

#[test]
fn a_failure_does_not_stop_work_that_does_not_need_it() {
    let project = Project::new();
    let first = project.add("first");
    let second = project.add("second");
    let independent = project.add("independent");
    let after = project.add("after independent");
    project.link(&second, &first);
    project.link(&after, &independent);
    start(&project, "run");
    let failed = agent(&project, "exit 1\n", &[]);
    assert_eq!(failed["type"], "failed");
    tick(&project);
    assert_eq!(project.state("run")["status"], "running");
    while project.state("run")["status"] == "running" {
        work(&project, &[]);
        tick(&project);
    }
    let state = project.state("run");
    let succeeded = [&first, &second, &independent, &after]
        .iter()
        .filter(|task| state["tasks"][**task]["status"] == "succeeded")
        .count();
    assert_eq!(state["status"], "failed");
    assert_eq!(succeeded, 2, "the other branch runs to its end: {state}");
}

#[test]
fn a_task_waiting_for_a_plan_goes_on_when_one_is_approved() {
    let project = Project::new();
    let task = project.add("needs a plan");
    let base = start(&project, "run");
    let result = work(&project, &["--proposal-id", "proposal"]);
    assert_eq!(result["type"], "waiting");

    tick(&project);
    let state = project.state("run");
    assert_eq!(state["tasks"][&task]["status"], "waiting");
    assert_eq!(state["status"], "running", "a human still has to answer");

    // The new plan puts work in front of the task that asked for it.
    let groundwork = project.add("groundwork");
    project.link(&task, &groundwork);
    propose(&project, "run", &base, "proposal");
    tick(&project);
    let state = project.state("run");
    assert_eq!(state["tasks"][&groundwork]["status"], "scheduled");
    assert_eq!(state["tasks"][&task]["status"], "pending");

    work(&project, &[]);
    tick(&project);
    work(&project, &[]);
    tick(&project);
    let state = project.state("run");
    assert_eq!(state["tasks"][&task]["status"], "succeeded");
    assert_eq!(state["status"], "completed");
}

#[test]
fn the_retry_timer_of_a_removed_task_does_not_hold_the_run() {
    let project = Project::new();
    let flaky = project.add("flaky");
    let base = start(&project, "run");
    let result = agent(
        &project,
        "echo 'rate limit' >&2; exit 1\n",
        &[
            "--retry-initial-backoff-seconds",
            "1",
            "--retry-max-backoff-seconds",
            "1",
        ],
    );
    assert_eq!(result["type"], "retry_scheduled");

    project.json(&["close", &flaky, "--reason", "not needed", "--json"]);
    propose(&project, "run", &base, "drop");
    tick(&project);
    sleep_ms(1_200);
    tick(&project);
    let state = project.state("run");
    assert_eq!(state["tasks"][&flaky]["status"], "invalidated");
    assert_eq!(state["status"], "completed");
}

#[test]
fn an_epic_groups_tasks_and_does_no_work_itself() {
    let project = Project::new();
    let epic = project.json(&["add", "epic", "--kind", "epic", "--json"])["id"]
        .as_str()
        .expect("epic")
        .to_owned();
    let gate = project.add("before the epic");
    let child = project.add("in the epic");
    let after = project.add("after the epic");
    project.json(&["link", &child, "--parent", &epic, "--json"]);
    project.link(&epic, &gate);
    project.link(&after, &epic);
    start(&project, "run");

    for expected in [&gate, &child, &after] {
        let state = project.state("run");
        let scheduled = state["tasks"]
            .as_object()
            .expect("tasks")
            .iter()
            .filter(|(_, task)| task["status"] == "scheduled")
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        assert_eq!(scheduled, [expected]);
        work(&project, &[]);
        tick(&project);
    }
    let state = project.state("run");
    assert_eq!(state["status"], "completed");
    assert!(state["tasks"][&epic].is_null());
}

#[test]
fn closed_work_is_skipped_and_urgent_work_goes_first() {
    let project = Project::new();
    let done = project.add("already done");
    let minor = project.json(&["add", "minor", "--priority", "4", "--json"])["id"].clone();
    let urgent = project.json(&["add", "urgent", "--priority", "0", "--json"])["id"].clone();
    project.link(urgent.as_str().expect("id"), &done);
    project.json(&["close", &done, "--reason", "done by hand", "--json"]);
    start(&project, "run");

    assert!(project.state("run")["tasks"][&done].is_null());
    assert_eq!(work(&project, &[])["task_id"], urgent);
    assert_eq!(work(&project, &[])["task_id"], minor);
}

#[test]
fn a_task_that_keeps_losing_its_worker_is_given_up() {
    let project = Project::new();
    let task = project.add("takes its worker down");
    start(&project, "run");
    for _ in 0..3 {
        let crashed = work(&project, &["--crash-at-step", "0", "--lease-seconds", "1"]);
        assert_eq!(crashed["type"], "crashed");
        sleep_ms(1_200);
        tick(&project);
    }
    let state = project.state("run");
    assert_eq!(state["status"], "failed");
    assert_eq!(state["tasks"][&task]["attempt"], 3);
    assert_eq!(
        state["tasks"][&task]["failure"],
        "lease expired on attempt 3 of 3"
    );
}

#[test]
fn backoff_starts_when_the_attempt_ends() {
    let project = Project::new();
    project.add("slow to fail");
    start(&project, "run");
    let result = agent(
        &project,
        "sleep 2; echo 'rate limit' >&2; exit 1\n",
        &["--retry-initial-backoff-seconds", "60"],
    );
    assert_eq!(result["type"], "retry_scheduled");
    let events = project.events("run");
    let at = |kind: &str| {
        let event = events
            .iter()
            .find(|event| event["kind"]["type"] == kind)
            .expect("event");
        parse(event["occurred_at"].as_str().expect("time"))
    };
    let due = parse(result["retry_at"].as_str().expect("retry_at"));
    assert!((due - at("task_started")).whole_seconds() >= 62);
    assert!((due - at("task_retryable_failed")).whole_seconds() >= 60);
}

fn parse(value: &str) -> time::OffsetDateTime {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .expect("timestamp")
}

/// Leaves a file per step, and a build product Git does not see.
const STEPS: &str = r#"
n=1
while [ -f "step$n.txt" ]; do n=$((n+1)); done
echo "$n" > "step$n.txt"
"#;

#[test]
fn a_checkpoint_keeps_the_files_of_the_step_before() {
    let project = Project::new();
    let task = project.add("in steps");
    start(&project, "run");
    let script = format!(
        r#"{STEPS}
if [ "$n" -lt 3 ]; then
  printf '{{"type":"checkpointed","progress":"step %s"}}' "$n" > "$AGENT_STRIDE_OUTCOME_FILE"
fi
"#
    );
    assert_eq!(agent(&project, &script, &[])["type"], "completed");
    let state = project.state("run");
    let commit = commit_of(&state, &task);
    for step in 1..=3 {
        assert_eq!(
            show(&project, &commit, &format!("step{step}.txt")).as_deref(),
            Some(format!("{step}\n").as_str())
        );
    }
    // Progress that is not an object is kept beside the record.
    assert_eq!(state["tasks"][&task]["checkpoint"]["value"], "step 2");
}

#[test]
fn the_next_attempt_goes_on_from_the_checkpoint() {
    let project = Project::new();
    let task = project.add("interrupted");
    start(&project, "run");
    let script = format!(
        r#"{STEPS}
case "$n" in
  1) printf '{{"type":"checkpointed","progress":{{}}}}' > "$AGENT_STRIDE_OUTCOME_FILE" ;;
  2) [ "$AGENT_STRIDE_ATTEMPT" = 1 ] && {{ echo 'rate limit' >&2; exit 1; }} ;;
esac
exit 0
"#
    );
    let now = ["--retry-initial-backoff-seconds", "0"];
    assert_eq!(agent(&project, &script, &now)["type"], "retry_scheduled");
    tick(&project);
    assert_eq!(agent(&project, &script, &now)["type"], "completed");
    let commit = commit_of(&project.state("run"), &task);
    assert!(show(&project, &commit, "step1.txt").is_some());
    assert!(show(&project, &commit, "step2.txt").is_some());
    assert!(show(&project, &commit, "step3.txt").is_none());
}

#[test]
fn a_handoff_takes_the_work_along() {
    let project = Project::new();
    let task = project.add("handed over");
    start(&project, "run");
    let script = format!(
        r#"{STEPS}
if [ "$n" = 1 ]; then
  printf '{{"type":"handed_off","to_worker":null,"summary":"s","artifacts":"","next_step":"n"}}' > "$AGENT_STRIDE_OUTCOME_FILE"
fi
"#
    );
    assert_eq!(agent(&project, &script, &[])["type"], "handed_off");
    assert_eq!(agent(&project, &script, &[])["type"], "completed");
    let commit = commit_of(&project.state("run"), &task);
    assert!(show(&project, &commit, "step1.txt").is_some());
    assert!(show(&project, &commit, "step2.txt").is_some());
}

/// Writes a file named after the task, and `shared.txt` when told to.
const BRANCH: &str = r#"
ls *.out > seen.txt 2>/dev/null
echo work > "$AGENT_STRIDE_TASK_ID.out"
"#;

#[test]
fn a_join_starts_from_everything_upstream() {
    let project = Project::new();
    let left = project.add("left");
    let right = project.add("right");
    let join = project.add("join");
    project.link(&join, &left);
    project.link(&join, &right);
    start(&project, "run");
    for _ in 0..2 {
        assert_eq!(agent(&project, BRANCH, &[])["type"], "completed");
    }
    tick(&project);
    // `seen.txt` differs between the branches only if both wrote one.
    assert_eq!(agent(&project, BRANCH, &[])["type"], "completed");
    tick(&project);

    let state = project.state("run");
    assert_eq!(state["status"], "completed");
    let commit = commit_of(&state, &join);
    for task in [&left, &right, &join] {
        assert!(show(&project, &commit, &format!("{task}.out")).is_some());
    }
}

#[test]
fn upstream_work_that_conflicts_is_reported_not_guessed() {
    let project = Project::new();
    let left = project.add("left");
    let right = project.add("right");
    let join = project.add("join");
    project.link(&join, &left);
    project.link(&join, &right);
    start(&project, "run");
    let script = "echo \"$AGENT_STRIDE_TASK_ID\" > shared.txt\n";
    for _ in 0..2 {
        assert_eq!(agent(&project, script, &[])["type"], "completed");
    }
    tick(&project);
    let result = agent(&project, script, &[]);
    assert_eq!(result["type"], "failed");
    let error = result["error"].as_str().expect("error");
    assert!(
        error.contains("conflicts") && error.contains("shared.txt"),
        "{error}"
    );
    tick(&project);
    let state = project.state("run");
    assert_eq!(state["status"], "failed");
    assert_eq!(state["tasks"][&join]["status"], "failed");
}
