-- Each resumable upload keeps its parts in a folder of its own, named by `upload`; a session from before has none.
-- `tus_removals` lists the folders of ended sessions until they are removed, so a stopped server finishes the job.
-- A sweep takes a row once `not_before` has passed; whoever still works on the folder moves it later. `size` is what
-- the folder holds and counts as stored until it is gone, except for a finished upload, whose object counts instead.
ALTER TABLE tus_sessions ADD COLUMN upload text;
CREATE TABLE tus_removals (
    repo       text        NOT NULL,
    upload     text        NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    not_before timestamptz NOT NULL DEFAULT now(),
    size       bigint      NOT NULL DEFAULT 0,
    finished   boolean     NOT NULL DEFAULT false,
    PRIMARY KEY (repo, upload)
);
CREATE INDEX tus_removals_due ON tus_removals (not_before);
