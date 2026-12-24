-- A moderator can approve a request without some of its records, which are private again. An
-- account can upload a lot before a review, and one mistake should not hold back the rest.
ALTER TABLE storage.publications
    ADD COLUMN left_out UUID[] NOT NULL DEFAULT '{}', -- by increasing ID
    ADD CHECK (left_out <@ record_ids),
    ADD CHECK (cardinality(left_out) = 0
        OR state = 'approved' AND reason IS NOT NULL AND cardinality(left_out) < cardinality(record_ids));

-- What a request makes public, or would.
CREATE FUNCTION storage.kept(record_ids UUID[], left_out UUID[]) RETURNS UUID[] LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE WHEN cardinality(left_out) = 0 THEN record_ids
        ELSE ARRAY(SELECT unnest(record_ids) EXCEPT SELECT unnest(left_out) ORDER BY 1) END
$$;

-- As in 0008, and the decision says what is left out.
CREATE OR REPLACE FUNCTION storage.guard_publication() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    deciding CONSTANT TEXT[] := '{state,decided_at,decided_by,reason,left_out}';
BEGIN
    IF TG_OP = 'UPDATE' AND OLD.state = 'pending' AND NEW.state <> 'pending'
        AND to_jsonb(NEW) - deciding = to_jsonb(OLD) - deciding
    THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'OSR request % cannot change', OLD.id USING ERRCODE = '55000';
END;
$$;

-- As in 0008, without what is left out. The digest is still that of all that was reviewed.
CREATE OR REPLACE FUNCTION storage.check_publication() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    found RECORD;
    kept UUID[] := storage.kept(NEW.record_ids, NEW.left_out);
BEGIN
    SELECT COALESCE(array_agg(r.id ORDER BY r.id), '{}') AS ids, count(r.published_at) AS published,
        COALESCE(bool_and(r.owner_id = NEW.owner_id), TRUE) AS owned
        INTO found FROM storage.records r WHERE r.publication_id = NEW.id;
    IF NEW.state IN ('rejected','withdrawn') THEN
        IF cardinality(found.ids) = 0 THEN RETURN NULL; END IF;
    ELSIF found.ids = kept AND found.owned
        AND found.published = (CASE NEW.state WHEN 'approved' THEN cardinality(found.ids) ELSE 0 END)
        AND NEW.digest = storage.digest(NEW.record_ids)
        AND NOT EXISTS (
            WITH used AS MATERIALIZED (
                SELECT DISTINCT target FROM storage.links WHERE source = ANY(kept))
            SELECT 1 FROM used JOIN storage.records r ON r.id = used.target
            WHERE r.publication_id IS DISTINCT FROM NEW.id
                AND (r.published_at IS NULL OR r.withdrawn_at IS NOT NULL))
    THEN
        RETURN NULL;
    END IF;
    RAISE EXCEPTION 'OSR request % differs from its records', NEW.id USING ERRCODE = '55000';
END;
$$;

-- As in 0010, and a record that is left out leaves its request.
CREATE OR REPLACE FUNCTION storage.guard_record() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    changing TEXT[] := '{owner_id,published_at,withdrawn_at,withdrawal_reason,charged,publication_id,waiting}';
    request TEXT; -- state of the request that the record joins or leaves, or was in
    refused BOOLEAN; -- by this request
BEGIN
    IF TG_OP = 'UPDATE' AND OLD.erased_at IS NULL AND NEW.erased_at IS NOT NULL THEN
        changing := changing || '{erased_at,idempotency_key,request_hash}';
    END IF;
    IF TG_OP = 'DELETE' THEN
        IF storage.can_change(OLD.id) THEN
            -- Its metadata is a copy of that of the collection.
            DELETE FROM storage.uploads WHERE id = OLD.id;
            RETURN OLD;
        END IF;
    ELSIF to_jsonb(NEW) - changing = to_jsonb(OLD) - changing THEN
        IF NEW.publication_id IS NOT NULL OR OLD.publication_id IS NOT NULL THEN
            SELECT state, state IN ('rejected','withdrawn') OR OLD.id = ANY(left_out) INTO request, refused
                FROM storage.publications WHERE id = COALESCE(NEW.publication_id, OLD.publication_id);
        END IF;
        IF (NEW.owner_id IS NOT DISTINCT FROM OLD.owner_id
                OR OLD.owner_id IS NULL AND OLD.published_at IS NULL)
            AND (NEW.publication_id IS NOT DISTINCT FROM OLD.publication_id
                -- `check_members` checks that the request has this record.
                OR OLD.publication_id IS NULL AND storage.can_change(OLD.id) AND request = 'pending'
                OR NEW.publication_id IS NULL AND OLD.published_at IS NULL AND refused)
            AND (NEW.published_at IS NOT DISTINCT FROM OLD.published_at
                OR OLD.published_at IS NULL AND (request = 'approved' AND NOT refused
                    OR NEW.owner_id IS NULL AND NEW.publication_id IS NULL))
            AND ((NEW.withdrawn_at, NEW.withdrawal_reason) IS NOT DISTINCT FROM (OLD.withdrawn_at, OLD.withdrawal_reason)
                OR OLD.withdrawn_at IS NULL AND OLD.published_at IS NOT NULL)
            AND (OLD.waiting OR NOT NEW.waiting OR storage.can_change(OLD.id))
        THEN
            RETURN NEW;
        END IF;
    END IF;
    RAISE EXCEPTION 'OSR record % cannot change any more', OLD.id USING ERRCODE = '55000';
END;
$$;

-- What was left out is private: the moderators only see how many records there were.
CREATE OR REPLACE VIEW visible.publications AS
    SELECT p.id, p.owner_id, p.state, p.licence, p.created_at, p.decided_at, p.reason, p.digest,
        COALESCE(p.decided_by = p.owner_id AND p.state <> 'withdrawn', FALSE) AS decided_by_contributor,
        cardinality(p.record_ids) - cardinality(p.left_out) AS n_records, a.name AS contributor,
        CASE WHEN open.readable THEN p.note END AS note,
        CASE WHEN open.own THEN p.requested
            WHEN open.readable THEN storage.kept(p.requested, p.left_out) END AS requested,
        CASE WHEN open.readable THEN storage.kept(p.record_ids, p.left_out) END AS record_ids,
        p.automatic,
        CASE WHEN open.own THEN p.left_out END AS left_out,
        cardinality(p.left_out) AS n_left_out
    FROM storage.publications p JOIN storage.accounts a ON a.id = p.owner_id
        CROSS JOIN LATERAL (SELECT current_setting('osr.scope', true) = 'reader' AS own,
            current_setting('osr.scope', true) = 'reader' OR p.state IN ('pending','approved') AS readable) open
    WHERE CASE current_setting('osr.scope', true)
        WHEN 'reader' THEN p.owner_id = NULLIF(current_setting('osr.account', true), '')::uuid
        WHEN 'moderator' THEN TRUE
        ELSE FALSE
    END;
