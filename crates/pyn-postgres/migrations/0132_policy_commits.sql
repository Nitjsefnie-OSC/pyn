-- Policy state names a version of .pyn/pyn.toml by the commit that made it, ordered by commits.seq, not by its revision
-- number, which shared files stop getting (pyn#2646).
-- lock-ok: v0.4.8 upgrades with every earlier server stopped (migration 0117)

-- '' for no policy file, NULL while not filled in: the server fills NULL rows at startup.
ALTER TABLE commits ADD COLUMN policy_commit text;
UPDATE commits c SET policy_commit = CASE
    WHEN c.policy_revision = 0 THEN ''
    ELSE (SELECT r.commit_id FROM revisions r
          WHERE r.repo = c.repo AND r.path = '.pyn/pyn.toml' AND r.id = c.policy_revision)
END
WHERE c.policy_revision IS NOT NULL;
ALTER TABLE commits DROP COLUMN policy_revision;

ALTER TABLE applied_policies ADD COLUMN commit_id text;
UPDATE applied_policies a SET commit_id = (
    SELECT r.commit_id FROM revisions r
    WHERE r.repo = a.repo AND r.path = '.pyn/pyn.toml' AND r.id = a.revision
);
DELETE FROM applied_policies WHERE commit_id IS NULL;
ALTER TABLE applied_policies ALTER COLUMN commit_id SET NOT NULL, DROP COLUMN revision;

ALTER TABLE removed_policies ADD COLUMN commit_id text;
UPDATE removed_policies p SET commit_id = (
    SELECT r.commit_id FROM revisions r
    WHERE r.repo = p.repo AND r.path = '.pyn/pyn.toml' AND r.id = p.revision
);
DELETE FROM removed_policies WHERE commit_id IS NULL;
ALTER TABLE removed_policies ALTER COLUMN commit_id SET NOT NULL, DROP COLUMN revision;
