-- Index for reading the newest receipts of one repository (HORO-3169).
--
-- The estimator's three narrowest ladder tiers (repo + topology + model, repo +
-- topology, repo) match only receipts of the task's own repository. A single
-- global window of the newest receipts starves a repository that has not been
-- used recently, which weakened its estimate and confidence on replayed real
-- data. The bounded estimation read therefore also takes the newest receipts of
-- the current repository, and this index serves that read without scanning.
--
-- An expression index on the repo key stored inside `task_features_json`: no
-- column is added and no row is read, changed or removed. The expression is
-- guarded with `json_valid`: `json_extract` raises on malformed JSON, and an
-- index expression is evaluated on every INSERT as well as when the index is
-- built, so one empty or corrupt value (a real ledger once held an empty string
-- here, see `parse_task_features`) would otherwise fail this migration and every
-- later receipt write. Such a row indexes as NULL and matches no repository.
-- The estimation read uses the identical expression so SQLite selects the index.
CREATE INDEX IF NOT EXISTS idx_receipts_repo_recorded_at
    ON receipts (
        CASE WHEN json_valid(task_features_json) THEN json_extract(task_features_json, '$.repo_key') END,
        recorded_at
    );
