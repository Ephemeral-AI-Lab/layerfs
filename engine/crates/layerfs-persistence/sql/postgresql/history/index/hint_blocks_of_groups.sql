-- binding_hint_seq reflects global allocation order, not commit order.
-- Readers union/deduplicate blocks within a group rather than applying last-writer-wins.
SELECT grp, body FROM {s}.binding_hint_block WHERE grp = ANY($1::bigint[]) ORDER BY grp, seq;
