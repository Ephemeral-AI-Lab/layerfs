DELETE FROM gc_intent
WHERE op_id = $1
  AND owner_runtime IS $2
  AND owner_boot IS $3
  AND evidence IS $4
  AND state <> 'done'
  AND uncertain = 0
RETURNING op_id;
