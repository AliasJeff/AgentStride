mod common;

use std::process::Command;

use agent_stride::{
    runtime::{RunId, TaskId},
    store::Store,
};
use serde_json::json;

use common::{AS, Project};

fn schedule_task(project: &Project, run_id: &str, title: &str) -> String {
    let task = project.add(title);
    let revision = project.commit_plan("operations plan");
    project.json(&["runtime", "start", run_id, "--plan", &revision, "--json"]);
    project.json(&["up", "--once", "--json"]);
    task
}

#[test]
fn operation_run_replays_completed_command_without_reexecution() {
    let project = Project::new();
    let task = schedule_task(&project, "op-run", "deploy task");
    let counter = project.root().join("op-count.txt");
    let script = project.root().join("op-script.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\necho run >> \"$1\"\nprintf 'hello-from-op\\n'\n",
    )
    .expect("write script");
    let script_arg = script.to_string_lossy().into_owned();
    let counter_arg = counter.to_string_lossy().into_owned();

    let first = project.run(&[
        "op",
        "run",
        "deploy-1",
        "--run",
        "op-run",
        "--task",
        &task,
        "--",
        "sh",
        &script_arg,
        &counter_arg,
    ]);
    assert!(
        first.status.success(),
        "operation failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&first.stdout), "hello-from-op\n");

    let second = project.run(&[
        "op",
        "run",
        "deploy-1",
        "--run",
        "op-run",
        "--task",
        &task,
        "--",
        "sh",
        &script_arg,
        &counter_arg,
    ]);
    assert!(second.status.success());
    assert_eq!(
        String::from_utf8_lossy(&second.stdout),
        "hello-from-op\n",
        "completed operation should replay stored stdout"
    );
    let count = std::fs::read_to_string(&counter).expect("counter");
    assert_eq!(
        count.lines().count(),
        1,
        "command should execute exactly once"
    );

    let operations = project.json(&["op", "list", "--run", "op-run", "--json"]);
    let listed = operations.as_array().expect("operations");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["operation_id"], "deploy-1");
    assert_eq!(listed[0]["status"], "completed");
    assert_eq!(listed[0]["attempts"], 1);
    assert_eq!(listed[0]["result"]["stdout"], "hello-from-op\n");
}

#[test]
fn failed_operation_reruns_on_retry() {
    let project = Project::new();
    let task = schedule_task(&project, "retry-op-run", "flaky task");
    let counter = project.root().join("flaky-count.txt");
    let script = project.root().join("flaky-op.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         count_file=\"$1\"\n\
         n=0\n\
         if [ -f \"$count_file\" ]; then n=$(cat \"$count_file\"); fi\n\
         n=$((n+1))\n\
         echo \"$n\" > \"$count_file\"\n\
         if [ \"$n\" -eq 1 ]; then\n\
           echo 'temporary outage' >&2\n\
           exit 7\n\
         fi\n\
         echo 'recovered output'\n\
         exit 0\n",
    )
    .expect("write flaky script");
    let script_arg = script.to_string_lossy().into_owned();
    let counter_arg = counter.to_string_lossy().into_owned();

    let first = project.run(&[
        "op",
        "run",
        "upload-1",
        "--run",
        "retry-op-run",
        "--task",
        &task,
        "--",
        "sh",
        &script_arg,
        &counter_arg,
    ]);
    assert!(!first.status.success());
    assert_eq!(first.status.code(), Some(7));
    assert!(String::from_utf8_lossy(&first.stderr).contains("temporary outage"));
    let operations = project.json(&["op", "list", "--run", "retry-op-run", "--json"]);
    assert_eq!(operations[0]["status"], "failed");
    assert_eq!(operations[0]["attempts"], 1);

    let second = project.run(&[
        "op",
        "run",
        "upload-1",
        "--run",
        "retry-op-run",
        "--task",
        &task,
        "--",
        "sh",
        &script_arg,
        &counter_arg,
    ]);
    assert!(second.status.success());
    assert_eq!(
        String::from_utf8_lossy(&second.stdout),
        "recovered output\n"
    );
    let operations = project.json(&["op", "list", "--run", "retry-op-run", "--json"]);
    assert_eq!(operations[0]["status"], "completed");
    assert_eq!(operations[0]["attempts"], 2);
}

#[test]
fn operation_run_reads_worker_environment_variables() {
    let project = Project::new();
    let task = schedule_task(&project, "env-op-run", "env task");
    let output = Command::new(AS)
        .arg("--workspace")
        .arg(project.root())
        .args([
            "op",
            "run",
            "env-op",
            "--",
            "sh",
            "-c",
            "printf 'env-ok\\n'",
        ])
        .env("AGENT_STRIDE_RUN_ID", "env-op-run")
        .env("AGENT_STRIDE_TASK_ID", &task)
        .env("AGENT_STRIDE_ATTEMPT", "2")
        .current_dir(project.root())
        .output()
        .expect("run operation");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "env-ok\n");
    let operations = project.json(&["op", "list", "--run", "env-op-run", "--json"]);
    assert_eq!(operations[0]["attempt"], 2);
}

#[test]
fn started_operation_requires_explicit_retry_flag() {
    let project = Project::new();
    let task = schedule_task(&project, "crashed-op-run", "crashed task");
    {
        let database = project.workspace().join("agent-stride.db");
        let mut store = Store::open(&database).expect("open store");
        store.migrate().expect("migrate");
        store
            .begin_runtime_operation(
                &RunId::new("crashed-op-run").expect("run"),
                &TaskId::new(&task).expect("task"),
                "charge-1",
                Some(1),
                "sh charge.sh",
                json!({}),
                "2026-09-29T00:00:01Z",
                false,
            )
            .expect("begin");
    }

    let blocked = project.run(&[
        "op",
        "run",
        "charge-1",
        "--run",
        "crashed-op-run",
        "--task",
        &task,
        "--",
        "sh",
        "-c",
        "echo charged",
    ]);
    assert!(!blocked.status.success());
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("started"),
        "conflict should identify the previous started attempt: {}",
        String::from_utf8_lossy(&blocked.stderr)
    );

    let retried = project.run(&[
        "op",
        "run",
        "charge-1",
        "--run",
        "crashed-op-run",
        "--task",
        &task,
        "--retry-started",
        "--",
        "sh",
        "-c",
        "echo charged",
    ]);
    assert!(
        retried.status.success(),
        "{}",
        String::from_utf8_lossy(&retried.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&retried.stdout), "charged\n");
    let operations = project.json(&["op", "list", "--run", "crashed-op-run", "--json"]);
    assert_eq!(operations[0]["status"], "completed");
    assert_eq!(operations[0]["attempts"], 2);
}
