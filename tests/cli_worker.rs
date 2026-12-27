mod common;

use common::Project;

fn start_run(project: &Project, run_id: &str, revision: &str) {
    project.json(&["runtime", "start", run_id, "--plan", revision, "--json"]);
    project.json(&["up", "--once", "--json"]);
}

fn write_script(project: &Project, name: &str, body: &str) -> String {
    let path = project.root().join(name);
    std::fs::write(&path, body).expect("write stub script");
    format!("sh '{}'", path.display())
}

#[test]
fn cli_agent_outcome_file_supports_checkpoint() {
    let project = Project::new();
    let task = project.add("checkpoint task");
    let revision = project.commit_plan("checkpoint plan");
    start_run(&project, "checkpoint-run", &revision);

    let command = write_script(
        &project,
        "checkpoint-agent.sh",
        "#!/bin/sh\n\
         printf '{\"type\":\"checkpointed\",\"progress\":{\"step\":5}}' > \"$AGENT_STRIDE_OUTCOME_FILE\"\n\
         exit 0\n",
    );
    let result = project.json(&[
        "worker",
        "run",
        "--worker",
        "checkpoint-worker",
        "--provider",
        "cli",
        "--agent-cmd",
        &command,
        "--max-steps",
        "1",
        "--json",
    ]);
    assert_eq!(result["type"], "checkpointed");
    let state = project.state("checkpoint-run");
    assert_eq!(state["tasks"][&task]["checkpoint"]["step"], 5);
}

#[test]
fn cli_agent_permanent_failure_marks_task_failed() {
    let project = Project::new();
    let task = project.add("failing task");
    let revision = project.commit_plan("failing plan");
    start_run(&project, "failing-run", &revision);

    let command = write_script(
        &project,
        "failing-agent.sh",
        "#!/bin/sh\necho 'boom: invalid project configuration' >&2\nexit 1\n",
    );
    let result = project.json(&[
        "worker",
        "run",
        "--worker",
        "fail-worker",
        "--provider",
        "cli",
        "--agent-cmd",
        &command,
        "--json",
    ]);
    assert_eq!(result["type"], "failed");
    let state = project.state("failing-run");
    assert_eq!(state["tasks"][&task]["status"], "failed");
}

#[test]
fn cli_agent_transient_failure_retries_through_timer() {
    let project = Project::new();
    let task = project.add("retry task");
    let revision = project.commit_plan("retry plan");
    start_run(&project, "retry-run", &revision);

    let counter = project.root().join("retry-count.txt");
    let script = project.root().join("retry-agent.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         count_file=\"$1\"\n\
         n=0\n\
         if [ -f \"$count_file\" ]; then n=$(cat \"$count_file\"); fi\n\
         n=$((n+1))\n\
         echo \"$n\" > \"$count_file\"\n\
         if [ \"$n\" -eq 1 ]; then\n\
           echo 'HTTP 429 rate limit exceeded' >&2\n\
           exit 1\n\
         fi\n\
         echo 'retry completed'\n\
         exit 0\n",
    )
    .expect("write retry script");
    let command = format!("sh '{}' '{}'", script.display(), counter.display());

    let first = project.json(&[
        "worker",
        "run",
        "--worker",
        "retry-worker",
        "--provider",
        "cli",
        "--agent-cmd",
        &command,
        "--retry-initial-backoff-seconds",
        "0",
        "--retry-max-backoff-seconds",
        "0",
        "--json",
    ]);
    assert_eq!(first["type"], "retry_scheduled");
    let state = project.state("retry-run");
    assert_eq!(state["tasks"][&task]["status"], "waiting");

    let report = project.json(&["up", "--once", "--retry-delay", "0", "--json"]);
    assert_eq!(report["timers_fired"].as_array().expect("timers").len(), 1);

    let second = project.json(&[
        "worker",
        "run",
        "--worker",
        "retry-worker",
        "--provider",
        "cli",
        "--agent-cmd",
        &command,
        "--json",
    ]);
    assert_eq!(second["type"], "completed");
    let state = project.state("retry-run");
    assert_eq!(state["tasks"][&task]["status"], "succeeded");
    assert_eq!(
        std::fs::read_to_string(&counter).expect("counter").trim(),
        "2"
    );
}

#[test]
fn cli_agent_prompt_carries_task_context() {
    let project = Project::new();
    let task = project.add("write the launch checklist");
    let revision = project.commit_plan("prompt plan");
    start_run(&project, "prompt-run", &revision);

    let prompt_file = project.root().join("captured-prompt.txt");
    let env_file = project.root().join("captured-env.txt");
    let script = project.root().join("prompt-agent.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         cat > \"$1\"\n\
         printf '%s|%s\\n' \"$AGENT_STRIDE_RUN_ID\" \"$AGENT_STRIDE_TASK_ID\" > \"$2\"\n\
         echo 'prompt agent done'\n\
         exit 0\n",
    )
    .expect("write prompt script");
    let command = format!(
        "sh '{}' '{}' '{}'",
        script.display(),
        prompt_file.display(),
        env_file.display()
    );

    let result = project.json(&[
        "worker",
        "run",
        "--worker",
        "prompt-worker",
        "--provider",
        "cli",
        "--agent-cmd",
        &command,
        "--json",
    ]);
    assert_eq!(result["type"], "completed");

    let prompt = std::fs::read_to_string(&prompt_file).expect("captured prompt");
    assert!(prompt.contains("prompt-run"), "prompt: {prompt}");
    assert!(prompt.contains(&task), "prompt: {prompt}");
    assert!(
        prompt.contains("write the launch checklist"),
        "prompt should include task title: {prompt}"
    );
    let env = std::fs::read_to_string(&env_file).expect("captured env");
    assert_eq!(env.trim(), format!("prompt-run|{task}"));
}
