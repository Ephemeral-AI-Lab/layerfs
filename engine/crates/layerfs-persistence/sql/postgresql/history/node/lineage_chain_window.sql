WITH RECURSIVE seg(n, run, top, want) AS (
    SELECT 0, l.run, l.depth, $2::bigint
    FROM {s}.commit_lineage l WHERE l.commit_id = $1
    UNION ALL
    SELECT seg.n + 1, p.run, p.depth, seg.want - (seg.top - b.depth + 1)
    FROM seg
    CROSS JOIN LATERAL (
        SELECT f.commit_id, f.depth FROM {s}.commit_lineage f
        WHERE f.run = seg.run AND f.depth <= seg.top ORDER BY f.depth LIMIT 1
    ) b
    JOIN {s}."commit" o ON o.commit_id = b.commit_id
    JOIN {s}.commit_lineage p ON p.commit_id = o.parent_commit_id
    WHERE seg.want > seg.top - b.depth + 1
),
fork(run, top, newest, stack) AS (
    SELECT l.run, l.depth, l.newest, c.layer_stack_id
    FROM {s}.commit_lineage l JOIN {s}."commit" c USING (commit_id)
    WHERE l.commit_id = $3
    UNION ALL
    SELECT NULL::bytea, 0, height, layer_stack_id FROM {s}.layer_lineage WHERE layer_id = $3
),
held(run, top) AS (
    SELECT f.run, f.top FROM fork f
    WHERE EXISTS (SELECT 1 FROM seg WHERE seg.run <> f.run)
    UNION
    SELECT p.run, p.depth
    FROM held h CROSS JOIN fork f
    CROSS JOIN LATERAL (
        SELECT COALESCE((
            SELECT depth FROM {s}.absorbed WHERE run = h.run AND height <= f.newest
            ORDER BY height DESC, depth DESC LIMIT 1
        ), 0) AS lo OFFSET 0
    ) covered
    LEFT JOIN LATERAL (
        SELECT depth, merged FROM {s}.commit_lineage
        WHERE run = h.run AND depth > covered.lo AND depth <= h.top AND merged IS NOT NULL
        ORDER BY depth DESC LIMIT 1
    ) m ON true
    CROSS JOIN LATERAL (
        SELECT h.run, m.depth - 1 AS depth WHERE m.depth - 1 > covered.lo
        UNION ALL
        SELECT parent.run, parent.depth
        FROM (VALUES (m.merged)) edge(id)
        LEFT JOIN {s}."commit" root
            ON edge.id IS NULL AND covered.lo = 0 AND root.commit_id = h.run
        LEFT JOIN {s}.commit_lineage parent
            ON parent.commit_id = COALESCE(edge.id, root.parent_commit_id)
        WHERE edge.id IS NOT NULL
           OR (covered.lo = 0 AND (root.commit_id IS NULL OR root.parent_commit_id IS NOT NULL))
    ) p
    WHERE h.run IS NOT NULL
),
tops AS (
    SELECT run, max(top) AS top FROM held GROUP BY run
),
bounds AS MATERIALIZED (
    SELECT seg.*, f.stack, CASE
        WHEN f.stack IS NULL THEN NULL
        WHEN seg.run = f.run THEN f.top
        ELSE greatest(
            tops.top,
            (SELECT depth FROM {s}.absorbed WHERE run = seg.run AND height <= f.newest
             ORDER BY height DESC, depth DESC LIMIT 1)
        )
    END AS inherited
    FROM seg LEFT JOIN fork f ON true LEFT JOIN tops ON tops.run = seg.run
)
SELECT c.commit_id, c.layer_stack_id, c.root_id, c.parent_commit_id, c.base_layer_id,
       c.second_parent_id, c.branch_id, c.via, c.message, c.merged_from_id, c.created_ms,
       c.logical, c.new_canonical, c.new_stored, c.new_metadata, c.lww, c.displaced_id,
       c.attempt, c.caller, c.history_serial, b.n::bigint, l.depth,
       b.stack IS NULL OR EXISTS (SELECT 1 FROM held WHERE run IS NULL),
       COALESCE(c.layer_stack_id = b.stack AND l.depth <= b.inherited, false)
FROM bounds b
JOIN {s}.commit_lineage l ON l.run = b.run AND l.depth <= b.top AND l.depth > b.top - b.want
JOIN {s}."commit" c ON c.commit_id = l.commit_id
ORDER BY b.n, l.depth DESC LIMIT $2;
