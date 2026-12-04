-- The sync_gap delta reported with the open lease (HORO-2912).
--
-- The control plane replays a stored response for a repeated `batch_id` and
-- keeps the FIRST `sync_gap` (docs/adr/0003: a changed `sync_gap` alone still
-- replays). So the delta sent with a lease is fixed when the lease is created
-- and stored here: a retry resends exactly this value and the ack subtracts
-- exactly this value. Losses that happen while the batch is in flight stay in
-- `gap_count` and are reported on the next fresh batch.
--
-- NULL when no lease is open. One lease at a time, so one pair on the single
-- `sync_state` row. Additive; no existing row changes.
ALTER TABLE sync_state ADD COLUMN lease_gap_count INTEGER
    CHECK (lease_gap_count IS NULL OR lease_gap_count >= 0);
ALTER TABLE sync_state ADD COLUMN lease_gap_since TEXT;
