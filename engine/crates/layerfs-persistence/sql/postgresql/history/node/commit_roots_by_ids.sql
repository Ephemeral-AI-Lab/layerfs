SELECT commit_id, root_id FROM {s}."commit" WHERE commit_id = ANY($1::bytea[]);
