-- 0099_watchdog_prompt.sql — the launcher's repair guidance for a watchdog. The repair turn reads
-- it as the launcher's instruction on every attempt; it is guidance, never a cap or an overridable
-- contract, and it is stored with the loop so the panel can show what it was given.
ALTER TABLE playbook_watchdogs ADD COLUMN prompt TEXT;
