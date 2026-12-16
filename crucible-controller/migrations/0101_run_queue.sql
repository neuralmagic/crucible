-- `max_queue` bounds how long a playbook run may wait for Kueue to admit its workloads; NULL
-- waits for as long as it takes. It is in the engine's duration grammar, like `max_time`.
ALTER TABLE playbook_launches ADD COLUMN max_queue TEXT;
ALTER TABLE playbook_standing_launches ADD COLUMN max_queue TEXT;

-- The wall time a run spent with at least one workload waiting for admission, counted up to
-- `counted_until`. `waiting` says whether one still was then.
CREATE TABLE run_queue (
    run_id        TEXT PRIMARY KEY REFERENCES runs(run_id) ON DELETE CASCADE,
    queued_secs   BIGINT  NOT NULL DEFAULT 0 CHECK (queued_secs >= 0),
    counted_until TEXT    NOT NULL,
    waiting       BOOLEAN NOT NULL DEFAULT false
);
