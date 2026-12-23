-- no-transaction
-- Validation holds no lock that blocks writes and commits per constraint. A constraint that existing rows violate stays
-- NOT VALID, which still checks every new row, and is reported so the rows can be repaired by hand (see docs/deployment).
DO $$
DECLARE
    names text[] := ARRAY['memberships_role_check', 'users_kind_check', 'users_signup_check', 'repositories_visibility_check',
                          'repositories_object_format_check', 'tokens_repo_access_check',
                          'locks_repo_fk', 'revisions_repo_fk', 'path_keys_repo_fk', 'repo_commits_repo_fk', 'commits_repo_fk',
                          'commit_pointers_repo_fk', 'branches_repo_fk', 'trees_repo_fk', 'repo_objects_repo_fk',
                          'lfs_objects_repo_fk', 'pull_requests_repo_fk'];
    pending text[];
    c text[];
    i int;
BEGIN
    SELECT array_agg(conrelid::regclass::text || ' ' || conname) INTO pending FROM pg_constraint
    WHERE NOT convalidated AND conname = ANY(names) AND connamespace = current_schema()::regnamespace;
    FOR i IN 1..coalesce(array_length(pending, 1), 0) LOOP
        c := string_to_array(pending[i], ' ');
        BEGIN
            EXECUTE format('ALTER TABLE %s VALIDATE CONSTRAINT %I', c[1], c[2]);
        EXCEPTION WHEN check_violation OR foreign_key_violation THEN
            RAISE NOTICE '% on % left NOT VALID: existing rows violate it', c[2], c[1];
        END;
        COMMIT;
    END LOOP;
END $$;
