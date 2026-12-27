-- Hybrid v1 is a distinct, create-only schema-8 variant.
ALTER TABLE store_policy
 ADD storage_mode smallint NOT NULL DEFAULT 1 CHECK (storage_mode = 1),
 ADD blob_namespace text NOT NULL,
 ADD store_instance_id bytea NOT NULL DEFAULT uuid_send(gen_random_uuid()) CHECK (octet_length(store_instance_id) = 16),
 ADD blob_retention_seconds bigint NOT NULL CHECK (blob_retention_seconds >= -1),
 ADD clone_guard text NOT NULL DEFAULT (current_database() || '/' || current_schema());
CREATE TRIGGER immutable_blob_policy BEFORE UPDATE OF storage_mode,blob_namespace,store_instance_id,blob_retention_seconds,clone_guard OR DELETE ON store_policy
 FOR EACH ROW EXECUTE FUNCTION pack_immutable();
ALTER TABLE pack ALTER COLUMN body DROP NOT NULL,
 ADD record_index bytea,
 ADD CONSTRAINT pack_domain_body CHECK ((domain = 1) = (body IS NULL) AND (domain = 1) = (record_index IS NOT NULL));
CREATE TABLE object_delta_base (
 object_id bytea PRIMARY KEY REFERENCES object_location(object_id) ON DELETE CASCADE,
 base_object_id bytea NOT NULL CHECK (octet_length(base_object_id) = 32)
);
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
 PRIMARY KEY(op_id,pack_id,digest)
);
