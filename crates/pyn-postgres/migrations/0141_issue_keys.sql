-- no-transaction
-- The keys of the issue tables to repositories and users, and the trigger that keeps names. As in 0130, a step never
-- waits for a second lock while holding one (an older server takes repositories and users in either order): it waits for
-- the table in use, takes the new one only if free, commits, and starts over when it cannot.
DO $$
DECLARE
    -- the table in use, the new table, the statement, the constraint or trigger it makes
    steps text[] := ARRAY[
        'repositories', 'repo_sequences', 'ALTER TABLE repo_sequences ADD CONSTRAINT repo_sequences_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE', 'repo_sequences_repo_fk',
        'repositories', 'issues', 'ALTER TABLE issues ADD CONSTRAINT issues_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE', 'issues_repo_fk',
        'repositories', 'issue_comments', 'ALTER TABLE issue_comments ADD CONSTRAINT issue_comments_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE', 'issue_comments_repo_fk',
        'repositories', 'issue_events', 'ALTER TABLE issue_events ADD CONSTRAINT issue_events_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE', 'issue_events_repo_fk',
        'repositories', 'labels', 'ALTER TABLE labels ADD CONSTRAINT labels_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE', 'labels_repo_fk',
        'repositories', 'item_labels', 'ALTER TABLE item_labels ADD CONSTRAINT item_labels_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE', 'item_labels_repo_fk',
        'repositories', 'item_assignees', 'ALTER TABLE item_assignees ADD CONSTRAINT item_assignees_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE', 'item_assignees_repo_fk',
        'users', 'issues', 'ALTER TABLE issues ADD CONSTRAINT issues_author_account_id_fkey FOREIGN KEY (author_account_id) REFERENCES users (account_id) ON DELETE SET NULL, ADD CONSTRAINT issues_acting_admin_account_id_fkey FOREIGN KEY (acting_admin_account_id) REFERENCES users (account_id) ON DELETE SET NULL, ADD CONSTRAINT issues_closed_by_account_id_fkey FOREIGN KEY (closed_by_account_id) REFERENCES users (account_id) ON DELETE SET NULL', 'issues_author_account_id_fkey',
        'users', 'issue_comments', 'ALTER TABLE issue_comments ADD CONSTRAINT issue_comments_author_account_id_fkey FOREIGN KEY (author_account_id) REFERENCES users (account_id) ON DELETE SET NULL, ADD CONSTRAINT issue_comments_acting_admin_account_id_fkey FOREIGN KEY (acting_admin_account_id) REFERENCES users (account_id) ON DELETE SET NULL', 'issue_comments_author_account_id_fkey',
        'users', 'issue_events', 'ALTER TABLE issue_events ADD CONSTRAINT issue_events_actor_account_id_fkey FOREIGN KEY (actor_account_id) REFERENCES users (account_id) ON DELETE SET NULL, ADD CONSTRAINT issue_events_acting_admin_account_id_fkey FOREIGN KEY (acting_admin_account_id) REFERENCES users (account_id) ON DELETE SET NULL, ADD CONSTRAINT issue_events_subject_account_id_fkey FOREIGN KEY (subject_account_id) REFERENCES users (account_id) ON DELETE SET NULL', 'issue_events_actor_account_id_fkey',
        'users', 'item_assignees', 'ALTER TABLE item_assignees ADD CONSTRAINT item_assignees_account_id_fkey FOREIGN KEY (account_id) REFERENCES users (account_id) ON DELETE SET NULL', 'item_assignees_account_id_fkey',
        'users', '', 'CREATE TRIGGER users_keep_issue_names BEFORE DELETE ON users FOR EACH ROW EXECUTE FUNCTION keep_issue_people_names()', 'users_keep_issue_names'
    ];
    i int;
    attempt int;
    done boolean;
    used text;
    tbl text;
    ddl text;
    made text;
BEGIN
    FOR i IN 0..(array_length(steps, 1) / 4 - 1) LOOP
        used := steps[i * 4 + 1];
        tbl := steps[i * 4 + 2];
        ddl := steps[i * 4 + 3];
        made := steps[i * 4 + 4];
        attempt := 0;
        LOOP
            attempt := attempt + 1;
            done := false;
            BEGIN
                PERFORM set_config('lock_timeout',
                    (extract(epoch FROM current_setting('deadlock_timeout')::interval + interval '2 seconds') * 1000)::int || 'ms', true);
                IF EXISTS (SELECT 1 FROM pg_constraint WHERE conname = made AND conrelid = to_regclass(nullif(tbl, '')))
                    OR EXISTS (SELECT 1 FROM pg_trigger WHERE tgname = made AND tgrelid = to_regclass(used)) THEN
                    done := true;
                ELSE
                    EXECUTE format('LOCK TABLE %I IN SHARE ROW EXCLUSIVE MODE', used);
                    IF tbl <> '' THEN
                        EXECUTE format('LOCK TABLE %I IN SHARE ROW EXCLUSIVE MODE NOWAIT', tbl);
                    END IF;
                    EXECUTE ddl;
                    done := true;
                END IF;
            EXCEPTION WHEN lock_not_available THEN
                done := false;
            END;
            COMMIT;
            EXIT WHEN done;
            IF attempt >= 120 THEN
                RAISE EXCEPTION 'could not lock % for % after % attempts', used, left(ddl, 60), attempt;
            END IF;
            PERFORM pg_sleep(least(0.2 * attempt, 5));
        END LOOP;
    END LOOP;
END $$;
