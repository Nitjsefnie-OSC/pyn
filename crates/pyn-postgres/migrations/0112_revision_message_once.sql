-- A revision refers to its commit for the message, author and time instead of copying them (decision #2413). New
-- revisions (hash version 4 and later) leave those columns NULL and read the time from the commit. One that predates
-- this keeps its message, so every version 1 to 3 hash still verifies against exactly the message it covered.
ALTER TABLE revisions ALTER COLUMN message DROP NOT NULL, ALTER COLUMN created_at DROP NOT NULL;
