-- Uploads are public by default. A record that its owner does not keep private waits for a review
-- from the moment it is stored. When moderators look at the uploads, those of each account become
-- one automatic request, which is frozen, reviewed and decided like any other.
ALTER TABLE storage.records
    ADD COLUMN waiting BOOLEAN NOT NULL DEFAULT FALSE,
    ADD CHECK (NOT waiting OR (owner_id IS NOT NULL AND published_at IS NULL AND publication_id IS NULL));
CREATE INDEX records_waiting ON storage.records(owner_id, created_at, id) WHERE waiting;

-- What the collection will be. Uploads in progress started without this choice.
ALTER TABLE storage.uploads ADD COLUMN private BOOLEAN NOT NULL DEFAULT TRUE;
ALTER TABLE storage.uploads ALTER COLUMN private DROP DEFAULT;

-- Made by the server from what an account uploaded, and not by its owner.
ALTER TABLE storage.publications ADD COLUMN automatic BOOLEAN NOT NULL DEFAULT FALSE;
-- One at a time for each account: what is uploaded during a review waits for the next one.
CREATE UNIQUE INDEX publications_automatic ON storage.publications(owner_id)
    WHERE automatic AND state = 'pending';

-- As in 0009, and a record that would be public cannot refer to one that its owner keeps private.
CREATE OR REPLACE FUNCTION storage.guard_content() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    content RECORD;
    changed UUID;
    source storage.records;
    target storage.records;
    reference UUID;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        RAISE EXCEPTION 'OSR records are immutable; create a new version' USING ERRCODE = '55000';
    END IF;
    IF TG_OP = 'DELETE' THEN content := OLD; ELSE content := NEW; END IF;
    EXECUTE format('SELECT ($1).%I', TG_ARGV[0]) INTO changed USING content;
    IF TG_OP = 'DELETE' THEN
        IF EXISTS (SELECT 1 FROM storage.records WHERE id = changed AND erased_at IS NULL) THEN
            RAISE EXCEPTION 'OSR records are deleted as a whole' USING ERRCODE = '55000';
        END IF;
        RETURN OLD;
    END IF;
    IF NOT storage.can_change(changed) THEN
        RAISE EXCEPTION 'OSR record % cannot change any more', changed USING ERRCODE = '55000';
    END IF;
    SELECT * INTO source FROM storage.records WHERE id = changed;
    FOR i IN 1 .. TG_NARGS - 1 LOOP
        EXECUTE format('SELECT ($1).%I', TG_ARGV[i]) INTO reference USING content;
        CONTINUE WHEN reference IS NULL;
        -- The same message whether the target is private or does not exist. Only the owner of a
        -- result can correct it.
        SELECT * INTO target FROM storage.records r
            WHERE r.id = reference AND r.kind = storage.kind_of(TG_ARGV[i]) AND r.withdrawn_at IS NULL
                AND (r.owner_id = source.owner_id OR r.published_at IS NOT NULL AND TG_ARGV[i] <> 'supersedes_id');
        IF NOT FOUND THEN
            RAISE EXCEPTION 'unknown %', TG_ARGV[i] USING ERRCODE = 'OSR01';
        END IF;
        IF source.waiting AND NOT target.waiting AND target.publication_id IS NULL AND target.published_at IS NULL THEN
            RAISE EXCEPTION '% % is private, so what refers to it cannot be public: ask for its publication first, or keep this private too', TG_ARGV[i], reference
                USING ERRCODE = 'OSR02';
        END IF;
    END LOOP;
    RETURN NEW;
END;
$$;

-- As in 0009, and a private record can start or stop to wait for a review.
CREATE OR REPLACE FUNCTION storage.guard_record() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    changing TEXT[] := '{owner_id,published_at,withdrawn_at,withdrawal_reason,charged,publication_id,waiting}';
    request TEXT; -- state of the request that the record joins or leaves, or was in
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
            AND (OLD.waiting OR NOT NEW.waiting OR storage.can_change(OLD.id))
        THEN
            RETURN NEW;
        END IF;
    END IF;
    RAISE EXCEPTION 'OSR record % cannot change any more', OLD.id USING ERRCODE = '55000';
END;
$$;

-- The views list the new columns. The rule of access is the same: only its owner can read a record
-- that waits, and then the moderator who reviews its request.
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
            WHEN r.waiting OR r.publication_id IS NOT NULL THEN 'pending' ELSE 'private' END,
        'contributor', a.name,
        'published_at', r.published_at)
        || CASE WHEN r.published_at IS NOT NULL AND p.decided_by = p.owner_id
            THEN '{"approved_by_contributor": true}' ELSE '{}'::jsonb END
        || CASE WHEN r.published_at IS NULL AND r.publication_id IS NOT NULL
            THEN jsonb_build_object('request_id', r.publication_id) ELSE '{}'::jsonb END AS access
    FROM visible.records r LEFT JOIN storage.accounts a ON a.id = r.owner_id
        LEFT JOIN storage.publications p ON p.id = r.publication_id;

CREATE OR REPLACE VIEW visible.uploads AS
    SELECT u.* FROM storage.uploads u
    WHERE current_setting('osr.scope', true) = 'reader'
        AND u.owner_id = NULLIF(current_setting('osr.account', true), '')::uuid;

CREATE OR REPLACE VIEW visible.publications AS
    SELECT p.id, p.owner_id, p.state, p.licence, p.created_at, p.decided_at, p.reason, p.digest,
        COALESCE(p.decided_by = p.owner_id AND p.state <> 'withdrawn', FALSE) AS decided_by_contributor,
        cardinality(p.record_ids) AS n_records, a.name AS contributor,
        CASE WHEN open.readable THEN p.note END AS note,
        CASE WHEN open.readable THEN p.requested END AS requested,
        CASE WHEN open.readable THEN p.record_ids END AS record_ids,
        p.automatic
    FROM storage.publications p JOIN storage.accounts a ON a.id = p.owner_id
        CROSS JOIN LATERAL (SELECT current_setting('osr.scope', true) = 'reader'
            OR p.state IN ('pending','approved') AS readable) open
    WHERE CASE current_setting('osr.scope', true)
        WHEN 'reader' THEN p.owner_id = NULLIF(current_setting('osr.account', true), '')::uuid
        WHEN 'moderator' THEN TRUE
        ELSE FALSE
    END;
