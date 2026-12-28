-- git's corrected commit time: the committer time, raised to one above the newest parent's. Commit listings are paged
-- in this order (pyn#1863, pyn#2556). Derived from the commits.
-- lock-ok: v0.4.8 upgrades with every earlier server stopped (migration 0117)

-- The start-up fill builds the three tables again, this time with the column.
TRUNCATE tree_index, commit_index, path_events;
DELETE FROM derived_filled WHERE kind = 'commit_index';

ALTER TABLE commit_index ADD COLUMN log_time bigint NOT NULL;
