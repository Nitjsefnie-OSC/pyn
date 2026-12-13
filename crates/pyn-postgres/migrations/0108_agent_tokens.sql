-- Agent tokens: tokens whose locks are their own. A server of the previous release may run beside this one, so an agent's
-- row must never read as an ordinary token to it: the digest goes in a column it does not know and secret_hash holds a
-- value no digest equals, so it answers the token as unknown instead of locking and pushing as the account.
ALTER TABLE tokens
    ADD COLUMN agent_access text CHECK (agent_access IN ('granted', 'full')),
    ADD COLUMN agent_secret_hash text,
    ADD CONSTRAINT tokens_agent_secret CHECK ((agent_access IS NULL) = (agent_secret_hash IS NULL)),
    ADD CONSTRAINT tokens_agent_is_no_sign_in CHECK (agent_access IS NULL OR NOT sign_in);

-- locks.owner stays the account, so the previous release counts, lists and refuses as before. That release also replaces a
-- lapsed row in place without knowing these columns: agent_since ties them to the acquisition they were written with, and
-- `agent` reads them only while it matches.
ALTER TABLE locks
    ADD COLUMN agent_token text,
    ADD COLUMN agent_name text,
    ADD COLUMN agent_since timestamptz;
ALTER TABLE locks
    ADD COLUMN agent text GENERATED ALWAYS AS (CASE WHEN agent_since = acquired_at THEN agent_token END) STORED;
CREATE INDEX locks_agent_idx ON locks (agent) WHERE agent IS NOT NULL;
