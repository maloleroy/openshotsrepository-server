-- Options that the sampler ran with, in the canonical form of the client. NULL means unknown:
-- such a result never answers /cache/sample. Everything stored before this file has NULL.
ALTER TABLE collections ADD COLUMN sampler_options JSONB
    CHECK (jsonb_typeof(sampler_options) = 'object');
DROP INDEX collections_cache;
CREATE INDEX collections_cache ON collections(backend, circuit_hash, n_qubits, created_at DESC, id DESC)
    WHERE result_kind = 'hardware_counts' AND circuit_association = 'confirmed'
        AND sampler_options IS NOT NULL;
