-- Canonical forms of problems, one append-only row per finished attempt. A problem without a
-- decided row has an unknown equivalence status, never a negative one.
CREATE TABLE problem_equivalence (
    problem_id UUID NOT NULL REFERENCES problems(id),
    scheme TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('canonical','not_applicable','unknown')),
    canonical_hash TEXT CHECK (canonical_hash ~ '^[0-9a-f]{64}$'),
    witness JSONB,
    detail TEXT,
    work BIGINT NOT NULL CHECK (work >= 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (problem_id, scheme, work),
    CHECK ((status = 'canonical') = (canonical_hash IS NOT NULL)),
    CHECK ((status = 'canonical') = (witness IS NOT NULL)),
    CHECK ((status = 'canonical') = (detail IS NULL))
);
-- Unknown attempts can be retried with more work; a decision is final within a scheme.
CREATE UNIQUE INDEX problem_equivalence_decided ON problem_equivalence(problem_id, scheme)
    WHERE status <> 'unknown';
CREATE INDEX problem_equivalence_hash ON problem_equivalence(canonical_hash)
    WHERE canonical_hash IS NOT NULL;
CREATE INDEX problems_size ON problems(n_variables, created_at DESC, id DESC);
CREATE TRIGGER immutable_record BEFORE UPDATE OR DELETE ON problem_equivalence
    FOR EACH ROW EXECUTE FUNCTION osr_reject_mutation();
