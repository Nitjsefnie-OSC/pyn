-- lock-ok: a new, empty table; its key to repositories takes a brief lock and scans nothing
-- The revision line a merged version came from, where it differs from the revision the commit shows (pyn#2783).
CREATE TABLE commit_lines (
    repo      text   NOT NULL,
    commit_id text   NOT NULL,
    path      text   NOT NULL,
    revision  bigint NOT NULL,
    PRIMARY KEY (repo, commit_id, path),
    CONSTRAINT commit_lines_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE
);
CREATE INDEX commit_lines_path ON commit_lines (repo, path);
