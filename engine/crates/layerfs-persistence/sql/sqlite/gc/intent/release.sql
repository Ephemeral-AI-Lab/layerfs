-- Historical audit rows survive both owner release and operator repair.
DELETE FROM gc_intent WHERE op_id = $1 AND state <> 'done' RETURNING op_id;
