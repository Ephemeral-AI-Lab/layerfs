-- BEGIN IMMEDIATE holds the writer while the operator rechecks this row.
SELECT op_id, kind, scope_kind, scope_id, workspace, sandbox, machine, project, branch,
       owner_runtime, owner_boot, state, uncertain, phase, evidence, updated_ms, generation
FROM gc_intent
WHERE op_id = $1 AND state <> 'done';
