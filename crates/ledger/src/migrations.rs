//! Embedded-SQL-file migration mechanism.
//!
//! Each migration is one `migrations/NNNN_description.sql` file, embedded
//! into the binary at compile time via [`include_str!`] and applied in
//! order inside a single transaction each. Applied versions are tracked in
//! a `schema_migrations` table so re-opening an already-migrated database
//! is a safe no-op — `apply_all` only ever applies versions strictly
//! greater than the current maximum recorded version.

use rusqlite::Connection;

use crate::LedgerError;

/// One embedded migration: a monotonically increasing version number and
/// its SQL body.
struct Migration {
    version: i64,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        sql: include_str!("../migrations/0001_init.sql"),
    },
    Migration {
        version: 2,
        sql: include_str!("../migrations/0002_session_preflight_state.sql"),
    },
    Migration {
        version: 3,
        sql: include_str!("../migrations/0003_estimate_and_receipt_actuals.sql"),
    },
    Migration {
        version: 4,
        sql: include_str!("../migrations/0004_task_features.sql"),
    },
    Migration {
        version: 5,
        sql: include_str!("../migrations/0005_replanning.sql"),
    },
    Migration {
        version: 6,
        sql: include_str!("../migrations/0006_completion_reserve.sql"),
    },
    Migration {
        version: 7,
        sql: include_str!("../migrations/0007_gateway_requests.sql"),
    },
    Migration {
        version: 8,
        sql: include_str!("../migrations/0008_plan_admission.sql"),
    },
    Migration {
        version: 9,
        sql: include_str!("../migrations/0009_extension_points.sql"),
    },
    Migration {
        version: 10,
        sql: include_str!("../migrations/0010_dogfood_evidence_capture.sql"),
    },
    Migration {
        version: 11,
        sql: include_str!("../migrations/0011_hierarchical_resource_accounts.sql"),
    },
    Migration {
        version: 12,
        sql: include_str!("../migrations/0012_receipt_regime.sql"),
    },
    Migration {
        version: 13,
        sql: include_str!("../migrations/0013_shadow_runtime_decisions.sql"),
    },
    Migration {
        version: 14,
        sql: include_str!("../migrations/0014_replay_pins.sql"),
    },
    Migration {
        version: 15,
        sql: include_str!("../migrations/0015_execution_association.sql"),
    },
    Migration {
        version: 16,
        sql: include_str!("../migrations/0016_shared_pool_reservation.sql"),
    },
    Migration {
        version: 17,
        sql: include_str!("../migrations/0017_task_budget_renewals.sql"),
    },
    Migration {
        version: 18,
        sql: include_str!("../migrations/0018_outcome_attestation_revision.sql"),
    },
    Migration {
        version: 19,
        sql: include_str!("../migrations/0019_receipt_usage_basis.sql"),
    },
    Migration {
        version: 20,
        sql: include_str!("../migrations/0020_task_budget_lifetime_scope.sql"),
    },
    Migration {
        version: 21,
        sql: include_str!("../migrations/0021_shared_pool_executor_attribution.sql"),
    },
    Migration {
        version: 22,
        sql: include_str!("../migrations/0022_shared_pool_settle_watermark.sql"),
    },
    Migration {
        version: 23,
        sql: include_str!("../migrations/0023_shared_charge_floor.sql"),
    },
    Migration {
        version: 24,
        sql: include_str!("../migrations/0024_shared_hold_prompts.sql"),
    },
    Migration {
        version: 25,
        sql: include_str!("../migrations/0025_enterprise_budget_ops.sql"),
    },
    Migration {
        version: 26,
        sql: include_str!("../migrations/0026_sync_outbox.sql"),
    },
    Migration {
        version: 27,
        sql: include_str!("../migrations/0027_sync_lease_gap.sql"),
    },
    Migration {
        version: 28,
        sql: include_str!("../migrations/0028_sync_revision_context.sql"),
    },
    Migration {
        version: 29,
        sql: include_str!("../migrations/0029_receipts_recorded_at_index.sql"),
    },
    Migration {
        version: 30,
        sql: include_str!("../migrations/0030_receipts_repo_recorded_at_index.sql"),
    },
];

/// The highest migration version this build of the crate knows about
/// (HORO-1150's `doctor` diagnostic compares this against a database's
/// actually-applied version — see [`crate::LedgerStore::schema_version`]
/// — to detect a binary that is older than the state it just opened).
pub fn latest_known_version() -> i64 {
    MIGRATIONS.last().map(|m| m.version).unwrap_or(0)
}

/// Applies every migration whose version is greater than the database's
/// current recorded version, in ascending order. Safe to call on every
/// open — an already-migrated database is left untouched.
pub fn apply_all(conn: &mut Connection) -> Result<(), LedgerError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at TEXT NOT NULL
        );",
    )?;

    let current_version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;

    for migration in MIGRATIONS.iter().filter(|m| m.version > current_version) {
        let tx = conn.transaction()?;
        tx.execute_batch(migration.sql)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, datetime('now'))",
            [migration.version],
        )?;
        tx.commit()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Must stay textually identical to the expression in migration 30 and in the ledger's
    /// per-repository estimation queries, or SQLite will not select the index.
    const REPO_KEY_EXPR: &str =
        "CASE WHEN json_valid(task_features_json) THEN json_extract(task_features_json, '$.repo_key') END";

    fn apply_known_through(conn: &mut Connection, max_known_version: i64) {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TEXT NOT NULL
            );",
        )
        .unwrap();
        let current_version: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |row| row.get(0),
            )
            .unwrap();
        for migration in MIGRATIONS
            .iter()
            .filter(|migration| migration.version <= max_known_version)
            .filter(|migration| migration.version > current_version)
        {
            let tx = conn.transaction().unwrap();
            tx.execute_batch(migration.sql).unwrap();
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, datetime('now'))",
                [migration.version],
            )
            .unwrap();
            tx.commit().unwrap();
        }
    }

    fn table_snapshot(conn: &Connection, table: &str, columns: &[&str]) -> Vec<Vec<String>> {
        let quoted_columns = columns
            .iter()
            .map(|column| format!("quote({column})"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT {quoted_columns} FROM {table} ORDER BY 1");
        let mut statement = conn.prepare(&sql).unwrap();
        statement
            .query_map([], |row| {
                (0..columns.len())
                    .map(|index| row.get(index))
                    .collect::<rusqlite::Result<Vec<String>>>()
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    fn schema_snapshot(conn: &Connection) -> Vec<(String, String, String, Option<String>)> {
        let mut statement = conn
            .prepare(
                "SELECT type, name, tbl_name, sql FROM sqlite_master
                 WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
            )
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    fn applied_versions(conn: &Connection) -> Vec<i64> {
        let mut statement = conn
            .prepare("SELECT version FROM schema_migrations ORDER BY version")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn applying_migrations_twice_is_a_no_op() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply_all(&mut conn).unwrap();
        apply_all(&mut conn).unwrap();

        let version: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, MIGRATIONS.last().unwrap().version);

        let applied_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            applied_rows,
            MIGRATIONS.len() as i64,
            "each migration must be recorded exactly once"
        );
    }

    #[test]
    fn migration_20_marks_every_existing_task_budget_lifetime_bounded() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        apply_known_through(&mut conn, 19);
        conn.execute(
            "INSERT INTO tasks (task_id, external_ref_kind, external_ref_value, created_at, last_event_at)
             VALUES ('00000000-0000-7000-8000-000000000020', NULL, NULL, '2026-10-20T00:00:00Z', '2026-10-20T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task_budgets (
                task_id, resource_kind, hard_limit, initial_completion_reserve,
                completion_reserve, completion_reserve_basis, policy_json,
                policy_schema_version, reservation_schema_version, created_at, updated_at
             ) VALUES ('00000000-0000-7000-8000-000000000020', 'tokens', 150000.0, 10.0, 10.0,
                       'policy_target', '{}', 'policy-v1', 'r1', '2026-10-20T00:00:00Z',
                       '2026-10-20T00:00:00Z')",
            [],
        )
        .unwrap();

        apply_all(&mut conn).unwrap();

        let (bounded, hard_limit): (i64, f64) = conn
            .query_row(
                "SELECT lifetime_bounded, hard_limit FROM task_budgets",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(bounded, 1);
        assert_eq!(hard_limit, 150000.0);
    }

    #[test]
    fn migration_11_backfilled_task_accounts_stay_unattributed() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        apply_known_through(&mut conn, 10);
        conn.execute(
            "INSERT INTO tasks (task_id, external_ref_kind, external_ref_value, created_at, last_event_at)
             VALUES ('00000000-0000-7000-8000-000000000011', NULL, NULL, '2026-10-11T00:00:00Z', '2026-10-11T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task_budgets (
                task_id, resource_kind, hard_limit, initial_completion_reserve,
                completion_reserve, completion_reserve_basis, policy_json,
                policy_schema_version, reservation_schema_version, created_at, updated_at
             ) VALUES ('00000000-0000-7000-8000-000000000011', 'tokens', 1000.0, 10.0, 10.0,
                       'policy_target', '{}', 'policy-v1', 'r1', '2026-10-11T00:00:00Z',
                       '2026-10-11T00:00:00Z')",
            [],
        )
        .unwrap();

        apply_all(&mut conn).unwrap();

        // HORO-2191 AC2: a legacy row is never backfilled with a lineage or
        // dimension key (it is NotRecorded), which is how it stays
        // distinguishable from a new row that records 'unknown'.
        let (provenance, lineage, dimension_key): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT provenance, provider_lineage_status, execution_dimension_key_json
                 FROM resource_accounts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(provenance, "legacy_backfill_0011");
        assert_eq!(lineage, None);
        assert_eq!(dimension_key, None);
    }

    #[test]
    fn migration_21_preserves_0020_shared_pool_rows_and_leaves_attribution_null() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        apply_known_through(&mut conn, 20);
        conn.execute(
            "INSERT INTO quota_pools (pool_id, unit_json, capacity, schema_version, created_at, updated_at)
             VALUES ('metered:acme/usd', '\"usd_cents\"', 5000, 'v1', '2026-10-24T00:00:00Z', '2026-10-24T00:00:00Z')",
            [],
        )
        .unwrap();
        for (id, state, settled) in [("a", "active", None), ("b", "settled", Some(700i64))] {
            conn.execute(
                "INSERT INTO shared_pool_reservations (
                    id, pool_id, principal_id, session_id, amount, state, settled_amount,
                    usage_known, idempotency_key, created_at, expires_at, settled_at,
                    released_at, schema_version
                 ) VALUES (?1, 'metered:acme/usd', 'acme', 'sess-1', 900, ?2, ?3, NULL, ?1,
                           '2026-10-24T00:00:00Z', '2026-10-24T01:00:00Z', NULL, NULL, 'v1')",
                rusqlite::params![id, state, settled],
            )
            .unwrap();
        }

        apply_all(&mut conn).unwrap();

        type Row = (String, i64, Option<String>, Option<String>, Option<String>);
        let rows: Vec<Row> = conn
            .prepare(
                "SELECT id, amount, agent_id, executor_kind, charge_source
                 FROM shared_pool_reservations ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("a".to_string(), 900, None, None, None),
                ("b".to_string(), 900, None, None, None),
            ],
            "rows survive with their amounts; attribution is never backfilled"
        );
        let settled: i64 = conn
            .query_row(
                "SELECT settled_amount FROM shared_pool_reservations WHERE id = 'b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(settled, 700);

        for bad in [
            "UPDATE shared_pool_reservations SET executor_kind = 'root' WHERE id = 'a'",
            "UPDATE shared_pool_reservations SET charge_source = 'bogus' WHERE id = 'a'",
        ] {
            assert!(conn.execute(bad, []).is_err(), "CHECK must reject: {bad}");
        }
    }

    #[test]
    fn migration_22_preserves_0021_shared_pool_rows_and_leaves_the_watermark_null() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        apply_known_through(&mut conn, 21);
        conn.execute(
            "INSERT INTO quota_pools (pool_id, unit_json, capacity, schema_version, created_at, updated_at)
             VALUES ('metered:acme/usd', '\"usd_cents\"', 5000, 'v1', '2026-10-24T00:00:00Z', '2026-10-24T00:00:00Z')",
            [],
        )
        .unwrap();
        for (id, state, settled) in [("a", "active", None), ("b", "settled", Some(700i64))] {
            conn.execute(
                "INSERT INTO shared_pool_reservations (
                    id, pool_id, principal_id, session_id, amount, state, settled_amount,
                    usage_known, idempotency_key, created_at, expires_at, settled_at,
                    released_at, schema_version, agent_id, executor_kind, charge_source
                 ) VALUES (?1, 'metered:acme/usd', 'acme', 'sess-1', 900, ?2, ?3, 1, ?1,
                           '2026-10-24T00:00:00Z', '2026-10-24T01:00:00Z', NULL, NULL, 'v1',
                           NULL, 'agent_absent', 'turn_hold')",
                rusqlite::params![id, state, settled],
            )
            .unwrap();
        }

        apply_all(&mut conn).unwrap();

        type Row = (String, i64, Option<i64>, Option<String>, Option<String>);
        let rows: Vec<Row> = conn
            .prepare(
                "SELECT id, amount, settled_amount, executor_kind, watermark_ts
                 FROM shared_pool_reservations ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    "a".to_string(),
                    900,
                    None,
                    Some("agent_absent".to_string()),
                    None
                ),
                (
                    "b".to_string(),
                    900,
                    Some(700),
                    Some("agent_absent".to_string()),
                    None
                ),
            ],
            "rows survive intact; the watermark is never backfilled"
        );
        let version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(version, latest_known_version());
        // Re-applying is a no-op.
        apply_all(&mut conn).unwrap();
    }

    #[test]
    fn migration_25_adds_the_enterprise_journal_and_leaves_existing_data_unchanged() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        apply_known_through(&mut conn, 24);
        conn.execute(
            "INSERT INTO quota_pools (pool_id, unit_json, capacity, schema_version, created_at, updated_at)
             VALUES ('metered:acme/usd', '\"usd_cents\"', 5000, 'v1', '2026-10-24T00:00:00Z', '2026-10-24T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO shared_pool_reservations (
                id, pool_id, principal_id, session_id, amount, state, settled_amount,
                usage_known, idempotency_key, created_at, expires_at, settled_at,
                released_at, schema_version
             ) VALUES ('a', 'metered:acme/usd', 'acme', 'sess-1', 900, 'settled', 700, 1, 'k',
                       '2026-10-24T00:00:00Z', '2026-10-24T01:00:00Z', NULL, NULL, 'v1')",
            [],
        )
        .unwrap();
        let before_pools = table_snapshot(
            &conn,
            "quota_pools",
            &["pool_id", "unit_json", "capacity", "created_at"],
        );
        let before_rows = table_snapshot(
            &conn,
            "shared_pool_reservations",
            &["id", "pool_id", "amount", "state", "settled_amount"],
        );
        let before_schema: Vec<_> = schema_snapshot(&conn);

        apply_all(&mut conn).unwrap();

        assert_eq!(
            table_snapshot(
                &conn,
                "quota_pools",
                &["pool_id", "unit_json", "capacity", "created_at"]
            ),
            before_pools
        );
        assert_eq!(
            table_snapshot(
                &conn,
                "shared_pool_reservations",
                &["id", "pool_id", "amount", "state", "settled_amount"]
            ),
            before_rows
        );
        // Forward-only and additive: every earlier schema object is untouched.
        let after_schema = schema_snapshot(&conn);
        for object in &before_schema {
            assert!(after_schema.contains(object), "changed: {object:?}");
        }
        for table in [
            "enterprise_budget_ops",
            "enterprise_charge_scan",
            "enterprise_charge_baseline",
        ] {
            let rows: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, 0, "{table} starts empty");
        }
        assert!(applied_versions(&conn).contains(&25));
        apply_all(&mut conn).unwrap();

        // The CHECK constraints reject unknown ops and states.
        let bad = |op: &str, state: &str| {
            conn.execute(
                "INSERT INTO enterprise_budget_ops
                   (request_id, installation_id, op, amount, state, created_at, updated_at)
                 VALUES (?1, 'i', ?2, 1, ?3, 't', 't')",
                rusqlite::params![format!("{op}-{state}"), op, state],
            )
        };
        assert!(bad("reserve", "pending").is_ok());
        assert!(bad("refund", "pending").is_err());
        assert!(bad("reserve", "lost").is_err());
    }

    #[test]
    fn migration_15_preserves_legacy_state_and_does_not_guess_execution_owners() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        apply_known_through(&mut conn, 14);

        let task_id = "00000000-0000-7000-8000-000000000014";
        let plan_id = "00000000-0000-7000-8000-000000000114";
        conn.execute(
            "INSERT INTO tasks (task_id, external_ref_kind, external_ref_value, created_at, last_event_at)
             VALUES (?1, 'jira', 'HORO-1600', '2026-10-06T00:00:00Z', '2026-10-06T00:01:00Z')",
            [task_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO contracts (task_id, revision, created_at)
             VALUES (?1, 1, '2026-10-06T00:00:00Z')",
            [task_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO contract_criteria (task_id, revision, ordinal, description, required)
             VALUES (?1, 1, 0, 'legacy acceptance criterion', 1)",
            [task_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO plans (id, task_id, contract_revision, recon_snapshot_ref, created_at)
             VALUES (?1, ?2, 1, 'legacy-recon', '2026-10-06T00:01:00Z')",
            rusqlite::params![plan_id, task_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_tasks (session_id, task_id, created_at)
             VALUES ('legacy-session', ?1, '2026-10-06T00:00:00Z')",
            [task_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_preflights (session_id, plan_id, task_id, status, created_at)
             VALUES ('legacy-session', ?1, ?2, 'in_flight', '2026-10-06T00:01:00Z')",
            rusqlite::params![plan_id, task_id],
        )
        .unwrap();

        let legacy_rows = [
            (
                "tasks",
                &[
                    "task_id",
                    "external_ref_kind",
                    "external_ref_value",
                    "created_at",
                    "last_event_at",
                ][..],
            ),
            ("contracts", &["task_id", "revision", "created_at"]),
            (
                "contract_criteria",
                &["task_id", "revision", "ordinal", "description", "required"],
            ),
            (
                "plans",
                &[
                    "id",
                    "task_id",
                    "contract_revision",
                    "recon_snapshot_ref",
                    "created_at",
                ],
            ),
            ("session_tasks", &["session_id", "task_id", "created_at"]),
            (
                "session_preflights",
                &["session_id", "plan_id", "task_id", "status", "created_at"],
            ),
        ]
        .into_iter()
        .map(|(table, columns)| (table, table_snapshot(&conn, table, columns)))
        .collect::<Vec<_>>();
        let schema_before = schema_snapshot(&conn);

        apply_all(&mut conn).unwrap();

        let schema_after_migration = schema_snapshot(&conn);
        // Approved exception (ADR-0017, HORO-1727, migration 18):
        // `outcome_attestations`'s own `CREATE TABLE` text legitimately
        // changes (a new nullable `contract_revision` column), and it
        // gains two new append-only triggers. This is a deliberate,
        // reviewed schema evolution of a pre-migration-15 table, not a
        // silent regression — the table itself, and every pre-existing
        // row this test inserted, must still be intact; only its exact
        // `CREATE TABLE` text is allowed to differ.
        // Approved exception (HORO-1727 S1, migration 19): `receipts` gains
        // one nullable `usage_basis` column so pre-dedup usage can be told
        // apart from corrected usage. Additive only: existing rows keep
        // their values and read as unmarked (NULL).
        // Approved exception (HORO-1727 S3, migration 20): `task_budgets` gains
        // one `lifetime_bounded` column defaulting to 1, so every existing row
        // stays lifetime-bounded. Additive only; no row value changes.
        let approved_evolved_tables = ["outcome_attestations", "receipts", "task_budgets"];
        for definition in &schema_before {
            if approved_evolved_tables.contains(&definition.2.as_str()) {
                assert!(
                    schema_after_migration
                        .iter()
                        .any(|(_, _, tbl_name, _)| tbl_name == &definition.2),
                    "approved-evolved table {:?} must still exist, just with new columns/triggers",
                    definition.2
                );
                continue;
            }
            assert!(
                schema_after_migration.contains(definition),
                "migration 15 changed or removed pre-existing schema definition: {definition:?}"
            );
        }
        for (table, before) in &legacy_rows {
            let columns = match *table {
                "tasks" => &[
                    "task_id",
                    "external_ref_kind",
                    "external_ref_value",
                    "created_at",
                    "last_event_at",
                ][..],
                "contracts" => &["task_id", "revision", "created_at"],
                "contract_criteria" => {
                    &["task_id", "revision", "ordinal", "description", "required"]
                }
                "plans" => &[
                    "id",
                    "task_id",
                    "contract_revision",
                    "recon_snapshot_ref",
                    "created_at",
                ],
                "session_tasks" => &["session_id", "task_id", "created_at"],
                "session_preflights" => {
                    &["session_id", "plan_id", "task_id", "status", "created_at"]
                }
                _ => unreachable!(),
            };
            assert_eq!(
                &table_snapshot(&conn, table, columns),
                before,
                "{table} rows changed"
            );
        }
        for table in ["execution_lanes", "execution_turns", "execution_replays"] {
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "migration must not infer {table} rows");
        }

        let schema_after_first_apply = schema_snapshot(&conn);
        let applied_versions_before = applied_versions(&conn);
        apply_all(&mut conn).unwrap();
        assert_eq!(schema_snapshot(&conn), schema_after_first_apply);
        let applied_versions_after = applied_versions(&conn);
        assert_eq!(applied_versions_after, applied_versions_before);

        conn.execute(
            "INSERT INTO execution_lanes (lane, current_turn, exact_context) VALUES ('claude/session', 'turn-1', 'fixture-context')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO execution_turns (
                lane, turn, exact_identity, identity_json, task_id, initial_plan_id, state
             ) VALUES ('claude/session', 'turn-1', 'provider/native-id', '{}', ?1, ?2, 'active')",
            rusqlite::params![task_id, plan_id],
        )
        .unwrap();

        // Model the migration loop shipped by a version-14 opener: it knows
        // only migrations through 14 and skips every migration at or below
        // the stored version. This verifies schema compatibility and row
        // readability; it does not execute a separately compiled old binary.
        apply_known_through(&mut conn, 14);
        let legacy_task: String = conn
            .query_row(
                "SELECT task_id FROM session_tasks WHERE session_id = 'legacy-session'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_task, task_id);
        let owner_turns: i64 = conn
            .query_row("SELECT COUNT(*) FROM execution_turns", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            owner_turns, 1,
            "a version-14 migration loop must leave newer owner state intact"
        );
        let version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(version, latest_known_version());
    }

    #[test]
    fn migration_26_adds_the_sync_outbox_default_off_and_leaves_existing_data_unchanged() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        apply_known_through(&mut conn, 25);
        let before_schema = schema_snapshot(&conn);

        apply_all(&mut conn).unwrap();

        // Forward-only and additive: every earlier schema object is untouched.
        let after_schema = schema_snapshot(&conn);
        for object in &before_schema {
            assert!(after_schema.contains(object), "changed: {object:?}");
        }
        assert!(applied_versions(&conn).contains(&26));
        // Opt-in: the default state is `not_enrolled` and nothing is queued.
        let state: String = conn
            .query_row("SELECT state FROM sync_state", [], |r| r.get(0))
            .unwrap();
        assert_eq!(state, "not_enrolled");
        for table in ["sync_outbox", "sync_dead_letter", "sync_task_revisions"] {
            let rows: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, 0, "{table} starts empty");
        }
        // Exactly one state row, and an unknown state is rejected.
        assert!(conn
            .execute(
                "INSERT INTO sync_state (singleton, state, updated_at) VALUES (2, 'not_enrolled', 't')",
                []
            )
            .is_err());
        assert!(conn
            .execute("UPDATE sync_state SET state = 'on'", [])
            .is_err());
        apply_all(&mut conn).unwrap();
    }

    #[test]
    fn migration_27_adds_the_lease_gap_columns_and_leaves_sync_state_unchanged() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        apply_known_through(&mut conn, 26);
        conn.execute(
            "UPDATE sync_state SET gap_count = 4, gap_since = '2026-12-04T00:00:00Z'",
            [],
        )
        .unwrap();
        let before_schema = schema_snapshot(&conn);
        apply_all(&mut conn).unwrap();
        let after_schema = schema_snapshot(&conn);
        // `sync_state` itself gains columns (and migration 28 later adds
        // columns to `sync_task_revisions`); every other object is untouched.
        for object in before_schema
            .iter()
            .filter(|o| o.1 != "sync_state" && o.1 != "sync_task_revisions")
        {
            assert!(after_schema.contains(object), "changed: {object:?}");
        }
        assert!(applied_versions(&conn).contains(&27));
        let (count, since, lease_count, lease_since): (i64, String, Option<i64>, Option<String>) =
            conn.query_row(
                "SELECT gap_count, gap_since, lease_gap_count, lease_gap_since FROM sync_state",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!((count, since.as_str()), (4, "2026-12-04T00:00:00Z"));
        assert_eq!((lease_count, lease_since), (None, None));
        assert!(conn
            .execute("UPDATE sync_state SET lease_gap_count = -1", [])
            .is_err());
        apply_all(&mut conn).unwrap();
    }

    #[test]
    fn migration_28_adds_unrecorded_context_columns_and_leaves_existing_revisions_unchanged() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        apply_known_through(&mut conn, 27);
        conn.execute(
            "INSERT INTO sync_task_revisions (local_task_id, revision, facts_digest)
             VALUES ('t1', 3, 'digest-1')",
            [],
        )
        .unwrap();
        let before_schema = schema_snapshot(&conn);
        apply_all(&mut conn).unwrap();
        let after_schema = schema_snapshot(&conn);
        for object in before_schema
            .iter()
            .filter(|o| o.1 != "sync_task_revisions")
        {
            assert!(after_schema.contains(object), "changed: {object:?}");
        }
        assert!(applied_versions(&conn).contains(&28));
        assert!(latest_known_version() >= 28);
        let (revision, digest, guarantee, max, recorded, outcome): (
            i64,
            String,
            Option<String>,
            Option<i64>,
            i64,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT revision, facts_digest, guarantee, max_auto_replans, context_recorded,
                        outcome_class FROM sync_task_revisions WHERE local_task_id = 't1'",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!((revision, digest.as_str()), (3, "digest-1"));
        assert_eq!((guarantee, max, recorded, outcome), (None, None, 0, None));
        assert!(conn
            .execute("UPDATE sync_task_revisions SET max_auto_replans = -1", [])
            .is_err());
        apply_all(&mut conn).unwrap();
    }
    #[test]
    fn migration_29_indexes_receipts_by_recorded_at_without_touching_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply_all(&mut conn).unwrap();
        let has_index = |conn: &Connection| -> bool {
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_receipts_recorded_at'
                   AND tbl_name = 'receipts'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
                == 1
        };
        assert!(has_index(&conn));
        assert!(applied_versions(&conn).contains(&29));

        // Re-applying is a no-op, and the index never rewrites a receipt.
        conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        conn.execute(
            "INSERT INTO receipts (task_id, plan_id, contract_revision, actual_duration_secs,
                                    actual_usage_json, outcome_json, recorded_at)
             VALUES ('t', 'p', 1, 7, '[]', '\"Unknown\"', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        let before: (i64, String) = conn
            .query_row(
                "SELECT actual_duration_secs, recorded_at FROM receipts",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        apply_all(&mut conn).unwrap();
        assert!(has_index(&conn));
        let after: (i64, String) = conn
            .query_row(
                "SELECT actual_duration_secs, recorded_at FROM receipts",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn migration_30_indexes_receipts_by_repo_key_and_leaves_rows_unchanged() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply_all(&mut conn).unwrap();
        assert!(applied_versions(&conn).contains(&30));

        conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        for (i, repo) in ["repo-a", "repo-b", "repo-a"].iter().enumerate() {
            conn.execute(
                "INSERT INTO receipts (task_id, plan_id, contract_revision, actual_duration_secs,
                                        actual_usage_json, outcome_json, recorded_at,
                                        task_features_json)
                 VALUES (?1, ?2, 1, 7, '[]', '\"Unknown\"', ?3, ?4)",
                rusqlite::params![
                    format!("t{i}"),
                    format!("p{i}"),
                    format!("2026-01-01T00:0{i}:00Z"),
                    format!("{{\"repo_key\":\"{repo}\"}}"),
                ],
            )
            .unwrap();
        }
        // A receipt with no features indexes as NULL and matches no repository.
        conn.execute(
            "INSERT INTO receipts (task_id, plan_id, contract_revision, actual_duration_secs,
                                    actual_usage_json, outcome_json, recorded_at)
             VALUES ('t9', 'p9', 1, 7, '[]', '\"Unknown\"', '2026-01-01T00:09:00Z')",
            [],
        )
        .unwrap();

        let plan: String = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT rowid FROM receipts
                 WHERE CASE WHEN json_valid(task_features_json) THEN json_extract(task_features_json, '$.repo_key') END = ?1
                 ORDER BY recorded_at DESC, rowid DESC LIMIT ?2",
            )
            .unwrap()
            .query_map(rusqlite::params!["repo-a", 10], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join(" / ");
        assert!(
            plan.contains("idx_receipts_repo_recorded_at"),
            "plan: {plan}"
        );
        assert!(!plan.contains("TEMP B-TREE"), "plan: {plan}");

        let repo_a: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM receipts
                 WHERE CASE WHEN json_valid(task_features_json) THEN json_extract(task_features_json, '$.repo_key') END = 'repo-a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(repo_a, 2);
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM receipts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, 4, "no row added or removed");
        apply_all(&mut conn).unwrap();
    }

    #[test]
    fn migration_30_survives_receipts_with_empty_or_malformed_features_json() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply_known_through(&mut conn, 29);
        conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        // Before the index exists: an empty string (a real ledger once held one), garbage,
        // truncated JSON and a JSON scalar, none of which `json_extract` accepts or reads a key from.
        for (i, features) in ["", "not json", "{\"repo_key\":", "7"].iter().enumerate() {
            conn.execute(
                "INSERT INTO receipts (task_id, plan_id, contract_revision, actual_duration_secs,
                                        actual_usage_json, outcome_json, recorded_at,
                                        task_features_json)
                 VALUES (?1, ?2, 1, 7, '[]', '\"Unknown\"', '2026-01-01T00:00:00Z', ?3)",
                rusqlite::params![format!("t{i}"), format!("p{i}"), features],
            )
            .unwrap();
        }

        // Applying 30 must succeed, not abort the migration (and with it the daemon's startup).
        apply_all(&mut conn).unwrap();
        assert!(applied_versions(&conn).contains(&30));

        // A later write of a malformed value must still succeed: the index expression runs on INSERT.
        conn.execute(
            "INSERT INTO receipts (task_id, plan_id, contract_revision, actual_duration_secs,
                                    actual_usage_json, outcome_json, recorded_at, task_features_json)
             VALUES ('t9', 'p9', 1, 7, '[]', '\"Unknown\"', '2026-01-01T00:00:01Z', '')",
            [],
        )
        .unwrap();

        // None of them matches any repository, and a valid row still does.
        conn.execute(
            "INSERT INTO receipts (task_id, plan_id, contract_revision, actual_duration_secs,
                                    actual_usage_json, outcome_json, recorded_at, task_features_json)
             VALUES ('ta', 'pa', 1, 7, '[]', '\"Unknown\"', '2026-01-01T00:00:02Z',
                     '{\"repo_key\":\"repo-a\"}')",
            [],
        )
        .unwrap();
        let matches: i64 = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM receipts WHERE {} = 'repo-a'",
                    REPO_KEY_EXPR
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(matches, 1);
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM receipts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, 6, "no row added or removed by the migration");
    }
}
