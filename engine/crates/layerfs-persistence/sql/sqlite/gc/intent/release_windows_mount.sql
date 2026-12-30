-- A native Windows controller captured a particular successful offer.
-- Recheck the full live, unplaced registration at the mutation itself.
DELETE FROM gc_intent
WHERE op_id = $1
  AND owner_runtime = $2
  AND owner_boot = $3
  AND kind = 'mount'
  AND scope_kind = 'branch'
  AND scope_id = $4
  AND workspace = $5
  AND project = $6
  AND branch = $7
  AND state = 'live'
  AND uncertain = 0
  AND phase IS NULL
  AND sandbox IS NULL
  AND machine IS NULL
  AND evidence IS NULL
  AND generation IS NULL
  AND artifact IS NULL
  AND high_water IS NULL
RETURNING op_id;
