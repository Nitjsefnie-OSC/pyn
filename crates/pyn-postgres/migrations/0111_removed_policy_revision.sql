-- A removed policy is settled by the revision that removed it, so a policy file committed before the step finishes does
-- not lose it (pyn#2411).
ALTER TABLE removed_policies ADD COLUMN revision bigint;

UPDATE removed_policies p
SET revision = COALESCE(
    (
        SELECT r.id
        FROM branches b
        JOIN commits c ON c.repo = b.repo AND c.id = b.head
        JOIN revisions r ON r.repo = b.repo AND r.path = '.pyn/pyn.toml' AND r.id = c.policy_revision
        WHERE b.repo = p.repo AND b.is_default AND r.deleted
    ),
    (SELECT max(r.id) FROM revisions r WHERE r.repo = p.repo AND r.path = '.pyn/pyn.toml' AND r.deleted)
);

DELETE FROM removed_policies WHERE revision IS NULL;
ALTER TABLE removed_policies ALTER COLUMN revision SET NOT NULL;
