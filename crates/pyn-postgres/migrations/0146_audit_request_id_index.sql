-- no-transaction
CREATE INDEX CONCURRENTLY IF NOT EXISTS audit_events_request_id_idx ON audit_events (request_id, id DESC) WHERE request_id IS NOT NULL;
