-- Match the captured registration, even for a raw (NULL generation) owner.
-- A reopened handle can close a raw label by ID. A previous writer can
-- explicitly retry its own inactive label but cannot close a peer's refresh.
DELETE FROM gc_intent
 WHERE op_id = $1 AND state <> 'done'
   AND (($2 <> 0 AND (generation = $2
                      OR (generation IS NULL AND artifact = ($3 || ':r' || $2))))
        OR ($2 = 0 AND ((artifact IS NULL AND ($3 IS NULL OR kind IN ('removal','compaction')))
                        OR (generation <> 0 AND artifact = ($3 || ':' || generation))
                        OR (generation IS NULL AND artifact GLOB ($3 || ':r*'))
                        OR ($3 IS NULL AND COALESCE(generation, 0) = 0))))
RETURNING op_id;
