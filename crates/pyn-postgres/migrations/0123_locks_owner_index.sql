-- no-transaction
CREATE INDEX CONCURRENTLY IF NOT EXISTS locks_owner_idx ON locks (owner);
