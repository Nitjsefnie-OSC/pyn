-- The PYN user who pushed each commit, which is not its git author; until now only revision rows held it.
-- Nullable: an earlier release writes commits without it, and reads fall back to its revisions.
-- lock-ok: v0.4.8 upgrades with every earlier server stopped (migration 0117)
ALTER TABLE commits ADD COLUMN pushed_by text;
UPDATE commits c SET pushed_by = r.author
FROM (SELECT DISTINCT ON (repo, commit_id) repo, commit_id, author FROM revisions
      WHERE commit_id IS NOT NULL ORDER BY repo, commit_id) r
WHERE c.repo = r.repo AND c.id = r.commit_id;
-- The commit index now records the commit of each exclusive revision; the fill rebuilds it.
DELETE FROM commit_index WHERE repo IN (SELECT repo FROM revisions WHERE mode = 'exclusive');
DELETE FROM tree_index WHERE repo IN (SELECT repo FROM revisions WHERE mode = 'exclusive');
