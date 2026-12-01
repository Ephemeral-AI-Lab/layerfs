-- The owner release's unlock (#768 step C, #813), sent in one message after the
-- release's DELETE (`gc_intent_release_owner`), each request in its own
-- Sync: $1 the op's session keys, $2 whether each was taken shared, $3 the
-- release attempt's token, $4 the backend this session's keys are held on (0
-- before its first lock/open). The keys are given back only when that DELETE
-- completed at the session's generation, which it records by setting
-- `layerfs.released` to the token, AND this statement runs on the session's
-- own backend: on another backend (a transaction-pooling proxy), `released` is
-- FALSE and pg_advisory_unlock is never called, so another service's live mount
-- keys on that backend are never released (#813). A stale or refused DELETE
-- records nothing, so no row is returned and the keys stay held.
WITH g AS MATERIALIZED (
    SELECT current_setting('layerfs.released', true) IS NOT DISTINCT FROM $3::text AS go,
           ($4::bigint = 0 OR pg_backend_pid() = $4::bigint) AS same
)
SELECT CASE
           WHEN NOT g.same THEN FALSE
           WHEN k.shared THEN pg_advisory_unlock_shared(k.key)
           ELSE pg_advisory_unlock(k.key)
       END AS released,
       pg_backend_pid()::bigint AS pid
  FROM g CROSS JOIN unnest($1::bigint[], $2::boolean[]) AS k(key, shared)
 WHERE g.go;
