-- no-transaction
-- Purging webhook events cascades into this table by event_id.
CREATE INDEX CONCURRENTLY IF NOT EXISTS watch_notifications_event_idx ON watch_notifications (event_id);
