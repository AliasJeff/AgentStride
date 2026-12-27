use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::{RunId, TaskId};

use super::{Store, StoreError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Started,
    Completed,
    Failed,
}

impl OperationStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "started" => Some(Self::Started),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationRecord {
    pub run_id: RunId,
    pub task_id: TaskId,
    pub operation_id: String,
    pub attempt_id: Option<String>,
    pub attempt: Option<u32>,
    pub status: OperationStatus,
    pub command: String,
    pub input: Value,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub attempts: u32,
    pub created_at: String,
    pub updated_at: String,
}

type RawOperation = (
    String,
    String,
    String,
    Option<String>,
    Option<u32>,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    u32,
    String,
    String,
);

const SELECT_OPERATION: &str = "SELECT run_id, task_id, operation_id, attempt_id, attempt,
        status, command, input, result, error, attempts, created_at, updated_at
 FROM runtime_operations";

impl Store {
    #[allow(clippy::too_many_arguments)]
    pub fn begin_runtime_operation(
        &mut self,
        run_id: &RunId,
        task_id: &TaskId,
        operation_id: &str,
        attempt: Option<u32>,
        command: &str,
        input: Value,
        now: &str,
        allow_started_retry: bool,
    ) -> Result<OperationRecord, StoreError> {
        let operation_id = operation_id.trim();
        if operation_id.is_empty() {
            return Err(StoreError::InvalidOperation {
                message: "operation identifier must not be empty".to_owned(),
            });
        }
        if now.trim().is_empty() {
            return Err(crate::runtime::RuntimeError::EmptyTimestamp.into());
        }
        let input_json = serde_json::to_string(&input)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run_exists: Option<String> = transaction
            .query_row(
                "SELECT run_id FROM runtime_runs WHERE run_id = ?1",
                params![run_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if run_exists.is_none() {
            return Err(StoreError::RuntimeRunNotFound {
                run_id: run_id.to_string(),
            });
        }

        if let Some(existing) = get_operation(&transaction, run_id, task_id, operation_id)? {
            match existing.status {
                OperationStatus::Completed => {
                    transaction.commit()?;
                    return Ok(existing);
                }
                OperationStatus::Started if !allow_started_retry => {
                    return Err(StoreError::OperationConflict {
                        operation_id: operation_id.to_owned(),
                        status: existing.status.as_str().to_owned(),
                    });
                }
                OperationStatus::Started | OperationStatus::Failed => {
                    let attempts = existing.attempts.saturating_add(1);
                    transaction.execute(
                        "UPDATE runtime_operations
                         SET attempt_id = NULL, attempt = ?1, status = 'started',
                             command = ?2, input = ?3, result = NULL, error = NULL,
                             attempts = ?4, updated_at = ?5
                         WHERE run_id = ?6 AND task_id = ?7 AND operation_id = ?8",
                        params![
                            attempt,
                            command,
                            input_json,
                            attempts,
                            now,
                            run_id.as_str(),
                            task_id.as_str(),
                            operation_id,
                        ],
                    )?;
                    let updated = get_operation(&transaction, run_id, task_id, operation_id)?
                        .ok_or_else(|| StoreError::OperationNotFound {
                            operation_id: operation_id.to_owned(),
                        })?;
                    transaction.commit()?;
                    return Ok(updated);
                }
            }
        }

        transaction.execute(
            "INSERT INTO runtime_operations (
                 run_id, task_id, operation_id, attempt_id, attempt, status,
                 command, input, result, error, attempts, created_at, updated_at
             ) VALUES (?1, ?2, ?3, NULL, ?4, 'started', ?5, ?6, NULL, NULL, 1, ?7, ?7)",
            params![
                run_id.as_str(),
                task_id.as_str(),
                operation_id,
                attempt,
                command,
                input_json,
                now,
            ],
        )?;
        let record =
            get_operation(&transaction, run_id, task_id, operation_id)?.ok_or_else(|| {
                StoreError::OperationNotFound {
                    operation_id: operation_id.to_owned(),
                }
            })?;
        transaction.commit()?;
        Ok(record)
    }

    pub fn complete_runtime_operation(
        &mut self,
        run_id: &RunId,
        task_id: &TaskId,
        operation_id: &str,
        result: Value,
        now: &str,
    ) -> Result<OperationRecord, StoreError> {
        if now.trim().is_empty() {
            return Err(crate::runtime::RuntimeError::EmptyTimestamp.into());
        }
        let result_json = serde_json::to_string(&result)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing =
            get_operation(&transaction, run_id, task_id, operation_id)?.ok_or_else(|| {
                StoreError::OperationNotFound {
                    operation_id: operation_id.to_owned(),
                }
            })?;
        match existing.status {
            OperationStatus::Completed => {
                transaction.commit()?;
                return Ok(existing);
            }
            OperationStatus::Failed => {
                return Err(StoreError::OperationConflict {
                    operation_id: operation_id.to_owned(),
                    status: "failed".to_owned(),
                });
            }
            OperationStatus::Started => {}
        }
        transaction.execute(
            "UPDATE runtime_operations
             SET status = 'completed', result = ?1, error = NULL, updated_at = ?2
             WHERE run_id = ?3 AND task_id = ?4 AND operation_id = ?5 AND status = 'started'",
            params![
                result_json,
                now,
                run_id.as_str(),
                task_id.as_str(),
                operation_id,
            ],
        )?;
        let record =
            get_operation(&transaction, run_id, task_id, operation_id)?.ok_or_else(|| {
                StoreError::OperationNotFound {
                    operation_id: operation_id.to_owned(),
                }
            })?;
        transaction.commit()?;
        Ok(record)
    }

    pub fn fail_runtime_operation(
        &mut self,
        run_id: &RunId,
        task_id: &TaskId,
        operation_id: &str,
        error: &str,
        result: Option<Value>,
        now: &str,
    ) -> Result<OperationRecord, StoreError> {
        if now.trim().is_empty() {
            return Err(crate::runtime::RuntimeError::EmptyTimestamp.into());
        }
        if error.trim().is_empty() {
            return Err(StoreError::InvalidOperation {
                message: "operation failure must include an error".to_owned(),
            });
        }
        let result_json = result
            .map(|value| serde_json::to_string(&value))
            .transpose()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing =
            get_operation(&transaction, run_id, task_id, operation_id)?.ok_or_else(|| {
                StoreError::OperationNotFound {
                    operation_id: operation_id.to_owned(),
                }
            })?;
        if existing.status != OperationStatus::Started {
            return Err(StoreError::OperationConflict {
                operation_id: operation_id.to_owned(),
                status: existing.status.as_str().to_owned(),
            });
        }
        transaction.execute(
            "UPDATE runtime_operations
             SET status = 'failed', error = ?1, result = ?2, updated_at = ?3
             WHERE run_id = ?4 AND task_id = ?5 AND operation_id = ?6 AND status = 'started'",
            params![
                error,
                result_json,
                now,
                run_id.as_str(),
                task_id.as_str(),
                operation_id,
            ],
        )?;
        let record =
            get_operation(&transaction, run_id, task_id, operation_id)?.ok_or_else(|| {
                StoreError::OperationNotFound {
                    operation_id: operation_id.to_owned(),
                }
            })?;
        transaction.commit()?;
        Ok(record)
    }

    pub fn get_runtime_operation(
        &self,
        run_id: &RunId,
        task_id: &TaskId,
        operation_id: &str,
    ) -> Result<Option<OperationRecord>, StoreError> {
        get_operation(&self.connection, run_id, task_id, operation_id)
    }

    pub fn list_runtime_operations(
        &self,
        run_id: &RunId,
        task_id: Option<&TaskId>,
    ) -> Result<Vec<OperationRecord>, StoreError> {
        if let Some(task_id) = task_id {
            let mut statement = self.connection.prepare(&format!(
                "{SELECT_OPERATION}
                 WHERE run_id = ?1 AND task_id = ?2
                 ORDER BY task_id, operation_id"
            ))?;
            let rows = statement.query_map(params![run_id.as_str(), task_id.as_str()], raw_row)?;
            rows.collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .map(decode_operation)
                .collect()
        } else {
            let mut statement = self.connection.prepare(&format!(
                "{SELECT_OPERATION}
                 WHERE run_id = ?1
                 ORDER BY task_id, operation_id"
            ))?;
            let rows = statement.query_map(params![run_id.as_str()], raw_row)?;
            rows.collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .map(decode_operation)
                .collect()
        }
    }
}

fn get_operation(
    connection: &Connection,
    run_id: &RunId,
    task_id: &TaskId,
    operation_id: &str,
) -> Result<Option<OperationRecord>, StoreError> {
    let raw = connection
        .query_row(
            &format!(
                "{SELECT_OPERATION}
                 WHERE run_id = ?1 AND task_id = ?2 AND operation_id = ?3"
            ),
            params![run_id.as_str(), task_id.as_str(), operation_id],
            raw_row,
        )
        .optional()?;
    raw.map(decode_operation).transpose()
}

fn raw_row(row: &rusqlite::Row<'_>) -> Result<RawOperation, rusqlite::Error> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
    ))
}

fn decode_operation(raw: RawOperation) -> Result<OperationRecord, StoreError> {
    let status = OperationStatus::parse(&raw.5).ok_or_else(|| StoreError::InvalidOperation {
        message: format!("unknown operation status `{}`", raw.5),
    })?;
    Ok(OperationRecord {
        run_id: RunId::new(raw.0)?,
        task_id: TaskId::new(raw.1)?,
        operation_id: raw.2,
        attempt_id: raw.3,
        attempt: raw.4,
        status,
        command: raw.6,
        input: serde_json::from_str(&raw.7)?,
        result: raw.8.as_deref().map(serde_json::from_str).transpose()?,
        error: raw.9,
        attempts: raw.10,
        created_at: raw.11,
        updated_at: raw.12,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{OperationStatus, Store};
    use crate::runtime::{Command, CommandKind, RunId, TaskId};

    fn store() -> Store {
        let mut store = Store::open_in_memory().expect("open");
        store.migrate().expect("migrate");
        store
            .start_run(
                RunId::new("op-run").expect("run"),
                "plan-1",
                Command::new(
                    "start-op-run",
                    CommandKind::StartRun {
                        now: "2026-09-29T00:00:00Z".to_owned(),
                    },
                )
                .expect("command"),
            )
            .expect("start run");
        store
    }

    fn run() -> RunId {
        RunId::new("op-run").expect("run")
    }

    fn task() -> TaskId {
        TaskId::new("task-1").expect("task")
    }

    #[test]
    fn completed_operations_replay_without_rerunning() {
        let mut store = store();
        let first = store
            .begin_runtime_operation(
                &run(),
                &task(),
                "deploy",
                Some(1),
                "sh deploy.sh",
                json!({}),
                "2026-09-29T00:00:01Z",
                false,
            )
            .expect("begin");
        assert_eq!(first.status, OperationStatus::Started);
        assert_eq!(first.attempts, 1);

        store
            .complete_runtime_operation(
                &run(),
                &task(),
                "deploy",
                json!({ "exit_code": 0, "stdout": "ok" }),
                "2026-09-29T00:00:02Z",
            )
            .expect("complete");

        let replay = store
            .begin_runtime_operation(
                &run(),
                &task(),
                "deploy",
                Some(2),
                "sh deploy.sh",
                json!({}),
                "2026-09-29T00:00:03Z",
                false,
            )
            .expect("replay");
        assert_eq!(replay.status, OperationStatus::Completed);
        assert_eq!(replay.attempts, 1);
        assert_eq!(replay.result.expect("result")["stdout"], "ok");
    }

    #[test]
    fn failed_operations_can_retry() {
        let mut store = store();
        store
            .begin_runtime_operation(
                &run(),
                &task(),
                "upload",
                Some(1),
                "sh upload.sh",
                json!({}),
                "2026-09-29T00:00:01Z",
                false,
            )
            .expect("begin");
        store
            .fail_runtime_operation(
                &run(),
                &task(),
                "upload",
                "network error",
                None,
                "2026-09-29T00:00:02Z",
            )
            .expect("fail");
        let retry = store
            .begin_runtime_operation(
                &run(),
                &task(),
                "upload",
                Some(2),
                "sh upload.sh",
                json!({}),
                "2026-09-29T00:00:03Z",
                false,
            )
            .expect("retry");
        assert_eq!(retry.status, OperationStatus::Started);
        assert_eq!(retry.attempts, 2);
    }

    #[test]
    fn started_operations_require_explicit_retry() {
        let mut store = store();
        store
            .begin_runtime_operation(
                &run(),
                &task(),
                "charge",
                Some(1),
                "sh charge.sh",
                json!({}),
                "2026-09-29T00:00:01Z",
                false,
            )
            .expect("begin");
        let error = store
            .begin_runtime_operation(
                &run(),
                &task(),
                "charge",
                Some(2),
                "sh charge.sh",
                json!({}),
                "2026-09-29T00:00:02Z",
                false,
            )
            .expect_err("started operation must conflict");
        assert!(matches!(
            error,
            super::super::StoreError::OperationConflict { .. }
        ));

        let retry = store
            .begin_runtime_operation(
                &run(),
                &task(),
                "charge",
                Some(3),
                "sh charge.sh",
                json!({}),
                "2026-09-29T00:00:03Z",
                true,
            )
            .expect("explicit retry");
        assert_eq!(retry.attempts, 2);
    }

    #[test]
    fn operations_are_listed_per_task() {
        let mut store = store();
        for (task_id, operation_id) in [(task(), "a"), (task(), "b")] {
            store
                .begin_runtime_operation(
                    &run(),
                    &task_id,
                    operation_id,
                    None,
                    "true",
                    json!({}),
                    "2026-09-29T00:00:01Z",
                    false,
                )
                .expect("begin");
        }
        let other = TaskId::new("task-2").expect("task");
        store
            .begin_runtime_operation(
                &run(),
                &other,
                "c",
                None,
                "true",
                json!({}),
                "2026-09-29T00:00:01Z",
                false,
            )
            .expect("begin other");
        let all = store.list_runtime_operations(&run(), None).expect("list");
        assert_eq!(all.len(), 3);
        let filtered = store
            .list_runtime_operations(&run(), Some(&task()))
            .expect("list task");
        assert_eq!(filtered.len(), 2);
    }
}
