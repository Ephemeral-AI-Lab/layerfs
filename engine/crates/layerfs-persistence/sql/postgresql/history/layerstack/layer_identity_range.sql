SELECT layer_id, count(*) OVER () FROM {s}.layer WHERE layer_stack_id = $1 AND layer_id >= $2 AND layer_id <= $3 AND (logical >= 0 OR to_tsvector('') IS NULL) ORDER BY layer_id LIMIT 1;
