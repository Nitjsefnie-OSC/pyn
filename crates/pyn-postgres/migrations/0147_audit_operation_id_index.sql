-- no-transaction
CREATE INDEX CONCURRENTLY IF NOT EXISTS audit_events_operation_id_idx ON audit_events (operation_id, id DESC) WHERE operation_id IS NOT NULL;
