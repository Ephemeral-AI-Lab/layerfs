-- `gc_epoch_read` with the writer's project label (a merge, a publication
-- or an Init): the row's last cell is 1 while that label is live and 0 once
-- it is not. `$1` is the label's operation id, `$2` the project.
SELECT epoch,
       CASE WHEN EXISTS (
           SELECT 1 FROM gc_intent g
           WHERE g.op_id = $1 AND g.state = 'live' AND NOT g.uncertain
             AND g.kind = 'merge' AND g.scope_kind = 'project' AND g.scope_id = $2
       ) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END
FROM project_epoch
WHERE layer_stack_id = $2;
