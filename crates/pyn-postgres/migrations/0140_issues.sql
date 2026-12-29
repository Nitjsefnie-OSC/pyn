-- lock-ok: new, empty tables with no key to an existing table, so no lock an older server holds or waits for
-- Issues, their comments, events, labels and assignees (pyn#2896). 0141 adds the keys to repositories and users.
-- The last number given to each kind of thing in a repository.
CREATE TABLE repo_sequences (
    repo text   NOT NULL,
    kind text   NOT NULL,
    last bigint NOT NULL,
    PRIMARY KEY (repo, kind)
);

CREATE TABLE issues (
    repo                    text        NOT NULL,
    number                  bigint      NOT NULL,
    title                   text        NOT NULL,
    body                    text        NOT NULL,
    type                    text        NOT NULL DEFAULT 'issue',
    state                   text        NOT NULL CHECK (state IN ('open', 'closed')),
    state_reason            text,
    visibility              text        NOT NULL,
    author                  text        NOT NULL,
    author_account_id       text,
    acting_admin            text,
    acting_admin_account_id text,
    created_at              timestamptz NOT NULL,
    updated_at              timestamptz NOT NULL,
    closed_at               timestamptz,
    closed_by               text,
    closed_by_account_id    text,
    PRIMARY KEY (repo, number)
);
CREATE INDEX issues_state_idx ON issues (repo, state, number DESC);
CREATE INDEX issues_author_idx ON issues (author_account_id);
CREATE INDEX issues_acting_admin_idx ON issues (acting_admin_account_id);
CREATE INDEX issues_closed_by_idx ON issues (closed_by_account_id);

CREATE TABLE issue_comments (
    id                      bigserial   PRIMARY KEY,
    repo                    text        NOT NULL,
    number                  bigint      NOT NULL,
    body                    text        NOT NULL,
    visibility              text        NOT NULL,
    author                  text        NOT NULL,
    author_account_id       text,
    acting_admin            text,
    acting_admin_account_id text,
    created_at              timestamptz NOT NULL,
    edited_at               timestamptz,
    deleted_at              timestamptz
);
CREATE INDEX issue_comments_issue_idx ON issue_comments (repo, number, id);
CREATE INDEX issue_comments_author_idx ON issue_comments (author_account_id);
CREATE INDEX issue_comments_acting_admin_idx ON issue_comments (acting_admin_account_id);

CREATE TABLE issue_events (
    id                      bigserial   PRIMARY KEY,
    repo                    text        NOT NULL,
    number                  bigint      NOT NULL,
    kind                    text        NOT NULL,
    visibility              text        NOT NULL,
    actor                   text        NOT NULL,
    actor_account_id        text,
    acting_admin            text,
    acting_admin_account_id text,
    subject                 text,
    subject_account_id      text,
    old_value               text,
    new_value               text,
    at                      timestamptz NOT NULL
);
CREATE INDEX issue_events_issue_idx ON issue_events (repo, number, id);
CREATE INDEX issue_events_actor_idx ON issue_events (actor_account_id);
CREATE INDEX issue_events_acting_admin_idx ON issue_events (acting_admin_account_id);
CREATE INDEX issue_events_subject_idx ON issue_events (subject_account_id);

CREATE TABLE labels (
    id          bigserial PRIMARY KEY,
    repo        text      NOT NULL,
    name        text      NOT NULL,
    color       text      NOT NULL,
    description text      NOT NULL
);
CREATE UNIQUE INDEX labels_name_idx ON labels (repo, lower(name));

-- Keyed by item kind and number: issues and pull requests number apart, and both take labels and assignees.
CREATE TABLE item_labels (
    repo     text   NOT NULL,
    kind     text   NOT NULL,
    number   bigint NOT NULL,
    label_id bigint NOT NULL REFERENCES labels (id) ON DELETE CASCADE,
    PRIMARY KEY (repo, kind, number, label_id)
);
CREATE INDEX item_labels_label_idx ON item_labels (label_id);

CREATE TABLE item_assignees (
    id         bigserial PRIMARY KEY,
    repo       text      NOT NULL,
    kind       text      NOT NULL,
    number     bigint    NOT NULL,
    name       text      NOT NULL,
    account_id text
);
CREATE UNIQUE INDEX item_assignees_item_idx ON item_assignees (repo, kind, number, account_id);
CREATE INDEX item_assignees_account_idx ON item_assignees (account_id);

-- Names are read from the account while it exists; this keeps the last one when it goes, renamed by either release.
CREATE FUNCTION keep_issue_people_names() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE issues SET author = OLD.id WHERE author_account_id = OLD.account_id;
    UPDATE issues SET acting_admin = OLD.id WHERE acting_admin_account_id = OLD.account_id;
    UPDATE issues SET closed_by = OLD.id WHERE closed_by_account_id = OLD.account_id;
    UPDATE issue_comments SET author = OLD.id WHERE author_account_id = OLD.account_id;
    UPDATE issue_comments SET acting_admin = OLD.id WHERE acting_admin_account_id = OLD.account_id;
    UPDATE issue_events SET actor = OLD.id WHERE actor_account_id = OLD.account_id;
    UPDATE issue_events SET acting_admin = OLD.id WHERE acting_admin_account_id = OLD.account_id;
    UPDATE issue_events SET subject = OLD.id WHERE subject_account_id = OLD.account_id;
    UPDATE item_assignees SET name = OLD.id WHERE account_id = OLD.account_id;
    RETURN OLD;
END $$;
