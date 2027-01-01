SELECT op_id, kind, scope_kind, scope_id, workspace, sandbox, machine, project, branch,
       owner_runtime, owner_boot, state, uncertain, phase, evidence
FROM gc_intent
WHERE kind = 'mount' AND state <> 'done'
ORDER BY op_id
LIMIT $1;
