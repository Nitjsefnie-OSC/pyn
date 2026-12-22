-- Presence events (decision #2556, issue #2628): one row when an entry appears, vanishes or changes between file and
-- folder against its commit's first parent, under the topmost name only. Derived like the index records, and written
-- with the commit's index row.
CREATE TABLE path_events (
    repo text   NOT NULL,
    path text   NOT NULL,
    seq  bigint NOT NULL,
    PRIMARY KEY (repo, path, seq)
);

-- The records of 0119 were built before parents were taken in order for a folder equal to a later parent's, and
-- before events existed. Nothing reads them in a release yet; the start-up fill builds them again.
TRUNCATE tree_index, commit_index;
DELETE FROM derived_filled WHERE kind = 'commit_index';
