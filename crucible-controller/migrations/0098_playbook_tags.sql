ALTER TABLE playbooks ADD COLUMN tags TEXT[] NOT NULL DEFAULT '{}'
    CHECK (cardinality(tags) <= 20 AND array_position(tags, NULL) IS NULL);
ALTER TABLE playbook_drafts ADD COLUMN tags TEXT[] NOT NULL DEFAULT '{}'
    CHECK (cardinality(tags) <= 20 AND array_position(tags, NULL) IS NULL);
