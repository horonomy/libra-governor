-- Persisted sync receipt context for late outcome attestation (HORO-2904,
-- ADR-0028 D6).
--
-- A task's sync record carries facts the ledger cannot re-derive later: the
-- guarantee label of the enforcement mode that was running at receipt time and
-- the automatic-replan budget in force. They were passed in at receipt time
-- and never stored, and acknowledged outbox rows are deleted, so a later
-- authoritative outcome attestation had nothing to rebuild the record from.
-- Store them with the task's latest enqueued revision, together with the
-- outcome class that revision carried, so the attestation transaction can
-- tell whether the resolved outcome changed.
--
-- Additive and forward-only. Rows enqueued before this migration keep
-- `context_recorded = 0`: their context is unknown and is never guessed, so a
-- late attestation for such a task queues nothing and is counted as a lost
-- record instead.
--
-- `context_recorded` separates "recorded, replan budget unknown" (1 with a
-- NULL `max_auto_replans`) from "never recorded" (0).
ALTER TABLE sync_task_revisions ADD COLUMN guarantee TEXT;
ALTER TABLE sync_task_revisions ADD COLUMN max_auto_replans INTEGER
    CHECK (max_auto_replans IS NULL OR max_auto_replans >= 0);
ALTER TABLE sync_task_revisions ADD COLUMN context_recorded INTEGER NOT NULL DEFAULT 0
    CHECK (context_recorded IN (0, 1));
ALTER TABLE sync_task_revisions ADD COLUMN outcome_class TEXT;
