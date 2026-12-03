DELETE FROM gc_intent
WHERE op_id = $1
  AND owner_runtime IS NOT DISTINCT FROM $2
  AND owner_boot IS NOT DISTINCT FROM $3
  AND evidence IS NOT DISTINCT FROM $4
  AND updated_ms IS NOT DISTINCT FROM $5
  AND state <> 'done'
  AND NOT uncertain
RETURNING op_id;
