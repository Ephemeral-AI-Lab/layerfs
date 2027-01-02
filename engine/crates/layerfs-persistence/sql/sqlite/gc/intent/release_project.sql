-- A delayed worker must not release the next use of a pending receipt.
DELETE FROM gc_intent
 WHERE op_id = $1 AND COALESCE(generation, 0) = $2
   AND kind = 'removal' AND scope_kind = 'project'
   AND state = 'live' AND NOT uncertain
RETURNING op_id;
