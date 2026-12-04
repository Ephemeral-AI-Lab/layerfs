SELECT grp, body FROM {s}.binding_hint_block WHERE grp = ANY($1::bigint[]) ORDER BY grp, seq;
