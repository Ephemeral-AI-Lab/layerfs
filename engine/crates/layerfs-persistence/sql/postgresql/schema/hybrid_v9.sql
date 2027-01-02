-- Hybrid PostgreSQL schema 9 (#525): extends the inline schema 8 catalog at
-- creation time for catalog + external immutable payload packs.
-- Inline PostgreSQL Stores stay at schema 8 (store.sql untouched).

ALTER TABLE store_policy
 DROP CONSTRAINT store_policy_schema_version_check,
 ADD CONSTRAINT store_policy_schema_version_check CHECK (schema_version = 9),
 ADD storage_mode smallint NOT NULL DEFAULT 1 CHECK (storage_mode = 1),
 ADD blob_namespace text NOT NULL,
 ADD store_instance_id bytea NOT NULL DEFAULT uuid_send(gen_random_uuid())
  CHECK (octet_length(store_instance_id) = 16),
 ADD blob_retention_seconds bigint NOT NULL CHECK (blob_retention_seconds >= -1),
 ADD clone_guard text NOT NULL DEFAULT (current_database() || '/' || current_schema());

ALTER TABLE history_meta
 DROP CONSTRAINT history_meta_schema_version_check,
 ADD CONSTRAINT history_meta_schema_version_check CHECK (schema_version = 9);

CREATE TRIGGER immutable_blob_policy
 BEFORE UPDATE OF storage_mode, blob_namespace, store_instance_id, blob_retention_seconds, clone_guard
 OR DELETE ON store_policy
 FOR EACH ROW EXECUTE FUNCTION pack_immutable();

ALTER TABLE pack
 ALTER COLUMN body DROP NOT NULL,
 DROP CONSTRAINT pack_directory_check,
 ADD CONSTRAINT pack_directory_check
  CHECK (octet_length(directory) >= 24
   AND (domain = 1 OR directory = substring(body FROM 1 FOR octet_length(directory)))),
 ADD external_key text CHECK (external_key IS NULL OR (octet_length(external_key) BETWEEN 1 AND 512)),
 ADD record_index bytea,
 ADD CONSTRAINT pack_domain_body
  CHECK ((domain = 1) = (body IS NULL)
   AND (domain = 1) = (external_key IS NOT NULL)
   AND (record_index IS NOT NULL)
   AND octet_length(record_index) >= 68);

-- Prevent cross-batch aliasing of two distinct object_ids onto one physical slot.
CREATE UNIQUE INDEX object_location_slot
 ON object_location (pack_id, group_number, record_number);

-- Sparse winning delta-base edges enabling zero-external-read GC Mark.
CREATE TABLE object_delta_base (
 object_id bytea PRIMARY KEY REFERENCES object_location(object_id) ON DELETE CASCADE,
 base_object_id bytea NOT NULL CHECK (octet_length(base_object_id) = 32)
);

-- Inactive retirement ledger; external repacking/sweeping/deletion stay
-- hard-disabled via DisabledRetirement in #525.
CREATE TABLE gc_blob_retirement_batch (
 op_id bytea PRIMARY KEY,
 retired_generation bigint,
 state smallint NOT NULL DEFAULT 0 CHECK (state BETWEEN 0 AND 2),
 retired_at timestamp with time zone
);

CREATE TABLE gc_blob_retirement_item (
 op_id bytea NOT NULL REFERENCES gc_blob_retirement_batch(op_id) ON DELETE CASCADE,
 pack_id bigint NOT NULL,
 digest bytea NOT NULL CHECK (octet_length(digest) = 32),
 replacement_digest bytea,
 PRIMARY KEY (op_id, pack_id, digest)
);

-- Durable operation_id -> attempt_id mapping for lost-reply recovery (#525).
CREATE TABLE attempt_binding (
 operation_id bytea PRIMARY KEY CHECK (octet_length(operation_id) = 16),
 attempt_id bytea UNIQUE NOT NULL CHECK (octet_length(attempt_id) = 16),
 content_digest bytea NOT NULL CHECK (octet_length(content_digest) = 32),
 target text NOT NULL CHECK (octet_length(target) BETWEEN 1 AND 255),
 state smallint NOT NULL CHECK (state BETWEEN 0 AND 2),
 commit_seq bigint,
 expires_at timestamp with time zone,
 CHECK ((state = 1) = (commit_seq IS NOT NULL))
);

-- Commit-ordered transactional outbox for the unified DB plugin layer.
-- Writers serialize sequence allocation through commit via pg_advisory_xact_lock
-- so PostgreSQL MVCC snapshots never skip an in-flight earlier commit_seq and
-- never stall behind unrelated open transactions; tx_xid is retained for audit.
CREATE SEQUENCE catalog_outbox_seq START WITH 1;
CREATE TABLE catalog_outbox (
 commit_seq bigint PRIMARY KEY DEFAULT nextval('catalog_outbox_seq'),
 catalog_generation bigint NOT NULL CHECK (catalog_generation >= 1),
 tx_xid xid8 NOT NULL DEFAULT pg_current_xact_id(),
 op_kind smallint NOT NULL CHECK (op_kind BETWEEN 1 AND 4),
 branch_id bytea NOT NULL CHECK (octet_length(branch_id) BETWEEN 1 AND 32),
 root_id bytea NOT NULL CHECK (octet_length(root_id) = 32),
 parent_id bytea CHECK (parent_id IS NULL OR octet_length(parent_id) = 32),
 delta_payload bytea NOT NULL CHECK (octet_length(delta_payload) <= 4194304)
);
CREATE INDEX catalog_outbox_xid_seq ON catalog_outbox (tx_xid, commit_seq);
