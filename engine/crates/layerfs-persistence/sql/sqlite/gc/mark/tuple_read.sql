SELECT h.catalog_incarnation,h.next_history_serial,p.next_pack_id,p.next_ordinal,
       t.logical,t.canonical,t.stored,t.metadata,
       (SELECT COALESCE(MAX(stamp),0) FROM content_signature),
       (SELECT COUNT(*) FROM "commit")+(SELECT COUNT(*) FROM layer)
  FROM history_meta h, store_policy p,
       (SELECT CAST(COALESCE(SUM(logical),0) AS BIGINT) AS logical,
               CAST(COALESCE(SUM(canonical),0) AS BIGINT) AS canonical,
               CAST(COALESCE(SUM(stored),0) AS BIGINT) AS stored,
               CAST(COALESCE(SUM(metadata),0) AS BIGINT) AS metadata
          FROM store_totals) t
 WHERE h.id=1 AND p.id=1
