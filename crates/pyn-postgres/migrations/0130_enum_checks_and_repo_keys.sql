-- no-transaction
-- Constraints are added NOT VALID, which checks every new write at once and scans nothing under lock; 0131 validates them.
-- The release before this one writes only the values below, and deletes a repository's rows before the repository.
-- Each step takes one lock at a time, never waiting for a second while holding one (an older server writes tables in
-- either order), and commits before the next. A step that cannot get its lock in a few seconds starts over.
DO $$
DECLARE
    steps text[] := ARRAY[
        'memberships', 'ALTER TABLE memberships ADD CONSTRAINT memberships_role_check CHECK (role IN (''reader'', ''writer'', ''maintainer'', ''admin'')) NOT VALID', 'memberships_role_check', 'plain',
        'users', 'ALTER TABLE users ADD CONSTRAINT users_kind_check CHECK (kind IN (''user'', ''org'')) NOT VALID, ADD CONSTRAINT users_signup_check CHECK (signup IN (''pending_verification'', ''pending_approval'', ''active'')) NOT VALID', 'users_kind_check', 'plain',
        'repositories', 'ALTER TABLE repositories ADD CONSTRAINT repositories_visibility_check CHECK (visibility IN (''public'', ''private'')) NOT VALID, ADD CONSTRAINT repositories_object_format_check CHECK (object_format IN (''sha1'', ''sha256'')) NOT VALID', 'repositories_visibility_check', 'plain',
        'tokens', 'ALTER TABLE tokens ADD CONSTRAINT tokens_repo_access_check CHECK (repo_access IN (''public'', ''all'', ''selected'')) NOT VALID', 'tokens_repo_access_check', 'plain',
        'locks', 'ALTER TABLE locks ADD CONSTRAINT locks_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID', 'locks_repo_fk', 'fk',
        'revisions', 'ALTER TABLE revisions ADD CONSTRAINT revisions_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID', 'revisions_repo_fk', 'fk',
        'path_keys', 'ALTER TABLE path_keys ADD CONSTRAINT path_keys_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID', 'path_keys_repo_fk', 'fk',
        'repo_commits', 'ALTER TABLE repo_commits ADD CONSTRAINT repo_commits_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID', 'repo_commits_repo_fk', 'fk',
        'commits', 'ALTER TABLE commits ADD CONSTRAINT commits_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID', 'commits_repo_fk', 'fk',
        'commit_pointers', 'ALTER TABLE commit_pointers ADD CONSTRAINT commit_pointers_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID', 'commit_pointers_repo_fk', 'fk',
        'branches', 'ALTER TABLE branches ADD CONSTRAINT branches_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID', 'branches_repo_fk', 'fk',
        'trees', 'ALTER TABLE trees ADD CONSTRAINT trees_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID', 'trees_repo_fk', 'fk',
        'repo_objects', 'ALTER TABLE repo_objects ADD CONSTRAINT repo_objects_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID', 'repo_objects_repo_fk', 'fk',
        'lfs_objects', 'ALTER TABLE lfs_objects ADD CONSTRAINT lfs_objects_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID', 'lfs_objects_repo_fk', 'fk',
        'pull_requests', 'ALTER TABLE pull_requests ADD CONSTRAINT pull_requests_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID', 'pull_requests_repo_fk', 'fk'
    ];
    i int;
    attempt int;
    done boolean;
    tbl text;
    ddl text;
    guard text;
    fk boolean;
BEGIN
    FOR i IN 0..(array_length(steps, 1) / 4 - 1) LOOP
        tbl := steps[i * 4 + 1];
        ddl := steps[i * 4 + 2];
        guard := steps[i * 4 + 3];
        fk := steps[i * 4 + 4] = 'fk';
        attempt := 0;
        LOOP
            attempt := attempt + 1;
            done := false;
            BEGIN
                PERFORM set_config('lock_timeout',
                    (extract(epoch FROM current_setting('deadlock_timeout')::interval + interval '2 seconds') * 1000)::int || 'ms', true);
                IF guard <> '' AND EXISTS (SELECT 1 FROM pg_constraint WHERE conname = guard AND conrelid = to_regclass(tbl)) THEN
                    done := true;
                ELSIF fk THEN
                    EXECUTE format('LOCK TABLE %I IN SHARE ROW EXCLUSIVE MODE', tbl);
                    LOCK TABLE repositories IN SHARE ROW EXCLUSIVE MODE NOWAIT;
                    EXECUTE ddl;
                    done := true;
                ELSE
                    EXECUTE format('LOCK TABLE %I IN ACCESS EXCLUSIVE MODE', tbl);
                    EXECUTE ddl;
                    done := true;
                END IF;
            EXCEPTION WHEN lock_not_available THEN
                done := false;
            END;
            COMMIT;
            EXIT WHEN done;
            IF attempt >= 120 THEN
                RAISE EXCEPTION 'could not lock % for % after % attempts', tbl, left(ddl, 60), attempt;
            END IF;
            PERFORM pg_sleep(least(0.2 * attempt, 5));
        END LOOP;
    END LOOP;
END $$;
