-- Takes, until the transaction ends and without waiting, a two-key
-- transaction lock in shared mode: one row when it was granted, none when
-- another session holds the key exclusively.
SELECT 1 AS ok WHERE pg_try_advisory_xact_lock_shared(($1::bigint)::integer, ($2::bigint)::integer);
