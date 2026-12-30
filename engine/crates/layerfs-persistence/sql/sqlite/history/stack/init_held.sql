-- An Init's reads of the project it creates, with its own label: one row
-- whether or not the project exists. The first cell is 1 while the label is
-- live and 0 once it is not; the other five are `by_id.sql`'s columns, empty
-- when no visible stack has the identity. `$1` is the label's operation id,
-- `$2` the project.
SELECT CASE WHEN EXISTS (
           SELECT 1 FROM gc_intent g
           WHERE g.op_id = $1 AND g.state = 'live' AND NOT g.uncertain
             AND g.kind = 'init' AND g.scope_kind = 'project' AND g.scope_id = $2
       ) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END,
       layer_stack_id, name, scope_id, profile_id, head_layer_id
FROM (SELECT 1)
LEFT JOIN layer_stack
       ON layer_stack_id = $2
      AND NOT EXISTS (SELECT 1 FROM layer_stack_retired r
                      WHERE r.layer_stack_id = layer_stack.layer_stack_id);
