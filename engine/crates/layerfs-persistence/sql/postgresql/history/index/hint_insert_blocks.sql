INSERT INTO binding_hint_block(grp, seq, body)
SELECT n.g, nextval('binding_hint_seq'), n.body
FROM unnest($1::bigint[], $2::bytea[]) WITH ORDINALITY n(g, body, o);
