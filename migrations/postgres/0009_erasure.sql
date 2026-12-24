-- Erasure of public records by the operator, for legal requests and personal data. A withdrawal
-- hides a record and keeps its content; an erasure destroys the content. The entry in the register
-- stays: the ID answers 410 with the reason, and the records that refer to it are still valid.
ALTER TABLE storage.records
    ADD COLUMN erased_at TIMESTAMPTZ,
    ADD CHECK (erased_at IS NULL OR withdrawn_at IS NOT NULL AND idempotency_key IS NULL AND request_hash IS NULL);

-- References lead to the register, where the entry stays, instead of the content.
DO $$
DECLARE link RECORD;
BEGIN
    FOR link IN
        SELECT c.conname AS name, c.conrelid::regclass AS source, a.attname AS col
        FROM pg_constraint c JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = c.conkey[1]
        WHERE c.contype = 'f' AND c.connamespace = 'storage'::regnamespace AND c.confdeltype = 'a'
            AND c.confrelid IN (SELECT format('storage.%I', kind)::regclass FROM unnest(ARRAY[
                'artifacts','sources','problems','solutions','circuits','calibrations','executions','collections'
            ]) kind)
    LOOP
        EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I, ADD FOREIGN KEY (%I) REFERENCES storage.records(id)',
            link.source, link.name, link.col);
    END LOOP;
END;
$$;

-- Kind of the records that a column refers to.
CREATE FUNCTION storage.kind_of(reference TEXT) RETURNS TEXT LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE reference
        WHEN 'artifact_id' THEN 'artifacts'
        WHEN 'fingerprint_artifact_id' THEN 'artifacts'
        WHEN 'source_id' THEN 'sources'
        WHEN 'problem_id' THEN 'problems'
        WHEN 'circuit_id' THEN 'circuits'
        WHEN 'calibration_id' THEN 'calibrations'
        WHEN 'execution_id' THEN 'executions'
        WHEN 'parent_id' THEN 'collections'
        WHEN 'supersedes_id' THEN 'collections'
    END
$$;

-- As in 0007, with two differences: the kind of a reference is checked here, because the foreign
-- keys do not do it any more, and the content of an erased record can be deleted.
CREATE OR REPLACE FUNCTION storage.guard_content() RETURNS trigger LANGUAGE plpgsql AS $$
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
        IF EXISTS (SELECT 1 FROM storage.records WHERE id = changed AND erased_at IS NULL) THEN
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
            WHERE r.id = target AND r.kind = storage.kind_of(TG_ARGV[i]) AND r.withdrawn_at IS NULL
                AND (r.owner_id = owner OR r.published_at IS NOT NULL AND TG_ARGV[i] <> 'supersedes_id'))
        THEN
            RAISE EXCEPTION 'unknown %', TG_ARGV[i] USING ERRCODE = 'OSR01';
        END IF;
    END LOOP;
    RETURN NEW;
END;
$$;

-- As in 0008, and a withdrawn record can be erased once, with the texts that its owner chose.
CREATE OR REPLACE FUNCTION storage.guard_record() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    changing TEXT[] := '{owner_id,published_at,withdrawn_at,withdrawal_reason,charged,publication_id}';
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
        THEN
            RETURN NEW;
        END IF;
    END IF;
    RAISE EXCEPTION 'OSR record % cannot change any more', OLD.id USING ERRCODE = '55000';
END;
$$;

-- An erased record has no content left, whoever marks it as erased.
CREATE FUNCTION storage.erase_content() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE format('DELETE FROM storage.%I WHERE id = $1', NEW.kind) USING NEW.id;
    DELETE FROM storage.uploads WHERE id = NEW.id;
    RETURN NULL;
END;
$$;
CREATE TRIGGER erase AFTER UPDATE ON storage.records FOR EACH ROW
    WHEN (OLD.erased_at IS NULL AND NEW.erased_at IS NOT NULL) EXECUTE FUNCTION storage.erase_content();

ALTER TABLE storage.moderation_log DROP CONSTRAINT moderation_log_action_check,
    ADD CONSTRAINT moderation_log_action_check CHECK (action IN (
        'approve','reject','cancel','withdraw','publish',
        'erase' -- the content of public records, by the operator
    ));
