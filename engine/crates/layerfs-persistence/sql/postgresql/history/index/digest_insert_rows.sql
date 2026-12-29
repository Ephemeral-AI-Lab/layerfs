-- Rows are inserted in key order: the writers of these rows take no lane and meet on rows, so every one of them locks them in the same order. The caller sorts its whole batch the same way.
INSERT INTO file_digest(digest, length, root) SELECT d, l, r FROM unnest($1::bytea[], $2::bigint[], $3::bytea[]) AS u(d, l, r) ORDER BY d, l ON CONFLICT(digest, length) DO UPDATE SET root = excluded.root;
