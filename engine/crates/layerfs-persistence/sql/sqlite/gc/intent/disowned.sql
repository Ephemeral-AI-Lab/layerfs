-- Probe only the IDs the handle still tracks, at a growth boundary.
-- A peer close, refresh or dead-owner sweep can retire a row independently.
WITH RECURSIVE offsets(i) AS (
    SELECT 1 WHERE length($1) > 0
    UNION ALL SELECT i + 16 FROM offsets WHERE i + 16 <= length($1)
)
SELECT substr($1, i, 16) FROM offsets
 WHERE NOT EXISTS (
    SELECT 1 FROM gc_intent
     WHERE op_id = substr($1, i, 16) AND artifact GLOB ($2 || ':*')
       AND state <> 'done'
 );
