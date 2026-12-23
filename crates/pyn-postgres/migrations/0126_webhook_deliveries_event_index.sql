-- no-transaction
-- Purging webhook events cascades into this table by event_id.
CREATE INDEX CONCURRENTLY IF NOT EXISTS webhook_deliveries_event_idx ON webhook_deliveries (event_id);
