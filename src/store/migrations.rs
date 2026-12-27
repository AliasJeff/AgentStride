use rusqlite::{Connection, Transaction};

use super::StoreError;

const MIGRATIONS: &[(u32, &str)] = &[
    (1, include_str!("../../migrations/0001_initial.sql")),
    (
        2,
        include_str!("../../migrations/0002_runtime_operations.sql"),
    ),
];

pub fn apply(connection: &mut Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version    INTEGER PRIMARY KEY NOT NULL,
             applied_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
         );",
    )?;

    let transaction = connection.transaction()?;
    apply_in_transaction(&transaction)?;
    transaction.commit()?;
    Ok(())
}

fn apply_in_transaction(transaction: &Transaction<'_>) -> Result<(), StoreError> {
    let applied: Option<u32> =
        transaction.query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })?;
    let current = applied.unwrap_or(0);

    for (version, schema) in MIGRATIONS {
        if *version <= current {
            continue;
        }
        if schema.trim().is_empty() {
            return Err(StoreError::InvalidMigration {
                version: *version,
                reason: "migration is empty".to_owned(),
            });
        }
        transaction.execute_batch(schema)?;
        transaction.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [version],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{MIGRATIONS, apply};
    use rusqlite::Connection;

    #[test]
    fn migration_is_idempotent() {
        let mut connection = Connection::open_in_memory().expect("open database");

        apply(&mut connection).expect("first migration");
        apply(&mut connection).expect("second migration");

        let version: u32 = connection
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("read schema version");
        assert_eq!(version, MIGRATIONS.last().expect("migrations").0);
    }

    #[test]
    fn existing_v1_database_is_upgraded_to_v2() {
        let mut connection = Connection::open_in_memory().expect("open database");
        connection
            .execute_batch(
                "CREATE TABLE schema_migrations (
                     version INTEGER PRIMARY KEY NOT NULL,
                     applied_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                 );",
            )
            .expect("schema migrations table");
        connection
            .execute_batch(MIGRATIONS[0].1)
            .expect("v1 schema");
        connection
            .execute("INSERT INTO schema_migrations (version) VALUES (1)", [])
            .expect("record v1");

        apply(&mut connection).expect("upgrade");

        let version: u32 = connection
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("read schema version");
        assert_eq!(version, 2);
        let table_exists: u32 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'runtime_operations'",
                [],
                |row| row.get(0),
            )
            .expect("table lookup");
        assert_eq!(table_exists, 1);
    }
}
