-- A revision refers to its commit for the message, author and time instead of copying them (decision #2413). New
-- revisions (hash version 4 and later) leave those columns NULL and read the time from the commit. One that predates
-- this keeps its message only when the commit's would not give the same string back, so every version 1 to 3 hash
-- still verifies against exactly the message it covered.
ALTER TABLE revisions ALTER COLUMN message DROP NOT NULL, ALTER COLUMN created_at DROP NOT NULL;

UPDATE revisions r SET message = NULL
FROM commits c
WHERE c.repo = r.repo AND c.id = r.commit_id AND r.message IS NOT NULL
  AND r.message = CASE WHEN right(c.message, 1) = E'\n' THEN left(c.message, -1) ELSE c.message END;
