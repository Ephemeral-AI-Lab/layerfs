-- `commit_snapshot_epoch` with the writer's mount label: the row's last cell
-- is 1 while that label is live and 0 once it is not. `$1` is the label's
-- operation id, `$2` the Branch (by its primary key in `gc_intent`).
SELECT b.branch_id, b.layer_stack_id, b.name, b.base_layer_id, b.head_commit_id, b.forked_from_id,
       s.layer_stack_id, s.name, s.scope_id, s.profile_id, s.head_layer_id,
       l.root_id,
       c.commit_id, c.layer_stack_id, c.root_id, c.parent_commit_id, c.base_layer_id,
       c.second_parent_id, c.branch_id, c.via, c.message, c.merged_from_id, c.created_ms,
       c.logical, c.new_canonical, c.new_stored, c.new_metadata, c.lww, c.displaced_id,
       c.attempt, c.caller,
       (SELECT p.epoch FROM project_epoch p WHERE p.layer_stack_id = b.layer_stack_id),
       CASE WHEN EXISTS (
           SELECT 1 FROM gc_intent g
           WHERE g.op_id = $1 AND g.state = 'live' AND NOT g.uncertain
             AND g.kind = 'mount' AND g.scope_kind = 'branch' AND g.scope_id = $2
       ) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END
FROM branch b
LEFT JOIN layer_stack s ON s.layer_stack_id = b.layer_stack_id
LEFT JOIN layer l ON l.layer_id = b.base_layer_id
LEFT JOIN "commit" c ON c.commit_id = b.head_commit_id
WHERE b.branch_id = $2
  AND NOT EXISTS (SELECT 1 FROM branch_retired r WHERE r.branch_id = b.branch_id)
  AND NOT EXISTS (SELECT 1 FROM layer_stack_retired d WHERE d.layer_stack_id = b.layer_stack_id);
