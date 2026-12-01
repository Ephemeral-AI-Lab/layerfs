-- Gives back one level of each of $1 (shared where $2 says so) in one
-- statement, guarded by the session's expected backend $3 (spec §5.2 item 34,
-- #813): on another backend (a transaction-pooling proxy), `released` is FALSE
-- and pg_advisory_unlock is never called, so another service's keys are never
-- released. It reads no table and runs whatever the Store's generation: keys
-- are only given back.
WITH g AS MATERIALIZED (
    SELECT ($3::bigint = 0 OR pg_backend_pid() = $3::bigint) AS same
)
SELECT CASE
           WHEN NOT g.same THEN FALSE
           WHEN k.shared THEN pg_advisory_unlock_shared(k.key)
           ELSE pg_advisory_unlock(k.key)
       END AS released,
       pg_backend_pid()::bigint AS pid
  FROM g CROSS JOIN unnest($1::bigint[], $2::boolean[]) AS k(key, shared);
