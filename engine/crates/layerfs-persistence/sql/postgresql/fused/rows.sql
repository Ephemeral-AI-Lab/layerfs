WITH RECURSIVE src AS MATERIALIZED (
SELECT n.*,EXISTS (SELECT 1 FROM {s}.object_location x WHERE x.object_id=n.i OFFSET 0) AS lost 
FROM unnest($1::bytea[],$2::bigint[],$3::bigint[],$4::bigint[],$5::bigint[],$6::bigint[],$19::bytea[],$20::bigint[],$21::bigint[],$22::bigint[],$23::bigint[]) n(i,r,l,p,g,c,b,bp,bg,bc,d)), 
lists(i,a,d,b) AS (
SELECT s.i,CASE WHEN s.b IS NULL THEN ''::bytea ELSE (SELECT CASE WHEN w.p<>s.bp OR w.g<>s.bg OR w.c<>s.bc THEN ln(-1-w.g)::text::bytea ELSE {s}.ancestor_entry(w.z,w.g,w.c,w.m)||w.a END FROM (
SELECT x.pack_id AS p,((x.pack_id-s.p)<<1)#((x.pack_id-s.p)>>63) AS z,x.group_number::bigint AS g,x.record_number::bigint AS c,x.canonical_length::bigint-1 AS m,x.ancestors AS a 
FROM {s}.object_location x WHERE x.object_id=s.b OFFSET 0) w) END,1,s.b 
FROM src s WHERE NOT s.lost AND (s.b IS NULL OR NOT EXISTS (SELECT 1 FROM src t WHERE t.i=s.b AND NOT t.lost)) 
UNION ALL 
SELECT s.i,{s}.ancestor_entry(e.z,e.g,e.c,e.m)||l.a,l.d+1,NULL::bytea FROM lists l JOIN src t ON t.i=l.i JOIN src s ON s.b=t.i AND NOT s.lost, 
LATERAL (SELECT ((t.p-s.p)<<1)#((t.p-s.p)>>63) AS z,t.g,t.c,t.l-1 AS m OFFSET 0) e WHERE l.d<64), 
ins AS (
INSERT INTO {s}.object_location(object_id,role,canonical_length,pack_id,group_number,record_number,ancestors) 
SELECT s.i,s.r,s.l,s.p,s.g,s.c,CASE WHEN s.d>c.n THEN sqrt(-1-s.d)::text::bytea WHEN octet_length(l.a)<=4*c.n THEN l.a 
WHEN octet_length(l.a)<=850 AND (SELECT max(e.n) FROM {s}.ancestor_entries(s.p,l.a) e)<=c.n THEN l.a END 
FROM src s LEFT JOIN lists l ON l.i=s.i, 
LATERAL (SELECT CASE WHEN s.r=2 THEN (SELECT chunk_delta_max_depth FROM {s}.store_policy WHERE id=1) WHEN s.r IN (3,4,6,7,8,9) THEN (SELECT metadata_delta_max_depth FROM {s}.store_policy WHERE id=1) ELSE (SELECT whole_file_delta_max_depth FROM {s}.store_policy WHERE id=1) END AS n OFFSET 0) c 
WHERE NOT s.lost ORDER BY s.i 
ON CONFLICT (object_id) DO NOTHING 
RETURNING object_id,canonical_length), 
/*hybrid_edges*/
added AS (SELECT coalesce(sum(canonical_length),0)::bigint AS n FROM ins), 
totals AS (UPDATE {s}.store_totals SET canonical=store_totals.canonical+added.n,stored=store_totals.stored+$7::bigint,metadata=store_totals.metadata+$8::bigint 
FROM added WHERE store_totals.id=1+(abs(pg_backend_pid())%64) AND (added.n<>0 OR $7::bigint<>0 OR $8::bigint<>0)), 
values_ AS (INSERT INTO {s}.inode_value_block(first_ordinal,last_ordinal,body) 
SELECT n.f,n.l,n.b FROM unnest($9::bigint[],$18::bigint[],$10::bytea[]) n(f,l,b) WHERE NOT EXISTS (
SELECT 1 FROM {s}.inode_value_block x WHERE x.first_ordinal=(SELECT max(y.first_ordinal) FROM {s}.inode_value_block y 
WHERE y.first_ordinal<=n.l) AND x.last_ordinal>=n.f OFFSET 0) RETURNING first_ordinal), 
released AS (UPDATE {s}.store_policy SET next_ordinal=$11::bigint WHERE $13::boolean AND id=1 AND next_ordinal=$11::bigint+$12::bigint), 
signed AS (INSERT INTO {s}.content_signature(slot,stamp,object_id,signature) 
SELECT * FROM unnest($14::bigint[],$15::bigint[],$16::bytea[],$17::bytea[]) 
ON CONFLICT(slot) DO UPDATE SET stamp=excluded.stamp,object_id=excluded.object_id,signature=excluded.signature 
WHERE excluded.stamp>=content_signature.stamp), 
out AS (
SELECT object_id FROM ins 
UNION ALL SELECT NULL::bytea WHERE (SELECT count(*) FROM values_)<>cardinality($9::bigint[]) 
UNION ALL SELECT NULL::bytea WHERE EXISTS (SELECT 1 FROM unnest($16::bytea[]) s(i) 
WHERE NOT EXISTS (SELECT 1 FROM unnest($1::bytea[]) b(i) WHERE b.i=s.i) 
AND NOT EXISTS (SELECT 1 FROM {s}.object_location x WHERE x.object_id=s.i OFFSET 0))), 
gone AS (SELECT count(*) AS n FROM lists l WHERE l.a IS NULL AND l.b IS NOT NULL 
AND NOT EXISTS (SELECT 1 FROM {s}.object_location x WHERE x.object_id=l.b OFFSET 0)), 
o AS (SELECT count(object_id) AS n, count(*)-count(object_id) AS r FROM out) 
SELECT CASE WHEN current_setting('layerfs.attempt',true) IS DISTINCT FROM $24::text THEN (1/(o.n-o.n))::text 
WHEN gone.n>0 THEN width_bucket(0::float8,0::float8,1::float8,(-gone.n)::int)::text 
WHEN o.r>0 THEN (32768+o.r)::smallint::text 
WHEN NOT $25::boolean AND o.n<>cardinality($1::bytea[]) THEN (1/(o.n-o.n))::text ELSE o.n::text END,
CASE WHEN $25::boolean THEN ARRAY(SELECT object_id FROM out WHERE object_id IS NOT NULL) END FROM o,gone
