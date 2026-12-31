# Runtime Model

AgentStride is built around one distinction:

```text
Plan says what should happen.
History says what did happen.
```

An LLM plan is mutable and non-deterministic. It is therefore stored as data,
not treated as replayable workflow code.

## Objects

| Object | Meaning |
| --- | --- |
| `PlanRevision` | Immutable Git revision containing tasks and edges |
| `Run` | One execution of a selected plan revision |
| `RunTask` | Materialized task state inside a run |
| `Attempt` | One concrete worker execution |
| `Event` | Durable fact about a committed runtime transition |
| `DurableTask` | Persistent unit available for worker polling |
| `Checkpoint` | Resumable progress for the active attempt |
| `Timer` | Persistent timeout or retry trigger |
| `Proposal` | Requested plan change tied to a base revision |

## State Machine

The runtime follows:

```text
Command -> validate -> decide -> Event -> apply
```

Typical task flow:

```text
pending
  -> ready
  -> scheduled
  -> claimed
  -> running
  -> checkpointed
  -> succeeded
```

Failure paths are explicit:

```text
running -> waiting
running -> retry timer -> ready
running -> timed out -> retry timer
running -> failed
running -> handed off -> new attempt
```

Completed tasks are not silently rerun when a plan changes. A removed or
replaced task becomes an explicit invalidation or supersession event.

## Worker Safety

Workers poll durable tasks and receive a signed capability token. The token is
bound to the workspace, run, durable task, task, attempt, worker, and lease.

Every heartbeat, checkpoint, handoff, retry, and completion validates the
current lease and attempt. A stale token fails instead of changing state.

## Plan Evolution

```text
current revision
      |
      v
proposal(base revision, candidate revision)
      |
      v
approval
      |
      v
reconcile selected Run
```

Reconciliation computes newly discovered work, ready work, invalidations, and
explicit task supersessions. It preserves execution history and never treats a
new plan as permission to rewrite old outcomes.

## Agent Context

The worker context is a bounded projection of durable state:

- current plan revision;
- task identity and attempt number;
- latest checkpoint;
- recent execution events;
- relevant project memory and task context.

`prime`, hooks, checkpoints, memory, messages, and MCP are adapters around the
same source of truth. They do not replace runtime history.

## Evaluation

The built-in fake worker makes control-plane behavior deterministic. It can
exercise chains, diamonds, retries, timeouts, handoffs, recovery, and plan
evolution without a model API key.

```bash
cargo run --bin as-eval -- --scenario chain --agents 2 --seed 7
cargo run --bin as-eval -- --variant runtime --scenario chain --agents 2 --seed 7
```

The important measures are dependency violations, duplicate claims, successful
recovery, and history verification.

## Parallel Branches

Branching is first-class: a plan is a DAG, the reconciler schedules one ready
wave at a time, and independent branches execute concurrently under separate
leases. `scripts/parallel-branches-demo.sh` runs a release DAG (fan-out,
three-way join, final gate) with three concurrent workers; one branch fails
transiently and recovers behind a durable retry timer while the others keep
running. The reconciles between waves are the proof that downstream work stays
gated until every predecessor succeeds.

`tests/parallel_branches.rs` asserts the same semantics deterministically:
wave membership, dependency gating across a failed branch, retry attempt
numbering, and history verification. It also covers a wider shape, with a docs
branch that bypasses the join and feeds the release directly.

## Supervisor

`as up` is the resident control loop for local runs. Each tick does five
things:

1. recover expired leases for running runs;
2. reconcile a run when it has no tasks, has pending tasks, or has an approved
   plan proposal based on the current revision;
3. fire pending timers whose `fire_at` has passed;
4. finish a run once every task is terminal and no timer is pending: it
   becomes `completed` when all tasks succeeded or were invalidated, and
   `failed` when any task failed. A run that is at rest with pending work that
   can never become ready is failed by the reconcile in step 2;
5. verify history on demand.

It also spawns and supervises worker processes (`as worker run --loop`) and
restarts them if they exit. Worker processes run in their own process groups,
so stopping the supervisor also stops the agents they launched. The supervisor
uses the same `Store` API and SQLite transactions as every other interface.
There is no side channel.

Run one control-plane tick without starting workers:

```bash
as up --once --json
```

Run the supervisor until interrupted:

```bash
as up --workers 3 --provider fake --tick-ms 500
```

## Real agent workers

`as worker run` supports `codex` and `claude` presets plus a generic `cli`
provider. The adapter builds a prompt from the task description in the plan
revision, the latest checkpoint, and recent runtime events. It writes logs and
an optional outcome file under `.agent-stride/agents/`.

While the external agent runs, the worker refreshes its lease at a third of
the lease duration. If the heartbeat fails, the worker kills the agent process
and returns an error, so a fenced worker cannot keep changing the repository.

The adapter maps exit codes and output into `AgentOutcome` values:

- exit code 0 becomes `completed`;
- non-zero output containing rate limits, timeouts, or transient network
  errors becomes a retryable failure;
- other non-zero exits become permanent failures;
- if the agent writes a JSON outcome to `AGENT_STRIDE_OUTCOME_FILE`, that value
  is used instead of the exit-code mapping.

## Operations ledger

External side effects cannot be rolled back by SQLite. To prevent a retry from
running the same effect twice, the runtime keeps a `runtime_operations` table
keyed by `(run_id, task_id, operation_id)`.

`as op run <operation_id> -- <command...>` records the start of an operation,
runs the command, then records its result. The record is one of `started`,
`completed`, or `failed`:

- `completed`: the command is not run again; the stored stdout, stderr, and
  exit code are replayed;
- `failed`: the next call runs the command again and increments `attempts`;
- `started`: a previous attempt stopped before recording an outcome. The
  caller must pass `--retry-started` to acknowledge that the effect may be
  idempotent or already applied.

The CLI reads `AGENT_STRIDE_RUN_ID`, `AGENT_STRIDE_TASK_ID`, and
`AGENT_STRIDE_ATTEMPT` when explicit flags are omitted. `as op list --run
<run>` lists recorded operations.

## Worktree isolation

Passing `--worktree` to `as worker run` or `as up` runs each CLI agent attempt
in its own git worktree under `.agent-stride/worktrees/`. The worktree is a
cache of a commit:

- a first attempt starts at the plan revision, with the commits of its direct
  dependencies merged in;
- a checkpoint or a handoff commits the changes and records the commit, and the
  next step or attempt goes on from there;
- a completed attempt commits, stores the branch and commit in the task result
  under `worktree`, and removes the directory;
- a failed attempt keeps its worktree on disk for inspection.

The branch is `agent-stride/<run>/<task>-a<attempt>`. Upstream commits that
conflict fail the task and name the files. The last branch of a run is not
merged into yours.
