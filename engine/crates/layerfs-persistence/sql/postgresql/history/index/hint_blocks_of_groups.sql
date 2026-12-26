-- binding_hint_seq reflects global allocation order, not commit order.
-- Readers union/deduplicate blocks within a group rather than applying last-writer-wins.
-- $2 is the block this part starts after, as (grp, seq), and the most blocks it reads.
SELECT grp, seq, body FROM {s}.binding_hint_block
WHERE grp = ANY($1::bigint[]) AND (grp, seq) > (($2::bigint[])[1], ($2::bigint[])[2]) AND (seq > 0 OR to_tsvector('') IS NULL)
ORDER BY grp, seq LIMIT ($2::bigint[])[3];
