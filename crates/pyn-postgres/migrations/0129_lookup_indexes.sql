-- no-transaction
-- An account rename updates each of these name columns by the old name; a membership lookup is by user.
-- Each step takes one lock at a time, never waiting for a second while holding one (an older server writes tables in
-- either order), and commits before the next. A step that cannot get its lock in a few seconds starts over.
DO $$
DECLARE
    steps text[] := ARRAY[
        'memberships', 'CREATE INDEX IF NOT EXISTS memberships_user_idx ON memberships (user_id)', '', 'plain',
        'pull_requests', 'CREATE INDEX IF NOT EXISTS pull_requests_author_idx ON pull_requests (author)', '', 'plain',
        'pull_requests', 'CREATE INDEX IF NOT EXISTS pull_requests_merged_by_idx ON pull_requests (merged_by) WHERE merged_by IS NOT NULL', '', 'plain',
        'pull_events', 'CREATE INDEX IF NOT EXISTS pull_events_actor_idx ON pull_events (actor)', '', 'plain',
        'pull_events', 'CREATE INDEX IF NOT EXISTS pull_events_subject_idx ON pull_events (subject) WHERE subject IS NOT NULL', '', 'plain',
        'pull_reviews', 'CREATE INDEX IF NOT EXISTS pull_reviews_reviewer_idx ON pull_reviews (reviewer)', '', 'plain',
        'pull_reviews', 'CREATE INDEX IF NOT EXISTS pull_reviews_dismissed_by_idx ON pull_reviews (dismissed_by) WHERE dismissed_by IS NOT NULL', '', 'plain',
        'pull_threads', 'CREATE INDEX IF NOT EXISTS pull_threads_author_idx ON pull_threads (author)', '', 'plain',
        'pull_threads', 'CREATE INDEX IF NOT EXISTS pull_threads_resolved_by_idx ON pull_threads (resolved_by) WHERE resolved_by IS NOT NULL', '', 'plain',
        'pull_thread_comments', 'CREATE INDEX IF NOT EXISTS pull_thread_comments_author_idx ON pull_thread_comments (author)', '', 'plain',
        'pull_review_requests', 'CREATE INDEX IF NOT EXISTS pull_review_requests_reviewer_idx ON pull_review_requests (reviewer)', '', 'plain',
        'pull_review_requests', 'CREATE INDEX IF NOT EXISTS pull_review_requests_requested_by_idx ON pull_review_requests (requested_by)', '', 'plain'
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
                    EXECUTE format('LOCK TABLE %I IN SHARE MODE', tbl);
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
