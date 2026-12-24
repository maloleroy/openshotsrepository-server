-- Accounts, API keys, and one register of who owns each record and who can read it.
--
-- The tables move to the schema `storage`. The schema `visible` has a view with the same name for
-- each of them, which only shows what the current caller can read. The API resolves names in
-- `visible` alone: a query that forgets about access control reads a view, and a connection that
-- does not say who is asking finds nothing. This does not depend on the rights of the database
-- role, unlike row-level security, which superusers and owners bypass.
CREATE SCHEMA storage;
CREATE SCHEMA visible;

DO $$
DECLARE name TEXT;
BEGIN
    FOREACH name IN ARRAY ARRAY[
        'artifacts','sources','problems','solutions','circuits','calibrations','executions',
        'collections','collection_chunks','collection_sources','collection_parents',
        'problem_equivalence','circuit_forms'
    ] LOOP
        EXECUTE format('DROP TRIGGER immutable_record ON %I', name);
        EXECUTE format('ALTER TABLE %I SET SCHEMA storage', name);
    END LOOP;
END;
$$;
ALTER TABLE uploads SET SCHEMA storage;
ALTER TABLE upload_chunks SET SCHEMA storage;
DROP FUNCTION osr_reject_mutation();

-- No email address, password or other personal data: only a public name that the user chose.
-- Ways to sign in, such as GitHub or ORCID, can be added as a table that refers to this one.
CREATE TABLE storage.accounts (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL CHECK (name = btrim(name) AND char_length(name) BETWEEN 1 AND 64),
    role TEXT NOT NULL DEFAULT 'user' CHECK (role IN ('user','moderator')),
    active BOOLEAN NOT NULL DEFAULT TRUE,
    quota_bytes BIGINT CHECK (quota_bytes >= 0), -- NULL: the default of the server
    used_bytes BIGINT NOT NULL DEFAULT 0 CHECK (used_bytes >= 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);
CREATE UNIQUE INDEX accounts_name ON storage.accounts(lower(name));

CREATE TABLE storage.api_keys (
    id UUID PRIMARY KEY,
    account_id UUID NOT NULL REFERENCES storage.accounts(id),
    sha256 BYTEA NOT NULL CHECK (octet_length(sha256) = 32), -- the key itself is never stored
    label TEXT NOT NULL DEFAULT '' CHECK (char_length(label) <= 100),
    created_with UUID REFERENCES storage.api_keys(id), -- NULL: created by the operator
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    expires_at TIMESTAMPTZ,
    revoked_at TIMESTAMPTZ
);
CREATE INDEX api_keys_account ON storage.api_keys(account_id, created_at DESC, id DESC);

-- Every record has a row here, or it cannot be stored.
CREATE TABLE storage.records (
    id UUID PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN (
        'artifacts','sources','problems','solutions','circuits','calibrations','executions','collections'
    )),
    owner_id UUID REFERENCES storage.accounts(id), -- NULL: stored before accounts existed
    idempotency_key TEXT,
    request_hash TEXT,
    bytes BIGINT NOT NULL CHECK (bytes >= 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    published_at TIMESTAMPTZ, -- NULL: only its owner can read it
    withdrawn_at TIMESTAMPTZ,
    withdrawal_reason TEXT,
    -- What it takes of the quota of its owner. Public records are free: they cannot be deleted.
    charged BIGINT NOT NULL GENERATED ALWAYS AS (CASE WHEN published_at IS NULL THEN bytes ELSE 0 END) STORED,
    UNIQUE (owner_id, kind, idempotency_key),
    CHECK (withdrawn_at IS NULL OR published_at IS NOT NULL),
    CHECK ((withdrawn_at IS NULL) = (withdrawal_reason IS NULL))
);
CREATE INDEX records_owner ON storage.records(owner_id, created_at DESC, id DESC);

-- What is already stored has no owner and is not public. Only the operator can reach it.
INSERT INTO storage.records(id, kind, idempotency_key, request_hash, bytes, created_at)
    SELECT id, 'artifacts', NULL, NULL, 1024 + size, created_at FROM storage.artifacts
    UNION ALL SELECT id, 'sources', idempotency_key, request_hash, 1024 + octet_length(to_jsonb(t)::text), created_at FROM storage.sources t
    UNION ALL SELECT id, 'problems', idempotency_key, request_hash, 1024 + octet_length(to_jsonb(t)::text), created_at FROM storage.problems t
    UNION ALL SELECT id, 'solutions', idempotency_key, request_hash, 1024 + octet_length(to_jsonb(t)::text), created_at FROM storage.solutions t
    UNION ALL SELECT id, 'circuits', idempotency_key, request_hash, 1024 + octet_length(to_jsonb(t)::text), created_at FROM storage.circuits t
    UNION ALL SELECT id, 'calibrations', idempotency_key, request_hash, 1024 + octet_length(to_jsonb(t)::text), created_at FROM storage.calibrations t
    UNION ALL SELECT id, 'executions', idempotency_key, request_hash, 1024 + octet_length(to_jsonb(t)::text), created_at FROM storage.executions t
    UNION ALL SELECT id, 'collections', NULL, NULL, 1024 + octet_length(to_jsonb(t)::text)
        + (SELECT COALESCE(sum(octet_length(payload)), 0) FROM storage.collection_chunks WHERE collection_id = t.id), created_at
        FROM storage.collections t;

DO $$
DECLARE name TEXT;
BEGIN
    FOREACH name IN ARRAY ARRAY[
        'artifacts','sources','problems','solutions','circuits','calibrations','executions','collections'
    ] LOOP
        EXECUTE format('ALTER TABLE storage.%I ADD FOREIGN KEY (id) REFERENCES storage.records(id) ON DELETE CASCADE', name);
        IF name <> 'artifacts' THEN
            EXECUTE format('ALTER TABLE storage.%I DROP COLUMN idempotency_key', name);
        END IF;
        IF name NOT IN ('artifacts','collections') THEN
            EXECUTE format('ALTER TABLE storage.%I DROP COLUMN request_hash', name);
        END IF;
    END LOOP;
END;
$$;

-- The parts of a record disappear with it.
DO $$
DECLARE part RECORD;
BEGIN
    FOR part IN SELECT * FROM (VALUES
        ('collection_chunks', 'collection_id', 'collections'),
        ('collection_sources', 'collection_id', 'collections'),
        ('collection_parents', 'collection_id', 'collections'),
        ('problem_equivalence', 'problem_id', 'problems'),
        ('circuit_forms', 'circuit_id', 'circuits')
    ) AS t(name, col, parent) LOOP
        EXECUTE format('ALTER TABLE storage.%I DROP CONSTRAINT %I, ADD FOREIGN KEY (%I) REFERENCES storage.%I(id) ON DELETE CASCADE',
            part.name, part.name || '_' || part.col || '_fkey', part.col, part.parent);
    END LOOP;
END;
$$;

-- Two accounts can store the same bytes, and neither can find out about the other.
ALTER TABLE storage.artifacts DROP CONSTRAINT artifacts_sha256_key;
CREATE INDEX artifacts_sha256 ON storage.artifacts(sha256);

ALTER TABLE storage.uploads
    ADD COLUMN owner_id UUID REFERENCES storage.accounts(id),
    ADD COLUMN bytes BIGINT NOT NULL DEFAULT 0,
    DROP CONSTRAINT uploads_idempotency_key_key,
    ADD UNIQUE (owner_id, idempotency_key);
UPDATE storage.uploads u SET bytes = 1024 + octet_length(metadata::text)
    + (SELECT COALESCE(sum(octet_length(payload)), 0) FROM storage.upload_chunks WHERE upload_id = u.id);
-- Once completed, the same bytes are counted for the collection.
ALTER TABLE storage.uploads
    ADD COLUMN charged BIGINT NOT NULL GENERATED ALWAYS AS (CASE WHEN completed THEN 0 ELSE bytes END) STORED;
CREATE INDEX uploads_owner ON storage.uploads(owner_id, created_at DESC, id DESC) WHERE NOT completed;

-- Columns that refer to a record, to find what uses it.
CREATE INDEX sources_artifact ON storage.sources(artifact_id);
CREATE INDEX circuits_artifact ON storage.circuits(fingerprint_artifact_id);
CREATE INDEX circuit_forms_artifact ON storage.circuit_forms(artifact_id);
CREATE INDEX executions_circuit ON storage.executions(circuit_id);
CREATE INDEX executions_calibration ON storage.executions(calibration_id);
CREATE INDEX collection_sources_source ON storage.collection_sources(source_id);
CREATE INDEX collection_parents_parent ON storage.collection_parents(parent_id);

-- Every reference from a record to another one. A test compares this list with the foreign keys.
CREATE VIEW storage.links(source, target, reference) AS
    SELECT id, artifact_id, 'sources.artifact_id' FROM storage.sources WHERE artifact_id IS NOT NULL
    UNION ALL SELECT id, problem_id, 'solutions.problem_id' FROM storage.solutions
    UNION ALL SELECT id, fingerprint_artifact_id, 'circuits.fingerprint_artifact_id' FROM storage.circuits
    UNION ALL SELECT id, problem_id, 'circuits.problem_id' FROM storage.circuits WHERE problem_id IS NOT NULL
    UNION ALL SELECT circuit_id, artifact_id, 'circuit_forms.artifact_id' FROM storage.circuit_forms
    UNION ALL SELECT id, circuit_id, 'executions.circuit_id' FROM storage.executions WHERE circuit_id IS NOT NULL
    UNION ALL SELECT id, calibration_id, 'executions.calibration_id' FROM storage.executions WHERE calibration_id IS NOT NULL
    UNION ALL SELECT id, circuit_id, 'collections.circuit_id' FROM storage.collections WHERE circuit_id IS NOT NULL
    UNION ALL SELECT id, problem_id, 'collections.problem_id' FROM storage.collections WHERE problem_id IS NOT NULL
    UNION ALL SELECT id, execution_id, 'collections.execution_id' FROM storage.collections WHERE execution_id IS NOT NULL
    UNION ALL SELECT id, calibration_id, 'collections.calibration_id' FROM storage.collections WHERE calibration_id IS NOT NULL
    UNION ALL SELECT id, supersedes_id, 'collections.supersedes_id' FROM storage.collections WHERE supersedes_id IS NOT NULL
    UNION ALL SELECT collection_id, source_id, 'collection_sources.source_id' FROM storage.collection_sources
    UNION ALL SELECT collection_id, parent_id, 'collection_parents.parent_id' FROM storage.collection_parents;

-- Whether the owner of a record can still delete it, or complete it.
CREATE FUNCTION storage.can_change(record_id UUID) RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
    SELECT EXISTS (SELECT 1 FROM storage.records r
        WHERE r.id = record_id AND r.owner_id IS NOT NULL AND r.published_at IS NULL)
$$;

-- For the tables of content. Arguments: the column with the ID of the record, then the columns
-- that refer to other records. Rows are never updated. They are added only while the record can
-- change, and only refer to records that its owner can read. They are removed with the whole
-- record, by the deletion of its row in the register, and never alone.
CREATE FUNCTION storage.guard_content() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    content RECORD;
    changed UUID;
    owner UUID;
    target UUID;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        RAISE EXCEPTION 'OSR records are immutable; create a new version' USING ERRCODE = '55000';
    END IF;
    IF TG_OP = 'DELETE' THEN content := OLD; ELSE content := NEW; END IF;
    EXECUTE format('SELECT ($1).%I', TG_ARGV[0]) INTO changed USING content;
    IF TG_OP = 'DELETE' THEN
        IF EXISTS (SELECT 1 FROM storage.records WHERE id = changed) THEN
            RAISE EXCEPTION 'OSR records are deleted as a whole' USING ERRCODE = '55000';
        END IF;
        RETURN OLD;
    END IF;
    IF NOT storage.can_change(changed) THEN
        RAISE EXCEPTION 'OSR record % cannot change any more', changed USING ERRCODE = '55000';
    END IF;
    SELECT owner_id INTO owner FROM storage.records WHERE id = changed;
    FOR i IN 1 .. TG_NARGS - 1 LOOP
        EXECUTE format('SELECT ($1).%I', TG_ARGV[i]) INTO target USING content;
        -- The same message whether the target is private or does not exist. Only the owner of a
        -- result can correct it.
        IF target IS NOT NULL AND NOT EXISTS (SELECT 1 FROM storage.records r
            WHERE r.id = target AND r.withdrawn_at IS NULL AND (r.owner_id = owner
                OR r.published_at IS NOT NULL AND TG_ARGV[i] <> 'supersedes_id'))
        THEN
            RAISE EXCEPTION 'unknown %', TG_ARGV[i] USING ERRCODE = 'OSR01';
        END IF;
    END LOOP;
    RETURN NEW;
END;
$$;

CREATE FUNCTION storage.reject_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'OSR records are immutable; create a new version' USING ERRCODE = '55000';
END;
$$;

DO $$
DECLARE guarded RECORD;
BEGIN
    FOR guarded IN SELECT * FROM (VALUES
        ('artifacts', '''id'''),
        ('sources', '''id'',''artifact_id'''),
        ('problems', '''id'''),
        ('solutions', '''id'',''problem_id'''),
        ('circuits', '''id'',''fingerprint_artifact_id'',''problem_id'''),
        ('circuit_forms', '''circuit_id'',''artifact_id'''),
        ('calibrations', '''id'''),
        ('executions', '''id'',''circuit_id'',''calibration_id'''),
        ('collections', '''id'',''circuit_id'',''problem_id'',''execution_id'',''calibration_id'',''supersedes_id'''),
        ('collection_chunks', '''collection_id'''),
        ('collection_sources', '''collection_id'',''source_id'''),
        ('collection_parents', '''collection_id'',''parent_id''')
    ) AS t(name, arguments) LOOP
        EXECUTE format('CREATE TRIGGER guard BEFORE INSERT OR UPDATE OR DELETE ON storage.%I FOR EACH ROW EXECUTE FUNCTION storage.guard_content(%s)', guarded.name, guarded.arguments);
        EXECUTE format('CREATE TRIGGER keep BEFORE TRUNCATE ON storage.%I FOR EACH STATEMENT EXECUTE FUNCTION storage.reject_change()', guarded.name);
    END LOOP;
END;
$$;
-- The server computes this from the problem, at any time.
CREATE TRIGGER guard BEFORE UPDATE OR DELETE ON storage.problem_equivalence
    FOR EACH ROW EXECUTE FUNCTION storage.guard_content('problem_id');
CREATE TRIGGER keep BEFORE TRUNCATE ON storage.problem_equivalence
    FOR EACH STATEMENT EXECUTE FUNCTION storage.reject_change();

-- A record gets an owner once, is published once and is withdrawn once. Nothing else changes.
CREATE FUNCTION storage.guard_record() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    changing CONSTANT TEXT[] := '{owner_id,published_at,withdrawn_at,withdrawal_reason,charged}';
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF storage.can_change(OLD.id) THEN
            -- Its metadata is a copy of that of the collection.
            DELETE FROM storage.uploads WHERE id = OLD.id;
            RETURN OLD;
        END IF;
    ELSIF to_jsonb(NEW) - changing = to_jsonb(OLD) - changing
        AND (OLD.owner_id IS NULL OR NEW.owner_id IS NOT DISTINCT FROM OLD.owner_id)
        AND (OLD.published_at IS NULL OR NEW.published_at IS NOT DISTINCT FROM OLD.published_at)
        AND (OLD.withdrawn_at IS NULL OR (NEW.withdrawn_at, NEW.withdrawal_reason)
            IS NOT DISTINCT FROM (OLD.withdrawn_at, OLD.withdrawal_reason))
    THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'OSR record % cannot change any more', OLD.id USING ERRCODE = '55000';
END;
$$;
CREATE TRIGGER guard BEFORE UPDATE OR DELETE ON storage.records
    FOR EACH ROW EXECUTE FUNCTION storage.guard_record();
CREATE TRIGGER keep BEFORE TRUNCATE ON storage.records
    FOR EACH STATEMENT EXECUTE FUNCTION storage.reject_change();

-- Storage used by each account: always the sum of `charged` over its records and uploads.
CREATE FUNCTION storage.count_chunk() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE storage.uploads SET bytes = bytes + octet_length(NEW.payload) WHERE id = NEW.upload_id;
    RETURN NULL;
END;
$$;
CREATE TRIGGER count_chunk AFTER INSERT ON storage.upload_chunks
    FOR EACH ROW EXECUTE FUNCTION storage.count_chunk();

CREATE FUNCTION storage.count_usage() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'INSERT' THEN
        UPDATE storage.accounts a SET used_bytes = a.used_bytes - s.total
            FROM (SELECT owner_id, sum(charged) AS total FROM old_rows GROUP BY owner_id) s
            WHERE a.id = s.owner_id AND s.total <> 0;
    END IF;
    IF TG_OP <> 'DELETE' THEN
        UPDATE storage.accounts a SET used_bytes = a.used_bytes + s.total
            FROM (SELECT owner_id, sum(charged) AS total FROM new_rows GROUP BY owner_id) s
            WHERE a.id = s.owner_id AND s.total <> 0;
    END IF;
    RETURN NULL;
END;
$$;
DO $$
DECLARE name TEXT;
BEGIN
    FOREACH name IN ARRAY ARRAY['records','uploads'] LOOP
        EXECUTE format('CREATE TRIGGER usage_insert AFTER INSERT ON storage.%I REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.count_usage()', name);
        EXECUTE format('CREATE TRIGGER usage_update AFTER UPDATE ON storage.%I REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.count_usage()', name);
        EXECUTE format('CREATE TRIGGER usage_delete AFTER DELETE ON storage.%I REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION storage.count_usage()', name);
    END LOOP;
END;
$$;

-- THE rule of access, for every table. `osr.scope` and `osr.account` are set for one transaction
-- by src/access.rs. Without them, nothing is visible.
CREATE VIEW visible.records AS
    SELECT r.* FROM storage.records r
    WHERE CASE current_setting('osr.scope', true)
        WHEN 'reader' THEN r.withdrawn_at IS NULL AND (r.published_at IS NOT NULL
            OR r.owner_id = NULLIF(current_setting('osr.account', true), '')::uuid)
        ELSE FALSE
    END;

-- What a reader is told about the state of a record.
CREATE VIEW visible.access AS
    SELECT r.id, r.kind, jsonb_build_object(
        'state', CASE WHEN r.published_at IS NULL THEN 'private' ELSE 'public' END,
        'contributor', a.name,
        'published_at', r.published_at) AS access
    FROM visible.records r LEFT JOIN storage.accounts a ON a.id = r.owner_id;

CREATE VIEW visible.artifacts AS SELECT t.*, r.access FROM storage.artifacts t JOIN visible.access r ON r.id = t.id AND r.kind = 'artifacts';
CREATE VIEW visible.sources AS SELECT t.*, r.access FROM storage.sources t JOIN visible.access r ON r.id = t.id AND r.kind = 'sources';
CREATE VIEW visible.problems AS SELECT t.*, r.access FROM storage.problems t JOIN visible.access r ON r.id = t.id AND r.kind = 'problems';
CREATE VIEW visible.solutions AS SELECT t.*, r.access FROM storage.solutions t JOIN visible.access r ON r.id = t.id AND r.kind = 'solutions';
CREATE VIEW visible.circuits AS SELECT t.*, r.access FROM storage.circuits t JOIN visible.access r ON r.id = t.id AND r.kind = 'circuits';
CREATE VIEW visible.calibrations AS SELECT t.*, r.access FROM storage.calibrations t JOIN visible.access r ON r.id = t.id AND r.kind = 'calibrations';
CREATE VIEW visible.executions AS SELECT t.*, r.access FROM storage.executions t JOIN visible.access r ON r.id = t.id AND r.kind = 'executions';
CREATE VIEW visible.collections AS SELECT t.*, r.access FROM storage.collections t JOIN visible.access r ON r.id = t.id AND r.kind = 'collections';
CREATE VIEW visible.problem_equivalence AS SELECT t.* FROM storage.problem_equivalence t JOIN visible.records r ON r.id = t.problem_id AND r.kind = 'problems';
CREATE VIEW visible.circuit_forms AS SELECT t.* FROM storage.circuit_forms t JOIN visible.records r ON r.id = t.circuit_id AND r.kind = 'circuits';
CREATE VIEW visible.collection_chunks AS SELECT t.* FROM storage.collection_chunks t JOIN visible.records r ON r.id = t.collection_id AND r.kind = 'collections';
CREATE VIEW visible.collection_sources AS SELECT t.* FROM storage.collection_sources t JOIN visible.records r ON r.id = t.collection_id AND r.kind = 'collections';
CREATE VIEW visible.collection_parents AS SELECT t.* FROM storage.collection_parents t JOIN visible.records r ON r.id = t.collection_id AND r.kind = 'collections';

-- Uploads are never public, not even once their collection is.
CREATE VIEW visible.uploads AS
    SELECT u.* FROM storage.uploads u
    WHERE current_setting('osr.scope', true) = 'reader'
        AND u.owner_id = NULLIF(current_setting('osr.account', true), '')::uuid;
CREATE VIEW visible.upload_chunks AS
    SELECT c.* FROM storage.upload_chunks c JOIN visible.uploads u ON u.id = c.upload_id;
