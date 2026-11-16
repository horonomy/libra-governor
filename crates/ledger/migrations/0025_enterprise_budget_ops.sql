-- Journal of every request this installation sends to the enterprise budget
-- authority (HORO-2570, enterprise shared budget). Additive and forward-only:
-- no existing table or row is touched, and no admission query reads it, so
-- `settled_and_active_tx` arithmetic is unaffected by its presence.
--
-- `request_id` is the authority-facing idempotency id and the primary key.
-- `reservation_id` names the local `shared_pool_reservations` row the op is
-- about. It is deliberately NOT a declared foreign key: a retention prune
-- deletes ended reservations and must never be blocked by (or cascade into)
-- the journal of what was mirrored to the authority.
--
-- `state`: `pending` (intent journalled, outcome unknown), `in_doubt`
-- (outcome unknown after a crash or timeout; resolved by a later lookup),
-- `acked`, `rejected`, `resolved` (an in-doubt op settled by lookup).
CREATE TABLE IF NOT EXISTS enterprise_budget_ops (
    request_id      TEXT PRIMARY KEY,
    installation_id TEXT NOT NULL,
    op              TEXT NOT NULL CHECK (op IN ('reserve', 'settle', 'release', 'charge')),
    reservation_id  TEXT,
    amount          INTEGER NOT NULL CHECK (amount >= 0),
    state           TEXT NOT NULL CHECK (state IN ('pending', 'in_doubt', 'acked', 'rejected', 'resolved')),
    attempts        INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_attempt_at TEXT,
    last_error_code TEXT,
    authority_version INTEGER,
    -- Settle ops only: the per-hold sequence the authority applies a settle
    -- by (1, 2, 3, ...). The next value is allocated inside the journalling
    -- transaction as MAX(seq) + 1 for the hold; the unique index below makes
    -- a duplicate allocation impossible.
    seq             INTEGER CHECK (seq IS NULL OR seq >= 1),
    -- `local_expiry` marks the settle of an expired hold that a later record
    -- superseded; NULL for every other op.
    basis           TEXT,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);

-- Backlog and recovery scans: ops still owed work, by state.
CREATE INDEX IF NOT EXISTS idx_enterprise_budget_ops_state
    ON enterprise_budget_ops (installation_id, state, next_attempt_at);
-- "Which ops exist for this hold / charge row" (reserve ack check, mirror
-- dedup). A hold has at most one op per kind.
CREATE INDEX IF NOT EXISTS idx_enterprise_budget_ops_reservation
    ON enterprise_budget_ops (reservation_id, op);

CREATE UNIQUE INDEX IF NOT EXISTS idx_enterprise_budget_ops_settle_seq
    ON enterprise_budget_ops (reservation_id, seq) WHERE seq IS NOT NULL;

-- Per-installation cursor for tagging post-hoc charge rows. `enabled = 1`
-- means enterprise mode is in force; `scanned_through` is the instant up to
-- which charge rows were already considered. Charge rows created while it
-- was off are never tagged, and rows created while it was on are tagged
-- before it can be switched off, so a disable/re-enable cycle neither
-- back-charges history nor drops an unmirrored charge.
CREATE TABLE IF NOT EXISTS enterprise_charge_scan (
    installation_id TEXT PRIMARY KEY,
    enabled         INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    scanned_through TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);
