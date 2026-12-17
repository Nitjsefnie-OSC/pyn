-- The policy revision whose conversions and lock releases a repository has had applied (pyn#2495). A default branch whose
-- policy file is newer than this owes its change of policy, whichever copy of the server finds it first.
CREATE TABLE applied_policies (
    repo text PRIMARY KEY,
    revision bigint NOT NULL
);

INSERT INTO applied_policies (repo, revision)
SELECT b.repo, r.id
FROM branches b
JOIN commits c ON c.repo = b.repo AND c.id = b.head
JOIN revisions r ON r.repo = b.repo AND r.path = '.pyn/pyn.toml' AND r.id = c.policy_revision
WHERE b.is_default AND NOT r.deleted;
