WITH locked AS (
    SELECT id, logical FROM store_totals ORDER BY id FOR UPDATE
),
tot AS (
    SELECT COALESCE(SUM(logical), 0)::bigint AS l FROM locked
),
delta AS (
    SELECT COALESCE((SELECT SUM(logical) FROM layer WHERE layer_stack_id = $1), 0)::bigint
         + COALESCE((SELECT SUM(logical) FROM "commit" WHERE layer_stack_id = $1), 0)::bigint AS d
)
UPDATE store_totals
   SET logical = CASE WHEN id = 1 THEN tot.l - delta.d ELSE 0 END
  FROM tot, delta;
