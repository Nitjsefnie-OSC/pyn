-- no-transaction
CREATE INDEX CONCURRENTLY IF NOT EXISTS issues_search_idx ON issues USING gin (search);
