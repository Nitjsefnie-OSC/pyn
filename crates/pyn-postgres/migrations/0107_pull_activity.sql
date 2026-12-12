-- Pull request openings and events in the activity feed. feed_id draws on the audit log's sequence, so one order and one
-- cursor cover both; the default numbers rows a server of the previous release writes. Rows from before have none.
ALTER TABLE pull_requests ADD COLUMN feed_id bigint, ADD COLUMN acting_admin text;
ALTER TABLE pull_requests ALTER COLUMN feed_id SET DEFAULT nextval('audit_events_id_seq');
ALTER TABLE pull_events ADD COLUMN feed_id bigint, ADD COLUMN acting_admin text;
ALTER TABLE pull_events ALTER COLUMN feed_id SET DEFAULT nextval('audit_events_id_seq');

CREATE INDEX pull_requests_feed_idx ON pull_requests (repo, feed_id DESC) WHERE feed_id IS NOT NULL;
CREATE INDEX pull_events_feed_idx ON pull_events (repo, feed_id DESC)
    WHERE feed_id IS NOT NULL AND kind IN ('reviewed', 'merged', 'closed', 'reopened');
