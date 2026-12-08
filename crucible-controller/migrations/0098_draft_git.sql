-- 0098_draft_git.sql — git objects, refs, and compiled commits for playbook drafts. Additive:
-- existing linear playbook_draft_versions rows stay intact and are lazily backfilled into git
-- commits on first git access or save.

CREATE TABLE draft_git_objects (
    draft_id   TEXT  NOT NULL REFERENCES playbook_drafts(id) ON DELETE CASCADE ON UPDATE CASCADE,
    oid        TEXT  NOT NULL CHECK (oid ~ '^[0-9a-f]{40}$'),
    kind       TEXT  NOT NULL CHECK (kind IN ('commit', 'tree', 'blob', 'tag')),
    content    BYTEA NOT NULL,
    created_at TEXT  NOT NULL,
    PRIMARY KEY (draft_id, oid)
);

CREATE TABLE draft_refs (
    draft_id   TEXT NOT NULL REFERENCES playbook_drafts(id) ON DELETE CASCADE ON UPDATE CASCADE,
    ref_name   TEXT NOT NULL,
    commit_oid TEXT NOT NULL,
    updated_by TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (draft_id, ref_name),
    FOREIGN KEY (draft_id, commit_oid)
        REFERENCES draft_git_objects(draft_id, oid) ON DELETE CASCADE ON UPDATE CASCADE
);
CREATE INDEX draft_refs_commit ON draft_refs (draft_id, commit_oid);

CREATE TABLE draft_commits (
    draft_id            TEXT  NOT NULL REFERENCES playbook_drafts(id) ON DELETE CASCADE ON UPDATE CASCADE,
    commit_oid          TEXT  NOT NULL,
    tree_digest         TEXT  NOT NULL REFERENCES pack_trees(digest),
    parent_oids         JSONB NOT NULL DEFAULT '[]'::jsonb,
    message             TEXT  NOT NULL DEFAULT '',
    author              TEXT,
    params_schema       JSONB,
    schema_digest       TEXT,
    graph               JSONB,
    diagnostics         JSONB NOT NULL,
    agent_backend       TEXT,
    agent_sandbox_image TEXT,
    agent_requirements  JSONB,
    core_rev            TEXT  NOT NULL,
    created_at          TEXT  NOT NULL,
    PRIMARY KEY (draft_id, commit_oid),
    FOREIGN KEY (draft_id, commit_oid)
        REFERENCES draft_git_objects(draft_id, oid) ON DELETE CASCADE ON UPDATE CASCADE
);
CREATE INDEX draft_commits_tree ON draft_commits (tree_digest);

ALTER TABLE playbook_draft_versions
    ADD COLUMN commit_oid TEXT;

ALTER TABLE playbook_launches
    ADD COLUMN draft_ref  TEXT,
    ADD COLUMN commit_oid TEXT;

ALTER TABLE playbook_standing_launches
    ADD COLUMN draft_ref TEXT;
