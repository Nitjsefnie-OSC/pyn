-- lock-ok: a new, empty table; its key to repositories takes a brief lock and scans nothing
-- The last number given to a pull request of a repository; issues will draw from the same one (pyn#2895).
CREATE TABLE repo_numbers (
    repo text   NOT NULL PRIMARY KEY,
    last bigint NOT NULL,
    CONSTRAINT repo_numbers_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE
);
