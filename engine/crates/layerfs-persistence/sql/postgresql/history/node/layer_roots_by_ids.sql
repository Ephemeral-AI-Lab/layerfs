SELECT layer_id, root_id FROM {s}.layer WHERE layer_id = ANY($1::bytea[]);
