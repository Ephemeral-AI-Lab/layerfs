-- `branch_branch_by_id` with a removal's own label at Branch scope: the
-- row's first cell is 1 while that label is live and 0 once it is not.
-- `$1` is the label's operation id, `$2` the Branch.
SELECT CASE WHEN EXISTS (
           SELECT 1 FROM gc_intent g
           WHERE g.op_id = $1 AND g.state = 'live' AND NOT g.uncertain
             AND g.kind = 'removal' AND g.scope_kind = 'branch' AND g.scope_id = $2
       ) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END,
       branch_id, layer_stack_id, name, base_layer_id, head_commit_id, forked_from_id
FROM branch
WHERE branch_id = $2
  AND NOT EXISTS (SELECT 1 FROM branch_retired r WHERE r.branch_id = branch.branch_id)
  AND NOT EXISTS (SELECT 1 FROM layer_stack_retired s
                  WHERE s.layer_stack_id = branch.layer_stack_id);
