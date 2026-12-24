-- Physical forms of circuits: two circuits share a hash if they only differ by rewrites that do
-- not change what the hardware does. Computed by clients; a circuit without a row has none known.
CREATE TABLE circuit_forms (
    circuit_id UUID NOT NULL REFERENCES circuits(id),
    scheme TEXT NOT NULL,
    hash TEXT NOT NULL CHECK (hash ~ '^[0-9a-f]{64}$'),
    artifact_id UUID NOT NULL REFERENCES artifacts(id),
    outputs JSONB NOT NULL CHECK (jsonb_typeof(outputs) = 'array'),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (circuit_id, scheme)
);
CREATE INDEX circuit_forms_hash ON circuit_forms(hash);
CREATE TRIGGER immutable_record BEFORE UPDATE OR DELETE ON circuit_forms
    FOR EACH ROW EXECUTE FUNCTION osr_reject_mutation();
