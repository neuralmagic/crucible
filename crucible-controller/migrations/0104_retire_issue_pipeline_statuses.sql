-- 0104_retire_issue_pipeline_statuses.sql — launches only move through new, running, parked and
-- done; close any issue row left in a retired status and drop a retired restore target.
UPDATE issues
   SET status = 'done',
       updated_at = to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"')
 WHERE status IN ('scoped', 'awaiting-approval', 'building', 'pr-open');

UPDATE issues
   SET pre_park_status = NULL
 WHERE pre_park_status IN ('scoped', 'awaiting-approval', 'building', 'pr-open');
