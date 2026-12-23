SELECT CASE WHEN is_called THEN last_value ELSE last_value - 1 END::bigint FROM history_serial_seq;
