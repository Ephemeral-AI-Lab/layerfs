SELECT h.catalog_incarnation,
       (SELECT CASE WHEN is_called THEN last_value + 1 ELSE last_value END::bigint FROM history_serial_seq),
       p.next_pack_id,p.next_ordinal,
       t.logical,t.canonical,t.stored,t.metadata,
       (SELECT COALESCE(MAX(stamp),0) FROM content_signature),
       (SELECT COUNT(*) FROM "commit")+(SELECT COUNT(*) FROM layer)
  FROM history_meta h, store_policy p,
       (SELECT COALESCE(SUM(logical),0)::bigint AS logical,
               COALESCE(SUM(canonical),0)::bigint AS canonical,
               COALESCE(SUM(stored),0)::bigint AS stored,
               COALESCE(SUM(metadata),0)::bigint AS metadata
          FROM store_totals) t
 WHERE h.id=1 AND p.id=1;
