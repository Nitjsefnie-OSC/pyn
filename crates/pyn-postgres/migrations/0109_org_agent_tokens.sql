-- Whether agent tokens may reach an organization's repositories: on until the organization turns it off.
ALTER TABLE org_settings ADD COLUMN agent_tokens boolean NOT NULL DEFAULT true;
