-- Takes, until the transaction ends and without waiting, a two-key
-- transaction lock in exclusive mode: one row when it was granted, none
-- when another session holds the key.
SELECT 1 AS ok WHERE pg_try_advisory_xact_lock(($1::bigint)::integer, ($2::bigint)::integer);
