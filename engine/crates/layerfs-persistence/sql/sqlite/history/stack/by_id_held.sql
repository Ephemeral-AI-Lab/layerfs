-- `layerstack_stack_by_id` with a removal's own label at project scope: the
-- row's first cell is 1 while that label is live and 0 once it is not.
-- `$1` is the label's operation id, `$2` the project.
SELECT CASE WHEN EXISTS (
           SELECT 1 FROM gc_intent g
           WHERE g.op_id = $1 AND g.state = 'live' AND NOT g.uncertain
             AND g.kind = 'removal' AND g.scope_kind = 'project' AND g.scope_id = $2
       ) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END,
       layer_stack_id, name, scope_id, profile_id, head_layer_id
FROM layer_stack
WHERE layer_stack_id = $2
  AND NOT EXISTS (SELECT 1 FROM layer_stack_retired r
                  WHERE r.layer_stack_id = layer_stack.layer_stack_id);
