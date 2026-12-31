# AgentStride

> Durable execution for long-running agent work.

AgentStride is a local-first runtime, written in Rust, for coding agents that
do long, multi-step work. It keeps the **plan in Git** and the **execution
history in SQLite**, so a run survives lost context, worker crashes, expired
leases, retries, process restarts, and plan changes made mid-flight.

Recovery is not guesswork. It comes from an append-only history that records
what happened, in order.

![AgentStride execution map](docs/execution-map.png)

*The read-only web console replaying a finished run: four scheduling waves,
three branches executed in parallel by three workers, and one branch that
failed once and recovered behind a durable retry timer.*

## Why

Long-running agent work is not a normal task queue:

- **The plan changes while work is in progress.** An LLM that plans is allowed
  to change its mind. AgentStride stores the plan as versioned data, so
  changing it requires an explicit, approved revision. There is no silent
  rewrite of completed work.
- **Agents crash or lose context halfway through a task.** Every attempt has a
  transactional lease and a signed capability token. When the lease expires,
  the work is recovered and handed to another worker. A stale worker that
  comes back late is fenced off instead of overwriting newer results.
- **Retries must not corrupt state.** Tasks retry behind persistent timers,
  and every retry is a new, explicitly numbered attempt in history.
- **You need to explain what happened.** State and events commit together in
  one transaction, so history can always rebuild and verify the current state.

AgentStride stores the plan as data and records execution as an append-only
state machine. A reconciler connects the two without rewriting completed
history.

## How it works

```text
Git PlanRevision
        |
        v
Run -> Durable Task -> Worker Attempt
 |                         |
 +-> History <-------------+
        |
        +-> checkpoint / retry / timeout / recovery / handoff
```

- The **plan layer** is a set of tasks and `blocks` edges exported as JSONL
  into Git. A revision is immutable; changing the plan means proposing and
  approving a new revision.
- The **runtime layer** is a SQLite event log plus materialized task state. A
  run executes one plan revision. Ready work is derived from authoritative
  state, including diamond and fan-in dependencies, so independent branches
  can run concurrently under separate leases.
- The **supervisor** (`as up`) runs the control loop. It reconciles plans,
  recovers expired leases, fires due timers, finishes quiescent runs as
  completed or failed, verifies history, and keeps a pool of worker processes
  alive while forwarding any approved plan revisions.
- The **reconciler** compares the current revision to the run and computes
  discovered, ready, invalidated, and superseded work. Completed tasks are
  never silently rerun when the plan changes.

Key guarantees:

- scheduling edges remain acyclic;
- ready work is derived from authoritative state;
- claims and leases are transactional;
- stale attempts are fenced by signed tokens;
- state and events commit together;
- history can rebuild and verify materialized runtime state;
- plan changes require an approved revision;
- replay is explicit and idempotent.

## Quick Start

```bash
cargo build --bin as

as init
as add "Design storage"
as add "Implement storage"
as link <implement-id> --blocks <design-id>
as plan export
git add .tasks && git commit -m "initial plan"

as runtime start demo-run --plan "$(git rev-parse HEAD)"
as up --workers 3 --provider fake
```

The command is `as`, and the project and crate are `agent-stride`. One binary,
one SQLite file, no server, and everything runs on your machine.

`as up` is the resident supervisor. It reconciles the run, starts the requested
number of worker processes, restarts any that exit, and keeps the durable queue
moving. Use `as up --once --json` to run a single control-plane tick and exit.

## Workers and real agents

`as worker run` executes durable tasks. It supports these providers:

- `fake`: deterministic outcomes for testing and evaluation;
- `openai`: one structured Responses API call per step;
- `codex`: runs `codex exec` in the repository, sends heartbeats while it
  works, and maps exit codes to transient or permanent failures;
- `claude`: runs `claude -p` in the repository with the same lease handling;
- `cli`: runs any command through `--agent-cmd`, which is also how the
  deterministic tests exercise the adapter.

Add `--loop` to keep a worker polling after each attempt. The supervisor uses
this mode when it spawns worker processes. While an external agent runs, the
worker refreshes its lease on a timer, so a long task does not expire while
the agent is still thinking. If the lease is lost, the worker kills the agent
process and stops.

For isolated changes, pass `--worktree`. Each attempt then runs in its own git
worktree. It starts from the plan revision with the commits of the tasks it
depends on merged in, or from its own latest checkpoint. A checkpoint, a
handoff, and a completion each commit the changes to a branch named
`agent-stride/<run>/<task>-a<attempt>`, so work survives the process that did
it. If upstream commits conflict, the task fails and names the files. Failed
attempts leave their worktree in place for inspection. Merging the last branch
into yours is up to you.

For external side effects that must run only once, use the operations ledger:

```bash
as op run deploy-1 --run <run-id> --task <task-id> -- ./deploy.sh
```

The ledger records each operation under `(run, task, operation_id)`. A
completed operation replays its stored stdout and exit code without running
the command again. A failed operation can retry. An operation left in the
`started` state by a crashed attempt is treated as ambiguous and requires
`--retry-started` before it runs again. Workers set `AGENT_STRIDE_RUN_ID`,
`AGENT_STRIDE_TASK_ID`, `AGENT_STRIDE_ATTEMPT`, and `AGENT_STRIDE_CLI` in the
agent environment, and the generated prompt tells the agent how to use the
ledger.

## Demos

### Supervisor recovery

Starts a run, launches `as up` with one worker, kills the worker process in the
middle of an attempt, and lets the supervisor recover the expired lease, fire
the retry timer, start a replacement worker, and verify the final history.

```bash
./scripts/supervisor-demo.sh
```

### Parallel branches

Builds a release DAG with one root, three parallel branches, a three-way join,
and a final release gate, then executes it with three concurrent workers. One
branch fails on purpose, parks behind a durable retry timer, and recovers
without blocking the others. The script asserts wave scheduling, dependency
gating, recovery, and history integrity.

```bash
./scripts/parallel-branches-demo.sh
cargo test --test parallel_branches
```

Open the generated workspace in the web console to see the branching
execution map from the screenshot above.

### Crash and recovery

Creates a Git-backed plan, starts a run, kills a worker mid-attempt, recovers
the expired lease, evolves the plan through an approved revision, and verifies
the final state.

```bash
./scripts/durable-runtime-demo.sh
cargo run --bin as-eval -- --variant runtime --scenario chain --agents 2 --seed 7
```

### Web console

Runs the durable demo and opens the read-only observability UI immediately:

```bash
./scripts/observability-demo.sh
```

The UI never mutates state. It replays history: the execution map draws the
plan as a branching DAG with wave labels, task nodes drill down into their
attempt lifecycle, and the event panel streams the append-only log.

## Interfaces

- **CLI (`as`)**: the stable human and automation surface, with JSON output.
- **Supervisor (`as up`)**: resident control loop with worker process
  management, automatic reconcile, lease recovery, timer firing, and optional
  history verification.
- **Worker (`as worker run`, `--loop`)**: durable task execution with fake,
  OpenAI, Codex, Claude, and generic CLI providers, optional per-attempt git
  worktrees, and lease heartbeats.
- **Operations ledger (`as op run`, `as op list`)**: idempotency records for
  external side effects, keyed by run, task, and operation ID.
- **MCP (`as mcp`)**: a local stdio MCP server for agent integration.
- **Web console (`as ui`)**: read-only replay of a run.
- **Deterministic evaluator (`as-eval`)**: exercises chains, diamonds,
  retries, timeouts, handoffs, recovery, and plan evolution with fake workers,
  no model API key needed.

## Checks

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
cargo bench --bench engine -- --noplot
```

The deterministic evaluator and benchmark report are evidence for local
correctness and behavior, not production-scale performance claims.

## Documentation

- [Architecture](docs/architecture.md)
- [Runtime model](docs/runtime.md)
- [Development and verification](docs/development.md)
- [Design highlights](docs/design-highlights.md) (Chinese)
- [Known issues](docs/known-issues.md) (Chinese)

## License

MIT
