-- Clean Branch mount fast path on SQLite (#862): combines the live Branch
-- existence check (`branch_branch_by_id`), the scope-conflict scan
-- (`gc_intent_ops_branch`) and the insert (`gc_intent_insert`) into one
-- statement inside `BEGIN IMMEDIATE` (3 statements total instead of 5).
-- The Branch check carries #814 fix A's admission rule too: the Branch is
-- live, its stack is not retired, and the live `layer_stack` row exists, so
-- a fast-path admission refuses exactly what `validate_scope` refuses.
-- A merge or publish is no conflict: it holds GC away as a mount does, and
-- each publishes under a compare-and-set on its target head, so a mount of any
-- Branch, the target included, shares the project with it.
-- Returns zero rows whenever the Branch is missing/retired, any live operation
-- conflicts in scope, or `op_id` already exists (retry or retained `done`), so
-- the caller falls through inside the same transaction to settle dead intents
-- or return the exact refusal.
INSERT INTO gc_intent (
    op_id, kind, scope_kind, scope_id, workspace, sandbox, machine,
    project, branch, owner_runtime, owner_boot, state, uncertain, phase,
    generation, artifact, high_water, evidence, updated_ms
)
SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, ($13 <> 0), $14,
       NULL, NULL, NULL, $15, $16
 WHERE EXISTS (
           SELECT 1
             FROM branch
            WHERE branch_id = $4
              AND NOT EXISTS (SELECT 1 FROM branch_retired r WHERE r.branch_id = branch.branch_id)
              AND NOT EXISTS (SELECT 1 FROM layer_stack_retired s WHERE s.layer_stack_id = branch.layer_stack_id)
              AND EXISTS (SELECT 1 FROM layer_stack s WHERE s.layer_stack_id = branch.layer_stack_id)
       )
   AND NOT EXISTS (
           SELECT 1
             FROM gc_intent g
            WHERE g.state <> 'done'
              AND g.kind IN ('init', 'removal', 'compaction')
              AND (
                  g.scope_kind = 'store'
                  OR (g.scope_kind = 'project' AND g.scope_id = $17)
                  OR (g.scope_kind = 'branch' AND g.scope_id = $4)
              )
              AND g.op_id <> $1
       )
ON CONFLICT DO NOTHING
RETURNING op_id;
