SELECT op_id, kind, scope_kind, scope_id, workspace, sandbox, machine, project, branch,
       owner_runtime, owner_boot, state, uncertain, phase,
       evidence
FROM gc_intent
WHERE state <> 'done'
  AND sandbox = $1
  AND (machine = $2 OR machine IS NULL);
