ALTER TABLE call_target_runs
    ADD COLUMN cancel_attempts INTEGER NOT NULL DEFAULT 0 CHECK (cancel_attempts >= 0);
