-- lock-ok: new tables; the key to repositories takes only a brief lock
-- Milestones of a repository and the items in them (pyn#2936).
CREATE TABLE milestones (
    repo        text        NOT NULL CONSTRAINT milestones_repo_fk REFERENCES repositories (id) ON DELETE CASCADE,
    number      bigint      NOT NULL,
    title       text        NOT NULL,
    description text        NOT NULL,
    due_on      date,
    state       text        NOT NULL CHECK (state IN ('open', 'closed')),
    created_at  timestamptz NOT NULL,
    updated_at  timestamptz NOT NULL,
    closed_at   timestamptz,
    PRIMARY KEY (repo, number)
);
CREATE UNIQUE INDEX milestones_title_idx ON milestones (repo, lower(title));

-- At most one milestone per item, keyed by kind as item_labels is.
CREATE TABLE item_milestones (
    repo      text   NOT NULL,
    kind      text   NOT NULL,
    number    bigint NOT NULL,
    milestone bigint NOT NULL,
    PRIMARY KEY (repo, kind, number),
    FOREIGN KEY (repo, milestone) REFERENCES milestones (repo, number) ON DELETE CASCADE
);
CREATE INDEX item_milestones_milestone_idx ON item_milestones (repo, milestone);
