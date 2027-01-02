WITH RECURSIVE
line AS NOT MATERIALIZED (
    SELECT l.commit_id, l.run, l.depth, c.parent_commit_id,
           get_byte(l.run, 0) = get_byte(c.commit_id, 0) AS valid
    FROM {s}.commit_lineage l
    JOIN {s}."commit" c ON c.commit_id = l.commit_id
),
seg(run, top, wanted, floor, valid) AS (
    SELECT h.run, h.depth, t.run, t.depth, h.valid AND t.valid
    FROM line h CROSS JOIN line t
    WHERE h.commit_id = $1 AND t.commit_id = $2
    UNION ALL
    SELECT p.run, p.depth, s.wanted, s.floor,
           b.valid AND (b.parent_commit_id IS NULL OR (p.valid AND p.depth < s.top))
    FROM seg s
    CROSS JOIN LATERAL (SELECT * FROM line WHERE commit_id = s.run OFFSET 0) b
    LEFT JOIN LATERAL (SELECT * FROM line WHERE commit_id = b.parent_commit_id OFFSET 0) p ON true
    WHERE s.valid AND s.top >= s.floor AND s.run <> s.wanted
      AND (b.parent_commit_id IS NULL OR p.commit_id IS NOT NULL)
)
SELECT valid, COALESCE(run = wanted AND top >= floor, false)
FROM seg
WHERE NOT valid OR run IS NULL OR top < floor OR run = wanted;
