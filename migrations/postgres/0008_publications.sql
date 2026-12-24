-- Publication after a review. A private record becomes public only as part of a request that a
-- moderator approved, all at once, exactly as it was submitted. The operator can also publish the
-- records that have no owner.
CREATE TABLE storage.publications (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL REFERENCES storage.accounts(id),
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','approved','rejected','withdrawn')),
    note TEXT NOT NULL CHECK (char_length(note) <= 4000),
    licence TEXT NOT NULL CHECK (licence = 'CC-BY-4.0'),
    confirms_rights BOOLEAN NOT NULL CHECK (confirms_rights),
    requested UUID[] NOT NULL, -- what the owner chose
    -- All that would become public, by increasing ID. The IDs stay in the request after a
    -- rejection, even if their owner deletes the records.
    record_ids UUID[] NOT NULL CHECK (cardinality(record_ids) BETWEEN 1 AND 10000),
    digest TEXT NOT NULL, -- see storage.digest
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    decided_at TIMESTAMPTZ,
    decided_by UUID REFERENCES storage.accounts(id),
    reason TEXT CHECK (char_length(reason) BETWEEN 1 AND 4000),
    CHECK ((state = 'pending') = (decided_at IS NULL) AND (decided_at IS NULL) = (decided_by IS NULL)),
    CHECK (state <> 'rejected' OR reason IS NOT NULL)
);
CREATE INDEX publications_owner ON storage.publications(owner_id, created_at DESC, id DESC);
CREATE INDEX publications_state ON storage.publications(state, created_at DESC, id DESC);

-- Who decided what, when and why. Rows are only added.
CREATE TABLE storage.moderation_log (
    id UUID PRIMARY KEY,
    action TEXT NOT NULL CHECK (action IN (
        'approve','reject','cancel', -- a request; its owner cancels it
        'withdraw',                  -- public records
        'publish'                    -- records without an owner
    )),
    actor_id UUID REFERENCES storage.accounts(id), -- NULL: the operator
    publication_id UUID REFERENCES storage.publications(id),
    record_ids UUID[], -- for actions that are not about a request
    own_request BOOLEAN NOT NULL DEFAULT FALSE, -- the actor is the owner of the request
    reason TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    CHECK ((publication_id IS NULL) = (record_ids IS NOT NULL))
);
CREATE INDEX moderation_log_time ON storage.moderation_log(created_at DESC, id DESC);

-- The request that a record is part of, while it is pending and once it was approved.
ALTER TABLE storage.records ADD COLUMN publication_id UUID REFERENCES storage.publications(id);
CREATE INDEX records_publication ON storage.records(publication_id) WHERE publication_id IS NOT NULL;

-- Identifies a set of records and all that can still be added to a private one. The rest of their
-- content never changes, and problem_equivalence is computed by the server from the problem alone.
CREATE FUNCTION storage.digest(ids UUID[]) RETURNS TEXT LANGUAGE sql STABLE AS $$
    SELECT encode(sha256(convert_to(COALESCE(string_agg(line, E'\n' ORDER BY line COLLATE "C"), ''), 'UTF8')), 'hex')
    FROM (
        SELECT concat_ws(' ', r.kind, r.id, a.sha256, f.scheme, f.hash, f.artifact_id, f.outputs) AS line
        FROM storage.records r
        LEFT JOIN storage.artifacts a ON a.id = r.id
        LEFT JOIN storage.circuit_forms f ON f.circuit_id = r.id
        WHERE r.id = ANY(ids)
    ) AS content
$$;

-- A pending record is frozen like a public one: it cannot be deleted, and nothing can be added.
CREATE OR REPLACE FUNCTION storage.can_change(record_id UUID) RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
    SELECT EXISTS (SELECT 1 FROM storage.records r WHERE r.id = record_id
        AND r.owner_id IS NOT NULL AND r.published_at IS NULL AND r.publication_id IS NULL)
$$;

CREATE OR REPLACE FUNCTION storage.guard_record() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    changing CONSTANT TEXT[] := '{owner_id,published_at,withdrawn_at,withdrawal_reason,charged,publication_id}';
    request TEXT; -- state of the request that the record joins or leaves, or was in
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF storage.can_change(OLD.id) THEN
            -- Its metadata is a copy of that of the collection.
            DELETE FROM storage.uploads WHERE id = OLD.id;
            RETURN OLD;
        END IF;
    ELSIF to_jsonb(NEW) - changing = to_jsonb(OLD) - changing THEN
        IF NEW.publication_id IS NOT NULL OR OLD.publication_id IS NOT NULL THEN
            SELECT state INTO request FROM storage.publications
                WHERE id = COALESCE(NEW.publication_id, OLD.publication_id);
        END IF;
        IF (NEW.owner_id IS NOT DISTINCT FROM OLD.owner_id
                OR OLD.owner_id IS NULL AND OLD.published_at IS NULL)
            AND (NEW.publication_id IS NOT DISTINCT FROM OLD.publication_id
                -- `check_members` checks that the request has this record.
                OR OLD.publication_id IS NULL AND storage.can_change(OLD.id) AND request = 'pending'
                OR NEW.publication_id IS NULL AND OLD.published_at IS NULL AND request IN ('rejected','withdrawn'))
            AND (NEW.published_at IS NOT DISTINCT FROM OLD.published_at
                OR OLD.published_at IS NULL AND (request = 'approved'
                    OR NEW.owner_id IS NULL AND NEW.publication_id IS NULL))
            AND ((NEW.withdrawn_at, NEW.withdrawal_reason) IS NOT DISTINCT FROM (OLD.withdrawn_at, OLD.withdrawal_reason)
                OR OLD.withdrawn_at IS NULL AND OLD.published_at IS NOT NULL)
        THEN
            RETURN NEW;
        END IF;
    END IF;
    RAISE EXCEPTION 'OSR record % cannot change any more', OLD.id USING ERRCODE = '55000';
END;
$$;

-- A record can only join a request that lists it.
CREATE FUNCTION storage.check_members() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (
        SELECT publication_id, id FROM new_rows WHERE publication_id IS NOT NULL
        EXCEPT
        SELECT p.id, unnest(p.record_ids) FROM storage.publications p
            WHERE p.id IN (SELECT publication_id FROM new_rows)
    ) THEN
        RAISE EXCEPTION 'OSR requests cannot grow' USING ERRCODE = '55000';
    END IF;
    RETURN NULL;
END;
$$;
CREATE TRIGGER members AFTER UPDATE ON storage.records REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION storage.check_members();

-- A request is decided once, and nothing else changes in it.
CREATE FUNCTION storage.guard_publication() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    deciding CONSTANT TEXT[] := '{state,decided_at,decided_by,reason}';
BEGIN
    IF TG_OP = 'UPDATE' AND OLD.state = 'pending' AND NEW.state <> 'pending'
        AND to_jsonb(NEW) - deciding = to_jsonb(OLD) - deciding
    THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'OSR request % cannot change', OLD.id USING ERRCODE = '55000';
END;
$$;
CREATE TRIGGER guard BEFORE UPDATE OR DELETE ON storage.publications
    FOR EACH ROW EXECUTE FUNCTION storage.guard_publication();
CREATE TRIGGER keep BEFORE TRUNCATE ON storage.publications
    FOR EACH STATEMENT EXECUTE FUNCTION storage.reject_change();
CREATE TRIGGER guard BEFORE UPDATE OR DELETE ON storage.moderation_log
    FOR EACH ROW EXECUTE FUNCTION storage.reject_change();
CREATE TRIGGER keep BEFORE TRUNCATE ON storage.moderation_log
    FOR EACH STATEMENT EXECUTE FUNCTION storage.reject_change();

-- What a request says is true when the transaction that creates or decides it ends: its records
-- are exactly those of the list, with the reviewed content, all public or none. What they refer to
-- is part of the request or public.
CREATE FUNCTION storage.check_publication() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    found RECORD;
BEGIN
    SELECT COALESCE(array_agg(r.id ORDER BY r.id), '{}') AS ids, count(r.published_at) AS published,
        COALESCE(bool_and(r.owner_id = NEW.owner_id), TRUE) AS owned
        INTO found FROM storage.records r WHERE r.publication_id = NEW.id;
    IF NEW.state IN ('rejected','withdrawn') THEN
        IF cardinality(found.ids) = 0 THEN RETURN NULL; END IF;
    ELSIF found.ids = NEW.record_ids AND found.owned
        AND found.published = (CASE NEW.state WHEN 'approved' THEN cardinality(found.ids) ELSE 0 END)
        AND NEW.digest = storage.digest(NEW.record_ids)
        AND NOT EXISTS (
            WITH used AS MATERIALIZED (
                SELECT DISTINCT target FROM storage.links WHERE source = ANY(NEW.record_ids))
            SELECT 1 FROM used JOIN storage.records r ON r.id = used.target
            WHERE r.publication_id IS DISTINCT FROM NEW.id
                AND (r.published_at IS NULL OR r.withdrawn_at IS NOT NULL))
    THEN
        RETURN NULL;
    END IF;
    RAISE EXCEPTION 'OSR request % differs from its records', NEW.id USING ERRCODE = '55000';
END;
$$;
CREATE CONSTRAINT TRIGGER consistent AFTER INSERT OR UPDATE ON storage.publications
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION storage.check_publication();

-- THE rule of access, with a second kind of caller: a moderator who reviews. `osr.request` is then
-- the only request whose records can be read before they are public. A record keeps its request
-- without being public only while the request is pending.
CREATE OR REPLACE VIEW visible.records AS
    SELECT r.* FROM storage.records r
    WHERE CASE current_setting('osr.scope', true)
        WHEN 'reader' THEN r.withdrawn_at IS NULL AND (r.published_at IS NOT NULL
            OR r.owner_id = NULLIF(current_setting('osr.account', true), '')::uuid)
        WHEN 'moderator' THEN r.withdrawn_at IS NULL AND (r.published_at IS NOT NULL
            OR r.publication_id = NULLIF(current_setting('osr.request', true), '')::uuid)
        ELSE FALSE
    END;

CREATE OR REPLACE VIEW visible.access AS
    SELECT r.id, r.kind, jsonb_build_object(
        'state', CASE WHEN r.published_at IS NOT NULL THEN 'public'
            WHEN r.publication_id IS NOT NULL THEN 'pending' ELSE 'private' END,
        'contributor', a.name,
        'published_at', r.published_at)
        || CASE WHEN r.published_at IS NOT NULL AND p.decided_by = p.owner_id
            THEN '{"approved_by_contributor": true}' ELSE '{}'::jsonb END
        || CASE WHEN r.published_at IS NULL AND r.publication_id IS NOT NULL
            THEN jsonb_build_object('request_id', r.publication_id) ELSE '{}'::jsonb END AS access
    FROM visible.records r LEFT JOIN storage.accounts a ON a.id = r.owner_id
        LEFT JOIN storage.publications p ON p.id = r.publication_id;

-- Requests: those of the caller, or all of them for a moderator. What was not approved is private
-- again, and so is what its owner wrote about it.
CREATE VIEW visible.publications AS
    SELECT p.id, p.owner_id, p.state, p.licence, p.created_at, p.decided_at, p.reason, p.digest,
        COALESCE(p.decided_by = p.owner_id AND p.state <> 'withdrawn', FALSE) AS decided_by_contributor,
        cardinality(p.record_ids) AS n_records, a.name AS contributor,
        CASE WHEN open.readable THEN p.note END AS note,
        CASE WHEN open.readable THEN p.requested END AS requested,
        CASE WHEN open.readable THEN p.record_ids END AS record_ids
    FROM storage.publications p JOIN storage.accounts a ON a.id = p.owner_id
        CROSS JOIN LATERAL (SELECT current_setting('osr.scope', true) = 'reader'
            OR p.state IN ('pending','approved') AS readable) open
    WHERE CASE current_setting('osr.scope', true)
        WHEN 'reader' THEN p.owner_id = NULLIF(current_setting('osr.account', true), '')::uuid
        WHEN 'moderator' THEN TRUE
        ELSE FALSE
    END;

CREATE VIEW visible.moderation_log AS
    SELECT l.id, l.action, l.publication_id, l.record_ids, l.own_request, l.reason, l.created_at,
        a.name AS actor, o.name AS contributor
    FROM storage.moderation_log l LEFT JOIN storage.accounts a ON a.id = l.actor_id
        LEFT JOIN storage.publications p ON p.id = l.publication_id
        LEFT JOIN storage.accounts o ON o.id = p.owner_id
    WHERE COALESCE(current_setting('osr.scope', true) = 'moderator', FALSE);
