-- no-transaction
CREATE INDEX CONCURRENTLY IF NOT EXISTS audit_events_actor_lower_idx ON audit_events (lower(actor));
