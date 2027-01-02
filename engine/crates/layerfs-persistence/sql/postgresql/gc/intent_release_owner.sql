-- The owner's release (#768, #862): runs inside a short READ COMMITTED
-- transaction whose `BEGIN` batch sets `synchronous_commit`, `lock_timeout`
-- and the transaction-local `layerfs.attempt` token ($4). It deletes its live
-- row only when that token matches and the Store is still at the session's
-- generation $2 (0 before its open set one); a retained `done` row is never
-- deleted here. Reading `history_meta` holds its AccessShareLock for the
-- transaction, as the fence of every transaction does. When the statement ran
-- with the attempt token at that generation it also records the release
-- attempt's token $3 in the session setting `layerfs.released` (transactional:
-- kept on COMMIT, undone on ROLLBACK or abort), which the unlock sent right
-- after COMMIT (`mount/unlock.sql`) reads: the keys are given back exactly
-- when this delete committed at the session's generation, whatever happens to
-- the generation afterwards.
WITH attempt AS MATERIALIZED (
    SELECT current_setting('layerfs.attempt', true) IS NOT DISTINCT FROM $4::text AS ok
), /* compaction finalizer */ released AS (
    DELETE FROM {s}.gc_intent
     WHERE (SELECT ok FROM attempt) /* completed round */
       AND op_id = $1 AND state <> 'done' /* registration */
       AND ($2::bigint = 0
            OR (SELECT catalog_incarnation FROM {s}.history_meta WHERE id = 1) = $2::bigint)
    RETURNING op_id
)
SELECT h.catalog_incarnation::bigint AS generation,
       (SELECT count(*) FROM released)::bigint AS released,
       set_config('layerfs.released',
                  CASE WHEN (SELECT ok FROM attempt) /* completed round */
                            AND ($2::bigint = 0 OR h.catalog_incarnation = $2::bigint)
                       /* registered release */ THEN $3::text ELSE '' END,
                  false) AS token,
       (SELECT ok FROM attempt) /* finalization attempted */ AS attempted
  FROM {s}.history_meta h
 WHERE h.id = 1;
