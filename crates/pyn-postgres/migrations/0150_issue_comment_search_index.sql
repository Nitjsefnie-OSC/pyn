-- no-transaction
CREATE INDEX CONCURRENTLY IF NOT EXISTS issue_comments_search_idx ON issue_comments USING gin (search);
