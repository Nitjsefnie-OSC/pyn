-- lock-ok: a new table; its key takes only a brief lock on repositories
-- Who may open issues and comment in a repository (pyn#2906). No row means everyone.
CREATE TABLE issue_settings (
    repo    text PRIMARY KEY CONSTRAINT issue_settings_repo_fk REFERENCES repositories (id) ON DELETE CASCADE,
    openers text NOT NULL
);
