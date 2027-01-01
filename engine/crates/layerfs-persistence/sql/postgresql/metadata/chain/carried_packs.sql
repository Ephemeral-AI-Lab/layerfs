UNION ALL
SELECT CASE WHEN carried.chunks THEN 3 ELSE 2 END, NULL, NULL, NULL, NULL, NULL, carried.pack_id,
       CASE WHEN carried.chunks THEN substring(carried.body FROM carried.start + 1 FOR carried.width)
            WHEN octet_length(carried.body) = carried.width THEN carried.body END,
       NULL, NULL, carried.start
FROM (
    SELECT p.pack_id, p.body, p.chunks, p.start, p.width,
           sum(p.width) OVER (PARTITION BY p.chunks ORDER BY p.pack_id) AS bytes
    FROM (
        SELECT pack_id, min(group_number)::integer AS low, max(group_number)::integer AS high,
               min(group_number) >= 0
               AND max(group_number) < 256
               AND count(DISTINCT group_number) = max(group_number)::bigint - min(group_number)::bigint + 1 AS run
        FROM o
        WHERE (pack_id << 16) + group_number <> ALL($5::bigint[])
          AND COALESCE(ancestors = ''::bytea, false)
        GROUP BY pack_id
    ) wanted
    CROSS JOIN LATERAL (
        SELECT y.pack_id, y.body, v.chunks,
               CASE WHEN v.chunks AND wanted.run AND octet_length(y.directory) >= 40 + 16 * wanted.high THEN
                   get_byte(y.directory, 24 + 16 * wanted.low)
                   + (get_byte(y.directory, 25 + 16 * wanted.low) << 8)
                   + (get_byte(y.directory, 26 + 16 * wanted.low) << 16)
               ELSE 0 END AS start,
               CASE WHEN v.chunks AND wanted.run AND octet_length(y.directory) >= 40 + 16 * wanted.high THEN
                   get_byte(y.directory, 24 + 16 * wanted.high)
                   + (get_byte(y.directory, 25 + 16 * wanted.high) << 8)
                   + (get_byte(y.directory, 26 + 16 * wanted.high) << 16)
                   + get_byte(y.directory, 28 + 16 * wanted.high)
                   + (get_byte(y.directory, 29 + 16 * wanted.high) << 8)
                   + (get_byte(y.directory, 30 + 16 * wanted.high) << 16)
                   - get_byte(y.directory, 24 + 16 * wanted.low)
                   - (get_byte(y.directory, 25 + 16 * wanted.low) << 8)
                   - (get_byte(y.directory, 26 + 16 * wanted.low) << 16)
               ELSE y.length::integer END AS width
        FROM (
            SELECT * FROM {schema}.pack x
            WHERE x.pack_id = wanted.pack_id AND (x.pack_id>0 OR to_tsvector('') IS NULL)
            OFFSET 0
        ) y
        CROSS JOIN LATERAL (
            SELECT substring(y.directory FROM 1 FOR 12) = decode('4c465041434b000019000000', 'hex') AS chunks
        ) v
        WHERE y.pack_id <> ALL($2::bigint[])
          AND y.length <= $3::bigint
          AND CASE WHEN v.chunks THEN wanted.run AND octet_length(y.directory) >= 40 + 16 * wanted.high
              ELSE substring(y.directory FROM 1 FOR 12) IN (
                  decode('4c465041434b000018000000', 'hex'),
                  decode('4c465041434b00001a000000', 'hex')
              ) END
        OFFSET 0
    ) p
) carried
WHERE carried.width > 0
  AND carried.bytes <= CASE WHEN carried.chunks THEN $4::bigint ELSE $3::bigint END
