-- A writer's own label, by operation and registration: one row while it is live.
SELECT op_id FROM gc_intent WHERE op_id = $1 AND COALESCE(generation, 0) = $2 AND state = 'live' AND NOT uncertain;
