CREATE TABLE IF NOT EXISTS runtime_operations (
    run_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    attempt_id TEXT,
    attempt INTEGER,
    status TEXT NOT NULL CHECK (status IN ('started', 'completed', 'failed')),
    command TEXT NOT NULL DEFAULT '',
    input TEXT NOT NULL DEFAULT '{}',
    result TEXT,
    error TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (run_id, task_id, operation_id),
    FOREIGN KEY (run_id) REFERENCES runtime_runs(run_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_runtime_operations_run
    ON runtime_operations (run_id, task_id, status);
