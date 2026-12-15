-- Repositories whose default branch removed its policy file: earlier servers went on enforcing the removed file, this one
-- does not (pyn#2275). The server applies the change to each once, as a policy commit's, and deletes its row.
CREATE TABLE removed_policies (
    repo text PRIMARY KEY
);

INSERT INTO removed_policies (repo)
SELECT b.repo
FROM branches b
JOIN commits c ON c.repo = b.repo AND c.id = b.head
JOIN revisions r ON r.repo = b.repo AND r.path = '.pyn/pyn.toml' AND r.id = c.policy_revision
WHERE b.is_default AND r.deleted;
