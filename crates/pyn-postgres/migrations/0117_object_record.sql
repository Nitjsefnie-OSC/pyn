-- One record of every object a repository stores (decision #2526): when it was recorded and first named by a commit,
-- the path that first made the repository keep it, and for a large file the packed list of its pieces.
-- An older server may still write while this runs. Waiting for these tables one at a time deadlocks with its forks and
-- deletes, which take them in another order, so all are taken at once or none, trying again for up to a minute.
DO $$
BEGIN
    FOR attempt IN 1..600 LOOP
        BEGIN
            LOCK TABLE lfs_objects, repo_objects, failed_uploads IN ACCESS EXCLUSIVE MODE NOWAIT;
            EXIT;
        EXCEPTION WHEN lock_not_available THEN
            IF attempt = 600 THEN
                RAISE;
            END IF;
            PERFORM pg_sleep(0.1);
        END;
    END LOOP;
END $$;

ALTER TABLE repo_objects
    ADD COLUMN recorded_at timestamptz NOT NULL DEFAULT now(),
    ADD COLUMN named_at    timestamptz,
    ADD COLUMN first_path  text,
    ADD COLUMN chunks      bytea,
    ADD CONSTRAINT repo_objects_size_check   CHECK (size >= 0) NOT VALID,
    ADD CONSTRAINT repo_objects_named_check  CHECK (named_at IS NULL OR first_path IS NOT NULL) NOT VALID,
    ADD CONSTRAINT repo_objects_chunks_check CHECK (octet_length(chunks) > 0 AND octet_length(chunks) % 32 = 0) NOT VALID;
ALTER TABLE repo_objects ALTER COLUMN chunks SET STORAGE EXTERNAL;

ALTER TABLE lfs_objects
    ADD COLUMN chunks bytea,
    ADD CONSTRAINT lfs_objects_chunks_check CHECK (octet_length(chunks) > 0 AND octet_length(chunks) % 32 = 0) NOT VALID;
ALTER TABLE lfs_objects ALTER COLUMN chunks SET STORAGE EXTERNAL;

CREATE TABLE lfs_chunks (
    repo text   NOT NULL,
    id   text   NOT NULL,
    size bigint NOT NULL CHECK (size >= 0),
    PRIMARY KEY (repo, id)
);

-- Totals kept by the statement triggers below; a repository without a row holds nothing recorded.
CREATE TABLE repo_storage (
    repo           text   PRIMARY KEY,
    named_bytes    bigint NOT NULL DEFAULT 0 CHECK (named_bytes >= 0),
    unnamed_bytes  bigint NOT NULL DEFAULT 0 CHECK (unnamed_bytes >= 0),
    lfs_bytes      bigint NOT NULL DEFAULT 0 CHECK (lfs_bytes >= 0),
    leftover_bytes bigint NOT NULL DEFAULT 0 CHECK (leftover_bytes >= 0),
    pieces_read_at timestamptz DEFAULT now()
);

-- The tables are locked since the top; nothing may write between these sums and the triggers.
-- Content counts once: a row with a list of pieces counts 0 because its pieces count; a row counts as named
-- once a path first made the repository keep it.
INSERT INTO repo_storage (repo, named_bytes, unnamed_bytes, lfs_bytes, leftover_bytes, pieces_read_at)
SELECT t.repo,
       COALESCE((SELECT SUM(o.size) FROM repo_objects o WHERE o.repo = t.repo AND o.chunks IS NULL AND o.first_path IS NOT NULL), 0),
       COALESCE((SELECT SUM(o.size) FROM repo_objects o WHERE o.repo = t.repo AND o.chunks IS NULL AND o.first_path IS NULL), 0),
       COALESCE((SELECT SUM(l.size) FROM lfs_objects l WHERE l.repo = t.repo AND l.chunks IS NULL), 0),
       COALESCE((SELECT SUM(f.bytes) FROM failed_uploads f WHERE f.repo = t.repo), 0),
       NULL
FROM (SELECT id AS repo FROM repositories
      UNION SELECT repo FROM repo_objects UNION SELECT repo FROM lfs_objects UNION SELECT repo FROM failed_uploads) t;

CREATE FUNCTION repo_objects_totals() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        INSERT INTO repo_storage AS s (repo, named_bytes, unnamed_bytes)
        SELECT repo,
               COALESCE(SUM(size) FILTER (WHERE chunks IS NULL AND first_path IS NOT NULL), 0)::bigint,
               COALESCE(SUM(size) FILTER (WHERE chunks IS NULL AND first_path IS NULL), 0)::bigint
        FROM new_rows GROUP BY repo ORDER BY repo
        ON CONFLICT (repo) DO UPDATE SET named_bytes = s.named_bytes + EXCLUDED.named_bytes,
                                         unnamed_bytes = s.unnamed_bytes + EXCLUDED.unnamed_bytes;
    ELSIF TG_OP = 'DELETE' THEN
        PERFORM 1 FROM repo_storage WHERE repo IN (SELECT repo FROM old_rows) ORDER BY repo FOR UPDATE;
        UPDATE repo_storage s SET named_bytes = s.named_bytes - d.n, unnamed_bytes = s.unnamed_bytes - d.u
        FROM (SELECT repo,
                     COALESCE(SUM(size) FILTER (WHERE chunks IS NULL AND first_path IS NOT NULL), 0)::bigint AS n,
                     COALESCE(SUM(size) FILTER (WHERE chunks IS NULL AND first_path IS NULL), 0)::bigint AS u
              FROM old_rows GROUP BY repo) d
        WHERE s.repo = d.repo;
    ELSE
        PERFORM 1 FROM repo_storage WHERE repo IN (SELECT repo FROM new_rows) ORDER BY repo FOR UPDATE;
        UPDATE repo_storage s SET named_bytes = s.named_bytes + d.n, unnamed_bytes = s.unnamed_bytes + d.u
        FROM (SELECT repo, SUM(n)::bigint AS n, SUM(u)::bigint AS u FROM (
                  SELECT repo,
                         COALESCE(SUM(size) FILTER (WHERE chunks IS NULL AND first_path IS NOT NULL), 0) AS n,
                         COALESCE(SUM(size) FILTER (WHERE chunks IS NULL AND first_path IS NULL), 0) AS u
                  FROM new_rows GROUP BY repo
                  UNION ALL
                  SELECT repo,
                         -COALESCE(SUM(size) FILTER (WHERE chunks IS NULL AND first_path IS NOT NULL), 0),
                         -COALESCE(SUM(size) FILTER (WHERE chunks IS NULL AND first_path IS NULL), 0)
                  FROM old_rows GROUP BY repo) x GROUP BY repo) d
        WHERE s.repo = d.repo AND (d.n <> 0 OR d.u <> 0);
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION lfs_objects_totals() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        INSERT INTO repo_storage AS s (repo, lfs_bytes)
        SELECT repo, COALESCE(SUM(size) FILTER (WHERE chunks IS NULL), 0)::bigint
        FROM new_rows GROUP BY repo ORDER BY repo
        ON CONFLICT (repo) DO UPDATE SET lfs_bytes = s.lfs_bytes + EXCLUDED.lfs_bytes;
    ELSIF TG_OP = 'DELETE' THEN
        PERFORM 1 FROM repo_storage WHERE repo IN (SELECT repo FROM old_rows) ORDER BY repo FOR UPDATE;
        UPDATE repo_storage s SET lfs_bytes = s.lfs_bytes - d.n
        FROM (SELECT repo, COALESCE(SUM(size) FILTER (WHERE chunks IS NULL), 0)::bigint AS n
              FROM old_rows GROUP BY repo) d
        WHERE s.repo = d.repo;
    ELSE
        PERFORM 1 FROM repo_storage WHERE repo IN (SELECT repo FROM new_rows) ORDER BY repo FOR UPDATE;
        UPDATE repo_storage s SET lfs_bytes = s.lfs_bytes + d.n
        FROM (SELECT repo, SUM(n)::bigint AS n FROM (
                  SELECT repo, COALESCE(SUM(size) FILTER (WHERE chunks IS NULL), 0) AS n FROM new_rows GROUP BY repo
                  UNION ALL
                  SELECT repo, -COALESCE(SUM(size) FILTER (WHERE chunks IS NULL), 0) FROM old_rows GROUP BY repo) x
              GROUP BY repo) d
        WHERE s.repo = d.repo AND d.n <> 0;
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION lfs_chunks_totals() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        INSERT INTO repo_storage AS s (repo, lfs_bytes)
        SELECT repo, SUM(size)::bigint FROM new_rows GROUP BY repo ORDER BY repo
        ON CONFLICT (repo) DO UPDATE SET lfs_bytes = s.lfs_bytes + EXCLUDED.lfs_bytes;
    ELSE
        PERFORM 1 FROM repo_storage WHERE repo IN (SELECT repo FROM old_rows) ORDER BY repo FOR UPDATE;
        UPDATE repo_storage s SET lfs_bytes = s.lfs_bytes - d.n
        FROM (SELECT repo, SUM(size)::bigint AS n FROM old_rows GROUP BY repo) d
        WHERE s.repo = d.repo;
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION failed_uploads_totals() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        INSERT INTO repo_storage AS s (repo, leftover_bytes)
        SELECT repo, SUM(bytes)::bigint FROM new_rows GROUP BY repo ORDER BY repo
        ON CONFLICT (repo) DO UPDATE SET leftover_bytes = s.leftover_bytes + EXCLUDED.leftover_bytes;
    ELSE
        PERFORM 1 FROM repo_storage WHERE repo IN (SELECT repo FROM old_rows) ORDER BY repo FOR UPDATE;
        UPDATE repo_storage s SET leftover_bytes = s.leftover_bytes - d.n
        FROM (SELECT repo, SUM(bytes)::bigint AS n FROM old_rows GROUP BY repo) d
        WHERE s.repo = d.repo;
    END IF;
    RETURN NULL;
END $$;

CREATE TRIGGER repo_objects_totals_insert AFTER INSERT ON repo_objects
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION repo_objects_totals();
CREATE TRIGGER repo_objects_totals_update AFTER UPDATE ON repo_objects
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION repo_objects_totals();
CREATE TRIGGER repo_objects_totals_delete AFTER DELETE ON repo_objects
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION repo_objects_totals();

CREATE TRIGGER lfs_objects_totals_insert AFTER INSERT ON lfs_objects
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION lfs_objects_totals();
CREATE TRIGGER lfs_objects_totals_update AFTER UPDATE ON lfs_objects
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION lfs_objects_totals();
CREATE TRIGGER lfs_objects_totals_delete AFTER DELETE ON lfs_objects
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION lfs_objects_totals();

CREATE TRIGGER lfs_chunks_totals_insert AFTER INSERT ON lfs_chunks
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION lfs_chunks_totals();
CREATE TRIGGER lfs_chunks_totals_delete AFTER DELETE ON lfs_chunks
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION lfs_chunks_totals();

CREATE TRIGGER failed_uploads_totals_insert AFTER INSERT ON failed_uploads
    REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION failed_uploads_totals();
CREATE TRIGGER failed_uploads_totals_delete AFTER DELETE ON failed_uploads
    REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION failed_uploads_totals();
