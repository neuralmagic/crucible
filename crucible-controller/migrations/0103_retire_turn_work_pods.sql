-- 0103_retire_turn_work_pods.sql — only run pods are dispatched; close any open turn row so the
-- failed-pod retention sweep deletes its pod.
UPDATE work_pods
   SET state = 'failed',
       error = COALESCE(error, 'retired: agent turns are no longer collected'),
       terminal_at = COALESCE(terminal_at, to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"')),
       updated_at = to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"')
 WHERE kind <> 'run' AND state IN ('queued', 'running');
