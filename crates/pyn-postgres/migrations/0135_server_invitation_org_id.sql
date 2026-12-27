-- The organization a server invitation was made for, by account id: its name is free again once it is deleted.
ALTER TABLE server_invitations ADD COLUMN org_account_id text;

-- A row older than the organization now holding the name belonged to an earlier one and keeps no id.
UPDATE server_invitations i SET org_account_id = u.account_id
FROM users u
WHERE u.id = i.org AND u.kind = 'org' AND u.created_at <= i.created_at;
