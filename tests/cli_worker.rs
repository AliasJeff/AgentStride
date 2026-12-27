mod common;

use std::process::Command;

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
    assert!(
        prompt.contains("op run"),
        "prompt should describe the operations ledger: {prompt}"
    );
    let env = std::fs::read_to_string(&env_file).expect("captured env");
    assert_eq!(env.trim(), format!("prompt-run|{task}"));
}

#[test]
fn cli_agent_worktree_isolates_changes_on_a_branch() {
    let project = Project::new();
    let task = project.add("write artifact");
    let revision = project.commit_plan("worktree plan");
    start_run(&project, "worktree-run", &revision);

    let command = write_script(
        &project,
        "worktree-agent.sh",
        "#!/bin/sh\nprintf 'hello from worktree\\n' > hello.txt\necho worktree agent done\n",
    );
    let result = project.json(&[
        "worker",
        "run",
        "--worker",
        "worktree-worker",
        "--provider",
        "cli",
        "--agent-cmd",
        &command,
        "--worktree",
        "--json",
    ]);
    assert_eq!(result["type"], "completed");
    let state = project.state("worktree-run");
    assert_eq!(state["tasks"][&task]["status"], "succeeded");

    let events = project.events("worktree-run");
    let completed = events
        .iter()
        .find(|event| event["kind"]["type"] == "task_succeeded")
        .expect("task completed event");
    let worktree = &completed["kind"]["result"]["worktree"];
    assert_eq!(worktree["isolated"], true);
    let branch = worktree["branch"].as_str().expect("branch");
    assert!(branch.starts_with("agent-stride/"));
    assert!(
        !project.root().join("hello.txt").exists(),
        "isolated changes must not leak into the main working tree"
    );

    let shown = Command::new("git")
        .args(["show", &format!("{branch}:hello.txt")])
        .current_dir(project.root())
        .output()
        .expect("git show");
    assert!(
        shown.status.success(),
        "branch should contain the agent file: {}",
        String::from_utf8_lossy(&shown.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&shown.stdout),
        "hello from worktree\n"
    );

    let worktrees = project.workspace().join("worktrees");
    if worktrees.exists() {
        let entries = std::fs::read_dir(&worktrees)
            .expect("worktrees dir")
            .count();
        assert_eq!(entries, 0, "completed worktree should be cleaned up");
    }
}

#[test]
fn failed_worktree_attempt_keeps_worktree_for_inspection() {
    let project = Project::new();
    let task = project.add("failing worktree task");
    let revision = project.commit_plan("failing worktree plan");
    start_run(&project, "worktree-fail-run", &revision);

    let command = write_script(
        &project,
        "failing-worktree-agent.sh",
        "#!/bin/sh\nprintf 'debug info\\n' > debug.txt\necho 'fatal: invalid state' >&2\nexit 1\n",
    );
    let result = project.json(&[
        "worker",
        "run",
        "--worker",
        "worktree-worker",
        "--provider",
        "cli",
        "--agent-cmd",
        &command,
        "--worktree",
        "--json",
    ]);
    assert_eq!(result["type"], "failed");
    let state = project.state("worktree-fail-run");
    assert_eq!(state["tasks"][&task]["status"], "failed");
    assert!(
        !project.root().join("debug.txt").exists(),
        "failed worktree changes must stay isolated"
    );
    let worktree_path = project
        .workspace()
        .join("worktrees")
        .join(format!("worktree-fail-run-{task}-a1"));
    assert!(
        worktree_path.join("debug.txt").exists(),
        "failed worktree should be kept for inspection at {}",
        worktree_path.display()
    );
}
