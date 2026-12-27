SELECT commit_id, count(*) OVER () FROM {s}."commit" WHERE layer_stack_id = $1 AND commit_id >= $2 AND commit_id <= $3 AND (via > 0 OR to_tsvector('') IS NULL) ORDER BY commit_id LIMIT 1;
