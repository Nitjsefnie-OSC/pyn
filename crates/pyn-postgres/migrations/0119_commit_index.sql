-- Derived records beside the history (decisions #2556, #2618). Nothing here is a second history: the index is rebuilt
-- from the commits, and a release that does not know these tables ignores them.
--
-- One record per folder tree a commit changed: the commit that last changed each entry and the record of each subfolder,
-- packed in the tree's order. Commits are named by their per-repository number (`commits.seq`).
CREATE SEQUENCE tree_index_ids;
CREATE TABLE tree_index (
    repo text   NOT NULL,
    id   bigint NOT NULL DEFAULT nextval('tree_index_ids'),
    tree text   NOT NULL,
    body bytea  NOT NULL,
    PRIMARY KEY (repo, id)
);

-- The record of each commit's root tree; a commit without a row is not indexed yet, and root 0 marks one that cannot be.
CREATE TABLE commit_index (
    repo      text   NOT NULL,
    commit_id text   NOT NULL,
    root      bigint NOT NULL,
    PRIMARY KEY (repo, commit_id)
);

-- How many versions each path has, written by the naming step of every stored commit.
CREATE TABLE path_versions (
    repo     text   NOT NULL,
    path     text   NOT NULL,
    versions bigint NOT NULL CHECK (versions > 0),
    PRIMARY KEY (repo, path)
);

-- A repository whose derived records were filled in from what existed before them, as of its commit number `at`.
CREATE TABLE derived_filled (
    repo text NOT NULL,
    kind text NOT NULL,
    at   bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (repo, kind)
);
