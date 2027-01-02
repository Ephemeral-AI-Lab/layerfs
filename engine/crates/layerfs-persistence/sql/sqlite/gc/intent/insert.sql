-- A retry reuses the operation id. It must also replace the ownership,
-- placement and place-token evidence of its predecessor: a row that kept a
-- dead process's owner token would let a concurrent GC call settle the
-- retried, live operation as dead instead of reporting it `Busy` (§5.1).
-- An admission retry may refresh a live owner, never revive a legacy row.
INSERT INTO gc_intent (op_id, kind, scope_kind, scope_id, workspace, sandbox, machine, project, branch, owner_runtime, owner_boot, state, generation, uncertain, phase, evidence, updated_ms, artifact, high_water)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, FALSE, $14, $15, $16, $17, NULL)
ON CONFLICT(op_id) DO UPDATE SET
    state = excluded.state,
    generation = excluded.generation,
    artifact = excluded.artifact,
    uncertain = excluded.uncertain,
    phase = excluded.phase,
    workspace = excluded.workspace,
    sandbox = excluded.sandbox,
    machine = excluded.machine,
    owner_runtime = excluded.owner_runtime,
    owner_boot = excluded.owner_boot,
    evidence = excluded.evidence,
    updated_ms = excluded.updated_ms
WHERE gc_intent.state = 'live' AND NOT gc_intent.uncertain
RETURNING op_id;
