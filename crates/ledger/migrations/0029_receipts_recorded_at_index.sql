-- Index for reading the newest receipts without a full-table sort (HORO-3169).
--
-- `receipts` has only its (task_id, plan_id) primary key, so ordering by
-- `recorded_at` meant scanning and sorting every receipt ever recorded on each
-- estimate. This index lets the bounded estimation-history read take the newest
-- N rows straight off the index. Additive and idempotent; no row is read,
-- changed or removed, so no receipt is lost or rewritten.
CREATE INDEX IF NOT EXISTS idx_receipts_recorded_at ON receipts (recorded_at);
