WITH locked AS (
    SELECT id, logical FROM store_totals ORDER BY id FOR UPDATE
),
tot AS (
    SELECT COALESCE(SUM(logical), 0)::bigint AS l FROM locked
),
delta AS (
    SELECT COALESCE((SELECT SUM(l.logical) FROM layer l
                      WHERE l.layer_stack_id = $1
                        AND NOT EXISTS (SELECT 1 FROM kept_node k
                                         WHERE k.kind = 'layer' AND k.node_id = l.layer_id)), 0)::bigint
         + COALESCE((SELECT SUM(c.logical) FROM "commit" c
                      WHERE c.layer_stack_id = $1
                        AND NOT EXISTS (SELECT 1 FROM kept_node k
                                         WHERE k.kind = 'commit' AND k.node_id = c.commit_id)), 0)::bigint AS d
)
UPDATE store_totals
   SET logical = CASE WHEN id = 1 THEN tot.l - delta.d ELSE 0 END
  FROM tot, delta;
