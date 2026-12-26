-- The newest blocks of each group of $1 below the block that $2 gives beside it:
-- until they hold as many bytes as $3 says first, and at most as many as it says then.
SELECT g.grp, b.seq, b.body
FROM unnest($1::bigint[], $2::bigint[]) AS g(grp, below)
CROSS JOIN LATERAL (
    SELECT n.seq, n.body, sum(octet_length(n.body)) OVER (ORDER BY n.seq DESC) - octet_length(n.body) AS newer
    FROM (
        SELECT seq, body FROM {s}.binding_hint_block
        WHERE grp = g.grp AND seq < g.below AND (seq > 0 OR to_tsvector('') IS NULL) ORDER BY seq DESC LIMIT ($3::bigint[])[2]
    ) AS n
) AS b
WHERE b.newer < ($3::bigint[])[1];
