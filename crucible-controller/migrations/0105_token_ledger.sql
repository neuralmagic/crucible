CREATE TABLE token_ledger (
    id                 BIGSERIAL PRIMARY KEY,
    ts                 TEXT NOT NULL,
    run_id             TEXT NOT NULL,
    harness            TEXT NOT NULL,
    model              TEXT NOT NULL,
    input_tokens       BIGINT NOT NULL DEFAULT 0,
    output_tokens      BIGINT NOT NULL DEFAULT 0,
    cache_read_tokens  BIGINT NOT NULL DEFAULT 0,
    cache_write_tokens BIGINT NOT NULL DEFAULT 0,
    UNIQUE (run_id, harness, model)
);

CREATE INDEX idx_token_ledger_ts ON token_ledger (ts);
CREATE INDEX idx_token_ledger_model ON token_ledger (model);
