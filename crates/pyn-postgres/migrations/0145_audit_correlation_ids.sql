-- Nullable with no default: earlier releases insert without them, and later ones ignore them.
ALTER TABLE audit_events ADD COLUMN IF NOT EXISTS request_id text, ADD COLUMN IF NOT EXISTS operation_id text;
