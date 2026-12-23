-- no-transaction
-- Repository history pages sort by commit number (the sequence `commits.seq` also holds). The created_at index of 0009
-- stays for the release before this one; a later release drops it.
CREATE INDEX CONCURRENTLY IF NOT EXISTS revisions_repo_history_no ON revisions (repo, commit_no DESC, (path COLLATE "C") DESC, id DESC);
