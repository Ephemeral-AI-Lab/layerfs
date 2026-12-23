INSERT INTO binding_hint_block(grp, seq, body) VALUES ($1::bigint, nextval('binding_hint_seq'), $2::bytea);
