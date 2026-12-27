#!/usr/bin/env bash
set -euo pipefail

# Supervisor demo: one command runs the control plane and worker pool, kills a
# worker mid-attempt, and shows the supervisor recovering the lease, firing the
# retry timer, and finishing the task without manual intervention.
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
AS_BIN="${AS_BIN:-}"
KEEP_DEMO="${KEEP_DEMO:-1}"

if [[ -z "$AS_BIN" ]]; then
    if [[ -x "$ROOT/target/debug/as" ]]; then
        AS_BIN="$ROOT/target/debug/as"
    elif [[ -x "$ROOT/as" ]]; then
        AS_BIN="$ROOT/as"
    fi
fi

command -v git >/dev/null || { echo "git is required" >&2; exit 2; }
command -v jq >/dev/null || { echo "jq is required" >&2; exit 2; }

if [[ -z "$AS_BIN" || ! -x "$AS_BIN" ]]; then
    cargo build --quiet --manifest-path "$ROOT/Cargo.toml" --bin as
    AS_BIN="$ROOT/target/debug/as"
fi

DEMO_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/agent-stride-supervisor.XXXXXX")"
SUPERVISOR_PID=""

cleanup() {
    if [[ -n "$SUPERVISOR_PID" ]] && kill -0 "$SUPERVISOR_PID" 2>/dev/null; then
        kill -TERM "$SUPERVISOR_PID" 2>/dev/null || true
        wait "$SUPERVISOR_PID" 2>/dev/null || true
    fi
    if [[ "$KEEP_DEMO" != "1" ]]; then
        rm -rf "$DEMO_ROOT"
    fi
}
trap cleanup EXIT

cd "$DEMO_ROOT"
run_as() {
    "$AS_BIN" --workspace "$DEMO_ROOT" "$@"
}

run_as init --json >/dev/null
git init -q
git config user.email "agent-stride-demo@example.com"
git config user.name "AgentStride Demo"

task_json="$(run_as add "produce the release note" \
    --description "create a short release note in the workspace" --json)"
task_id="$(jq -r '.id' <<<"$task_json")"
run_as plan export --json >/dev/null
git add .tasks
git commit -qm "demo: supervisor plan"
revision="$(git rev-parse HEAD)"
run_as runtime start supervisor-run --plan "$revision" --json >/dev/null

cat > "$DEMO_ROOT/slow-agent.sh" <<'SH'
#!/bin/sh
sleep 3
echo "stub agent finished the task"
SH
chmod +x "$DEMO_ROOT/slow-agent.sh"
agent_cmd="sh '$DEMO_ROOT/slow-agent.sh'"

"$AS_BIN" --workspace "$DEMO_ROOT" up \
    --workers 1 \
    --provider cli \
    --agent-cmd "$agent_cmd" \
    --lease-seconds 2 \
    --retry-delay 0 \
    --tick-ms 200 \
    --verify-every 5 \
    >"$DEMO_ROOT/supervisor.log" 2>&1 &
SUPERVISOR_PID=$!

task_status() {
    run_as runtime show supervisor-run --json \
        | jq -r --arg id "$task_id" '.tasks[$id].status'
}

echo "supervisor started (pid $SUPERVISOR_PID); waiting for the first worker to claim the task"
claimed=0
for _ in $(seq 1 60); do
    status="$(task_status)"
    if [[ "$status" == "running" || "$status" == "claimed" ]]; then
        claimed=1
        break
    fi
    sleep 0.2
done
if [[ "$claimed" != "1" ]]; then
    echo "task was never claimed" >&2
    cat "$DEMO_ROOT/supervisor.log" >&2
    exit 1
fi

worker_pid="$(pgrep -P "$SUPERVISOR_PID" | head -1 || true)"
if [[ -z "$worker_pid" ]]; then
    echo "could not find the worker child process" >&2
    cat "$DEMO_ROOT/supervisor.log" >&2
    exit 1
fi
kill -9 "$worker_pid" 2>/dev/null || true
echo "killed worker process $worker_pid; waiting for lease recovery and task completion"

succeeded=0
for _ in $(seq 1 120); do
    if [[ "$(task_status)" == "succeeded" ]]; then
        succeeded=1
        break
    fi
    sleep 0.25
done
if [[ "$succeeded" != "1" ]]; then
    echo "task did not recover after the worker crash" >&2
    cat "$DEMO_ROOT/supervisor.log" >&2
    exit 1
fi

events="$(run_as runtime events supervisor-run --since 0 --limit 500 --json)"
timeout_events="$(jq '[.events[] | select(.kind.type == "task_timed_out")] | length' <<<"$events")"
timer_events="$(jq '[.events[] | select(.kind.type == "timer_fired")] | length' <<<"$events")"
succeeded_events="$(jq '[.events[] | select(.kind.type == "task_succeeded")] | length' <<<"$events")"
[[ "$timeout_events" -ge 1 ]] || { echo "expected a task_timed_out event" >&2; exit 1; }
[[ "$timer_events" -ge 1 ]] || { echo "expected a timer_fired event" >&2; exit 1; }
[[ "$succeeded_events" -eq 1 ]] || { echo "expected exactly one task_succeeded event" >&2; exit 1; }

verify_json="$(run_as up --once --json)"
jq -e '.verifications[0].valid == true' <<<"$verify_json" >/dev/null

kill -TERM "$SUPERVISOR_PID"
wait "$SUPERVISOR_PID" 2>/dev/null || true
SUPERVISOR_PID=""

jq -n \
    --arg workspace "$DEMO_ROOT" \
    --arg task_id "$task_id" \
    --argjson recovered "$timeout_events" \
    --argjson timers_fired "$timer_events" \
    --argjson succeeded "$succeeded_events" \
    '{
        supervisor: "recovered a killed worker and finished the run",
        workspace: $workspace,
        task_id: $task_id,
        recovered_attempts: $recovered,
        timers_fired: $timers_fired,
        succeeded_tasks: $succeeded,
        log: ($workspace + "/supervisor.log")
    }'
