-- The account a token's owner was when the token was made: names are reused, account ids are not.
ALTER TABLE tokens ADD COLUMN owner_account_id text;

-- Before v0.3.2 a rename moved `user_id` but left `owner` behind on the person's own tokens.
UPDATE tokens SET owner = user_id WHERE sign_in AND owner <> user_id;
UPDATE tokens t SET owner = t.user_id FROM users u JOIN account_renames r ON r.account_id = u.account_id
WHERE u.id = t.user_id AND t.owner <> t.user_id AND r.old_name = t.owner
  AND r.held_from <= t.created_at AND t.created_at < r.at;

-- An organization younger than the token took the name after it was made.
UPDATE tokens t SET owner_account_id = u.account_id FROM users u
WHERE u.id = t.owner AND (t.owner = t.user_id OR (u.kind = 'org' AND u.created_at <= t.created_at));

-- Revoked so that its creator taking the name does not turn it into a token of their own.
UPDATE tokens SET revoked_at = now()
WHERE owner <> user_id AND owner_account_id IS NULL AND revoked_at IS NULL;
