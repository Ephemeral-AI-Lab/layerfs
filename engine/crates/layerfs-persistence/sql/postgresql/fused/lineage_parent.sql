WITH parent AS (
  SELECT l.run, l.depth + 1 AS depth, l.newest
    FROM {s}.commit_lineage l
   WHERE l.commit_id = $2::bytea
     AND 1/(current_setting('layerfs.attempt',true) IS NOT DISTINCT FROM $3::text)::int = 1
),
try_continue AS (
  INSERT INTO {s}.commit_lineage (commit_id, run, depth, newest, merged)
  SELECT $1::bytea, p.run, p.depth, p.newest, NULL::bytea
    FROM parent p
   WHERE NOT EXISTS (SELECT 1 FROM {s}.commit_lineage x WHERE x.run = p.run AND x.depth = p.depth)
  ON CONFLICT (run, depth) DO NOTHING
  RETURNING 1
),
fallback_new_run AS (
  INSERT INTO {s}.commit_lineage (commit_id, run, depth, newest, merged)
  SELECT $1::bytea, $1::bytea, p.depth, p.newest, NULL::bytea
    FROM parent p
   WHERE NOT EXISTS (SELECT 1 FROM try_continue)
  RETURNING 1
)
SELECT 1/(((SELECT count(*) FROM try_continue) + (SELECT count(*) FROM fallback_new_run)) = 1)::int
