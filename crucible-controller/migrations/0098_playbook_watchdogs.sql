-- 0098_playbook_watchdogs.sql — the development watchdog: a draft launch the controller keeps
-- relaunching until the playbook passes or a cap stops it. The row is the authorization (it
-- inherits the armed launch's params, ceilings, owner and group snapshot) and the loop's state;
-- each relaunch mints an ordinary draft launch row, so a watchdog run is a run downstream.
CREATE TABLE playbook_watchdogs (
    -- `wd_<uuidv7>`, URL-safe and sortable by arm time.
    id               TEXT PRIMARY KEY,
    draft_id         TEXT NOT NULL REFERENCES playbook_drafts(id) ON DELETE CASCADE,
    -- The launch that armed the watchdog. Later attempts mint their own launch rows.
    origin_key       TEXT NOT NULL,
    -- The owner and groups the relaunches run under, copied from the armed launch so the loop
    -- never resolves a live session. `created_by` is whose identity a repair save records.
    owner            TEXT,
    created_by       TEXT,
    launcher_groups  JSONB NOT NULL DEFAULT '[]'::jsonb,
    -- watching: waiting on the current run; authoring: a repair turn holds the lease.
    -- passed/exhausted/stopped/failed are terminal.
    state            TEXT NOT NULL,
    max_attempts     BIGINT NOT NULL,
    attempts         BIGINT NOT NULL DEFAULT 0,
    max_cost         DOUBLE PRECISION NOT NULL,
    -- Actual spend: relaunch runs as the ledger books them, plus repair-turn cost.
    spent_usd        DOUBLE PRECISION NOT NULL DEFAULT 0,
    -- The loop's wall-clock budget and the instant it stops.
    max_time         TEXT NOT NULL,
    deadline_at      TEXT NOT NULL,
    -- The launch the sweep is watching, and the run it dispatched once known.
    current_launch_key TEXT,
    current_run_id   TEXT,
    -- The draft version the armed launch froze; every repair extends the newest save.
    base_version     BIGINT,
    produced_version BIGINT,
    stop_requested   BOOLEAN NOT NULL DEFAULT FALSE,
    stop_reason      TEXT,
    -- The armed launch's dispatch pin, replayed onto every relaunch.
    provider         TEXT,
    model            TEXT,
    dispatch_target  TEXT,
    -- The last terminal run's status and the failed-task brief, for the UI and the next prompt.
    last_outcome     TEXT,
    last_failure     JSONB,
    next_check_at    TEXT NOT NULL,
    -- A repair turn's lease: a crashed sweep's claim expires and the row is looked at again.
    lease_until      TEXT,
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL
);
CREATE INDEX playbook_watchdogs_due ON playbook_watchdogs (state, next_check_at);
-- One loop per draft: a second armed launch of the same draft would race the first for saves.
CREATE UNIQUE INDEX playbook_watchdogs_one_active
    ON playbook_watchdogs (draft_id)
    WHERE state IN ('watching', 'authoring');

CREATE TABLE playbook_watchdog_attempts (
    watchdog_id         TEXT NOT NULL REFERENCES playbook_watchdogs(id) ON DELETE CASCADE,
    attempt             BIGINT NOT NULL,
    launch_key          TEXT,
    run_id              TEXT,
    run_status          TEXT,
    run_cost_usd        DOUBLE PRECISION,
    base_version        BIGINT,
    saved_version       BIGINT,
    -- passed/relaunched/infrastructure/author-failed/stopped/exhausted, for the timeline.
    outcome             TEXT NOT NULL,
    diagnosis           TEXT NOT NULL DEFAULT '',
    changed_files       JSONB NOT NULL DEFAULT '[]'::jsonb,
    failed_tasks        JSONB NOT NULL DEFAULT '[]'::jsonb,
    author_model        TEXT,
    author_cost_usd     DOUBLE PRECISION,
    compile_diagnostics JSONB NOT NULL DEFAULT '[]'::jsonb,
    started_at          TEXT NOT NULL,
    ended_at            TEXT,
    PRIMARY KEY (watchdog_id, attempt)
);
CREATE INDEX playbook_watchdog_attempts_order
    ON playbook_watchdog_attempts (watchdog_id, attempt);

-- The repair turn's narration, as the UI's activity panel reads it. Lines are capped by the
-- writer; a loop produces one per state change, so the table stays small beside the runs.
CREATE TABLE playbook_watchdog_events (
    seq         BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    watchdog_id TEXT NOT NULL REFERENCES playbook_watchdogs(id) ON DELETE CASCADE,
    at          TEXT NOT NULL,
    attempt     BIGINT,
    -- state/run/author/draft/error.
    kind        TEXT NOT NULL,
    line        TEXT NOT NULL
);
CREATE INDEX playbook_watchdog_events_order
    ON playbook_watchdog_events (watchdog_id, seq);
