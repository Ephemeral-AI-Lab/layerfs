-- PostgreSQL grants a backend its own advisory lock again. Refuse a
-- session key even between its acquisition and registration of the op.
SELECT 1 AS ok
 WHERE CASE WHEN EXISTS (
           SELECT 1 FROM pg_catalog.pg_locks
            WHERE locktype = 'advisory' AND granted AND pid = pg_backend_pid()
              AND classid::bigint = (($1::bigint >> 32) & 4294967295)
              AND objid::bigint = ($1::bigint & 4294967295) AND objsubid = 1
       ) THEN false ELSE pg_try_advisory_xact_lock($1::bigint) END;
