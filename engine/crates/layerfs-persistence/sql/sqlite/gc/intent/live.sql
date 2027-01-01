-- A writer's own label, by its operation id: one row while it is live.
SELECT op_id FROM gc_intent WHERE op_id = $1 AND state = 'live' AND NOT uncertain;
