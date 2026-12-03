-- Opt-in metadata-sync outbox (HORO-2902, ADR-0028 D6/D9). Additive and
-- forward-only: no existing table is touched and no admission query reads
-- these tables.
--
-- `sync_state` is a single row. The default `not_enrolled` writes nothing
-- anywhere: the outbox row is written only in state `active` (enrolled AND
-- operator-approved), in the same transaction that records the task's
-- receipt. No row is ever back-filled.
--
-- `salt` is the installation-local random HMAC key for opaque ids and the
-- policy fingerprint. It never leaves the installation and is never part of
-- a record. The transport credential is NOT stored here (a 0600 file).
--
-- `gap_count`/`gap_since` are the per-batch sync_gap delta: records lost
-- since the previous acknowledged batch (overflow, rows not queued while
-- paused, dead-lettered rows). The delivery columns (batch lease, retry and
-- counters) are used by the sync tick; they live here so the delivery lane
-- needs no second schema bump.
CREATE TABLE sync_state (
    singleton             INTEGER PRIMARY KEY CHECK (singleton = 1),
    state                 TEXT NOT NULL CHECK (state IN (
        'not_enrolled', 'enrolled_unapproved', 'active', 'disabled',
        'paused_by_operator', 'paused_schema_change', 'paused_delivery')),
    pause_reason          TEXT,
    installation_id       TEXT,
    salt                  BLOB,
    endpoint              TEXT,
    allow_private_network INTEGER NOT NULL DEFAULT 0 CHECK (allow_private_network IN (0, 1)),
    approved_digest       TEXT,
    pool_opaque_id        TEXT,
    policy_fingerprint    TEXT,
    member_alias          TEXT,
    pricing_version       TEXT,
    gap_count             INTEGER NOT NULL DEFAULT 0 CHECK (gap_count >= 0),
    gap_since             TEXT,
    consecutive_failures  INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    next_retry_at         TEXT,
    last_ack_at           TEXT,
    batch_conflict_count  INTEGER NOT NULL DEFAULT 0 CHECK (batch_conflict_count >= 0),
    record_conflict_count INTEGER NOT NULL DEFAULT 0 CHECK (record_conflict_count >= 0),
    duplicate_acked_count INTEGER NOT NULL DEFAULT 0 CHECK (duplicate_acked_count >= 0),
    updated_at            TEXT NOT NULL
);

-- Constant timestamp: two openings of the same schema must dump identically.
INSERT INTO sync_state (singleton, state, updated_at) VALUES (1, 'not_enrolled', '1970-01-01T00:00:00Z');

-- Per local task: the highest revision enqueued (monotonic, starts at 1) and
-- the digest of the last enqueued facts, so re-recording identical facts does
-- not create a new revision.
CREATE TABLE sync_task_revisions (
    local_task_id TEXT PRIMARY KEY,
    revision      INTEGER NOT NULL CHECK (revision >= 1),
    facts_digest  TEXT NOT NULL
);

-- One serialized record per row. `payload` is the exact canonical JSON that
-- is sent, fixed at enqueue time so a retry is byte-identical, and
-- `field_set_digest` is the digest it was serialized under (a row under an
-- old digest is never sent under a different one). `batch_id` and
-- `batch_records_digest` are persisted before a send so a retry replays the
-- same batch.
CREATE TABLE sync_outbox (
    seq                  INTEGER PRIMARY KEY AUTOINCREMENT,
    record_id            TEXT NOT NULL UNIQUE,
    local_task_id        TEXT NOT NULL,
    revision             INTEGER NOT NULL CHECK (revision >= 1),
    field_set_digest     TEXT NOT NULL,
    payload              TEXT NOT NULL,
    enqueued_at          TEXT NOT NULL,
    batch_id             TEXT,
    batch_records_digest TEXT,
    attempts             INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0)
);
CREATE INDEX sync_outbox_batch ON sync_outbox (batch_id);

-- Rows that will never be retried unchanged: server `rejected`/`conflict`
-- records and rows serialized under a superseded digest. Metadata only; the
-- reason is the server's code or `schema_changed`.
CREATE TABLE sync_dead_letter (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    record_id     TEXT NOT NULL,
    local_task_id TEXT NOT NULL,
    revision      INTEGER NOT NULL,
    reason        TEXT NOT NULL,
    dead_at       TEXT NOT NULL,
    payload       TEXT NOT NULL
);
