-- One fixed-width BLOB of active operation IDs. No per-label bind limit
-- and no RETURNING that would materialize the discarded rows.
WITH RECURSIVE offsets(i) AS (
    SELECT 1 WHERE length($1) > 0
    UNION ALL SELECT i + 16 FROM offsets WHERE i + 16 <= length($1)
)
DELETE FROM gc_intent
 -- Old registrations write zero on refresh, even if they leave artifact
 -- unchanged. Only a stamped raw registration uses NULL with an r token.
 WHERE ((generation <> 0 AND artifact = ($2 || ':' || generation))
        OR (generation IS NULL AND artifact GLOB ($2 || ':r*')))
   AND state = 'live' AND NOT uncertain AND kind IN ('mount', 'init', 'merge')
   AND op_id NOT IN (SELECT substr($1, i, 16) FROM offsets);
