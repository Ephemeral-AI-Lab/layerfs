INSERT INTO {s}.binding_hint_block(grp,seq,body) 
SELECT n.g,nextval('{s}.binding_hint_seq'),n.body 
FROM unnest($1::bigint[],$2::bytea[]) WITH ORDINALITY n(g,body,o) 
WHERE 1/(current_setting('layerfs.attempt',true) IS NOT DISTINCT FROM $3::text)::int=1
